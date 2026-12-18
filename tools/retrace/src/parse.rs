/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The rows of a trace into [`Trace`]: Chrome-trace-style records of a build's
//! actions, a row a line.
//!
//! A conversion reads each row as it makes it (`ChunkOut::take_value`), and the
//! few rows that are not of actions as the text it renders them into
//! (`rows_of`): `trace_of_unwritten_rows` puts the trace together. The
//! fixtures of the tests are traces as text (a line-framed JSON array — one
//! record per line, tolerant of trailing commas and of a missing close bracket),
//! which [`parse`] reads for them.

use std::borrow::Cow;
use std::io::Read as _;
use std::time::Instant;

use anyhow::Context as _;
use serde::Deserialize as _;

use crate::types::CaptureState;
use crate::types::Outcome;
use crate::types::*;

/// Default input cap. Above the validated multi-GB captures while still
/// catching an obviously wrong input; `--max-input-bytes` moves or removes it.
pub const DEFAULT_MAX_INPUT_BYTES: u64 = 32 << 30;
/// Guard malformed measurements once, before arithmetic and display indexing.
/// One year for a single action is well beyond a usable build capture.
pub const MAX_DURATION_US: i64 = 366 * 24 * 60 * 60 * 1_000_000;
const MAX_TIMESTAMP_US: i64 = 10_000 * 366 * 24 * 60 * 60 * 1_000_000;

/// The limits that a build is loaded under.
#[derive(Clone)]
pub struct LoadOpts {
    /// Refuse an input of more bytes than this; 0 is no limit. The input is the rows of a
    /// conversion file, or the event log that is read in one pass.
    pub max_input_bytes: u64,
    /// For an event log that is read in one pass (`loading::Input::LogInOnePass`): the
    /// most threads that make and read its rows, also capped by the cores there are. 0
    /// leaves it to the machine, and 1 is the caller alone. A conversion sizes its own
    /// pools.
    pub threads: usize,
    /// For an event log whose rows are read where they are made (in one pass, or by its
    /// conversion): the most rows that a thread makes and reads at a time, where that is
    /// fewer than the usual 256. 0, or a larger number, is the usual number. Tests lower
    /// it, so that a small log is read in several pieces.
    pub chunk_rows: usize,
}

impl Default for LoadOpts {
    fn default() -> Self {
        LoadOpts {
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            threads: 0,
            chunk_rows: 0,
        }
    }
}

/// Producers attach `args.cache` only to an action a cache served, so its
/// presence is the hit signal and `F_CACHE_HIT` is set from that. The `hit`
/// field they write alongside is a constant `true`, never `false`, and is
/// deliberately not read; a miss carries no `cache` object at all.
#[derive(serde::Deserialize)]
struct CacheArgs {
    bytes: Option<f64>,
}

#[derive(serde::Deserialize)]
struct XArgs<'a> {
    #[serde(borrow)]
    kind: Option<Cow<'a, str>>,
    exit: Option<i64>,
    sig: Option<i64>,
    // `failed` is a boolean on actions but a count on run-end records.
    failed: Option<serde_json::Value>,
    cache: Option<CacheArgs>,
    #[serde(borrow)]
    dir: Option<Cow<'a, str>>,
    #[serde(borrow)]
    why: Option<Cow<'a, str>>,
    #[serde(borrow)]
    run: Option<Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
struct Row<'a> {
    ph: Option<&'a str>,
    cat: Option<&'a str>,
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    ts: Option<i64>,
    dur: Option<i64>,
    #[serde(borrow)]
    args: Option<XArgs<'a>>,
}

/// Small append-only string interner for the per-act side tables. The
/// map is the only store while interning (one allocation per distinct
/// string); the dense table is materialized once at the end.
#[derive(Default)]
struct Intern {
    map: fxhash::FxHashMap<String, u32>,
}

impl Intern {
    fn get_or(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.map.get(s) {
            return i;
        }
        let i = self.map.len() as u32;
        self.map.insert(s.to_owned(), i);
        i
    }
    fn opt(&mut self, s: Option<&str>) -> u32 {
        match s {
            Some(v) => self.get_or(v),
            None => NO_STR,
        }
    }
    fn into_vals(self) -> Vec<String> {
        let mut vals = vec![String::new(); self.map.len()];
        for (s, i) in self.map {
            vals[i as usize] = s;
        }
        vals
    }
}

pub fn classify(name: &str, kind: Option<&str>) -> u8 {
    if matches!(
        kind,
        Some("action_cache") | Some("local_action_cache") | Some("remote_served_from_cache")
    ) {
        return 6;
    }
    let base = name.rsplit('/').next().unwrap_or(name);
    let last = base.rsplit(' ').next().unwrap_or(base);
    if last.ends_with(".o") || last.ends_with(".obj") || name.contains("compile") {
        0
    } else if last.ends_with(".a")
        || last.ends_with(".so")
        || last.ends_with(".dylib")
        || name.contains("library")
    {
        1
    } else if name.contains("link") || name.contains("binary") {
        2
    } else if name.contains("genrule")
        || name.contains("write")
        || name.contains("generated")
        || name.contains("symlink")
        || name.contains("copy")
    {
        3
    } else if last.ends_with(".sh") || last.ends_with(".py") || name.contains("script") {
        4
    } else {
        5
    }
}

/// Buck2 subcommands that name targets. Walking back from the end of
/// `argv` stops here, so the subcommand itself is never mistaken for a
/// target.
const BUCK_SUBCOMMANDS: &[&str] = &[
    "build", "test", "run", "install", "targets", "ctargets", "query", "uquery", "cquery",
    "aquery", "audit", "docs", "bxl", "explain", "profile", "complete",
];

/// Best-effort recovery of the target patterns from a recorded `argv`,
/// for captures written before the ingester started recording them
/// outright. Takes the trailing run of tokens that look like patterns:
/// a flag, an `@argfile`, a `k=v` flag value or a bare number ends the
/// run, as does the subcommand.
///
/// This is a label, never an input to a number. A capture whose argv
/// defeats the heuristic loses its short name and shows its path, which
/// is what every capture did before.
fn targets_from_argv(argv: &[&str]) -> Vec<String> {
    let plausible = |t: &str| {
        !t.is_empty()
            && !t.starts_with('-')
            && !t.starts_with('@')
            && !t.contains('=')
            && t.parse::<f64>().is_err()
            && !BUCK_SUBCOMMANDS.contains(&t)
    };
    let mut out: Vec<String> = Vec::new();
    // argv[0] is the binary; a one-element argv names nothing
    for t in argv.iter().skip(1).rev() {
        if !plausible(t) {
            break;
        }
        out.push((*t).to_owned());
    }
    out.reverse();
    out
}

fn merge_run_info(r: &mut RunInfo, v: &serde_json::Value, ts: i64, end: bool) {
    let a = v.get("args").unwrap_or(&serde_json::Value::Null);
    let g = |k: &str| a.get(k).and_then(|x| x.as_i64());
    let s = |k: &str| a.get(k).and_then(|x| x.as_str()).map(|x| x.to_owned());
    if r.run.is_empty() {
        r.run = s("run").unwrap_or_default();
    }
    if !end {
        if r.started {
            r.duplicate_records += 1;
            return;
        }
        r.started = true;
        r.ts = ts;
        r.re_session = s("re_session");
        r.ncpu = g("ncpu");
        r.host = s("host");
        r.hostname = s("hostname");
        r.user = s("user");
        r.capture = s("capture");
        r.execution_store = a
            .get("execution_store")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        r.cwd = s("cwd");
        r.recorded = crate::rerun::Recorded::read(a);
        r.argv = a.get("argv").map(|x| match x {
            serde_json::Value::Array(items) => items
                .iter()
                .map(|i| i.as_str().unwrap_or_default().to_owned())
                .collect::<Vec<_>>()
                .join(" "),
            other => other.to_string(),
        });
        r.targets = a
            .get("targets")
            .and_then(|x| x.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i.as_str().map(|s| s.to_owned()))
                    .collect::<Vec<_>>()
            })
            .filter(|t| !t.is_empty())
            .or_else(|| {
                let argv: Vec<&str> = match a.get("argv") {
                    Some(serde_json::Value::Array(items)) => {
                        items.iter().filter_map(|i| i.as_str()).collect()
                    }
                    _ => Vec::new(),
                };
                let t = targets_from_argv(&argv);
                (!t.is_empty()).then_some(t)
            });
        r.file_changes = a
            .get("file_changes")
            .and_then(|x| x.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i.as_str().map(|s| s.to_owned()))
                    .collect()
            });
        r.file_changes_total = g("file_changes_total");
    } else {
        // First footer wins, mirroring the header branch: an appended
        // or replayed log must not let a later duplicate overwrite the
        // run's recorded outcome.
        if r.ended {
            r.duplicate_records += 1;
            return;
        }
        r.ended = true;
        r.end_ts = Some(ts);
        r.result = g("result").or_else(|| g("exit"));
        r.outcome = Outcome::from_run_end_args(a);
        r.dep_capture = a.get("dep_capture").and_then(CaptureState::from_json);
        r.failed = g("failed");
        if let Some(c) = a.get("cache") {
            r.cache_hits = c.get("hits").and_then(|x| x.as_i64());
        }
        r.tests = a.get("tests").filter(|tests| tests.is_object()).cloned();
        r.guard = a.get("guard").filter(|guard| guard.is_object()).cloned();
        r.steps = a.get("steps").filter(|steps| steps.is_object()).cloned();
    }
}

/// One `run_start`/`run_end` record, in file order within its chunk.
struct RunEvt {
    end: bool,
    ts: i64,
    val: serde_json::Value,
}

/// Delay owned profile decoding until the ordered merge. A malformed or
/// duplicate metadata row must not discard action rows or choose a run.
struct ProfileRow {
    off: usize,
    len: usize,
}

