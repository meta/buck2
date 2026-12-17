/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

pub mod data;
pub mod handle;
pub mod in_memory;
pub mod noop;
#[cfg_attr(not(test), expect(dead_code, reason = "used by the next commit"))]
pub(crate) mod overlap;
pub mod support;
pub mod traits;

pub use overlap::OverlapListLoads;
pub use overlap::as_helper_thread;
pub use overlap::on_helper_thread;
