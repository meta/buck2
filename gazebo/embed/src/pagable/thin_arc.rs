/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Paging for a [`ThinArc`]'s erased handles.
//!
//! A [`ThinArc`] takes part in pagable's arc protocol while it is typed. An
//! [`ErasedThinArc`](crate::ErasedThinArc) cannot on its own: a reader has to know the value's
//! type to rebuild it, and the erased handle has forgotten it. So the allocation of a type that
//! is [`ThinArcPagable`] carries paging hooks, and the [`ErasedThinArc`] here, made by
//! [`ThinArc::erase_pagable`], uses them to name the value's type in the stream and to refer to
//! the allocation the way the typed handles do. Every handle to one allocation, typed or
//! erased, then pages out once and pages back in sharing one allocation.
//!
//! The reader finds the deserializer for a type by its `type_name`, through a registry that
//! every type ever erased registers itself with when the program loads.

use std::any::type_name;
use std::fmt;
use std::hint::black_box;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::OnceLock;

use allocative::Allocative;
use dupe::Dupe;
use pagable::PagableDeserialize;
use pagable::PagableDeserializer;
use pagable::PagableSerialize;
use pagable::PagableSerializer;
use pagable::arc_erase::ArcEraseDyn;
use pagable::typetag::GenericTypetagAccumulator;
use pagable::typetag::TypetagRegistration;
use pagable::typetag::TypetagRegistry;
use serde::Serialize;

use crate::__private::ThinArcVTableOf;
use crate::ThinArc;
use crate::pagable::ThinArcPagable;
use crate::thin_arc::VTable;
use crate::thin_arc::free;

/// The paging hooks an allocation carries for its erased handles.
pub(crate) struct ThinArcPaging {
    /// The tag a reader looks the value type up by.
    tag: fn() -> &'static str,
    /// A typed handle to the allocation behind an erased one, as pagable's erased view of it,
    /// so that the erased handle takes part in the arc protocol as the typed handles do.
    ///
    /// # Safety
    ///
    /// The erased handle must be to an allocation that carries this vtable.
    typed: unsafe fn(&crate::ErasedThinArc) -> Box<dyn ArcEraseDyn>,
}

impl<T: ?Sized + ThinArcPagable> ThinArcVTableOf<T> {
    /// The vtable with `T`'s paging hooks.
    pub const VTABLE: &'static VTable = &VTable {
        free: free::<T>,
        paging: Some(&ThinArcPaging {
            tag: type_name::<T>,
            typed: typed::<T>,
        }),
    };
}

/// See [`ThinArcPaging::typed`].
unsafe fn typed<T: ?Sized + ThinArcPagable>(erased: &crate::ErasedThinArc) -> Box<dyn ArcEraseDyn> {
    // SAFETY: the caller took `paging` from this allocation's vtable, which is `T`'s, so the
    // value behind `erased` is a `T`.
    Box::new(unsafe { erased.typed_clone::<T>() })
}

impl<T: ?Sized + ThinArcPagable> ThinArc<T> {
    /// Forgets the type, keeping the allocation alive and pageable: the handle pages as one
    /// more handle to the same allocation.
    ///
    /// Fails to compile for a type whose allocations carry no paging hooks. `str` has them, and
    /// so does an `#[embed]` struct that is [`ThinArcPagable`] where it is defined: a generic
    /// one needs the bounds for that on its own parameters.
    pub fn erase_pagable(this: Self) -> ErasedThinArc {
        const {
            assert!(
                T::THIN_ARC_VTABLE.paging.is_some(),
                "embed: `ThinArc::erase_pagable` on a type whose allocations carry no paging hooks"
            )
        }
        // Keep this type's registration anchor, and the record it emits into the program's
        // constructor section, linked into any image that can erase a handle to it.
        black_box(registration_anchor::<T> as extern "C" fn());
        ErasedThinArc(ThinArc::erase(this))
    }
}

/// A [`ThinArc`] whose value type has been forgotten, which still pages: as the value type's
/// tag, then one more handle to the allocation. Made by [`ThinArc::erase_pagable`].
///
/// Derefs to the plain [`ErasedThinArc`](crate::ErasedThinArc) for everything else.
#[repr(transparent)]
pub struct ErasedThinArc(crate::ErasedThinArc);

impl ErasedThinArc {
    fn paging(&self) -> &'static ThinArcPaging {
        self.0
            .vtable()
            .paging
            .expect("`ThinArc::erase_pagable` checked that the allocation carries paging hooks")
    }
}

impl Deref for ErasedThinArc {
    type Target = crate::ErasedThinArc;

    #[inline]
    fn deref(&self) -> &crate::ErasedThinArc {
        &self.0
    }
}

impl Clone for ErasedThinArc {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Dupe for ErasedThinArc {}

impl fmt::Debug for ErasedThinArc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl Allocative for ErasedThinArc {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        self.0.visit(visitor)
    }
}

impl PagableSerialize for ErasedThinArc {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        let paging = self.paging();
        (paging.tag)().serialize(serializer.serde())?;
        // SAFETY: `self.paging()` reads the vtable of this handle's own allocation, so the `T`
        // behind `typed` is the type the allocation was built with.
        let typed = unsafe { (paging.typed)(&self.0) };
        serializer.serialize_arc(&*typed)
    }
}

impl<'de> PagableDeserialize<'de> for ErasedThinArc {
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        Ok(*registry().deserialize_tagged(deserializer.as_dyn())?)
    }
}

/// Registrations pushed by the constructors [`registration_anchor`] emits, one per value type
/// that an image can erase a handle to.
static REGISTRATIONS: GenericTypetagAccumulator<ErasedThinArc> = GenericTypetagAccumulator::new();

/// The tag of every erasable type the program has loaded, with its deserializer.
fn registry() -> &'static TypetagRegistry<ErasedThinArc> {
    static REGISTRY: OnceLock<TypetagRegistry<ErasedThinArc>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        TypetagRegistry::from_inventory_and_generic(std::iter::empty(), REGISTRATIONS.drain())
    })
}

extern "C" fn register<T: ?Sized + ThinArcPagable>() {
    REGISTRATIONS.push(TypetagRegistration {
        tag: type_name::<T>,
        deserialize: |deserializer| {
            Ok(Box::new(ThinArc::erase_pagable(
                ThinArc::<T>::pagable_deserialize(deserializer)?,
            )))
        },
        deserialize_arc_payload: |deserializer| {
            Ok(Arc::new(ThinArc::erase_pagable(
                ThinArc::<T>::pagable_deserialize(deserializer)?,
            )))
        },
    });
}

/// Emits, into the program's constructor section, a call to [`register::<T>`](register) for
/// each `T` this is instantiated for; see [`ThinArc::erase_pagable`].
#[inline(never)]
extern "C" fn registration_anchor<T: ?Sized + ThinArcPagable>() {
    pagable::__pagable_emit_generic_typetag_registration!(register::<T>);
}
