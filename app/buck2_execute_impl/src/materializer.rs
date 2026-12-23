/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The materializer tracks artifacts on disk and coordinates access to their paths in buck-out.
//! Readers request specific contents. If those contents are missing, the materializer retrieves
//! them from another tracked path, the blob store, or the CAS.

pub mod artifact_type;
pub(crate) mod children;
pub(crate) mod clean_stale;
pub mod clean_stale_policy;
pub(crate) mod cleanup_gate;
pub mod config;
pub mod core;
pub(crate) mod entry;
pub(crate) mod index;
pub(crate) mod io_handler;
#[cfg(test)]
pub(crate) mod io_stub;
pub mod symlink_targets;
pub(crate) mod task;
pub(crate) mod tree;
pub(crate) mod tree_structure;

#[cfg(test)]
mod tests;
