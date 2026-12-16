/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::alloc::Layout;
use std::alloc::alloc;
use std::alloc::dealloc;
use std::alloc::handle_alloc_error;
use std::cmp::Ordering;
use std::fmt;
use std::hash::Hash;
use std::hash::Hasher;
use std::marker::PhantomData;
use std::mem;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::process::abort;
use std::ptr;
use std::ptr::NonNull;
use std::sync::atomic;
use std::sync::atomic::AtomicU32;

use allocative::Allocative;
use allocative::Key;
use dupe::Dupe;

use crate::Embed;
use crate::Emplace;
use crate::alloc::checked_size;

/// What sits in front of the value in a [`ThinArc`] allocation.
///
/// Sixteen bytes aligned to eight whatever the width of a pointer, so that the value sits at one
/// offset for every type and target.
//
// TODO(jtbraun): once the bulk of the type migrations onto `ThinArc` are done, assess whether
// the header should also remember the allocation's pagable `DataKey`, so that a value pages out
// once rather than once per page-out pass.
#[repr(C, align(8))]
pub(crate) struct Header {
    strong: AtomicU32,
    /// The value's size in bytes; the metadata a wide pointer would carry.
    size: u32,
    /// What the allocation knows about its value's type. It is here, rather than known from the
    /// handle's type, so that an [`ErasedThinArc`] can act on what it holds.
    vtable: &'static VTable,
}

/// The per-type functions an allocation carries for the handles that have forgotten its type.
/// A type names its own as [`Embed::THIN_ARC_VTABLE`].
pub struct VTable {
    /// Drops the value and frees the allocation.
    pub(crate) free: unsafe fn(NonNull<Header>),
    /// Paging hooks, for a type whose erased handles page.
    #[cfg(feature = "pagable_dep")]
    pub(crate) paging: Option<&'static crate::pagable::ThinArcPaging>,
}

impl VTable {
    /// The vtable of a `T` that can free itself and nothing more.
    pub const fn plain<T: ?Sized + Embed>() -> Self {
        VTable {
            free: free::<T>,
            #[cfg(feature = "pagable_dep")]
            paging: None,
        }
    }
}

const HEADER_SIZE: usize = mem::size_of::<Header>();
const _: () = assert!(HEADER_SIZE == 16 && mem::align_of::<Header>() == 8);

/// Refcounts above this are treated as a leak gone wrong and abort, as `Arc` does.
const MAX_REFCOUNT: u32 = i32::MAX as u32;

/// A one-word, atomically reference-counted pointer to an embedded value.
///
/// `Arc<T>` to an unsized `T` is two words, because the pointer carries the value's size; a
/// `ThinArc<T>` keeps the size in the allocation next to the count instead. The trade is a
/// dereference that reads the header, no weak references, and a 16-byte header (count, size and
/// a drop function) against `Arc`'s 16 bytes of counts.
///
/// The drop function is what makes [`erase`](Self::erase) possible: an [`ErasedThinArc`] keeps
/// the allocation alive without knowing its type, which is what a small handle to one string or
/// one element inside a larger value needs.
pub struct ThinArc<T: ?Sized + Embed> {
    ptr: NonNull<Header>,
    _marker: PhantomData<T>,
}

// SAFETY: as for `Arc<T>`: the value is shared, so it crosses threads exactly when `T` is both.
unsafe impl<T: ?Sized + Embed + Send + Sync> Send for ThinArc<T> {}
unsafe impl<T: ?Sized + Embed + Send + Sync> Sync for ThinArc<T> {}

fn layout_for<T: ?Sized + Embed>(size: usize) -> Layout {
    const {
        assert!(
            T::ALIGN <= HEADER_SIZE,
            "embed: `ThinArc` values must not be aligned above 16 bytes"
        )
    }
    Layout::from_size_align(HEADER_SIZE + size, 8usize.max(T::ALIGN))
        .expect("embed: value too large")
}

/// Drops the value of type `T` behind `header` and frees the allocation.
///
/// # Safety
///
/// `header` must be a live `ThinArc<T>` allocation whose count has reached zero.
pub(crate) unsafe fn free<T: ?Sized + Embed>(header: NonNull<Header>) {
    unsafe {
        let size = header.as_ref().size as usize;
        let payload = header.as_ptr().cast::<u8>().add(HEADER_SIZE);
        ptr::drop_in_place(T::ptr_from_raw(payload, size) as *mut T);
        dealloc(header.as_ptr().cast::<u8>(), layout_for::<T>(size));
    }
}

