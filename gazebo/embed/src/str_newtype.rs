/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

/// Makes an unsized newtype over `str` (a path type, say) embeddable: it embeds exactly as the
/// `str` does, is built from its owned counterpart or from a reference to itself, and so can be a
/// field, a [`DynSlice`](crate::DynSlice) element or a [`ThinArc`](crate::ThinArc) value.
///
/// `str_newtype!(Name, NameBuf)` requires both to be [`Transparent`](crate::Transparent), `Name`
/// over `str` and `NameBuf` over `String` (or `CompactString`, with the `compact_str` feature),
/// directly or through other such newtypes: derive it on each. A builder reads the string
/// through those wrappers, so nothing of the invoker's runs between sizing a value and filling
/// it. The invariants `Name` keeps about its contents are preserved because every builder starts
/// from a valid `Name` or `NameBuf`.
///
/// `str_newtype!(Name, NameBuf, pagable)` additionally makes `Name` page, given
/// `Name: AsRef<str>`: it serializes as the `str` does, and
/// deserializes as an embedded value (so it can be a field of a `#[embed(derive(Pagable))]`
/// struct) by reading a `NameBuf`, which must deserialize what the `str` serializes. This arm
/// needs the `pagable_dep` feature and a `pagable` dependency.
#[macro_export]
macro_rules! str_newtype {
    ($t:ty, $owned:ty) => {
        const _: () = {
            $crate::__private::assert_str_newtype::<$t>();

            fn as_str(value: &$t) -> &str {
                // SAFETY: `$t` is `repr(transparent)` over `str`, asserted above.
                unsafe { &*(::core::ptr::from_ref(value) as *const str) }
            }

            // SAFETY: `$t` is `repr(transparent)` over `str`, asserted above.
            unsafe impl $crate::Embed for $t {
                type Align = $crate::AlignOf<u8>;
                type Builder = $owned;

                #[inline]
                unsafe fn ptr_from_raw(ptr: *const u8, size: usize) -> *const Self {
                    unsafe { <str as $crate::Embed>::ptr_from_raw(ptr, size) as *const Self }
                }
            }

            // SAFETY: a byte copy of a valid value's string, read the same way to size and to fill.
            unsafe impl $crate::Emplace<$t> for $owned {
                #[inline]
                fn size(&self) -> usize {
                    $crate::Emplace::<str>::size(&$crate::__private::StrBuf::as_str(self))
                }

                #[inline]
                unsafe fn emplace(self, dst: *mut u8) -> usize {
                    unsafe {
                        $crate::Emplace::<str>::emplace(
                            $crate::__private::StrBuf::as_str(&self),
                            dst,
                        )
                    }
                }
            }

            // SAFETY: as above.
            unsafe impl $crate::Emplace<$t> for ::std::boxed::Box<$t> {
                #[inline]
                fn size(&self) -> usize {
                    $crate::Emplace::<str>::size(&as_str(self))
                }

                #[inline]
                unsafe fn emplace(self, dst: *mut u8) -> usize {
                    unsafe { $crate::Emplace::<str>::emplace(as_str(&self), dst) }
                }
            }

            // SAFETY: as above.
            unsafe impl $crate::Emplace<$t> for &$t {
                #[inline]
                fn size(&self) -> usize {
                    $crate::Emplace::<str>::size(&as_str(self))
                }

                #[inline]
                unsafe fn emplace(self, dst: *mut u8) -> usize {
                    unsafe { $crate::Emplace::<str>::emplace(as_str(self), dst) }
                }
            }
        };
    };
    ($t:ty, $owned:ty, pagable) => {
        $crate::str_newtype!($t, $owned);

        impl ::pagable::PagableSerialize for $t {
            #[inline]
            fn pagable_serialize(
                &self,
                serializer: &mut dyn ::pagable::PagableSerializer,
            ) -> ::pagable::Result<()> {
                <str as ::pagable::PagableSerialize>::pagable_serialize(
                    ::core::convert::AsRef::<str>::as_ref(self),
                    serializer,
                )
            }
        }

        impl<'de> $crate::pagable::PagableEmbedDeserialize<'de> for $t {
            type Deserialized = $owned;

            #[inline]
            fn pagable_deserialize_builder<__D: ::pagable::PagableDeserializer<'de> + ?Sized>(
                deserializer: &mut __D,
            ) -> ::pagable::Result<$owned> {
                <$owned as ::pagable::PagableDeserialize<'de>>::pagable_deserialize(deserializer)
            }
        }
    };
}
