/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Records each executed action's direct producers in the event log, for `--log-action-graph`.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use buck2_artifact::actions::key::ActionKey;
use buck2_core::deferred::base_deferred_key::BaseDeferredKey;
use buck2_core::deferred::dynamic::DynamicLambdaResultsKey;
use buck2_core::deferred::key::DeferredHolderKey;
use buck2_core::target::label::label::TargetLabel;
use buck2_data::ToProtoMessage;
use buck2_data::action_graph_alias::Canonical;
use buck2_data::action_graph_footer::Incomplete;
use buck2_data::timing::Micros;
use buck2_events::dispatch::instant_event;
use buck2_hash::BuckDashSet;
use buck2_hash::BuckMutMap;
use buck2_hash::BuckMutSet;
use dice::ActivationData;
use dice::ActivationTracker;
use dice::DiceComputations;
use dice::DiceTransaction;
use dice::DynKey;
use dice::PageInPhase;
use dice::UserComputationData;
use dupe::Dupe;
use futures::FutureExt;

use crate::actions::RegisteredAction;
use crate::actions::calculation::ActionCalculation;
use crate::actions::calculation::BuildKey;
use crate::actions::impls::run_action_knobs::HasRunActionKnobs;
use crate::artifact_groups::ArtifactGroup;
use crate::artifact_groups::TransitiveSetProjectionKey;
use crate::artifact_groups::calculation::EnsureTransitiveSetProjectionKey;
use crate::deferred::calculation::lookup_deferred_holder;

/// The schema of recorded action graphs. What the lambdas of a dynamic output read is written in
/// `ActionGraphLambdaInputs` events. A schema-1 recording does not have it, and a reader that
/// knows only schema 1 would skip those events and still call the graph complete, so a recording
/// with those events says 2.
const ACTION_GRAPH_SCHEMA: u32 = 2;

/// A transitive-set definition bigger than this is split across several events.
///
/// Nothing enforces a limit (these events go only to the client and the event log); splitting
/// only stops one huge tset from becoming an event every log reader must decode whole. Real tsets
/// are far smaller: in recorded builds of buck2 and PyTorch (470K tsets), the biggest was 125 KB
/// and 99.9% were under 4 KB.
const TSET_DEF_BUDGET_BYTES: usize = 4 << 20;

/// Characters of a projection key kept for display.
const DISPLAY_KEY_CHARS: usize = 200;

/// Entries of each kind the definitions walk takes up in one round, which bounds the lookups it
/// runs concurrently, and definitions it writes between yields. Cached lookups complete without
/// suspending, so the walk yields between rounds; on a representative large build 4,096 per round
/// was as fast as 65,536.
const WALK_BATCH: usize = 4096;

/// The action graph recorder's state for one command.
#[derive(Clone, Dupe, Default)]
pub struct GraphRecorder(Arc<RecorderState>);

#[derive(Default)]
struct RecorderState {
    /// The span id of the `ActionExecution` event of each action that ran, so that consumers can
    /// refer to their producers by span.
    producer_spans: Mutex<BuckMutMap<ActionKey, u64>>,
    /// A per-command id for each reused producer that the graph refers to, numbered from 0 in
    /// order of first reference.
    reused_ids: Mutex<BuckMutMap<ActionKey, u64>>,
    /// A per-command id for each transitive-set projection that an action referred to, numbered
    /// from 0 in order of first reference.
    tset_ids: Mutex<BuckMutMap<TransitiveSetProjectionKey, u64>>,
    action_ends: AtomicU64,
    capture: TotalTime,
    tset_def_events: AtomicU64,
    definitions_walk: TotalTime,
    structure_defs: AtomicU64,
    aliases: AtomicU64,
    lambda_inputs: AtomicU64,
    /// Whether the walk after the command found nothing reused among the inputs, direct or
    /// indirect, of the actions that ran.
    nothing_reused: AtomicBool,
    /// What DICE activated in this command, made when the first activation is noted. Each of its
    /// tables allocates in proportion to the machine's CPUs, and a command that does not record
    /// the graph notes no activation.
    activations: OnceLock<Activations>,
}

/// What DICE activated in a command. A reused action or tset that is not here has no action that
/// ran among its inputs, direct or indirect.
#[derive(Default)]
struct Activations {
    /// Reused actions DICE re-checked, and actions bound inside dynamic outputs that it built.
    actions: BuckDashSet<ActionKey>,
    /// Transitive-set projections DICE built or re-checked.
    tsets: BuckDashSet<TransitiveSetProjectionKey>,
}

/// A time that threads add to without a lock. It is kept exact, and rounded only when written.
#[derive(Default)]
struct TotalTime {
    nanos: AtomicU64,
}