/// What [`parse_chunk`] makes of one piece of a trace's text: whole rows, in their order.
/// Rows that are read where they are made, with no text between, give the same
/// ([`ChunkOut::take_value`]).
#[derive(Default)]
pub(crate) struct ChunkOut {
    /// `name`/`dir`/`why`/`run` hold CHUNK-LOCAL table ids. `off` is counted from the
    /// start of the file for a chunk of one, which knows where in the file it starts;
    /// for a chunk of text that is in no file it is the row's place in that text; for
    /// rows read where they were made it is the place they were given, in the text they
    /// were rendered into until [`ChunkOut::begins_at`] says where in a file that text
    /// is; and a row that was read from no text has no place: its `off` and `len` are 0.
    acts: Vec<Act>,
    names: Vec<String>,
    dirs: Intern,
    whys: Intern,
    run_ids: Intern,
    run_evts: Vec<RunEvt>,
    profile_rows: Vec<ProfileRow>,
    profile_limit_exceeded: bool,
    dropped: usize,
    rejected_fields: usize,
    min_ts: i64,
    max_end: i64,
}

impl ChunkOut {
    /// A chunk that holds no row yet.
    pub(crate) fn new() -> Self {
        ChunkOut {
            min_ts: i64::MAX,
            ..Default::default()
        }
    }

    /// The chunk's action rows, in the order they were read.
    pub(crate) fn acts(&self) -> &[Act] {
        &self.acts
    }

    /// The name of one of the chunk's own action rows.
    pub(crate) fn name(&self, act: &Act) -> &str {
        &self.names[act.name as usize]
    }

    /// Reads `row`, the row of an action or a phase, straight off the value it was made as.
    /// For a row as a conversion makes it, this gives what [`parse_chunk`] gives for the
    /// row's text. The row's place is the one it is given here: its line is `len` bytes
    /// of the text that the chunk's rows were rendered into, `off` bytes into it, or 0 and
    /// 0 for a row that was not rendered. Says whether the row was taken: it is then the
    /// last of the chunk's action rows.
    ///
    /// The header, the footer and the command profile of a run are not read this way:
    /// their limits are held against their text ([`rows_of`]).
    pub(crate) fn take_value(&mut self, row: &serde_json::Value, off: u64, len: usize) -> bool {
        let repaired;
        let read = match Row::deserialize(row) {
            Ok(r) => Ok(r),
            Err(error) => {
                repaired = repair_optional_args_of(row.clone());
                if let Some(repaired) = &repaired {
                    self.rejected_fields += repaired.rejected_fields();
                    Row::deserialize(&repaired.row)
                } else {
                    Err(error)
                }
            }
        };
        match read {
            Ok(r) if r.ph == Some("X") => self.take_action(&r, off, len),
            Ok(_) => false,
            Err(_) => {
                self.dropped += 1;
                false
            }
        }
    }

    /// Says that the text the chunk's rows were rendered into begins `at` bytes into a
    /// file: each row's place is from then on its place in that file. A row that was not
    /// rendered has no place, and gets none.
    pub(crate) fn begins_at(&mut self, at: u64) {
        for act in self.acts.iter_mut().filter(|act| act.len != 0) {
            act.off += at;
        }
    }

    /// Takes `r`, the row of an action or a phase: `len` bytes of the text it was read
    /// from, `off` bytes into it, or 0 and 0 for a row that was read from no text. A row
    /// that cannot be an action of the trace is counted as dropped. Says whether it was
    /// taken.
    fn take_action(&mut self, r: &Row<'_>, off: u64, len: usize) -> bool {
        let (Some(ts), Some(name), Some(dur)) = (r.ts, r.name.as_deref(), r.dur) else {
            self.dropped += 1;
            return false;
        };
        if !(0..=MAX_DURATION_US).contains(&dur)
            || !(0..=MAX_TIMESTAMP_US - MAX_DURATION_US).contains(&ts)
            || len > u32::MAX as usize
            || self.acts.len() >= u32::MAX as usize
        {
            self.dropped += 1;
            return false;
        }
        if r.args
            .as_ref()
            .and_then(|a| a.failed.as_ref())
            .is_some_and(|value| !value.is_boolean())
        {
            self.rejected_fields += 1;
        }
        let (kind, failed, hit) = match &r.args {
            Some(a) => (
                a.kind.as_deref(),
                a.failed.as_ref().and_then(|value| value.as_bool()) == Some(true)
                    || a.exit.unwrap_or(0) != 0
                    || a.sig.unwrap_or(0) != 0,
                a.cache.is_some(),
            ),
            None => (None, false, false),
        };
        let test = r.cat == Some("test");
        let step = r.cat == Some("command");
        let not_recipe = test || step || matches!(r.cat, Some("cache") | Some("phase"));
        let (dir, why, run, cbytes) = match &r.args {
            Some(a) => (
                self.dirs.opt(a.dir.as_deref()),
                self.whys.opt(a.why.as_deref()),
                self.run_ids.opt(a.run.as_deref()),
                a.cache.as_ref().and_then(|c| c.bytes),
            ),
            None => (NO_STR, NO_STR, NO_STR, None),
        };
        let color = if test {
            CLASS_TEST
        } else if step {
            // whatever it is called: the name of a file that it sent says nothing of it
            CLASS_OTHER
        } else {
            classify(name, kind)
        };
        // cache/phase bookkeeping rows must not inflate span; a test or a step of the
        // command is work of the command
        if test || step || !not_recipe {
            self.min_ts = self.min_ts.min(ts);
            self.max_end = self.max_end.max(ts + dur);
        }
        self.names.push(name.to_owned());
        self.acts.push(Act {
            ts,
            dur,
            lane: 0,
            color,
            flags: (if failed { F_FAILED } else { 0 })
                | (if hit { F_CACHE_HIT } else { 0 })
                | (if not_recipe { F_NOT_RECIPE } else { 0 })
                | (if test { F_TEST } else { 0 })
                | (if step { F_STEP } else { 0 }),
            name: (self.names.len() - 1) as u32,
            off,
            len: len as u32,
            seq: 0, // assigned at merge: global file order
            dir,
            why,
            run,
            cache_bytes: cbytes,
        });
        true
    }
}

/// The rows of a trace that were read so far, from its start, and the command profiles
/// among them.
#[derive(Default)]
pub(crate) struct RowsRead {
    chunks: Vec<ChunkOut>,
    actions: usize,
    profiles: Profiles,
    profile_bytes: usize,
    profile_count: usize,
}

impl RowsRead {
    /// Takes the rows that follow those taken so far. `batch` is what [`parse_chunk`] made
    /// of `data`, piece by piece in order, each piece told that `data` starts `offset`
    /// bytes into the text. The command profiles among the rows are read from `data` here:
    /// a chunk only says where they are.
    pub(crate) fn take(&mut self, data: &[u8], offset: usize, batch: Vec<ChunkOut>) {
        self.profile_count += batch.iter().map(|c| c.profile_rows.len()).sum::<usize>();
        self.profile_bytes = self.profile_bytes.saturating_add(
            batch
                .iter()
                .flat_map(|c| &c.profile_rows)
                .map(|r| r.len)
                .sum::<usize>(),
        );
        if !self.profiles.unavailable {
            let mut batch_profiles = if self.profile_count
                <= crate::command_profile::MAX_PROFILE_RECORDS
                && self.profile_bytes <= 32 << 20
            {
                read_profiles(data, offset, &batch)
            } else {
                Profiles::refused("command-profile metadata exceeds reader limits; profiles are unavailable, action rows are retained".to_owned())
            };
            if batch_profiles.unavailable {
                self.profiles = batch_profiles;
            } else {
                self.profiles.rows.append(&mut batch_profiles.rows);
                self.profiles.warnings.append(&mut batch_profiles.warnings);
            }
        }
        self.actions += batch.iter().map(|c| c.acts.len()).sum::<usize>();
        self.chunks.extend(batch);
    }

    /// How many action rows were taken so far. The next one is this far into the trace's
    /// action rows, which is what [`KeptRow::seq`] counts.
    pub(crate) fn actions(&self) -> usize {
        self.actions
    }
}

/// Reads a piece of a trace's text that is whole rows and is in no file: the rows before
/// those of the actions, or the rows after them. An action row among them would have its
/// place in `text` as its `off`.
pub(crate) fn rows_of(text: &[u8]) -> ChunkOut {
    parse_chunk(text, 0)
}

/// An action row that is kept as text for a trace that is in no file.
pub(crate) struct KeptRow {
    /// The row's place among the trace's action rows, counted from its first.
    pub(crate) seq: u32,
    /// The row's whole line.
    pub(crate) text: Vec<u8>,
}

