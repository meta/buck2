/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The events a BES stream is sent, as the in-daemon sink chose them. The forwarded stream
//! holds every event of the command, most of which a BES server has no use for.

pub fn should_send_event_data(
    data: &buck2_data::buck_event::Data,
    upload_successful_action_events: bool,
    preserve_bazel_logs: bool,
) -> bool {
    use buck2_data::buck_event::Data;

    match data {
        Data::SpanStart(s) => {
            use buck2_data::span_start_event::Data;

            match &s.data {
                Some(Data::Command(..)) => true,
                // Buck2->BuildBuddy OSS integration needs this to capture
                // metadata sourced from buckconfigs.
                Some(Data::CommandCritical(..)) => true,
                // Buck2->BuildBuddy target mapping uses analysis start to
                // synthesize target configured events.
                Some(Data::Analysis(..)) => true,
                Some(
                    Data::ActionExecution(..)
                    | Data::AnalysisStage(..)
                    | Data::ExecutorStage(..)
                    | Data::Load(..),
                ) if preserve_bazel_logs => true,
                None => false,
                _ => false,
            }
        }
        Data::SpanEnd(s) => {
            use buck2_data::span_end_event::Data;

            match &s.data {
                Some(Data::Command(..)) => true,
                Some(Data::ActionExecution(a)) => {
                    if preserve_bazel_logs {
                        return true;
                    }
                    should_send_action_execution(a, upload_successful_action_events)
                }
                Some(Data::Analysis(..)) => preserve_bazel_logs || !false,
                Some(Data::Load(..)) => true,
                Some(Data::CacheUpload(..)) => true,
                Some(Data::DepFileUpload(..)) => true,
                Some(Data::Materialization(..)) => true,
                Some(Data::TestDiscovery(..)) => true,
                Some(Data::TestRun(..)) => true,
                None => false,
                _ => false,
            }
        }
        Data::Instant(i) => {
            use buck2_data::instant_event::Data;

            match i.data {
                Some(Data::BuildGraphInfo(..)) => true,
                // Required by BuildBuddy Buck2 mapping for target/test
                // details and invocation metadata.
                Some(Data::TestDiscovery(..)) => true,
                Some(Data::TestResult(..)) => true,
                // The Bazel converter holds a test run's TestResult and TestSummary until the
                // run's per-test results arrive, and sends whatever is held at this one.
                Some(Data::EndOfTestResults(..)) => true,
                Some(Data::TargetPatterns(..)) => true,
                Some(Data::TargetCfg(..)) => true,
                Some(Data::CommandOptions(..)) => true,
                Some(Data::VersionControlRevision(..)) => true,
                Some(Data::BuckconfigInputValues(..)) => true,
                // Required for BuildBuddy build log rendering.
                Some(Data::ConsoleMessage(..)) => true,
                Some(Data::ConsoleWarning(..)) => true,
                Some(Data::StreamingOutput(..)) => true,
                Some(Data::ActionError(..)) => true,
                Some(Data::DiceStateSnapshot(..)) if preserve_bazel_logs => true,
                Some(Data::RageResult(..)) => true,
                Some(Data::ReSession(..)) => true,
                Some(Data::StructuredError(..)) => true,
                Some(Data::PersistEventLogSubprocess(..)) => true,
                Some(Data::CleanStaleResult(..)) => true,
                Some(Data::ConfigurationCreated(..)) => true,
                Some(Data::DetailedAggregatedMetrics(..)) => true,
                Some(Data::ResourceControlEvent(..)) => true,
                Some(Data::ActionDigestTrace(..)) => true,
                None => false,
                _ => false,
            }
        }
        Data::Record(r) => {
            use buck2_data::record_event::Data;

            match r.data {
                Some(Data::InvocationRecord(..)) => true,
                Some(Data::BuildGraphStats(..)) => true,
                None => false,
            }
        }
    }
}
fn should_send_action_execution(
    action: &buck2_data::ActionExecutionEnd,
    upload_successful_action_events: bool,
) -> bool {
    use buck2_data::ActionExecutionKind;

    if action.failed {
        return true;
    }

    if !upload_successful_action_events {
        return false;
    }

    match ActionExecutionKind::try_from(action.execution_kind) {
        // Those kinds are not used in downstreams.
        Ok(ActionExecutionKind::Simple) => false,
        Ok(ActionExecutionKind::Deferred) => false,
        Ok(ActionExecutionKind::NotSet) => false,
        _ => !matches!((action_has_cache_hit(action), false), (true, true)),
    }
}
fn action_has_cache_hit(action: &buck2_data::ActionExecutionEnd) -> bool {
    for details in action.commands.iter().filter_map(|e| e.details.as_ref()) {
        if get_is_cache_hit(details) {
            return true;
        }
    }
    false
}
fn get_is_cache_hit(details: &buck2_data::CommandExecutionDetails) -> bool {
    use buck2_data::command_execution_kind::Command::RemoteCommand;

    details
        .command_kind
        .as_ref()
        .and_then(|v| {
            v.command.as_ref().map(|v| match v {
                RemoteCommand(remote) => remote.cache_hit,
                _ => false,
            })
        })
        .unwrap_or(false)
}