impl TotalTime {
    fn add(&self, d: Duration) {
        self.nanos.fetch_add(
            u64::try_from(d.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    fn get(&self) -> Duration {
        Duration::from_nanos(self.nanos.load(Ordering::Relaxed))
    }
}

impl GraphRecorder {
    pub(crate) fn record(&self, action: &ActionKey, span_id: u64) {
        self.0
            .producer_spans
            .lock()
            .expect("poisoned lock")
            .insert(action.dupe(), span_id);
    }

    /// Whether `action` ran in this command.
    fn ran(&self, action: &ActionKey) -> bool {
        self.0
            .producer_spans
            .lock()
            .expect("poisoned lock")
            .contains_key(action)
    }

    /// The per-command id of reused producer `key`, assigning the next one if it has none.
    fn reused_id(&self, key: &ActionKey) -> u64 {
        let mut ids = self.0.reused_ids.lock().expect("poisoned lock");
        let next = ids.len() as u64;
        *ids.entry(key.dupe()).or_insert(next)
    }

    /// The reused producers that actions referred to, with their ids.
    fn referenced_reused(&self) -> Vec<(ActionKey, u64)> {
        self.0
            .reused_ids
            .lock()
            .expect("poisoned lock")
            .iter()
            .map(|(key, id)| (key.dupe(), *id))
            .collect()
    }

    /// The per-command id of `key`, assigning the next one if it has none.
    fn tset_id(&self, key: &TransitiveSetProjectionKey) -> u64 {
        let mut ids = self.0.tset_ids.lock().expect("poisoned lock");
        let next = ids.len() as u64;
        *ids.entry(key.dupe()).or_insert(next)
    }

    /// The transitive-set projections that actions referred to, with their ids.
    fn referenced_tsets(&self) -> Vec<(TransitiveSetProjectionKey, u64)> {
        self.0
            .tset_ids
            .lock()
            .expect("poisoned lock")
            .iter()
            .map(|(key, id)| (key.dupe(), *id))
            .collect()
    }

    /// Wraps `next` to also note which actions and tsets DICE activates in this command.
    pub fn activation_tracker(
        &self,
        next: Arc<dyn ActivationTracker>,
    ) -> Arc<dyn ActivationTracker> {
        Arc::new(NoteActivations {
            recorder: self.dupe(),
            next,
        })
    }

    /// Where activations are noted, made on first use.
    fn noted(&self) -> &Activations {
        self.0.activations.get_or_init(Activations::default)
    }

    fn action_was_activated(&self, key: &ActionKey) -> bool {
        self.0
            .activations
            .get()
            .is_some_and(|noted| noted.actions.contains(key))
    }

    fn tset_was_activated(&self, key: &TransitiveSetProjectionKey) -> bool {
        self.0
            .activations
            .get()
            .is_some_and(|noted| noted.tsets.contains(key))
    }

    /// Counts an action-end event that was written with graph fields.
    pub(crate) fn action_end_written(&self) {
        self.0.action_ends.fetch_add(1, Ordering::Relaxed);
    }

    fn start_event() -> buck2_data::ActionGraphStart {
        buck2_data::ActionGraphStart {
            schema: ACTION_GRAPH_SCHEMA,
        }
    }

    fn footer(&self, incomplete: Option<Incomplete>) -> buck2_data::ActionGraphFooter {
        buck2_data::ActionGraphFooter {
            schema: ACTION_GRAPH_SCHEMA,
            incomplete: incomplete.map(|i| i as i32),
            action_ends: self.0.action_ends.load(Ordering::Relaxed),
            capture_us: Micros::from(self.0.capture.get()).into(),
            tset_def_events: self.0.tset_def_events.load(Ordering::Relaxed),
            definitions_walk_us: Micros::from(self.0.definitions_walk.get()).into(),
            structure_defs: self.0.structure_defs.load(Ordering::Relaxed),
            aliases: self.0.aliases.load(Ordering::Relaxed),
            lambda_inputs: self.0.lambda_inputs.load(Ordering::Relaxed),
            nothing_reused: self.0.nothing_reused.load(Ordering::Relaxed),
        }
    }

    fn write_lambda_inputs(&self, span_id: u64, producers: buck2_data::ActionGraphProducers) {
        instant_event(buck2_data::ActionGraphLambdaInputs {
            span_id,
            producers: Some(producers),
        });
        self.0.lambda_inputs.fetch_add(1, Ordering::Relaxed);
    }

    fn write_alias(&self, key: &ActionKey, canonical: &ActionKey) {
        let canonical_span = self
            .0
            .producer_spans
            .lock()
            .expect("poisoned lock")
            .get(canonical)
            .copied();
        let canonical = match canonical_span {
            Some(span) => Canonical::SpanId(span),
            None => Canonical::ReusedId(self.reused_id(canonical)),
        };
        instant_event(buck2_data::ActionGraphAlias {
            id: self.reused_id(key),
            key: Some(key.as_proto()),
            canonical: Some(canonical),
        });
        self.0.aliases.fetch_add(1, Ordering::Relaxed);
    }

    fn write_structure_def(
        &self,
        key: &ActionKey,
        name: buck2_data::ActionName,
        node: DirectProducers,
    ) {
        instant_event(buck2_data::ActionGraphStructureDef {
            reused_id: self.reused_id(key),
            key: Some(key.as_proto()),
            name: Some(name),
            producers: Some(node.into_proto()),
            inputs_omitted: false,
        });
        self.0.structure_defs.fetch_add(1, Ordering::Relaxed);
    }

    fn write_omitted_structure_def(&self, key: &ActionKey, name: buck2_data::ActionName) {
        instant_event(buck2_data::ActionGraphStructureDef {
            reused_id: self.reused_id(key),
            key: Some(key.as_proto()),
            name: Some(name),
            inputs_omitted: true,
            ..Default::default()
        });
        self.0.structure_defs.fetch_add(1, Ordering::Relaxed);
    }

    fn write_omitted_tset_def(&self, id: u64, key: &TransitiveSetProjectionKey) {
        self.emit_tset_def(buck2_data::TransitiveSetProjectionDef {
            tset_id: id,
            display_key: key.to_string().chars().take(DISPLAY_KEY_CHARS).collect(),
            contents_omitted: true,
            ..Default::default()
        });
    }

    /// Writes the definition of projection `id`, split across events if it is big. Sizes are
    /// estimated, not exact.
    fn write_tset_def(&self, id: u64, key: &TransitiveSetProjectionKey, node: DirectProducers) {
        let mut event = buck2_data::TransitiveSetProjectionDef {
            tset_id: id,
            display_key: key.to_string().chars().take(DISPLAY_KEY_CHARS).collect(),
            ..Default::default()
        };
        let mut producers = buck2_data::ActionGraphProducers::default();
        // Encoded sizes, rounded up: `id` takes at most 11 bytes (a 1-byte tag and a varint of up
        // to 10) and `display_key` adds a tag and a 2-byte length. The producers message and its
        // three lists add a tag and a length of at most 4 bytes each, and each id in a list takes
        // at most 10.
        let mut size = event.display_key.len() + 34;
        let lists: [(
            &[u64],
            fn(&mut buck2_data::ActionGraphProducers) -> &mut Vec<u64>,
        ); 3] = [
            (&node.span_ids, |p| &mut p.span_ids),
            (&node.reused_ids, |p| &mut p.reused_ids),
            (&node.tset_ids, |p| &mut p.tset_ids),
        ];
        for (ids, list) in lists {
            for &item in ids {
                if size + 10 > TSET_DEF_BUDGET_BYTES {
                    event.producers = Some(std::mem::take(&mut producers));
                    self.emit_tset_def(std::mem::replace(
                        &mut event,
                        buck2_data::TransitiveSetProjectionDef {
                            tset_id: id,
                            ..Default::default()
                        },
                    ));
                    size = 31;
                }
                size += 10;
                list(&mut producers).push(item);
            }
        }
        event.producers = Some(producers);
        self.emit_tset_def(event);
    }

    fn emit_tset_def(&self, event: buck2_data::TransitiveSetProjectionDef) {
        instant_event(event);
        self.0.tset_def_events.fetch_add(1, Ordering::Relaxed);
    }
}

/// Notes the actions and tsets DICE activates, then passes every call on to `next` unchanged.
///
/// DICE reports every key it re-checks or computes; a key whose stored version still matches is
/// returned without a report (the `VersionedGraphResult::Match` path of its worker). In a command
/// that has the daemon to itself, nothing such a key depends on, directly or indirectly, was
/// recomputed: no action among its inputs ran, however deep, and the walk after the command needs
/// to read the inputs of only the keys reported here. DICE reports a key only to the command that
/// re-checked it, so a command that shares the daemon with another can miss edges through keys
/// the other re-checked; the log then holds a `ConcurrentCommands` event and `buck2 log graph`
/// doesn't call the graph complete.
struct NoteActivations {
    recorder: GraphRecorder,
    next: Arc<dyn ActivationTracker>,
}

impl ActivationTracker for NoteActivations {
    fn key_activated(
        &self,
        key: &DynKey,
        deps: &mut dyn Iterator<Item = &DynKey>,
        activation_data: ActivationData,
    ) {
        if let Some(BuildKey(action)) = key.downcast_ref::<BuildKey>() {
            // An action that ran is recorded by span; a key bound inside a dynamic output that
            // was built may stand for an action that ran under another key.
            if matches!(activation_data, ActivationData::Reused) || action.holder_key().is_dynamic()
            {
                self.recorder.noted().actions.insert(action.dupe());
            }
        } else if let Some(EnsureTransitiveSetProjectionKey(tset)) =
            key.downcast_ref::<EnsureTransitiveSetProjectionKey>()
        {
            self.recorder.noted().tsets.insert(tset.dupe());
        }
        self.next.key_activated(key, deps, activation_data);
    }

    fn key_paged_in(&self, key: &DynKey, start: Instant, duration: Duration, phase: PageInPhase) {
        self.next.key_paged_in(key, start, duration, phase);
    }
}

/// An action's direct producers, as recorded on its `ActionExecutionEnd`.
#[derive(Debug, Default)]
pub(crate) struct DirectProducers {
    /// Producers that ran in this command, by the span id of their `ActionExecution` event.
    span_ids: Vec<u64>,
    /// Producers that didn't run in this command, because their results were reused, by per-command
    /// id.
    reused_ids: Vec<u64>,
    /// Inputs that arrive through a transitive set, by the projection's per-command id.
    tset_ids: Vec<u64>,
}

impl DirectProducers {
    /// Finds the producers of `inputs`. An input that arrives through a transitive set is
    /// recorded as the projection's id, not expanded.
    pub(crate) fn collect<'a>(
        recorder: &GraphRecorder,
        inputs: impl IntoIterator<Item = &'a ArtifactGroup>,
    ) -> Self {
        let start = Instant::now();
        let result = Self::collect_uncounted(recorder, inputs);
        recorder.0.capture.add(Instant::now() - start);
        result
    }

    /// Like `collect`, without adding the time to the footer's `capture_us`.
    fn collect_uncounted<'a>(
        recorder: &GraphRecorder,
        inputs: impl IntoIterator<Item = &'a ArtifactGroup>,
    ) -> Self {
        let (keys, tsets) = producer_keys(inputs);
        let mut result = DirectProducers::default();
        if !tsets.is_empty() {
            let mut ids = recorder.0.tset_ids.lock().expect("poisoned lock");
            result.tset_ids = tsets
                .into_iter()
                .map(|key| {
                    let next = ids.len() as u64;
                    *ids.entry(key.dupe()).or_insert(next)
                })
                .collect();
            result.tset_ids.sort_unstable();
            result.tset_ids.dedup();
        }
        if !keys.is_empty() {
            let mut reused = Vec::new();
            let spans = recorder.0.producer_spans.lock().expect("poisoned lock");
            for key in keys {
                match spans.get(key) {
                    Some(span_id) => result.span_ids.push(*span_id),
                    None => reused.push(key),
                }
            }
            drop(spans);
            if !reused.is_empty() {
                let mut ids = recorder.0.reused_ids.lock().expect("poisoned lock");
                result.reused_ids = reused
                    .into_iter()
                    .map(|key| {
                        let next = ids.len() as u64;
                        *ids.entry(key.dupe()).or_insert(next)
                    })
                    .collect();
                result.reused_ids.sort_unstable();
            }
        }
        result.span_ids.sort_unstable();
        result
    }

    pub(crate) fn into_proto(self) -> buck2_data::ActionGraphProducers {
        buck2_data::ActionGraphProducers {
            span_ids: self.span_ids,
            reused_ids: self.reused_ids,
            tset_ids: self.tset_ids,
        }
    }
}

/// The producers of `inputs` by action key, and the transitive-set projections among them.
fn producer_keys<'a>(
    inputs: impl IntoIterator<Item = &'a ArtifactGroup>,
) -> (
    BuckMutSet<&'a ActionKey>,
    Vec<&'a TransitiveSetProjectionKey>,
) {
    let mut keys = BuckMutSet::<&ActionKey>::default();
    let mut tsets = Vec::new();
    for input in inputs {
        match input {
            ArtifactGroup::Artifact(artifact) => keys.extend(artifact.action_key()),
            ArtifactGroup::Promise(promise) => keys.extend(
                promise
                    .promise_artifact
                    .get()
                    .and_then(|artifact| artifact.action_key()),
            ),
            ArtifactGroup::TransitiveSetProjection(tset) => tsets.push(&tset.key),
        }
    }
    (keys, tsets)
}