/// The trace of rows that were read where they were made. `label` is the path of the trace
/// file they were also written to, or stands where it would. Of rows that are in no file,
/// `kept` are the only ones that can be read again later; rows that are in a file have
/// their places in it, and the trace is given that file as its source once it is whole.
pub(crate) fn trace_of_unwritten_rows(
    label: &str,
    rows: RowsRead,
    kept: Vec<KeptRow>,
    made_ms: u128,
    check: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<Trace> {
    let mut text = Vec::new();
    let mut places = fxhash::FxHashMap::default();
    for row in kept {
        places.insert(row.seq, (text.len() as u64, row.text.len() as u32));
        text.extend_from_slice(&row.text);
    }
    let source = TraceSource::kept(text);
    let mut trace = trace_from_chunks(label, source, rows.chunks, rows.profiles, made_ms, check)?;
    if !places.is_empty() {
        for act in &mut trace.acts {
            if let Some(&(off, len)) = places.get(&act.seq) {
                (act.off, act.len) = (off, len);
            }
        }
    }
    Ok(trace)
}

fn parse_chunk(buf: &[u8], base_off: u64) -> ChunkOut {
    let mut out = ChunkOut::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let nl = buf[pos..].iter().position(|&b| b == b'\n');
        let end = match nl {
            Some(i) => pos + i + 1,
            None => buf.len(),
        };
        let raw = &buf[pos..end];
        let n = raw.len();
        if let Ok(line) = std::str::from_utf8(raw) {
            let s = line
                .trim()
                .trim_start_matches('\u{feff}')
                .trim_end_matches(',');
            if !s.starts_with('{') {
                // Array framing is expected; anything else on a line
                // of its own is an undecodable record and must be
                // counted like one, or the dropped tally lies.
                if !matches!(s, "" | "[" | "]" | "[]") {
                    out.dropped += 1;
                }
            } else if s.len() > 2 {
                let repaired;
                let parsed = match serde_json::from_str::<Row>(s) {
                    Ok(row) => Ok(row),
                    Err(error) => {
                        repaired = repair_optional_args(s);
                        if let Some(repaired) = &repaired {
                            out.rejected_fields += repaired.rejected_fields();
                            serde_json::from_str::<Row>(&repaired.row)
                        } else {
                            Err(error)
                        }
                    }
                };
                match parsed {
                    Ok(r) if r.ph == Some("X") => {
                        out.take_action(&r, base_off + pos as u64, n);
                    }
                    Ok(r) if r.ph == Some("M") && r.cat == Some("run") => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(s) {
                            let is_end = r.name.as_deref() == Some("run_end");
                            let is_start = r.name.as_deref() == Some("run_start");
                            if is_end || is_start {
                                out.run_evts.push(RunEvt {
                                    end: is_end,
                                    ts: r.ts.unwrap_or(0),
                                    val: v,
                                });
                            }
                        }
                    }
                    Ok(r) if r.ph == Some("M") && r.cat == Some("command-profile") => {
                        if out.profile_rows.len() < crate::command_profile::MAX_PROFILE_RECORDS {
                            out.profile_rows.push(ProfileRow {
                                off: base_off as usize
                                    + pos
                                    + (s.as_ptr() as usize - line.as_ptr() as usize),
                                len: s.len(),
                            });
                        } else {
                            out.profile_limit_exceeded = true;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => out.dropped += 1,
                }
            } else if s != "{}" {
                out.dropped += 1;
            }
        } else {
            out.dropped += 1;
        }
        pos = end;
    }
    out
}

/// A repaired row, as text or as a value, and disjoint rejection counts. RE markers
/// remain in the row, so a decoder which counts those markers adds only
/// `unmarked_rejections`.
pub(crate) struct Repaired<R> {
    pub row: R,
    pub unmarked_rejections: usize,
    marked_rejections: usize,
}

impl<R> Repaired<R> {
    fn rejected_fields(&self) -> usize {
        self.unmarked_rejections + self.marked_rejections
    }
}

/// [`repair_optional_args_of`] for a row that is text.
pub(crate) fn repair_optional_args(text: &str) -> Option<Repaired<String>> {
    let repaired = repair_optional_args_of(serde_json::from_str(text).ok()?)?;
    Some(Repaired {
        row: repaired.row.to_string(),
        unmarked_rejections: repaired.unmarked_rejections,
        marked_rejections: repaired.marked_rejections,
    })
}

/// Recover malformed optional fields only on the slow error path. Ordinary
/// records still use the borrowing typed decoder without a Value allocation.
pub(crate) fn repair_optional_args_of(
    mut row: serde_json::Value,
) -> Option<Repaired<serde_json::Value>> {
    use serde_json::Value;
    fn fields(value: &mut Value, strings: &[&str], numbers: &[&str], bools: &[&str]) -> usize {
        let Some(object) = value.as_object_mut() else {
            return 0;
        };
        let mut removed = 0;
        object.retain(|key, value| {
            let valid = if bools.contains(&key.as_str()) {
                value.is_boolean()
            } else if value.is_null() {
                true
            } else if strings.contains(&key.as_str()) {
                value.is_string()
            } else if numbers.contains(&key.as_str()) {
                value.as_i64().is_some()
            } else {
                true
            };
            removed += usize::from(!valid);
            valid
        });
        removed
    }
    let action_row = row.get("ph").and_then(Value::as_str) == Some("X");
    let mut numeric_normalized = false;
    for key in ["ts", "dur"] {
        if let Some(value) = row.get_mut(key)
            && value.as_i64().is_none()
            && let Some(number) = value.as_f64()
            && number.is_finite()
            && number.fract() == 0.0
            && (0.0..=9_007_199_254_740_991.0).contains(&number)
        {
            *value = Value::from(number as i64);
            numeric_normalized = true;
        }
    }
    let Some(args) = row.get_mut("args") else {
        return numeric_normalized.then_some(Repaired {
            row,
            unmarked_rejections: 0,
            marked_rejections: 0,
        });
    };
    let mut removed = 0;
    let mut marked_rejections = 0;
    if !args.is_object() && !args.is_null() {
        *args = Value::Null;
        removed += 1;
    } else {
        removed += fields(
            args,
            &[
                "kind",
                "src",
                "dir",
                "why",
                "run",
                "target",
                "execution_metadata",
            ],
            &[
                "exit",
                "sig",
                "maxrss",
                "bytes_in",
                "bytes_out",
                "exec_us",
                "wall_time_us",
                "tries",
                "cpu_us",
            ],
            if action_row {
                &["failed", "elastic"]
            } else {
                &["elastic"]
            },
        );
        for key in ["cache", "stages", "re", "winner"] {
            let Some(value) = args.get_mut(key) else {
                continue;
            };
            if !value.is_object() && !value.is_null() {
                *value = Value::Null;
                removed += 1;
                continue;
            }
            if let Some(object) = value.as_object_mut() {
                let mut invalid_re = Vec::new();
                object.retain(|field, value| {
                    let valid = if key == "re" && field == "invalid_counter_fields" {
                        value
                            .as_array()
                            .is_some_and(|items| items.iter().all(Value::is_string))
                    } else {
                        value.is_null()
                            || match field.as_str() {
                                "execute_source" | "hashing_source" => value.is_string(),
                                "bytes" => value.as_i64().is_some(),
                                "hit" => value.is_boolean(),
                                "client_start" => crate::types::micros_value(value).is_some(),
                                _ if field.ends_with("_us") || key == "re" => {
                                    value.as_i64().is_some()
                                }
                                _ => true,
                            }
                    };
                    removed += usize::from(!valid);
                    if !valid && key == "re" && field != "invalid_counter_fields" {
                        invalid_re.push(Value::String(field.clone()));
                    }
                    valid
                });
                if !invalid_re.is_empty() {
                    marked_rejections += invalid_re.len();
                    object
                        .entry("invalid_counter_fields")
                        .or_insert_with(|| Value::Array(Vec::new()))
                        .as_array_mut()
                        .expect("validated diagnostic array")
                        .extend(invalid_re);
                }
            }
        }
        for key in ["attempts", "attempt_status"] {
            let Some(value) = args.get_mut(key) else {
                continue;
            };
            if !value.is_array() {
                *value = Value::Array(Vec::new());
                removed += 1;
            } else if let Some(items) = value.as_array_mut() {
                items.retain_mut(|item| {
                    let valid = if key == "attempt_status" {
                        item.is_string()
                    } else {
                        item.is_object()
                    };
                    if valid && key == "attempts" {
                        removed += fields(item, &["status"], &["dur_us"], &["elastic"]);
                        if let Some(object) = item.as_object_mut() {
                            for key in ["start", "client_start"] {
                                if object.get(key).is_some_and(|v| {
                                    !v.is_null() && crate::types::micros_value(v).is_none()
                                }) {
                                    object.remove(key);
                                    removed += 1;
                                }
                            }
                        }
                    }
                    removed += usize::from(!valid);
                    valid
                });
            }
        }
    }
    (removed != 0 || numeric_normalized).then_some(Repaired {
        row,
        unmarked_rejections: removed - marked_rejections,
        marked_rejections,
    })
}

#[derive(Default)]
struct Profiles {
    // Keep invalid rows with a known run, too: a valid row followed by a
    // malformed duplicate must not silently keep the first profile.
    rows: Vec<(String, Option<crate::command_profile::CommandProfile>)>,
    warnings: Vec<String>,
    /// The whole set was refused: no rows, and later batches add none.
    unavailable: bool,
}

impl Profiles {
    fn refused(warning: String) -> Self {
        Self {
            warnings: vec![warning],
            unavailable: true,
            ..Default::default()
        }
    }
}

fn profile_diagnostic(error: &anyhow::Error) -> String {
    // Deserializer errors can echo a hostile string value. Bound the retained
    // diagnostic while formatting, not by first allocating another full copy.
    struct Diagnostic {
        text: String,
        truncated: bool,
    }
    impl std::fmt::Write for Diagnostic {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            let remaining = 1024usize.saturating_sub(self.text.len());
            if text.len() <= remaining {
                self.text.push_str(text);
                return Ok(());
            }
            let mut end = remaining;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.push_str(&text[..end]);
            self.truncated = true;
            Err(std::fmt::Error)
        }
    }
    use std::fmt::Write as _;
    let mut diagnostic = Diagnostic {
        text: String::new(),
        truncated: false,
    };
    let _ = write!(&mut diagnostic, "{error:#}");
    if diagnostic.truncated {
        diagnostic.text.push_str("... [diagnostic truncated]");
    }
    diagnostic.text
}

