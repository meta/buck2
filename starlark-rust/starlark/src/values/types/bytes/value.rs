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

use std::cmp;
use std::cmp::Ordering;
use std::fmt;
use std::fmt::Display;
use std::fmt::Write;
use std::hash::Hash;

use allocative::Allocative;
use derive_more::Display;
use serde::Serialize;
use serde::Serializer;
use starlark_derive::NoSerialize;
use starlark_derive::ProvidesStaticType;
use starlark_derive::starlark_value;
use starlark_map::StarlarkHasher;

use crate as starlark;
use crate::starlark_simple_value;
use crate::values::Heap;
use crate::values::StarlarkValue;
use crate::values::Value;
use crate::values::ValueOf;
use crate::values::index::apply_slice;
use crate::values::index::convert_index;
use crate::values::none::NoneOr;
use crate::values::types::int::view::IntView;
use crate::values::typing::StarlarkIter;

/// The result of calling `type()` on bytes.
pub const BYTES_TYPE: &str = "bytes";

/// An immutable sequence of bytes (integers in range 0–255).
///
/// Values of this type are created via `b"..."` literals or the `bytes()` constructor.
#[derive(
    Clone,
    Debug,
    ProvidesStaticType,
    Allocative,
    pagable::Pagable,
    crate::StarlarkPagableViaPagable
)]
pub struct StarlarkBytes {
    content: Box<[u8]>,
}

starlark_simple_value!(StarlarkBytes);

impl StarlarkBytes {
    /// Create a new bytes value from a byte slice.
    pub fn new(content: &[u8]) -> Self {
        StarlarkBytes {
            content: content.into(),
        }
    }

    /// Create a new bytes value from a `Vec<u8>`, without copying.
    pub fn from_vec(content: Vec<u8>) -> Self {
        StarlarkBytes {
            content: content.into_boxed_slice(),
        }
    }

    /// The raw bytes content.
    pub fn as_bytes(&self) -> &[u8] {
        &self.content
    }

    /// The length in bytes.
    pub fn len(&self) -> usize {
        self.content.len()
    }

    /// Whether the bytes are empty.
    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    /// The bytes `times` times over: `bytes * times` and `times * bytes`.
    fn repeated(&self, times: i32) -> StarlarkBytes {
        let count = cmp::max(0, times) as usize;
        StarlarkBytes::from_vec(self.content.repeat(count))
    }
}

/// Write a non-ASCII Unicode character in bytes repr format.
/// Alphanumeric chars (like "é", "世") are written as-is.
/// Non-alphanumeric chars (control, format, invisible, punctuation) are escaped as \uXXXX / \UXXXXXXXX.
/// This mirrors the `need_escape` logic in `string/repr.rs`.
fn write_non_ascii_char(f: &mut fmt::Formatter<'_>, c: char) -> fmt::Result {
    if c.is_alphanumeric() {
        f.write_char(c)
    } else if (c as u32) <= 0xFFFF {
        write!(f, "\\u{:04x}", c as u32)
    } else {
        write!(f, "\\U{:08x}", c as u32)
    }
}

impl Display for StarlarkBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("b\"")?;
        let content = &self.content;
        let mut i = 0;
        while i < content.len() {
            let byte = content[i];
            if byte < 0x80 {
                match byte {
                    b'"' => f.write_str("\\\"")?,
                    b'\\' => f.write_str("\\\\")?,
                    b'\n' => f.write_str("\\n")?,
                    b'\r' => f.write_str("\\r")?,
                    b'\t' => f.write_str("\\t")?,
                    0x20..=0x7e => f.write_char(byte as char)?,
                    _ => write!(f, "\\x{:02x}", byte)?,
                }
                i += 1;
            } else {
                // A UTF-8 character is at most 4 bytes, so only validate that far;
                // validating the whole remainder for every character is quadratic.
                let end = cmp::min(content.len(), i + 4);
                match std::str::from_utf8(&content[i..end]) {
                    Ok(s) => {
                        let c = s.chars().next().unwrap();
                        write_non_ascii_char(f, c)?;
                        i += c.len_utf8();
                    }
                    Err(e) => {
                        if e.valid_up_to() > 0 {
                            // There's a valid UTF-8 prefix; process just the first char.
                            let valid =
                                std::str::from_utf8(&content[i..i + e.valid_up_to()]).unwrap();
                            let c = valid.chars().next().unwrap();
                            write_non_ascii_char(f, c)?;
                            i += c.len_utf8();
                        } else {
                            // Invalid byte at position i.
                            write!(f, "\\x{:02x}", byte)?;
                            i += 1;
                        }
                    }
                }
            }
        }
        f.write_str("\"")
    }
}