/// Runs a command's `work`, recording the action graph around it if this command records one.
/// `incomplete` says why a successful result still leaves the graph incomplete, or `None`; an
/// error always marks it `BuildFailed`. The start event is written when this is called, not when
/// the returned future is first polled.
pub fn with_graph_recording<T, W, F>(
    ctx: DiceTransaction,
    work: W,
    incomplete: F,
) -> impl Future<Output = buck2_error::Result<T>>
where
    W: Future<Output = buck2_error::Result<T>>,
    F: FnOnce(&T) -> Option<Incomplete>,
{
    // `work` is not awaited inside an `async fn` or `async` block, which would hold it twice and
    // double the future's size. See https://github.com/rust-lang/rust/issues/62958
    let recording = start_recording(&ctx.ctx());
    work.then(async move |result| {
        if recording {
            let incomplete = match &result {
                Ok(value) => incomplete(value),
                Err(_) => Some(Incomplete::BuildFailed),
            };
            finish_recording(&mut ctx.ctx(), incomplete).await;
        }
        result
    })
}

/// Writes the start event if this command records the action graph, and returns whether it does.
fn start_recording(ctx: &DiceComputations<'_>) -> bool {
    let recording = ctx
        .per_transaction_data()
        .get_run_action_knobs()
        .log_action_graph;
    if recording {
        instant_event(GraphRecorder::start_event());
    }
    recording
}

/// What a lambda waited for before it ran: the artifacts it read, and what each lambda that created
/// it, or whose value it read, waited for in turn.
async fn lambda_inputs(
    ctx: &mut DiceComputations<'_>,
    lambda: &DynamicLambdaResultsKey,
) -> buck2_error::Result<Vec<ArtifactGroup>> {
    let mut inputs = Vec::new();
    let mut seen = BuckMutSet::default();
    let mut todo = vec![lambda.dupe()];
    while let Some(lambda) = todo.pop() {
        if !seen.insert(lambda.dupe()) {
            continue;
        }
        let creator = lookup_deferred_holder(ctx, lambda.holder_key()).await?;
        let read = creator
            .analysis_values()?
            .analysis_storage()?
            .value()
            .lambda_params
            .dynamic_lambda_inputs(&lambda)?;
        inputs.extend(read.artifacts.into_iter().map(ArtifactGroup::Artifact));
        todo.extend(read.value_lambdas);
        if let DeferredHolderKey::DynamicLambda(parent) = lambda.holder_key() {
            todo.push((**parent).dupe());
        }
    }
    Ok(inputs)
}

