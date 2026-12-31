/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The action-detail data layer: everything the detail popup shows,
//! computed as pure data (the paint loop never recomputes it). The
//! record is re-read from the trace file by byte offset at open time —
//! the parsed `Act` is lean on purpose, the popup is where the full
//! row comes back.

use fxhash::FxHashMap;
use serde_json::Value;

use crate::activity::Activity;
use crate::activity::Interval;
use crate::activity::shared_us;
use crate::analyses::about_secs;
use crate::analyses::fmt_bytes_f;
use crate::analyses::fmt_dur;
use crate::analyses::fmt_dur_f;
use crate::analyses::fmt_n;
use crate::analyses::test_counts_text;
use crate::analyses::test_status_words;
use crate::types::Origin;

/// Bound a full-record preview consistently in the GUI and headless inspector.
pub(crate) const MAX_DETAIL_RECORD_BYTES: usize = 16 * 1024 * 1024;

// ---------------------------------------------------------------- stages

/// Who measured a stage's duration. The first line of every stage
/// hover: a reader looking at a number must never have to guess whether
/// it was counted on the worker or inferred on this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageProv {
    /// counted on the remote worker, returned in its response
    Worker,
    /// a span this machine's buck2 daemon opened and closed
    Client,
    /// a residual from recorded coverage, not a measured operation
    Derived,
    /// this machine's materializer, for actions that ran locally
    LocalMaterializer,
    /// Elapsed client observation of a state in the remote service.
    RemoteState,
    /// Sum of durations which may include parallel operations.
    DurationSum,
    /// An older conversion used one key for different measurement sources.
    Legacy,
    /// What buck2's memory-pressure scheduler recorded that it decided.
    Scheduler,
}

impl StageProv {
    pub fn text(self) -> &'static str {
        match self {
            Self::Worker => "measured by the worker",
            Self::Client => "client-side span",
            Self::Derived => "derived \u{2014} residual elapsed time, not measured CPU",
            Self::LocalMaterializer => "measured by this machine's materializer",
            Self::RemoteState => "client-observed remote state (not worker service time)",
            Self::DurationSum => "sum of recorded durations (may overlap)",
            Self::Legacy => "legacy counter; measurement source is not disambiguated",
            Self::Scheduler => "from the recorded decisions of buck2's memory-pressure scheduler",
        }
    }
}

/// Everything that describes one stage band.
///
/// The taxonomy is defined once, as the rows of [`STAGES`], so a band
/// cannot have some of what describes it and not the rest.
pub struct Stage {
    /// the capture's key for this stage, and the name it is configured
    /// under in `[colors.stage]`
    pub key: &'static str,
    /// the full display name. Never a bare "upload" \u{2014} inputs and outputs
    /// move at different times, through different machinery, and
    /// conflating them hid a queueing pathology.
    pub label: &'static str,
    /// short form for tight chips and bar-segment text; an abbreviation
    /// of [`Stage::label`], same rule
    pub chip: &'static str,
    /// the one-line glossary shown as legend tooltips and in
    /// Help \u{25b8} Stage glossary
    pub help: &'static str,
    /// what the stage is called where plain words are wanted: the title of its box on a bar
    pub plain: &'static str,
    /// what the stage is, in one plain sentence, for a reader who has not seen the glossary
    pub says: &'static str,
    /// the one thing to bear in mind when reading its number, in plain words
    pub mind: Option<&'static str>,
    /// where this stage's number comes from
    pub prov: StageProv,
    /// the warning that belongs with the number but does not fit the
    /// one-line definition; `None` wherever [`Stage::help`] carries it
    pub caveat: Option<&'static str>,
    /// `None` is `execute_us`, which has no colour of its own here: every stage bar
    /// paints it in the window colour `execution_total`
    pub color: Option<[u8; 3]>,
}

/// The stage taxonomy, in stable counter order (not chronological order).
/// A new band is one row \u{2014} the
/// config file's accepted keys, the legends and the glossary all
/// follow from it.
pub const STAGES: &[Stage] = &[
    Stage {
        key: "cache_query_us",
        plain: "Cache lookup",
        says: "Asking whether a result for the step already exists.",
        mind: Some(
            "This is how long the build machine waited for the answer, not the \
               network's or the cache's own time.",
        ),
        label: "cache lookup",
        chip: "cache lookup",
        help: "checking for an existing result: the client span includes Buck admission \
               and the awaited SDK operation, including its queues and response handling",
        prov: StageProv::Client,
        caveat: Some(
            "This is not network RTT or backend-only latency. Optional sub-rows distinguish admission from the admitted client/SDK operation.",
        ),
        color: Some([0xf1, 0xce, 0x63]),
    },
    Stage {
        key: "input_upload_us",
        plain: "Inputs upload",
        says: "Sending the input files that the remote store lacks, before a step \
               runs remotely.",
        mind: Some("Part of this time can be a wait for a free upload slot, with no data moving."),
        label: "inputs upload (to CAS)",
        chip: "inputs upload",
        help: "before running remotely, the client asks CAS which input blobs it is \
               missing and uploads only those; elapsed time may include admission, \
               preparation and storage calls",
        prov: StageProv::Client,
        caveat: Some(
            "Sub-rows split this stage: waiting for an upload slot is pure queueing \u{2014} \
             only writing new bytes moves data.",
        ),
        color: Some([0xd4, 0xa6, 0xc8]),
    },
    Stage {
        key: "exec_slot_wait_us",
        plain: "Waiting for an execution slot",
        says: "Waiting on the build machine, because Buck2 limits how many steps it \
               has in remote execution at once.",
        mind: None,
        label: "waiting for an execution slot (client-side limit)",
        chip: "exec slot wait",
        help: "buck2 caps how many actions may be in remote execution at once \
               (execution_concurrency_limit); time here is queueing inside the \
               client before submission \u{2014} no work is happening",
        prov: StageProv::Client,
        caveat: None,
        color: Some([0x9d, 0x93, 0xc8]),
    },
    Stage {
        key: "queue_us",
        plain: "RE queue",
        says: "Waiting in remote execution's queue for a worker.",
        mind: Some("In a trace converted by an older retrace, this can hold more than the queue."),
        label: "RE queue",
        chip: "RE queue",
        help: "recorded remote queue wait, distinct from worker input download",
        prov: StageProv::Client,
        caveat: Some(
            "Older converted captures may include a wider first-enqueue-to-worker interval \
             here. New conversions report that interval separately under RE observations; \
             it is not a queue duration.",
        ),
        color: Some([0xc8, 0xc8, 0xc8]),
    },
    Stage {
        key: "materialize_us",
        plain: "Input preparation",
        says: "Getting each step's input files in place before it runs.",
        mind: Some(
            "Input sizes include files that were already in place, so size divided \
               by time is not network speed.",
        ),
        label: "worker input preparation (CAS)",
        chip: "worker input prep",
        help: "preparing the assigned worker's inputs, including directory and cache work, \
               shared-download handling, and materializing files",
        prov: StageProv::Worker,
        caveat: Some(
            "Logical input bytes may already be cache-resident. Bytes divided by input \
             preparation time are an effective preparation rate, not network bandwidth. \
             A long interval does not by itself identify transfer or queueing as its cause.",
        ),
        color: Some([0x6f, 0xb8, 0xe8]),
    },
    Stage {
        key: "hashing_us",
        plain: "Hashing",
        says: "Working out the content hashes of files.",
        mind: Some(
            "Files are hashed several at a time and their times are added up, so \
               this can be more than the time that passed.",
        ),
        label: "hashing",
        chip: "hashing",
        help: "reported content hashing; local command metadata measures output-file hashing, while legacy or other sources may not identify inputs versus outputs",
        prov: StageProv::DurationSum,
        caveat: None,
        color: Some([0xa5, 0xd8, 0xa5]),
    },
    Stage {
        key: "execute_us",
        plain: "Execution",
        says: "Running each step's command.",
        mind: None,
        label: "execution",
        chip: "execution",
        help: "the command itself, on the worker (or locally)",
        prov: StageProv::Worker,
        caveat: None,
        color: None,
    },
    Stage {
        key: "upload_us",
        plain: "Outputs upload",
        says: "The worker sending a step's output files to the remote store.",
        mind: Some(
            "Where the worker did not time it, this is how long the build machine \
               saw the upload last.",
        ),
        label: "outputs upload (worker to CAS)",
        chip: "outputs upload",
        help: "worker output preparation/upload, measured on the worker when available; \
               otherwise the client's observed worker-upload state. An observed state \
               includes notification delays and is not a network-throughput measurement",
        prov: StageProv::Worker,
        caveat: None,
        color: Some([0xd4, 0xa6, 0xc8]),
    },
    Stage {
        key: "result_wait_us",
        plain: "Result stage (older traces)",
        says: "A time of older traces: how long the build machine saw the worker upload its \
               outputs.",
        mind: Some("Open the original event log again to tell the upload from the rest."),
        label: "result stage (legacy)",
        chip: "result stage",
        help: "legacy result-stage counter: older native conversions put the client's \
               observed worker-upload state here, not client queueing",
        prov: StageProv::Legacy,
        caveat: Some(
            "Reopen the original event log to separate worker upload from other result handling. This counter alone does not establish an idle wait or its cause.",
        ),
        color: Some([0xe0, 0x5c, 0x3c]),
    },
    Stage {
        key: "download_us",
        plain: "Download",
        says: "Fetching output files from the remote store to the build machine, once \
               something there needs them.",
        mind: None,
        label: "download / materialize (from CAS)",
        chip: "download",
        help: "the client lazily pulls output bytes from CAS only when something \
               local needs them (deferred materialization)",
        prov: StageProv::Client,
        caveat: None,
        color: Some([0x5c, 0xc8, 0xc0]),
    },
    Stage {
        key: "rtt_us",
        plain: "Round trips and retries",
        says: "Round trips to remote execution and retries, in older traces.",
        mind: None,
        label: "round trips + retries",
        chip: "round trips",
        help: "RE client round trips and retries (legacy captures)",
        prov: StageProv::Derived,
        caveat: None,
        color: Some([0xd9, 0x6a, 0x3a]),
    },
    Stage {
        key: "daemon_us",
        plain: "Uncovered time",
        says: "Time of a step that nothing recorded accounts for.",
        mind: Some(
            "Nothing recorded says what happened in it: it is not proof of \
               idleness, nor of work in Buck2.",
        ),
        label: "uncovered time (client-span residual)",
        chip: "client residual",
        help: "elapsed time outside observed client-span coverage; the cause is \
               not measured",
        prov: StageProv::Derived,
        caveat: Some(
            "Sub-rows are positioned from client-side spans only \u{2014} worker counters \
             and hashing duration sums can overlap them. This residual does not establish daemon \
             CPU work, executor queueing, or idleness.",
        ),
        color: Some([0x8b, 0x8f, 0x98]),
    },
    Stage {
        key: "cache_hit_us",
        plain: "Cached result handling",
        says: "Taking in a cached result: reading what its outputs are and declaring them.",
        mind: Some(
            "The output files themselves may be fetched later, and that is not in \
               this time.",
        ),
        label: "cache-hit result handling",
        chip: "cached result",
        help: "accepting cached outputs: output-tree metadata retrieval and construction, \
               output ownership, and materializer declaration; file bytes may be materialized later",
        prov: StageProv::Client,
        caveat: Some(
            "Inclusive client elapsed time, not worker execution, CPU time, or necessarily output-file download. Subphases are parts of this stage, not additional work.",
        ),
        // Reuse the existing client-materialization colour.
        color: Some([0x5c, 0xc8, 0xc0]),
    },
    Stage {
        key: "prepare_us",
        plain: "Request preparation",
        says: "Putting together the request for a step, with its command line and \
               platform, before the cache is asked or the step runs.",
        mind: Some(
            "This is not all of the preparation a step needs, and not the hashing \
               of its inputs.",
        ),
        label: "action request preparation",
        chip: "request prep",
        help: "constructing and serializing the action request, command arguments, \
               platform, and related metadata before lookup or execution",
        prov: StageProv::Client,
        caveat: Some(
            "This is elapsed request construction, not all prerequisite preparation or all input hashing, and is distinct from remote execution submission preparation.",
        ),
        // Reuse the existing local input-preparation colour.
        color: Some([0xa5, 0xd8, 0xa5]),
    },
    Stage {
        key: "cas_artifact_us",
        plain: "Stored output preparation",
        says: "Checking that outputs kept in the remote store have not expired, \
               extending their stay where needed, and declaring them.",
        mind: Some("This is not the download of the outputs."),
        label: "CAS artifact preparation",
        chip: "CAS artifact",
        help: "client-observed expiration checks, optional TTL extension, tree metadata preparation, and output declaration",
        prov: StageProv::Client,
        caveat: Some(
            "This is not artifact-content download or backend-only latency. Chronological activity retains the separately recorded phases.",
        ),
        color: Some([0xf1, 0xce, 0x63]),
    },
    Stage {
        key: "local_finalize_outputs_us",
        plain: "Local output finalization",
        says: "After a step ran on the build machine: collecting its output files, \
               hashing them and declaring them.",
        mind: None,
        label: "local output finalization",
        chip: "finalize outputs",
        help: "client-observed collection, hashing, metadata preparation, and declaration of local command outputs",
        prov: StageProv::Client,
        caveat: Some(
            "Includes local output hashing. The subordinate hash counter sums file durations and is not additional wall time.",
        ),
        color: Some([0xa5, 0xd8, 0xa5]),
    },
    Stage {
        key: "local_cache_check_us",
        plain: "Local cache check",
        says: "Checking the build machine's own cache for a result of the same step.",
        mind: None,
        label: "local cache check",
        chip: "local cache",
        help: "client validation of an identical action or filtered inputs against the local cache, including confirming outputs with the materializer",
        prov: StageProv::Client,
        caveat: Some(
            "An in-memory hit identifies entry provenance, not negligible latency. Persisted-store sub-timers are optional and do not partition the entire check. Remote dep-file checks are not added to this band.",
        ),
        color: Some([0xf1, 0xce, 0x63]),
    },
    Stage {
        key: "memory_hold_us",
        plain: "Held back by Buck2",
        says: "Buck2 kept the step from running because memory was short: the step waited \
               to start, was frozen while it ran, or waited to run again after Buck2 \
               killed it.",
        mind: Some(
            "The step was not running in this time. How long it lasts depends on what \
             else Buck2 was running.",
        ),
        label: "held back by buck2 (memory pressure)",
        chip: "memory hold",
        help: "buck2's memory-pressure scheduler kept the command from running: it \
               delayed the command's start, froze the command while it ran, or killed it \
               and started it again later",
        prov: StageProv::Scheduler,
        caveat: Some(
            "A delayed start is counted from the end of the stage before it: the scheduler \
             records when it let the command go, not when it took hold of it. Time for which \
             a running command was frozen is counted here, and not in execution. A command \
             that is killed takes a moment to end: that part of the hold is counted as the \
             discarded run, so this total can be shorter than the hold.",
        ),
        // the window's pale fill for a caution
        color: Some([0xf5, 0xe1, 0x9c]),
    },
    Stage {
        key: "discarded_run_us",
        plain: "Discarded run",
        says: "A run of the step that Buck2 killed and discarded because memory was \
               short. The step ran again later.",
        mind: Some("The work of this run was lost. The run that counted is under execution."),
        label: "a run that buck2 killed and discarded",
        chip: "discarded run",
        help: "a run of the command that buck2's memory-pressure scheduler killed, to run \
               the command again later",
        prov: StageProv::Client,
        caveat: Some("The run that counted is the execution stage."),
        color: Some([0xee, 0x9a, 0x86]),
    },
    Stage {
        key: "local_queue_us",
        plain: "Waiting for a local slot",
        says: "Waiting on the build machine for a free slot to run in: Buck2 limits how many \
               steps it runs there at once.",
        mind: Some(
            "The step was not running in this time. How long it lasts depends on what \
             else Buck2 was running.",
        ),
        label: "waiting for a local slot",
        chip: "local slot wait",
        help: "buck2 runs a limited number of commands at once on the build machine; time \
               here is the command's wait in the local executor's queue, and for a local \
               resource that it needs \u{2014} no work is happening",
        prov: StageProv::Client,
        caveat: Some(
            "A wait that was cancelled is not counted. Neither is what a memory hold, or \
             any other recorded state of the command, covers of a wait: that time is \
             theirs.",
        ),
        // paler than the wait for an execution slot, which is its remote counterpart
        color: Some([0xcf, 0xc9, 0xe6]),
    },
];

/// Number of stage slots, including retained legacy counters.
pub const STAGE_N: usize = STAGES.len();

const fn stage_keys() -> [&'static str; STAGE_N] {
    let mut out = [""; STAGE_N];
    let mut i = 0;
    while i < STAGE_N {
        out[i] = STAGES[i].key;
        i += 1;
    }
    out
}

/// The capture keys, in display order.
pub const STAGE_ORDER: [&str; STAGE_N] = stage_keys();

/// Where the inputs behind an input-preparation time were prepared. The stage is named by it:
/// a worker has no part in the inputs of an action that ran on the build machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prepared {
    /// On the workers that ran the steps.
    OnWorkers,
    /// On the build machine, for the steps that ran on it.
    Locally,
    /// Both: the time is of several steps, some of which ran on a worker and some on the build
    /// machine.
    Both,
}

impl Prepared {
    /// For the time of one action. `locally` is [`fetched_locally`] of its record.
    pub fn for_action(locally: bool) -> Self {
        if locally {
            Self::Locally
        } else {
            Self::OnWorkers
        }
    }

    /// The short name of the input-preparation stage, for a chip or a piece of a bar.
    pub fn chip(self) -> &'static str {
        match self {
            Self::OnWorkers => STAGES[STAGE_FETCH_IDX].chip,
            Self::Locally => "local input prep",
            Self::Both => "input prep",
        }
    }

    /// The full name of the input-preparation stage.
    pub fn label(self) -> &'static str {
        match self {
            Self::OnWorkers => STAGES[STAGE_FETCH_IDX].label,
            Self::Locally => "local input preparation (CAS)",
            Self::Both => "input preparation (CAS)",
        }
    }

    /// What the input-preparation stage is, in the glossary's one line.
    fn help(self) -> &'static str {
        match self {
            Self::OnWorkers => STAGES[STAGE_FETCH_IDX].help,
            Self::Locally => {
                "making the action's inputs present on the build machine before it runs \
                 there: what is not on its disk yet is fetched and written"
            }
            Self::Both => {
                "making a step's inputs present where it runs. On a worker: directory and \
                 cache work, shared-download handling, and materializing files. On the build \
                 machine: fetching what is not on its disk yet and writing it"
            }
        }
    }
}

/// Whether an action's inputs were prepared on the build machine: it ran there, or the time is
/// of the client's own span.
pub fn fetched_locally(args: &Value) -> bool {
    args.get("kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.starts_with("local"))
        || args
            .pointer("/stages/materialize_source")
            .and_then(Value::as_str)
            == Some("client_span")
}

/// The short name of stage `si`. Input preparation is named by where it was done.
pub fn stage_chip(si: usize, prepared: Prepared) -> &'static str {
    if si == STAGE_FETCH_IDX {
        prepared.chip()
    } else {
        STAGES[si].chip
    }
}

/// The full name of stage `si`. Input preparation is named by where it was done.
pub fn stage_label(si: usize, prepared: Prepared) -> &'static str {
    if si == STAGE_FETCH_IDX {
        prepared.label()
    } else {
        STAGES[si].label
    }
}

/// [`Stage::prov`], with the one entry that depends on where the action
/// ran: a local action's input fetch is this machine's materializer
/// writing to disk, not a worker filling a sandbox.
pub fn stage_prov(si: usize, local_fetch: bool) -> StageProv {
    if si == STAGE_FETCH_IDX && local_fetch {
        return StageProv::LocalMaterializer;
    }
    if si == STAGE_EXEC_IDX && local_fetch {
        return StageProv::Client;
    }
    STAGES[si].prov
}

/// The provenance table folded onto one line, naming only the stages
/// `lines` actually has. Text surfaces — the copied popup, the
/// analysis prompt — have nothing to hang [`stage_hover`] off, and
/// numbers with no measurement source beside them are what the
/// provenance table exists to prevent.
pub fn stages_prov_line(lines: &[StageLine], local_fetch: bool) -> String {
    let mut groups: Vec<(StageProv, Vec<&str>)> = Vec::new();
    for line in lines {
        let Some(si) = line.stage else { continue };
        let p = line
            .provenance
            .unwrap_or_else(|| stage_prov(si, local_fetch));
        let chip = stage_chip(si, prepared_per(p));
        match groups.iter_mut().find(|(g, _)| *g == p) {
            Some((_, v)) => v.push(chip),
            None => groups.push((p, vec![chip])),
        }
    }
    let body = groups
        .iter()
        .map(|(p, v)| format!("{}: {}", v.join(", "), p.text()))
        .collect::<Vec<_>>()
        .join("; ");
    format!("({body})")
}

/// The hover for one stage: provenance, then the definition, then the
/// caveat if it has one. The single composition point — the glossary
/// window, the legend chips and the popup rows all render this, so no
/// wording lives in two places.
pub fn stage_hover(si: usize, local_fetch: bool) -> String {
    stage_hover_with_provenance(si, stage_prov(si, local_fetch))
}

fn stage_prov_for_args(si: usize, args: &Value) -> StageProv {
    if si == STAGE_FETCH_IDX
        && args
            .pointer("/stages/materialize_source")
            .and_then(Value::as_str)
            == Some("client_span")
    {
        return StageProv::Client;
    }
    if STAGE_ORDER.get(si) == Some(&"upload_us")
        && args
            .pointer("/stages/upload_source")
            .and_then(Value::as_str)
            == Some("client_state")
    {
        return StageProv::RemoteState;
    }
    if si == STAGE_EXEC_IDX
        && args
            .get("stages")
            .and_then(|s| s.get("execute_source"))
            .and_then(Value::as_str)
            == Some("client_span")
    {
        StageProv::Client
    } else {
        stage_prov(
            si,
            args.get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| k.starts_with("local")),
        )
    }
}

/// The row and its bar segment share the record's measurement source;
/// the generic glossary has no record and continues to use `stage_hover`.
pub fn stage_hover_for_args(si: usize, args: &Value) -> String {
    if si == STAGE_HASH_IDX
        && args
            .pointer("/stages/hashing_source")
            .and_then(Value::as_str)
            == Some("local_outputs")
    {
        return "Local output hashing: sum of reported output-file hashing durations. File operations can overlap; this is not a positioned interval or input hashing.".to_owned();
    }
    stage_hover_with_provenance(si, stage_prov_for_args(si, args))
}

/// Where an action's inputs were prepared, going by who measured the time: only the build
/// machine measures its own.
fn prepared_per(provenance: StageProv) -> Prepared {
    Prepared::for_action(matches!(
        provenance,
        StageProv::LocalMaterializer | StageProv::Client
    ))
}

fn stage_hover_with_provenance(si: usize, provenance: StageProv) -> String {
    let prepared = prepared_per(provenance);
    let help = if si == STAGE_FETCH_IDX {
        prepared.help()
    } else {
        STAGES[si].help
    };
    let mut s = format!(
        "{}\n\n{}: {help}",
        provenance.text(),
        stage_label(si, prepared),
    );
    if let Some(c) = STAGES[si].caveat {
        s.push_str("\n\n");
        s.push_str(c);
    }
    s
}

/// The hover for one stage of a path's time: [`stage_hover`], but for input preparation, which
/// the path's steps may have had done in both places.
pub fn path_stage_hover(si: usize, prepared: Prepared) -> String {
    if si != STAGE_FETCH_IDX {
        return stage_hover(si, false);
    }
    if prepared != Prepared::Both {
        return stage_hover(si, prepared == Prepared::Locally);
    }
    let mut s = format!(
        "{} for the steps that ran on one, and {} for the steps that ran on the build \
         machine\n\n{}: {}",
        StageProv::Worker.text(),
        StageProv::LocalMaterializer.text(),
        prepared.label(),
        prepared.help()
    );
    if let Some(caveat) = STAGES[si].caveat {
        s.push_str("\n\n");
        s.push_str(caveat);
    }
    s
}

/// Counter residuals do not locate an interval or identify its cause.
pub const UNACCOUNTED_HELP: &str = "positive action-duration minus stage-counter residual; \
    not proof of idleness or daemon CPU work. Stage counters can overlap.";

/// Non-stage terms for Help ▸ Stage glossary.
pub const GLOSSARY_TERMS: [(&str, &str); 9] = [
    (
        "upload permit wait",
        "time an upload spent queued for one of the client's upload slots \
         (buck2's upload semaphore) before any work started; dead time, \
         not transfer — instrumented captures break it out under the \
         inputs-upload stage",
    ),
    (
        "execution slot",
        "buck2 caps how many actions may be in remote execution at once \
         (execution_concurrency_limit); an action holds a slot from \
         submission to completion, and the exec-slot-wait stage is the \
         time spent parked before submission when no slot was free",
    ),
    (
        "presence check",
        "before uploading, the client checks which input blobs the CAS \
         already has; the ones it lacks are the ones actually uploaded",
    ),
    (
        "CAS",
        "the remote-execution content-addressed store: every file is \
         identified by its digest (hash + size); a deduplicated blob \
         store for build artifacts that workers and clients both use",
    ),
    (
        "RE session",
        "one build's authenticated connection to remote execution; its \
         ID keys all server-side telemetry",
    ),
    (
        "span / span id",
        "every daemon operation is an event pair with a unique per-build \
         id; dependency edges join on these ids, not names",
    ),
    (
        "ActionKey",
        "the human-readable action name; order-dependent for dynamic \
         actions, which is why edges join on span ids",
    ),
    (
        "critical path (dependency floor)",
        "the longest must-run-in-order chain; the theoretical minimum \
         wall time for the build",
    ),
    ("unaccounted", UNACCOUNTED_HELP),
];

/// The index in [`STAGES`] of the stage whose key is `key`, worked out as the program is
/// built: a key that no stage has stops the build.
const fn index_of(key: &str) -> usize {
    let key = key.as_bytes();
    let mut i = 0;
    while i < STAGE_N {
        let own = STAGES[i].key.as_bytes();
        let mut same = own.len() == key.len();
        let mut at = 0;
        while same && at < key.len() {
            same = own[at] == key[at];
            at += 1;
        }
        if same {
            return i;
        }
        i += 1;
    }
    panic!("no stage has this key")
}

/// Index of `cache_query_us` in [`STAGE_ORDER`]. "Simulate as cache hit"
/// deliberately uses a simplifying lookup-only replacement, excluding
/// request preparation and cached-result handling. It requires the recorded
/// key ([`recorded_lookup_us`]); an absent key is not a measured zero.
pub const STAGE_LOOKUP_IDX: usize = index_of("cache_query_us");

/// The step's recorded cache-lookup time: `Some` only when the record
/// carries a `stages.cache_query_us` key. An explicit zero is a
/// measured zero and stays `Some(0)`; an absent key is `None`.
pub fn recorded_lookup_us(args: &Value) -> Option<i64> {
    opt_stage_us(args, STAGE_ORDER[STAGE_LOOKUP_IDX])
}

/// Index of `execute_us` in [`STAGE_ORDER`] — the one stage that is the
/// action doing its own work rather than waiting on machinery.
pub const STAGE_EXEC_IDX: usize = index_of("execute_us");

/// Index of `materialize_us` in [`STAGE_ORDER`] — the input-fetch
/// stage, whose label and child rows depend on where the fetch actually
/// happened (a worker's sandbox vs this machine's disk).
pub const STAGE_FETCH_IDX: usize = index_of("materialize_us");

/// Index of `input_upload_us` in [`STAGE_ORDER`].
pub const STAGE_IU_IDX: usize = index_of("input_upload_us");

/// Index of `upload_us` in [`STAGE_ORDER`], the outputs upload.
pub const STAGE_UPLOAD_IDX: usize = index_of("upload_us");

/// Index of the synthetic `exec_slot_wait_us` in [`STAGE_ORDER`] — the
/// execution-admission band, sourced from `args.re.rs_exec_sem_wait_us`
/// rather than `args.stages` (instrumented captures only; zero and
/// therefore invisible elsewhere).
pub const STAGE_SLOT_IDX: usize = index_of("exec_slot_wait_us");

/// Index of `daemon_us` in [`STAGE_ORDER`] — the residual band.
pub const STAGE_DAEMON_IDX: usize = index_of("daemon_us");

/// Existing slot indices stay stable as newly classified client spans are added.
pub const STAGE_CACHE_HIT_IDX: usize = index_of("cache_hit_us");
pub const STAGE_HASH_IDX: usize = index_of("hashing_us");
#[cfg(test)]
pub const STAGE_CAS_ARTIFACT_IDX: usize = index_of("cas_artifact_us");
pub const STAGE_FINALIZE_IDX: usize = index_of("local_finalize_outputs_us");
pub const STAGE_LOCAL_CACHE_IDX: usize = index_of("local_cache_check_us");
pub const STAGE_MEMORY_HOLD_IDX: usize = index_of("memory_hold_us");

/// Stage-counter accounting, reconciled per action before aggregation.
/// Residual in one action and excess counters in another must both
/// survive: neither can account for time in the other action.
#[derive(Default)]
pub struct CpAccounting {
    pub total: i64,
    pub exec: i64,
    /// summed non-exec stage counters, not necessarily disjoint waits
    pub waits: i64,
    /// Sum of positive per-action wall-minus-counter residuals. This
    /// is not measured idleness: duration counters do not locate work.
    pub unaccounted: i64,
    /// wall time belonging to steps that carry no stage counters at all.
    /// Held apart from [`Self::unaccounted`]: no counter measurement is
    /// available for these steps, so no residual was calculated.
    pub unmeasured: i64,
    /// how many steps contributed [`Self::unmeasured`]
    pub n_unmeasured: usize,
    /// Sum of positive per-action counter-minus-wall excess. It may
    /// reflect overlapping or inconsistent counters, not an exact
    /// measure of temporal overlap.
    pub overlap: i64,
}

impl CpAccounting {
    /// Reconcile this step before adding it to a path. `None` means
    /// absent measurements; an all-zero counter array is still measured.
    pub fn add_step(&mut self, total: i64, stages: Option<&[i64]>) {
        let step = match stages {
            Some(stages) => cp_accounting(total, stages, 0, 0),
            None => cp_accounting(total, &[], total, 1),
        };
        self.total = self.total.saturating_add(step.total);
        self.exec = self.exec.saturating_add(step.exec);
        self.waits = self.waits.saturating_add(step.waits);
        self.unaccounted = self.unaccounted.saturating_add(step.unaccounted);
        self.unmeasured = self.unmeasured.saturating_add(step.unmeasured);
        self.n_unmeasured = self.n_unmeasured.saturating_add(step.n_unmeasured);
        self.overlap = self.overlap.saturating_add(step.overlap);
    }
}