/// Builds the value into a fresh [`ThinArc`].
///
/// Panics propagate from the builder; whatever it had written is leaked.
pub fn alloc_thin_arc<T: ?Sized + Embed>(builder: impl Emplace<T>) -> ThinArc<T> {
    struct DeallocOnUnwind {
        ptr: *mut u8,
        layout: Layout,
    }
    impl Drop for DeallocOnUnwind {
        fn drop(&mut self) {
            // SAFETY: allocated below with this layout and not yet handed to a `ThinArc`.
            unsafe { dealloc(self.ptr, self.layout) }
        }
    }

    let size = checked_size(&builder);
    let size32 = u32::try_from(size).expect("embed: value too large for a `ThinArc`");
    let layout = layout_for::<T>(size);
    // SAFETY: the layout has the header's size at least.
    let ptr = unsafe { alloc(layout) };
    let Some(header) = NonNull::new(ptr.cast::<Header>()) else {
        handle_alloc_error(layout);
    };
    let guard = DeallocOnUnwind { ptr, layout };
    // SAFETY: the allocation holds a header followed by `size` bytes aligned to `T::ALIGN`.
    unsafe {
        header.as_ptr().write(Header {
            strong: AtomicU32::new(1),
            size: size32,
            vtable: T::THIN_ARC_VTABLE,
        });
        let written = builder.emplace(ptr.add(HEADER_SIZE));
        assert_eq!(
            written, size,
            "embed: builder wrote a different size than it declared"
        );
    }
    mem::forget(guard);
    ThinArc {
        ptr: header,
        _marker: PhantomData,
    }
}

impl<T: ?Sized + Embed> ThinArc<T> {
    /// Builds the value into a fresh `ThinArc`; [`alloc_thin_arc`] as a constructor.
    pub fn new(builder: impl Emplace<T>) -> Self {
        alloc_thin_arc(builder)
    }

    #[inline]
    fn header(&self) -> &Header {
        // SAFETY: the allocation is alive while any handle to it is.
        unsafe { self.ptr.as_ref() }
    }

    #[inline]
    fn payload(&self) -> *const u8 {
        // SAFETY: the value follows the header in the same allocation.
        unsafe { self.ptr.as_ptr().cast::<u8>().add(HEADER_SIZE) }
    }

    /// A pointer to the value.
    #[inline]
    pub fn as_ptr(this: &Self) -> *const T {
        // SAFETY: the value was emplaced with `size` bytes at `payload`.
        unsafe { T::ptr_from_raw(this.payload(), this.header().size as usize) }
    }

    /// Whether both handles point at the same allocation.
    #[inline]
    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        this.ptr == other.ptr
    }

    /// The number of handles to this allocation, erased ones included.
    #[inline]
    pub fn strong_count(this: &Self) -> usize {
        this.header().strong.load(atomic::Ordering::Acquire) as usize
    }

    /// The offset of `inside` within the value, if it points into it. Lets a small handle to a
    /// part of the value (a string in a list, say) be recovered later from the erased arc.
    pub fn offset_of(this: &Self, inside: *const u8) -> Option<usize> {
        let offset = inside.addr().checked_sub(this.payload().addr())?;
        (offset <= this.header().size as usize).then_some(offset)
    }

    /// Borrows the handle as a [`ThinArcBorrow`].
    #[inline]
    pub fn borrow_arc(this: &Self) -> ThinArcBorrow<'_, T> {
        ThinArcBorrow {
            ptr: this.ptr,
            _marker: PhantomData,
        }
    }

    /// Forgets the type, keeping the allocation alive. The value is reachable again only
    /// through pointers taken before erasing. The value must be `Send + Sync + 'static`: an
    /// erased handle is always both and carries no lifetime for borrowed data.
    ///
    /// ```compile_fail,E0521
    /// use embed::{ErasedThinArc, ThinArc};
    ///
    /// fn erase_borrowed(value: &u8) -> ErasedThinArc {
    ///     ThinArc::erase(ThinArc::<[&u8]>::new(vec![value]))
    /// }
    /// ```
    pub fn erase(this: Self) -> ErasedThinArc
    where
        T: Send + Sync + 'static,
    {
        let ptr = this.ptr;
        mem::forget(this);
        ErasedThinArc { ptr }
    }
}