/// What the lambdas of the dynamic output that created `action` read; empty for an action that
/// analysis created.
async fn action_lambda_inputs(
    ctx: &mut DiceComputations<'_>,
    action: &ActionKey,
) -> buck2_error::Result<Vec<ArtifactGroup>> {
    match action.holder_key() {
        DeferredHolderKey::DynamicLambda(lambda) => lambda_inputs(ctx, lambda).await,
        DeferredHolderKey::Base(_) => Ok(Vec::new()),
    }
}

/// Ends a command that records the action graph: writes the definitions the graph refers to, then
/// the footer.
async fn finish_recording(ctx: &mut DiceComputations<'_>, incomplete: Option<Incomplete>) {
    let recorder = ctx.per_transaction_data().get_graph_recorder().dupe();
    let finished = write_graph_definitions(ctx, &recorder).await;
    let incomplete = incomplete.or((!finished).then_some(Incomplete::UnfinishedWalk));
    instant_event(recorder.footer(incomplete));
}

/// After the command, writes what each action that ran and that a dynamic output created waited
/// for through its lambdas, then defines what the actions that ran refer to. Below a node means
/// among its inputs, direct or indirect. Reused actions and tsets (transitive-set projections)
/// with an action that ran somewhere below them get a full definition: they can be on a path
/// between two actions that ran, so the critical path needs their edges. The others that a ran
/// action or a full definition refers to get a definition without their inputs: nothing below
/// them ran in this command, so they can't change its critical path. The walk reads the inputs of
/// only the reused actions and tsets DICE activated in this command; it looks the others up only
/// for their names. Nothing is written when no action ran. Returns `false` if something could not
/// be read, in which case it stays undefined.
async fn write_graph_definitions(ctx: &mut DiceComputations<'_>, recorder: &GraphRecorder) -> bool {
    if recorder.0.action_ends.load(Ordering::Relaxed) == 0 {
        return true;
    }
    let start = Instant::now();
    // First, since what the lambdas read can refer to reused actions and tsets that need defining.
    let lambdas_written = write_ran_lambda_inputs(ctx, recorder).await;
    let mut graph = ReusedGraph::default();
    let mut seeds = Vec::new();
    for (key, _) in recorder.referenced_reused() {
        if !recorder.ran(&key) {
            seeds.push(graph.action_node(&key));
        }
    }
    let mut referenced = recorder.referenced_tsets();
    referenced.sort_unstable_by_key(|(_, id)| *id);
    for (key, id) in referenced {
        seeds.push(graph.tset_node(&key, id));
    }
    let explored = graph.explore(ctx, recorder).await;
    recorder
        .0
        .nothing_reused
        .store(explored && graph.nothing_reused(), Ordering::Relaxed);
    let written = graph.write(ctx, recorder, &seeds).await;
    recorder.0.definitions_walk.add(Instant::now() - start);
    lambdas_written && explored && written
}

/// Writes an `ActionGraphLambdaInputs` for each action that ran and that a dynamic output created
/// whose lambdas read anything. Returns `false` if what some lambda read could not be looked up.
async fn write_ran_lambda_inputs(ctx: &mut DiceComputations<'_>, recorder: &GraphRecorder) -> bool {
    let mut by_lambda = BuckMutMap::<DynamicLambdaResultsKey, Vec<u64>>::default();
    for (key, span) in recorder
        .0
        .producer_spans
        .lock()
        .expect("poisoned lock")
        .iter()
    {
        if let DeferredHolderKey::DynamicLambda(lambda) = key.holder_key() {
            by_lambda.entry((**lambda).dupe()).or_default().push(*span);
        }
    }
    let mut lambdas: Vec<_> = by_lambda.into_iter().collect();
    lambdas.sort_by(|(a, _), (b, _)| owning_target(a.owner()).cmp(&owning_target(b.owner())));

    let mut finished = true;
    let mut lambdas = lambdas.into_iter();
    loop {
        let chunk: Vec<_> = lambdas.by_ref().take(WALK_BATCH).collect();
        if chunk.is_empty() {
            return finished;
        }
        tokio::task::yield_now().await;
        let fetched = ctx
            .compute_join(chunk, async |ctx, (lambda, spans)| {
                let inputs = lambda_inputs(ctx, &lambda).await;
                (lambda, spans, inputs)
            })
            .await;
        for (lambda, mut spans, inputs) in fetched {
            let inputs = match inputs {
                Ok(inputs) => inputs,
                Err(e) => {
                    tracing::debug!("Could not look up what dynamic output `{lambda}` read: {e:#}");
                    finished = false;
                    continue;
                }
            };
            if inputs.is_empty() {
                continue;
            }
            let producers = DirectProducers::collect_uncounted(recorder, &inputs).into_proto();
            spans.sort_unstable();
            for span in spans {
                recorder.write_lambda_inputs(span, producers.clone());
            }
        }
    }
}

/// A reused action or tset below the actions that ran.
enum Node {
    /// Found, not looked up yet.
    Pending,
    Unreadable,
    /// A reused action that DICE activated in this command: the walk reads its inputs.
    Action(Arc<RegisteredAction>),
    /// A reused action that DICE didn't activate: no action among its inputs, direct or indirect,
    /// ran, so the walk doesn't read them.
    Untouched(ActionKey),
    /// A transitive-set projection, with its per-command id.
    Tset {
        key: TransitiveSetProjectionKey,
        id: u64,
    },
    /// A key bound inside a dynamic output. Its one child is the node of the action that produced
    /// the output, unless that action ran. Boxed: two keys would double the size of every node.
    Alias(Box<Alias>),
}

struct Alias {
    key: ActionKey,
    canonical: ActionKey,
}

buck2_util::size_assert::words_of_type!(Node, 6);

/// The reused part of the graph reachable from the actions that ran.
#[derive(Default)]
struct ReusedGraph {
    nodes: Vec<Node>,
    /// Whether an action that ran produced one of the node's inputs or something its lambdas read,
    /// or, for an alias, whether the action it stands for ran.
    ran_input: Vec<bool>,
    /// Each node's children, as a start and end index into `edges`.
    child_ranges: Vec<(u32, u32)>,
    edges: Vec<u32>,
    action_nodes: BuckMutMap<ActionKey, u32>,
    tset_nodes: BuckMutMap<u64, u32>,
    /// What the lambdas of each reused action that a dynamic output created read, when they read
    /// anything. Part of the action's definition, as the action could not start before they were
    /// built.
    lambda_inputs: BuckMutMap<ActionKey, Vec<ArtifactGroup>>,
    pending_actions: VecDeque<(ActionKey, u32)>,
    pending_tsets: VecDeque<(TransitiveSetProjectionKey, u64, u32)>,
    /// Whether the walk did not read the contents of some tset, because DICE did not activate it.
    /// Reused actions can be among the producers of such a tset's contents.
    left_a_tset_alone: bool,
}

