/*
 * Copyright 2018 The Starlark in Rust Authors.
 * Copyright (c) Facebook, Inc. and its affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! The methods and attributes of a type as static data.

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::ptr::NonNull;

use dupe::Dupe;
use starlark_map::Hashed;
use starlark_map::StarlarkHashValue;

use crate::__derive_refs::components::NativeCallableComponents;
use crate::any::ProvidesStaticType;
use crate::collections::symbol::symbol::Symbol;
use crate::collections::symbol::symbol::name_head;
use crate::docs::DocMember;
use crate::docs::DocType;
use crate::eval::Arguments;
use crate::eval::Evaluator;
use crate::eval::runtime::frame_span::FrameSpan;
use crate::pagable::StaticValueRegistered;
use crate::typing::Ty;
use crate::values::AllocStaticSimple;
use crate::values::FrozenValueTyped;
use crate::values::Heap;
use crate::values::HeapEdge;
use crate::values::Value;
use crate::values::function::BoundMethod;
use crate::values::function::NativeAttribute;
use crate::values::function::NativeMethFn;
use crate::values::function::NativeMethod;
use crate::values::type_expr::Accepts;

// SAFETY: A `MethodStatic` or an `AttributeStatic` is declared by `#[starlark_methods]`, which
// registers it next to its declaration.
unsafe impl StaticValueRegistered for NativeMethod {}
// SAFETY: As above.
unsafe impl StaticValueRegistered for NativeAttribute {}

/// The function behind a `#[starlark(attribute)]`. The first argument is always `None`.
#[doc(hidden)]
pub type NativeAttributeFn =
    for<'v> fn(Option<Value<'v>>, Value<'v>, Heap<'v>) -> crate::Result<Value<'v>>;

/// A native method as a `static`. `#[starlark_methods]` declares one for each method.
#[doc(hidden)]
pub struct MethodStatic(AllocStaticSimple<NativeMethod>);

impl MethodStatic {
    /// `components` says what the method's parameters and result are; its type and its
    /// documentation are computed from it when they are asked for.
    pub const fn new(
        name: &'static str,
        speculative_exec_safe: bool,
        components: fn() -> NativeCallableComponents,
        function: NativeMethFn,
    ) -> MethodStatic {
        MethodStatic(AllocStaticSimple::alloc(NativeMethod::new(
            name,
            speculative_exec_safe,
            components,
            function,
        )))
    }

    /// The method as a value, for the registry of static values.
    pub fn value(&'static self) -> Value<'static> {
        self.0.unpack().to_value()
    }

    /// The method as a value at the brand of the heap in use.
    #[inline(always)]
    fn at<'v>(&'static self) -> Value<'v> {
        HeapEdge::immortal().rebrand(self.value())
    }
}

/// A native attribute as a `static`. `#[starlark_methods]` declares one for each attribute.
#[doc(hidden)]
pub struct AttributeStatic(AllocStaticSimple<NativeAttribute>);

impl AttributeStatic {
    pub const fn new(
        speculative_exec_safe: bool,
        docstring: Option<&'static str>,
        typ: fn() -> Ty,
        get: NativeAttributeFn,
    ) -> AttributeStatic {
        AttributeStatic(AllocStaticSimple::alloc(NativeAttribute::new(
            speculative_exec_safe,
            docstring,
            typ,
            None,
            get,
        )))
    }

    /// The attribute as a value, for the registry of static values.
    pub fn value(&'static self) -> Value<'static> {
        self.0.unpack().to_value()
    }
}

#[derive(Clone, Copy)]
enum MemberKind {
    /// A slot of a table that holds no member.
    Empty,
    Method {
        value: &'static MethodStatic,
        /// The function is here as well as in the value: a call does not read the value.
        function: NativeMethFn,
    },
    Attribute {
        value: &'static AttributeStatic,
    },
}

/// A method or an attribute of a type: one slot of a [`MemberTable`].
///
/// A slot is one cache line, and it holds what a lookup compares and what a call needs, so
/// that finding a member and calling it reads nothing else of the table.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
pub struct Member {
    name: &'static str,
    /// The first sixteen bytes of `name`: with `short_len`, the whole of a name that short.
    head: [u64; 2],
    kind: MemberKind,
    /// The position among the members as they were declared.
    index: u32,
    /// The length of `name` if it is at most sixteen bytes, and otherwise, as in an empty
    /// slot, a length that no name has.
    short_len: u32,
}

const _: () = assert!(size_of::<Member>() == 64);

impl Member {
    const EMPTY: Member = Member {
        name: "",
        head: [0; 2],
        kind: MemberKind::Empty,
        index: 0,
        short_len: u32::MAX,
    };

    const fn short_len(name: &str) -> u32 {
        if name.len() <= 16 {
            name.len() as u32
        } else {
            u32::MAX
        }
    }

    /// A method. `function` is the function `value` was declared with.
    #[doc(hidden)]
    pub const fn method(
        name: &'static str,
        value: &'static MethodStatic,
        function: NativeMethFn,
    ) -> Member {
        Member {
            name,
            head: name_head(name),
            kind: MemberKind::Method { value, function },
            index: 0,
            short_len: Self::short_len(name),
        }
    }

    /// An attribute.
    #[doc(hidden)]
    pub const fn attribute(name: &'static str, value: &'static AttributeStatic) -> Member {
        Member {
            name,
            head: name_head(name),
            kind: MemberKind::Attribute { value },
            index: 0,
            short_len: Self::short_len(name),
        }
    }

    /// The name of the member.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The method, for a member that is one.
    #[inline(always)]
    pub(crate) fn as_method<'v>(&'static self) -> Option<FrozenValueTyped<'v, NativeMethod>> {
        match self.kind {
            MemberKind::Method { value, .. } => {
                Some(FrozenValueTyped::new(value.at()).expect("a static method"))
            }
            _ => None,
        }
    }

    /// Calls the member as a method of `this`. An attribute is read and its value called.
    #[inline(always)]
    pub(crate) fn invoke_method<'v>(
        &'static self,
        this: Value<'v>,
        span: &'v FrameSpan<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> crate::Result<Value<'v>> {
        match self.kind {
            MemberKind::Method { value, function } => {
                eval.with_call_stack(value.at(), Some(span), |eval| function(eval, this, args))
            }
            MemberKind::Attribute { value } => {
                let value = value.0.as_payload().invoke(this, eval.heap())?;
                value.invoke_with_loc(Some(span), args, eval)
            }
            MemberKind::Empty => unreachable!("an empty slot is not handed out"),
        }
    }

    /// What `this.name` is: the method bound to `this`, or the attribute's value.
    #[inline(always)]
    pub(crate) fn bind<'v>(
        &'static self,
        this: Value<'v>,
        heap: Heap<'v>,
    ) -> crate::Result<Value<'v>> {
        match self.kind {
            MemberKind::Method { value, .. } => {
                let method = FrozenValueTyped::new(value.at()).expect("a static method");
                Ok(heap.alloc_complex(BoundMethod::new(this, method)))
            }
            MemberKind::Attribute { value } => value.0.as_payload().invoke(this, heap),
            MemberKind::Empty => unreachable!("an empty slot is not handed out"),
        }
    }

    /// The method before it is bound, or the attribute before it is read.
    pub(crate) fn value<'v>(&'static self) -> Value<'v> {
        match self.kind {
            MemberKind::Method { value, .. } => value.at(),
            MemberKind::Attribute { value } => HeapEdge::immortal().rebrand(value.value()),
            MemberKind::Empty => unreachable!("an empty slot is not handed out"),
        }
    }

    /// The documentation of the member: a method as a function, an attribute as a property.
    fn documentation(&self) -> DocMember {
        match self.kind {
            MemberKind::Method { value, .. } => value.0.as_payload().documentation(),
            MemberKind::Attribute { value } => value.0.as_payload().documentation(),
            MemberKind::Empty => unreachable!("an empty slot is not handed out"),
        }
    }

    /// The type of `this.name`: what an attribute evaluates to, or a method as a callable.
    pub(crate) fn ty(&self) -> Ty {
        match self.kind {
            MemberKind::Method { value, .. } => value.0.as_payload().ty().dupe(),
            MemberKind::Attribute { value } => value.0.as_payload().ty(),
            MemberKind::Empty => unreachable!("an empty slot is not handed out"),
        }
    }
}

/// A number of slots that is enough for [`MemberTable::concat`] of two tables with `first`
/// and `second` slots.
#[doc(hidden)]
pub const fn concat_slots(first: usize, second: usize) -> usize {
    (first + second).next_power_of_two()
}

/// The methods and attributes of a type, without the type: what a [`MemberTable`] holds and a
/// vtable points at.
///
/// It is a perfect hash table: the multiplier is chosen, when the table is built at compile
/// time, so that no two of its names share a slot. A lookup therefore reads one slot. A hit
/// is confirmed by the whole name, because a name that is not in the table can have the hash
/// of one that is; a name of up to sixteen bytes is compared as its length and two words,
/// which the slot and the [`Symbol`] both hold in place, with no pointer followed.
#[repr(C)]
pub(crate) struct Members<S: ?Sized = [Member]> {
    multiplier: u32,
    /// `32 - log2(number of slots)`.
    shift: u32,
    slots: S,
}

impl<const S: usize> Members<[Member; S]> {
    /// The table of `members`, in `S` slots.
    ///
    /// `S` is a power of two that leaves the table at most half full; `#[starlark_methods]`
    /// works it out. More slots make the search for a multiplier shorter, which matters for
    /// a table of dozens of members, since the search runs in the compiler.
    const fn new<const N: usize>(members: [Member; N]) -> Members<[Member; S]> {
        assert!(S >= N);
        let mut all = [Member::EMPTY; S];
        let mut i = 0;
        while i < N {
            all[i] = members[i];
            i += 1;
        }
        Self::of(all, N)
    }

    /// The table of the members of two tables, the first's before the second's. As for
    /// [`new`](Self::new), `S` is a power of two that leaves the table at most half full.
    const fn concat<const A: usize, const B: usize>(
        first: &Members<[Member; A]>,
        second: &Members<[Member; B]>,
    ) -> Members<[Member; S]> {
        let mut all = [Member::EMPTY; S];
        let mut len = 0;
        // Each table's members in the order they were declared: a slot's `index` says where.
        let mut index = 0;
        while index < A {
            let mut slot = 0;
            while slot < A {
                let member = first.slots[slot];
                if !matches!(member.kind, MemberKind::Empty) && member.index as usize == index {
                    assert!(len < S);
                    all[len] = member;
                    len += 1;
                }
                slot += 1;
            }
            index += 1;
        }
        let mut index = 0;
        while index < B {
            let mut slot = 0;
            while slot < B {
                let member = second.slots[slot];
                if !matches!(member.kind, MemberKind::Empty) && member.index as usize == index {
                    assert!(len < S);
                    all[len] = member;
                    len += 1;
                }
                slot += 1;
            }
            index += 1;
        }
        Self::of(all, len)
    }

    /// The table of the first `len` of `members`.
    const fn of(members: [Member; S], len: usize) -> Members<[Member; S]> {
        assert!(S.is_power_of_two() && S >= 2 && S >= 2 * len);
        let shift = 32 - S.trailing_zeros();

        let mut hashes = [0u32; S];
        let mut i = 0;
        while i < len {
            hashes[i] = StarlarkHashValue::new_str_const(members[i].name).get();
            let mut j = 0;
            while j < i {
                assert!(
                    hashes[i] != hashes[j],
                    "two members have the same name, or names with the same hash"
                );
                j += 1;
            }
            i += 1;
        }

        let mut multiplier: u32 = 0x9E37_79B1;
        loop {
            let mut used = [false; S];
            let mut i = 0;
            while i < len {
                let slot = (hashes[i].wrapping_mul(multiplier) >> shift) as usize;
                if used[slot] {
                    break;
                }
                used[slot] = true;
                i += 1;
            }
            if i == len {
                break;
            }
            multiplier = multiplier
                .wrapping_mul(0x85EB_CA6B)
                .wrapping_add(0xC2B2_AE35)
                | 1;
        }

        let mut slots = [Member::EMPTY; S];
        let mut i = 0;
        while i < len {
            let slot = (hashes[i].wrapping_mul(multiplier) >> shift) as usize;
            slots[slot] = members[i];
            slots[slot].index = i as u32;
            i += 1;
        }

        Members {
            multiplier,
            shift,
            slots,
        }
    }
}

/// The methods and attributes that are declared for the type `T`, as a `static`.
///
/// ```ignore
/// #[starlark_methods]
/// static FOO_METHODS: MemberTable<Foo> = {
///     /// The name.
///     #[starlark(attribute)]
///     fn name<'v>(this: &'v Foo) -> starlark::Result<&'v str> {
///         Ok(this.name.as_str())
///     }
///
///     /// The name, `n` times.
///     #[starlark(method)]
///     fn repeat(this: &Foo, n: u32) -> starlark::Result<String> {
///         Ok(this.name.repeat(n as usize))
///     }
/// };
///
/// #[starlark_value(type = "foo", methods = FOO_METHODS)]
/// impl<'v> StarlarkValue<'v> for Foo {}
/// ```
///
/// [`#[starlark_methods]`](macro@crate::starlark_methods) says how a member is written.
///
/// # The type of the table
///
/// `T` is the type of every member's receiver: `this` is declared with a conversion from `T`.
///
/// A table only becomes the table of a type that `T`
/// [takes](crate::values::type_expr::Accepts): `T` itself, or an alternative of `T` if it is a
/// union. So a member is not reached through a value that its receiver cannot be, and a
/// block that names a table declared for another type does not compile:
///
/// ```compile_fail
/// # use allocative::Allocative;
/// # use derive_more::Display;
/// # use starlark::environment::MemberTable;
/// # use starlark::starlark_methods;
/// # use starlark::values::NoSerialize;
/// # use starlark::values::ProvidesStaticType;
/// # use starlark::values::StarlarkPagable;
/// # use starlark::values::StarlarkValue;
/// # use starlark::values::string::StarlarkStr;
/// # use starlark_derive::starlark_value;
/// #[starlark_methods]
/// static STR_METHODS: MemberTable<StarlarkStr> = {
///     #[starlark(method)]
///     fn twice(this: &str) -> starlark::Result<String> {
///         Ok(this.repeat(2))
///     }
/// };
///
/// # #[derive(Debug, Display, ProvidesStaticType, NoSerialize, StarlarkPagable, Allocative)]
/// # #[display("Foo")]
/// # struct Foo;
/// #[starlark_value(type = "foo", methods = STR_METHODS)]
/// impl<'v> StarlarkValue<'v> for Foo {}
/// ```
///
/// Nor does a member whose receiver is not a conversion from `T`, a plain `Value` included:
///
/// ```compile_fail
/// # use starlark::environment::MemberTable;
/// # use starlark::starlark_methods;
/// # use starlark::values::Value;
/// # use starlark::values::string::StarlarkStr;
/// #[starlark_methods]
/// static STR_METHODS: MemberTable<StarlarkStr> = {
///     #[starlark(method)]
///     fn twice<'v>(this: Value<'v>) -> starlark::Result<String> {
///         Ok(this.to_str().repeat(2))
///     }
/// };
/// ```
///
/// A type with a lifetime parameter is named without it, or at `'static`:
/// `MemberTable<Foo>` for a `Foo<'v>`.
pub struct MemberTable<T, S: ?Sized = [Member]> {
    receiver: PhantomData<fn(&T)>,
    members: Members<S>,
}

impl<T, const S: usize> MemberTable<T, [Member; S]> {
    /// `#[starlark_methods]` writes this. `S` is a power of two that leaves the table at most
    /// half full.
    #[doc(hidden)]
    pub const fn new<const N: usize>(members: [Member; N]) -> MemberTable<T, [Member; S]> {
        MemberTable {
            receiver: PhantomData,
            members: Members::new(members),
        }
    }

    /// The table of the members of two tables, the first's before the second's, for a type
    /// that both take: a type that names a table and has members written in its block.
    /// `#[starlark_value]` writes this. As for [`new`](Self::new), `S` is a power of two that
    /// leaves the table at most half full.
    #[doc(hidden)]
    pub const fn concat<T1, Path1, const A: usize, T2, Path2, const B: usize>(
        first: &MemberTable<T1, [Member; A]>,
        second: &MemberTable<T2, [Member; B]>,
    ) -> MemberTable<T, [Member; S]>
    where
        T1: Accepts<'static, T, Path1>,
        T2: Accepts<'static, T, Path2>,
    {
        MemberTable {
            receiver: PhantomData,
            members: Members::concat(&first.members, &second.members),
        }
    }

    /// The table as the table of the type `X`, which `T` has to take.
    ///
    /// `#[starlark_value(methods = ..)]` writes this. The types are compared without their
    /// lifetimes, which a `static` cannot name.
    #[doc(hidden)]
    pub const fn for_type<'v, X, Path>(&'static self) -> MemberTableRef<X>
    where
        X: ProvidesStaticType<'v>,
        X::StaticType: Sized,
        T: Accepts<'static, X::StaticType, Path>,
    {
        let members: &'static Members = &self.members;
        MemberTableRef(NonNull::from_ref(members), PhantomData)
    }
}

/// The number of slots of `table`, for the type of a table that is put together from two.
#[doc(hidden)]
pub const fn slots<T, const S: usize>(table: &MemberTable<T, [Member; S]>) -> usize {
    let _ = table;
    S
}

/// The table of members of the type `X`, as
/// [`StarlarkType::MEMBERS`](crate::values::StarlarkType::MEMBERS) holds it: one that was
/// found to be for `X` where it was named.
///
/// It is a pointer and not a `&'static Members` because of [`LateMemberTable`]: a reference
/// in a constant would say that the table is never written.
pub struct MemberTableRef<X: ?Sized>(NonNull<Members>, PhantomData<fn(&X)>);

impl<X: ?Sized> Clone for MemberTableRef<X> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<X: ?Sized> Copy for MemberTableRef<X> {}

// SAFETY: It points to a `static`, which is only written as `LateMemberTable::extend` allows.
unsafe impl<X: ?Sized> Send for MemberTableRef<X> {}
// SAFETY: As above.
unsafe impl<X: ?Sized> Sync for MemberTableRef<X> {}

impl<X: ?Sized> MemberTableRef<X> {
    /// The table without the type it is for, as a vtable holds it.
    pub(crate) const fn erased(self) -> ErasedMemberTableRef {
        ErasedMemberTableRef(self.0)
    }

    #[inline(always)]
    pub(crate) fn table(self) -> &'static Members {
        self.erased().table()
    }
}

/// A table of members without the type it is for: what a vtable holds, where the type is the
/// vtable's.
///
/// It is a type of its own and not a [`MemberTableRef`] of a type that stands for "any type":
/// whatever stood in could one day be a type, and its table would then pass for an erased one.
#[derive(Clone, Copy)]
pub(crate) struct ErasedMemberTableRef(NonNull<Members>);

// SAFETY: It points to a `static`, which is only written as `LateMemberTable::extend` allows.
unsafe impl Send for ErasedMemberTableRef {}
// SAFETY: As above.
unsafe impl Sync for ErasedMemberTableRef {}

impl ErasedMemberTableRef {
    #[inline(always)]
    pub(crate) fn table(self) -> &'static Members {
        // SAFETY: It points to a `static`, and a `LateMemberTable` is not written while it is
        // read.
        unsafe { self.0.as_ref() }
    }
}

/// The table of members of a type whose members are declared in crates that depend on the
/// crate of the type, so that it cannot be a constant where the type is defined.
///
/// The table is a `static` with room for `S` members' slots, empty until the tables are added
/// when the program starts. It is read like any other table, with no test for whether it has
/// been filled: before it is, the type has no methods.
///
/// ```ignore
/// pub static FOO_MEMBERS: LateMemberTable<Foo, 64> = LateMemberTable::new();
///
/// #[starlark_value(type = "foo", methods = FOO_MEMBERS)]
/// impl<'v> StarlarkValue<'v> for Foo {}
///
/// // In a crate that depends on the one above:
/// #[starlark_methods]
/// static FOO_METHODS: MemberTable<Foo> = { .. };
///
/// // and as the program starts:
/// unsafe { FOO_MEMBERS.extend(&FOO_METHODS) };
/// ```
///
/// `T` is the type of every member's receiver, as for a [`MemberTable`]: the table becomes the
/// table of a type that `T` takes, and it takes the members of a table whose type takes `T`.
pub struct LateMemberTable<T, const S: usize> {
    receiver: PhantomData<fn(&T)>,
    members: UnsafeCell<Members<[Member; S]>>,
}

// SAFETY: The table is written only by `extend`, whose caller answers for nothing else reading
// or writing it then.
unsafe impl<T, const S: usize> Sync for LateMemberTable<T, S> {}

impl<T, const S: usize> LateMemberTable<T, S> {
    /// An empty table. `S` is a power of two and at least twice the number of members the
    /// table is going to have.
    pub const fn new() -> LateMemberTable<T, S> {
        LateMemberTable {
            receiver: PhantomData,
            members: UnsafeCell::new(Members::of([Member::EMPTY; S], 0)),
        }
    }

    /// The table as the table of the type `X`, which `T` has to take.
    /// `#[starlark_value(methods = ..)]` writes this, as it does for a [`MemberTable`].
    #[doc(hidden)]
    pub const fn for_type<'v, X, Path>(&'static self) -> MemberTableRef<X>
    where
        X: ProvidesStaticType<'v>,
        X::StaticType: Sized,
        T: Accepts<'static, X::StaticType, Path>,
    {
        let table: *mut Members = self.members.get();
        // SAFETY: A pointer to a `static` is not null.
        MemberTableRef(unsafe { NonNull::new_unchecked(table) }, PhantomData)
    }

    /// Adds the members of `members` after the ones the table has. Their receivers are of
    /// this table's type, so the type they are declared for has to take it.
    ///
    /// # Safety
    ///
    /// Nothing reads the table during the call, and no member that was found in it before the
    /// call is used after. Both hold where the program starts, before any Starlark is
    /// evaluated.
    pub unsafe fn extend<T2, Path, const N: usize>(
        &'static self,
        members: &'static MemberTable<T2, [Member; N]>,
    ) where
        T2: Accepts<'static, T, Path>,
    {
        // SAFETY: The caller says that nothing else has access to the table now.
        let table = unsafe { &mut *self.members.get() };
        let mut all = [Member::EMPTY; S];
        let mut len = 0;
        for member in table
            .declared()
            .into_iter()
            .chain(members.members.declared())
        {
            assert!(len < S, "a `LateMemberTable` with too few slots");
            all[len] = *member;
            len += 1;
        }
        *table = Members::of(all, len);
    }
}

impl<S: ?Sized + AsRef<[Member]>> Members<S> {
    /// The members, in the order they were declared.
    pub(crate) fn members(&'static self) -> Vec<&'static Member> {
        self.declared()
    }

    /// The members, in the order they were declared.
    fn declared(&self) -> Vec<&Member> {
        let mut members: Vec<&Member> = self
            .slots
            .as_ref()
            .iter()
            .filter(|member| !matches!(member.kind, MemberKind::Empty))
            .collect();
        members.sort_by_key(|member| member.index);
        members
    }
}

impl Members {
    #[inline(always)]
    fn slot(&'static self, hash: StarlarkHashValue) -> &'static Member {
        let slot = (hash.get().wrapping_mul(self.multiplier) >> self.shift) as usize;
        // SAFETY: `shift` leaves `log2(slots.len())` bits.
        unsafe { self.slots.get_unchecked(slot) }
    }

    /// The member called `name`.
    #[inline(always)]
    pub(crate) fn get(&'static self, name: &Symbol) -> Option<&'static Member> {
        let member = self.slot(name.small_hash());
        // A name of up to sixteen bytes is its length and the two words. An empty slot and
        // a longer name have a `short_len` that no symbol's length is.
        if (member.short_len as usize == name.len() && member.head == name.in_place())
            || (name.len() > 16 && member.name == name.as_str())
        {
            Some(member)
        } else {
            None
        }
    }

    /// The member called `name`, for a name that is not a [`Symbol`].
    #[inline]
    pub(crate) fn get_str(&'static self, name: Hashed<&str>) -> Option<&'static Member> {
        let member = self.slot(name.hash());
        if member.name == *name.key() && !matches!(member.kind, MemberKind::Empty) {
            Some(member)
        } else {
            None
        }
    }

    /// The documentation of a type `ty` that has these members and is documented by `docs`.
    pub(crate) fn documentation(&'static self, docs: Option<&'static str>, ty: Ty) -> DocType {
        DocType::of_members(
            docs,
            self.members()
                .into_iter()
                .map(|member| (member.name(), member.documentation())),
            ty,
        )
    }
}
