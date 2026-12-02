/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::cmp::max;
use std::time::Duration;

use buck2_common::convert::ProstDurationExt;
use buck2_events::BuckEvent;
use buck2_events::span::SpanId;
use buck2_hash::BuckMutMap;

use crate::last_command_execution_kind::get_last_command_execution_time;

/// What an executor stage runs that counts as in progress while the stage is ongoing.
enum InProgress {
    LocalAction,
    RemoteAction,
    RemoteUpload,
}

/// Counts, from a command's events, what an invocation record says of the command. A command
/// emits some of those events for every action, analysis and load. `ActionStats` has the
/// counts of actions by how they ran.
#[derive(Default)]
pub struct InvocationStats {
    /// What is counted so far.
    pub counted: buck2_data::InvocationStats,
    in_progress_actions: u64,
    in_progress_local_actions: u64,
    in_progress_remote_actions: u64,
    in_progress_remote_uploads: u64,
    /// The ongoing executor stages that count as in progress.
    in_progress_stages: BuckMutMap<SpanId, InProgress>,
}

fn started(in_progress: &mut u64, max_in_progress: &mut u64) {
    *in_progress = in_progress.saturating_add(1);
    *max_in_progress = max(*max_in_progress, *in_progress);
}

impl InvocationStats {
    /// Counts `event`, one of the command's events in the order that it emitted them.
    pub fn update(&mut self, event: &BuckEvent) -> buck2_error::Result<()> {
        use buck2_data::buck_event::Data;
        use buck2_data::span_end_event::Data as End;
        use buck2_data::span_start_event::Data as Start;

        self.counted.event_count += 1;
        let time = event.timestamp();

        match event.data() {
            Data::SpanStart(start) => match &start.data {
                Some(Start::ActionExecution(..)) => {
                    self.counted
                        .first_action_execution
                        .get_or_insert(time.into());
                    started(
                        &mut self.in_progress_actions,
                        &mut self.counted.max_in_progress_actions,
                    );
                }
                Some(Start::Analysis(..)) => {
                    self.counted.first_analysis.get_or_insert(time.into());
                }
                Some(Start::Load(..)) => {
                    self.counted
                        .first_build_file_load
                        .get_or_insert(time.into());
                }
                Some(Start::ExecutorStage(stage)) => self.executor_stage_started(stage, event),
                Some(Start::TestDiscovery(..)) => {
                    self.counted.first_test_discovery.get_or_insert(time.into());
                }
                Some(Start::TestRun(..)) => {
                    self.counted.first_test_run.get_or_insert(time.into());
                }
                _ => {}
            },
            Data::SpanEnd(end) => match &end.data {
                Some(End::ActionExecution(action)) => {
                    self.counted.dep_file_db_writes_queued +=
                        action.dep_file_db_writes_queued.unwrap_or_default();
                    self.in_progress_actions = self.in_progress_actions.saturating_sub(1);
                    if action.eligible_for_full_hybrid.unwrap_or_default() {
                        self.counted.eligible_for_full_hybrid = true;
                    }
                    self.counted.last_action_execution_end = Some(time.into());
                    self.counted.exec_time_ms +=
                        get_last_command_execution_time(action).exec_time_ms;
                }
                Some(End::MatchDepFiles(match_dep_files)) => {
                    if let Some(probe_us) = match_dep_files.persisted_probe_us {
                        self.counted.dep_file_db_probes += 1;
                        self.counted.dep_file_db_probe_duration_us += probe_us;
                    }
                    if let Some(fetches) = match_dep_files.persisted_fetches {
                        self.counted.dep_file_db_fetches += fetches;
                        self.counted.dep_file_db_fetch_duration_us +=
                            match_dep_files.persisted_fetch_us.unwrap_or_default();
                    }
                    if match_dep_files.outcome == buck2_data::DepFileLookupOutcome::Persisted as i32
                    {
                        self.counted.dep_file_db_hits += 1;
                    }
                }
                Some(End::CacheUpload(upload)) => {
                    if upload.success {
                        self.counted.cache_upload_count += 1;
                    }
                    self.counted.cache_upload_attempt_count += 1;
                }
                Some(End::DepFileUpload(upload)) => {
                    if upload.success {
                        self.counted.dep_file_upload_count += 1;
                    }
                    self.counted.dep_file_upload_attempt_count += 1;
                }
                Some(End::Materialization(materialization)) => {
                    self.counted.materialization_output_size += materialization.total_bytes;
                    self.counted.materialization_files += materialization.file_count;
                }
                Some(End::Analysis(..)) => self.counted.analysis_count += 1,
                Some(End::Load(..)) => self.counted.load_count += 1,
                Some(End::DiceBlockConcurrentCommand(..) | End::DiceCleanup(..)) => {
                    let waited = &mut self.counted.concurrent_command_blocking_duration;
                    let mut duration = match waited {
                        Some(waited) => waited.try_into_duration()?,
                        None => Duration::ZERO,
                    };
                    if let Some(d) = &end.duration {
                        duration += d.try_into_duration()?;
                    }
                    *waited = duration.try_into().ok();
                }
                Some(End::ExecutorStage(stage)) => {
                    if stage.cache_query_error.is_some() {
                        self.counted.re_action_cache_query_error_count += 1;
                    }
                    let in_progress = event
                        .span_id()
                        .and_then(|span_id| self.in_progress_stages.remove(&span_id));
                    let ended = match in_progress {
                        Some(InProgress::LocalAction) => Some(&mut self.in_progress_local_actions),
                        Some(InProgress::RemoteAction) => {
                            Some(&mut self.in_progress_remote_actions)
                        }
                        Some(InProgress::RemoteUpload) => {
                            Some(&mut self.in_progress_remote_uploads)
                        }
                        None => None,
                    };
                    if let Some(ended) = ended {
                        *ended = ended.saturating_sub(1);
                    }
                }
                _ => {}
            },
            Data::Instant(instant) => {
                if let Some(buck2_data::instant_event::Data::BuildGraphInfo(info)) = &instant.data {
                    self.critical_path(info)?;
                }
            }
            Data::Record(..) => {}
        }
        Ok(())
    }