impl ReusedGraph {
    fn add(&mut self) -> u32 {
        let node = self.nodes.len() as u32;
        self.nodes.push(Node::Pending);
        self.ran_input.push(false);
        self.child_ranges.push((0, 0));
        node
    }

    fn action_node(&mut self, key: &ActionKey) -> u32 {
        if let Some(node) = self.action_nodes.get(key) {
            return *node;
        }
        let node = self.add();
        self.action_nodes.insert(key.dupe(), node);
        self.pending_actions.push_back((key.dupe(), node));
        node
    }

    fn tset_node(&mut self, key: &TransitiveSetProjectionKey, id: u64) -> u32 {
        if let Some(node) = self.tset_nodes.get(&id) {
            return *node;
        }
        let node = self.add();
        self.tset_nodes.insert(id, node);
        self.pending_tsets.push_back((key.dupe(), id, node));
        node
    }

    fn children(&self, node: u32) -> &[u32] {
        let (start, end) = self.child_ranges[node as usize];
        &self.edges[start as usize..end as usize]
    }

    fn set_children(&mut self, node: u32, children: Vec<u32>) {
        let start = self.edges.len() as u32;
        self.edges.extend(children);
        self.child_ranges[node as usize] = (start, self.edges.len() as u32);
    }

    /// Records which of `node`'s inputs ran, and a child for each reused producer and tset.
    fn set_inputs(&mut self, recorder: &GraphRecorder, node: u32, inputs: &[ArtifactGroup]) {
        let (keys, tsets) = producer_keys(inputs);
        let mut ran_input = false;
        let mut reused = Vec::with_capacity(keys.len());
        let spans = recorder.0.producer_spans.lock().expect("poisoned lock");
        for key in keys {
            if spans.contains_key(key) {
                ran_input = true;
            } else {
                reused.push(key);
            }
        }
        drop(spans);
        let mut children = Vec::with_capacity(reused.len() + tsets.len());
        for key in reused {
            children.push(self.action_node(key));
        }
        for tset in tsets {
            let id = recorder.tset_id(tset);
            children.push(self.tset_node(tset, id));
        }
        self.ran_input[node as usize] = ran_input;
        self.set_children(node, children);
    }

    /// The next round of `explore`: up to `WALK_BATCH` entries off the front of `pending`. Every
    /// entry counts, whether or not it turns out to need a lookup, so that a long run of entries
    /// that need none is not all handled between two yields.
    fn take_round<T>(pending: &mut VecDeque<T>) -> Vec<T> {
        let round = pending.len().min(WALK_BATCH);
        pending.drain(..round).collect()
    }

    /// Looks up every pending node and what it leads to, concurrently in batches.
    async fn explore(&mut self, ctx: &mut DiceComputations<'_>, recorder: &GraphRecorder) -> bool {
        let mut finished = true;
        loop {
            // Cached lookups complete without suspending, so without this a large walk would hold
            // its executor thread for its whole length and delay cancellation.
            tokio::task::yield_now().await;
            if self.pending_actions.is_empty() && self.pending_tsets.is_empty() {
                return finished;
            }
            let mut actions = Vec::new();
            for (key, node) in Self::take_round(&mut self.pending_actions) {
                if !matches!(self.nodes[node as usize], Node::Pending) {
                    continue;
                }
                if recorder.action_was_activated(&key) {
                    actions.push((key, node));
                } else {
                    self.nodes[node as usize] = Node::Untouched(key);
                }
            }
            let mut tsets = Vec::new();
            for (key, id, node) in Self::take_round(&mut self.pending_tsets) {
                if recorder.tset_was_activated(&key) {
                    tsets.push((key, id, node));
                } else {
                    // DICE didn't activate it, so no action that produced any of its contents,
                    // direct or indirect, ran: it keeps no children and is written without them.
                    self.nodes[node as usize] = Node::Tset { key, id };
                    self.left_a_tset_alone = true;
                }
            }

            let fetched_actions = ctx
                .compute_join(actions, async |ctx, (key, node)| {
                    let action = ActionCalculation::get_action(ctx, &key).await;
                    let lambda_inputs = match &action {
                        // An alias of an action that ran needs neither its inputs nor what its
                        // lambdas read.
                        Ok(action) if action.key() != &key && recorder.ran(action.key()) => {
                            Ok(Vec::new())
                        }
                        Ok(action) => action_lambda_inputs(ctx, action.key()).await,
                        Err(_) => Ok(Vec::new()),
                    };
                    (key, node, action, lambda_inputs)
                })
                .await;
            let fetched_tsets = ctx
                .compute_join(tsets, async |ctx, (key, id, node)| {
                    let sub_inputs = match key.key.lookup(ctx).await {
                        Ok(tset) => tset.by_ref(|s| s.get_projection_sub_inputs(key.projection)),
                        Err(e) => Err(e),
                    };
                    (key, id, node, sub_inputs)
                })
                .await;

            for (key, node, action, lambda_inputs) in fetched_actions {
                // An alias earlier in this round may have resolved the node already.
                if !matches!(self.nodes[node as usize], Node::Pending) {
                    continue;
                }
                let action = match action {
                    Ok(action) => action,
                    Err(e) => {
                        tracing::debug!("Could not look up reused action `{key}`: {e:#}");
                        self.nodes[node as usize] = Node::Unreadable;
                        finished = false;
                        continue;
                    }
                };
                // Before reading the inputs, which walks the whole command line: on a cold build
                // nearly every alias stands for an action that ran, and nothing uses its inputs.
                // Reading them anyway was a third of the walk on a large build.
                if action.key() != &key && recorder.ran(action.key()) {
                    self.ran_input[node as usize] = true;
                    let canonical = action.key().dupe();
                    self.nodes[node as usize] = Node::Alias(Box::new(Alias { key, canonical }));
                    continue;
                }
                // The node of the action itself: this node, or for an alias of a reused action
                // the node the alias leads to. Whichever lookup gets to an action first reads
                // its inputs, and the others, such as a second alias of the action, don't.
                let canonical = (action.key() != &key).then(|| action.key().dupe());
                let target = match &canonical {
                    Some(canonical) => self.action_node(canonical),
                    None => node,
                };
                if matches!(self.nodes[target as usize], Node::Pending) {
                    let mut inputs = match action.inputs() {
                        Ok(inputs) => inputs,
                        Err(e) => {
                            tracing::debug!("Could not get inputs of reused action `{key}`: {e:#}");
                            self.nodes[node as usize] = Node::Unreadable;
                            finished = false;
                            continue;
                        }
                    };
                    // Without what its lambdas read, the action is still defined from its own
                    // inputs, and the graph is marked incomplete.
                    match lambda_inputs {
                        Ok(lambda_inputs) if !lambda_inputs.is_empty() => {
                            inputs.to_mut().extend(lambda_inputs.iter().cloned());
                            self.lambda_inputs
                                .insert(action.key().dupe(), lambda_inputs);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::debug!(
                                "Could not look up what `{key}`'s dynamic output read: {e:#}"
                            );
                            finished = false;
                        }
                    }
                    self.set_inputs(recorder, target, &inputs);
                    drop(inputs);
                    self.nodes[target as usize] = Node::Action(action);
                }
                if let Some(canonical) = canonical {
                    self.set_children(node, vec![target]);
                    self.nodes[node as usize] = Node::Alias(Box::new(Alias { key, canonical }));
                }
            }
            for (key, id, node, sub_inputs) in fetched_tsets {
                match sub_inputs {
                    Ok(sub_inputs) => {
                        self.set_inputs(recorder, node, &sub_inputs);
                        self.nodes[node as usize] = Node::Tset { key, id };
                    }
                    Err(e) => {
                        tracing::debug!("Could not define transitive set `{key}`: {e:#}");
                        self.nodes[node as usize] = Node::Unreadable;
                        finished = false;
                    }
                }
            }
        }
    }