/// Reconcile one window. `unmeasured` explicitly excludes wall without
/// stage measurements. For a path of several actions, use
/// [`CpAccounting::add_step`] rather than passing aggregated counters:
/// clamping after aggregation would cancel unrelated residual/excess.
pub fn cp_accounting(
    total: i64,
    totals: &[i64],
    unmeasured: i64,
    n_unmeasured: usize,
) -> CpAccounting {
    let staged = totals
        .iter()
        .fold(0i64, |sum, &value| sum.saturating_add(value.max(0)));
    let exec = totals.get(STAGE_EXEC_IDX).copied().unwrap_or(0);
    CpAccounting {
        total,
        exec,
        waits: staged.saturating_sub(exec),
        unaccounted: total
            .saturating_sub(staged)
            .saturating_sub(unmeasured)
            .max(0),
        unmeasured,
        n_unmeasured,
        overlap: staged
            .saturating_add(unmeasured)
            .saturating_sub(total)
            .max(0),
    }
}

/// Which stages deserve a slow highlight in the popup. Execution never
/// qualifies — that is the productive work; the highlight exists to make
/// machinery waits pop. Nothing highlights on fast actions:
/// - eligible only when the wall is >= 2s;
/// - candidates are non-exec stages taking >= max(25% of wall, 1s);
/// - the single LARGEST candidate paints red; any other candidate
///   bolds — two red "% of wall" claims side by side read as a >100%
///   action, so exactly one thing pops;
/// - if none qualifies but RECORDED non-exec stage time is >= half the
///   wall, the single largest non-exec stage paints red (recorded
///   stages, not wall-minus-exec: unaccounted time is nobody's wait,
///   and blaming a tiny stage for it painted noise red).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageMark {
    None,
    Bold,
    Red,
}

pub fn slow_stage_marks(dur: i64, st: &[i64]) -> Vec<StageMark> {
    let mut out = vec![StageMark::None; st.len()];
    if dur < 2_000_000 {
        return out;
    }
    let thr = (dur / 4).max(1_000_000);
    let measured = |i: usize| {
        !matches!(
            STAGES.get(i).map(|stage| stage.prov),
            Some(StageProv::Derived | StageProv::Legacy)
        )
    };
    let candidates: Vec<usize> = (0..st.len())
        .filter(|&i| i != STAGE_EXEC_IDX && measured(i) && st[i] >= thr)
        .collect();
    if let Some(&worst) = candidates.iter().max_by_key(|&&i| st[i]) {
        for &i in &candidates {
            out[i] = if i == worst {
                StageMark::Red
            } else {
                StageMark::Bold
            };
        }
        return out;
    }
    let nonexec = (0..st.len())
        .filter(|&i| i != STAGE_EXEC_IDX && measured(i))
        .fold(0i64, |a, i| a.saturating_add(st[i]));
    if nonexec.saturating_mul(2) >= dur {
        let worst = (0..st.len())
            .filter(|&i| i != STAGE_EXEC_IDX && measured(i) && st[i] > 0)
            .max_by_key(|&i| st[i]);
        if let Some(i) = worst {
            out[i] = StageMark::Red;
        }
    }
    out
}

/// One line of the popup's Stages block, kept structured so the GUI can
/// front each line with its bar-color chip and paint slow lines red;
/// text-only surfaces (analysis prompt, tests) join the `text`s.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StageLine {
    /// [`STAGE_ORDER`] index; `None` for the unaccounted, transfer, and
    /// nested child lines
    pub stage: Option<usize>,
    /// A record-specific measurement source. `None` uses the generic
    /// stage provenance; kept typed so copied text and hovers agree.
    pub provenance: Option<StageProv>,
    pub text: String,
    /// red: THE biggest machinery wait (at most one per popup)
    pub slow: bool,
    /// bold without red: a secondary over-threshold wait, the dominant
    /// sub-stage under a red parent, or a red-flagged child detail
    pub bold: bool,
    /// front the line with its bar-color chip (footnotes and child
    /// lines go bare)
    pub chip: bool,
    /// composed glossary hover ([`stage_hover`]); child rows carry
    /// their parent stage's, footnote rows carry none
    pub hover: Option<String>,
    /// the stage this line breaks down, for the child rows that explain
    /// part of a parent's number. A reader of `text` sees the nesting in
    /// the leading spaces; a layout that does not print the lines in
    /// order has nothing to read, so the link is a field.
    pub parent: Option<usize>,
}

/// The sub-rows nested under the execution-admission band
/// (`args.re.submit_us` and friends): where the submit window (permit
/// wait, request preparation and connection open) went, and the
/// slots-free context line. Empty when the capture has no rung-2
/// submit span.
fn exec_slot_child_lines(args: &Value) -> Vec<StageLine> {
    let Some(submit) = re_i64(args, "submit_us") else {
        return Vec::new();
    };
    let sem = re_i64(args, "rs_exec_sem_wait_us").unwrap_or(0);
    let prep = re_i64(args, "rs_request_prep_us").unwrap_or(0);
    let rpc = re_i64(args, "rs_rpc_open_us").unwrap_or(0);
    let mut out: Vec<StageLine> = Vec::new();
    let mut child = |text: String| {
        out.push(StageLine {
            text,
            ..Default::default()
        });
    };
    child(format!(
        "    inside a submit window of {} (permit wait + request preparation + connection open)",
        fmt_dur(submit),
    ));
    if re_i64(args, "rs_rpc_open_us").is_some() {
        child(format!("    opening the connection {}", fmt_dur(rpc)));
    }
    let other = submit
        .saturating_sub(sem)
        .saturating_sub(rpc)
        .saturating_sub(prep);
    let complete = [
        "rs_exec_sem_wait_us",
        "rs_rpc_open_us",
        "rs_request_prep_us",
    ]
    .iter()
    .all(|key| !invalid_re_counter(args, key));
    if !complete {
        child(
            "    submit-window remainder unavailable: a component counter was invalid".to_owned(),
        );
    } else if other >= 1_000 {
        child(format!("    other {}", fmt_dur(other)));
    } else if other <= -1_000 {
        child(format!(
            "    other {} (sub-stages exceed the window)",
            fmt_dur(other)
        ));
    }
    if re_i64(args, "rs_request_prep_us").is_some() {
        child(format!("    preparing the request {}", fmt_dur(prep)));
    }
    if let Some(free) = re_i64(args, "rs_exec_sem_permits_available") {
        child(format!("    execution slots free when it asked: {free}"));
    }
    out
}

/// Optional phase observations within an existing cache stage. These are
/// inclusive client elapsed measurements, never extra additive stage work.
/// Counts preserve partial handled-failure/cancellation coverage; a missing
/// phase is not inferred to be zero or priced from the parent's remainder.
fn cache_child_lines(args: &Value, hit: bool) -> Vec<StageLine> {
    cache_diagnostic_lines(args, if hit { "cache_hit" } else { "cache_query" })
}

fn cache_diagnostic_lines(args: &Value, key: &str) -> Vec<StageLine> {
    let Some(data) = args
        .get("re")
        .and_then(|r| r.get(key))
        .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
    else {
        return Vec::new();
    };
    let invalid = |key: &str| {
        data.get("invalid_fields")
            .and_then(Value::as_array)
            .is_some_and(|fields| fields.iter().any(|v| v.as_str() == Some(key)))
    };
    let measured = data.get("measured").and_then(Value::as_u64);
    let records = data.get("records").and_then(Value::as_u64);
    let mut out = Vec::new();
    let mut child = |text| {
        out.push(StageLine {
            provenance: Some(StageProv::Client),
            text,
            ..Default::default()
        })
    };
    if let (Some(measured), Some(records)) = (measured, records) {
        if measured < records {
            child(format!(
                "    phase detail recorded for {measured}/{records} stage observations; totals below cover that subset"
            ));
        }
    }
    let fields: &[(&str, &str)] = match key {
        "cache_hit" => &[
            ("tree_admission_us", "output-tree admission"),
            ("tree_fetch_us", "output-tree fetch and typed decode"),
            (
                "local_bookkeeping_us",
                "output metadata construction and ownership claim",
            ),
            ("declare_us", "materializer declaration"),
        ],
        "local_cache" => &[
            ("persisted_probe_us", "persisted-store candidate probe"),
            ("persisted_fetch_us", "persisted-store entry fetch"),
        ],
        _ => &[
            ("permit_wait_us", "waiting for a cache lookup slot"),
            ("sdk_us", "admitted client/SDK operation (not network RTT)"),
        ],
    };
    let mut unavailable = Vec::new();
    for &(key, label) in fields {
        let us = data.get(key).and_then(Value::as_i64).filter(|v| *v >= 0);
        if invalid(key) {
            unavailable.push(format!("{label} (invalid)"));
        } else if let Some(us) = us {
            let coverage = match (
                data.get("field_records")
                    .and_then(|v| v.get(key))
                    .and_then(Value::as_u64),
                measured,
            ) {
                (Some(count), Some(total)) if count < total => {
                    format!(" ({count}/{total} measured records)")
                }
                _ => String::new(),
            };
            child(format!("    {label} {}{coverage}", fmt_dur(us)));
        } else {
            unavailable.push(label.to_owned());
        }
    }
    let count = match key {
        "cache_hit" => Some(("tree_count", "output trees")),
        "local_cache" => Some(("persisted_fetches", "persisted-store candidates fetched")),
        _ => None,
    };
    if let Some((count_key, count_label)) = count {
        if invalid(count_key) {
            unavailable.push(format!("{count_label} (invalid or inconsistent)"));
        } else if let Some(count) = data.get(count_key).and_then(Value::as_u64) {
            let suffix = match (
                data.get("field_records")
                    .and_then(|v| v.get(count_key))
                    .and_then(Value::as_u64),
                measured,
            ) {
                (Some(count), Some(total)) if count < total => {
                    format!(" ({count}/{total} measured records)")
                }
                _ => String::new(),
            };
            child(format!("    {count_label}: {count}{suffix}"));
        } else {
            unavailable.push(count_label.to_owned());
        }
    }
    if !unavailable.is_empty() {
        child(format!("    not recorded: {}", unavailable.join(", ")));
    }
    if key == "local_cache" {
        let mut outcomes = Vec::new();
        if let Some(records) = data.get("outcomes").and_then(Value::as_array) {
            for record in records {
                let Some(pair) = record.as_array().filter(|pair| pair.len() == 2) else {
                    continue;
                };
                let (Some(outcome), Some(count)) = (pair[0].as_i64(), pair[1].as_u64()) else {
                    continue;
                };
                let name = match outcome {
                    0 => "outcome not recorded".to_owned(),
                    1 => "miss".to_owned(),
                    2 => "in-memory hit".to_owned(),
                    3 => "persisted hit".to_owned(),
                    4 => "error".to_owned(),
                    other => format!("unknown outcome {other}"),
                };
                outcomes.push(format!("{count} {name}"));
            }
        }
        if !outcomes.is_empty() {
            child(format!(
                "    check outcomes (observations): {}",
                outcomes.join(", ")
            ));
        }
        child(
            "    in-memory describes the cache entry, not the elapsed validation cost".to_owned(),
        );
    }
    child(
        "    inclusive client phase observations; not additional work or a complete partition"
            .to_owned(),
    );
    out
}

/// Whether this record carries a valid input-upload phase or digest counter.
/// Legacy byte totals alone do not establish phase instrumentation.
pub(crate) fn iu_instrumented(args: &Value) -> bool {
    // Older emitters dropped zero timings. Current emitters preserve
    // measured zeros and explicitly identify invalid counters.
    [
        "iu_sem_wait_us",
        "iu_cas_call_us",
        "iu_find_missing_us",
        "iu_materialize_us",
        "iu_digests_absent",
        "iu_digests_queried",
    ]
    .iter()
    .any(|k| re_i64(args, k).is_some())
}

/// The recorded activity intervals, `[name, offset_us, duration_us, cancelled]` each.
fn activity_spans(args: &Value) -> impl Iterator<Item = (&str, i64, i64, bool)> {
    args.pointer("/activity/spans")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|span| {
            let span = span.as_array()?;
            Some((
                span.first()?.as_str()?,
                span.get(1)?.as_i64()?,
                span.get(2)?.as_i64()?.max(0),
                span.get(3).and_then(Value::as_bool).unwrap_or(false),
            ))
        })
}

/// The side of a hybrid race that buck2 cancelled when the other side finished: whether it was
/// the local attempt, and the stage it was in (its name, offset and duration).
fn cancelled_attempt(args: &Value) -> Option<(bool, &str, i64, i64)> {
    activity_spans(args)
        .filter(|(name, _, _, cancelled)| {
            *cancelled && (name.starts_with("Local.") || name.starts_with("Re."))
        })
        .max_by_key(|(_, offset, dur, _)| offset.saturating_add(*dur))
        .map(|(name, offset, dur, _)| (name.starts_with("Local."), name, offset, dur))
}

/// The side of a hybrid race that buck2 cancelled, for the pointer over the bar: whether it
/// was the local attempt, and how long the attempt had been under way as it was cancelled,
/// from the start of the first of its states. [`cancelled_attempt`] gives the state that
/// it was in, which is the last of them and shorter.
fn cancelled_attempt_took(args: &Value) -> Option<(bool, i64)> {
    let (local, _, offset, dur) = cancelled_attempt(args)?;
    let side = if local { "Local." } else { "Re." };
    let of_the_attempt =
        |(name, start, ..): &(&str, i64, i64, bool)| name.starts_with(side).then_some(*start);
    let first = activity_spans(args).filter_map(|span| of_the_attempt(&span));
    let first = first.min().unwrap_or(offset);
    Some((local, offset.saturating_add(dur).saturating_sub(first)))
}

/// A cancelled attempt's stage, in words.
/// A plain-language name for the stage a hybrid attempt was in.
pub fn attempt_phase(stage: &str) -> &str {
    match stage {
        "Local.MaterializeInputs" => "preparing inputs on this machine",
        "Local.Execute" | "Local.WorkerExecute" => "running the command",
        "Local.Queued" | "Local.AcquireLocalResource" => "waiting for a local slot",
        "Re.Queue" => "queued in RE",
        "Re.WorkerDownload" => "the worker was preparing inputs",
        "Re.Execute" => "running on the worker",
        "Re.WorkerUpload" => "the worker was uploading outputs",
        "Re.Download" => "downloading outputs",
        other => other,
    }
}

/// The least that a bar has of something for the pointer over the bar to say so: a
/// millisecond.
const BAR_HAS_US: i64 = 1_000;

/// When a bar started and how long it took, for the pointer over the bar. `started_us` is
/// from `origin` to the start of the bar.
pub fn bar_took(started_us: i64, dur: i64, origin: Origin) -> String {
    let took = crate::humanize::dur(dur as f64);
    format!("{}, took {took}", bar_started(started_us, origin))
}

/// What a time that is told from `origin` counts from, in the words that follow the
/// time: the heading of a column of such times says it.
pub fn told_from(origin: Origin) -> &'static str {
    match origin {
        Origin::Command => "into the command",
        Origin::SelectedRun => "into the selected run",
        Origin::FirstBar => "after the first bar",
    }
}

/// When a bar started, in the words of the pointer over the bar: `started_us` is from
/// `origin` to the start of the bar. A program that selects the bar is told the same.
pub fn bar_started(started_us: i64, origin: Origin) -> String {
    let said = |us: i64| crate::humanize::dur(us as f64);
    let into = told_from(origin);
    let (with, before) = match origin {
        Origin::Command => ("with the command", "before the command"),
        Origin::SelectedRun => ("with the selected run", "before the selected run"),
        Origin::FirstBar => ("with the first bar", "before the first bar"),
    };
    if started_us <= -BAR_HAS_US {
        let early = said(started_us.saturating_neg());
        format!("started {early} {before}")
    } else if started_us < BAR_HAS_US {
        format!("started {with}")
    } else {
        format!("started {} {into}", said(started_us))
    }
}

/// When a row started, for its detail: `offset_us` is from `origin` to the start of the row.
pub fn started_said(offset_us: i64, origin: Origin) -> String {
    let (after, at, before) = match origin {
        Origin::Command => (
            "into the command",
            "at the start of the command",
            "before the command",
        ),
        // of several runs, the one that is selected
        Origin::SelectedRun => {
            let sign = if offset_us < 0 { "" } else { "+" };
            return format!("{sign}{} from selected run origin", fmt_dur(offset_us));
        }
        Origin::FirstBar => (
            "after the first bar",
            "at the start of the first bar",
            "before the first bar",
        ),
    };
    match offset_us {
        0 => at.to_owned(),
        early if early < 0 => format!("{} {before}", fmt_dur(early.saturating_neg())),
        late => format!("{} {after}", fmt_dur(late)),
    }
}

/// A moment in words, on the clock that starts at `origin`: `at_us` is from that start. The
/// `Memory hold` row of a detail says each of its moments so, on the clock that the row
/// `Started` is on.
fn moment_said(at_us: i64, origin: Origin) -> String {
    let (after, at, before) = match origin {
        Origin::Command => (
            "into the command",
            "at the start of the command",
            "before the command",
        ),
        Origin::SelectedRun => (
            "into the selected run",
            "at the start of the selected run",
            "before the selected run",
        ),
        Origin::FirstBar => (
            "after the first bar",
            "at the start of the first bar",
            "before the first bar",
        ),
    };
    match at_us {
        0 => at.to_owned(),
        early if early < 0 => format!("{} {before}", about_secs(early.saturating_neg())),
        late => format!("{} {after}", about_secs(late)),
    }
}

/// What the bar of a record has besides work, for the pointer over the bar: a line for
/// each kind of stretch that the bar has, with its length, and none for a kind that it has
/// none of. The lengths are those of the record's stages, which its detail has too.
pub fn bar_has(args: &Value) -> Vec<String> {
    let stage = |key: &str| {
        let us = args.get("stages")?.get(key)?.as_i64()?;
        (us >= BAR_HAS_US).then(|| crate::humanize::dur(us as f64))
    };
    let mut has = Vec::new();
    if let Some(waited) = stage("local_queue_us") {
        has.push(format!("waited {waited} for a local slot"));
    }
    if let Some(held) = stage("memory_hold_us") {
        has.push(format!("held {held} by buck2 for memory"));
    }
    if let Some(discarded) = stage("discarded_run_us") {
        // those that the row has one by one, and those that it only counts
        let kept = args.pointer("/guard/discarded").and_then(Value::as_array);
        let unkept = args
            .pointer("/guard/more/discarded")
            .and_then(Value::as_u64);
        has.push(
            match kept.map_or(1, Vec::len) as u64 + unkept.unwrap_or(0) {
                0 | 1 => format!("a run of {discarded} was killed and discarded"),
                runs => format!(
                    "{} runs of {discarded} in all were killed and discarded",
                    fmt_n(runs as f64)
                ),
            },
        );
    }
    has.extend(bar_is_cut(args));
    if let Some((local, us)) = cancelled_attempt_took(args).filter(|took| took.1 >= BAR_HAS_US) {
        let (this, other) = if local {
            ("local", "remote")
        } else {
            ("remote", "local")
        };
        has.push(format!(
            "a {this} attempt of {} was cancelled when the {other} result arrived",
            crate::humanize::dur(us as f64)
        ));
    }
    has
}

/// What the pointer says of a bar that is not drawn to its end: for how long it is drawn,
/// and what its command has more of than a record keeps. A record keeps the first of very
/// many holds, of very many runs that were discarded and of very many states. The bar is
/// blank after the last hold or discarded run that is kept, and where its states end
/// before that, or it has every hold and run, it is drawn in full as far as the last state
/// that is kept starts.
fn bar_is_cut(args: &Value) -> Vec<String> {
    let kept = |list: &str| args.pointer(list).and_then(Value::as_array);
    let more = |of: &str| args.pointer(of).and_then(Value::as_u64).unwrap_or(0) != 0;
    let first = |kept: Option<&Vec<Value>>, of: &str| {
        format!("the first {} {of}", fmt_n(kept.map_or(0, Vec::len) as f64))
    };
    let for_the_first = |us: i64| crate::humanize::dur(us.max(0) as f64);
    let mut said = Vec::new();
    let holds = more("/guard/more/holds").then(|| first(kept("/guard/holds"), "holds"));
    let runs =
        more("/guard/more/discarded").then(|| first(kept("/guard/discarded"), "discarded runs"));
    let held_from = args.pointer("/guard/more/from_us").and_then(Value::as_i64);
    let held_from = held_from.filter(|_| holds.is_some() || runs.is_some());
    if let Some(from) = held_from {
        let (of, more) = match (holds, runs) {
            (Some(holds), Some(runs)) => (format!("{holds} and {runs}"), "more of each"),
            (holds, runs) => (holds.or(runs).unwrap_or_default(), "more"),
        };
        said.push(format!(
            "drawn for its first {} only: retrace keeps {of} of a bar, and this one has {more}",
            for_the_first(from)
        ));
    }
    // the states are kept in the order of their starts: every state that started before
    // the last of them is there
    let limit = crate::activity::MAX_ACTIVITY_SPANS;
    let states = kept("/activity/spans").filter(|states| {
        states.len() > limit || (states.len() == limit && more("/activity/rejected"))
    });
    let last = states.and_then(|states| states.get(limit - 1));
    let states_from = last.and_then(|state| state.get(1)?.as_i64());
    if let Some(from) = states_from.filter(|from| held_from.is_none_or(|held| *from < held)) {
        said.push(format!(
            "drawn in full for its first {} only: retrace keeps the first {} states of a bar, \
             and this one has more",
            for_the_first(from),
            fmt_n(limit as f64)
        ));
    }
    said
}

const CANCELLED_ATTEMPT_HELP: &str = "buck2 ran this action locally and remotely at once and kept \
    whichever finished first; this is the attempt it cancelled. Its time ran alongside the stages \
    above and is not part of them.";

const CANCELLED_LOCAL_INPUTS_HELP: &str = "buck2 ran this action locally and remotely at once and \
    kept whichever finished first; this is the attempt it cancelled. Its time ran alongside the \
    stages above and is not part of them. Inputs it was fetching keep arriving in the background \
    after the cancel, and use this machine's network and disk.";

/// How long the upload overlapped the cancelled local attempt preparing the same inputs, if it did.
fn upload_overlap_with_local_inputs(args: &Value) -> Option<i64> {
    let (local, stage, offset, dur) = cancelled_attempt(args)?;
    if !local || stage != "Local.MaterializeInputs" {
        return None;
    }
    let overlap: i64 = activity_spans(args)
        .filter(|(name, _, _, cancelled)| *name == "ReUpload" && !cancelled)
        .map(|(_, up_offset, up_dur, _)| {
            (up_offset.saturating_add(up_dur)).min(offset.saturating_add(dur))
                - up_offset.max(offset)
        })
        .filter(|&o| o > 0)
        .sum();
    (overlap > 0).then_some(overlap)
}

/// The upload stage's instrumented sub-rows. `iu_inflight` is the modeled
/// admission depth supplied by the global upload-window pass.
fn upload_child_lines(args: &Value, parent_slow: bool, iu_inflight: Option<i64>) -> Vec<StageLine> {
    if !iu_instrumented(args) {
        return Vec::new();
    }
    let iu = |k: &str| re_i64(args, k);
    let cas_label = if iu("iu_bytes_uploaded") == Some(0) {
        "CAS call (zero-byte batch; no transfer priced)"
    } else {
        "writing new bytes"
    };
    let subs = [
        ("iu_sem_wait_us", "waiting for an upload slot"),
        ("iu_find_missing_us", "checking what storage has"),
        ("iu_materialize_us", "gathering local files to send"),
        ("iu_cas_call_us", cas_label),
    ];
    let dominant = subs.iter().filter_map(|(k, _)| iu(k)).max().unwrap_or(0);
    let mut out: Vec<StageLine> = Vec::new();
    for (k, lbl) in subs {
        let Some(v) = iu(k) else { continue };
        out.push(StageLine {
            text: format!("    {lbl} {}", fmt_dur(v)),
            // one level deeper than the parent's red: the dominant
            // sub-row bolds, teaching "upload time = queue time" at
            // a glance without a second red line
            bold: parent_slow && v > 0 && v == dominant,
            ..Default::default()
        });
        if k == "iu_materialize_us"
            && let Some(query) = iu("iu_materializer_query_us")
        {
            out.push(StageLine {
                text: format!(
                    "      of which asking the materializer where each file is {}",
                    fmt_dur(query)
                ),
                ..Default::default()
            });
        }
        if k == "iu_materialize_us"
            && v > 0
            && let Some(overlap) = upload_overlap_with_local_inputs(args)
        {
            out.push(StageLine {
                text: format!(
                    "      while the local attempt was preparing this action's inputs on this \
                     machine (overlapping {})",
                    fmt_dur(overlap)
                ),
                ..Default::default()
            });
        }
    }
    // Native producers always emit this capture marker, but omit zero
    // digest counts. A flagged value is unknown, not a suppressed zero.
    let zero_suppressed_counts = iu("iu_digests_queried").is_some();
    let count = |key| {
        iu(key)
            .or_else(|| {
                (zero_suppressed_counts
                    && !invalid_re_counter(args, key)
                    && args.get("re").and_then(|re| re.get(key)).is_none())
                .then_some(0)
            })
            .map_or_else(|| "unavailable".to_owned(), |v| v.to_string())
    };
    let ab = count("iu_digests_absent");
    let checked = iu("iu_digests_queried")
        .filter(|_| ab != "unavailable")
        .map(|q| format!(" of {}", crate::analyses::fmt_n(q as f64)))
        .unwrap_or_default();
    let sent = iu("iu_bytes_uploaded")
        .map(|bytes| format!("sent {} \u{2014} ", fmt_bytes_f(bytes as f64)))
        .unwrap_or_default();
    out.push(StageLine {
        text: format!("    {sent}{ab}{checked} digests not in storage"),
        ..Default::default()
    });
    if let Some(n) = iu_inflight {
        out.push(StageLine {
            text: format!(
                "    other modeled upload bands at admission: ~{} (not queue depth)",
                crate::analyses::fmt_n(n as f64)
            ),
            ..Default::default()
        });
    }
    out
}

/// The daemon band's positioned gap map (`args.re.gap_*`): where the
/// residual sits relative to observed client spans, plus how much of the
/// first and last gaps the recorder measured as preparing the command and
/// finishing the action. The rest of the residual stays unnamed. Empty when
/// the record has no gap fields.
fn daemon_child_lines(args: &Value, parent_red: bool) -> Vec<StageLine> {
    let Some(re) = args.get("re") else {
        return Vec::new();
    };
    let g = |k: &str| re.get(k).and_then(|v| v.as_i64());
    if g("gap_pre_us").is_none() {
        return Vec::new();
    }
    let subs = [
        ("gap_pre_us", "before the first observed client span"),
        ("gap_inter_us", "between observed client spans"),
        ("gap_post_us", "after the last observed client span"),
    ];
    // For `run` actions the recorder measures preparing the command, before
    // the cache check, and finishing the action, after the result arrived.
    let measured = |k: &str| match k {
        "gap_pre_us" => g("prepare_command_us").map(|us| ("preparing the command", us)),
        "gap_post_us" => g("finish_action_us").map(|us| ("finishing the action", us)),
        _ => None,
    };
    let dominant = subs.iter().filter_map(|(k, _)| g(k)).max().unwrap_or(0);
    let mut out = Vec::new();
    for (k, lbl) in subs {
        let Some(v) = g(k) else { continue };
        if v == 0 {
            continue;
        }
        let mut text = format!("    {lbl} {}", fmt_dur(v));
        if let Some((what, us)) = measured(k) {
            text.push_str(&format!(", of which {what} {}", fmt_dur(us.min(v))));
        }
        out.push(StageLine {
            text,
            bold: parent_red && v == dominant,
            ..Default::default()
        });
    }
    out
}