impl Serialize for StarlarkBytes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_bytes(&self.content)
    }
}

#[derive(
    Clone,
    Debug,
    Display,
    NoSerialize,
    ProvidesStaticType,
    Allocative,
    pagable::Pagable,
    crate::StarlarkPagableViaPagable
)]
#[display("{bytes}.elems()")]
struct BytesElems {
    bytes: StarlarkBytes,
}

starlark_simple_value!(BytesElems);

#[starlark_value(type = "bytes.elems")]
impl<'v> StarlarkValue<'v> for BytesElems {
    unsafe fn iterate(this: &Self, heap: Heap<'v>) -> crate::Result<Value<'v>> {
        Ok(heap
            .alloc_tuple_iter(
                this.bytes
                    .as_bytes()
                    .iter()
                    .map(|&b| heap.alloc(i32::from(b))),
            )
            .to_value())
    }
}

/// An immutable sequence of bytes.
///
/// Bytes values are created with `b"..."` literals or the `bytes()` constructor.
/// They support indexing (`b[i]` returns an `int` in 0–255), slicing
/// (`b[i:j]` returns a `bytes`), membership (`x in b`), concatenation (`+`),
/// repetition (`*`), and `len()`.
///
/// ```
/// # starlark::assert::all_true(r#"
/// len(b"abc") == 3
/// b"abc"[0] == 97
/// b"abc"[1:] == b"bc"
/// 97 in b"abc"
/// b"ab" + b"cd" == b"abcd"
/// b"ab" * 2 == b"abab"
/// # "#);
/// ```
#[starlark_value(type = BYTES_TYPE)]
impl<'v> StarlarkValue<'v> for StarlarkBytes {
    /// [bytes](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#bytes
    /// ): construct a bytes value.
    ///
    /// `bytes(x)` converts its argument to a `bytes` value.
    ///
    /// If `x` is already a `bytes` value, the result is `x`.
    ///
    /// If `x` is a string, its UTF-8 encoding is returned.
    ///
    /// If `x` is an iterable of integers (each in 0–255), the bytes are
    /// constructed from those integer values.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// bytes(b"hello") == b"hello"
    /// bytes("hello") == b"hello"
    /// bytes([104, 101, 108, 108, 111]) == b"hello"
    /// # "#);
    /// ```
    #[starlark(constructor)]
    fn bytes(#[starlark(require = pos)] x: Value<'v>, heap: Heap<'v>) -> anyhow::Result<Value<'v>> {
        if StarlarkBytes::from_value(x).is_some() {
            return Ok(x);
        }
        if let Some(s) = x.unpack_str() {
            return Ok(heap.alloc(StarlarkBytes::new(s.as_bytes())).to_value());
        }
        // Try iterating as a sequence of ints
        let mut result = Vec::new();
        let iter = x.iterate(heap).map_err(|_| {
            anyhow::anyhow!(
                "bytes() argument must be bytes, str, or iterable of int, not '{}'",
                x.get_type()
            )
        })?;
        for v in iter {
            match v.unpack_i32() {
                Some(n) if n >= 0 && n <= 255 => result.push(n as u8),
                Some(n) => {
                    return Err(anyhow::anyhow!(
                        "bytes() integer {} is out of range 0..=255",
                        n
                    ));
                }
                None => {
                    return Err(anyhow::anyhow!(
                        "bytes() iterable must contain integers, not '{}'",
                        v.get_type()
                    ));
                }
            }
        }
        Ok(heap.alloc(StarlarkBytes::from_vec(result)).to_value())
    }