    /// Whether everything below the actions that ran also ran in this command: the walk found no
    /// reused action, and read the contents of every tset, so none is hidden in a tset it left
    /// alone. A tset that is written without its contents then has no built file below it, so a
    /// reader can take the graph for the whole graph below the actions that ran.
    fn nothing_reused(&self) -> bool {
        !self.left_a_tset_alone
            && self.nodes.iter().all(|node| match node {
                // An alias of a reused action has that action as a node of its own.
                Node::Tset { .. } | Node::Alias(_) => true,
                Node::Action(_) | Node::Untouched(_) | Node::Pending | Node::Unreadable => false,
            })
    }

    /// Writes the definitions: full for nodes with a ran action below, inputs omitted for the rest
    /// that a ran action (`seeds` are what they refer to) or a full definition refers to. Aliases
    /// are followed to the action they stand for.
    async fn write(
        &self,
        ctx: &mut DiceComputations<'_>,
        recorder: &GraphRecorder,
        seeds: &[u32],
    ) -> bool {
        let below = marked_below(&self.ran_input, |node| self.children(node as u32));
        let mut referenced = vec![false; self.nodes.len()];
        let mut todo = seeds.to_vec();
        while let Some(node) = todo.pop() {
            if std::mem::replace(&mut referenced[node as usize], true) {
                continue;
            }
            if below[node as usize] || matches!(self.nodes[node as usize], Node::Alias(_)) {
                todo.extend(self.children(node));
            }
        }

        let mut aliases = Vec::new();
        let mut full_actions = Vec::new();
        let mut omitted_actions = Vec::new();
        let mut untouched = Vec::new();
        let mut full_tsets = Vec::new();
        let mut omitted_tsets = Vec::new();
        for (node, full) in below
            .iter()
            .enumerate()
            .filter(|(node, _)| referenced[*node])
        {
            match &self.nodes[node] {
                Node::Alias(alias) => aliases.push((alias.key.dupe(), alias.canonical.dupe())),
                Node::Action(action) if *full => full_actions.push(action),
                Node::Action(action) => {
                    omitted_actions.push((action.key().dupe(), action_name(action)))
                }
                Node::Untouched(key) => untouched.push(key.dupe()),
                Node::Tset { key, id } if *full => full_tsets.push((key.dupe(), *id)),
                Node::Tset { key, id } => omitted_tsets.push((key, *id)),
                Node::Pending | Node::Unreadable => {}
            }
        }

        // Untouched actions are looked up only for their names. One bound inside a dynamic output
        // still gets an alias to the action it stands for, defined without inputs unless the walk
        // already defines it or it ran.
        let mut finished = true;
        let mut named_canonicals = BuckMutSet::default();
        for round in untouched.chunks(WALK_BATCH) {
            // In rounds, as the rest of the walk: these lookups don't suspend either.
            tokio::task::yield_now().await;
            let named = ctx
                .compute_join(round.to_vec(), async |ctx, key| {
                    let action = ActionCalculation::get_action(ctx, &key).await;
                    (key, action)
                })
                .await;
            for (key, action) in named {
                let action = match action {
                    Ok(action) => action,
                    Err(e) => {
                        tracing::debug!("Could not look up reused action `{key}`: {e:#}");
                        finished = false;
                        continue;
                    }
                };
                if action.key() == &key {
                    omitted_actions.push((key, action_name(&action)));
                    continue;
                }
                let canonical = action.key().dupe();
                let defined = self
                    .action_nodes
                    .get(&canonical)
                    .is_some_and(|node| referenced[*node as usize]);
                if !defined
                    && !recorder.ran(&canonical)
                    && named_canonicals.insert(canonical.dupe())
                {
                    omitted_actions.push((canonical.dupe(), action_name(&action)));
                }
                aliases.push((key, canonical));
            }
        }

        // Definitions from nearby targets share most of their bytes, so each kind is written in
        // target order, which makes the event log compress better.
        aliases.sort_by(|(a, _), (b, _)| owning_target(a.owner()).cmp(&owning_target(b.owner())));
        full_actions.sort_by(|a, b| owning_target(a.owner()).cmp(&owning_target(b.owner())));
        omitted_actions
            .sort_by(|(a, _), (b, _)| owning_target(a.owner()).cmp(&owning_target(b.owner())));
        full_tsets.sort_by(|(a, _), (b, _)| tset_owner(a).cmp(&tset_owner(b)));
        omitted_tsets.sort_by(|(a, _), (b, _)| tset_owner(a).cmp(&tset_owner(b)));

        // Writing an event doesn't suspend either, so each kind is written in chunks with a yield
        // between them.
        for chunk in aliases.chunks(WALK_BATCH) {
            tokio::task::yield_now().await;
            for (key, canonical) in chunk {
                recorder.write_alias(key, canonical);
            }
        }
        for chunk in full_actions.chunks(WALK_BATCH) {
            tokio::task::yield_now().await;
            for action in chunk {
                match action.inputs() {
                    Ok(inputs) => {
                        let lambda_inputs = self.lambda_inputs.get(action.key());
                        let node = DirectProducers::collect_uncounted(
                            recorder,
                            inputs.iter().chain(lambda_inputs.into_iter().flatten()),
                        );
                        recorder.write_structure_def(action.key(), action_name(action), node);
                    }
                    Err(e) => {
                        tracing::debug!(
                            "Could not get inputs of reused action `{}`: {e:#}",
                            action.key()
                        );
                        finished = false;
                    }
                }
            }
        }
        for (i, (key, name)) in omitted_actions.into_iter().enumerate() {
            if i.is_multiple_of(WALK_BATCH) {
                tokio::task::yield_now().await;
            }
            recorder.write_omitted_structure_def(&key, name);
        }
        for chunk in omitted_tsets.chunks(WALK_BATCH) {
            tokio::task::yield_now().await;
            for (key, id) in chunk {
                recorder.write_omitted_tset_def(*id, key);
            }
        }
        for chunk in full_tsets.chunks(WALK_BATCH) {
            tokio::task::yield_now().await;
            let fetched_tsets = ctx
                .compute_join(chunk.to_vec(), async |ctx, (key, id)| {
                    let sub_inputs = match key.key.lookup(ctx).await {
                        Ok(tset) => tset.by_ref(|s| s.get_projection_sub_inputs(key.projection)),
                        Err(e) => Err(e),
                    };
                    (key, id, sub_inputs)
                })
                .await;
            for (key, id, sub_inputs) in fetched_tsets {
                match sub_inputs {
                    Ok(sub_inputs) => {
                        let node = DirectProducers::collect_uncounted(recorder, &sub_inputs);
                        recorder.write_tset_def(id, &key, node);
                    }
                    Err(e) => {
                        tracing::debug!("Could not define transitive set `{key}`: {e:#}");
                        finished = false;
                    }
                }
            }
        }
        finished
    }
}

