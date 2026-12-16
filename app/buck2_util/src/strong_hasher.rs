/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::hash::Hash;
use std::hash::Hasher;
use std::marker::PhantomData;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use allocative::Allocative;
use derivative::Derivative;
use dupe::Clone_;
use dupe::Copy_;
use dupe::Dupe;
use dupe::Dupe_;
use pagable::Pagable;
use pagable::traits::PagableDeserialize;
use pagable::traits::PagableDeserializer;
use pagable::traits::PagableSerialize;
use pagable::traits::PagableSerializer;
use strong_hash::StrongHash;

#[derive(Default)]
pub struct Blake3StrongHasher(blake3::Hasher);

impl Blake3StrongHasher {
    pub fn new() -> Self {
        Self(blake3::Hasher::new())
    }

    pub fn finalize(&self) -> blake3::Hash {
        self.0.finalize()
    }

    pub fn finalize128(&self) -> StrongHash128 {
        StrongHash128(
            self.0.finalize().as_bytes()[..16]
                .try_into()
                .expect("blake3 output should be 32 bytes"),
        )
    }
}

/// 128-bit truncation of a strong hash. Stored as bytes (alignment 1) so that embedding it in a
/// struct adds no padding, unlike a `u128` field which is 16-byte aligned.
#[derive(
    Copy, Clone, Dupe, Debug, Eq, PartialEq, Ord, PartialOrd, Allocative, Pagable
)]
pub struct StrongHash128([u8; 16]);

impl Hash for StrongHash128 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u128(u128::from_le_bytes(self.0));
    }
}

impl StrongHash for StrongHash128 {
    fn strong_hash<H: Hasher>(&self, state: &mut H) {
        state.write(&self.0);
    }
}

impl StrongHash128 {
    pub fn as_u128(self) -> u128 {
        u128::from_le_bytes(self.0)
    }

    /// The 64-bit strong hash of the same content: what `Blake3StrongHasher::finish` returns
    /// for the hasher this was finalized from.
    pub fn prefix64(self) -> u64 {
        (u128::from_be_bytes(self.0) >> 64) as u64
    }
}

/// 128-bit collision-resistant content identity of a `T`. Consider an
/// interned string pointer: you can determine identity within the process by
/// comparing the pointer value, but not identity from process to process. A
/// pointer identity check is strictly cheaper than this, but this is not
/// volatile daemon to daemon. Folding one into an outer strong hash — its
/// `StrongHash` impl — is sound because collision resistance composes.
///
/// Backed by [`StrongHash128`] (alignment 1): embedding one adds no padding.
#[derive(Derivative, Allocative, Clone_, Copy_, Dupe_)]
#[allocative(bound = "")]
#[derivative(
    Debug(bound = ""),
    PartialEq(bound = ""),
    Eq(bound = ""),
    Hash(bound = "")
)]
pub struct ContentIdentity<T: ?Sized>(
    StrongHash128,
    #[derivative(Debug = "ignore")]
    #[allocative(skip)]
    PhantomData<fn() -> T>,
);

impl<T: ?Sized> ContentIdentity<T> {
    /// `hash` must cover all fields of the `T` it identifies, fed through
    /// `StrongHash` (not `Hash`, whose impls may emit cached weak digests).
    pub fn new(hash: StrongHash128) -> Self {
        Self(hash, PhantomData)
    }

    pub fn as_u128(self) -> u128 {
        self.0.as_u128()
    }

    /// See [`StrongHash128::prefix64`].
    pub fn prefix64(self) -> u64 {
        self.0.prefix64()
    }

    pub fn strong_hash128(self) -> StrongHash128 {
        self.0
    }
}

impl<T: ?Sized> StrongHash for ContentIdentity<T> {
    fn strong_hash<H: Hasher>(&self, state: &mut H) {
        state.write_u128(self.as_u128());
    }
}

impl<T: ?Sized> PagableSerialize for ContentIdentity<T> {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        self.0.pagable_serialize(serializer)
    }
}

impl<'de, T: ?Sized> PagableDeserialize<'de> for ContentIdentity<T> {
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        Ok(Self(
            StrongHash128::pagable_deserialize(deserializer)?,
            PhantomData,
        ))
    }
}