fn read_profiles(data: &[u8], base: usize, chunks: &[ChunkOut]) -> Profiles {
    use crate::command_profile::MAX_PROFILE_BYTES;
    use crate::command_profile::MAX_PROFILE_RECORDS;

    // Bound metadata across an appended trace, not independently per parser
    // thread. Refuse the profiles together if omitted rows could be duplicate
    // identities; ordinary actions and run headers remain usable.
    const MAX_TOTAL_BYTES: usize = 32 << 20;
    let count: usize = chunks.iter().map(|c| c.profile_rows.len()).sum();
    let bytes = chunks
        .iter()
        .flat_map(|c| &c.profile_rows)
        .try_fold(0usize, |sum, row| sum.checked_add(row.len));
    if count > MAX_PROFILE_RECORDS
        || chunks.iter().any(|c| c.profile_limit_exceeded)
        || bytes.is_none_or(|n| n > MAX_TOTAL_BYTES)
        || chunks
            .iter()
            .flat_map(|c| &c.profile_rows)
            .any(|row| row.len > MAX_PROFILE_BYTES + (64 << 10))
    {
        return Profiles::refused("command-profile metadata exceeds reader limits; profiles are unavailable, action rows are retained".to_owned());
    }
    let mut profiles = Profiles::default();
    for row in chunks.iter().flat_map(|c| &c.profile_rows) {
        let value = row
            .off
            .checked_sub(base)
            .and_then(|start| {
                start
                    .checked_add(row.len)
                    .and_then(|end| data.get(start..end))
            })
            .context("profile row is outside the parsed input")
            .and_then(|raw| {
                serde_json::from_slice::<serde_json::Value>(raw).context("decode profile metadata")
            });
        let value = match value {
            Ok(value) => value,
            Err(error) => {
                return Profiles::refused(format!(
                    "command-profile metadata cannot be decoded unambiguously; profiles are unavailable: {}",
                    profile_diagnostic(&error)
                ));
            }
        };
        let args = &value["args"];
        let run = args
            .get("run")
            .and_then(serde_json::Value::as_str)
            .filter(|run| !run.is_empty() && run.len() <= 16_384);
        let decoded = crate::command_profile::decode_args(args)
            .and_then(|p| p.context("command-profile metadata has no profile payload"));
        match decoded {
            Ok(profile) => profiles.rows.push((
                profile.run.clone().expect("decode_args binds run"),
                Some(profile),
            )),
            Err(error) => {
                if let Some(run) = run {
                    profiles.rows.push((run.to_owned(), None));
                }
                profiles.warnings.push(format!(
                    "command-profile metadata ignored: {}",
                    profile_diagnostic(&error)
                ));
            }
        }
    }
    profiles
}

fn attach_profiles(profiles: Profiles, runs: &mut [RunInfo]) -> Vec<String> {
    let mut warnings = profiles.warnings;
    let mut seen = fxhash::FxHashSet::default();
    for (run, profile) in profiles.rows {
        let duplicate = !seen.insert(run.clone());
        if let Some(slot) = runs.iter_mut().find(|r| r.run == run) {
            if duplicate {
                slot.command_profile = None;
                warnings.push(format!(
                    "multiple command profiles for run {run}; profile is unavailable"
                ));
            } else {
                slot.command_profile = profile;
            }
        } else {
            warnings.push(format!(
                "command profile for run {run} has no matching run metadata; ignored"
            ));
        }
    }
    warnings
}

/// Refuses the input called `path`, of `bytes` bytes, where that is more than `max` allows;
/// a `max` of 0 allows any.
pub(crate) fn check_input_bytes(path: &str, bytes: u64, max: u64) -> anyhow::Result<()> {
    anyhow::ensure!(
        max == 0 || bytes <= max,
        "{path} is {bytes} bytes, over the {max} byte input cap; pass \
         --max-input-bytes=N (0 = uncapped) if this is really the file you mean"
    );
    Ok(())
}

/// Test support: the trace of the trace JSON at `path`, read whole and on this thread. The
/// fixtures of `testdata/` are such files, and so are the traces that tests write for
/// themselves. Nothing that the program opens is read here: the trace of a build is put
/// together where its rows are made (`trace_of_unwritten_rows`), or read from its
/// conversion file.
pub fn parse(path: &str) -> anyhow::Result<Trace> {
    let file = std::fs::File::open(path).with_context(|| format!("open {path}"))?;
    let started = Instant::now();
    let source = TraceSource::new(file).with_context(|| format!("identify {path}"))?;
    let mut text = Vec::new();
    source
        .reader()
        .read_to_end(&mut text)
        .with_context(|| format!("read {path}"))?;
    let mut rows = RowsRead::default();
    rows.take(&text, 0, vec![parse_chunk(&text, 0)]);
    let read_ms = started.elapsed().as_millis();
    // the rows are read again later from the file, by their places
    drop(text);
    let trace = trace_from_chunks(
        path,
        source,
        rows.chunks,
        rows.profiles,
        read_ms,
        &|| Ok(()),
    )?;
    trace
        .source
        .validate()
        .with_context(|| format!("{path} changed while parsing"))?;
    Ok(trace)
}