    fn critical_path(
        &mut self,
        info: &buck2_data::BuildGraphExecutionInfo,
    ) -> buck2_error::Result<()> {
        use buck2_data::critical_path_entry2::Entry;

        let mut duration = Duration::default();
        let mut page_in = Duration::default();
        for node in &info.critical_path2 {
            if let Some(d) = &node.duration {
                let d = d.try_into_duration()?;
                duration += d;
                if matches!(node.entry, Some(Entry::PageIn(_))) {
                    page_in += d;
                }
            }
        }
        self.counted.critical_path_duration = duration.try_into().ok();
        self.counted.critical_path_page_in = page_in.try_into().ok();
        self.counted.critical_path_backend = info.backend_name.clone();
        Ok(())
    }

    fn executor_stage_started(
        &mut self,
        stage: &buck2_data::ExecutorStageStart,
        event: &BuckEvent,
    ) {
        use buck2_data::executor_stage_start::Stage;
        use buck2_data::local_stage;
        use buck2_data::re_stage;

        let Some(span_id) = event.span_id() else {
            return;
        };
        let in_progress = match &stage.stage {
            Some(Stage::Re(re)) => match &re.stage {
                Some(re_stage::Stage::Execute(..)) => InProgress::RemoteAction,
                Some(re_stage::Stage::WorkerUpload(..) | re_stage::Stage::WorkerDownload(..)) => {
                    InProgress::RemoteUpload
                }
                Some(re_stage::Stage::QueueOverQuota(over_quota)) => {
                    let exceeded = &mut self.counted.re_exceeded_quotas;
                    for quota in &over_quota.exceeded_quotas {
                        if !exceeded.contains(quota) {
                            exceeded.push(quota.clone());
                        }
                    }
                    return;
                }
                _ => return,
            },
            Some(Stage::Local(local)) => match &local.stage {
                Some(local_stage::Stage::Execute(..)) => InProgress::LocalAction,
                _ => return,
            },
            _ => return,
        };
        match in_progress {
            InProgress::LocalAction => {
                started(
                    &mut self.in_progress_local_actions,
                    &mut self.counted.max_in_progress_local_actions,
                );
                self.counted
                    .first_command_execution_start
                    .get_or_insert(event.timestamp().into());
            }
            InProgress::RemoteAction => {
                started(
                    &mut self.in_progress_remote_actions,
                    &mut self.counted.max_in_progress_remote_actions,
                );
                self.counted
                    .first_command_execution_start
                    .get_or_insert(event.timestamp().into());
            }
            InProgress::RemoteUpload => started(
                &mut self.in_progress_remote_uploads,
                &mut self.counted.max_in_progress_remote_uploads,
            ),
        }
        self.in_progress_stages.insert(span_id, in_progress);
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use buck2_data::ActionExecutionEnd;
    use buck2_data::ActionExecutionStart;
    use buck2_data::ExecutorStageEnd;
    use buck2_data::ExecutorStageStart;
    use buck2_data::LocalStage;
    use buck2_data::ReStage;
    use buck2_data::SpanEndEvent;
    use buck2_data::SpanStartEvent;
    use buck2_data::buck_event::Data;
    use buck2_wrapper_common::invocation_id::TraceId;
    use dupe::Dupe;

    use super::*;

    struct Events {
        trace_id: TraceId,
        time: SystemTime,
    }

    impl Events {
        fn new() -> Self {
            Self {
                trace_id: TraceId::new(),
                time: SystemTime::UNIX_EPOCH,
            }
        }

        /// An event one second after the last one.
        fn event(&mut self, span: u64, data: Data) -> BuckEvent {
            self.time += Duration::from_secs(1);
            BuckEvent::new(
                self.time,
                self.trace_id.dupe(),
                Some(SpanId::from_u64(span).unwrap()),
                None,
                data,
            )
        }

        fn start(&mut self, span: u64, data: buck2_data::span_start_event::Data) -> BuckEvent {
            self.event(span, SpanStartEvent { data: Some(data) }.into())
        }

        fn end(&mut self, span: u64, data: buck2_data::span_end_event::Data) -> BuckEvent {
            let end = SpanEndEvent {
                data: Some(data),
                ..Default::default()
            };
            self.event(span, end.into())
        }

        fn stage_start(
            &mut self,
            span: u64,
            stage: impl Into<ExecutorStageStartStage>,
        ) -> BuckEvent {
            let stage = ExecutorStageStart {
                stage: Some(stage.into()),
            };
            self.start(span, stage.into())
        }
    }

    type ExecutorStageStartStage = buck2_data::executor_stage_start::Stage;

    fn at(secs: u64) -> Option<prost_types::Timestamp> {
        Some((SystemTime::UNIX_EPOCH + Duration::from_secs(secs)).into())
    }

    #[test]
    fn test_actions_in_progress_and_their_times() -> buck2_error::Result<()> {
        let mut events = Events::new();
        let mut stats = InvocationStats::default();
        let action_end = || Box::new(ActionExecutionEnd::default()).into();

        stats.update(&events.start(1, ActionExecutionStart::default().into()))?;
        stats.update(&events.start(2, ActionExecutionStart::default().into()))?;
        stats.update(&events.end(1, action_end()))?;
        stats.update(&events.start(3, ActionExecutionStart::default().into()))?;
        stats.update(&events.end(2, action_end()))?;
        stats.update(&events.end(3, action_end()))?;

        assert_eq!(stats.counted.event_count, 6);
        assert_eq!(stats.counted.max_in_progress_actions, 2);
        assert_eq!(stats.counted.first_action_execution, at(1));
        assert_eq!(stats.counted.last_action_execution_end, at(6));
        Ok(())
    }

    #[test]
    fn test_executor_stages_in_progress() -> buck2_error::Result<()> {
        let mut events = Events::new();
        let mut stats = InvocationStats::default();
        let local_execute = || LocalStage {
            stage: Some(buck2_data::LocalExecute::default().into()),
        };
        let re = |stage: buck2_data::re_stage::Stage| ReStage { stage: Some(stage) };
        let stage_end = || ExecutorStageEnd::default().into();

        // A stage that does not execute a command is not in progress.
        let queued = LocalStage {
            stage: Some(buck2_data::LocalQueued::default().into()),
        };
        stats.update(&events.stage_start(1, queued))?;
        assert_eq!(stats.counted.first_command_execution_start, None);

        stats.update(&events.stage_start(2, local_execute()))?;
        stats.update(&events.stage_start(3, local_execute()))?;
        stats.update(&events.end(2, stage_end()))?;
        stats.update(&events.stage_start(4, local_execute()))?;
        stats.update(&events.stage_start(5, re(buck2_data::ReExecute::default().into())))?;
        stats.update(&events.stage_start(6, re(buck2_data::ReWorkerUpload::default().into())))?;
        let over_quota = buck2_data::ReQueueOverQuota {
            exceeded_quotas: vec!["quota".to_owned()],
            ..Default::default()
        };
        stats.update(&events.stage_start(7, re(over_quota.into())))?;

        assert_eq!(stats.counted.max_in_progress_local_actions, 2);
        assert_eq!(stats.counted.max_in_progress_remote_actions, 1);
        assert_eq!(stats.counted.max_in_progress_remote_uploads, 1);
        assert_eq!(stats.counted.first_command_execution_start, at(2));
        assert_eq!(stats.counted.re_exceeded_quotas, vec!["quota"]);
        Ok(())
    }

    #[test]
    fn test_counts_of_ended_spans() -> buck2_error::Result<()> {
        let mut events = Events::new();
        let mut stats = InvocationStats::default();
        let upload = |success| buck2_data::CacheUploadEnd {
            success,
            ..Default::default()
        };
        let materialization = buck2_data::MaterializationEnd {
            total_bytes: 10,
            file_count: 3,
            ..Default::default()
        };

        stats.update(&events.end(1, Box::new(upload(true)).into()))?;
        stats.update(&events.end(2, Box::new(upload(false)).into()))?;
        stats.update(&events.end(3, materialization.into()))?;
        stats.update(&events.end(4, buck2_data::AnalysisEnd::default().into()))?;
        stats.update(&events.end(5, buck2_data::LoadBuildFileEnd::default().into()))?;

        assert_eq!(stats.counted.cache_upload_count, 1);
        assert_eq!(stats.counted.cache_upload_attempt_count, 2);
        assert_eq!(stats.counted.materialization_output_size, 10);
        assert_eq!(stats.counted.materialization_files, 3);
        assert_eq!(stats.counted.analysis_count, 1);
        assert_eq!(stats.counted.load_count, 1);
        Ok(())
    }

    #[test]
    fn test_critical_path() -> buck2_error::Result<()> {
        use buck2_data::critical_path_entry2::Entry;

        let mut events = Events::new();
        let mut stats = InvocationStats::default();
        let entry = |secs, entry| buck2_data::CriticalPathEntry2 {
            duration: Some(Duration::from_secs(secs).try_into().unwrap()),
            entry: Some(entry),
            ..Default::default()
        };
        let info = buck2_data::BuildGraphExecutionInfo {
            critical_path2: vec![
                entry(5, Entry::Analysis(Default::default())),
                entry(2, Entry::PageIn(Default::default())),
            ],
            backend_name: Some("backend".to_owned()),
            ..Default::default()
        };
        let instant = buck2_data::InstantEvent {
            data: Some(info.into()),
        };
        stats.update(&events.event(1, instant.into()))?;

        let secs = |seconds| Some(prost_types::Duration { seconds, nanos: 0 });
        assert_eq!(stats.counted.critical_path_duration, secs(7));
        assert_eq!(stats.counted.critical_path_page_in, secs(2));
        assert_eq!(
            stats.counted.critical_path_backend.as_deref(),
            Some("backend")
        );
        Ok(())
    }
}