impl<T: ?Sized + Embed> Deref for ThinArc<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: the value is alive while this handle is.
        unsafe { &*Self::as_ptr(self) }
    }
}

impl<T: ?Sized + Embed> Clone for ThinArc<T> {
    #[inline]
    fn clone(&self) -> Self {
        let old = self.header().strong.fetch_add(1, atomic::Ordering::Relaxed);
        if old > MAX_REFCOUNT {
            abort();
        }
        ThinArc {
            ptr: self.ptr,
            _marker: PhantomData,
        }
    }
}

impl<T: ?Sized + Embed> Dupe for ThinArc<T> {}

impl<T: ?Sized + Embed> Drop for ThinArc<T> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: this handle's count; on zero nothing else refers to the allocation.
        unsafe { release(self.ptr) }
    }
}

/// A borrowed [`ThinArc`]: the same one word, pointing at the value rather than at a handle,
/// and holding no count. `Copy`, and what it dereferences to lives for `'a`, not for a borrow of
/// the `ThinArcBorrow` itself. The counterpart of `triomphe::ArcBorrow`.
pub struct ThinArcBorrow<'a, T: ?Sized + Embed> {
    ptr: NonNull<Header>,
    _marker: PhantomData<&'a ThinArc<T>>,
}

// SAFETY: as for `&ThinArc<T>`.
unsafe impl<T: ?Sized + Embed + Send + Sync> Send for ThinArcBorrow<'_, T> {}
unsafe impl<T: ?Sized + Embed + Send + Sync> Sync for ThinArcBorrow<'_, T> {}

impl<T: ?Sized + Embed> Clone for ThinArcBorrow<'_, T> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized + Embed> Copy for ThinArcBorrow<'_, T> {}

impl<T: ?Sized + Embed> Dupe for ThinArcBorrow<'_, T> {}

impl<'a, T: ?Sized + Embed> ThinArcBorrow<'a, T> {
    /// The handle this borrows, which the lender keeps alive for `'a`.
    #[inline]
    fn arc(self) -> ManuallyDrop<ThinArc<T>> {
        ManuallyDrop::new(ThinArc {
            ptr: self.ptr,
            _marker: PhantomData,
        })
    }

    /// The value, for as long as the borrowed handle lives.
    #[inline]
    pub fn get(&self) -> &'a T {
        // SAFETY: a `ThinArc` to the allocation is alive for `'a`, and so is the value.
        unsafe { &*ThinArc::as_ptr(&self.arc()) }
    }

    /// A new counted handle to the same allocation.
    #[inline]
    pub fn clone_arc(this: &Self) -> ThinArc<T> {
        ThinArc::clone(&this.arc())
    }

    /// Whether both point at the same allocation.
    #[inline]
    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        this.ptr == other.ptr
    }
}

impl<T: ?Sized + Embed> Deref for ThinArcBorrow<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        self.get()
    }
}

impl<T: ?Sized + Embed + fmt::Debug> fmt::Debug for ThinArcBorrow<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// Drops one reference; frees the allocation on the last.
///
/// # Safety
///
/// `header` must be a live allocation that the caller holds one count of.
#[inline]
unsafe fn release(header: NonNull<Header>) {
    unsafe {
        if header
            .as_ref()
            .strong
            .fetch_sub(1, atomic::Ordering::Release)
            == 1
        {
            atomic::fence(atomic::Ordering::Acquire);
            (header.as_ref().vtable.free)(header);
        }
    }
}

impl<T: ?Sized + Embed + fmt::Debug> fmt::Debug for ThinArc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized + Embed + fmt::Display> fmt::Display for ThinArc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

/// Two handles to one allocation are equal without looking at the value, so `T`'s equality must
/// be reflexive.
impl<T: ?Sized + Embed + Eq> PartialEq for ThinArc<T> {
    fn eq(&self, other: &Self) -> bool {
        Self::ptr_eq(self, other) || **self == **other
    }
}

impl<T: ?Sized + Embed + Eq> Eq for ThinArc<T> {}

impl<T: ?Sized + Embed + Eq + PartialOrd> PartialOrd for ThinArc<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        (**self).partial_cmp(&**other)
    }
}

impl<T: ?Sized + Embed + Ord> Ord for ThinArc<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        (**self).cmp(&**other)
    }
}

impl<T: ?Sized + Embed + Hash> Hash for ThinArc<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (**self).hash(state)
    }
}