/// The Stages block, or `None` when the record has no `args.stages`.
/// `fetch_med_bps` is the build-median effective input-preparation rate for
/// logical input sets larger than 10 MiB (a global pass supplies it).
/// This uncontrolled comparison does not diagnose network throughput;
/// > `iu_inflight` is the admission-depth estimate for the nested
/// > queue-depth line on instrumented captures.
pub fn stage_lines(
    args: &Value,
    dur: i64,
    fetch_med_bps: Option<f64>,
    iu_inflight: Option<i64>,
) -> Option<Vec<StageLine>> {
    let st = stages_of(args)?;
    let marks = slow_stage_marks(dur, &st);
    let red_idx = marks.iter().position(|m| *m == StageMark::Red);
    let mut iu_children =
        upload_child_lines(args, marks[STAGE_IU_IDX] == StageMark::Red, iu_inflight);
    let mut slot_children = exec_slot_child_lines(args);
    let mut query_children = cache_child_lines(args, false);
    let mut hit_children = cache_child_lines(args, true);
    let mut local_cache_children = cache_diagnostic_lines(args, "local_cache");
    let included_hashing = hashing_in_finalize_outputs(args)
        .then(|| opt_stage_us(args, "hashing_us"))
        .flatten();
    let mut daemon_children = daemon_child_lines(args, marks[STAGE_DAEMON_IDX] == StageMark::Red);
    // A local action prepares inputs using this machine's materializer,
    // not a worker sandbox. Neither duration is pure network transfer.
    let local_fetch = args
        .get("kind")
        .and_then(|v| v.as_str())
        .is_some_and(|k| k.starts_with("local"));
    let prepared = Prepared::for_action(fetched_locally(args));
    let bin = num(args, "bytes_in");
    let mut lines: Vec<StageLine> = Vec::new();
    if args
        .get("re")
        .and_then(|re| re.get("invalid_counter_fields"))
        .and_then(Value::as_array)
        .is_some_and(|keys| !keys.is_empty())
    {
        lines.push(StageLine {
            text:
                "Invalid counters are unavailable, not zero; valid phase measurements are retained."
                    .to_owned(),
            ..Default::default()
        });
    }
    for (i, us) in st.iter().enumerate() {
        if *us == 0 {
            // zero admission wait on a record that still carries a
            // submit window is a signal, not an absence: the window's
            // decomposition (prep, rpc, other) must not vanish with it
            if !((i == STAGE_SLOT_IDX && !slot_children.is_empty())
                || (i == STAGE_LOOKUP_IDX && !query_children.is_empty())
                || (i == STAGE_CACHE_HIT_IDX && !hit_children.is_empty())
                || (i == STAGE_LOCAL_CACHE_IDX && !local_cache_children.is_empty())
                || (i == STAGE_FINALIZE_IDX && included_hashing.is_some()))
            {
                continue;
            }
        }
        let label = if i == STAGE_FETCH_IDX {
            prepared.label()
        } else if i == STAGE_HASH_IDX
            && args
                .pointer("/stages/hashing_source")
                .and_then(Value::as_str)
                == Some("local_outputs")
        {
            "local output hashing"
        } else {
            STAGES[i].label
        };
        let mut text = if matches!(
            i,
            STAGE_LOOKUP_IDX | STAGE_CACHE_HIT_IDX | STAGE_LOCAL_CACHE_IDX
        ) && opt_stage_us(args, STAGE_ORDER[i]).is_none()
        {
            format!("{label} not recorded (phase details below)")
        } else if i == STAGE_SLOT_IDX && invalid_re_counter(args, "rs_exec_sem_wait_us") {
            "execution admission not measured (invalid counter)".to_owned()
        } else {
            format!("{} {}", label, fmt_dur(*us))
        };
        match marks[i] {
            StageMark::Red if dur > 0 => {
                // not color-alone: the share suffix keeps the callout
                // readable for CVD users and in grayscale screenshots
                text.push_str(&format!(
                    "  ({}% of wall)",
                    (*us).saturating_mul(100) / dur.max(1)
                ));
            }
            StageMark::Bold if dur > 0 => {
                // a second independent "% of wall" next to the red one
                // reads as a >100% action. The sum establishes counter
                // excess, not proof that the stages ran concurrently.
                match red_idx {
                    Some(r) if st[r].saturating_add(*us) > dur => {
                        text.push_str(&format!(
                            "  (with {}, counters exceed wall)",
                            stage_chip(r, prepared)
                        ));
                    }
                    _ => text.push_str(&format!(
                        "  ({}% of wall)",
                        (*us).saturating_mul(100) / dur.max(1)
                    )),
                }
            }
            _ => {}
        }
        let provenance = stage_prov_for_args(i, args);
        let hover = if i == STAGE_HASH_IDX {
            stage_hover_for_args(i, args)
        } else {
            stage_hover_with_provenance(i, provenance)
        };
        // a child row explains part of its parent's number, so it
        // answers to the parent's definition and caveat
        let adopt = |kids: &mut Vec<StageLine>| {
            for c in kids.iter_mut() {
                c.hover = Some(hover.clone());
                c.parent = Some(i);
            }
        };
        lines.push(StageLine {
            stage: Some(i),
            provenance: Some(provenance),
            text,
            slow: marks[i] == StageMark::Red,
            bold: marks[i] == StageMark::Bold,
            chip: true,
            hover: Some(hover.clone()),
            parent: None,
        });
        if i == STAGE_IU_IDX {
            adopt(&mut iu_children);
            lines.append(&mut iu_children);
        }
        if i == STAGE_LOOKUP_IDX {
            adopt(&mut query_children);
            lines.append(&mut query_children);
        }
        if i == STAGE_CACHE_HIT_IDX {
            adopt(&mut hit_children);
            lines.append(&mut hit_children);
        }
        if i == STAGE_SLOT_IDX {
            adopt(&mut slot_children);
            lines.append(&mut slot_children);
        }
        if i == STAGE_DAEMON_IDX {
            adopt(&mut daemon_children);
            lines.append(&mut daemon_children);
        }
        if i == STAGE_LOCAL_CACHE_IDX {
            adopt(&mut local_cache_children);
            lines.append(&mut local_cache_children);
        }
        if i == STAGE_FINALIZE_IDX
            && let Some(hash_us) = included_hashing
        {
            lines.push(StageLine {
                provenance: Some(StageProv::DurationSum),
                text: format!("    local output hashing {} (sum of file durations; included above, may overlap)", fmt_dur(hash_us)),
                hover: Some(stage_hover_for_args(STAGE_HASH_IDX, args)),
                parent: Some(i),
                ..Default::default()
            });
        }
        if i == STAGE_FETCH_IDX && bin != 0.0 {
            // this stage's own data lives under it, not two screens
            // away: bytes, then the effective rate in build context
            lines.push(StageLine {
                text: format!(
                    "    logical inputs {} (may be cache-resident)",
                    fmt_bytes_f(bin)
                ),
                hover: Some(hover.clone()),
                parent: Some(i),
                ..Default::default()
            });
            if !local_fetch && let Some(downloaded) = re_i64(args, "worker_bytes_in") {
                let downloaded = downloaded as f64;
                lines.push(StageLine {
                    text: if downloaded < bin {
                        format!(
                            "    worker downloaded {}; the rest was already cached on the worker",
                            fmt_bytes_f(downloaded)
                        )
                    } else {
                        format!("    worker downloaded {}", fmt_bytes_f(downloaded))
                    },
                    hover: Some(hover.clone()),
                    parent: Some(i),
                    ..Default::default()
                });
            }
            let rate = if *us >= 1000 {
                Some(bin / (*us as f64 / 1e6))
            } else {
                None
            };
            if let Some(rate) = rate {
                let mut text = format!(
                    "    effective input preparation rate {}/s (not network bandwidth)",
                    fmt_bytes_f(rate)
                );
                if let Some(med) = fetch_med_bps {
                    if med.is_finite() && med > 0.0 && bin > 10.0 * 1024.0 * 1024.0 {
                        text.push_str(&format!(
                            " \u{2014} build median for >10 MiB logical input sets: {}/s; \
                             input trees, caches and workers can differ",
                            fmt_bytes_f(med)
                        ));
                    }
                }
                lines.push(StageLine {
                    text,
                    hover: Some(hover.clone()),
                    parent: Some(i),
                    ..Default::default()
                });
            }
        }
    }
    if let Some((local, stage, _, cancelled_us)) = cancelled_attempt(args) {
        lines.push(StageLine {
            text: format!(
                "{} attempt, cancelled when the {} result arrived: {} {} (alongside the stages \
                 above, not included in them)",
                if local { "local" } else { "remote" },
                if local { "remote" } else { "local" },
                attempt_phase(stage),
                fmt_dur(cancelled_us)
            ),
            hover: Some(
                if local && stage == "Local.MaterializeInputs" {
                    CANCELLED_LOCAL_INPUTS_HELP
                } else {
                    CANCELLED_ATTEMPT_HELP
                }
                .to_owned(),
            ),
            ..Default::default()
        });
    }
    let known: i64 = st.iter().fold(0i64, |a, &v| a.saturating_add(v));
    if dur > known {
        lines.push(StageLine {
            text: format!(
                "counter remainder {} (not a positioned wait)",
                fmt_dur(dur.saturating_sub(known))
            ),
            chip: true,
            hover: Some(UNACCOUNTED_HELP.to_owned()),
            ..Default::default()
        });
    }
    if bin != 0.0 && st[STAGE_FETCH_IDX] == 0 {
        // no fetch stage to nest under: keep the labeled standalone form
        lines.push(StageLine {
            text: format!(
                "logical inputs {}{} (may be cache-resident; not network bandwidth)",
                fmt_bytes_f(bin),
                rate_str(
                    "effective input preparation rate",
                    bin,
                    opt_stage_us(args, "materialize_us")
                )
            ),
            chip: true,
            ..Default::default()
        });
    }
    let bout = num(args, "bytes_out");
    if bout != 0.0 {
        lines.push(StageLine {
            text: format!(
                "outputs {}{}",
                fmt_bytes_f(bout),
                rate_str(
                    "effective output preparation rate, not network bandwidth:",
                    bout,
                    opt_stage_us(args, "upload_us")
                )
            ),
            chip: true,
            ..Default::default()
        });
    }
    if known as f64 > dur as f64 * 1.05 {
        // Excess counters may overlap or be inconsistent; durations
        // alone do not establish concurrency or chronological positions.
        lines.push(StageLine {
            text: "(stage counters exceed wall time \u{2014} the bar shows shares of \
                total counters, not a timeline)"
                .to_owned(),
            ..Default::default()
        });
    }
    Some(lines)
}

fn opt_stage_us(args: &Value, key: &str) -> Option<i64> {
    args.get("stages")
        .and_then(|s| s.get(key))
        .and_then(|v| v.as_i64())
        .filter(|&v| v >= 0)
}

/// A value from the instrumented `args.re` object.
pub(crate) fn re_i64(args: &Value, key: &str) -> Option<i64> {
    if invalid_re_counter(args, key) {
        return None;
    }
    args.get("re")
        .and_then(|re| re.get(key))
        .and_then(|v| v.as_i64())
        .filter(|&v| v >= 0)
}

fn invalid_re_counter(args: &Value, key: &str) -> bool {
    args.get("re")
        .and_then(|re| re.get("invalid_counter_fields"))
        .and_then(Value::as_array)
        .is_some_and(|keys| keys.iter().any(|value| value.as_str() == Some(key)))
}

/// Optional observations, deliberately outside the stage-counter taxonomy.
/// These intervals can overlap existing counters and the canceled subset must
/// not be added to its enclosing worker-download-state union.
fn re_observations(args: &Value) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(us) = re_i64(args, "worker_download_wait_us") {
        lines.push(format!(
            "observed remote worker-download state {} (client-side elapsed spans)",
            fmt_dur(us)
        ));
    }
    if let Some(us) = re_i64(args, "worker_download_cancelled_wait_us") {
        lines.push(format!(
            "canceled portion {} (subset of the worker-download state; does not identify cancellation cause)",
            fmt_dur(us)
        ));
    }
    if !lines.is_empty() {
        lines.push(
            "State waits may overlap local work; they are not physical network service or \
             additional stage-counter budget. Do not add the canceled subset again."
                .to_owned(),
        );
    }
    if let Some(us) = re_i64(args, "reported_first_enqueue_to_worker_us") {
        lines.push(format!(
            "reported first-enqueue to final-worker interval {} (legacy scheduling interval, \
             not queue wait; may include worker activity and retries)",
            fmt_dur(us)
        ));
    }
    if let Some(attempts) = re_i64(args, "execution_attempts") {
        let mut line = format!("RE attempted the action {attempts} times");
        if let Some(us) = re_i64(args, "final_queue_us") {
            line.push_str(&format!("; the final attempt queued {}", fmt_dur(us)));
        }
        lines.push(line);
    }
    if let Some(keys) = args
        .get("re")
        .and_then(|re| re.get("invalid_counter_fields"))
        .and_then(Value::as_array)
    {
        if !keys.is_empty() {
            lines.push(format!(
                "{} invalid or overflowed counters were omitted, not measured as zero. Valid phase measurements remain available; incomplete phase totals cannot explain the remaining interval.",
                keys.len()
            ));
        }
    }
    if let Some(count) = re_i64(args, "invalid_cache_timing_records").filter(|n| *n > 0) {
        lines.push(format!(
            "{count} contradictory cache phase record(s) were omitted; missing phase detail is not measured zero."
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The stage durations in [`STAGE_ORDER`], or `None` without a stages
/// object and at least one recognized current counter. Presence is
/// checked after historical execution is removed; an explicit zero
/// still counts. The synthetic execution-slot counter comes from
/// `args.re.rs_exec_sem_wait_us` but also requires the stages object.
pub fn stages_of(args: &Value) -> Option<[i64; STAGE_N]> {
    args.get("stages")?.as_object()?;
    let mut out = [0i64; STAGE_N];
    let mut measured = false;
    for (i, k) in STAGE_ORDER.iter().enumerate() {
        let value = if i == STAGE_EXEC_IDX {
            crate::analyses::current_execution_us(
                opt_stage_us(args, k),
                args.get("cache").is_some_and(Value::is_object),
                args.get("execution_metadata").and_then(Value::as_str),
                args.get("stages")
                    .and_then(|s| s.get("execute_source"))
                    .and_then(Value::as_str),
            )
        } else if i == STAGE_SLOT_IDX {
            re_i64(args, "rs_exec_sem_wait_us")
        } else {
            opt_stage_us(args, k)
        };
        if let Some(value) = value {
            measured = true;
            out[i] = value;
        }
    }
    out[STAGE_HASH_IDX] = crate::analyses::hashing_composition_us(
        out[STAGE_HASH_IDX],
        hashing_in_finalize_outputs(args),
    );
    measured.then_some(out)
}

fn hashing_in_finalize_outputs(args: &Value) -> bool {
    crate::analyses::hashing_in_finalize_outputs(
        args.pointer("/stages/hashing_source")
            .and_then(Value::as_str),
        opt_stage_us(args, "local_finalize_outputs_us"),
    )
}

fn num(args: &Value, key: &str) -> f64 {
    args.get(key).and_then(|v| v.as_f64()).unwrap_or(0.0)
}

/// The data an action moved, from its record's `args`: the logical sizes of
/// its inputs and outputs, and the transfers RE measured when it executed the
/// action. `None` is "not recorded", never zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DataMoved {
    /// Every input the executor needed present (`bytes_in`). Some of it may
    /// already have been there, so this bounds the transfer rather than
    /// measuring it.
    pub inputs: Option<f64>,
    /// `bytes_out`
    pub outputs: Option<f64>,
    /// What the client uploaded to CAS for the inputs (`re.iu_bytes_uploaded`).
    pub uploaded: Option<f64>,
    /// What the RE worker downloaded for inputs (`re.worker_bytes_in`).
    pub worker_in: Option<f64>,
    /// What the RE worker uploaded for outputs (`re.worker_bytes_out`).
    pub worker_out: Option<f64>,
}

impl DataMoved {
    pub fn of(args: &Value) -> Self {
        let bytes = |p: &str| {
            args.pointer(p)
                .and_then(Value::as_f64)
                .filter(|b| b.is_finite() && *b >= 0.0)
        };
        Self {
            inputs: bytes("/bytes_in"),
            outputs: bytes("/bytes_out"),
            uploaded: bytes("/re/iu_bytes_uploaded"),
            worker_in: bytes("/re/worker_bytes_in"),
            worker_out: bytes("/re/worker_bytes_out"),
        }
    }

    /// One line per number recorded for the inputs, for a hover.
    pub fn inputs_note(&self) -> String {
        let mut lines = vec![match self.inputs {
            Some(b) => format!(
                "{} of inputs had to be present where the action ran (some may already have been)",
                fmt_bytes_f(b)
            ),
            None => "input size not recorded".to_owned(),
        }];
        if let Some(b) = self.uploaded {
            lines.push(format!("{} uploaded to CAS by this client", fmt_bytes_f(b)));
        }
        if let Some(b) = self.worker_in {
            lines.push(format!("{} downloaded by the RE worker", fmt_bytes_f(b)));
        }
        lines.join("\n")
    }

    /// One line per number recorded for the outputs, for a hover.
    pub fn outputs_note(&self) -> String {
        let mut lines = vec![match self.outputs {
            Some(b) => format!("{} of outputs", fmt_bytes_f(b)),
            None => "output size not recorded".to_owned(),
        }];
        if let Some(b) = self.worker_out {
            lines.push(format!("{} uploaded by the RE worker", fmt_bytes_f(b)));
        }
        lines.join("\n")
    }
}

/// Where a step's command ran, or why the step ran none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ran {
    /// On a remote execution worker.
    Remote,
    /// On the build machine.
    Local,
    /// Nowhere: the step's result came from a cache.
    CacheHit,
    /// Nowhere: Buck2 did the step itself, as when it writes or links a file.
    ByBuck2,
    /// The record does not say.
    #[default]
    Unknown,
}

impl Ran {
    /// Read from the record's `kind`, which is one of the names the ingester gives Buck2's
    /// execution kinds.
    pub fn of(args: &Value) -> Self {
        // Whatever kind a record gives, its step ran nothing in this build when the record has
        // a `cache` object or says that its execution was reused. A remote execution that the
        // service answered from its cache keeps the kind `remote` and says so only this way.
        let reused = args
            .get("execution_metadata")
            .and_then(Value::as_str)
            .is_some_and(|said| said == "reused" || said.starts_with("historical"));
        if reused || args.get("cache").is_some() {
            return Self::CacheHit;
        }
        match args.get("kind").and_then(Value::as_str) {
            Some("remote" | "remote_worker" | "remote_deduplicated") => Self::Remote,
            Some("local" | "local_worker") => Self::Local,
            Some(
                "action_cache"
                | "local_action_cache"
                | "local_dep_file"
                | "remote_dep_file_cache"
                | "remote_served_from_cache",
            ) => Self::CacheHit,
            Some("simple" | "deferred" | "deferred_dep") => Self::ByBuck2,
            _ => Self::Unknown,
        }
    }
}

/// What one step of a critical path recorded besides its stage counters: where its command
/// ran, the CPU time the command reported, and the data the step moved. `None` is "not
/// recorded", never zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct StepEvidence {
    pub ran: Ran,
    /// Microseconds of CPU the command used (`cpu_us`).
    pub cpu: Option<f64>,
    /// The part of it spent in user mode (`cpu_user_us`).
    pub cpu_user: Option<f64>,
    /// The part of it spent in system mode (`cpu_sys_us`).
    pub cpu_sys: Option<f64>,
    pub moved: DataMoved,
    /// Whether the step's inputs were prepared on the build machine: [`fetched_locally`].
    pub fetched_locally: bool,
    /// Whether the build machine timed the step's execution itself (`stages.execute_source`
    /// is `client_span`): a command ran there, whatever became of the step.
    pub executed_locally: bool,
}

impl StepEvidence {
    pub fn of(args: &Value) -> Self {
        let ran = Ran::of(args);
        // A cached action did not run: CPU time on its record belongs to an earlier execution.
        let micros = |key: &str| {
            args.get(key)
                .and_then(Value::as_f64)
                .filter(|us| ran != Ran::CacheHit && us.is_finite() && *us >= 0.0)
        };
        Self {
            ran,
            cpu: micros("cpu_us"),
            cpu_user: micros("cpu_user_us"),
            cpu_sys: micros("cpu_sys_us"),
            moved: DataMoved::of(args),
            fetched_locally: fetched_locally(args),
            executed_locally: args
                .pointer("/stages/execute_source")
                .and_then(Value::as_str)
                == Some("client_span"),
        }
    }

    /// The place that stage `si` of the step is listed under. The build machine's own timing
    /// of a stage is of work done there, whatever the step's kind says: a cache hit can
    /// follow a real attempt on the build machine.
    fn place(&self, si: usize) -> Place {
        match si {
            // Input preparation is timed by the build machine or reported by a worker.
            STAGE_FETCH_IDX if self.fetched_locally => Place::BuildMachine,
            STAGE_FETCH_IDX => Place::Workers,
            STAGE_EXEC_IDX if self.executed_locally => Place::BuildMachine,
            _ => Place::of(self.ran),
        }
    }
}

/// A number of steps, by where each ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Steps {
    pub remote: usize,
    pub local: usize,
    pub cache_hits: usize,
    pub by_buck2: usize,
    pub unknown: usize,
}

impl Steps {
    fn add(&mut self, ran: Ran) {
        *match ran {
            Ran::Remote => &mut self.remote,
            Ran::Local => &mut self.local,
            Ran::CacheHit => &mut self.cache_hits,
            Ran::ByBuck2 => &mut self.by_buck2,
            Ran::Unknown => &mut self.unknown,
        } += 1;
    }
}

/// "1 step", "2 steps".
fn step_count(n: usize) -> String {
    if n == 1 {
        "1 step".to_owned()
    } else {
        format!("{n} steps")
    }
}

/// Where a stage of a step was done, as a line of the stage's box: the step's time in the stage
/// is listed there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Workers,
    BuildMachine,
    CacheHit,
    ByBuck2,
    Unknown,
}

impl Place {
    /// In the order of a box's lines.
    const ALL: [Self; 5] = [
        Self::Workers,
        Self::BuildMachine,
        Self::CacheHit,
        Self::ByBuck2,
        Self::Unknown,
    ];

    fn of(ran: Ran) -> Self {
        match ran {
            Ran::Remote => Self::Workers,
            Ran::Local => Self::BuildMachine,
            Ran::CacheHit => Self::CacheHit,
            Ran::ByBuck2 => Self::ByBuck2,
            Ran::Unknown => Self::Unknown,
        }
    }

    /// The line's name, under the heading [`WHERE`]. `machine` is the build machine's name,
    /// where the trace gives it.
    fn line(self, machine: Option<&str>) -> String {
        match self {
            Self::Workers => "On RE workers".to_owned(),
            Self::BuildMachine => format!("On {}", machine.unwrap_or("the build machine")),
            Self::CacheHit => "Nowhere: a cache hit".to_owned(),
            Self::ByBuck2 => "Nowhere: Buck2 did it itself".to_owned(),
            Self::Unknown => "Not recorded".to_owned(),
        }
    }

    /// Said after the name and the time of one step: "35 s on the build machine".
    fn of_one_step(self, machine: Option<&str>) -> String {
        match self {
            Self::Workers => " on an RE worker".to_owned(),
            Self::BuildMachine => format!(" on {}", machine.unwrap_or("the build machine")),
            Self::CacheHit => ", a cache hit".to_owned(),
            Self::ByBuck2 => ", done by Buck2 itself".to_owned(),
            Self::Unknown => String::new(),
        }
    }
}

/// The heading of the first column of a box's table: its lines are places.
const WHERE: &str = "Where the step ran";

/// What a number recorded beside a stage's time is a number of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unit {
    Time,
    Size,
}

/// How many numbers a stage has beside its time, at most.
const NUMBERS: usize = 3;

/// The numbers recorded beside a stage's time, each by the heading of its column: CPU time for
/// execution, sizes for the transfers. Most stages have none.
fn stage_numbers(si: usize) -> &'static [(&'static str, Unit)] {
    match si {
        STAGE_EXEC_IDX => &[
            ("CPU", Unit::Time),
            ("User", Unit::Time),
            ("System", Unit::Time),
        ],
        STAGE_IU_IDX => &[("Uploaded", Unit::Size)],
        STAGE_FETCH_IDX => &[("Inputs", Unit::Size), ("Downloaded", Unit::Size)],
        STAGE_UPLOAD_IDX => &[("Outputs", Unit::Size), ("Uploaded", Unit::Size)],
        _ => &[],
    }
}

/// What a step has of one of a stage's numbers.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Number {
    Recorded(f64),
    NotRecorded,
    /// Left out on purpose, whatever the record gives: it is not of this build's work.
    LeftOut,
}

impl Number {
    fn of(recorded: Option<f64>) -> Self {
        recorded.map_or(Self::NotRecorded, Self::Recorded)
    }
}

impl StepEvidence {
    /// What the step has of each of the [`stage_numbers`] of stage `si`.
    fn numbers(&self, si: usize) -> [Number; NUMBERS] {
        let none = Number::NotRecorded;
        match si {
            STAGE_EXEC_IDX => {
                // A zero is not written to a record, so a step that recorded one mode recorded
                // the other as well, as none. The total is the two modes added up where the
                // record gives only those. A record with the total alone says nothing of the
                // modes.
                let by_mode = self.cpu_user.is_some() || self.cpu_sys.is_some();
                let mode = |recorded: Option<f64>| by_mode.then_some(recorded.unwrap_or(0.0));
                let (user, system) = (mode(self.cpu_user), mode(self.cpu_sys));
                let modes = user.zip(system).map(|(user, system)| user + system);
                [
                    Number::of(self.cpu.or(modes)),
                    Number::of(user),
                    Number::of(system),
                ]
            }
            STAGE_IU_IDX => [Number::of(self.moved.uploaded), none, none],
            STAGE_FETCH_IDX => [
                // A cache hit's record gives the size of its inputs too, but nothing ran that
                // needed them present.
                if self.ran == Ran::CacheHit {
                    Number::LeftOut
                } else {
                    Number::of(self.moved.inputs)
                },
                Number::of(self.moved.worker_in),
                none,
            ],
            STAGE_UPLOAD_IDX => [
                Number::of(self.moved.outputs),
                Number::of(self.moved.worker_out),
                none,
            ],
            _ => [none; NUMBERS],
        }
    }
}

/// One of a stage's numbers on a line of its box.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct NumberSum {
    sum: f64,
    /// How many of the line's steps recorded the number.
    recorded: usize,
    /// How many of them have it left out on purpose.
    left_out: usize,
}

impl NumberSum {
    fn add(&mut self, number: Number) {
        match number {
            Number::Recorded(amount) => {
                self.sum += amount;
                self.recorded += 1;
            }
            Number::NotRecorded => {}
            Number::LeftOut => self.left_out += 1,
        }
    }

    /// The number's cell on a line of `steps` steps. `amount` is the sum, as it is written.
    fn cell(&self, amount: String, steps: usize) -> String {
        match self.recorded {
            0 if self.left_out == steps => LEFT_OUT.to_owned(),
            0 => "not recorded".to_owned(),
            recorded if recorded < steps => format!("{amount} ({recorded} of {steps} steps)"),
            _ => amount,
        }
    }
}

/// The cell of a number that is left out on purpose for every step of its line.
const LEFT_OUT: &str = "\u{2014}";

/// One line of a stage's box: the stage's time in the steps that had it done in one place, and
/// what those steps recorded beside it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PlaceLine {
    us: i64,
    /// The steps that spent any time in the stage.
    steps: usize,
    /// Each of the stage's numbers.
    numbers: [NumberSum; NUMBERS],
}

/// The step that spent the longest in a stage.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Longest {
    step: usize,
    us: i64,
    place: Place,
}

/// What the steps of a critical path add up to besides their stage totals: each stage's time
/// by where it was done, with the numbers recorded beside it and the step that spent the
/// longest in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PathEvidence {
    /// The steps added, whether or not they recorded anything.
    pub steps: Steps,
    /// The steps of the path whose records have yet to be read. While there are any, the sums
    /// are of a part of the path, and [`PathEvidence::stage_box`] gives none of them.
    pub unread: usize,
    /// Each stage's lines, in the order of [`Place::ALL`].
    lines: [[PlaceLine; Place::ALL.len()]; STAGE_N],
    longest: [Option<Longest>; STAGE_N],
}

impl PathEvidence {
    /// Adds a step. `index` is what the step is known by, for [`PathEvidence::stage_box`] to
    /// name it, and `stages` its stage counters, where it has any.
    pub fn add(&mut self, index: usize, step: &StepEvidence, stages: Option<&[i64; STAGE_N]>) {
        self.steps.add(step.ran);
        let Some(stages) = stages else {
            return;
        };
        for (si, &us) in stages.iter().enumerate().filter(|(_, us)| **us > 0) {
            let place = step.place(si);
            let line = &mut self.lines[si][place as usize];
            line.us = line.us.saturating_add(us);
            line.steps += 1;
            for (sum, number) in line.numbers.iter_mut().zip(step.numbers(si)) {
                sum.add(number);
            }
            if self.longest[si].is_none_or(|longest| us > longest.us) {
                self.longest[si] = Some(Longest {
                    step: index,
                    us,
                    place,
                });
            }
        }
    }

    /// Where the inputs behind the path's input-preparation time were prepared: the places
    /// that the lines of the stage's box are of. Until every step is read, that is not known,
    /// and the name that claims neither place is the answer.
    pub fn prepared(&self) -> Prepared {
        let has_line = |place: Place| self.lines[STAGE_FETCH_IDX][place as usize].steps > 0;
        let on_workers = has_line(Place::Workers);
        let locally = has_line(Place::BuildMachine);
        match (on_workers, locally) {
            _ if self.unread > 0 => Prepared::Both,
            (true, true) => Prepared::Both,
            (false, true) => Prepared::Locally,
            (_, false) => Prepared::OnWorkers,
        }
    }

    /// The box of stage `si`, whose piece of a bar is `us` long and `share` of the bar.
    /// `machine` is the build machine's name, where the trace gives it, and `name_of` names a
    /// step by the index it was added under.
    pub fn stage_box(
        &self,
        si: usize,
        us: i64,
        share: &str,
        machine: Option<&str>,
        name_of: &dyn Fn(usize) -> String,
    ) -> StageBox {
        let mut said = StageBox::of(STAGES[si].plain, us, share, STAGES[si].says);
        if self.unread > 0 {
            // the sums would be of a part of the path
            said.mind.push(format!(
                "Still reading {} of the path.",
                step_count(self.unread)
            ));
            return said;
        }
        let lines = &self.lines[si];
        let recorded = |number: usize| lines.iter().any(|line| line.numbers[number].recorded > 0);
        // The first of a stage's numbers always has its column, which says so where no step
        // recorded it. Another has one only where some step recorded it.
        let numbers: Vec<(usize, &(&str, Unit))> = stage_numbers(si)
            .iter()
            .enumerate()
            .filter(|(number, _)| *number == 0 || recorded(*number))
            .collect();
        for (place, line) in Place::ALL.iter().zip(lines) {
            if line.steps == 0 {
                continue;
            }
            let mut cells = vec![
                place.line(machine),
                crate::humanize::dur(line.us as f64),
                line.steps.to_string(),
            ];
            for (number, (_, unit)) in &numbers {
                let number = line.numbers[*number];
                let amount = match unit {
                    Unit::Time => crate::humanize::dur(number.sum),
                    Unit::Size => fmt_bytes_f(number.sum),
                };
                cells.push(number.cell(amount, line.steps));
            }
            said.lines.push(cells);
        }
        if !said.lines.is_empty() {
            said.headings = [WHERE, "Time", "Steps"]
                .into_iter()
                .chain(numbers.iter().map(|(_, (heading, _))| *heading))
                .collect();
        }
        let steps: usize = lines.iter().map(|line| line.steps).sum();
        if let Some(longest) = self.longest[si].filter(|_| steps > 1) {
            said.longest = Some(format!(
                "Longest: {}, {}{}",
                name_of(longest.step),
                crate::humanize::dur(longest.us as f64),
                longest.place.of_one_step(machine)
            ));
        }
        said.mind.extend(STAGES[si].mind.map(str::to_owned));
        said
    }
}

/// What a piece of a stage bar says when it is pointed at: what the piece is, how its time
/// divides by where the steps ran, with the numbers recorded beside the time, the step that
/// spent the longest in it, and what to bear in mind when reading it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StageBox {
    /// What the piece is, how long and how much of its bar.
    pub title: String,
    /// What it is, in one plain sentence.
    pub says: String,
    /// The headings of the table and its lines. Both are empty where there is nothing to
    /// divide.
    pub headings: Vec<&'static str>,
    pub lines: Vec<Vec<String>>,
    /// The step that spent the longest in it, where there are several.
    pub longest: Option<String>,
    /// What to bear in mind when reading it.
    pub mind: Vec<String>,
}

impl StageBox {
    /// A box with its title and what it is, and nothing else yet: `name` is `us` long and
    /// `share` of its bar.
    pub fn of(name: &str, us: i64, share: &str, says: &str) -> Self {
        Self {
            title: format!(
                "{name}: {} ({share} of this bar)",
                crate::humanize::dur(us as f64)
            ),
            says: says.to_owned(),
            ..Self::default()
        }
    }

    /// The box as text, a line each, for a reader that draws no table: the cells of a line are
    /// set off by two spaces.
    #[cfg(test)]
    pub fn text(&self) -> String {
        let mut lines = vec![self.title.clone(), self.says.clone()];
        if !self.lines.is_empty() {
            lines.push(String::new());
            lines.push(self.headings.join("  "));
            lines.extend(self.lines.iter().map(|cells| cells.join("  ")));
        }
        if let Some(longest) = &self.longest {
            lines.push(String::new());
            lines.push(longest.clone());
        }
        if !self.mind.is_empty() {
            lines.push(String::new());
            lines.extend(self.mind.iter().cloned());
        }
        lines.join("\n")
    }
}

/// The pieces of a bar that are not stages: the name of each in the title of its box, and what
/// it is in a plain sentence.
pub const BOX_UNACCOUNTED: (&str, &str) = (
    "Unaccounted",
    "The part of the steps' time that is in none of their stages. It is not proof that anything \
     stood idle.",
);
pub const BOX_NOT_MEASURED: (&str, &str) = (
    "Not measured",
    "Time of the steps that the log has no stage times for. It was not measured, which is not \
     the same as idle.",
);
pub const BOX_SIMULATED: (&str, &str) = (
    "Simulated",
    "The durations given to the steps that were edited. An edit does not say which stage shrank.",
);
/// On one action's own bar, what none of the action's stages hold.
pub const BOX_REMAINDER: (&str, &str) = (
    "Remainder",
    "The part of the action's time that is in none of its stages. It is not proof that anything \
     stood idle.",
);

/// The box of stage `si` on one action's own bar, from the action's record: the stage's piece
/// is `us` long and `share` of the bar.
pub fn action_stage_box(
    si: usize,
    us: i64,
    share: &str,
    args: &Value,
    machine: Option<&str>,
) -> StageBox {
    let mut stages = [0; STAGE_N];
    stages[si] = us;
    let mut action = PathEvidence::default();
    action.add(0, &StepEvidence::of(args), Some(&stages));
    action.stage_box(si, us, share, machine, &|_| String::new())
}

