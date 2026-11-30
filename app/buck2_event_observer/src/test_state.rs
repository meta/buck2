/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use buck2_test_api::data::TestStatus;

#[derive(Default)]
pub struct TestState {
    pub discovered: u64,
    pub pass: u64,
    pub fail: u64,
    pub fatal: u64,
    pub timeout: u64,
    pub skipped: u64,
    pub omitted: u64,
    pub infra_failure: u64,
    pub retry: u64,
    pub unknown: u64,
    pub listing_success: u64,
    pub listing_failed: u64,
}

impl TestState {
    pub(crate) fn update(&mut self, result: &buck2_data::TestResult) -> buck2_error::Result<()> {
        let status = TestStatus::try_from(result.status)?;
        let counter = match status {
            TestStatus::PASS => &mut self.pass,
            TestStatus::FAIL => &mut self.fail,
            TestStatus::FATAL => &mut self.fatal,
            TestStatus::SKIP => &mut self.skipped,
            TestStatus::OMITTED => &mut self.omitted,
            TestStatus::TIMEOUT => &mut self.timeout,
            TestStatus::INFRA_FAILURE => &mut self.infra_failure,
            TestStatus::UNKNOWN => &mut self.unknown,
            TestStatus::RERUN => &mut self.retry,
            TestStatus::LISTING_SUCCESS => &mut self.listing_success,
            TestStatus::LISTING_FAILED => &mut self.listing_failed,
        };
        *counter += 1;

        Ok(())
    }
}
