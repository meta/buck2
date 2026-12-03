/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

pub mod storage {
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "the SQLite backend starts using it in the next change"
        )
    )]
    mod key_filter;
    pub mod sled;
    pub mod sqlite;
}