fn int_of(args: &Value, key: &str) -> i64 {
    args.get(key).and_then(|v| v.as_i64()).unwrap_or(0)
}

fn str_of<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(|v| v.as_str()).unwrap_or("")
}

fn rate_str(verb: &str, nbytes: f64, us: Option<i64>) -> String {
    match us {
        Some(us) if nbytes != 0.0 && us >= 1000 => {
            format!(" ({verb} {}/s)", fmt_bytes_f(nbytes / (us as f64 / 1e6)))
        }
        _ => String::new(),
    }
}

// ------------------------------------------------------------ popup rows

/// One `key: value` line of the detail popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub key: &'static str,
    pub value: String,
    /// `Result` row of a failed action: the value cell renders red.
    pub failed: bool,
}

impl Row {
    fn plain(key: &'static str, value: String) -> Row {
        Row {
            key,
            value,
            failed: false,
        }
    }
}

/// Everything the popup needs that is not in the record itself.
#[derive(Clone, Debug, Default)]
pub struct PopupCtx {
    /// absolute µs of what the row's start is told from
    pub t0: i64,
    /// what that is
    pub origin: Origin,
    /// build-median effective preparation rate for >10 MiB logical input sets
    /// (bytes/s); `None` until the analysis pass has run
    pub fetch_med_bps: Option<f64>,
    /// admission-depth estimate for the nested queue-depth line; `None`
    /// until the analysis pass has run (or on uninstrumented captures)
    pub iu_inflight: Option<i64>,
}

/// The keys of the "Graph & context" grid that say where an action sits relative to the
/// critical path and to its peers.
pub const CONTEXT_STRIP_KEYS: [&str; 2] = ["Critical path", "Among peers"];

/// Kept separate from `Stages` so overlapping state observations cannot be
/// mistaken for another additive band by either the popup or copied prompt.
pub const RE_OBSERVATIONS_KEY: &str = "RE observations";

/// The action's recorded command line, or `None` when the event log
/// carries no usable `argv` — routine on remote captures, where the
/// digest is the only way back to the command. Every surface that offers
/// the command has to agree with the Action row about whether there is
/// one, so they all ask here.
pub fn command_argv(rec: &Value) -> Option<Vec<String>> {
    let items = rec.get("args")?.get("argv")?.as_array()?;
    let argv: Vec<String> = items
        .iter()
        .map(|value| value.as_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    // Older converters used this sentinel when no remote argv was present.
    // It is not a command and must never be offered as a reproducer.
    (argv.first().map(String::as_str) != Some("<remote>")).then_some(argv)
}

/// How buck2 built a local command's environment (`args.env_rule`), before
/// setting the variables that `what` declares: "the action", or "the test".
fn environment_rule_text(rule: &str, what: &str) -> String {
    match rule {
        "inherit_except_exclusions" => format!(
            "buck2's own environment, minus a fixed list of variables known to break commands \
             (such as LD_PRELOAD and PYTHONPATH), plus the variables {what} sets"
        ),
        "test_allowlist" => {
            format!("only the allow-listed variables buck2 had, plus the variables {what} sets")
        }
        "cleared" => format!("only the variables {what} sets"),
        other => format!("recorded as `{other}`"),
    }
}

/// A duration that the test framework reports, which it does in whole milliseconds: one of
/// nothing is "0ms".
fn fmt_case_dur(us: i64) -> String {
    if us == 0 {
        "0ms".to_owned()
    } else {
        fmt_dur(us)
    }
}

/// How many test cases failed of the test process whose row has the arguments `a`, where
/// the row says that the process failed. A process fails with a test case of it, whatever
/// its own command exited with. `None` for a row of anything else.
fn failed_cases(a: &Value) -> Option<i64> {
    let statuses = a.pointer("/test/statuses")?;
    let failed: i64 = ["fail", "fatal", "timeout"]
        .iter()
        .filter_map(|status| statuses.get(status)?.as_i64())
        .sum();
    (failed > 0 && a.get("failed").and_then(Value::as_bool) == Some(true)).then_some(failed)
}

/// What the detail of a part of the command's own work says that it is. It is no target
/// and no action, and the window does not call it a step, which is what it calls a step
/// of the critical path.
pub const OWN_WORK_CATEGORY: &str = "the command's own work, not an action";

/// The rows of the detail of a step of the command itself, from its record's `args.step`:
/// what it is, when it started, how long it took, and what the log says of it. A step is
/// no command that buck2 ran, so it has no stages, no executor and no digest. Its name is
/// the title of its detail, and what buck2 calls its span is in the record alone.
fn step_rows(started: String, dur: i64, step: &Value) -> Vec<Row> {
    let said = |key: &str| step.get(key).and_then(Value::as_str);
    let mut rows = vec![
        Row::plain("Category", OWN_WORK_CATEGORY.to_owned()),
        Row::plain("Started", started),
        Row::plain("Wall time", fmt_dur(dur)),
    ];
    for (fact, key) in [
        ("other_command", "Other command ID"),
        ("command_name", "Other command"),
        ("installer", "Installer"),
        // of a BXL script, buck2 records the name of its function
        ("function", "Script function"),
        ("artifact", "Sent"),
        ("path", "File"),
        // the target that provides the resource, set up once for the tests that need it
        ("target", "Local resource"),
    ] {
        if let Some(value) = said(fact) {
            rows.push(Row::plain(key, value.to_owned()));
        }
    }
    if step.get("cancelled").and_then(Value::as_bool) == Some(true) {
        rows.push(Row::plain(
            "Ended",
            "cancelled before it finished".to_owned(),
        ));
    }
    rows
}

/// The popup's row list, top to bottom.
pub fn popup_rows(rec: &Value, ctx: &PopupCtx) -> Vec<Row> {
    let empty = Value::Object(Default::default());
    let a = rec.get("args").unwrap_or(&empty);
    let name = rec.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let ts = rec.get("ts").and_then(|v| v.as_i64()).unwrap_or(0);
    let dur = rec.get("dur").and_then(|v| v.as_i64()).unwrap_or(0);
    if let Some(step) = a.get("step") {
        let started = started_said(ts.saturating_sub(ctx.t0), ctx.origin);
        return step_rows(started, dur, step);
    }
    let exit = int_of(a, "exit");
    let sig = int_of(a, "sig");
    let failed = exit != 0 || sig != 0;
    let src = str_of(a, "src").to_owned();
    // What only the row of a test has. The log has the command of a test in the report of
    // its process, and nowhere else: a test with no report, or with the report of a remote
    // command, has none.
    let test = a.get("test");
    let served_by_a_cache = a.get("cache").is_some_and(Value::is_object);
    let action_txt = match command_argv(rec) {
        Some(argv) if argv.is_empty() && test.is_some() => "(not recorded)".to_owned(),
        Some(argv) if argv.is_empty() => "(recorded command argument list is empty)".to_owned(),
        Some(argv) => crate::analyses::shlex_join(&argv),
        None => "(command arguments not recorded in this trace row)".to_owned(),
    };

    let mut rows: Vec<Row> = Vec::with_capacity(20);
    rows.push(Row::plain("Target", name.to_owned()));
    rows.push(Row::plain("Action", action_txt));
    if let Some(dir) = a.get("cwd").and_then(|v| v.as_str()) {
        rows.push(Row::plain(
            "Working directory",
            format!("{dir}/ (relative to the project root)"),
        ));
    }
    if let Some(rule) = a.get("env_rule").and_then(|v| v.as_str()) {
        let what = if test.is_some() {
            "the test"
        } else {
            "the action"
        };
        rows.push(Row::plain("Environment", environment_rule_text(rule, what)));
    }
    // a test whose result a cache served did not run
    let served = if served_by_a_cache {
        ", served by a cache"
    } else {
        ""
    };
    rows.push(Row::plain(
        "Category",
        match a.pointer("/test/what").and_then(Value::as_str) {
            Some("listing") => format!("test listing{served}"),
            Some(_) => format!("test process{served}"),
            None => format!(
                "{} \u{2014} {}",
                if src.is_empty() { "(unrecorded)" } else { &src },
                crate::parse::kind_name(&src, name)
            ),
        },
    ));
    rows.push(Row::plain(
        "Started",
        started_said(ts.saturating_sub(ctx.t0), ctx.origin),
    ));
    rows.push(Row::plain("Wall time", fmt_dur(dur)));
    if let Some(k) = a.get("kind").and_then(|v| v.as_str()) {
        // `kind_0` is the converter's name for no kind: a test whose process has no report
        let executor = if test.is_some() && k == "kind_0" {
            "(not recorded)"
        } else {
            k
        };
        rows.push(Row::plain("Executor", executor.to_owned()));
    }
    if failed {
        rows.push(Row {
            key: "Result",
            value: if exit != 0 {
                format!("FAILED exit {exit}")
            } else {
                format!("signal {sig}")
            },
            failed: true,
        });
    } else if let Some(cases) = failed_cases(a) {
        // a process whose exit the log lacks is not said to have exited with 0
        let exited = match a.get("exit") {
            Some(exit) if exit.is_number() => " (the process itself exited with 0)",
            _ => "",
        };
        rows.push(Row {
            key: "Result",
            value: format!(
                "FAILED: {} test case{} failed{exited}",
                fmt_n(cases as f64),
                if cases == 1 { "" } else { "s" }
            ),
            failed: true,
        });
    }
    rows.push(Row::plain(
        "Digest",
        a.get("digest")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned(),
    ));

    if let Some(lines) = stage_lines(a, dur, ctx.fetch_med_bps, ctx.iu_inflight) {
        // one stage per line: the eye scans a column, not a wrapped
        // sentence (the GUI re-renders these lines with color chips,
        // slow highlights and per-row hovers; this joined form feeds
        // text surfaces, which is why provenance is spelled out here
        // and nowhere else)
        let local_fetch = a
            .get("kind")
            .and_then(|v| v.as_str())
            .is_some_and(|k| k.starts_with("local"));
        let mut value = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        value.push('\n');
        value.push_str(&stages_prov_line(&lines, local_fetch));
        insert_after(&mut rows, "Wall time", Row::plain("Stages", value));
    }
    if let Some(value) = re_observations(a) {
        let after = if rows.iter().any(|row| row.key == "Stages") {
            "Stages"
        } else {
            "Wall time"
        };
        insert_after(&mut rows, after, Row::plain(RE_OBSERVATIONS_KEY, value));
    }
    if let Some(why) = a.get("why").and_then(|v| v.as_str()) {
        if !why.is_empty() {
            insert_after(&mut rows, "Action", Row::plain("Why run", why.to_owned()));
        }
    }
    let mut after = "Action";
    for row in test_rows(a, dur)
        .into_iter()
        .chain(memory_hold_row(rec, ctx))
    {
        let key = row.key;
        insert_after(&mut rows, after, row);
        after = key;
    }
    // inserted immediately before Digest, in call order
    if let Some(ca) = a.get("cache") {
        let mut v = "HIT — reused cached outputs".to_owned();
        if a.pointer("/stages/execute_source").and_then(Value::as_str) == Some("client_span") {
            v.push_str(" after a recorded local attempt");
        }
        for (key, label) in [("lookup_us", "lookup"), ("restore_us", "restore")] {
            if let Some(us) = ca
                .get(key)
                .and_then(Value::as_f64)
                .filter(|us| us.is_finite() && *us >= 0.0)
            {
                v.push_str(&format!("; {label} {}", fmt_dur_f(us)));
            }
        }
        if let Some(bytes) = ca
            .get("bytes")
            .and_then(Value::as_f64)
            .filter(|bytes| bytes.is_finite() && *bytes >= 0.0)
        {
            v.push_str(&format!("; {} logical outputs", fmt_bytes_f(bytes)));
        }
        insert_before_last(&mut rows, Row::plain("Cache", v));
    }
    for (key, label) in [
        ("cache_upload_result", "Action cache write"),
        ("dep_file_cache_upload_result", "Dep-file cache write"),
    ] {
        if let Some(value) = a.get(key) {
            insert_before_last(&mut rows, Row::plain(label, cache_upload_outcome(value)));
        }
    }
    if a.get("maxrss").is_some() {
        insert_before_last(
            &mut rows,
            Row::plain(
                "Resources",
                format!(
                    "{}peak memory {} MiB",
                    if a.get("cache").is_some() {
                        "historical reused result: "
                    } else {
                        ""
                    },
                    int_of(a, "maxrss").div_euclid(1 << 20)
                ),
            ),
        );
    }
    if let Some(re) = a.get("re") {
        // only fields the Stages block cannot show: numbers measured on
        // the server, not client-side spans of the same windows
        let mut parts: Vec<String> = Vec::new();
        for (k, lbl) in [
            ("server_upload_us", "server upload"),
            ("worker_wall_us", "worker wall"),
        ] {
            if let Some(v) = re.get(k).and_then(|v| v.as_i64()) {
                parts.push(format!("{lbl} {}", fmt_dur(v)));
            }
        }
        if !parts.is_empty() {
            insert_before_last(
                &mut rows,
                Row::plain("Remote", format!("server-reported: {}", parts.join(", "))),
            );
        }
        // The instrumented inputs-upload decomposition renders as nested
        // sub-rows of the Stages block ([`upload_child_lines`]), not as
        // a separate row down here — it IS that stage's breakdown.
    }
    // Resource accounting does not diagnose why elapsed time exceeded
    // CPU time. Cache metadata may belong to an earlier execution.
    if let (Some(cpu), Some(st)) = (
        a.get("cpu_us").and_then(|v| v.as_i64()),
        stages_of(a).map(|st| st[STAGE_EXEC_IDX]),
    ) && cpu > 0
        && st > 0
        && a.get("cache").is_none()
    {
        let pct = i128::from(cpu) * 100 / i128::from(st);
        let mut line = format!(
            "reported execution metadata: {} of CPU over {} of execution = {pct}% of one core",
            fmt_dur(cpu),
            fmt_dur(st)
        );
        // Neither scheduler contention nor any other cause of low
        // CPU share is established by these two counters alone.
        if pct < 80 {
            line.push_str(
                " — low CPU share; possible I/O, synchronization or scheduling waits \
                 (cause not recorded)",
            );
        } else if pct > 120 {
            line.push_str(" — ran on several cores");
        }
        line.push_str("; reused remote results may carry the original execution's metadata");
        insert_before_last(&mut rows, Row::plain("Worker CPU", line));
    }
    if a.get("elastic").and_then(|v| v.as_bool()) == Some(true) && a.get("cache").is_none() {
        insert_before_last(
            &mut rows,
            Row::plain(
                "Worker capacity",
                "reported execution on elastic (preemptible) capacity; reused remote results \
                 may retain historical metadata; cancellation cause is not established"
                    .to_owned(),
            ),
        );
    }
    if let Some(tries) = a.get("tries").and_then(|v| v.as_i64()) {
        if tries > 1 {
            // Report recorded outcomes and temporal ordering. Cancelled does
            // not by itself identify a hybrid race, its losing side, or a
            // cancellation cause. Ordering alone does not establish the
            // build-delay effect of an earlier command.
            if let Some(rows_json) = a.get("attempts").and_then(|v| v.as_array()) {
                let winner = crate::analyses::AttemptTiming {
                    client_start_us: a
                        .get("winner")
                        .and_then(|w| w.get("client_start"))
                        .and_then(crate::analyses::micros_value),
                    dur_us: a
                        .get("winner")
                        .and_then(|w| w.get("dur_us"))
                        .and_then(Value::as_i64),
                };
                let mut lines: Vec<String> = Vec::new();
                for (i, at) in rows_json.iter().enumerate() {
                    let st = at.get("status").and_then(|v| v.as_str()).unwrap_or("?");
                    let d = at.get("dur_us").and_then(|v| v.as_i64()).unwrap_or(0);
                    let el = at.get("elastic").and_then(|v| v.as_bool()) == Some(true);
                    let loser = crate::analyses::AttemptTiming {
                        client_start_us: at
                            .get("client_start")
                            .and_then(crate::analyses::micros_value),
                        dur_us: Some(d),
                    };
                    let (fate, _) = crate::analyses::attempt_fate(loser, winner, ts, dur);
                    let mut why = match (st, fate) {
                        ("Cancelled", crate::analyses::AttemptFate::Concurrent) => {
                            "ran alongside the final attempt; canceled, cause not recorded; \
                             build-delay effect is not established by overlap"
                                .to_owned()
                        }
                        ("Cancelled", crate::analyses::AttemptFate::Rerun) => {
                            "cancelled before the re-run started; cancellation cause not \
                             recorded; build-delay effect is not established by ordering"
                                .to_owned()
                        }
                        ("Cancelled", crate::analyses::AttemptFate::Unknown) => {
                            "cancelled — whether it overlapped the final attempt is \
                             not recorded; cancellation cause not recorded"
                                .to_owned()
                        }
                        (other, _) => other.to_lowercase(),
                    };
                    if el {
                        why.push_str(" on elastic capacity");
                    }
                    lines.push(if d > 0 {
                        format!("attempt {} — {why} after {}", i + 1, fmt_dur(d))
                    } else {
                        format!("attempt {} — {why}", i + 1)
                    });
                }
                lines.push(format!("attempt {tries} — {}", final_attempt_outcome(a)));
                insert_before_last(
                    &mut rows,
                    Row::plain("Attempts", format!("{tries}\n{}", lines.join("\n"))),
                );
                return rows;
            }
            let kinds: Vec<&str> = a
                .get("attempt_status")
                .and_then(|v| v.as_array())
                .map(|xs| xs.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            let why = if kinds.is_empty() {
                "earlier attempt outcomes were not recorded".to_owned()
            } else if kinds.iter().all(|k| *k == "Cancelled") {
                "earlier attempts were canceled; cancellation cause not recorded".to_owned()
            } else {
                format!("earlier attempts ended: {}", kinds.join(", "))
            };
            insert_before_last(
                &mut rows,
                Row::plain(
                    "Attempts",
                    format!(
                        "{tries} ({why}); final attempt: {}",
                        final_attempt_outcome(a)
                    ),
                ),
            );
        }
    }
    rows
}

/// The most decisions about one command that its `Memory hold` row says one by one. The
/// record has more of them, and says how many more it does not have.
const MEMORY_HOLD_LINES: usize = 100;

/// What buck2's memory-pressure scheduler did to the command of a record, from its
/// `args.guard`: one line for each decision, in order. A moment is said in words, on the
/// clock that the row `Started` is on, and a length as a length: a time that counted from
/// the start of the bar would be a second clock in one detail.
fn memory_hold_row(rec: &Value, ctx: &PopupCtx) -> Option<Row> {
    let a = rec.get("args")?;
    let guard = a.get("guard")?;
    // a later version may mean other things by the same keys
    if guard.get("version").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let events = guard.get("events")?.as_array()?;
    let us = |of: &Value, key: &str| of.get(key).and_then(Value::as_i64);
    // a test's command is a process; an action's is called a command
    let it = if a.get("test").is_some() {
        "this process"
    } else {
        "this command"
    };
    // what the scheduler read as it killed or froze the command
    let read = |event: &Value| {
        let bytes = |key: &str| event.get(key)?.as_f64().filter(|bytes| *bytes > 0.0);
        let mut parts = Vec::new();
        if let Some(own) = bytes("memory") {
            parts.push(format!("{it} had {}", fmt_bytes_f(own)));
        }
        if let Some(all) = bytes("all_memory") {
            parts.push(format!(
                "buck2 and everything it ran had {}",
                fmt_bytes_f(all)
            ));
        }
        if let Some(pressure) = us(event, "pressure") {
            parts.push(format!("memory pressure {pressure}%"));
        }
        let mut said = Vec::from_iter((!parts.is_empty()).then(|| parts.join(", ")));
        if let Some((running, held)) = us(event, "running").zip(us(event, "suspended")) {
            let were = if running == 1 {
                "command was"
            } else {
                "commands were"
            };
            said.push(format!(
                "{} {were} running and {} held",
                fmt_n(running as f64),
                fmt_n(held as f64)
            ));
        }
        match said.join("; ") {
            said if said.is_empty() => said,
            said => format!(": {said}"),
        }
    };
    // how long each hold lasted, by when it ends: of two that end at one time, the first
    let holds = guard.get("holds").and_then(Value::as_array);
    let mut lasted: FxHashMap<i64, i64> = FxHashMap::default();
    for hold in holds.into_iter().flatten() {
        let ended = hold
            .get(1)
            .and_then(Value::as_i64)
            .zip(hold.get(2).and_then(Value::as_i64));
        if let Some((start, length)) = ended
            && let Some(end) = start.checked_add(length)
        {
            lasted.entry(end).or_insert(length);
        }
    }
    // The scheduler holds the command's attempt on this machine alone. While its attempt
    // on another machine was under way, the stages count the time as that attempt's, and
    // not as the hold's: a line says how much of a hold that is.
    let remote = Activity::from_record(rec).remote();
    let elsewhere = |end: i64, length: i64| {
        let hold = Interval {
            start_us: end.saturating_sub(length),
            end_us: end,
        };
        match shared_us(hold, &remote) {
            // too short for a line to say
            shared if shared < 50_000 => String::new(),
            shared => format!(
                "; for {} of that its attempt on another machine was under way",
                about_secs(shared)
            ),
        }
    };
    // from the start of the clock to the start of the bar, which the events count from
    let ts = rec.get("ts").and_then(Value::as_i64).unwrap_or(0);
    let started = ts.saturating_sub(ctx.t0);
    // a length between two moments of one bar: exact where a tenth of a second says nothing
    let between = |us: i64| match us {
        short if short < 50_000 => fmt_dur(short),
        us => about_secs(us),
    };
    let mut lines = Vec::new();
    for event in events.iter().take(MEMORY_HOLD_LINES) {
        let (Some(kind), Some(at)) = (
            event.get("kind").and_then(Value::as_str),
            us(event, "offset_us"),
        ) else {
            continue;
        };
        let paired = event.get("unpaired").and_then(Value::as_bool) != Some(true);
        let when = moment_said(started.saturating_add(at), ctx.origin);
        let length = lasted.get(&at).copied().unwrap_or(0);
        let (held, elsewhere) = (about_secs(length), elsewhere(at, length));
        lines.push(match (kind, paired) {
            ("wake_delayed_start", true) => {
                format!("held for {held} before it started, until {when}{elsewhere}")
            }
            ("suspend_kill" | "suspend_freeze", _) => {
                // A command takes time to die: its run goes on past the kill. So the row
                // says how long the run had lasted at the kill, and when it ended.
                let run = us(event, "run_offset_us").zip(us(event, "ran_us"));
                let done = match (kind, run) {
                    // the event of a kill can come after the run that it killed had ended
                    ("suspend_kill", Some((start, ran))) if start.saturating_add(ran) < at => {
                        format!(
                            "killed {when}, {} after its run of {} had ended",
                            between(at - start.saturating_add(ran)),
                            about_secs(ran)
                        )
                    }
                    ("suspend_kill", Some((start, ran))) if start <= at => {
                        let into = about_secs(at - start);
                        match start.saturating_add(ran) - at {
                            0 => format!("killed {when}, {into} into its run"),
                            more => format!(
                                "killed {when}, {into} into its run; the run ended {} later",
                                between(more)
                            ),
                        }
                    }
                    ("suspend_kill", Some((start, ran))) => format!(
                        "killed {when}, before it ran; a run that it still started {} later \
                         lasted {}",
                        between(start - at),
                        about_secs(ran)
                    ),
                    ("suspend_kill", None) => format!("killed {when}"),
                    _ => format!("frozen {when}"),
                };
                let unpaired = match (kind, paired) {
                    (_, true) => "",
                    ("suspend_kill", false) => "; no start again is recorded",
                    _ => "; no end of the freeze is recorded",
                };
                // what the scheduler read is of the moment of the kill, not of the run's end
                match read(event) {
                    read if kind == "suspend_kill" && run.is_some() && !read.is_empty() => {
                        format!("{done}{unpaired}. At the kill{read}")
                    }
                    read => format!("{done}{read}{unpaired}"),
                }
            }
            ("wake_retry", true) => {
                format!("started again {held} later ({when}){elsewhere}")
            }
            ("wake_unfreeze", true) => format!("ran on {held} later ({when}){elsewhere}"),
            ("wake_retry", false) => {
                format!("started again {when}; no kill is recorded before it")
            }
            ("wake_unfreeze", false) => {
                format!("ran on {when}; no freeze is recorded before it")
            }
            ("wake_delayed_start", false) => {
                format!(
                    "let go to start {when}, while it was killed or frozen: not counted as a hold"
                )
            }
            _ => continue,
        });
    }
    // those that the record has and the row does not say, and those that the record
    // itself does not have
    let unkept = guard.pointer("/more/events").and_then(Value::as_u64);
    let more =
        (events.len().saturating_sub(MEMORY_HOLD_LINES) as u64).saturating_add(unkept.unwrap_or(0));
    if more > 0 {
        lines.push(format!("\u{2026} and {} more", fmt_n(more as f64)));
    }
    (!lines.is_empty()).then(|| Row::plain("Memory hold", lines.join("\n")))
}

/// The most test cases of a test process that its rows name one by one. The record has
/// them all.
const TEST_CASE_LINES: usize = 100;

/// The rows that only the record of a test has, from its `args.test`: which target the test
/// is of, the test cases that the process ran with how each ended and how long it took by
/// the test framework's own report, what those durations add up to beside the process's
/// time, and how many instructions the process ran. `dur` is how long the test's bar is.
fn test_rows(a: &Value, dur: i64) -> Vec<Row> {
    let Some(test) = a.get("test") else {
        return Vec::new();
    };
    let mut rows = vec![Row::plain("Test target", str_of(test, "suite").to_owned())];
    if let Some(results) = test.get("results").and_then(Value::as_array) {
        let cases = int_of(test, "cases");
        let counts = test_counts_text(test.get("statuses").unwrap_or(&Value::Null), cases);
        let mut lines = vec![format!(
            "{} test case{}{}",
            fmt_n(cases as f64),
            if cases == 1 { "" } else { "s" },
            if counts.is_empty() {
                String::new()
            } else {
                format!(": {counts}")
            }
        )];
        // each case as [name, status, its own duration]: those that failed first
        let failed = |case: &&Value| {
            matches!(
                case.get(1).and_then(Value::as_str),
                Some("fail" | "fatal" | "timeout")
            )
        };
        let in_order = results
            .iter()
            .filter(failed)
            .chain(results.iter().filter(|case| !failed(case)));
        for case in in_order.take(TEST_CASE_LINES) {
            lines.push(format!(
                "{:<10} {:>9}  {}",
                case.get(1)
                    .and_then(Value::as_str)
                    .map_or_else(|| "no result".to_owned(), test_status_words),
                case.get(2)
                    .and_then(Value::as_i64)
                    .map_or_else(|| "\u{2014}".to_owned(), fmt_case_dur),
                case.get(0).and_then(Value::as_str).unwrap_or("?"),
            ));
        }
        let unnamed = usize::try_from(cases)
            .unwrap_or(0)
            .saturating_sub(results.len().min(TEST_CASE_LINES));
        if unnamed != 0 {
            lines.push(format!("\u{2026} and {} more", fmt_n(unnamed as f64),));
        }
        rows.push(Row::plain("Test cases", lines.join("\n")));
    }
    if let Some(case_us) = test.get("case_us").and_then(Value::as_i64) {
        let served_by_a_cache = a.get("cache").is_some_and(Value::is_object);
        let process = match a.get("exec_us").and_then(Value::as_i64) {
            _ if served_by_a_cache => "a cache served the result, and no process ran".to_owned(),
            Some(exec_us) => format!("the process ran for {}", fmt_dur(exec_us)),
            None => format!(
                "the process took {} from its start to its end",
                fmt_dur(dur)
            ),
        };
        rows.push(Row::plain(
            "Test time",
            format!(
                "the test cases took {} as the test framework reports them; {process}",
                fmt_case_dur(case_us)
            ),
        ));
    }
    let instructions: Vec<String> = [
        ("instructions_user", "in user space"),
        ("instructions_kernel", "in the kernel"),
    ]
    .into_iter()
    .filter_map(|(key, place)| {
        let n = test.get(key)?.as_u64()?;
        Some(format!("{} {place}", fmt_n(n as f64)))
    })
    .collect();
    if !instructions.is_empty() {
        rows.push(Row::plain("CPU instructions", instructions.join("; ")));
    }
    rows
}

/// This is Buck's client cache-upload outcome, not remote-worker caching
/// policy, a cache-lookup result, or evidence that the next build must miss.
/// Keep unknown producer values visible; false legacy booleans are not reasons.
fn cache_upload_outcome(value: &Value) -> String {
    use buck2_data::UploadResult;

    let Some(raw) = value.as_i64() else {
        return "invalid recorded outcome (expected an UploadResult integer)".to_owned();
    };
    let Some(outcome) = i32::try_from(raw)
        .ok()
        .and_then(|v| UploadResult::try_from(v).ok())
    else {
        return format!("unrecognized recorded outcome ({raw})");
    };
    match outcome {
        UploadResult::DidNotUploadUnspecified => "outcome unspecified or not recorded",
        UploadResult::Uploaded => "uploaded by client",
        UploadResult::NotAttempted => "not attempted by client (reason not distinguished)",
        UploadResult::NonCommandAction => "not applicable: not a command action",
        UploadResult::ActionNotSuccessful => "not uploaded by client: action did not succeed",
        UploadResult::RemoteDepFileCacheHit => {
            "not uploaded by client: reused a remote dep-file cache result"
        }
        UploadResult::ActionUploadNotAllowed => {
            "not uploaded by client: action policy disallows it"
        }
        UploadResult::ExecutorUploadDisabled => {
            "not uploaded by client: cache writes disabled by executor"
        }
        UploadResult::NonLocalExecution => "not uploaded by client: execution was not local",
        UploadResult::RejectedOutputExceedsLimit => {
            "client upload rejected: output exceeds size limit"
        }
        UploadResult::RejectedPermissionDenied => "client upload rejected: permission denied",
        UploadResult::RejectedSymlinkOutput => "client upload rejected: symlink output",
        UploadResult::FailedUploadActionBlobs => "client upload failed: action blobs",
        UploadResult::FailedUploadOutputs => "client upload failed: output blobs",
        UploadResult::FailedWriteActionResult => "client upload failed: writing action result",
        UploadResult::FailedOther => "client upload failed (other error)",
        UploadResult::HadDepFileBundle => {
            "not uploaded by client: non-local result had a dep-file bundle"
        }
        UploadResult::DepFileEntryExists => {
            "not uploaded by client: dep-file cache entry already existed"
        }
        UploadResult::DepFileUploadNotAllowed => {
            "not uploaded by client: action disallows dep-file cache uploads"
        }
        UploadResult::LocalInPlaceOfRemote => {
            "not uploaded by client: a local run stood in for a remote one"
        }
    }
    .to_owned()
}

fn insert_before_last(rows: &mut Vec<Row>, row: Row) {
    let at = rows.len().saturating_sub(1);
    rows.insert(at, row);
}

/// Final command outcome is independent of an observed stage ending, and an
/// old capture's missing status must not silently become success.
fn final_attempt_outcome(args: &Value) -> &'static str {
    match args
        .get("winner")
        .and_then(|w| w.get("status"))
        .and_then(Value::as_str)
    {
        Some("Success") => "succeeded (recorded command outcome)",
        Some("Failure") => "failed (recorded command outcome)",
        Some("Timeout") => "timed out (recorded command outcome)",
        Some("Error") => "error (recorded command outcome)",
        Some("Cancelled") => "canceled (recorded command outcome)",
        Some("WorkerFailure") => "worker failure (recorded command outcome)",
        _ => "outcome not recorded or unrecognized",
    }
}

/// Anchored on the row it follows, so a change to the identity block
/// cannot silently move a conditional row somewhere else.
fn insert_after(rows: &mut Vec<Row>, key: &str, row: Row) {
    let at = rows
        .iter()
        .position(|r| r.key == key)
        .map_or(rows.len(), |i| i + 1);
    rows.insert(at, row);
}

/// Keys the popup renders, plus importer constants and bookkeeping
/// hidden on purpose. Other `args` remain visible in the raw record.
pub fn covered_arg_keys() -> &'static [&'static str] {
    &[
        "argv",
        "src",
        "exit",
        "sig",
        "host",
        "digest",
        "stages",
        "bytes_in",
        "bytes_out",
        "why",
        "cache",
        "cache_upload_result",
        "dep_file_cache_upload_result",
        "maxrss",
        "re",
        "kind",
        "tries",
        "run",
        "v",
        "makelevel",
        "recurse",
        "slot",
        "activity",
        "span_id",
        "test",
        "guard",
        "step",
    ]
}