impl<T: ?Sized + Embed + Allocative> Allocative for ThinArc<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if let Some(mut shared) = visitor.enter_shared(
            Key::new("ptr"),
            mem::size_of::<*const ()>(),
            self.ptr.as_ptr() as *const (),
        ) {
            shared.visit_simple(Key::new("header"), HEADER_SIZE);
            shared.visit_field(Key::new("value"), &**self);
            shared.exit();
        }
        visitor.exit();
    }
}

/// A [`ThinArc`] whose value type has been forgotten: keeps the allocation alive, and knows
/// where the value's bytes are, but not what they are.
///
/// For handles to a part of an embedded value, such as one string in a list of them: the handle
/// stores an `ErasedThinArc` and an offset, and types the bytes itself. Comes from
/// [`ThinArc::erase`].
pub struct ErasedThinArc {
    ptr: NonNull<Header>,
}

// SAFETY: `ThinArc::erase` requires `T: Send + Sync`.
unsafe impl Send for ErasedThinArc {}
unsafe impl Sync for ErasedThinArc {}

impl ErasedThinArc {
    #[inline]
    fn header(&self) -> &Header {
        // SAFETY: the allocation is alive while any handle to it is.
        unsafe { self.ptr.as_ref() }
    }

    /// The first byte of the value.
    #[inline]
    pub fn payload(&self) -> *const u8 {
        // SAFETY: the value follows the header in the same allocation.
        unsafe { self.ptr.as_ptr().cast::<u8>().add(HEADER_SIZE) }
    }

    /// The value's size in bytes.
    #[inline]
    pub fn payload_size(&self) -> usize {
        self.header().size as usize
    }

    /// The bytes of the value at `offset..offset + len`, which must lie within it.
    ///
    /// # Safety
    ///
    /// Those bytes must be initialized and not be mutated while the returned slice lives. The
    /// bytes of a `str` or a `[u8]` in the value qualify; padding does not.
    #[inline]
    pub unsafe fn bytes(&self, offset: usize, len: usize) -> &[u8] {
        assert!(
            offset
                .checked_add(len)
                .is_some_and(|end| end <= self.payload_size())
        );
        // SAFETY: in bounds, and the caller vouches for initialization.
        unsafe { std::slice::from_raw_parts(self.payload().add(offset), len) }
    }

    /// Whether both handles point at the same allocation.
    #[inline]
    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        this.ptr == other.ptr
    }

    /// The number of handles to this allocation, typed ones included.
    #[inline]
    pub fn strong_count(this: &Self) -> usize {
        this.header().strong.load(atomic::Ordering::Acquire) as usize
    }

    /// What the allocation knows about its value's type.
    #[cfg(feature = "pagable_dep")]
    #[inline]
    pub(crate) fn vtable(&self) -> &'static VTable {
        self.header().vtable
    }

    /// A typed handle to the allocation, counted like a clone.
    ///
    /// # Safety
    ///
    /// The allocation must hold a value of type `T`.
    #[cfg(feature = "pagable_dep")]
    pub(crate) unsafe fn typed_clone<T: ?Sized + Embed>(&self) -> ThinArc<T> {
        let old = self.header().strong.fetch_add(1, atomic::Ordering::Relaxed);
        if old > MAX_REFCOUNT {
            abort();
        }
        ThinArc {
            ptr: self.ptr,
            _marker: PhantomData,
        }
    }
}

impl Clone for ErasedThinArc {
    #[inline]
    fn clone(&self) -> Self {
        let old = self.header().strong.fetch_add(1, atomic::Ordering::Relaxed);
        if old > MAX_REFCOUNT {
            abort();
        }
        ErasedThinArc { ptr: self.ptr }
    }
}

impl Dupe for ErasedThinArc {}

impl Drop for ErasedThinArc {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: this handle's count.
        unsafe { release(self.ptr) }
    }
}

impl fmt::Debug for ErasedThinArc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ErasedThinArc")
            .field("ptr", &self.ptr)
            .field("size", &self.payload_size())
            .finish()
    }
}

impl Allocative for ErasedThinArc {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if let Some(mut shared) = visitor.enter_shared(
            Key::new("ptr"),
            mem::size_of::<*const ()>(),
            self.ptr.as_ptr() as *const (),
        ) {
            shared.visit_simple(Key::new("alloc"), HEADER_SIZE + self.payload_size());
            shared.exit();
        }
        visitor.exit();
    }
}