    /// repr(b"...") — byte literal syntax.
    fn collect_repr(this: &Self, collector: &mut String) {
        write!(collector, "{}", this).unwrap()
    }

    /// str(b"...") — UTF-8 decode, replacing invalid sequences with U+FFFD.
    fn collect_str(this: &Self, collector: &mut String) {
        collector.push_str(&String::from_utf8_lossy(&this.content))
    }

    fn to_bool(this: &Self) -> bool {
        !this.content.is_empty()
    }

    fn write_hash(this: &Self, hasher: &mut StarlarkHasher) {
        this.content.hash(hasher);
    }

    fn equals(this: &Self, other: &Self) -> bool {
        this.content == other.content
    }

    fn compare(this: &Self, other: &Self) -> Ordering {
        this.content.cmp(&other.content)
    }

    fn length(this: &Self) -> i32 {
        this.content.len() as i32
    }

    /// `bytes[i]` returns the integer value of byte at index `i`.
    fn at(this: &Self, index: i32) -> crate::Result<i32> {
        let i = convert_index(index, this.content.len() as i32)? as usize;
        Ok(this.content[i] as i32)
    }

    /// `bytes[i:j:k]` returns a new bytes object.
    fn slice(
        this: &Self,
        start: NoneOr<i32>,
        stop: NoneOr<i32>,
        stride: NoneOr<i32>,
    ) -> crate::Result<StarlarkBytes> {
        let sliced = apply_slice(
            &this.content,
            start.into_option(),
            stop.into_option(),
            stride.into_option(),
        )?;
        Ok(StarlarkBytes::from_vec(sliced))
    }

    /// `x in bytes`: supports both int (byte value) and bytes (subsequence).
    fn is_in(this: &Self, other: Value<'v>) -> crate::Result<bool> {
        if let Some(n) = other.unpack_i32() {
            if n < 0 || n > 255 {
                return Err(crate::Error::new_other(anyhow::anyhow!(
                    "byte value must be in range 0..=255, got {}",
                    n
                )));
            }
            Ok(this.content.contains(&(n as u8)))
        } else if let Some(other_bytes) = StarlarkBytes::from_value(other) {
            let needle = &other_bytes.content;
            if needle.is_empty() {
                return Ok(true);
            }
            Ok(memchr::memmem::find(&this.content, needle).is_some())
        } else {
            Err(crate::Error::new_other(anyhow::anyhow!(
                "argument to 'in bytes' must be an int or bytes, not '{}'",
                other.get_type()
            )))
        }
    }

    /// `bytes + bytes` — concatenation.
    fn add(this: &Self, other: &Self) -> StarlarkBytes {
        let mut result = Vec::with_capacity(this.content.len() + other.content.len());
        result.extend_from_slice(&this.content);
        result.extend_from_slice(&other.content);
        StarlarkBytes::from_vec(result)
    }

    /// `bytes * n` — repetition.
    fn mul(this: &Self, times: i32) -> StarlarkBytes {
        this.repeated(times)
    }

    fn rmul(this: &Self, times: i32) -> StarlarkBytes {
        this.repeated(times)
    }

    /// [bytes.elems](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#bytes·elems
    /// ): returns an opaque iterable of integer byte values.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// list(b"abc".elems()) == [97, 98, 99]
    /// # "#);
    /// ```
    #[starlark(method)]
    fn elems(
        this: &'v StarlarkBytes,
        heap: Heap<'v>,
    ) -> anyhow::Result<ValueOf<'v, StarlarkIter<IntView<'v>>>> {
        Ok(ValueOf::new(
            heap.alloc(BytesElems {
                bytes: this.clone(),
            })
            .to_value(),
        )
        .expect("a `BytesElems` iterates"))
    }
}
