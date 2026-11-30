/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Publishes a command's events to a Bazel Build Event Service, such as BuildBuddy.
//!
//! The in-daemon sink of the earlier carry ran this as an `EventSink`. Here it is a library
//! that `buck2-bes-forwarder`, an event forwarding helper, drives from the stream the daemon
//! writes it (see `buck2_event_forwarding`). `bazel_converter` turns Buck2 events into Bazel
//! BEP events, and `bes_client` streams them over `PublishBuildToolEventStream`, retrying from
//! a bounded replay buffer and writing inline files to the CAS.

pub mod bazel_converter;
pub mod bes_client;
pub mod config;
pub mod drain;
pub mod env;
pub mod filter;
