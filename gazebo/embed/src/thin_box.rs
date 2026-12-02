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
use std::ops::Deref;
use std::ops::DerefMut;
use std::ptr;
use std::ptr::NonNull;

use allocative::Allocative;
use allocative::Key;

use crate::Emplace;
use crate::SelfDescribing;
use crate::alloc::checked_size;

/// A one-word owning pointer to an embedded value.
///
/// `Box<T>` to an unsized `T` is two words, because the pointer carries the value's size; a
/// `ThinBox<T>` holds only the address and reads the size back out of the value, which is why
/// `T` must be [`SelfDescribing`]. The allocation is exactly the value, with no header, so a
/// `ThinBox` converts to and from a `Box` of the same value for free.
pub struct ThinBox<T: ?Sized + SelfDescribing> {
    ptr: NonNull<u8>,
    _marker: PhantomData<T>,
}

// SAFETY: as for `Box<T>`: the value is owned, so the handle moves and shares exactly when `T`
// does.
unsafe impl<T: ?Sized + SelfDescribing + Send> Send for ThinBox<T> {}
unsafe impl<T: ?Sized + SelfDescribing + Sync> Sync for ThinBox<T> {}

/// Builds the value into a fresh [`ThinBox`].
///
/// Zero-sized values do not allocate. Panics propagate from the builder; the allocation is freed
/// but whatever the builder had written into it is leaked.
pub fn alloc_thin_box<T: ?Sized + SelfDescribing>(builder: impl Emplace<T>) -> ThinBox<T> {
    struct DeallocOnUnwind {
        ptr: *mut u8,
        layout: Layout,
    }
    impl Drop for DeallocOnUnwind {
        fn drop(&mut self) {
            if self.layout.size() != 0 {
                // SAFETY: allocated below with this layout and not yet handed to a `ThinBox`.
                unsafe { dealloc(self.ptr, self.layout) }
            }
        }
    }

    let size = checked_size(&builder);
    let layout = Layout::from_size_align(size, T::ALIGN).expect("embed: value too large");
    let ptr = if size == 0 {
        ptr::without_provenance_mut(T::ALIGN)
    } else {
        // SAFETY: `size != 0`.
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            handle_alloc_error(layout);
        }
        ptr
    };
    let guard = DeallocOnUnwind { ptr, layout };
    // SAFETY: `ptr` is valid for `size` bytes with the right alignment.
    let written = unsafe { builder.emplace(ptr) };
    assert_eq!(
        written, size,
        "embed: builder wrote a different size than it declared"
    );
    mem::forget(guard);
    ThinBox {
        // SAFETY: a fresh allocation, or a dangling pointer at the alignment, is never null.
        ptr: unsafe { NonNull::new_unchecked(ptr) },
        _marker: PhantomData,
    }
}

impl<T: ?Sized + SelfDescribing> ThinBox<T> {
    /// Builds the value into a fresh `ThinBox`; [`alloc_thin_box`] as a constructor.
    pub fn new(builder: impl Emplace<T>) -> Self {
        alloc_thin_box(builder)
    }

    /// A pointer to the value.
    #[inline]
    pub fn as_ptr(this: &Self) -> *const T {
        let ptr = this.ptr.as_ptr().cast_const();
        // SAFETY: the allocation holds an initialized value, emplaced with the size it reports.
        unsafe { T::ptr_from_raw(ptr, T::size_at(ptr)) }
    }

    /// The same value behind a wide pointer; no copy.
    pub fn into_box(this: Self) -> Box<T> {
        let ptr = Self::as_ptr(&this) as *mut T;
        mem::forget(this);
        // SAFETY: the allocation's layout is `Layout::for_value` of the value, which is what
        // `Box` frees it with; a zero-sized value has a dangling, aligned pointer, which `Box`
        // does not free.
        unsafe { Box::from_raw(ptr) }
    }
}

impl<T: ?Sized + SelfDescribing> From<Box<T>> for ThinBox<T> {
    /// The same value behind a thin pointer; no copy.
    fn from(value: Box<T>) -> Self {
        let ptr = Box::into_raw(value).cast::<u8>();
        ThinBox {
            // SAFETY: a `Box`'s pointer is never null.
            ptr: unsafe { NonNull::new_unchecked(ptr) },
            _marker: PhantomData,
        }
    }
}

impl<T: ?Sized + SelfDescribing> Deref for ThinBox<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: the value is alive while this handle is.
        unsafe { &*Self::as_ptr(self) }
    }
}

impl<T: ?Sized + SelfDescribing> DerefMut for ThinBox<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`; the handle owns the value, so `&mut self` is exclusive access.
        unsafe { &mut *(Self::as_ptr(self) as *mut T) }
    }
}

impl<T: ?Sized + SelfDescribing> Drop for ThinBox<T> {
    fn drop(&mut self) {
        let ptr = self.ptr.as_ptr();
        // SAFETY: the allocation holds an initialized value; after this nothing refers to it.
        unsafe {
            let size = T::size_at(ptr);
            ptr::drop_in_place(T::ptr_from_raw(ptr, size) as *mut T);
            if size != 0 {
                dealloc(ptr, Layout::from_size_align_unchecked(size, T::ALIGN));
            }
        }
    }
}

impl<T: ?Sized + SelfDescribing> Clone for ThinBox<T>
where
    for<'a> &'a T: Emplace<T>,
{
    fn clone(&self) -> Self {
        alloc_thin_box(&**self)
    }
}

impl<T: ?Sized + SelfDescribing + fmt::Debug> fmt::Debug for ThinBox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized + SelfDescribing + fmt::Display> fmt::Display for ThinBox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&**self, f)
    }
}

impl<T: ?Sized + SelfDescribing + PartialEq> PartialEq for ThinBox<T> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<T: ?Sized + SelfDescribing + Eq> Eq for ThinBox<T> {}

impl<T: ?Sized + SelfDescribing + PartialOrd> PartialOrd for ThinBox<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        (**self).partial_cmp(&**other)
    }
}

impl<T: ?Sized + SelfDescribing + Ord> Ord for ThinBox<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        (**self).cmp(&**other)
    }
}

impl<T: ?Sized + SelfDescribing + Hash> Hash for ThinBox<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (**self).hash(state)
    }
}

impl<T: ?Sized + SelfDescribing + Allocative> Allocative for ThinBox<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut allocative::Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        {
            let mut unique = visitor.enter_unique(Key::new("ptr"), mem::size_of::<*const ()>());
            unique.visit_field(Key::new("value"), &**self);
            unique.exit();
        }
        visitor.exit();
    }
}