/// For each node of an acyclic graph, whether it or a node reachable from it through `children`
/// is marked in `marked`.
fn marked_below<'a>(marked: &[bool], children: impl Fn(usize) -> &'a [u32]) -> Vec<bool> {
    let mut below = marked.to_vec();
    let mut done = vec![false; marked.len()];
    let mut stack = Vec::new();
    for root in 0..marked.len() {
        stack.push((root, false));
        while let Some((node, expanded)) = stack.pop() {
            if expanded {
                below[node] = below[node] || children(node).iter().any(|c| below[*c as usize]);
                continue;
            }
            if done[node] {
                continue;
            }
            done[node] = true;
            stack.push((node, true));
            stack.extend(
                children(node)
                    .iter()
                    .filter(|c| !done[**c as usize])
                    .map(|c| (*c as usize, false)),
            );
        }
    }
    below
}

fn action_name(action: &RegisteredAction) -> buck2_data::ActionName {
    buck2_data::ActionName {
        category: action.category().as_str().to_owned(),
        identifier: action.identifier().unwrap_or("").to_owned(),
    }
}

fn tset_owner(key: &TransitiveSetProjectionKey) -> Option<&TargetLabel> {
    owning_target(key.key.holder_key().owner())
}

fn owning_target(owner: &BaseDeferredKey) -> Option<&TargetLabel> {
    match owner {
        BaseDeferredKey::TargetLabel(label) => Some(label.unconfigured()),
        BaseDeferredKey::AnonTarget(_) | BaseDeferredKey::BxlLabel(_) => None,
    }
}

pub trait HasGraphRecorder {
    fn set_graph_recorder(&mut self, recorder: GraphRecorder);

    fn get_graph_recorder(&self) -> &GraphRecorder;
}

impl HasGraphRecorder for UserComputationData {
    fn set_graph_recorder(&mut self, recorder: GraphRecorder) {
        self.data.set(recorder);
    }

    fn get_graph_recorder(&self) -> &GraphRecorder {
        self.data
            .get::<GraphRecorder>()
            .expect("GraphRecorder should be set")
    }
}

#[cfg(test)]
mod tests {
    use buck2_artifact::actions::key::ActionIndex;
    use buck2_artifact::artifact::artifact_type::Artifact;
    use buck2_artifact::artifact::artifact_type::testing::BuildArtifactTestingExt;
    use buck2_artifact::artifact::build_artifact::BuildArtifact;
    use buck2_core::configuration::data::ConfigurationData;
    use buck2_core::deferred::dynamic::DynamicLambdaIndex;
    use buck2_core::deferred::dynamic::DynamicLambdaResultsKey;
    use buck2_core::deferred::key::DeferredHolderKey;
    use buck2_core::target::configured_target_label::ConfiguredTargetLabel;

    use super::*;
    use crate::artifact_groups::TransitiveSetProjectionWrapper;
    use crate::artifact_groups::deferred::TransitiveSetIndex;
    use crate::artifact_groups::deferred::TransitiveSetKey;

    fn build_artifact(index: u32) -> ArtifactGroup {
        let target =
            ConfiguredTargetLabel::testing_parse("cell//pkg:t", ConfigurationData::testing_new());
        ArtifactGroup::Artifact(Artifact::from(BuildArtifact::testing_new(
            target,
            &format!("out{index}"),
            ActionIndex::new(index),
        )))
    }

    fn key(input: &ArtifactGroup) -> ActionKey {
        let ArtifactGroup::Artifact(artifact) = input else {
            unreachable!()
        };
        artifact.action_key().unwrap().dupe()
    }

    #[test]
    fn test_marked_below_follows_chains_and_skips_dead_ends() {
        // 0 -> 1 -> 2 (marked); 3 -> 4 (nothing marked); 5 -> {1, 4}: shares a child with each.
        let children: Vec<Vec<u32>> = vec![vec![1], vec![2], vec![], vec![4], vec![], vec![1, 4]];
        let marked = [false, false, true, false, false, false];
        let below = marked_below(&marked, |node| &children[node]);
        assert_eq!(
            below,
            vec![true, true, true, false, false, true],
            "only nodes with the marked node under them"
        );
    }

    #[test]
    fn test_no_inputs_allocates_nothing() {
        let producers = DirectProducers::collect(&GraphRecorder::default(), []);
        assert_eq!(producers.span_ids.capacity(), 0);
        assert_eq!(producers.reused_ids.capacity(), 0);
    }

    #[test]
    fn test_footer_counts() {
        let recorder = GraphRecorder::default();
        let empty = recorder.footer(None);
        assert_eq!(
            (empty.schema, empty.action_ends, empty.incomplete),
            (ACTION_GRAPH_SCHEMA, 0, None)
        );

        recorder.action_end_written();
        recorder.action_end_written();
        let footer = recorder.footer(Some(
            buck2_data::action_graph_footer::Incomplete::BuildFailed,
        ));
        assert_eq!(footer.action_ends, 2);
        assert_eq!(
            footer.incomplete,
            Some(buck2_data::action_graph_footer::Incomplete::BuildFailed as i32)
        );
    }

    #[test]
    fn test_capture_time_is_rounded_once_when_written() {
        let recorder = GraphRecorder::default();
        for _ in 0..10 {
            recorder.0.capture.add(Duration::from_nanos(1_500));
        }
        assert_eq!(
            recorder.footer(None).capture_us,
            15,
            "ten 1.5 µs captures make 15 µs; rounding each to whole microseconds would make 10"
        );
    }