// ------------------------------------------------------- analysis prompt

pub const PROMPT_PRESETS: [&str; 5] = [
    "Why is this action slow?",
    "How could this action be made faster?",
    "Where did this action's time go, stage by stage?",
    "Why did this action miss the cache?",
    "Why might this action have failed?",
];

/// The Copy-analysis-prompt window's initial body text.
pub fn prompt_intro() -> String {
    "Pick a question (or type your own) and press Preview.\n\n\
     The prompt will include this action's data and overall build context.\n\
     Nothing is sent — Copy prompt puts the text on the clipboard for\n\
     pasting into whichever assistant you use."
        .to_owned()
}

/// Context the prompt composer reads off the viewer.
#[derive(Clone, Debug, Default)]
pub struct PromptCtx<'a> {
    pub t0: i64,
    /// what the action's start is told from, which `t0` is the time of
    pub origin: Origin,
    /// 1-based rank of this action by descending duration
    pub rank: usize,
    pub n_events: usize,
    /// the status-bar summary line
    pub summary: &'a str,
    pub platform: &'a str,
}

pub fn sys_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    }
}

/// Compose the analysis prompt for one action record.
pub fn analysis_prompt(rec: &Value, question: &str, ctx: &PromptCtx) -> String {
    let empty = Value::Object(Default::default());
    let a = rec.get("args").unwrap_or(&empty);
    let name = rec.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let ts = rec.get("ts").and_then(|v| v.as_i64()).unwrap_or(0);
    let dur = rec.get("dur").and_then(|v| v.as_i64()).unwrap_or(0);
    let src = str_of(a, "src");
    // A test is none of the command's actions: it is called what it is, and it has no
    // rank among them.
    let test = a.pointer("/test/what").and_then(Value::as_str);
    let mut parts: Vec<String> = vec![
        match test {
            Some("listing") => "You are analyzing one test listing of a buck2 test command.",
            Some(_) => "You are analyzing one test process of a buck2 test command.",
            None => "You are analyzing one action from a buck2 build trace.",
        }
        .to_owned(),
        format!("Question: {question}"),
        String::new(),
        "Action data:".to_owned(),
        format!("  target:      {name}"),
        format!("  full label:  {}", str_of(a, "target")),
        format!(
            "  build type:  {} (heuristic)",
            crate::parse::kind_name(src, name)
        ),
        format!(
            "  category:    {}",
            if src.is_empty() { "(unrecorded)" } else { src }
        ),
        format!("  executor:    {}", str_of(a, "kind")),
        match test {
            Some(_) => format!("  wall time:   {}", fmt_dur(dur)),
            None => format!(
                "  wall time:   {} (rank {} of {} actions by duration)",
                fmt_dur(dur),
                ctx.rank,
                ctx.n_events
            ),
        },
        format!(
            "  started:     {}",
            started_said(ts.saturating_sub(ctx.t0), ctx.origin)
        ),
        format!(
            "  exit status: {}  signal: {}",
            int_of(a, "exit"),
            int_of(a, "sig")
        ),
    ];
    if let Some(st) = stages_of(a) {
        let mut ps: Vec<String> = Vec::new();
        for (i, us) in st.iter().enumerate() {
            if *us != 0 {
                let label = stage_label(i, Prepared::for_action(fetched_locally(a)));
                ps.push(format!("{label} {}", fmt_dur(*us)));
            }
        }
        if !ps.is_empty() {
            parts.push(format!("  stages:      {}", ps.join(", ")));
        }
    }
    if let Some(lines) = stage_lines(a, dur, None, None) {
        for line in lines
            .iter()
            .filter(|line| line.parent == Some(STAGE_FETCH_IDX))
        {
            parts.push(format!("  {}", line.text.trim()));
        }
    }
    if let Some(observations) = re_observations(a) {
        parts.push(format!(
            "  {RE_OBSERVATIONS_KEY}: {}",
            observations.replace('\n', "\n    ")
        ));
    }
    if a.get("activity").is_some()
        || a.get("re")
            .and_then(|re| re.get("cancelled_stages"))
            .is_some()
    {
        parts.push(crate::activity::Activity::from_record(rec).diagnostics_text(rec, None));
    }
    if let Some(why) = a.get("why").and_then(|v| v.as_str()) {
        if !why.is_empty() {
            parts.push(format!("  why it ran:  {why}"));
        }
    }
    if a.get("cache").is_some() {
        parts.push("  cache:       HIT (reused cached outputs; any recorded current execution is shown separately)".to_owned());
    }
    if let Some(dg) = a.get("digest").and_then(|v| v.as_str()) {
        if !dg.is_empty() {
            parts.push(format!(
                "  digest:      {dg}  (frecli cas print-action reads the action definition \
                 without downloading inputs; it does not establish this execution's output)"
            ));
        }
    }
    parts.push(String::new());
    parts.push("Build context:".to_owned());
    parts.push(format!("  {}", ctx.summary));
    parts.push(format!("  platform: {}", ctx.platform));
    parts.push(String::new());
    parts.push(
        "Answer concisely and concretely.  If the data is insufficient, say what measurement \
         would settle it."
            .to_owned(),
    );
    parts.join("\n")
}

// -------------------------------------------------------------- summary

/// The idle status-bar line, also quoted into the analysis prompt.
pub struct SummaryFacts {
    pub n_events: i64,
    pub span: i64,
    pub busy: i64,
    /// The most of the actions that were there at one time: the lanes that they take alone.
    pub at_once: i64,
    /// (cache-hit events, Σ args.cache.bytes)
    pub cache_events: Option<(i64, f64)>,
}