/// A [`StrongHash128`] that is set at most once, in the room one takes: an empty one is all
/// zero bits, where a `OnceLock` keeps a flag beside its value.
///
/// So that a hash can never be all zero bits, one bit of it is forced when it is set. `set`
/// returns the hash as kept, and that is the hash to use from then on.
#[derive(Debug, Default, Allocative)]
pub struct OnceStrongHash128 {
    first: AtomicU64,
    /// Never zero once set.
    second: AtomicU64,
}

impl OnceStrongHash128 {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self) -> Option<StrongHash128> {
        // `set` stores this half last, so once it is seen the other half is there too.
        let second = self.second.load(Ordering::Acquire);
        if second == 0 {
            return None;
        }
        let first = self.first.load(Ordering::Relaxed);
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&first.to_le_bytes());
        bytes[8..].copy_from_slice(&second.to_le_bytes());
        Some(StrongHash128(bytes))
    }

    /// Callers that race must set the same hash.
    pub fn set(&self, hash: StrongHash128) -> StrongHash128 {
        let (first, second) = hash.0.split_at(8);
        let first = u64::from_le_bytes(first.try_into().expect("half of 16 bytes"));
        let second = u64::from_le_bytes(second.try_into().expect("half of 16 bytes")) | 1;
        self.first.store(first, Ordering::Relaxed);
        self.second.store(second, Ordering::Release);
        self.get().expect("set above")
    }
}

impl PagableSerialize for OnceStrongHash128 {
    fn pagable_serialize(&self, serializer: &mut dyn PagableSerializer) -> pagable::Result<()> {
        self.get().pagable_serialize(serializer)
    }
}

impl<'de> PagableDeserialize<'de> for OnceStrongHash128 {
    fn pagable_deserialize<D: PagableDeserializer<'de> + ?Sized>(
        deserializer: &mut D,
    ) -> pagable::Result<Self> {
        let once = Self::new();
        if let Some(hash) = Option::<StrongHash128>::pagable_deserialize(deserializer)? {
            once.set(hash);
        }
        Ok(once)
    }
}

// Other than for `usize`/`isize`, this `Hasher` impl only provides `write`
// and `finish` (not the full set of `write_*` forwarding methods). That is
// acceptable here because blake3 is a streaming hash that processes all data
// uniformly through `update`. See the comment on
// `StarlarkHasherSmallPromote` in
// `buck2_build_api/.../provider/callable.rs` for when full forwarding is needed.
impl Hasher for Blake3StrongHasher {
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    // The default implementations hash these at their native width, which
    // would make the hash platform dependent.
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64)
    }

    fn write_isize(&mut self, i: isize) {
        self.write_i64(i as i64)
    }

    fn finish(&self) -> u64 {
        let bytes = self.0.finalize().as_bytes()[..8]
            .try_into()
            .expect("Internal error: hash should be 64 bits");
        u64::from_be_bytes(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix64_is_the_64_bit_strong_hash() {
        let mut hasher = Blake3StrongHasher::new();
        hasher.write(b"some content");
        assert_eq!(hasher.finalize128().prefix64(), hasher.finish());
    }

    #[test]
    fn once_strong_hash_128_keeps_the_hash_it_is_set_to() {
        assert_eq!(
            std::mem::size_of::<OnceStrongHash128>(),
            std::mem::size_of::<StrongHash128>()
        );

        let once = OnceStrongHash128::new();
        assert_eq!(once.get(), None);
        let mut hasher = Blake3StrongHasher::new();
        hasher.write(b"some bytes");
        let kept = once.set(hasher.finalize128());
        assert_eq!(once.get(), Some(kept));
        assert_eq!(once.set(kept), kept, "a kept hash is kept as it is");

        let zero = OnceStrongHash128::new();
        let kept = zero.set(StrongHash128([0; 16]));
        assert_eq!(zero.get(), Some(kept), "a hash of zero bits is still kept");
    }

    #[test]
    fn order_agrees_with_the_order_of_the_64_bit_strong_hash() {
        let hash = |content: &[u8]| {
            let mut hasher = Blake3StrongHasher::new();
            hasher.write(content);
            hasher.finalize128()
        };
        let hashes = [hash(b"a"), hash(b"b"), hash(b"c"), hash(b"d")];
        for a in hashes {
            for b in hashes {
                assert_eq!(a.cmp(&b), a.prefix64().cmp(&b.prefix64()));
            }
        }
    }
}