/// The trace of the rows that were read: `chunks` are the rows of the file from its start to
/// its end, each chunk as [`parse_chunk`] read it, and `profiles` the command profiles among
/// them. This is the second half of reading a trace, whatever its rows were read from: it
/// puts the rows in one table, gives each its lane, and says what the trace has to warn of.
fn trace_from_chunks(
    path: &str,
    source: TraceSource,
    chunks: Vec<ChunkOut>,
    profiles: Profiles,
    parse_ms: u128,
    check: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<Trace> {
    // ---- order-preserving merge ----
    let t1 = Instant::now();
    let action_count: usize = chunks.iter().map(|c| c.acts.len()).sum();
    anyhow::ensure!(
        action_count < u32::MAX as usize,
        "too many action rows for compact indices"
    );
    let mut acts: Vec<Act> = Vec::with_capacity(action_count);
    let mut names: Vec<String> = Vec::with_capacity(acts.capacity());
    let mut dirs = Intern::default();
    let mut whys = Intern::default();
    let mut run_ids = Intern::default();
    let mut runs: Vec<RunInfo> = Vec::new();
    let mut dropped = 0usize;
    let mut rejected_fields = 0usize;
    let mut min_ts = i64::MAX;
    let mut max_end = 0i64;
    for c in chunks {
        check()?;
        let remap = |vals: Intern, it: &mut Intern| -> Vec<u32> {
            vals.into_vals().iter().map(|v| it.get_or(v)).collect()
        };
        let dmap = remap(c.dirs, &mut dirs);
        let wmap = remap(c.whys, &mut whys);
        let rmap = remap(c.run_ids, &mut run_ids);
        let base = acts.len() as u32;
        for mut a in c.acts {
            a.seq = base + (a.name); // chunk-local name idx == chunk-local act idx
            a.name = a.seq;
            if a.dir != NO_STR {
                a.dir = dmap[a.dir as usize];
            }
            if a.why != NO_STR {
                a.why = wmap[a.why as usize];
            }
            if a.run != NO_STR {
                a.run = rmap[a.run as usize];
            }
            acts.push(a);
        }
        names.extend(c.names);
        for e in c.run_evts {
            let run_id = e
                .val
                .get("args")
                .and_then(|a| a.get("run"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            // start and end merge symmetrically by run id, so a
            // duplicated or out-of-order header cannot mint a second
            // RunInfo for the same run
            let slot = match runs.iter_mut().position(|q| q.run == run_id) {
                Some(i) => &mut runs[i],
                None => {
                    runs.push(RunInfo::default());
                    runs.last_mut().expect("just pushed")
                }
            };
            merge_run_info(slot, &e.val, e.ts, e.end);
        }
        dropped += c.dropped;
        rejected_fields += c.rejected_fields;
        min_ts = min_ts.min(c.min_ts);
        max_end = max_end.max(c.max_end);
    }

    if min_ts == i64::MAX {
        min_ts = 0;
    }
    let mut busy = 0i64;
    let mut n_failed = 0;
    let mut n_hits = 0;
    let mut class_count = [0usize; CLASS_NAMES.len()];
    let mut class_time = [0i64; CLASS_NAMES.len()];
    for a in &mut acts {
        a.ts -= min_ts;
        busy = busy
            .checked_add(a.dur)
            .filter(|n| *n <= i64::MAX / 1000)
            .context("aggregate action durations exceed the supported arithmetic range")?;
        // failed/hit counts cover recipe rows only: a cache or phase
        // bookkeeping row also carries exit codes and cache objects,
        // and counting those double-counted every served action
        if a.flags & F_NOT_RECIPE == 0 {
            n_failed += usize::from(a.flags & F_FAILED != 0);
            n_hits += usize::from(a.flags & F_CACHE_HIT != 0);
        }
        class_count[a.color as usize] += 1;
        class_time[a.color as usize] += a.dur;
    }
    let layout = crate::lanes::assign(&mut acts);
    check()?;
    acts.sort_unstable_by_key(|a| (a.lane, a.ts));
    let n_lanes = layout.n_lanes as usize;
    let mut lanes: Vec<Lane> = Vec::with_capacity(n_lanes);
    let mut i = 0u32;
    for lane in 0..n_lanes as u32 {
        let start = i;
        let mut max_dur = 0i64;
        while (i as usize) < acts.len() && acts[i as usize].lane == lane {
            max_dur = max_dur.max(acts[i as usize].dur);
            i += 1;
        }
        lanes.push(Lane {
            start,
            end: i,
            max_dur,
        });
    }
    let index_ms = t1.elapsed().as_millis();

    let mut health = Health {
        rejected_fields,
        ..Health::default()
    };
    if rejected_fields != 0 {
        health.warnings.push(format!(
            "{rejected_fields} malformed optional field(s) ignored; action rows retained"
        ));
    }
    health.warnings.extend(attach_profiles(profiles, &mut runs));
    if dropped > 0 {
        health
            .warnings
            .push(format!("{dropped} undecodable line(s) skipped"));
    }
    let unended = runs.iter().filter(|r| !r.ended).count();
    if unended > 0 {
        // per run, not all-or-nothing: an appended multi-run trace with
        // one torn run must still warn
        health.warnings.push(if runs.len() == 1 {
            "no run_end footer: build was killed or capture is incomplete".to_owned()
        } else {
            format!(
                "{unended} of {} runs have no run_end footer: build was \
                 killed or capture is incomplete",
                runs.len()
            )
        });
    }
    health.dropped = dropped;
    health.unended = unended;
    // a run that ended without a result, and a capture that says it is
    // short, each warn once; a run with no run_end already did above
    for r in &runs {
        let who = |msg: String| {
            if runs.len() == 1 {
                msg
            } else {
                format!("run {}: {msg}", r.run)
            }
        };
        if r.duplicate_records > 0 {
            health.warnings.push(who(format!(
                "{} duplicate run header/footer record(s); the first was kept",
                r.duplicate_records
            )));
        }
        if r.started && r.end_ts.is_some_and(|end| end < r.ts) {
            health.warnings.push(who(
                "run_end precedes run_start; command wall duration is unavailable".to_owned(),
            ));
        }
        if r.ended && r.outcome == Outcome::Unknown {
            health.warnings.push(who(
                "run_end records no reliable command result; the outcome is unknown, not success"
                    .to_owned(),
            ));
        }
        if let Some(state) = &r.dep_capture {
            for p in state.problems() {
                health.warnings.push(who(p));
            }
        }
    }

    Ok(Trace {
        path: path.to_owned(),
        source,
        acts,
        names,
        lanes,
        span: max_end - min_ts,
        t0_abs: min_ts,
        busy,
        n_failed,
        n_hits,
        class_count,
        class_time,
        runs,
        health,
        parse_ms,
        index_ms,
        dirs: dirs.into_vals(),
        whys: whys.into_vals(),
        run_ids: run_ids.into_vals(),
        bands: layout.bands,
    })
}

/// Resolve a `--run` selector against the trace's runs: an exact run-id
/// match wins, else a 1-based ordinal in file order. No selector is fine
/// only when the trace holds a single run — guessing among appended runs
/// would silently analyze the wrong build (docs/contract.md).
pub fn select_run(runs: &[RunInfo], sel: Option<&str>) -> anyhow::Result<usize> {
    let listing = || {
        runs.iter()
            .enumerate()
            .map(|(i, r)| {
                format!(
                    "  {}: {}",
                    i + 1,
                    if r.run.is_empty() { "?" } else { &r.run }
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    if runs.is_empty() {
        anyhow::bail!("trace carries no run_start/run_end records");
    }
    match sel {
        None if runs.len() == 1 => Ok(0),
        None => anyhow::bail!(
            "trace holds {} runs; pick one with --run=<id|ordinal>:\n{}",
            runs.len(),
            listing()
        ),
        Some(s) => {
            if let Some(i) = runs.iter().position(|r| r.run == s) {
                return Ok(i);
            }
            if let Ok(n) = s.parse::<usize>() {
                if n >= 1 && n <= runs.len() {
                    return Ok(n - 1);
                }
            }
            anyhow::bail!(
                "--run={s} matches no run id and is not an ordinal 1..={}:\n{}",
                runs.len(),
                listing()
            )
        }
    }
}

/// Resolve metadata-bearing and legacy action-only traces identically.
/// A completely unnamed old trace is valid; several named runs need an
/// explicit selection even when `run_start` records were never written.
pub fn select_trace_run(tr: &Trace, sel: Option<&str>) -> anyhow::Result<Option<String>> {
    // Appended legacy rows can name a run whose metadata was not retained.
    // Keep metadata order, then append distinct action-only IDs; metadata for
    // one run must not silently make another recorded run unselectable.
    let mut seen = std::collections::HashSet::new();
    let runs: Vec<RunInfo> = tr
        .runs
        .iter()
        .map(|r| r.run.as_str())
        .chain(tr.run_ids.iter().map(String::as_str))
        .filter(|r| !r.is_empty() && seen.insert(*r))
        .map(|r| RunInfo {
            run: r.to_owned(),
            ..Default::default()
        })
        .collect();
    if runs.is_empty() && sel.is_none() {
        return Ok(None);
    }
    select_run(&runs, sel).map(|i| Some(runs[i].run.clone()))
}

/// Culled paint pass; PAINT gets (act_idx, x0, x1, row).
pub fn cull<F: FnMut(usize, f32, f32, usize)>(
    tr: &Trace,
    t_left: f64,
    upp: f64,
    lane_top: usize,
    lane_rows: usize,
    width_px: f32,
    mut paint: F,
) -> (usize, usize) {
    if !upp.is_finite()
        || upp <= 0.0
        || !t_left.is_finite()
        || !width_px.is_finite()
        || width_px <= 0.0
    {
        return (0, 0);
    }
    let mut painted = 0;
    let mut merged = 0;
    let t_right = t_left + upp * width_px as f64;
    for row in 0..lane_rows {
        let li = lane_top + row;
        if li >= tr.lanes.len() {
            break;
        }
        let l = &tr.lanes[li];
        let slice = &tr.acts[l.start as usize..l.end as usize];
        // lanes::pack never overlaps actions within a lane, and parsing
        // rejects negative durations: end times are monotone in this slice.
        let lo = slice.partition_point(|a| ((a.ts + a.dur) as f64) < t_left);
        let mut last_x2 = f32::MIN;
        for (k, a) in slice[lo..].iter().enumerate() {
            let ts = a.ts as f64;
            if ts > t_right {
                break;
            }
            if (ts + a.dur as f64) < t_left {
                continue;
            }
            let x0 = ((ts - t_left) / upp).clamp(-4.0, width_px as f64 + 4.0) as f32;
            let x1 =
                (((ts + a.dur as f64) - t_left) / upp).clamp(-4.0, width_px as f64 + 4.0) as f32;
            if x1 - x0 < 0.8 && x0 < last_x2 + 0.4 {
                merged += 1;
                continue;
            }
            last_x2 = x1.max(x0 + 0.8);
            painted += 1;
            paint(
                l.start as usize + lo + k,
                x0.max(-4.0),
                x1.min(width_px + 4.0),
                row,
            );
        }
    }
    (painted, merged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdata as fixture;

    #[test]
    fn missing_invalid_and_zero_durations_are_distinct() {
        let (path, _scratch) = crate::scratch_path("numeric-rows-trace.json");
        std::fs::write(&path, "\u{feff}[\n  {\"ph\":\"X\",\"name\":\"zero\",\"ts\":1.0,\"dur\":0.0},\n{\"ph\":\"X\",\"name\":\"missing\",\"ts\":2},\n{\"ph\":\"X\",\"name\":\"negative\",\"ts\":2,\"dur\":-3},\n{\"ph\":\"X\",\"dur\":4},\n{\"ph\":\"X\",\"name\":\"huge\",\"ts\":2,\"dur\":9223372036854775807}\n]\n").unwrap();
        let trace = parse(path.to_str().unwrap()).unwrap();
        assert_eq!(trace.acts.len(), 1);
        assert_eq!(trace.acts[0].dur, 0);
        assert_eq!(trace.health.dropped, 4);
    }

    #[test]
    fn run_selection_unifies_metadata_and_action_only_run_ids() {
        let (path, _scratch) = crate::scratch_path("mixed-run-metadata.json");
        std::fs::write(&path, concat!(
            "[\n",
            r#"{"ph":"M","cat":"run","name":"run_start","ts":100,"args":{"run":"A"}},"#, "\n",
            r#"{"ph":"X","name":"b","ts":110,"dur":20,"args":{"run":"B"}},"#, "\n",
            r#"{"ph":"X","name":"a","ts":120,"dur":10,"args":{"run":"A"}},"#, "\n",
            r#"{"ph":"M","cat":"run","name":"run_end","ts":150,"args":{"run":"A","outcome":"success"}}"#, "\n",
            "]\n",
        )).unwrap();
        let tr = parse(path.to_str().unwrap()).unwrap();
        assert!(select_trace_run(&tr, None).is_err());
        for (selector, expected) in [("A", "A"), ("B", "B"), ("1", "A"), ("2", "B")] {
            assert_eq!(
                select_trace_run(&tr, Some(selector)).unwrap().as_deref(),
                Some(expected)
            );
        }
        assert_eq!(tr.selected_summary(Some("B")).actions, 1);
        assert!(select_trace_run(&tr, Some("3")).is_err());
    }

    fn profile_row(run: &str) -> serde_json::Value {
        serde_json::json!({"ph":"M","cat":"command-profile","name":"command_profile","ts":100,"args":{
            "run":run,"profile":{"schema_version":1,"origin_us":100,
            "command_start_offset_us":0,"command_end_offset_us":100,
            "lifecycle":[{"kind":"command","start_offset_us":0,"duration_us":100}]}}})
    }

    /// The trace of `rows`, read as a conversion reads the rows that it has as text: in
    /// `pieces` pieces of whole rows, one after another.
    fn parse_profile_rows(rows: &[serde_json::Value], pieces: usize) -> Trace {
        let lines: Vec<String> = rows.iter().map(|row| format!("{row},\n")).collect();
        let mut read = RowsRead::default();
        for piece in lines.chunks(lines.len().div_ceil(pieces)) {
            let text = piece.concat();
            read.take(text.as_bytes(), 0, vec![rows_of(text.as_bytes())]);
        }
        // These tests inspect eagerly parsed fields only, not lazy readers.
        trace_of_unwritten_rows("command-profile-rows", read, Vec::new(), 0, &|| Ok(())).unwrap()
    }

    fn profile_trace_rows() -> Vec<serde_json::Value> {
        use serde_json::json;
        vec![
            json!({"ph":"M","cat":"run","name":"run_start","ts":100,"args":{"run":"a"}}),
            json!({"ph":"X","name":"action","ts":110,"dur":10,"args":{"run":"a"}}),
            json!({"ph":"M","cat":"run","name":"run_end","ts":200,"args":{"run":"a","exit":0}}),
        ]
    }

    #[test]
    fn command_profiles_are_ready_after_parse_and_preserve_run_header_order() {
        use serde_json::json;
        let mut rows = profile_trace_rows();
        rows.insert(0, profile_row("b"));
        rows.insert(
            2,
            json!({"ph":"M","cat":"run","name":"run_start","ts":100,"args":{"run":"b"}}),
        );
        rows.push(profile_row("a"));
        rows.push(
            json!({"ph":"M","cat":"run","name":"run_end","ts":200,"args":{"run":"b","exit":0}}),
        );
        let one = parse_profile_rows(&rows, 1);
        let many = parse_profile_rows(&rows, 4);
        assert_eq!(
            one.runs.iter().map(|r| r.run.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(one.acts.len(), 1);
        assert_eq!(one.span, 10);
        assert!(one.health.warnings.is_empty(), "{:?}", one.health.warnings);
        assert_eq!(many.health.warnings, one.health.warnings);
        for (a, b) in one.runs.iter().zip(&many.runs) {
            assert_eq!(a.command_profile, b.command_profile);
            assert_eq!(
                a.command_profile.as_ref().unwrap().run.as_deref(),
                Some(a.run.as_str())
            );
        }
        assert_eq!(select_run(&many.runs, Some("2")).unwrap(), 1);
    }

    #[test]
    fn malformed_cross_run_or_duplicate_profiles_never_discard_actions() {
        use serde_json::json;
        let mut invalids = vec![profile_row("a"); 4];
        invalids[0]["args"]["profile"]["schema_version"] = json!(99);
        invalids[1]["args"]["profile"]["origin_us"] = json!(-1);
        invalids[2]["args"]["profile"]["run"] = json!("b");
        invalids[3]["args"]
            .as_object_mut()
            .unwrap()
            .remove("profile");
        for invalid in invalids {
            for with_prior in [false, true] {
                let mut rows = profile_trace_rows();
                if with_prior {
                    rows.push(profile_row("a"));
                }
                rows.push(invalid.clone());
                let trace = parse_profile_rows(&rows, 4);
                assert_eq!(trace.acts.len(), 1);
                assert_eq!(trace.span, 10);
                assert_eq!(trace.health.dropped, 0);
                assert!(trace.runs[0].command_profile.is_none());
                assert!(
                    trace
                        .health
                        .warnings
                        .iter()
                        .any(|w| w.contains("command-profile"))
                );
            }
        }
        let mut rows = profile_trace_rows();
        rows.extend([profile_row("a"), profile_row("a"), profile_row("a")]);
        let trace = parse_profile_rows(&rows, 4);
        assert!(trace.runs[0].command_profile.is_none());
        assert!(
            trace
                .health
                .warnings
                .iter()
                .any(|w| w.contains("multiple command profiles"))
        );
    }

    #[test]
    fn orphan_profiles_do_not_mint_runs_or_change_action_only_selection() {
        use serde_json::json;
        let trace = parse_profile_rows(
            &[
                profile_row("unrelated"),
                json!({"ph":"X","name":"action","ts":110,"dur":10,"args":{"run":"a"}}),
            ],
            4,
        );
        assert!(trace.runs.is_empty());
        assert_eq!(
            select_trace_run(&trace, None).unwrap().as_deref(),
            Some("a")
        );
        assert!(
            trace
                .health
                .warnings
                .iter()
                .any(|w| w.contains("no matching run metadata"))
        );
        let legacy = parse_profile_rows(&profile_trace_rows(), 1);
        assert!(legacy.runs[0].command_profile.is_none());
        assert!(legacy.health.warnings.is_empty());
    }

    #[test]
    fn profile_row_caps_are_global_and_refuse_ambiguous_omitted_duplicates() {
        let mut rows = profile_trace_rows();
        rows.extend((0..=crate::command_profile::MAX_PROFILE_RECORDS).map(|_| profile_row("a")));
        for threads in [1, 4] {
            let trace = parse_profile_rows(&rows, threads);
            assert!(trace.runs[0].command_profile.is_none());
            assert_eq!(trace.acts.len(), 1);
            assert_eq!(trace.health.dropped, 0);
            assert_eq!(trace.health.warnings.len(), 1);
            assert!(trace.health.warnings[0].contains("exceeds reader limits"));
        }
    }

    #[test]
    fn invalid_profile_error_text_is_bounded_without_losing_actions() {
        let mut bad = profile_row("a");
        bad["args"]["profile"]["schema_version"] = serde_json::json!("é".repeat(100_000));
        let mut rows = profile_trace_rows();
        rows.push(bad);
        let trace = parse_profile_rows(&rows, 4);
        assert_eq!(trace.acts.len(), 1);
        assert!(trace.runs[0].command_profile.is_none());
        assert_eq!(trace.health.warnings.len(), 1);
        assert!(trace.health.warnings[0].len() < 1200);
        assert!(trace.health.warnings[0].contains("diagnostic truncated"));
    }

    #[test]
    fn action_only_runs_use_the_same_selection_contract_as_run_headers() {
        let (path, _scratch) = crate::scratch_path("quality-action-only-selection.json");
        std::fs::write(
            &path,
            concat!(
                "[\n",
                "{\"ph\":\"X\",\"name\":\"a\",\"ts\":0,\"dur\":1,\"args\":{\"run\":\"r1\"}},\n",
                "{\"ph\":\"X\",\"name\":\"b\",\"ts\":1,\"dur\":1,\"args\":{\"run\":\"r2\"}}\n]\n"
            ),
        )
        .unwrap();
        let tr = parse(path.to_str().unwrap()).unwrap();
        assert!(select_trace_run(&tr, None).is_err());
        assert_eq!(
            select_trace_run(&tr, Some("2")).unwrap().as_deref(),
            Some("r2")
        );
        assert_eq!(
            select_trace_run(&tr, Some("r1")).unwrap().as_deref(),
            Some("r1")
        );
        assert!(select_trace_run(&tr, Some("missing")).is_err());
    }

    #[test]
    fn lazy_reads_never_mix_a_replaced_path_or_an_in_place_rewrite() {
        use std::io::Read;
        use std::io::Seek;
        use std::io::SeekFrom;
        let (path, _scratch) = crate::scratch_path("quality-source-generation.json");
        let original = "[\n{\"ph\":\"X\",\"name\":\"old\",\"ts\":0,\"dur\":1}\n]\n";
        std::fs::write(&path, original).unwrap();
        let tr = parse(path.to_str().unwrap()).unwrap();
        let mut first = tr.source_reader().unwrap();
        let mut second = tr.source_reader().unwrap();
        first.seek(SeekFrom::Start(2)).unwrap();
        let mut buf = [0u8; 2];
        second.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"[\n", "lazy readers have independent seek positions");

        let replacement = path.with_file_name("quality-source-replacement.json");
        std::fs::write(&replacement, original.replace("old", "new")).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        // Unix unlink metadata can conservatively invalidate the old
        // generation. Either refusal or the retained original is safe;
        // reading bytes from the new pathname is never safe.
        if let Ok(mut r) = tr.source_reader() {
            let mut got = String::new();
            r.read_to_string(&mut got).unwrap();
            tr.validate_source().unwrap();
            assert_eq!(got, original);
        }

        let fresh = parse(path.to_str().unwrap()).unwrap();
        std::fs::write(&path, original).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1)),
        )
        .unwrap();
        assert!(
            fresh.source_reader().is_err(),
            "same-length in-place edits invalidate offsets"
        );
    }

    #[test]
    fn argv_recovery_names_the_build_the_user_typed() {
        // the real 2026-09-05 mobile capture: the target trails a
        // boolean flag, so "skip the token after a flag" would drop it
        assert_eq!(
            targets_from_argv(&[
                "/path/to/buck2",
                "--isolation-dir",
                "mob-igios-noext",
                "build",
                "--client-metadata",
                "reason=mobile laptop build trace capture",
                "--log-action-deps",
                "igios-no-extensions",
            ]),
            vec!["igios-no-extensions".to_owned()]
        );
        // several targets, and a target directly after the subcommand
        assert_eq!(
            targets_from_argv(&["buck2", "build", "//foo:bar", "//baz:qux"]),
            vec!["//foo:bar".to_owned(), "//baz:qux".to_owned()]
        );
        // the subcommand is never itself a target
        assert_eq!(targets_from_argv(&["buck2", "build"]), Vec::<String>::new());
        // a k=v flag value, a numeric flag value and an @argfile all end
        // the run rather than being mistaken for targets
        assert_eq!(
            targets_from_argv(&["buck2", "build", "//a:b", "-c", "foo=bar"]),
            Vec::<String>::new()
        );
        assert_eq!(
            targets_from_argv(&["buck2", "build", "//a:b", "-j", "8"]),
            Vec::<String>::new()
        );
        assert_eq!(
            targets_from_argv(&["buck2", "build", "@mode/opt", "//a:b"]),
            vec!["//a:b".to_owned()]
        );
        // nothing to recover from
        assert_eq!(targets_from_argv(&[]), Vec::<String>::new());
        assert_eq!(targets_from_argv(&["buck2"]), Vec::<String>::new());
    }

    #[test]
    fn smoke_trace_parses_with_buck_semantics() {
        let p = fixture("smoke-trace.json");
        let tr = parse(&p).unwrap();
        assert_eq!(tr.acts.len(), 4);
        assert_eq!(tr.names.len(), 4);
        // phase row (ts before the first recipe) must not move the origin
        assert_eq!(tr.t0_abs, 1_000_100);
        assert_eq!(tr.span, 900);
        assert_eq!(tr.n_hits, 1);
        assert_eq!(tr.n_failed, 1);
        assert_eq!(tr.busy, 1_800); // all rows, phases included
        // cache-hit action classed "cache" via kind, genrule via name
        assert_eq!(tr.class_count[6], 1);
        assert_eq!(tr.class_count[3], 1);
        assert_eq!(tr.class_count[5], 2);
        // 3 overlapping recipes in the daemon band + 1 phase row behind
        assert_eq!(tr.bands.len(), 2);
        assert_eq!(tr.bands[0].nrows, 3);
        assert_eq!(tr.lanes.len(), 4);
        assert!(tr.health.warnings.is_empty(), "{:?}", tr.health.warnings);
        // run merge: start fields + end fields land on one RunInfo
        assert_eq!(tr.runs.len(), 1);
        let r = &tr.runs[0];
        assert_eq!(r.run, "aaaa-bbbb");
        assert_eq!(r.ncpu, Some(64));
        assert_eq!(r.result, Some(1));
        assert_eq!(r.cache_hits, Some(1));
        assert_eq!(
            r.file_changes.as_deref(),
            Some(&["fbcode/x/y.rs".to_owned()][..])
        );
        assert_eq!(r.file_changes_total, Some(1));
        // side tables interned
        assert_eq!(tr.dirs, vec!["/repo".to_owned()]);
        assert_eq!(tr.whys.len(), 1);
        assert_eq!(tr.run_ids, vec!["aaaa-bbbb".to_owned()]);
    }

    #[test]
    fn torn_capture_counts_drops_and_warns() {
        let p = fixture("torn-trace.txt");
        let tr = parse(&p).unwrap();
        assert_eq!(tr.acts.len(), 1);
        assert_eq!(tr.health.warnings.len(), 2, "{:?}", tr.health.warnings);
        assert!(tr.health.warnings[0].contains("1 undecodable"));
        assert!(tr.health.warnings[1].contains("no run_end"));
        // the typed counts mirror the strings
        assert_eq!((tr.health.dropped, tr.health.unended), (1, 1));
        // a run with no run_end is torn, not "outcome unknown" as well
        assert_eq!(tr.runs[0].outcome, Outcome::Unknown);
        assert!(tr.runs[0].dep_capture.is_none());
    }

    #[test]
    fn run_end_with_null_exit_is_ended_but_the_outcome_is_unknown() {
        let (dir, _scratch) = crate::scratch_dir();
        let write = |name: &str, body: &str| {
            let p = dir.join(format!("{name}.json"));
            std::fs::write(&p, body).unwrap();
            p.to_string_lossy().into_owned()
        };
        let p = write(
            "nullexit",
            concat!(
                "[\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":0,"pid":1,"args":{"v":1,"run":"a"}},"#,
                "\n",
                r#"{"ph":"X","cat":"recipe","name":"x","ts":0,"dur":5,"args":{"run":"a"}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_end","ts":10,"pid":1,"args":{"v":1,"run":"a","exit":null,"outcome":"unknown","dep_capture":{"state":"started","footer_present":false,"finality":"unknown","declared":{},"observed":{"actions_recorded":1,"tset_def_events":0},"command_result_seen":false,"command_end_seen":false}}}"#,
                "\n]\n"
            ),
        );
        let tr = parse(&p).unwrap();
        let r = &tr.runs[0];
        assert!(r.ended);
        assert_eq!(r.result, None);
        assert_eq!(r.outcome, Outcome::Unknown);
        let Some(CaptureState::Started(c)) = &r.dep_capture else {
            panic!("{:?}", r.dep_capture);
        };
        assert!(!c.footer_present);
        assert_eq!(
            tr.health.warnings.len(),
            2,
            "one for the unknown outcome, one per capture problem: {:?}",
            tr.health.warnings
        );
        assert!(tr.health.warnings[0].contains("outcome is unknown"));
        assert!(tr.health.warnings[1].contains("no dependency-capture footer"));
        assert_eq!((tr.health.dropped, tr.health.unended), (0, 0));

        // a trace from before the record carried an outcome
        let p = write(
            "legacy",
            concat!(
                "[\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":0,"pid":1,"args":{"v":1,"run":"a"}},"#,
                "\n",
                r#"{"ph":"X","cat":"recipe","name":"x","ts":0,"dur":5,"args":{"run":"a"}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_end","ts":10,"pid":1,"args":{"v":1,"run":"a","exit":0}}"#,
                "\n]\n"
            ),
        );
        let tr = parse(&p).unwrap();
        assert_eq!(tr.runs[0].outcome, Outcome::Success);
        assert_eq!(tr.runs[0].result, Some(0));
        assert!(tr.runs[0].dep_capture.is_none());
        assert!(tr.health.warnings.is_empty(), "{:?}", tr.health.warnings);
    }

    #[test]
    fn duplicate_run_start_merges_and_partial_footers_warn_per_run() {
        // run "a" appears twice (duplicated header) and never ends; run
        // "b" is complete. One RunInfo each, and the footer warning
        // names the one torn run out of two.
        let (p, _scratch) = tmp_file(
            "dup-runs-trace.json",
            concat!(
                "[\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":1,"args":{"run":"a","ncpu":4}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":2,"args":{"run":"a"}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":3,"args":{"run":"b"}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_end","ts":9,"args":{"run":"b","exit":0}},"#,
                "\n",
            ),
        );
        let tr = parse(&p).unwrap();
        assert_eq!(tr.runs.len(), 2, "{:?}", tr.runs);
        assert_eq!(tr.runs[0].run, "a");
        assert_eq!(tr.runs[0].ncpu, Some(4), "first header's fields survive");
        assert!(!tr.runs[0].ended);
        assert!(tr.runs[1].ended);
        assert_eq!(tr.health.warnings.len(), 2, "{:?}", tr.health.warnings);
        assert_eq!(tr.runs[0].duplicate_records, 1);
        assert!(
            tr.health
                .warnings
                .iter()
                .any(|w| w.contains("the first was kept"))
        );
        assert!(
            tr.health.warnings[0].contains("1 of 2 runs have no run_end"),
            "{}",
            tr.health.warnings[0]
        );
    }

    #[test]
    fn re_session_is_optional_and_bound_to_the_first_run_header() {
        let (p, _scratch) = tmp_file(
            "re-session-trace.json",
            concat!(
                "[\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":1,"args":{"run":"a","re_session":"reSessionID-exact"}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":2,"args":{"run":"a","re_session":"wrong"}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":3,"args":{"run":"b"}}"#,
                "\n]\n",
            ),
        );
        let tr = parse(&p).unwrap();
        assert_eq!(tr.runs[0].re_session.as_deref(), Some("reSessionID-exact"));
        assert_eq!(tr.runs[1].re_session, None);
    }

    #[test]
    fn hostname_is_the_machine_and_host_stays_the_tool_tag() {
        // `host` has always been the trace format's build-tool tag (the
        // literal "buck2"); the machine the build ran on is `hostname`,
        // and it is absent from captures taken before it was recorded.
        let (p, _scratch) = tmp_file(
            "hostname-trace.json",
            concat!(
                "[\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":1,"args":{"run":"a","host":"buck2","hostname":"devvm31653"}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":2,"args":{"run":"b","host":"buck2"}},"#,
                "\n",
            ),
        );
        let tr = parse(&p).unwrap();
        assert_eq!(tr.runs[0].host.as_deref(), Some("buck2"));
        assert_eq!(tr.runs[0].hostname.as_deref(), Some("devvm31653"));
        assert_eq!(tr.runs[1].hostname, None, "older captures name no machine");
    }

    #[test]
    fn hostile_rows_are_counted_dropped_and_duplicate_footers_keep_the_first() {
        let (p, _scratch) = tmp_file(
            "hostile-trace.json",
            concat!(
                "[\n",
                r#"{"ph":"M","cat":"run","name":"run_start","ts":1,"args":{"run":"a"}},"#,
                "\n",
                // ts+dur overflows i64: corruption, not a measurement
                r#"{"ph":"X","name":"bad","ts":9223372036854775806,"dur":9,"pid":1,"tid":0},"#,
                "\n",
                // negative ts: same
                r#"{"ph":"X","name":"neg","ts":-5,"dur":9,"pid":1,"tid":0},"#,
                "\n",
                // valid-UTF-8 garbage: neither a record nor framing
                "ph\":\"X\"}\n",
                r#"{"ph":"X","name":"ok (run)","ts":100,"dur":10,"pid":1,"tid":0,"args":{"run":"a"}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_end","ts":200,"args":{"run":"a","exit":0}},"#,
                "\n",
                r#"{"ph":"M","cat":"run","name":"run_end","ts":300,"args":{"run":"a","exit":7}},"#,
                "\n",
                "]\n",
            ),
        );
        let tr = parse(&p).unwrap();
        assert_eq!(tr.acts.len(), 1, "only the sane row survives");
        assert!(
            tr.health
                .warnings
                .iter()
                .any(|w| w.contains("3 undecodable")),
            "all three hostile lines counted: {:?}",
            tr.health.warnings
        );
        assert_eq!(tr.runs.len(), 1);
        assert_eq!(tr.runs[0].result, Some(0), "first footer wins");
    }

    /// The path of a file called `tag` that holds `contents`, and what keeps it there.
    fn tmp_file(tag: &str, contents: &str) -> (String, tempfile::TempDir) {
        let (path, scratch) = crate::scratch_path(tag);
        std::fs::write(&path, contents).unwrap();
        (path.to_str().unwrap().to_owned(), scratch)
    }

    #[test]
    fn the_row_of_a_test_is_drawn_and_is_not_counted_as_an_action() {
        let row = |cat: &str, name: &str, ts: i64, dur: i64, args: &str| {
            format!(
                "{{\"ph\":\"X\",\"cat\":\"{cat}\",\"name\":\"{name}\",\"ts\":{ts},\
                 \"dur\":{dur},\"args\":{{{args}}}}}"
            )
        };
        // An action from 1,000 to 1,100 and a cache row before it. A test listing that the
        // action cache served starts first of all, and a test process that failed ends last.
        let text = [
            "[".to_owned(),
            row("recipe", "compile a", 1_000, 100, "\"kind\":\"local\"") + ",",
            row("cache", "a", 900, 10, "") + ",",
            row(
                "test",
                "a_test (test: 2 cases)",
                2_000,
                500,
                "\"kind\":\"local\",\"failed\":true,\"exit\":1",
            ) + ",",
            row(
                "test",
                "a_test (test listing)",
                500,
                200,
                "\"kind\":\"action_cache\",\"cache\":{\"kind\":\"action_cache\"}",
            ),
            "]\n".to_owned(),
        ]
        .join("\n");
        let (path, _scratch) = tmp_file("tests-trace.json", &text);
        let tr = parse(&path).expect("should parse a trace with rows of tests");
        assert_eq!(tr.acts.len(), 4);
        let of = |name: &str| {
            let at = tr.names.iter().position(|n| n == name).unwrap();
            tr.acts.iter().find(|act| act.name as usize == at).unwrap()
        };
        let (process, listing) = (of("a_test (test: 2 cases)"), of("a_test (test listing)"));
        assert_eq!(process.flags, F_NOT_RECIPE | F_TEST | F_FAILED);
        assert_eq!(listing.flags, F_NOT_RECIPE | F_TEST | F_CACHE_HIT);
        // a test has the class of the tests, whatever ran it and whatever it is called
        assert_eq!((process.color, listing.color), (CLASS_TEST, CLASS_TEST));
        assert_eq!(tr.class_count[CLASS_TEST as usize], 2);
        assert_eq!(of("compile a").flags, 0);
        assert_eq!(of("a").flags, F_NOT_RECIPE);

        // the tests are on the timeline: it starts with the listing and ends with the process
        assert_eq!((tr.t0_abs, tr.span), (500, 2_000));
        assert_eq!(
            (listing.ts, process.ts, of("compile a").ts),
            (0, 1_500, 500)
        );
        let bands: Vec<_> = tr
            .bands
            .iter()
            .map(|band| (band.gutter.as_str(), band.base, band.nrows))
            .collect();
        // the tests are in the lane of the action, before it and after it
        assert_eq!(bands, [("buck2", 0, 1), ("cache", 1, 1)]);
        assert_eq!(
            (listing.lane, process.lane, of("compile a").lane),
            (0, 0, 0)
        );

        // and they are not actions: not in the counts, the failures or the cache hits
        assert_eq!((tr.n_failed, tr.n_hits), (0, 0));
        let actions = tr.selected_summary(None);
        assert_eq!(
            (actions.actions, actions.failed, actions.cache_hits),
            (1, 0, 0)
        );
        assert_eq!((actions.lanes, actions.span_us), (1, 100));
    }

    #[test]
    fn the_row_of_a_step_of_the_command_is_drawn_and_is_not_counted_as_an_action() {
        let row = |cat: &str, name: &str, ts: i64, dur: i64| {
            format!(
                "{{\"ph\":\"X\",\"cat\":\"{cat}\",\"name\":\"{name}\",\"ts\":{ts},\
                 \"dur\":{dur},\"args\":{{}}}}"
            )
        };
        // A wait from 100 to 900, an action from 1,000 to 1,100 with a cache row before it, a
        // test from 1,200 to 1,300, and a file sent to a device from 2,000 to 2,500.
        let text = [
            "[".to_owned(),
            row("recipe", "compile a", 1_000, 100) + ",",
            row("cache", "a", 900, 10) + ",",
            row("test", "a_test (test)", 1_200, 100) + ",",
            row("command", "waited for another command", 100, 800) + ",",
            row("command", "install: send lib/liba.so", 2_000, 500),
            "]\n".to_owned(),
        ]
        .join("\n");
        let (path, _scratch) = tmp_file("steps-trace.json", &text);
        let tr = parse(&path).expect("should parse a trace with rows of the command's steps");
        let of = |name: &str| {
            let at = tr.names.iter().position(|n| n == name).unwrap();
            tr.acts.iter().find(|act| act.name as usize == at).unwrap()
        };
        let (wait, sent) = (
            of("waited for another command"),
            of("install: send lib/liba.so"),
        );
        assert_eq!(
            (wait.flags, sent.flags),
            (F_NOT_RECIPE | F_STEP, F_NOT_RECIPE | F_STEP)
        );
        // of the class of nothing else, whatever the name of the file that was sent
        assert_eq!((wait.color, sent.color), (CLASS_OTHER, CLASS_OTHER));
        assert!(!wait.is_bookkeeping() && !of("a_test (test)").is_bookkeeping());
        assert!(of("a").is_bookkeeping() && !of("compile a").is_bookkeeping());

        // the steps are on the timeline: it starts with the wait and ends with the send
        assert_eq!((tr.t0_abs, tr.span), (100, 2_400));
        assert_eq!((wait.ts, of("compile a").ts, sent.ts), (0, 900, 1_900));
        let bands: Vec<_> = tr
            .bands
            .iter()
            .map(|band| (band.gutter.as_str(), band.base, band.nrows))
            .collect();
        // the wait, the action, the test and the send are one after the other in one lane
        assert_eq!(bands, [("buck2", 0, 1), ("cache", 1, 1)]);
        assert_eq!((wait.lane, sent.lane, of("compile a").lane), (0, 0, 0));

        // and they are not actions
        let actions = tr.selected_summary(None);
        assert_eq!(
            (actions.actions, actions.lanes, actions.span_us),
            (1, 1, 100)
        );

        // a command that only waited has a timeline of its wait
        let text = format!(
            "[\n{}\n]\n",
            row("command", "waited for another command", 100, 800)
        );
        let (path, _scratch) = tmp_file("wait-trace.json", &text);
        let tr = parse(&path).expect("should parse a trace with one step and no action");
        assert_eq!((tr.acts.len(), tr.t0_abs, tr.span), (1, 100, 800));
        let bands: Vec<_> = tr
            .bands
            .iter()
            .map(|band| (band.gutter.as_str(), band.base, band.nrows))
            .collect();
        assert_eq!(bands, [("buck2", 0, 1)]);
    }

    #[test]
    fn an_empty_array_is_framing_and_not_a_line_that_is_dropped() {
        for text in ["[]\n", "[\n]\n"] {
            let (path, _scratch) = tmp_file("empty-array-trace.json", text);
            let tr = parse(&path).expect("should accept an empty trace array");
            assert!(tr.acts.is_empty());
            assert_eq!(tr.health.dropped, 0);
        }
    }

    #[test]
    fn cull_keeps_long_actions_that_begin_before_the_view() {
        let (path, _scratch) = tmp_file(
            "cull-overlap-trace.json",
            "[\n{\"ph\":\"X\",\"name\":\"A\",\"ts\":0,\"dur\":1000},\n\
             {\"ph\":\"X\",\"name\":\"B\",\"ts\":10,\"dur\":1}\n]\n",
        );
        let tr = parse(&path).expect("should parse overlapping action fixture");
        assert_eq!(tr.lanes.len(), 2);
        let mut seen = Vec::new();
        cull(&tr, 500.0, 1.0, 0, tr.lanes.len(), 1000.0, |i, _, _, _| {
            seen.push(i)
        });
        assert_eq!(seen, [tr.lanes[0].start as usize]);
        assert_eq!(tr.names[tr.acts[seen[0]].name as usize], "A");
    }

    #[test]
    fn run_selection_id_then_ordinal_then_refusal() {
        let mk = |id: &str| RunInfo {
            run: id.to_owned(),
            ..Default::default()
        };
        let runs = vec![mk("111e8400-uuid-a"), mk("222e8400-uuid-b")];
        // single run: no selector needed
        assert_eq!(select_run(&runs[..1], None).unwrap(), 0);
        // several runs: refuse without a selector, listing candidates
        let err = format!("{:#}", select_run(&runs, None).unwrap_err());
        assert!(
            err.contains("2 runs") && err.contains("222e8400-uuid-b"),
            "{err}"
        );
        // exact id match
        assert_eq!(select_run(&runs, Some("222e8400-uuid-b")).unwrap(), 1);
        // 1-based ordinal
        assert_eq!(select_run(&runs, Some("2")).unwrap(), 1);
        // id match beats ordinal when a run is literally named "2"
        let tricky = vec![mk("a"), mk("2"), mk("b")];
        assert_eq!(select_run(&tricky, Some("2")).unwrap(), 1);
        // nonsense selector refused with the candidate list
        let err = format!("{:#}", select_run(&runs, Some("nope")).unwrap_err());
        assert!(err.contains("1..=2"), "{err}");
    }

    #[test]
    fn classify_buck_names() {
        assert_eq!(classify("z (cxx_link)", Some("action_cache")), 6);
        assert_eq!(
            classify("z (cxx_link)", Some("remote_served_from_cache")),
            6,
            "RE serving its own cache is a cache hit"
        );
        assert_eq!(classify("z (cxx_link)", Some("local")), 2);
        assert_eq!(classify("w (genrule)", Some("local")), 3);
        assert_eq!(classify("y.o (cxx_compile)", Some("remote")), 0);
        // suffix rules look at the LAST space-separated token
        assert_eq!(classify("libx.a", None), 1);
        assert_eq!(classify("out/run.sh", None), 4);
        assert_eq!(classify("y (rustc emit)", Some("local")), 5);
    }

    #[test]
    fn field_repair_keeps_run_counts_and_marks_invalid_re_counters() {
        let text = r#"{"ph":"M","name":"run_end","args":{"failed":3,"maxrss":"bad","re":{"invalid_counter_fields":null,"iu_sem_wait_us":"bad","iu_cas_call_us":12}}}"#;
        let fixed = repair_optional_args(text).unwrap();
        assert_eq!(fixed.rejected_fields(), 3);
        assert_eq!(fixed.unmarked_rejections, 2);
        let value: serde_json::Value = serde_json::from_str(&fixed.row).unwrap();
        assert_eq!(value["args"]["failed"], 3);
        assert_eq!(value["args"]["re"]["iu_cas_call_us"], 12);
        assert_eq!(
            value["args"]["re"]["invalid_counter_fields"],
            serde_json::json!(["iu_sem_wait_us"])
        );
        assert!(value["args"]["re"].get("iu_sem_wait_us").is_none());
    }
}