pub fn summary_line(f: &SummaryFacts) -> String {
    let mut s = format!(
        "{} actions | span {} | work {} | avg parallelism {:.1}x | {} lanes",
        crate::analyses::fmt_n(f.n_events as f64),
        fmt_dur(f.span),
        fmt_dur(f.busy),
        if f.span != 0 {
            f.busy as f64 / f.span as f64
        } else {
            0.0
        },
        crate::analyses::fmt_n(f.at_once as f64)
    );
    if let Some((nhits, rb)) = f.cache_events {
        if nhits > 0 {
            s.push_str(&format!(
                " | {} cache hits, restored {}",
                crate::analyses::fmt_n(nhits as f64),
                fmt_bytes_f(rb)
            ));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_test_process_that_exited_with_0_says_how_many_of_its_test_cases_failed() {
        use serde_json::json;
        let row = |failed: bool, statuses: Value| {
            let mut args = json!({
                "exit": 0, "sig": 0,
                "test": {"what": "run", "suite": "cell//demo:t", "cases": 4, "statuses": statuses},
            });
            if failed {
                args["failed"] = json!(true);
            }
            json!({"name": "t (test: 4 cases)", "ts": 0, "dur": 10, "args": args})
        };
        let result = |row: &Value| {
            let rows = popup_rows(row, &PopupCtx::default());
            let result = rows.into_iter().find(|row| row.key == "Result");
            result.map(|row| (row.value, row.failed))
        };
        let said = |cases: &str| {
            let said = format!("FAILED: {cases} failed (the process itself exited with 0)");
            Some((said, true))
        };
        // each way of failing counts, and no other way of ending
        let ended = json!({"fail": 1, "fatal": 1, "timeout": 1, "skip": 5, "pass": 2});
        assert_eq!(result(&row(true, ended)), said("3 test cases"));
        assert_eq!(
            failed_cases(&row(true, json!({"fatal": 2}))["args"]),
            Some(2)
        );
        assert_eq!(
            result(&row(true, json!({"timeout": 1}))),
            said("1 test case")
        );
        // a process whose exit the log lacks is not said to have exited with 0
        for exit in [None, Some(Value::Null)] {
            let mut lacking = row(true, json!({"fail": 1}));
            let args = lacking["args"].as_object_mut().unwrap();
            match exit {
                Some(exit) => args.insert("exit".to_owned(), exit),
                None => args.remove("exit"),
            };
            let said = "FAILED: 1 test case failed".to_owned();
            assert_eq!(result(&lacking), Some((said, true)));
        }
        // a process that is failed with no failed test case: its command failed, and the
        // row says nothing of test cases
        assert_eq!(result(&row(true, json!({"pass": 4}))), None);
        // one that has not failed, and a row that is of no test
        assert_eq!(result(&row(false, json!({"fail": 1}))), None);
        let action = json!({"name": "a", "ts": 0, "dur": 1, "args": {"failed": true}});
        assert_eq!(failed_cases(&action["args"]), None);
    }

    #[test]
    fn popup_names_measured_preparation_attempts_and_local_environment() {
        let local = json!({
            "ph": "X", "name": "t (test)", "ts": 0, "dur": 2_000,
            "args": {
                "kind": "local", "argv": ["t"], "cwd": "fbcode", "env_rule": "test_allowlist",
                "stages": {"daemon_us": 1_500, "execute_us": 500},
                "re": {"gap_pre_us": 1_000, "gap_post_us": 500,
                       "prepare_command_us": 400, "finish_action_us": 600}
            }
        });
        let ctx = PopupCtx {
            t0: 0,
            origin: Origin::Command,
            fetch_med_bps: None,
            iu_inflight: None,
        };
        let rows = popup_rows(&local, &ctx);
        let get = |k: &str| rows.iter().find(|r| r.key == k).map(|r| r.value.clone());
        assert_eq!(
            get("Working directory").unwrap(),
            "fbcode/ (relative to the project root)"
        );
        assert!(
            get("Environment")
                .unwrap()
                .starts_with("only the allow-listed variables")
        );
        let stages = get("Stages").unwrap();
        assert!(
            stages.contains("of which preparing the command 400us"),
            "{stages}"
        );
        assert!(
            stages.contains("of which finishing the action 500us"),
            "a measurement is shown no larger than its gap: {stages}"
        );

        let remote =
            json!({"re": {"kind": "remote", "execution_attempts": 3, "final_queue_us": 2_000}});
        let observations = re_observations(&remote).unwrap();
        assert!(
            observations.contains("RE attempted the action 3 times; the final attempt queued"),
            "{observations}"
        );
    }

    #[test]
    fn data_moved_keeps_logical_sizes_apart_from_measured_transfers() {
        let d = DataMoved::of(&json!({
            "bytes_in": 20_078_000_000.0,
            "bytes_out": 2048,
            "re": {"iu_bytes_uploaded": 0, "worker_bytes_in": 4096, "worker_bytes_out": -1}
        }));
        assert_eq!(d.inputs, Some(20_078_000_000.0));
        assert_eq!(d.outputs, Some(2048.0));
        assert_eq!(
            d.uploaded,
            Some(0.0),
            "a recorded zero upload is data, not absence"
        );
        assert_eq!(d.worker_in, Some(4096.0));
        assert_eq!(
            d.worker_out, None,
            "a negative count is rejected, not shown"
        );
        assert!(
            d.inputs_note()
                .contains("18.7 GiB of inputs had to be present")
        );
        assert!(
            d.inputs_note()
                .contains("4.0 KiB downloaded by the RE worker")
        );

        let local = DataMoved::of(&json!({"bytes_in": 1024}));
        assert_eq!((local.worker_in, local.outputs), (None, None));
        assert_eq!(local.outputs_note(), "output size not recorded");
    }

    #[test]
    fn upload_instrumentation_requires_a_valid_phase_or_digest_counter() {
        assert!(!iu_instrumented(&json!({"re": {"iu_bytes_uploaded": 42}})));
        assert!(iu_instrumented(&json!({"re": {"iu_sem_wait_us": 0}})));
        assert!(!iu_instrumented(&json!({"re": {
            "iu_sem_wait_us": 42,
            "invalid_counter_fields": ["iu_sem_wait_us"]
        }})));
        assert!(!iu_instrumented(&json!({"re": {"iu_sem_wait_us": -1}})));
    }

    #[test]
    fn cached_result_classification_explains_recorded_bitflags_step_without_changing_wall() {
        // A recorded bitflags metadata action, not a synthetic speedup.
        let mut args = json!({"cache": {}, "stages": {"cache_query_us": 1_564_032}});
        let mut before = CpAccounting::default();
        before.add_step(2_404_085, stages_of(&args).as_ref().map(|s| s.as_slice()));
        assert_eq!(before.unaccounted, 840_053);
        args["stages"]["cache_hit_us"] = 839_433.into();
        args["stages"]["prepare_us"] = 8.into();
        let mut after = CpAccounting::default();
        after.add_step(2_404_085, stages_of(&args).as_ref().map(|s| s.as_slice()));
        assert_eq!(after.total, before.total);
        assert_eq!(after.exec, 0);
        assert_eq!(after.unaccounted, 612);
        assert_eq!(after.overlap, 0);
        assert_eq!(
            recorded_lookup_us(&args),
            Some(1_564_032),
            "cache-hit simulation remains lookup-only"
        );
    }

    #[test]
    fn local_cache_diagnostics_do_not_invent_a_missing_parent_duration() {
        for total in [None, Some(json!(-1)), Some(json!("bad")), Some(json!(0))] {
            let mut args = json!({
                "stages": {"execute_us": 1},
                "re": {"local_cache": {"records": 1, "measured": 1, "outcomes": [[2, 1]]}}
            });
            if let Some(total) = &total {
                args["stages"]["local_cache_check_us"] = total.clone();
            }
            let lines = stage_lines(&args, 100, None, None).unwrap();
            let parent = lines
                .iter()
                .find(|line| line.stage == Some(STAGE_LOCAL_CACHE_IDX))
                .unwrap();
            if total == Some(json!(0)) {
                assert_eq!(parent.text, "local cache check 0us");
            } else {
                assert_eq!(
                    parent.text,
                    "local cache check not recorded (phase details below)"
                );
            }
            assert!(lines.iter().any(|line| line.text.contains("in-memory hit")));
        }
    }

    #[test]
    fn local_cache_diagnostics_are_nested_and_outcome_provenance_is_not_latency() {
        let args = json!({"stages": {"local_cache_check_us": 100},
            "re": {"local_cache": {
                "records": 4, "measured": 3,
                "persisted_probe_us": 0, "persisted_fetch_us": 99, "persisted_fetches": 2,
                "invalid_fields": ["persisted_fetch_us"],
                "field_records": {"persisted_probe_us": 1},
                "outcomes": [[2,1], [3,1], [91,1]],
            }}
        });
        let lines = stage_lines(&args, 100, None, None).unwrap();
        let text = lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "3/4 stage observations",
            "1/3 measured records",
            "in-memory hit",
            "persisted hit",
            "unknown outcome 91",
            "not the elapsed validation cost",
            "persisted-store entry fetch (invalid)",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("entry fetch 99"));
        assert_eq!(stages_of(&args).unwrap().iter().sum::<i64>(), 100);
        assert!(
            lines
                .iter()
                .filter(|line| line.stage.is_none())
                .all(|line| line.parent == Some(STAGE_LOCAL_CACHE_IDX))
        );
        assert!(cache_diagnostic_lines(&json!({}), "local_cache").is_empty());
    }

    #[test]
    fn cache_phase_details_are_nested_and_do_not_double_count_stage_totals() {
        let args = json!({"stages": {"prepare_us": 5, "cache_query_us": 30, "cache_hit_us": 60, "daemon_us": 5},
        "re": {
            "cache_query": {"records": 1, "measured": 1, "permit_wait_us": 20, "sdk_us": 10},
            "cache_hit": {"records": 1, "measured": 1, "tree_admission_us": 0, "tree_fetch_us": 10,
                "local_bookkeeping_us": 25, "declare_us": 25, "tree_count": 1}
        }});
        assert_eq!(stages_of(&args).unwrap().iter().sum::<i64>(), 100);
        let lines = stage_lines(&args, 100, None, None).unwrap();
        for (text, parent) in [
            ("waiting for a cache lookup slot 20", STAGE_LOOKUP_IDX),
            (
                "admitted client/SDK operation (not network RTT) 10",
                STAGE_LOOKUP_IDX,
            ),
            ("output-tree admission 0", STAGE_CACHE_HIT_IDX),
            (
                "output metadata construction and ownership claim 25",
                STAGE_CACHE_HIT_IDX,
            ),
            ("materializer declaration 25", STAGE_CACHE_HIT_IDX),
        ] {
            let line = lines.iter().find(|line| line.text.contains(text)).unwrap();
            assert_eq!(line.stage, None);
            assert_eq!(line.parent, Some(parent));
            assert!(!line.chip);
        }
        assert!(!lines.iter().any(|line| line.text.contains("not recorded")));
    }

    #[test]
    fn cache_phase_missing_invalid_and_partial_fields_are_not_measured_zeros() {
        let args = json!({"stages": {"cache_query_us": 30, "cache_hit_us": 60},
        "re": {
            "cache_query": {"records": 3, "measured": 2, "permit_wait_us": 20,
                "sdk_us": 123, "invalid_fields": ["sdk_us"],
                "field_records": {"permit_wait_us": 1}},
            "cache_hit": {"records": 1, "measured": 1, "tree_fetch_us": -1,
                "local_bookkeeping_us": 0, "tree_count": 0}
        }});
        let lines = stage_lines(&args, 100, None, None).unwrap();
        let text = lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "2/3 stage observations",
            "1/2 measured records",
            "SDK operation (not network RTT) (invalid)",
            "not recorded:",
            "output metadata construction and ownership claim 0",
            "output trees: 0",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(
            !text.contains("123"),
            "an explicit invalid marker overrides the numeric value"
        );
        assert!(!text.contains("output-tree fetch and typed decode 0"));
        assert!(!text.contains("materializer declaration 0"));
        assert_eq!(stages_of(&args).unwrap().iter().sum::<i64>(), 90);
        assert!(cache_child_lines(&json!({}), false).is_empty());
        assert!(cache_child_lines(&json!({"re": {"cache_query": {}}}), false).is_empty());
        assert!(
            re_observations(&json!({"re": {"invalid_cache_timing_records": 1}}))
                .unwrap()
                .contains("contradictory cache phase record")
        );
    }

    #[test]
    fn final_attempt_outcome_is_recorded_not_assumed_from_stage_end() {
        for (status, expected) in [
            ("Success", "succeeded"),
            ("Failure", "failed"),
            ("Timeout", "timed out"),
            ("Cancelled", "canceled"),
            ("Error", "error"),
            ("WorkerFailure", "worker failure"),
        ] {
            let args = json!({"winner": {"status": status}});
            assert!(final_attempt_outcome(&args).starts_with(expected));
        }
        for args in [
            json!({}),
            json!({"exit": 0}),
            json!({"winner": {"status": "Unknown"}}),
        ] {
            assert_eq!(
                final_attempt_outcome(&args),
                "outcome not recorded or unrecognized"
            );
        }
        let rec = json!({"ts": 0, "dur": 100, "args": {"tries": 2,
            "attempts": [{"status": "Cancelled", "dur_us": 50}],
            "winner": {"status": "Failure"}}});
        let rows = popup_rows(&rec, &PopupCtx::default());
        let attempts = &rows.iter().find(|r| r.key == "Attempts").unwrap().value;
        assert!(attempts.contains("attempt 2 — failed"), "{attempts}");
        assert!(!attempts.contains("succeeded"), "{attempts}");
    }

    #[test]
    fn counter_remainder_is_not_labeled_as_a_positioned_wait() {
        let args = json!({"stages": {"execute_us": 1_000_000}});
        let lines = stage_lines(&args, 10_000_000, None, None).unwrap();
        let remainder = lines
            .iter()
            .find(|r| r.text.starts_with("counter remainder"))
            .unwrap();
        assert!(remainder.text.contains("not a positioned wait"));
        assert_eq!(remainder.hover.as_deref(), Some(UNACCOUNTED_HELP));
    }

    #[test]
    fn legacy_attempt_count_without_outcomes_does_not_invent_failures() {
        let rec = json!({"ts": 0, "dur": 100, "args": {"tries": 3}});
        let rows = popup_rows(&rec, &PopupCtx::default());
        let attempts = &rows.iter().find(|r| r.key == "Attempts").unwrap().value;
        assert!(
            attempts.contains("earlier attempt outcomes were not recorded"),
            "{attempts}"
        );
        assert!(
            attempts.contains("final attempt: outcome not recorded"),
            "{attempts}"
        );
        for invented in ["failed", "timed out", "succeeded", "hybrid"] {
            assert!(!attempts.contains(invented), "{attempts}");
        }
    }

    #[test]
    fn legacy_cancellation_does_not_identify_a_hybrid_race_or_final_success() {
        let rec = json!({"ts": 0, "dur": 100, "args": {"tries": 2,
            "attempt_status": ["Cancelled"], "winner": {"status": "Failure"}}});
        let rows = popup_rows(&rec, &PopupCtx::default());
        let attempts = &rows.iter().find(|r| r.key == "Attempts").unwrap().value;
        assert!(
            attempts.contains("cancellation cause not recorded"),
            "{attempts}"
        );
        assert!(attempts.contains("final attempt: failed"), "{attempts}");
        for invented in [
            "hybrid",
            "losing side",
            "race",
            "succeeded",
            "not this action failing",
        ] {
            assert!(!attempts.contains(invented), "{attempts}");
        }
    }

    #[test]
    fn popup_remote_row_is_server_reported_only() {
        // client-side spans of the same windows already render as
        // Stages rows; repeating them here under "Remote" invites
        // double-reading one interval as two
        let rec = json!({
            "name": "r (cxx_compile)", "ts": 0, "dur": 2_000_000,
            "args": {"src": "cxx_compile", "exit": 0, "sig": 0,
                     "re": {"kind": "remote", "queue_us": 90_000,
                            "exec_us": 1_200_000,
                            "server_upload_us": 434_000,
                            "worker_wall_us": 1_500_000}}
        });
        let rows = popup_rows(&rec, &PopupCtx::default());
        let v = &rows.iter().find(|r| r.key == "Remote").unwrap().value;
        assert!(v.starts_with("server-reported:"), "{v}");
        assert!(v.contains("server upload 434.0ms"), "{v}");
        assert!(v.contains("worker wall 1.50s"), "{v}");
        assert!(!v.contains("queue"), "client spans stay out: {v}");
        // no server-side numbers recorded: no row at all
        let rec = json!({
            "name": "r (cxx_compile)", "ts": 0, "dur": 5,
            "args": {"src": "cxx_compile", "exit": 0, "sig": 0,
                     "re": {"kind": "remote", "queue_us": 90_000}}
        });
        let rows = popup_rows(&rec, &PopupCtx::default());
        assert!(!rows.iter().any(|r| r.key == "Remote"));
    }

    #[test]
    fn re_state_observations_do_not_change_stage_counters_or_existing_rows() {
        let old = json!({
            "name": "fallback (rustc)", "ts": 0, "dur": 100_000_000,
            "args": {"kind": "local", "re": {"queue_us": 1_000_000},
                "stages": {"queue_us": 1_000_000, "materialize_us": 20_000_000,
                    "execute_us": 30_000_000, "daemon_us": 10_000_000}}
        });
        let mut observed = old.clone();
        observed["args"]["re"]["worker_download_wait_us"] = json!(90_000_000);
        observed["args"]["re"]["worker_download_cancelled_wait_us"] = json!(80_000_000);
        observed["args"]["re"]["reported_first_enqueue_to_worker_us"] = json!(95_000_000);
        assert_eq!(stages_of(&old["args"]), stages_of(&observed["args"]));
        assert_eq!(
            stage_lines(&old["args"], 100_000_000, None, None),
            stage_lines(&observed["args"], 100_000_000, None, None),
            "overlapping observations must not enter the counter composition"
        );
        let before = popup_rows(&old, &PopupCtx::default());
        let after = popup_rows(&observed, &PopupCtx::default());
        assert_eq!(
            before,
            after
                .iter()
                .filter(|r| r.key != RE_OBSERVATIONS_KEY)
                .cloned()
                .collect::<Vec<_>>(),
            "old captures and all pre-existing rows retain their values"
        );
        let at = |key| after.iter().position(|r| r.key == key).unwrap();
        assert_eq!(at(RE_OBSERVATIONS_KEY), at("Stages") + 1);
        let text = &after[at(RE_OBSERVATIONS_KEY)].value;
        for expected in [
            "observed remote worker-download state",
            "client-side elapsed spans",
            "canceled portion",
            "subset",
            "may overlap local work",
            "not physical network service",
            "not queue wait",
            "worker activity and retries",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        for us in [90_000_000, 80_000_000, 95_000_000] {
            assert!(text.contains(&fmt_dur(us)), "{text}");
        }
        let prompt = analysis_prompt(&observed, "Why?", &PromptCtx::default());
        for line in text.lines() {
            assert!(prompt.contains(line), "prompt lost observation: {line}");
        }
    }

    #[test]
    fn re_observations_preserve_zero_and_do_not_invent_missing_fields() {
        for absent in [
            json!({}),
            json!({"re": {"queue_us": 50}}),
            json!({"re": {"worker_download_wait_us": null}}),
            json!({"re": {"worker_download_wait_us": "unknown"}}),
        ] {
            assert_eq!(re_observations(&absent), None, "{absent}");
        }
        let only_zero = json!({"re": {"worker_download_wait_us": 0}});
        let text = re_observations(&only_zero).unwrap();
        assert!(text.contains("state 0us"), "{text}");
        assert!(!text.contains("canceled portion") && !text.contains("first-enqueue"));

        let only_legacy = json!({"re": {"reported_first_enqueue_to_worker_us": 0}});
        let text = re_observations(&only_legacy).unwrap();
        assert!(text.contains("interval 0us") && text.contains("not queue wait"));
        assert!(!text.contains("worker-download state"));

        let rec = json!({"name": "no stage data", "args": only_zero});
        let rows = popup_rows(&rec, &PopupCtx::default());
        assert!(rows.iter().any(|r| r.key == RE_OBSERVATIONS_KEY));
        assert!(!rows.iter().any(|r| r.key == "Stages"));
        assert_eq!(rows.last().unwrap().key, "Digest");
        assert_eq!(stages_of(&rec["args"]), None);
    }

    #[test]
    fn queue_hover_warns_about_legacy_interval_without_relabeling_it_as_transfer() {
        let queue = STAGE_ORDER.iter().position(|k| *k == "queue_us").unwrap();
        let hover = stage_hover(queue, false);
        assert!(hover.contains("recorded remote queue wait"));
        assert!(hover.contains("Older converted captures"));
        assert!(hover.contains("first-enqueue-to-worker interval"));
        assert!(hover.contains("not a queue duration"));
    }

    #[test]
    fn where_a_step_ran_is_read_from_its_records_kind() {
        let ran = |args: Value| Ran::of(&args);
        for kind in ["remote", "remote_worker", "remote_deduplicated"] {
            assert_eq!(ran(json!({"kind": kind})), Ran::Remote, "{kind}");
        }
        for kind in ["local", "local_worker"] {
            assert_eq!(ran(json!({"kind": kind})), Ran::Local, "{kind}");
        }
        for kind in [
            "action_cache",
            "local_action_cache",
            "local_dep_file",
            "remote_dep_file_cache",
            "remote_served_from_cache",
        ] {
            assert_eq!(ran(json!({"kind": kind})), Ran::CacheHit, "{kind}");
        }
        for kind in ["simple", "deferred", "deferred_dep"] {
            assert_eq!(ran(json!({"kind": kind})), Ran::ByBuck2, "{kind}");
        }
        assert_eq!(
            ran(json!({"kind": "remote", "cache": {"hit": true}})),
            Ran::CacheHit,
            "a record with a cache object is a cache hit's, whatever its kind"
        );
        for kind in ["remote", "remote_worker", "remote_deduplicated"] {
            assert_eq!(
                ran(json!({"kind": kind, "execution_metadata": "reused"})),
                Ran::CacheHit,
                "a remote execution that the service answered from its cache ran nothing: {kind}"
            );
        }
        assert_eq!(ran(json!({"kind": "kind_14"})), Ran::Unknown);
        assert_eq!(ran(json!({})), Ran::Unknown);
    }

    /// Adds a step to `path` under `index`: its record, and the time it spent in each of the
    /// given stages.
    fn add_step(path: &mut PathEvidence, index: usize, args: Value, spent: &[(usize, i64)]) {
        let mut stages = [0; STAGE_N];
        for (si, us) in spent {
            stages[*si] = *us;
        }
        path.add(index, &StepEvidence::of(&args), Some(&stages));
    }

    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * MIB;

    /// Two steps on workers, two on the build machine and a cache hit. The third step spends
    /// the longest in input preparation.
    fn mixed_path() -> PathEvidence {
        let fetch = STAGE_FETCH_IDX;
        let mut path = PathEvidence::default();
        let remote = |inputs: f64, downloaded: f64| json!({"kind": "remote", "bytes_in": inputs, "re": {"worker_bytes_in": downloaded}});
        let local = |inputs: f64| json!({"kind": "local", "bytes_in": inputs});
        add_step(
            &mut path,
            0,
            remote(4.0 * GIB, 30.0 * MIB),
            &[(fetch, 30_000_000)],
        );
        add_step(
            &mut path,
            1,
            remote(5.0 * GIB, 20.0 * MIB),
            &[(fetch, 15_000_000)],
        );
        add_step(&mut path, 2, local(10.0 * GIB), &[(fetch, 35_000_000)]);
        add_step(&mut path, 3, local(8.0 * GIB), &[(fetch, 8_000_000)]);
        add_step(
            &mut path,
            4,
            json!({"kind": "action_cache", "bytes_in": GIB}),
            &[(STAGE_LOOKUP_IDX, 1_000_000)],
        );
        path
    }

    fn step_name(step: usize) -> String {
        ["first", "second", "the link", "fourth", "fifth"][step].to_owned()
    }

    #[test]
    fn a_stages_box_divides_its_time_by_where_the_steps_ran() {
        let path = mixed_path();
        let said = path.stage_box(
            STAGE_FETCH_IDX,
            88_000_000,
            "28%",
            Some("my-laptop"),
            &step_name,
        );
        assert_eq!(said.title, "Input preparation: 88 s (28% of this bar)");
        assert_eq!(
            said.says,
            "Getting each step's input files in place before it runs."
        );
        assert_eq!(
            said.headings,
            [
                "Where the step ran",
                "Time",
                "Steps",
                "Inputs",
                "Downloaded"
            ]
        );
        assert_eq!(
            said.lines,
            [
                ["On RE workers", "45 s", "2", "9.0 GiB", "50.0 MiB"],
                ["On my-laptop", "43 s", "2", "18.0 GiB", "not recorded"],
            ]
        );
        assert_eq!(
            said.longest.as_deref(),
            Some("Longest: the link, 35 s on my-laptop")
        );
        assert_eq!(
            said.mind,
            [
                "Input sizes include files that were already in place, so size divided by time \
              is not network speed."
            ]
        );

        // A trace that does not name its machine.
        let unnamed = path.stage_box(STAGE_FETCH_IDX, 88_000_000, "28%", None, &step_name);
        assert_eq!(unnamed.lines[1][0], "On the build machine");
        assert_eq!(
            unnamed.longest.as_deref(),
            Some("Longest: the link, 35 s on the build machine")
        );
    }

    /// A step is on a stage's line only when it spent time in the stage, and its numbers are
    /// counted there only.
    #[test]
    fn a_step_counts_in_a_stage_only_where_it_spent_time_in_it() {
        let path = mixed_path();
        let lookup = path.stage_box(STAGE_LOOKUP_IDX, 1_000_000, "<1%", None, &step_name);
        assert_eq!(lookup.title, "Cache lookup: 1.0 s (<1% of this bar)");
        assert_eq!(lookup.headings, ["Where the step ran", "Time", "Steps"]);
        assert_eq!(lookup.lines, [["Nowhere: a cache hit", "1.0 s", "1"]]);
        assert_eq!(lookup.longest, None, "one step is not the longest of any");

        // No step of the path spent time in this stage: there is nothing to divide.
        let queue = path.stage_box(STAGE_SLOT_IDX, 0, "0%", None, &step_name);
        assert!(queue.headings.is_empty() && queue.lines.is_empty());
        assert_eq!(queue.longest, None);

        // A cache hit's record gives the size of its inputs, but nothing ran that needed them:
        // the size is left out, which is not "not recorded". The time is one that a worker
        // reported, as the record does not say that the build machine timed it.
        let mut hit = PathEvidence::default();
        add_step(
            &mut hit,
            0,
            json!({"kind": "action_cache", "bytes_in": GIB}),
            &[(STAGE_FETCH_IDX, 2_000_000)],
        );
        let said = hit.stage_box(STAGE_FETCH_IDX, 2_000_000, "100%", None, &step_name);
        assert_eq!(said.lines, [["On RE workers", "2.0 s", "1", "\u{2014}"]]);

        // Beside a step that ran, the size is of that step alone, and says so.
        add_step(
            &mut hit,
            1,
            json!({"kind": "remote", "bytes_in": 3.0 * GIB}),
            &[(STAGE_FETCH_IDX, 1_000_000)],
        );
        let said = hit.stage_box(STAGE_FETCH_IDX, 3_000_000, "100%", None, &step_name);
        assert_eq!(
            said.lines,
            [["On RE workers", "3.0 s", "2", "3.0 GiB (1 of 2 steps)"]]
        );
    }

    /// The build machine's own timing of a stage is of work done there. Its time is on the
    /// build machine's line whatever the step's kind says: a cache hit can follow a real
    /// attempt on the build machine.
    #[test]
    fn time_that_the_build_machine_timed_itself_is_on_its_line() {
        let exec = STAGE_EXEC_IDX;
        let mut path = PathEvidence::default();
        // A cache hit after an attempt on the build machine that ran for 12 s.
        add_step(
            &mut path,
            0,
            json!({
                "kind": "action_cache", "cache": {}, "execution_metadata": "reused",
                "stages": {"execute_us": 12_000_000, "execute_source": "client_span"}
            }),
            &[(exec, 12_000_000), (STAGE_LOOKUP_IDX, 1_000_000)],
        );
        add_step(&mut path, 1, json!({"kind": "local"}), &[(exec, 3_000_000)]);
        let said = path.stage_box(exec, 15_000_000, "50%", Some("my-laptop"), &step_name);
        assert_eq!(said.lines, [["On my-laptop", "15 s", "2", "not recorded"]]);
        assert_eq!(
            said.longest.as_deref(),
            Some("Longest: first, 12 s on my-laptop")
        );
        // Its other stages are where a cache hit's are.
        let lookup = path.stage_box(STAGE_LOOKUP_IDX, 1_000_000, "3%", None, &step_name);
        assert_eq!(lookup.lines, [["Nowhere: a cache hit", "1.0 s", "1"]]);

        // An execution time with no such source is where the step's kind puts it.
        let mut hit = PathEvidence::default();
        add_step(
            &mut hit,
            0,
            json!({"kind": "action_cache"}),
            &[(exec, 2_000_000)],
        );
        let said = hit.stage_box(exec, 2_000_000, "100%", None, &step_name);
        assert_eq!(
            said.lines,
            [["Nowhere: a cache hit", "2.0 s", "1", "not recorded"]]
        );
    }

    /// The name of the input-preparation piece and the lines of its box are of the same
    /// places, also for a record whose kind and whose source of the time disagree.
    #[test]
    fn the_name_of_input_preparation_and_the_lines_of_its_box_agree() {
        let fetch = STAGE_FETCH_IDX;
        let timed_by_the_build_machine =
            json!({"materialize_us": 6_000_000, "materialize_source": "client_span"});
        let one = |args: Value| {
            let mut path = PathEvidence::default();
            add_step(&mut path, 0, args, &[(fetch, 6_000_000)]);
            let said = path.stage_box(fetch, 6_000_000, "100%", Some("my-laptop"), &step_name);
            let places: Vec<String> = said.lines.iter().map(|line| line[0].clone()).collect();
            (path.prepared(), places)
        };
        let locally = (Prepared::Locally, vec!["On my-laptop".to_owned()]);
        let on_workers = (Prepared::OnWorkers, vec!["On RE workers".to_owned()]);
        // A cache hit after an attempt on the build machine that prepared its inputs.
        assert_eq!(
            one(json!({"kind": "action_cache", "cache": {}, "stages": timed_by_the_build_machine})),
            locally
        );
        // A step that ran on a worker, with a time that the build machine timed.
        assert_eq!(
            one(json!({"kind": "remote", "stages": timed_by_the_build_machine})),
            locally
        );
        // A hit in the build machine's own cache.
        assert_eq!(
            one(json!({"kind": "local_dep_file", "stages": {"materialize_us": 6_000_000}})),
            locally
        );
        // A worker's own report.
        assert_eq!(
            one(json!({"kind": "remote", "stages": {"materialize_us": 6_000_000}})),
            on_workers
        );

        // Both on one path: the box says how much was on workers and how much on the build
        // machine, and the piece is named for neither.
        let mut path = PathEvidence::default();
        add_step(
            &mut path,
            0,
            json!({"kind": "remote", "bytes_in": GIB}),
            &[(fetch, 45_000_000)],
        );
        add_step(
            &mut path,
            1,
            json!({"kind": "action_cache", "cache": {}, "bytes_in": GIB, "stages": timed_by_the_build_machine}),
            &[(fetch, 6_000_000)],
        );
        add_step(
            &mut path,
            2,
            json!({"kind": "local", "bytes_in": 2.0 * GIB}),
            &[(fetch, 37_000_000)],
        );
        assert_eq!(path.prepared(), Prepared::Both);
        let said = path.stage_box(fetch, 88_000_000, "28%", Some("my-laptop"), &step_name);
        assert_eq!(
            said.lines,
            [
                ["On RE workers", "45 s", "1", "1.0 GiB"],
                // the cache hit's inputs are left out
                ["On my-laptop", "43 s", "2", "2.0 GiB (1 of 2 steps)"],
            ]
        );
    }

    /// Only a command run on a remote worker reports its CPU time, and not every one does. A
    /// number says how many of its line's steps it is from, where that is not all of them.
    #[test]
    fn a_number_that_only_some_steps_recorded_says_how_many() {
        let exec = STAGE_EXEC_IDX;
        let mut path = PathEvidence::default();
        add_step(
            &mut path,
            0,
            json!({"kind": "remote", "cpu_user_us": 17_000_000, "cpu_sys_us": 2_500_000}),
            &[(exec, 20_000_000)],
        );
        add_step(
            &mut path,
            1,
            json!({"kind": "remote"}),
            &[(exec, 11_000_000)],
        );
        add_step(
            &mut path,
            2,
            json!({"kind": "local"}),
            &[(exec, 46_000_000)],
        );
        add_step(
            &mut path,
            3,
            json!({"kind": "simple"}),
            &[(exec, 1_000_000)],
        );
        add_step(&mut path, 4, json!({}), &[(exec, 2_000_000)]);
        let said = path.stage_box(exec, 80_000_000, "24%", None, &step_name);
        assert_eq!(said.title, "Execution: 80 s (24% of this bar)");
        assert_eq!(
            said.headings,
            [
                "Where the step ran",
                "Time",
                "Steps",
                "CPU",
                "User",
                "System"
            ]
        );
        let some = |amount: &str| format!("{amount} (1 of 2 steps)");
        assert_eq!(
            said.lines,
            [
                vec![
                    "On RE workers".to_owned(),
                    "31 s".to_owned(),
                    "2".to_owned(),
                    // the two modes added up, where a step recorded no total
                    some("20 s"),
                    some("17 s"),
                    some("2.5 s"),
                ],
                ["On the build machine", "46 s", "1"]
                    .into_iter()
                    .chain(["not recorded"; 3])
                    .map(str::to_owned)
                    .collect(),
                ["Nowhere: Buck2 did it itself", "1.0 s", "1"]
                    .into_iter()
                    .chain(["not recorded"; 3])
                    .map(str::to_owned)
                    .collect(),
                ["Not recorded", "2.0 s", "1"]
                    .into_iter()
                    .chain(["not recorded"; 3])
                    .map(str::to_owned)
                    .collect(),
            ]
        );
        assert_eq!(
            said.longest.as_deref(),
            Some("Longest: the link, 46 s on the build machine")
        );
        assert!(
            said.mind.is_empty(),
            "execution has nothing to bear in mind"
        );

        // The first of a stage's numbers has its column even where no step recorded it. The
        // others have one only where some step did.
        let mut local = PathEvidence::default();
        add_step(
            &mut local,
            0,
            json!({"kind": "local"}),
            &[(exec, 5_000_000)],
        );
        let said = local.stage_box(exec, 5_000_000, "100%", None, &step_name);
        assert_eq!(
            said.headings,
            ["Where the step ran", "Time", "Steps", "CPU"]
        );
        assert_eq!(
            said.lines,
            [["On the build machine", "5.0 s", "1", "not recorded"]]
        );

        // A zero is not written to a record: a step that recorded one mode recorded the other
        // too, as none.
        let mut modes = PathEvidence::default();
        add_step(
            &mut modes,
            0,
            json!({"kind": "remote", "cpu_us": 3_000_000, "cpu_user_us": 3_000_000}),
            &[(exec, 4_000_000)],
        );
        add_step(
            &mut modes,
            1,
            json!({"kind": "remote", "cpu_us": 3_000_000, "cpu_sys_us": 3_000_000}),
            &[(exec, 4_000_000)],
        );
        let said = modes.stage_box(exec, 8_000_000, "100%", None, &step_name);
        assert_eq!(
            said.lines,
            [["On RE workers", "8.0 s", "2", "6.0 s", "3.0 s", "3.0 s"]]
        );
        assert_eq!(
            said.longest.as_deref(),
            Some("Longest: first, 4.0 s on an RE worker"),
            "of two steps as long as each other, the one that came first"
        );

        // A record with the total alone says nothing of the modes, and a total of zero is a
        // number that was recorded.
        let mut totals = PathEvidence::default();
        add_step(
            &mut totals,
            0,
            json!({"kind": "remote", "cpu_us": 0}),
            &[(exec, 4_000_000)],
        );
        let said = totals.stage_box(exec, 4_000_000, "100%", None, &step_name);
        assert_eq!(
            said.headings,
            ["Where the step ran", "Time", "Steps", "CPU"]
        );
        assert_eq!(
            said.lines,
            [[
                "On RE workers",
                "4.0 s",
                "1",
                crate::humanize::dur(0.0).as_str()
            ]]
        );
    }

    #[test]
    fn the_transfers_say_what_was_moved() {
        let mut path = PathEvidence::default();
        add_step(
            &mut path,
            0,
            json!({
                "kind": "remote", "bytes_out": 2.0 * MIB,
                "re": {"iu_bytes_uploaded": MIB, "worker_bytes_out": 3.0 * MIB}
            }),
            &[(STAGE_IU_IDX, 2_000_000), (STAGE_UPLOAD_IDX, 3_000_000)],
        );
        let uploaded = path.stage_box(STAGE_IU_IDX, 2_000_000, "40%", None, &step_name);
        assert_eq!(
            uploaded.headings,
            ["Where the step ran", "Time", "Steps", "Uploaded"]
        );
        assert_eq!(uploaded.lines, [["On RE workers", "2.0 s", "1", "1.0 MiB"]]);
        let outputs = path.stage_box(STAGE_UPLOAD_IDX, 3_000_000, "60%", None, &step_name);
        assert_eq!(
            outputs.headings,
            ["Where the step ran", "Time", "Steps", "Outputs", "Uploaded"]
        );
        assert_eq!(
            outputs.lines,
            [["On RE workers", "3.0 s", "1", "2.0 MiB", "3.0 MiB"]]
        );
    }

    #[test]
    fn a_path_that_is_still_being_read_gives_no_sums() {
        let mut path = mixed_path();
        path.unread = 2;
        let said = path.stage_box(STAGE_FETCH_IDX, 88_000_000, "28%", None, &step_name);
        assert_eq!(said.title, "Input preparation: 88 s (28% of this bar)");
        assert!(said.headings.is_empty() && said.lines.is_empty());
        assert_eq!(said.longest, None);
        assert_eq!(said.mind, ["Still reading 2 steps of the path."]);
    }

    #[test]
    fn one_actions_box_has_one_line_and_no_longest_step() {
        let said = action_stage_box(
            STAGE_FETCH_IDX,
            35_000_000,
            "72%",
            &json!({"kind": "local", "bytes_in": 4.0 * GIB}),
            Some("my-laptop"),
        );
        assert_eq!(said.title, "Input preparation: 35 s (72% of this bar)");
        assert_eq!(said.lines, [["On my-laptop", "35 s", "1", "4.0 GiB"]]);
        assert_eq!(said.longest, None);
    }

    #[test]
    fn a_box_reads_as_lines_of_text_too() {
        let path = mixed_path();
        let said = path.stage_box(STAGE_FETCH_IDX, 88_000_000, "28%", None, &step_name);
        assert_eq!(
            said.text().lines().collect::<Vec<_>>(),
            [
                "Input preparation: 88 s (28% of this bar)",
                "Getting each step's input files in place before it runs.",
                "",
                "Where the step ran  Time  Steps  Inputs  Downloaded",
                "On RE workers  45 s  2  9.0 GiB  50.0 MiB",
                "On the build machine  43 s  2  18.0 GiB  not recorded",
                "",
                "Longest: the link, 35 s on the build machine",
                "",
                "Input sizes include files that were already in place, so size divided by time is \
                 not network speed.",
            ]
        );
        let plain = StageBox::of("Unaccounted", 1_500_000, "2%", "Time that is not covered.");
        assert_eq!(
            plain.text(),
            "Unaccounted: 1.5 s (2% of this bar)\nTime that is not covered."
        );
    }

    /// A box is for a reader who has not seen the glossary: its words are plain ones.
    #[test]
    fn every_box_is_in_plain_words() {
        fn plain(text: &str) {
            for short in ["CAS", "SDK", "TTL"] {
                assert!(!text.contains(short), "{short} in: {text}");
            }
            // in any case: a sentence can begin with one
            let lower = text.to_lowercase();
            for word in ["materializ", "daemon", "span", "client", "counter"] {
                assert!(!lower.contains(word), "{word} in: {text}");
            }
        }
        let named = |name: &str, says: &str| {
            assert!(
                name.starts_with(|first: char| first.is_ascii_uppercase()),
                "{name}"
            );
            assert!(says.ends_with('.'), "{says}");
            plain(name);
            plain(says);
        };
        for (si, stage) in STAGES.iter().enumerate() {
            named(stage.plain, stage.says);
            stage.mind.into_iter().for_each(plain);
            for (heading, _) in stage_numbers(si) {
                plain(heading);
            }
        }
        // The pieces of a bar that are not stages.
        for (name, says) in [
            BOX_UNACCOUNTED,
            BOX_NOT_MEASURED,
            BOX_SIMULATED,
            BOX_REMAINDER,
        ] {
            named(name, says);
        }
        // The lines of a box's table, and what is said of the longest step.
        plain(WHERE);
        for place in Place::ALL {
            plain(&place.line(None));
            plain(&place.of_one_step(None));
        }
    }

    /// `docs/stages.md` is the taxonomy's prose definition, and a reader
    /// who finds it disagreeing with the code has no way to tell which
    /// one is lying. Its band table is therefore checked against the
    /// arrays rather than maintained by hand.
    #[test]
    fn stage_doc_table_matches_the_arrays() {
        // The buck test target hands the built docs over in
        // `RETRACE_DOCS`; the OSS cargo build has no such target and
        // reads the sources where they sit. Neither is available to a
        // bare `rustc --test`, which skips rather than fails.
        let Some(dir) = std::env::var("RETRACE_DOCS")
            .ok()
            .or_else(|| option_env!("CARGO_MANIFEST_DIR").map(|d| format!("{d}/docs")))
        else {
            return;
        };
        let path = std::path::Path::new(&dir).join("stages.md");
        let doc = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let rows: Vec<(usize, &str, &str)> = doc
            .lines()
            .filter_map(|l| {
                let mut c = l.strip_prefix('|')?.split('|').map(str::trim);
                let n: usize = c.next()?.parse().ok()?;
                let key = c.next()?.strip_prefix('`')?.strip_suffix('`')?;
                Some((n, key, c.next()?))
            })
            .collect();
        assert_eq!(
            rows.len(),
            STAGE_N,
            "docs/stages.md must document every band exactly once"
        );
        for (i, (n, key, label)) in rows.iter().enumerate() {
            assert_eq!(*n, i, "docs/stages.md band rows must be in display order");
            assert_eq!(*key, STAGE_ORDER[i], "docs/stages.md band {i} key");
            assert_eq!(*label, STAGES[i].label, "docs/stages.md band {i} label");
        }
    }

    #[test]
    fn slow_stage_marks_follow_the_intents() {
        let n = STAGE_ORDER.len();
        let up = STAGE_ORDER.iter().position(|k| *k == "upload_us").unwrap();
        let fe = STAGE_FETCH_IDX;
        let lk = STAGE_ORDER
            .iter()
            .position(|k| *k == "cache_query_us")
            .unwrap();
        let reds = |m: &[StageMark]| m.iter().filter(|&&x| x == StageMark::Red).count();
        let bolds = |m: &[StageMark]| m.iter().filter(|&&x| x == StageMark::Bold).count();

        // Aaron's jemalloc screenshot: wall 15.53s, upload 13.43s,
        // exec 552.5ms — exactly the upload row pops red
        let mut st = vec![0i64; n];
        st[up] = 13_430_000;
        st[STAGE_EXEC_IDX] = 552_500;
        let m = slow_stage_marks(15_530_000, &st);
        assert_eq!(m[up], StageMark::Red);
        assert_eq!((reds(&m), bolds(&m)), (1, 0));

        // Aaron's 97%+93% popup: two over-threshold waits — ONE red
        // (the larger), the other bolds; never two reds
        let mut st = vec![0i64; n];
        st[up] = 9_700_000;
        st[fe] = 9_300_000;
        let m = slow_stage_marks(10_000_000, &st);
        assert_eq!(m[up], StageMark::Red);
        assert_eq!(m[fe], StageMark::Bold);
        assert_eq!(reds(&m), 1);

        // unaccounted time is nobody's wait: exec 4s of a 10s wall
        // with only a 400ms lookup recorded must NOT paint the lookup
        // red just because 5.6s went unaccounted
        let mut st = vec![0i64; n];
        st[STAGE_EXEC_IDX] = 4_000_000;
        st[lk] = 400_000;
        assert!(
            slow_stage_marks(10_000_000, &st)
                .iter()
                .all(|&x| x == StageMark::None)
        );

        // healthy action: exec 90% of wall — nothing marks, even with
        // a 300ms lookup
        let mut st = vec![0i64; n];
        st[STAGE_EXEC_IDX] = 9_000_000;
        st[lk] = 300_000;
        assert!(
            slow_stage_marks(10_000_000, &st)
                .iter()
                .all(|&x| x == StageMark::None)
        );

        // all-sub-second action: nothing
        let mut st = vec![0i64; n];
        st[up] = 700_000;
        assert!(
            slow_stage_marks(800_000, &st)
                .iter()
                .all(|&x| x == StageMark::None)
        );

        // execution is never marked, no matter how large
        let mut st = vec![0i64; n];
        st[STAGE_EXEC_IDX] = 9_500_000;
        assert!(
            slow_stage_marks(10_000_000, &st)
                .iter()
                .all(|&x| x == StageMark::None)
        );

        // fallback: no single stage reaches 25%, but RECORDED waits
        // are over half the wall — exactly the largest paints red
        let mut st = vec![0i64; n];
        st[STAGE_EXEC_IDX] = 2_000_000;
        st[lk] = 2_000_000;
        st[up] = 2_400_000;
        st[fe] = 800_000;
        let m = slow_stage_marks(10_000_000, &st);
        assert_eq!(m[up], StageMark::Red);
        assert_eq!((reds(&m), bolds(&m)), (1, 0));
    }

    #[test]
    fn stage_lines_suffix_and_rate_labels() {
        let a = json!({
            "stages": {"upload_us": 13_430_000, "execute_us": 552_500,
                       "materialize_us": 31_600},
            "bytes_in": 14_540.8,
        });
        let lines = stage_lines(&a, 15_530_000, None, None).unwrap();
        let slow: Vec<_> = lines.iter().filter(|l| l.slow).collect();
        assert_eq!(slow.len(), 1);
        assert!(slow[0].text.contains("(86% of wall)"), "{}", slow[0].text);
        // the byte line nests under the fetch stage, right after it
        let fi = lines
            .iter()
            .position(|l| l.stage == Some(STAGE_FETCH_IDX))
            .unwrap();
        assert!(
            lines[fi + 1].text.starts_with("    logical inputs"),
            "bytes are the fetch stage's data: {}",
            lines[fi + 1].text
        );
        assert!(
            lines[fi + 2]
                .text
                .contains("effective input preparation rate"),
            "the rate must say whose rate it is: {}",
            lines[fi + 2].text
        );
        assert!(!lines[fi + 2].chip && !lines[fi + 2].slow);
    }

    #[test]
    fn every_stage_has_a_composed_hover() {
        for (si, stage) in STAGES.iter().enumerate() {
            assert!(!stage.label.is_empty() && !stage.help.is_empty(), "{si}");
            let h = stage_hover(si, false);
            let prov = stage.prov.text();
            assert!(h.starts_with(prov), "provenance leads the hover: {h}");
            let def = h.find(stage.help).unwrap_or_else(|| panic!("{si}: {h}"));
            assert!(def > prov.len(), "the definition follows it: {h}");
            match stage.caveat {
                Some(c) => assert!(h.ends_with(c), "the caveat trails both: {h}"),
                None => assert!(h.ends_with(stage.help), "{h}"),
            }
        }
        // the one entry that depends on where the action ran
        assert_eq!(
            stage_prov(STAGE_FETCH_IDX, true),
            StageProv::LocalMaterializer
        );
        assert_eq!(stage_prov(STAGE_FETCH_IDX, false), StageProv::Worker);
        assert_eq!(stage_prov(STAGE_EXEC_IDX, true), StageProv::Client);
        for si in (0..STAGE_N).filter(|si| *si != STAGE_FETCH_IDX && *si != STAGE_EXEC_IDX) {
            assert_eq!(stage_prov(si, true), STAGES[si].prov, "{si}");
        }
    }

    #[test]
    fn text_surfaces_keep_provenance() {
        // the GUI hangs provenance off hovers; the copied popup and the
        // analysis prompt see only this joined string
        let rec = json!({
            "name": "t (cxx_compile)", "ts": 0, "dur": 10_000_000,
            "args": {"src": "cxx_compile", "exit": 0, "sig": 0, "kind": "remote",
                     "stages": {"cache_query_us": 100, "execute_us": 3_000_000,
                                "daemon_us": 2_000_000}}
        });
        let rows = popup_rows(&rec, &PopupCtx::default());
        let v = &rows.iter().find(|r| r.key == "Stages").unwrap().value;
        let last = v.lines().last().unwrap();
        assert_eq!(
            last,
            "(cache lookup: client-side span; execution: measured by the worker; \
             client residual: derived \u{2014} residual elapsed time, not measured CPU)",
            "{v}"
        );
        // a stage the record does not have is never named
        assert!(!last.contains("worker input prep"), "{last}");
        // and local execution moves the fetch entry here too
        let a = json!({
            "kind": "local",
            "stages": {"materialize_us": 1_000_000, "execute_us": 3_000_000},
        });
        let lines = stage_lines(&a, 5_000_000, None, None).unwrap();
        assert_eq!(
            stages_prov_line(&lines, true),
            "(local input prep: measured by this machine's materializer; \
             execution: client-side span)"
        );
    }

    #[test]
    fn upload_state_and_local_materialization_keep_their_recorded_sources() {
        let mut args = json!({"kind": "remote", "stages": {
            "upload_us": 100, "upload_source": "client_state",
            "materialize_us": 200, "materialize_source": "client_span"
        }});
        let upload = STAGE_ORDER
            .iter()
            .position(|&key| key == "upload_us")
            .unwrap();
        assert_eq!(stage_prov_for_args(upload, &args), StageProv::RemoteState);
        assert_eq!(
            stage_prov_for_args(STAGE_FETCH_IDX, &args),
            StageProv::Client
        );
        args["stages"]["upload_source"] = json!("worker");
        assert_eq!(stage_prov_for_args(upload, &args), StageProv::Worker);
        let result = STAGE_ORDER
            .iter()
            .position(|&key| key == "result_wait_us")
            .unwrap();
        assert_eq!(stage_prov_for_args(result, &args), StageProv::Legacy);
        assert!(!stage_hover(result, false).contains("queueing inside the client"));
    }

    #[test]
    fn local_fetch_is_not_a_worker() {
        // Aaron's 7.1 GiB local link: the fetch was THIS machine's
        // materializer, and both the label and the hover must say so
        let a = json!({
            "kind": "local",
            "stages": {"materialize_us": 188_000_000, "execute_us": 3_000_000},
            "bytes_in": 7_624_000_000.0,
        });
        let lines = stage_lines(&a, 200_000_000, None, None).unwrap();
        let fetch = lines
            .iter()
            .find(|l| l.stage == Some(STAGE_FETCH_IDX))
            .unwrap();
        assert!(
            fetch.text.starts_with("local input preparation"),
            "{}",
            fetch.text
        );
        let prov = fetch.hover.as_deref().unwrap();
        assert!(prov.contains("this machine's materializer"), "{prov}");
        // the fetch row's own byte and rate children answer to it too
        assert_eq!(
            lines
                .iter()
                .find(|l| l.text.contains("inputs 7"))
                .unwrap()
                .hover
                .as_deref(),
            Some(prov)
        );
        // remote stays a worker
        let a = json!({
            "kind": "remote",
            "stages": {"materialize_us": 1_000_000, "execute_us": 3_000_000},
        });
        let lines = stage_lines(&a, 5_000_000, None, None).unwrap();
        let fetch = lines
            .iter()
            .find(|l| l.stage == Some(STAGE_FETCH_IDX))
            .unwrap();
        assert!(
            fetch.text.starts_with("worker input preparation"),
            "{}",
            fetch.text
        );
        assert!(
            fetch
                .hover
                .as_deref()
                .unwrap()
                .starts_with("measured by the worker"),
            "{:?}",
            fetch.hover
        );
    }

    #[test]
    fn input_preparation_is_named_by_where_it_was_done() {
        for (prepared, chip, label) in [
            (
                Prepared::OnWorkers,
                "worker input prep",
                "worker input preparation (CAS)",
            ),
            (
                Prepared::Locally,
                "local input prep",
                "local input preparation (CAS)",
            ),
            (Prepared::Both, "input prep", "input preparation (CAS)"),
        ] {
            assert_eq!(stage_chip(STAGE_FETCH_IDX, prepared), chip);
            assert_eq!(stage_label(STAGE_FETCH_IDX, prepared), label);
            // no other stage is named by it
            for si in (0..STAGE_N).filter(|si| *si != STAGE_FETCH_IDX) {
                assert_eq!(stage_chip(si, prepared), STAGES[si].chip);
                assert_eq!(stage_label(si, prepared), STAGES[si].label);
            }
        }
        assert_eq!(Prepared::for_action(true), Prepared::Locally);
        assert_eq!(Prepared::for_action(false), Prepared::OnWorkers);
    }

    #[test]
    fn inputs_are_prepared_on_the_build_machine_for_what_runs_there() {
        assert!(fetched_locally(&json!({"kind": "local"})));
        assert!(fetched_locally(&json!({"kind": "local_worker"})));
        // The command's result came from a worker, and the time is of an attempt on the build
        // machine: no worker reported one.
        assert!(fetched_locally(&json!({
            "kind": "remote",
            "stages": {"materialize_us": 5, "materialize_source": "client_span"}
        })));
        assert!(!fetched_locally(
            &json!({"kind": "remote", "stages": {"materialize_us": 5}})
        ));
        assert!(!fetched_locally(&json!({"kind": "action_cache"})));
        assert!(!fetched_locally(&json!({})));
    }

    #[test]
    fn a_time_the_build_machine_measured_is_not_called_a_workers() {
        // A worker gave the result, yet none prepared inputs for it in this build: the attempt
        // on the build machine did, and the client timed it.
        let a = json!({
            "kind": "remote",
            "stages": {
                "materialize_us": 6_000_000, "materialize_source": "client_span",
                "upload_us": 5_000_000
            },
        });
        let lines = stage_lines(&a, 10_000_000, None, None).unwrap();
        let line = |si: usize| lines.iter().find(|l| l.stage == Some(si)).unwrap();
        let fetch = line(STAGE_FETCH_IDX);
        assert!(
            fetch.text.starts_with("local input preparation (CAS) "),
            "{}",
            fetch.text
        );
        let hover = fetch.hover.as_deref().unwrap();
        assert!(
            hover.contains("local input preparation (CAS): making the action's inputs present"),
            "{hover}"
        );
        // A line that names the stage as the one it overlaps names it the same way.
        let upload = line(STAGE_UPLOAD_IDX);
        assert!(
            upload
                .text
                .ends_with("(with local input prep, counters exceed wall)"),
            "{}",
            upload.text
        );
        assert_eq!(
            stages_prov_line(&lines, false),
            "(local input prep: client-side span; outputs upload: measured by the worker)"
        );
    }

    #[test]
    fn a_path_names_input_preparation_by_where_its_steps_had_it_done() {
        let on_a_worker = StepEvidence::of(&json!({
            "kind": "remote", "stages": {"materialize_us": 3_000_000}
        }));
        let on_the_machine = StepEvidence::of(&json!({
            "kind": "local", "stages": {"materialize_us": 2_000_000}
        }));
        let cache_hit = StepEvidence::of(&json!({"kind": "action_cache"}));
        assert!(!on_a_worker.fetched_locally);
        assert!(on_the_machine.fetched_locally);
        // The time each step spent preparing its inputs, as its stage counters give it.
        let spent = |us: i64| {
            let mut stages = [0; STAGE_N];
            stages[STAGE_FETCH_IDX] = us;
            stages
        };

        let mut path = PathEvidence::default();
        path.add(0, &cache_hit, Some(&spent(0)));
        // a step whose record has no stage counters has no such time either
        path.add(1, &on_the_machine, None);
        assert_eq!(
            path.prepared(),
            Prepared::OnWorkers,
            "with no such time on the path, the stage keeps its own name"
        );
        path.add(2, &on_a_worker, Some(&spent(3_000_000)));
        assert_eq!(path.prepared(), Prepared::OnWorkers);
        path.add(3, &on_the_machine, Some(&spent(2_000_000)));
        path.add(4, &on_the_machine, Some(&spent(2_000_000)));
        assert_eq!(path.prepared(), Prepared::Both);

        let mut local = PathEvidence::default();
        local.add(0, &on_the_machine, Some(&spent(2_000_000)));
        local.add(1, &cache_hit, Some(&spent(0)));
        assert_eq!(local.prepared(), Prepared::Locally);

        // Until every step is read, the name claims neither place.
        local.unread = 1;
        assert_eq!(local.prepared(), Prepared::Both);
    }

    #[test]
    fn a_paths_hover_says_who_measured_its_input_preparation() {
        let fetch = STAGE_FETCH_IDX;
        let on_workers = path_stage_hover(fetch, Prepared::OnWorkers);
        assert_eq!(on_workers, stage_hover(fetch, false));
        assert!(
            on_workers.starts_with(
                "measured by the worker\n\nworker input preparation (CAS): preparing the \
                 assigned worker's inputs"
            ),
            "{on_workers}"
        );

        let locally = path_stage_hover(fetch, Prepared::Locally);
        assert!(
            locally.starts_with(
                "measured by this machine's materializer\n\nlocal input preparation (CAS): \
                 making the action's inputs present on the build machine"
            ),
            "{locally}"
        );
        assert!(!locally.contains("worker"), "{locally}");

        let both = path_stage_hover(fetch, Prepared::Both);
        assert!(
            both.starts_with(
                "measured by the worker for the steps that ran on one, and measured by this \
                 machine's materializer for the steps that ran on the build machine\n\ninput \
                 preparation (CAS): making a step's inputs present where it runs."
            ),
            "{both}"
        );
        let caveat = STAGES[fetch].caveat.unwrap();
        for hover in [&on_workers, &locally, &both] {
            assert!(hover.ends_with(caveat), "{hover}");
        }

        // Where inputs were prepared changes what no other stage says.
        for si in (0..STAGE_N).filter(|si| *si != fetch) {
            for prepared in [Prepared::OnWorkers, Prepared::Locally, Prepared::Both] {
                assert_eq!(path_stage_hover(si, prepared), stage_hover(si, false));
            }
        }
    }

    #[test]
    fn input_preparation_rate_context_is_not_a_network_comparison() {
        // 276 MiB at ~5.5 MiB/s against a 157 MiB/s build median: the
        // context sentence appears without claiming a network slowdown.
        let a = json!({
            "kind": "local",
            "stages": {"materialize_us": 50_540_000, "execute_us": 3_000_000},
            "bytes_in": 289_500_000.0,
        });
        let med = 157.0 * 1024.0 * 1024.0;
        let lines = stage_lines(&a, 53_780_000, Some(med), None).unwrap();
        let rate = lines
            .iter()
            .find(|l| l.text.contains("effective input preparation rate"))
            .unwrap();
        assert!(rate.text.contains("build median"), "{}", rate.text);
        assert!(rate.text.contains("logical input sets"), "{}", rate.text);
        assert!(rate.text.contains("not network bandwidth"), "{}", rate.text);
        assert!(
            rate.text
                .contains("input trees, caches and workers can differ"),
            "{}",
            rate.text
        );
        assert!(!rate.text.contains("slower"), "{}", rate.text);
        assert!(
            !rate.slow,
            "an uncontrolled rate comparison does not diagnose a fault"
        );
        // Small logical input sets never get the median context.
        let a = json!({
            "stages": {"materialize_us": 31_600, "execute_us": 552_500},
            "bytes_in": 14_540.8,
        });
        let lines = stage_lines(&a, 15_530_000, Some(med), None).unwrap();
        let rate = lines
            .iter()
            .find(|l| l.text.contains("effective input preparation rate"))
            .unwrap();
        assert!(!rate.text.contains("build median"), "{}", rate.text);
        assert!(!rate.slow);
    }

    #[test]
    fn local_output_hashing_is_a_nested_counter_not_a_second_band() {
        let args = json!({"stages": {
            "hashing_us": 1_800_000, "hashing_source": "local_outputs",
            "local_finalize_outputs_us": 1_200_000, "cas_artifact_us": 100,
        }});
        let composition = stages_of(&args).unwrap();
        assert_eq!(composition[STAGE_HASH_IDX], 0);
        assert_eq!(composition[STAGE_FINALIZE_IDX], 1_200_000);
        assert_eq!(composition[STAGE_CAS_ARTIFACT_IDX], 100);
        assert_eq!(args["stages"]["hashing_us"], 1_800_000);
        let lines = stage_lines(&args, 1_200_100, None, None).unwrap();
        assert!(!lines.iter().any(|l| l.stage == Some(STAGE_HASH_IDX)));
        let hash = lines
            .iter()
            .find(|l| l.text.contains("local output hashing"))
            .unwrap();
        assert_eq!(hash.parent, Some(STAGE_FINALIZE_IDX));
        assert!(hash.text.contains("included above, may overlap"));
        assert!(!hash.slow && !hash.bold);
        let accounting = cp_accounting(1_200_100, &composition, 0, 0);
        assert_eq!(accounting.unaccounted, 0);
        assert_eq!(accounting.overlap, 0);
    }

    #[test]
    fn hash_parent_requires_explicit_source_and_a_valid_present_counter() {
        for (source, parent, contribution) in [
            (json!("local_outputs"), json!(12), 0),
            (json!("local_outputs"), json!(0), 0),
            (json!("local_outputs"), Value::Null, 18),
            (json!("local_outputs"), json!(-1), 18),
            (json!("local_outputs"), json!("12"), 18),
            (json!("worker"), json!(12), 18),
            (Value::Null, json!(12), 18),
            (json!(true), json!(12), 18),
        ] {
            let args = json!({"stages": {
                "hashing_us": 18, "hashing_source": source,
                "local_finalize_outputs_us": parent,
            }});
            assert_eq!(
                stages_of(&args).unwrap()[STAGE_HASH_IDX],
                contribution,
                "{args}"
            );
        }
        assert!(stages_of(&json!({"stages": {"hashing_source": "local_outputs"}})).is_none());
        let zero = json!({"stages": {"hashing_source": "local_outputs", "hashing_us": 18, "local_finalize_outputs_us": 0}});
        let lines = stage_lines(&zero, 18, None, None).unwrap();
        assert!(lines.iter().any(|l| l.stage == Some(STAGE_FINALIZE_IDX)));
        assert!(lines.iter().any(|l| l.parent == Some(STAGE_FINALIZE_IDX)));
    }

    #[test]
    fn concurrent_stages_are_honest() {
        // upload 97% and fetch 93% of the same wall: one red with the
        // share, the other bold with counter excess, plus the bar
        // footnote — no unsupported concurrency claim
        let up = STAGE_ORDER.iter().position(|k| *k == "upload_us").unwrap();
        let a = json!({
            "stages": {"upload_us": 9_700_000, "materialize_us": 9_300_000,
                       "execute_us": 400_000},
        });
        let lines = stage_lines(&a, 10_000_000, None, None).unwrap();
        let red: Vec<_> = lines.iter().filter(|l| l.slow).collect();
        assert_eq!(red.len(), 1);
        assert_eq!(red[0].stage, Some(up));
        assert!(red[0].text.contains("(97% of wall)"), "{}", red[0].text);
        let bold = lines.iter().find(|l| l.bold).unwrap();
        assert_eq!(bold.stage, Some(STAGE_FETCH_IDX));
        assert!(
            bold.text
                .contains("(with outputs upload, counters exceed wall)"),
            "{}",
            bold.text
        );
        assert!(!bold.text.contains("% of wall"), "{}", bold.text);
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("stage counters exceed wall time")),
            "excess counters get the bar footnote"
        );
        assert!(
            lines
                .iter()
                .all(|l| !l.text.contains("ran at the same time"))
        );
        // A second candidate whose counters fit keeps its share suffix.
        let a = json!({
            "stages": {"upload_us": 4_000_000, "materialize_us": 3_000_000,
                       "execute_us": 400_000},
        });
        let lines = stage_lines(&a, 10_000_000, None, None).unwrap();
        let bold = lines.iter().find(|l| l.bold).unwrap();
        assert!(bold.text.contains("(30% of wall)"), "{}", bold.text);
        assert!(
            !lines
                .iter()
                .any(|l| l.text.contains("stage counters exceed wall time")),
            "no footnote when stages fit inside the wall"
        );
    }

    #[test]
    fn cp_accounting_reconciles_exactly() {
        // stages fit inside the wall: exec + waits + unaccounted == total
        let mut totals = [0i64; STAGE_ORDER.len()];
        totals[STAGE_EXEC_IDX] = 400;
        totals[0] = 100;
        totals[1] = 200;
        let acc = cp_accounting(1000, &totals, 0, 0);
        assert_eq!(acc.exec, 400, "exec reads the execute stage");
        assert_eq!(acc.waits, 300, "waits are the non-exec stage time");
        assert_eq!(acc.unaccounted, 300);
        assert_eq!(acc.overlap, 0);
        assert_eq!(
            acc.exec + acc.waits + acc.unaccounted + acc.unmeasured,
            acc.total,
            "no clamping: the parts tile the wall exactly"
        );

        // steps carrying no stage counters come out of unaccounted, not
        // out of the wall: the tool must not read a missing counter as
        // measured idleness
        let acc = cp_accounting(1000, &totals, 250, 3);
        assert_eq!(acc.unmeasured, 250);
        assert_eq!(acc.n_unmeasured, 3);
        assert_eq!(
            acc.unaccounted, 50,
            "unaccounted is what is left after both"
        );
        assert_eq!(
            acc.exec + acc.waits + acc.unaccounted + acc.unmeasured,
            acc.total
        );

        // counters exceed the wall: retain the excess rather than
        // silently clamping a negative remainder to zero. Durations
        // alone do not establish an exact temporal overlap.
        let acc = cp_accounting(500, &totals, 0, 0);
        assert_eq!(acc.unaccounted, 0);
        assert_eq!(acc.overlap, 200, "overlap = staged - total");
        assert_eq!(acc.exec + acc.waits, acc.total + acc.overlap);

        // an unmeasured step is wall the stages cannot also claim
        let acc = cp_accounting(800, &totals, 200, 1);
        assert_eq!(acc.unaccounted, 0);
        assert_eq!(acc.overlap, 100, "overlap counts unmeasured wall too");
    }

    #[test]
    fn cp_accounting_keeps_each_actions_residual_and_excess() {
        let mut first = [0i64; STAGE_N];
        first[STAGE_EXEC_IDX] = 5_000_000;
        first[STAGE_FETCH_IDX] = 10_000_000;
        let mut second = [0i64; STAGE_N];
        second[STAGE_EXEC_IDX] = 1_000_000;
        let mut acc = CpAccounting::default();
        acc.add_step(10_000_000, Some(&first));
        acc.add_step(10_000_000, Some(&second));
        assert_eq!(acc.total, 20_000_000);
        assert_eq!(acc.exec, 6_000_000);
        assert_eq!(acc.waits, 10_000_000);
        assert_eq!(acc.unaccounted, 9_000_000);
        assert_eq!(acc.overlap, 5_000_000);
        assert_eq!(
            acc.exec + acc.waits + acc.unaccounted + acc.unmeasured,
            acc.total + acc.overlap,
            "the counter composition exceeds wall by the retained per-action excess"
        );
    }

    #[test]
    fn cp_accounting_separates_missing_zero_and_normal_measurements() {
        let mut acc = CpAccounting::default();
        acc.add_step(7, None);
        acc.add_step(3, Some(&[0; STAGE_N]));
        acc.add_step(0, Some(&[0; STAGE_N]));
        let mut normal = [0i64; STAGE_N];
        normal[STAGE_EXEC_IDX] = 6;
        normal[STAGE_LOOKUP_IDX] = 2;
        acc.add_step(10, Some(&normal));
        assert_eq!(acc.total, 20);
        assert_eq!(acc.exec, 6);
        assert_eq!(acc.waits, 2);
        assert_eq!(acc.unaccounted, 5);
        assert_eq!(acc.unmeasured, 7);
        assert_eq!(acc.n_unmeasured, 1);
        assert_eq!(acc.overlap, 0);
        assert_eq!(
            acc.exec + acc.waits + acc.unaccounted + acc.unmeasured,
            acc.total
        );
    }

    #[test]
    fn invalid_phase_counters_are_unknown_without_discarding_valid_measurements() {
        let args = json!({
            "stages": {"input_upload_us": 100},
            "re": {
                "submit_us": 50,
                "rs_rpc_open_us": 0,
                "rs_request_prep_us": 3,
                "iu_find_missing_us": 7,
                "iu_cas_call_us": 0,
                "invalid_counter_fields": ["iu_sem_wait_us", "iu_digests_absent", "rs_exec_sem_wait_us"]
            }
        });
        let text = stage_lines(&args, 150, None, None)
            .unwrap()
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Invalid counters are unavailable, not zero"));
        assert!(text.contains("checking what storage has 7us"), "{text}");
        assert!(text.contains("writing new bytes 0us"), "{text}");
        assert!(
            text.contains("unavailable digests not in storage"),
            "{text}"
        );
        assert!(text.contains("execution admission not measured"), "{text}");
        assert!(
            text.contains("submit-window remainder unavailable"),
            "{text}"
        );
        assert!(!text.contains("waiting for an upload slot 0"));
        assert!(!text.contains("other 47"));
        assert!(
            re_observations(&args)
                .unwrap()
                .contains("3 invalid or overflowed counters")
        );
        let mut contradictory = args;
        contradictory["re"]["rs_exec_sem_wait_us"] = json!(999);
        assert_eq!(re_i64(&contradictory, "rs_exec_sem_wait_us"), None);
        contradictory["re"]["iu_digests_queried"] = json!(12);
        let lines = upload_child_lines(&contradictory, false, None);
        assert!(
            lines
                .iter()
                .any(|line| line.text.contains("unavailable digests not in storage")),
            "capture markers must not turn a poisoned count into zero"
        );
    }

    #[test]
    fn cached_execution_requires_current_span_and_preserves_its_provenance() {
        let legacy = json!({
            "kind": "action_cache",
            "cache": {"hit": true},
            "stages": {"cache_query_us": 100, "materialize_us": 300,
                       "execute_us": 5_000_000}
        });
        let stages = stages_of(&legacy).unwrap();
        assert_eq!(stages[STAGE_EXEC_IDX], 0);
        assert_eq!(stages[STAGE_LOOKUP_IDX], 100);
        assert_eq!(stages[STAGE_FETCH_IDX], 300);
        let lines = stage_lines(&legacy, 500, None, None).unwrap();
        assert!(!lines.iter().any(|l| l.stage == Some(STAGE_EXEC_IDX)));
        assert!(lines.iter().any(|l| l.stage == Some(STAGE_LOOKUP_IDX)));
        assert!(lines.iter().any(|l| l.stage == Some(STAGE_FETCH_IDX)));

        let mut current = legacy;
        current["stages"]["execute_us"] = json!(200);
        current["stages"]["execute_source"] = json!("client_span");
        assert_eq!(stages_of(&current).unwrap()[STAGE_EXEC_IDX], 200);
        let lines = stage_lines(&current, 700, None, None).unwrap();
        let execution = lines
            .iter()
            .find(|l| l.stage == Some(STAGE_EXEC_IDX))
            .unwrap();
        assert_eq!(execution.provenance, Some(StageProv::Client));
        assert!(
            execution
                .hover
                .as_deref()
                .unwrap()
                .starts_with("client-side span")
        );
        assert!(
            !execution
                .hover
                .as_deref()
                .unwrap()
                .contains("measured by the worker")
        );
        assert!(stages_prov_line(&lines, false).contains("execution: client-side span"));
        assert_eq!(
            stage_hover_for_args(STAGE_EXEC_IDX, &current),
            execution.hover.as_deref().unwrap(),
            "the execution bar segment and row must agree on provenance"
        );
        // The generic glossary has no record marker and keeps its API.
        assert!(stage_hover(STAGE_EXEC_IDX, false).starts_with("measured by the worker"));

        let absent = json!({"cache": {"hit": true}});
        assert!(stages_of(&absent).is_none());
        assert!(stage_lines(&absent, 700, None, None).is_none());

        for unmeasured in [
            json!({"cache": {}, "stages": {"execute_us": 900}}),
            json!({"cache": {}, "stages": {"execute_us": 0}}),
            json!({"execution_metadata": "reused", "stages": {"execute_us": 900}}),
            json!({"stages": {}}),
            json!({"stages": {"execute_source": "client_span"}}),
            json!({"stages": {"cache_query_us": null}}),
            json!({"re": {"rs_exec_sem_wait_us": 10}}),
        ] {
            let stages = stages_of(&unmeasured);
            assert!(stages.is_none(), "{unmeasured}");
            assert!(stage_lines(&unmeasured, 700, None, None).is_none());
            let mut accounting = CpAccounting::default();
            accounting.add_step(700, stages.as_ref().map(|s| s.as_slice()));
            assert_eq!(accounting.unmeasured, 700);
            assert_eq!(accounting.unaccounted, 0);
        }

        for measured_zero in [
            json!({"stages": {"execute_us": 0}}),
            json!({"cache": {}, "stages": {"cache_query_us": 0, "execute_us": 900}}),
            json!({"cache": {}, "stages": {"execute_us": 0, "execute_source": "client_span"}}),
            json!({"stages": {}, "re": {"rs_exec_sem_wait_us": 0}}),
        ] {
            assert_eq!(
                stages_of(&measured_zero),
                Some([0; STAGE_N]),
                "{measured_zero}"
            );
        }
        let slot_only = json!({
            "cache": {}, "stages": {"execute_us": 900},
            "re": {"rs_exec_sem_wait_us": 30}
        });
        let stages = stages_of(&slot_only).unwrap();
        assert_eq!(stages[STAGE_EXEC_IDX], 0);
        assert_eq!(stages[STAGE_SLOT_IDX], 30);
        assert_eq!(stages.iter().sum::<i64>(), 30);
    }

    #[test]
    fn popup_rows_buck_record() {
        let rec = json!({
            "ph": "X", "cat": "recipe", "name": "z (cxx_link)", "ts": 1_000_200, "dur": 800,
            "args": {
                "target": "fbcode//x:z (cxx_link)", "src": "cxx_link", "kind": "action_cache",
                "exit": 0, "sig": 0, "dir": "/repo", "run": "aaaa-bbbb",
                "cache": {"hit": true, "bytes": 2048, "lookup_us": 100},
                "stages": {"cache_query_us": 100}, "digest": "abc123:42"
            }
        });
        let rows = popup_rows(
            &rec,
            &PopupCtx {
                t0: 1_000_100,
                origin: Origin::Command,
                fetch_med_bps: None,
                iu_inflight: None,
            },
        );
        let get = |k: &str| rows.iter().find(|r| r.key == k).map(|r| r.value.clone());
        assert_eq!(get("Target").unwrap(), "z (cxx_link)");
        assert_eq!(get("Category").unwrap(), "cxx_link \u{2014} library");
        assert_eq!(get("Started").unwrap(), "100us into the command");
        assert_eq!(get("Wall time").unwrap(), "800us");
        assert!(get("Stages").unwrap().contains("lookup 100us"));
        assert!(get("Cache").unwrap().contains("HIT"));
        assert!(
            !get("Cache").unwrap().contains("restore"),
            "missing restore time is not measured zero"
        );
        assert!(!get("Cache").unwrap().contains("not executed"));
        assert_eq!(get("Digest").unwrap(), "abc123:42");
        assert_eq!(get("Executor").unwrap(), "action_cache");
        // Digest stays last; Cache inserted before it
        assert_eq!(rows.last().unwrap().key, "Digest");
        // Stages follows the wall time it decomposes
        let at = |k: &str| rows.iter().position(|r| r.key == k).unwrap();
        assert_eq!(at("Stages"), at("Wall time") + 1);
    }

    #[test]
    fn popup_keeps_client_upload_policy_separate_from_cache_hits_and_action_success() {
        let rec = json!({
            "args": {
                "kind": "remote", "exit": 0, "cache": {"hit": true},
                "cache_upload_result": 6, "dep_file_cache_upload_result": 1
            }
        });
        let rows = popup_rows(&rec, &PopupCtx::default());
        let get = |key| rows.iter().find(|row| row.key == key).unwrap();
        assert_eq!(
            get("Action cache write").value,
            "not uploaded by client: action policy disallows it",
        );
        assert_eq!(get("Dep-file cache write").value, "uploaded by client");
        assert!(get("Cache").value.starts_with("HIT"));
        assert!(!get("Action cache write").failed);
        assert!(!rows.iter().any(|row| row.key == "Result"));
        assert_eq!(rows.last().unwrap().key, "Digest");
        assert!(covered_arg_keys().contains(&"cache_upload_result"));
        assert!(covered_arg_keys().contains(&"dep_file_cache_upload_result"));
    }

    #[test]
    fn upload_outcome_missingness_unknown_values_and_legacy_flags_are_not_policy() {
        for args in [json!({}), json!({"allows_cache_upload": false})] {
            let rows = popup_rows(&json!({"args": args}), &PopupCtx::default());
            assert!(!rows.iter().any(|row| row.key.ends_with("cache write")));
        }
        assert_eq!(
            cache_upload_outcome(&json!(0)),
            "outcome unspecified or not recorded"
        );
        assert_eq!(
            cache_upload_outcome(&json!(i32::MAX)),
            "unrecognized recorded outcome (2147483647)",
        );
        assert_eq!(
            cache_upload_outcome(&json!(-1)),
            "unrecognized recorded outcome (-1)"
        );
        assert_eq!(
            cache_upload_outcome(&json!(false)),
            "invalid recorded outcome (expected an UploadResult integer)",
        );
        // Enum 2 deliberately folds multiple causes; do not invent one.
        assert_eq!(
            cache_upload_outcome(&json!(2)),
            "not attempted by client (reason not distinguished)",
        );
        assert_eq!(
            cache_upload_outcome(&json!(14)),
            "client upload failed: writing action result",
        );
        assert_eq!(
            cache_upload_outcome(&json!(16)),
            "not uploaded by client: non-local result had a dep-file bundle",
        );
        assert_eq!(
            cache_upload_outcome(&json!(19)),
            "not uploaded by client: a local run stood in for a remote one",
        );
    }

    #[test]
    fn popup_omits_rows_the_reader_can_already_get_elsewhere() {
        let rec = json!({
            "name": "z (cxx_link)", "ts": 1_000_200, "dur": 800,
            "args": {"src": "cxx_link", "exit": 0, "sig": 0, "dir": "/repo"}
        });
        let rows = popup_rows(
            &rec,
            &PopupCtx {
                t0: 1_000_100,
                origin: Origin::Command,
                fetch_med_bps: None,
                iu_inflight: None,
            },
        );
        let has = |k: &str| rows.iter().any(|r| r.key == k);
        // Build overview carries the directory; Started plus Wall time is
        // the finish time; the lane is the viewer's own row packing
        assert!(!has("Directory"));
        assert!(!has("Finished"));
        assert!(!has("Lane"));
        // a successful action has nothing to report
        assert!(!has("Result"));
        // dropped from the popup, so the raw-record section has to show it
        assert!(!covered_arg_keys().contains(&"dir"));
        for key in ["target", "cfg", "rule", "wall_time_us", "exec_us"] {
            assert!(
                !covered_arg_keys().contains(&key),
                "raw record must retain {key}"
            );
        }
    }

    #[test]
    fn daemon_band_names_its_position() {
        // gap-mapped capture: the daemon row gets positioned children,
        // the dominant one bolds under a red parent, and the hover
        // carries the positioning caveat
        let a = json!({
            "kind": "remote",
            "stages": {"daemon_us": 54_540_000, "execute_us": 30_000_000},
            "re": {"kind": "remote", "gap_pre_us": 1_000_000,
                   "gap_inter_us": 3_540_000, "gap_post_us": 50_000_000}
        });
        let lines = stage_lines(&a, 158_540_000, None, None).unwrap();
        let di = lines
            .iter()
            .position(|l| l.stage == Some(STAGE_DAEMON_IDX))
            .unwrap();
        assert!(
            !lines[di].slow,
            "a derived residual is not a measured machinery wait"
        );
        assert!(
            lines[di]
                .text
                .starts_with("uncovered time (client-span residual)")
        );
        for line in &lines {
            assert!(!line.text.contains("internal executors"));
            assert!(!line.text.contains("prep + dispatch"));
            assert!(!line.text.contains("result processing"));
        }
        assert!(
            lines[di + 1]
                .text
                .contains("before the first observed client span"),
            "{}",
            lines[di + 1].text
        );
        let post = lines
            .iter()
            .find(|l| l.text.contains("after the last observed client span"))
            .unwrap();
        assert!(
            !post.slow,
            "unexplained positioned remainder is not a measured wait"
        );
        // the caveat rides the parent's hover and every child inherits it
        for l in [&lines[di], post] {
            assert!(
                l.hover
                    .as_deref()
                    .unwrap()
                    .contains("positioned from client-side spans only"),
                "{}",
                l.text
            );
        }
        // pre-gap-map capture: plain daemon row, no children
        let a = json!({
            "kind": "remote",
            "stages": {"daemon_us": 54_540_000, "execute_us": 30_000_000},
            "re": {"kind": "remote"}
        });
        let lines = stage_lines(&a, 158_540_000, None, None).unwrap();
        assert!(
            !lines
                .iter()
                .any(|l| l.text.contains("after the last observed client span"))
        );
    }

    #[test]
    fn exec_slot_band_prints_the_wait_its_bar_is_drawn_from() {
        let a = json!({
            "kind": "remote",
            "stages": {"execute_us": 30_000_000},
            "re": {"kind": "remote", "submit_us": 66_770_000,
                   "rs_exec_sem_wait_us": 24_000_000,
                   "rs_request_prep_us": 400_000,
                   "rs_rpc_open_us": 370_000}
        });
        let st = stages_of(&a).unwrap();
        let lines = stage_lines(&a, 100_000_000, None, None).unwrap();
        let bi = lines
            .iter()
            .position(|l| l.stage == Some(STAGE_SLOT_IDX))
            .unwrap();
        // the row, its percentage and the bar all read one number
        assert!(
            lines[bi].text.contains(&fmt_dur(st[STAGE_SLOT_IDX])),
            "{}",
            lines[bi].text
        );
        assert!(!lines[bi].text.contains(&fmt_dur(66_770_000)));
        // the enclosing window is the band's first child, not its headline
        assert!(
            lines[bi + 1].text.contains(&format!(
                "inside a submit window of {}",
                fmt_dur(66_770_000)
            )),
            "{}",
            lines[bi + 1].text
        );
        // 66.77 - 24.0 - 0.4 - 0.37
        assert!(
            lines.iter().any(|l| l.text.contains("other 42.00s")),
            "{:?}",
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>()
        );
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("preparing the request 400.0ms"))
        );
    }

    #[test]
    fn request_preparation_is_inside_the_submit_window() {
        let a = json!({"re": {
            "submit_us": 6_000_000, "rs_exec_sem_wait_us": 600_000,
            "rs_request_prep_us": 5_000_000, "rs_rpc_open_us": 300_000
        }});
        let lines = exec_slot_child_lines(&a);
        let texts: Vec<&str> = lines.iter().map(|l| l.text.trim()).collect();
        assert!(texts.contains(&"other 100.0ms"), "{texts:?}");
        assert!(texts.contains(&"preparing the request 5.00s"), "{texts:?}");
    }

    /// The shape of a real hybrid race: the remote attempt won while the local one was still
    /// preparing inputs, and the upload's file gathering ran inside that window.
    #[test]
    fn a_lost_local_attempt_and_its_overlap_with_the_upload_are_shown() {
        let a = json!({
            "kind": "remote",
            "bytes_in": 6_770_684_465_i64,
            "stages": {"input_upload_us": 71_156_297, "materialize_us": 4_623_958,
                       "execute_us": 5_025_215},
            "activity": {"version": 1, "spans": [
                ["ReUpload", 310_547, 71_156_297, false],
                ["Local.Queued", 321_313, 1, false],
                ["Local.MaterializeInputs", 321_317, 83_356_256, true],
                ["Re.Execute", 76_355_130, 5_028_739, false]
            ]},
            "re": {"kind": "remote", "iu_materialize_us": 69_170_000,
                   "iu_materializer_query_us": 170_000, "iu_digests_absent": 389,
                   "iu_digests_queried": 40_030, "iu_bytes_uploaded": 1_103_232,
                   "worker_bytes_in": 920_308_210}
        });
        let texts: Vec<String> = stage_lines(&a, 83_681_985, None, None)
            .unwrap()
            .into_iter()
            .map(|l| l.text)
            .collect();
        let has = |needle: &str| texts.iter().any(|t| t.contains(needle));
        assert!(
            has(
                "local attempt, cancelled when the remote result arrived: preparing inputs on \
                 this machine 83.36s"
            ),
            "{texts:?}"
        );
        assert!(
            has(
                "while the local attempt was preparing this action's inputs on this machine (overlapping 71.15s)"
            ),
            "{texts:?}"
        );
        assert!(
            has("sent 1.1 MiB \u{2014} 389 of 40,030 digests not in storage"),
            "{texts:?}"
        );
        assert!(
            has("worker downloaded 877.7 MiB; the rest was already cached on the worker"),
            "{texts:?}"
        );
    }

    #[test]
    fn the_materializer_query_is_shown_inside_gathering_files() {
        let a = json!({"re": {"iu_materialize_us": 3_000, "iu_materializer_query_us": 1_000}});
        let texts: Vec<String> = upload_child_lines(&a, false, None)
            .into_iter()
            .map(|l| l.text)
            .collect();
        let gathering = texts
            .iter()
            .position(|t| t.contains("gathering local files to send"))
            .expect("the materialize phase is shown");
        assert!(
            texts[gathering + 1].contains("of which asking the materializer where each file is"),
            "{texts:?}"
        );
    }

    #[test]
    fn zero_byte_cas_calls_do_not_claim_a_transfer_or_its_wait_cause() {
        let a = json!({"re": {"iu_cas_call_us": 2_000_000, "iu_bytes_uploaded": 0}});
        let text = upload_child_lines(&a, false, None)
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("zero-byte batch; no transfer priced"),
            "{text}"
        );
        assert!(!text.contains("writing new bytes") && !text.contains("another action"));
    }

    #[test]
    fn popup_does_not_classify_a_synthetic_winner_or_show_cached_cpu_as_current() {
        let rec = json!({"ts": 100, "dur": 100, "args": {
            "cache": {"hit": true}, "cpu_us": 40, "elastic": true,
            "stages": {"execute_us": 40}, "tries": 2,
            "winner": {"client_start": 150, "dur_us": 0}, "wall_time_us": 100,
            "attempts": [{"status": "Cancelled", "client_start": 100, "dur_us": 40}]
        }});
        let rows = popup_rows(&rec, &PopupCtx::default());
        assert!(
            !rows
                .iter()
                .any(|r| r.key == "Worker CPU" || r.key == "Worker capacity")
        );
        let attempts = &rows.iter().find(|r| r.key == "Attempts").unwrap().value;
        assert!(attempts.contains("not recorded"), "{attempts}");
        assert!(!attempts.contains("before the re-run") && !attempts.contains("no delay"));
    }

    /// A remainder that goes negative means the recorded parts exceed
    /// the window; it is shown signed rather than silently dropped.
    #[test]
    fn a_negative_submit_remainder_is_shown_signed_not_dropped() {
        let mk = |rpc: i64| {
            json!({
                "kind": "remote",
                "stages": {"execute_us": 30_000_000},
                "re": {"kind": "remote", "submit_us": 1_000_000,
                       "rs_exec_sem_wait_us": 900_000,
                       "rs_rpc_open_us": rpc}
            })
        };
        let texts = |a: &Value| -> Vec<String> {
            stage_lines(a, 40_000_000, None, None)
                .unwrap()
                .iter()
                .map(|l| l.text.trim().to_owned())
                .collect()
        };
        let over = texts(&mk(300_000));
        assert!(
            over.iter()
                .any(|t| t == "other -200.0ms (sub-stages exceed the window)"),
            "{over:?}"
        );
        // exactly zero and under a millisecond: nothing to report
        for rpc in [100_000, 99_500] {
            let t = texts(&mk(rpc));
            assert!(!t.iter().any(|t| t.starts_with("other ")), "{t:?}");
        }
    }

    #[test]
    fn stages_nest_upload_children() {
        let rec = json!({
            "name": "u (cxx_compile)", "ts": 0, "dur": 30_000_000,
            "args": {"src": "cxx_compile", "exit": 0, "sig": 0,
                     "stages": {"input_upload_us": 24_000_000, "execute_us": 552_500},
                     "re": {"kind": "remote",
                            "iu_sem_wait_us": 23_000_000,
                            "iu_find_missing_us": 50_000,
                            "iu_cas_call_us": 640_000,
                            "iu_digests_absent": 12}}
        });
        let a = rec.get("args").unwrap();
        let lines = stage_lines(a, 30_000_000, None, Some(28_969)).unwrap();
        let ix = |needle: &str| {
            lines
                .iter()
                .position(|l| l.text.contains(needle))
                .unwrap_or_else(|| panic!("no line contains {needle:?}"))
        };
        let parent = ix("inputs upload (to CAS)");
        let slot = ix("waiting for an upload slot 23");
        assert_eq!(slot, parent + 1, "children nest directly under the parent");
        assert!(lines[slot].text.starts_with("    "), "children indent");
        assert!(lines[slot].bold, "dominant child of a slow parent bolds");
        assert!(!lines[slot].slow && !lines[slot].chip);
        assert!(!lines[ix("writing new bytes 640")].bold);
        assert_eq!(
            lines[ix("12 digests not in storage")].text.trim(),
            "12 digests not in storage"
        );
        assert!(
            lines[ix("other modeled upload bands at admission")]
                .text
                .contains("~28,969")
        );
        // the explainer rides the parent's hover, inherited by the children
        for l in [parent, slot] {
            assert!(
                lines[l]
                    .hover
                    .as_deref()
                    .unwrap()
                    .contains("only writing new bytes moves data"),
                "{}",
                lines[l].text
            );
        }
        // and the popup carries no separate Execution-section row anymore
        let rows = popup_rows(&rec, &PopupCtx::default());
        assert!(!rows.iter().any(|r| r.key == "Upload breakdown"));
        let stages_val = &rows.iter().find(|r| r.key == "Stages").unwrap().value;
        assert!(
            stages_val.contains("waiting for an upload slot"),
            "{stages_val}"
        );

        // old records: parent row only, no sub-rows to explain
        let old = json!({"stages": {"input_upload_us": 4},
                         "re": {"kind": "remote"}});
        let lines = stage_lines(&old, 5, None, None).unwrap();
        assert!(!lines.iter().any(|l| l.text.contains("upload slot")));

        // an upload with nothing to send: every timing zero-suppressed,
        // only the always-written counter present. It is instrumented,
        // and says so, rather than rendering like the uninstrumented row
        let idle = json!({"stages": {"input_upload_us": 40},
                          "re": {"kind": "remote", "iu_digests_queried": 0}});
        let lines = stage_lines(&idle, 50, None, None).unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.text.contains("0 digests not in storage")),
            "{:?}",
            lines.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
    }

    /// The bar-first layouts place a line by which bucket it falls in:
    /// a stage owns a bar segment, a child hangs off its parent, and
    /// whatever is left is printed as a footer. Nothing may fall in two
    /// buckets or none, or a layout silently drops a number that the
    /// stage list shows.
    #[test]
    fn every_stage_line_lands_in_exactly_one_layout_bucket() {
        let a = json!({
            "kind": "remote", "bytes_in": 41_943_040.0, "bytes_out": 8_388_608.0,
            "stages": {"input_upload_us": 24_000_000, "materialize_us": 9_000_000,
                       "execute_us": 30_000_000, "upload_us": 2_000_000,
                       "daemon_us": 54_540_000},
            "re": {"kind": "remote", "iu_sem_wait_us": 20_000_000,
                   "rs_exec_sem_wait_us": 880_000, "gap_pre_us": 1_000_000,
                   "gap_inter_us": 3_540_000, "gap_post_us": 50_000_000}
        });
        let lines = stage_lines(&a, 158_540_000, Some(50_000_000.0), Some(28_969)).unwrap();
        for l in &lines {
            assert!(
                !(l.stage.is_some() && l.parent.is_some()),
                "{:?} is both a stage and a child",
                l.text
            );
        }
        for (bucket, n) in [
            ("stage", lines.iter().filter(|l| l.stage.is_some()).count()),
            ("child", lines.iter().filter(|l| l.parent.is_some()).count()),
            (
                "footer",
                lines
                    .iter()
                    .filter(|l| l.stage.is_none() && l.parent.is_none())
                    .count(),
            ),
        ] {
            assert!(n > 0, "the fixture must exercise the {bucket} bucket");
        }
        // a child's parent is a real stage line, not a dangling index
        for l in lines.iter().filter(|l| l.parent.is_some()) {
            assert!(
                lines.iter().any(|p| p.stage == l.parent),
                "{:?} points at no stage line",
                l.text
            );
        }
    }

    #[test]
    fn popup_rows_failed_and_why() {
        let rec = json!({
            "name": "w (genrule)", "ts": 0, "dur": 5,
            "args": {"src": "genrule", "exit": 1, "sig": 0,
                     "why": "inputs changed (buck2 invalidation tracking)"}
        });
        let rows = popup_rows(&rec, &PopupCtx::default());
        let res = rows.iter().find(|r| r.key == "Result").unwrap();
        assert_eq!(res.value, "FAILED exit 1");
        assert!(res.failed);
        let at = |k: &str| rows.iter().position(|r| r.key == k).unwrap();
        assert_eq!(at("Why run"), at("Action") + 1);
    }

    /// A chip stands for its stage where the label has no room, so it must name it: one
    /// distinctive word of each. The labels are held to `docs/stages.md`.
    #[test]
    fn every_chip_names_its_stage() {
        let chip_words: [&str; STAGE_N] = [
            "lookup",
            "upload",
            "slot",
            "queue",
            "input prep",
            "hashing",
            "execution",
            "upload",
            "result stage",
            "download",
            "trips",
            "client residual",
            "cached result",
            "request prep",
            "CAS artifact",
            "finalize outputs",
            "local cache",
            "memory hold",
            "discarded run",
            "local slot",
        ];
        for (i, w) in chip_words.iter().enumerate() {
            assert!(
                STAGES[i].chip.contains(w),
                "the chip of stage {i} ({:?}) does not describe {:?}",
                STAGES[i].chip,
                STAGE_ORDER[i]
            );
        }
    }

    #[test]
    fn stages_and_summary() {
        let a = json!({"stages": {"queue_us": 50, "execute_us": 400}});
        let st = stages_of(&a).unwrap();
        assert_eq!(st[3], 50, "queue lives in slot 3 of the split order");
        assert_eq!(st[6], 400, "exec lives in slot 6");
        assert_eq!(
            st[STAGE_SLOT_IDX], 0,
            "no args.re: the synthetic slot is zero"
        );
        let b = json!({"stages": {"execute_us": 1},
                       "re": {"rs_exec_sem_wait_us": 880}});
        assert_eq!(stages_of(&b).unwrap()[STAGE_SLOT_IDX], 880);
        assert!(stages_of(&json!({})).is_none());
        let s = summary_line(&SummaryFacts {
            n_events: 404_094,
            span: 707_864_107,
            busy: 2_049_088_194_705,
            at_once: 22_082,
            cache_events: Some((191, 34_000_000.0)),
        });
        assert!(s.contains("404,094 actions"), "{s}");
        assert!(s.contains("avg parallelism 2894.7x"), "{s}");
        assert!(s.contains("191 cache hits"), "{s}");
    }

    #[test]
    fn the_prompt_names_a_local_actions_input_preparation_as_local() {
        let prompt = |kind: &str| {
            let rec = json!({
                "name": "y (link)", "ts": 100, "dur": 500,
                "args": {"src": "ld", "kind": kind, "exit": 0, "sig": 0,
                         "digest": "deadbeef:1", "stages": {"materialize_us": 50}}
            });
            analysis_prompt(
                &rec,
                PROMPT_PRESETS[0],
                &PromptCtx {
                    t0: 0,
                    origin: Origin::Command,
                    rank: 3,
                    n_events: 10,
                    summary: "SUM",
                    platform: "linux",
                },
            )
        };
        let local = prompt("local");
        assert!(
            local.contains("stages:      local input preparation (CAS) 50us"),
            "{local}"
        );
        let remote = prompt("remote");
        assert!(
            remote.contains("stages:      worker input preparation (CAS) 50us"),
            "{remote}"
        );
    }

    #[test]
    fn analysis_prompt_is_buck_flavored() {
        let rec = json!({
            "name": "y (rustc emit)", "ts": 100, "dur": 500,
            "args": {"src": "rustc", "kind": "remote", "exit": 0, "sig": 0,
                     "digest": "deadbeef:1", "stages": {"queue_us": 50}}
        });
        let p = analysis_prompt(
            &rec,
            PROMPT_PRESETS[0],
            &PromptCtx {
                t0: 0,
                origin: Origin::Command,
                rank: 3,
                n_events: 10,
                summary: "SUM",
                platform: "linux",
            },
        );
        assert!(p.starts_with("You are analyzing one action from a buck2 build trace."));
        assert!(p.contains("rank 3 of 10"));
        assert!(p.contains("stages:      RE queue 50us"));
        assert!(p.contains("frecli cas print-action"));
        assert!(!p.contains("download-action"));
        assert!(p.contains("does not establish this execution's output"));
        assert!(!p.contains("makelevel"), "make-era fields must be gone");

        // a test is not called an action, and is not ranked among the actions
        for (what, called) in [("run", "test process"), ("listing", "test listing")] {
            let mut test = rec.clone();
            test["args"]["test"] = json!({"what": what, "suite": "cell//demo:y_test"});
            let p = analysis_prompt(
                &test,
                PROMPT_PRESETS[0],
                &PromptCtx {
                    rank: 3,
                    n_events: 10,
                    ..Default::default()
                },
            );
            let first = format!("You are analyzing one {called} of a buck2 test command.\n");
            assert!(p.starts_with(&first), "{p}");
            assert!(p.contains("\n  wall time:   500us\n"), "{p}");
            assert!(
                !p.contains("rank") && !p.contains("actions by duration"),
                "{p}"
            );
        }
    }

    #[test]
    fn command_argv_preserves_recorded_empty_and_rejects_invented_arguments() {
        let argv = command_argv(&json!({"args": {"argv": ["cc", "-c", "a.c"]}})).unwrap();
        assert_eq!(argv, ["cc", "-c", "a.c"]);

        assert_eq!(
            command_argv(&json!({"args": {"argv": []}})),
            Some(Vec::new())
        );
        assert_eq!(
            command_argv(&json!({"args": {"argv": ["", ""]}})),
            Some(vec![String::new(), String::new()])
        );

        for rec in [
            json!({}),
            json!({"args": {}}),
            json!({"args": {"argv": "cc -c a.c"}}),
            json!({"args": {"argv": ["cc", 7]}}),
            json!({"args": {"argv": ["cc", null]}}),
            json!({"args": {"argv": ["<remote>"]}}),
        ] {
            assert_eq!(command_argv(&rec), None, "{rec}");
        }
    }

    #[test]
    fn the_pointer_over_a_bar_says_when_it_started_and_how_long_it_took() {
        const S: i64 = 1_000_000;
        let of_command = |started: i64, dur: i64| bar_took(started, dur, Origin::Command);
        assert_eq!(
            of_command(6_800_000, 16 * S),
            "started 6.8 s into the command, took 16 s"
        );
        assert_eq!(
            of_command(100 * S, 184 * S),
            "started 1.7 minutes into the command, took 3.1 minutes"
        );
        // within a millisecond of the command's start, before it or after it
        for started in [0, 999, -999] {
            assert_eq!(
                of_command(started, 2 * S),
                "started with the command, took 2.0 s",
                "{started}"
            );
        }
        assert_eq!(
            of_command(1_000, 2 * S),
            "started 1.0 ms into the command, took 2.0 s"
        );
        // a bar that the log has before the start of its command
        assert_eq!(
            of_command(-5 * S, 2 * S),
            "started 5.0 s before the command, took 2.0 s"
        );
        // a time that no log has is said too, and nothing panics
        assert!(of_command(i64::MIN, i64::MAX).starts_with("started "));

        // the start alone, as a program that selects the bar is told it
        assert_eq!(
            bar_started(-5 * S, Origin::Command),
            "started 5.0 s before the command"
        );
        assert_eq!(bar_started(0, Origin::Command), "started with the command");
        assert_eq!(
            bar_started(6_800_000, Origin::SelectedRun),
            "started 6.8 s into the selected run"
        );

        // a start that is not told from the start of the one command says what it is told
        // from
        assert_eq!(
            bar_took(6_800_000, 16 * S, Origin::FirstBar),
            "started 6.8 s after the first bar, took 16 s"
        );
        assert_eq!(
            bar_took(0, 16 * S, Origin::FirstBar),
            "started with the first bar, took 16 s"
        );
        assert_eq!(
            bar_took(6_800_000, 16 * S, Origin::SelectedRun),
            "started 6.8 s into the selected run, took 16 s"
        );
    }

    /// The scheduler freezes the command's attempt on this machine alone. A freeze that
    /// its attempt on another machine was under way for says how much of it that is, as a
    /// hold before the start and a kill do.
    #[test]
    fn a_freeze_under_an_attempt_on_another_machine_says_how_much_of_it_that_is() {
        const S: i64 = 1_000_000;
        // frozen from 8 s to 20 s into its bar, and its remote attempt ran from 10 s to 16 s
        let frozen = |remote: (i64, i64)| {
            let rec = json!({
                "ph": "X", "cat": "recipe", "name": "t2", "ts": 1_002 * S, "dur": 30 * S,
                "args": {
                    "guard": {
                        "version": 1,
                        "holds": [["frozen", 8 * S, 12 * S]],
                        "events": [
                            {"kind": "suspend_freeze", "offset_us": 8 * S},
                            {"kind": "wake_unfreeze", "offset_us": 20 * S},
                        ],
                    },
                    "activity": {"version": 1, "spans": [
                        ["Local.Execute", 2 * S, 26 * S, false],
                        ["Re.Execute", remote.0, remote.1, false],
                    ]},
                },
            });
            let ctx = PopupCtx {
                t0: 1_000 * S,
                ..Default::default()
            };
            let rows = popup_rows(&rec, &ctx);
            let held = rows.iter().find(|row| row.key == "Memory hold");
            held.expect("the row of the holds").value.clone()
        };
        assert_eq!(
            frozen((10 * S, 6 * S)),
            "frozen 10.0s into the command\n\
             ran on 12.0s later (22.0s into the command); for 6.0s of that its attempt on \
             another machine was under way"
        );
        // an attempt that ended before the freeze, or a moment of one, is not said
        for elsewhere in [(3 * S, 4 * S), (19 * S + 960_000, 5 * S)] {
            assert_eq!(
                frozen(elsewhere),
                "frozen 10.0s into the command\nran on 12.0s later (22.0s into the command)"
            );
        }
    }

    /// A detail has one clock. The `Memory hold` row says each of its moments on the clock
    /// that the row `Started` is on, in words, and each length as a length: no time of it
    /// counts from the start of the bar, and none has a `+` before it.
    #[test]
    fn the_memory_hold_row_says_its_moments_on_the_clock_of_the_detail() {
        const S: i64 = 1_000_000;
        // a bar that starts 40 s into its command: killed 9.8 s into the bar, 7.8 s into
        // a run that ended 0.2 s later, and started again 20.2 s after the kill
        let rec = json!({
            "ph": "X", "cat": "test", "name": "alpha_test (test: Alpha.retried)",
            "ts": 1_040 * S, "dur": 50 * S,
            "args": {"test": {"what": "run"}, "guard": {
                "version": 1,
                "holds": [["killed", 9_800_000, 20_200_000]],
                "events": [
                    {"kind": "suspend_kill", "offset_us": 9_800_000, "run_offset_us": 2 * S,
                     "ran_us": 8 * S},
                    {"kind": "wake_retry", "offset_us": 30 * S},
                ],
            }},
        });
        let said = |t0: i64, origin: Origin| {
            let ctx = PopupCtx {
                t0,
                origin,
                ..Default::default()
            };
            let rows = popup_rows(&rec, &ctx);
            let value = |key: &str| {
                rows.iter()
                    .find(|row| row.key == key)
                    .map(|row| row.value.clone())
            };
            (value("Started").unwrap(), value("Memory hold").unwrap())
        };
        let (started, held) = said(1_000 * S, Origin::Command);
        assert_eq!(started, "40.00s into the command");
        assert_eq!(
            held,
            "killed 49.8s into the command, 7.8s into its run; the run ended 0.2s later\n\
             started again 20.2s later (70.0s into the command)"
        );
        // the other things that a start is told from, each in words
        let (_, held) = said(1_000 * S, Origin::SelectedRun);
        assert_eq!(
            held,
            "killed 49.8s into the selected run, 7.8s into its run; the run ended 0.2s later\n\
             started again 20.2s later (70.0s into the selected run)"
        );
        let (_, held) = said(1_000 * S, Origin::FirstBar);
        assert_eq!(
            held,
            "killed 49.8s after the first bar, 7.8s into its run; the run ended 0.2s later\n\
             started again 20.2s later (70.0s after the first bar)"
        );
        // a bar that starts before its command, and a moment that is the start of the command
        let (started, held) = said(1_050 * S, Origin::Command);
        assert_eq!(started, "10.00s before the command");
        assert_eq!(
            held,
            "killed 0.2s before the command, 7.8s into its run; the run ended 0.2s later\n\
             started again 20.2s later (20.0s into the command)"
        );
        let (_, held) = said(1_049_800_000, Origin::Command);
        assert!(
            held.starts_with("killed at the start of the command, 7.8s into its run;"),
            "{held}"
        );
        for origin in [Origin::Command, Origin::SelectedRun, Origin::FirstBar] {
            let (_, held) = said(1_000 * S, origin);
            assert!(!held.contains('+'), "{origin:?}: {held}");
        }
    }

    #[test]
    fn the_detail_says_when_its_row_started_from_what_the_trace_has() {
        const S: i64 = 1_000_000;
        // one run: the command
        assert_eq!(
            started_said(6_800_000, Origin::Command),
            "6.80s into the command"
        );
        assert_eq!(started_said(100, Origin::Command), "100us into the command");
        assert_eq!(
            started_said(0, Origin::Command),
            "at the start of the command"
        );
        assert_eq!(
            started_said(-5 * S, Origin::Command),
            "5.00s before the command"
        );
        // several runs: the run that is selected
        assert_eq!(
            started_said(6_800_000, Origin::SelectedRun),
            "+6.80s from selected run origin"
        );
        assert_eq!(
            started_said(0, Origin::SelectedRun),
            "+0us from selected run origin"
        );
        // a time before it has one sign
        assert_eq!(
            started_said(-5 * S, Origin::SelectedRun),
            "-5.00s from selected run origin"
        );
        // no start of a run: the first bar
        assert_eq!(
            started_said(6_800_000, Origin::FirstBar),
            "6.80s after the first bar"
        );
        assert_eq!(
            started_said(0, Origin::FirstBar),
            "at the start of the first bar"
        );
        assert_eq!(
            started_said(i64::MIN, Origin::Command),
            format!("{} before the command", fmt_dur(i64::MAX))
        );
    }

    #[test]
    fn the_pointer_over_a_bar_says_only_what_the_bar_has() {
        const S: i64 = 1_000_000;
        // a plain bar has nothing to say: it was at work, as far as the log says
        for plain in [
            json!({}),
            json!({"stages": {}}),
            json!({"stages": {"execute_us": 16 * S, "daemon_us": S}}),
            // less than a millisecond of anything is not said
            json!({"stages": {
                "local_queue_us": 999, "memory_hold_us": 999, "discarded_run_us": 999,
            }}),
            json!({"activity": {"spans": [["Local.Execute", 0, 999, true]]}}),
            // a state that ended is no attempt that was cancelled
            json!({"activity": {"spans": [["Local.Execute", 0, 5 * S, false]]}}),
        ] {
            assert_eq!(bar_has(&plain), Vec::<String>::new(), "{plain}");
        }
        // each kind of stretch is said with its length, as the stages of the record have it
        let waited = json!({"stages": {"local_queue_us": 103_044_227, "execute_us": 24 * S}});
        assert_eq!(bar_has(&waited), ["waited 1.7 minutes for a local slot"]);
        let held = json!({"stages": {"memory_hold_us": 56_100_000}});
        assert_eq!(bar_has(&held), ["held 56 s by buck2 for memory"]);
        let discarded = json!({
            "stages": {"discarded_run_us": 21_500_000},
            "guard": {"version": 1, "discarded": [[2 * S, 21_500_000]]},
        });
        assert_eq!(
            bar_has(&discarded),
            ["a run of 22 s was killed and discarded"]
        );
        // where the record does not list the runs, the stage is of one
        let unlisted = json!({"stages": {"discarded_run_us": 1_000}});
        assert_eq!(
            bar_has(&unlisted),
            ["a run of 1.0 ms was killed and discarded"]
        );
        let twice = json!({
            "stages": {"discarded_run_us": 30 * S},
            "guard": {"version": 1, "discarded": [[2 * S, 10 * S], [40 * S, 20 * S]]},
        });
        assert_eq!(
            bar_has(&twice),
            ["2 runs of 30 s in all were killed and discarded"]
        );
        // A row that keeps the first of very many holds: the runs that it only counts are
        // counted, and the bar says how far it is drawn.
        let many = json!({
            "stages": {"memory_hold_us": 30 * S, "discarded_run_us": 240 * S},
            "guard": {
                "version": 1,
                "holds": [["killed", 8_000, 1_000], ["killed", 18_000, 1_000]],
                "discarded": [[0, 8_000], [10_000, 8_000]],
                "more": {"events": 59_996, "holds": 29_998, "discarded": 29_998, "from_us": 10 * S},
            },
        });
        assert_eq!(
            bar_has(&many),
            [
                "held 30 s by buck2 for memory",
                "30,000 runs of 4.0 minutes in all were killed and discarded",
                "drawn for its first 10 s only: retrace keeps the first 2 holds and the first 2 \
                 discarded runs of a bar, and this one has more of each",
            ]
        );
        // The note says what is cut. A bar that has all of its holds and not all of its
        // discarded runs: the holds are not what there is more of.
        let kills = |holds: usize, more: Value| {
            let holds: Vec<Value> = (0..holds).map(|n| json!(["killed", n * 10, 5])).collect();
            let discarded: Vec<Value> = (0..1_000).map(|n| json!([n * 10, 5])).collect();
            let args = json!({"guard": {
                "version": 1, "holds": holds, "discarded": discarded, "more": more,
            }});
            bar_has(&args).pop()
        };
        assert_eq!(
            kills(
                600,
                json!({"discarded": 600, "discarded_us": 3_000, "from_us": 6 * S})
            )
            .as_deref(),
            Some(
                "drawn for its first 6.0 s only: retrace keeps the first 1,000 discarded runs of \
                 a bar, and this one has more"
            )
        );
        assert_eq!(
            kills(1_000, json!({"holds": 5, "holds_us": 25, "from_us": 6 * S})).as_deref(),
            Some(
                "drawn for its first 6.0 s only: retrace keeps the first 1,000 holds of a bar, \
                 and this one has more"
            )
        );
        // more decisions than are kept, and every hold and discarded run: nothing is cut
        assert_eq!(kills(600, json!({"events": 5})), None);

        // A bar that has all of its holds and not all of its states is drawn in full as far
        // as the last state that it has starts: 16,384 states of 100 us, 1 ms apart.
        let limit = crate::activity::MAX_ACTIVITY_SPANS as i64;
        let states = |count: i64, rejected: Option<i64>, guard: Value| {
            let spans: Vec<Value> = (0..count)
                .map(|n| json!(["Local.Execute", n * 1_000, 100, false]))
                .collect();
            let mut activity = json!({"version": 1, "spans": spans});
            if let Some(rejected) = rejected {
                activity["rejected"] = json!(rejected);
            }
            bar_has(&json!({"activity": activity, "guard": guard}))
        };
        let no_hold = json!({"version": 1, "holds": [["frozen", 0, 5]]});
        let in_full = "drawn in full for its first 16 s only: retrace keeps the first 16,384 \
                       states of a bar, and this one has more";
        assert_eq!(states(limit, Some(3_000), no_hold.clone()), [in_full]);
        // a record that has more states than a reader takes
        assert_eq!(states(limit + 5, None, no_hold.clone()), [in_full]);
        // every state that there is, as many as a record can keep, and fewer: not cut
        assert_eq!(states(limit, None, no_hold.clone()), [""; 0]);
        assert_eq!(states(limit - 1, Some(2), no_hold), [""; 0]);
        // More holds than are kept, too. Where the holds that are kept end after the
        // states do, the bar is drawn in full as far as the states, and blank after the
        // holds: the note says both.
        let holds: Vec<Value> = (0..1_000).map(|n| json!(["killed", n * 10, 5])).collect();
        let held = |from_us: i64| {
            json!({
                "version": 1,
                "holds": holds,
                "more": {"holds": 7, "holds_us": 35, "from_us": from_us},
            })
        };
        assert_eq!(
            states(limit, Some(1), held(20 * S)),
            [
                "drawn for its first 20 s only: retrace keeps the first 1,000 holds of a bar, \
                 and this one has more",
                in_full,
            ]
        );
        // where they end before the states do, nothing is drawn after them
        assert_eq!(
            states(limit, Some(1), held(10 * S)),
            [
                "drawn for its first 10 s only: retrace keeps the first 1,000 holds of a bar, \
                 and this one has more"
            ]
        );
        // the side of a race that was cancelled, with the stage it was in
        let local = json!({"activity": {"spans": [
            ["Re.Execute", 0, 9 * S, false],
            ["Local.Execute", S, 8 * S, true],
        ]}});
        assert_eq!(
            bar_has(&local),
            ["a local attempt of 8.0 s was cancelled when the remote result arrived"]
        );
        let remote = json!({"activity": {"spans": [["Re.Queue", 0, 1_000, true]]}});
        assert_eq!(
            bar_has(&remote),
            ["a remote attempt of 1.0 ms was cancelled when the local result arrived"]
        );
        // The length is the attempt's, from the first of its states to the cancel, and not
        // that of the state it was in: sent 3 s into the action, queued, the worker fetched
        // its inputs and ran for 114 s.
        let sent = json!({"activity": {"spans": [
            // what the client and the local attempt did before it is no part of it
            ["ReUpload", 0, 59 * S, false],
            ["Local.Queued", S, 5 * S, false],
            ["Re.Queue", 60 * S, S, false],
            ["Re.WorkerDownload", 61 * S, 34 * S, false],
            ["Local.Execute", 6 * S, 200 * S, false],
            ["Re.Execute", 95 * S, 114 * S, true],
        ]}});
        assert_eq!(
            bar_has(&sent),
            ["a remote attempt of 2.5 minutes was cancelled when the local result arrived"]
        );
        // a local attempt with its wait for a slot
        let waited = json!({"activity": {"spans": [
            ["Re.Execute", 0, 200 * S, false],
            ["Local.Queued", 10 * S, 100 * S, false],
            ["Local.Execute", 110 * S, 5 * S, true],
        ]}});
        assert_eq!(
            bar_has(&waited),
            ["a local attempt of 1.8 minutes was cancelled when the remote result arrived"]
        );
        // a bar with all of it says each, in one order
        let all = json!({
            "stages": {
                "local_queue_us": 3 * S, "memory_hold_us": 4 * S, "discarded_run_us": 5 * S,
            },
            "activity": {"spans": [["Local.Execute", S, 6 * S, true]]},
        });
        assert_eq!(
            bar_has(&all),
            [
                "waited 3.0 s for a local slot",
                "held 4.0 s by buck2 for memory",
                "a run of 5.0 s was killed and discarded",
                "a local attempt of 6.0 s was cancelled when the remote result arrived",
            ]
        );
    }

    /// What each kind of stretch of a bar means is said once, in the page of Help that
    /// explains the window, in the words that the pointer over a bar uses.
    #[test]
    fn help_says_what_each_kind_of_stretch_of_a_bar_means() {
        let page = include_str!("../docs/getting-started.md");
        // a checkout whose lines end in another way has the same words
        for page in crate::with_each_line_end(page) {
            let page = page.split_whitespace().collect::<Vec<_>>().join(" ");
            for said in [
                "**Solid**: the command was at work",
                "it waited for a local slot",
                "it was held by buck2 for memory",
                "a run that was killed and discarded",
                "work that was cancelled",
                "**Blank**: the log does not say what the command was doing",
                // what a bar is where its stretches are too short to be seen
                "Where stretches are too short to be seen one by one, many to a pixel, the bar \
                 is there in a mix of their colours, by how much of that time each has.",
                // and where such a bar is hatched
                "Hatching is drawn there only where what is hatched has most of that time: a \
                 bar that is mostly at work shows many short holds as a tint, and not as \
                 hatching. Zoom in to see each of them.",
                // and what else a blank stretch can be
                "The bar of a command that Buck2 held or killed more often than retrace \
                 keeps one by one is blank after the last hold or kill that is kept, and \
                 the note at the pointer over it says so",
            ] {
                assert!(page.contains(said), "{said}");
            }
        }
    }
}