    fn tset(index: u32) -> ArtifactGroup {
        let ArtifactGroup::Artifact(artifact) = build_artifact(0) else {
            unreachable!()
        };
        let holder = artifact.action_key().unwrap().holder_key().dupe();
        ArtifactGroup::TransitiveSetProjection(Arc::new(TransitiveSetProjectionWrapper {
            key: TransitiveSetProjectionKey {
                key: TransitiveSetKey::new(holder, TransitiveSetIndex(index)),
                projection: 0,
            },
            path_resolution_may_require_artifact_value: false,
            is_eligible_for_dedupe: false,
        }))
    }

    #[derive(Default)]
    struct CountCalls {
        activations: AtomicU64,
        page_ins: AtomicU64,
    }

    impl ActivationTracker for CountCalls {
        fn key_activated(
            &self,
            _key: &DynKey,
            _deps: &mut dyn Iterator<Item = &DynKey>,
            _activation_data: ActivationData,
        ) {
            self.activations.fetch_add(1, Ordering::Relaxed);
        }

        fn key_paged_in(
            &self,
            _key: &DynKey,
            _start: Instant,
            _duration: Duration,
            _phase: PageInPhase,
        ) {
            self.page_ins.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn test_a_round_of_the_walk_takes_a_bounded_number_of_entries() {
        let mut pending: VecDeque<usize> = (0..WALK_BATCH + 3).collect();
        let first = ReusedGraph::take_round(&mut pending);
        assert_eq!(first.len(), WALK_BATCH);
        assert_eq!(first[0], 0, "from the front");
        assert_eq!(
            ReusedGraph::take_round(&mut pending),
            vec![WALK_BATCH, WALK_BATCH + 1, WALK_BATCH + 2]
        );
        assert!(ReusedGraph::take_round(&mut pending).is_empty());
    }

    #[test]
    fn test_nothing_is_allocated_for_activations_until_one_is_noted() {
        let recorder = GraphRecorder::default();
        let tracker = recorder.activation_tracker(Arc::new(CountCalls::default()));
        let reused = key(&build_artifact(1));
        assert!(
            recorder.0.activations.get().is_none(),
            "a command that does not record the graph allocates nothing for activations"
        );
        assert!(!recorder.action_was_activated(&reused));
        assert!(recorder.0.activations.get().is_none(), "asking makes none");
        tracker.key_activated(
            &DynKey::from_key(BuildKey(reused.dupe())),
            &mut std::iter::empty::<&DynKey>(),
            ActivationData::Reused,
        );
        assert!(recorder.action_was_activated(&reused));
    }

    #[test]
    fn test_activations_are_noted_and_passed_on() {
        let recorder = GraphRecorder::default();
        let next = Arc::new(CountCalls::default());
        let tracker = recorder.activation_tracker(next.dupe());
        let reused = key(&build_artifact(1));
        let ran = key(&build_artifact(2));
        let lambda =
            DynamicLambdaResultsKey::new(ran.holder_key().dupe(), DynamicLambdaIndex::new(0));
        let bound = ActionKey::new(
            DeferredHolderKey::for_dynamic_lambda(lambda),
            ActionIndex::new(0),
        );
        let ArtifactGroup::TransitiveSetProjection(projection) = tset(0) else {
            unreachable!()
        };
        let activate = |key: DynKey, data: ActivationData| {
            tracker.key_activated(&key, &mut std::iter::empty::<&DynKey>(), data)
        };
        activate(
            DynKey::from_key(BuildKey(reused.dupe())),
            ActivationData::Reused,
        );
        activate(
            DynKey::from_key(BuildKey(ran.dupe())),
            ActivationData::Evaluated(None),
        );
        activate(
            DynKey::from_key(BuildKey(bound.dupe())),
            ActivationData::Evaluated(None),
        );
        activate(
            DynKey::from_key(EnsureTransitiveSetProjectionKey(projection.key.dupe())),
            ActivationData::Evaluated(None),
        );
        tracker.key_paged_in(
            &DynKey::from_key(BuildKey(reused.dupe())),
            Instant::now(),
            Duration::ZERO,
            PageInPhase::ValueDemand,
        );

        assert!(recorder.action_was_activated(&reused), "DICE re-checked it");
        assert!(
            !recorder.action_was_activated(&ran),
            "an action that ran is recorded by span, not here"
        );
        assert!(
            recorder.action_was_activated(&bound),
            "a key bound inside a dynamic output may stand for an action that ran under another key"
        );
        assert!(recorder.tset_was_activated(&projection.key));
        assert_eq!(
            next.activations.load(Ordering::Relaxed),
            4,
            "every activation is passed on"
        );
        assert_eq!(
            next.page_ins.load(Ordering::Relaxed),
            1,
            "page-ins are passed on"
        );
    }

    #[test]
    fn test_tsets_get_stable_per_command_ids() {
        let recorder = GraphRecorder::default();
        let (a, b) = (tset(1), tset(2));
        let first = DirectProducers::collect(&recorder, [&a, &b, &a]);
        assert_eq!(
            first.tset_ids,
            vec![0, 1],
            "numbered in order of first reference, once each"
        );
        let second = DirectProducers::collect(&recorder, [&b]);
        assert_eq!(second.tset_ids, vec![1], "the same projection keeps its id");
        assert_eq!(recorder.0.tset_ids.lock().expect("poisoned lock").len(), 2);
    }

    #[test]
    fn test_big_tset_definitions_are_split() {
        let recorder = GraphRecorder::default();
        let ArtifactGroup::TransitiveSetProjection(t) = tset(1) else {
            unreachable!()
        };
        let node = DirectProducers {
            span_ids: (0..TSET_DEF_BUDGET_BYTES as u64 / 10 + 1).collect(),
            ..Default::default()
        };
        buck2_events::dispatch::with_dispatcher(
            buck2_events::dispatch::EventDispatcher::null(),
            || recorder.write_tset_def(0, &t.key, node),
        );
        assert_eq!(
            recorder.footer(None).tset_def_events,
            2,
            "one node over the budget, two events"
        );
    }

    #[test]
    fn test_producers_by_span_or_by_reused_id() {
        let (ran, reused, other) = (build_artifact(1), build_artifact(2), build_artifact(3));
        let recorder = GraphRecorder::default();
        recorder.record(&key(&ran), 7);

        let producers = DirectProducers::collect(&recorder, [&ran, &reused, &ran]);
        assert_eq!(producers.span_ids, vec![7], "ran in this command, once");
        assert_eq!(
            producers.reused_ids,
            vec![0],
            "reused from an earlier command, by id"
        );
        let next = DirectProducers::collect(&recorder, [&other, &reused]);
        assert_eq!(
            next.reused_ids,
            vec![0, 1],
            "the same producer keeps its id, and a new one gets the next"
        );
        assert_eq!(
            recorder.referenced_reused().len(),
            2,
            "only reused producers get ids"
        );
    }
}
