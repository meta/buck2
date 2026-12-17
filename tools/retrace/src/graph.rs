/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The dependency graph of a build: one header, then one row per action (its
//! name and the names of what it depends on) plus one zero-weight join
//! row per referenced transitive-set projection or explicitly recorded
//! available/reused artifact structure. Structural rows are not
//! executions and carry their producer-reported `structure_reuse_kind`.
//!
//! The rows of a build come from what converts its event log, as numbers
//! (`UnwrittenRows`), or the graph comes whole from the tables that a
//! conversion file keeps (`Graph::of_saved`). The fixtures of the tests are
//! graphs as text: newline-delimited JSON, a header line and then a row a
//! line (`{"t": name, "d": [dep names]}`, with `"j":1` for a join).
//! [`load_graph`] reads that text, for tests.
//!
//! Storage model: target names map to dense IDs (`targets` + `index`).
//! Scan-order rows are temporary construction data for `pred_off`/`preds`;
//! repeated target rows concatenate in file order. Production drops the raw
//! rows before cycle analysis and does not build a transpose. Tests retain
//! both representations for independent structural checks.
//!
//! Row grammar of the text: a row is a JSON object. A line that is not JSON is a
//! dropped line, and dropped lines are told apart by position: those
//! followed by an accepted line are `dropped_interior`, the rest are
//! the torn tail of a killed build. A line that is JSON but whose `t`
//! is not a string, or whose `d`/`o` is not an array of strings, is a
//! `bad_row`; a rejected line leaves no name behind. The row keys are
//! read per occurrence in the order the line has them, and only until a
//! `graph` or `graph_end` key has been seen.
//!
//! Refusals (docs/contract.md): an unsupported encoding/scope (`enc:2` is
//! full, `enc:3` is current-action ancestry), a second header (appended captures),
//! no header at all, undefined references in a file with no torn tail
//! — the importer emits definitions for everything it references, so a
//! dangling reference with no torn tail is corruption, while a torn
//! tail degrades to counted dangling refs instead — and a dependency
//! cycle: deleting rows from a real build graph cannot create one, so a
//! cycle means the graph is corrupt or two different actions share one
//! name. `GraphLoadOpts::repair_cycles` loads a cyclic graph anyway;
//! the walks in `dag.rs` then drop and count each edge that closes a
//! cycle, and every consumer must report the result as partial with no
//! bound.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Context as _;
use fxhash::FxHashMap;

use crate::types::CaptureScope;
use crate::types::CaptureState;
use crate::types::RunInfo;
use crate::types::Trace;

/// Header `coverage` block: the importer's own accounting, kept so
/// analyses can reconcile what the loader saw against what the writer
/// declared (denominators come from the input's declarations).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coverage {
    pub nodes: Option<i64>,
    pub edges: Option<i64>,
    pub dangling_deps: Option<i64>,
    pub dangling_tsets: Option<i64>,
    /// Executed action rows and all zero-action-work join rows, separately.
    pub action_rows: Option<i64>,
    pub join_rows: Option<i64>,
    /// Subset of join_rows representing explicit artifact structure.
    pub structural_rows: Option<i64>,
    pub canonical_aliases: Option<i64>,
    /// the dependency capture's state as the writer saw it; the same
    /// object the trace's `run_end` carries
    pub dep_capture: Option<CaptureState>,
}

/// The one graph header.
#[derive(Debug, Clone, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct GraphMeta {
    pub dir: String,
    pub goals: Vec<String>,
    pub run: Option<String>,
    pub enc: Option<i64>,
    pub kind: String,
    pub note: Option<String>,
    pub coverage: Option<Coverage>,
    /// stamp of the capture this graph was written from; the trace it
    /// sits beside must carry the same one
    pub capture: Option<String>,
}

/// Whether a trace run and a graph belong together: a graph that names
/// a different build, a different capture of the same build (a torn
/// copy against the whole log, or an earlier ingest), or only one of
/// the two carrying a capture stamp, is refused as a pair. Two
/// unstamped files, written before the stamp existed, still pair.
pub fn check_pair(run: &RunInfo, g: &GraphMeta) -> anyhow::Result<()> {
    if let Some(gr) = g.run.as_deref().filter(|r| !r.is_empty()) {
        if !run.run.is_empty() && gr != run.run {
            anyhow::bail!(
                "the graph is for build {gr}, the trace run is {}; pass --run={gr}",
                run.run
            );
        }
    }
    match (run.capture.as_deref(), g.capture.as_deref()) {
        (Some(a), Some(b)) if a != b => anyhow::bail!(
            "the graph beside this trace was written from a different capture of the same \
             build (trace {a}, graph {b}); re-run `retrace ingest` to rewrite the pair"
        ),
        (Some(_), None) | (None, Some(_)) => anyhow::bail!(
            "the trace and the graph beside it were written by different ingests (only one \
             carries a capture stamp); re-run `retrace ingest` to rewrite the pair"
        ),
        _ => Ok(()),
    }
}

/// The admission gate for every graph consumer, before stitching. The
/// single action-only run of an old trace is just as authoritative as a
/// run header. Callers decide whether a rejected *discovered* sidecar
/// should be ignored with a warning or an explicit input should fail.
pub fn check_trace_pair(tr: &Trace, run: Option<&str>, g: &GraphMeta) -> anyhow::Result<()> {
    let run_id = crate::parse::select_trace_run(tr, run)?;
    if let Some(info) = run_id
        .as_deref()
        .and_then(|id| tr.runs.iter().find(|r| r.run == id))
    {
        return check_pair(info, g);
    }
    check_pair(
        &RunInfo {
            run: run_id.unwrap_or_default(),
            ..Default::default()
        },
        g,
    )
}

/// Rows in file order: row `i` declares target `t[i]` with deps
/// `deps[off[i]..off[i + 1]]`.
#[derive(Debug, Default)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct Rows {
    pub t: Vec<u32>,
    pub off: Vec<u32>,
    pub deps: Vec<u32>,
    /// row carried `"j":1` — a zero-weight tset join node, not an
    /// action-producing target
    pub j: Vec<bool>,
}

impl Rows {
    pub fn len(&self) -> usize {
        self.t.len()
    }
    pub fn is_empty(&self) -> bool {
        self.t.is_empty()
    }
}

/// Target names to their IDs.
#[derive(Default, PartialEq, Eq)]
pub struct NameIndex {
    ids: FxHashMap<Arc<str>, u32>,
}

impl NameIndex {
    pub fn get(&self, name: &str) -> Option<u32> {
        self.ids.get(name).copied()
    }

    fn insert(&mut self, name: Arc<str>, id: u32) {
        self.ids.insert(name, id);
    }

    fn remove(&mut self, name: &str) {
        self.ids.remove(name);
    }

    /// Gives every name the ID `renumbered` has for its present one, and forgets the names it
    /// has none for.
    fn renumber(&mut self, renumbered: impl Fn(u32) -> Option<u32>) {
        self.ids.retain(|_, id| match renumbered(*id) {
            Some(renumbered) => {
                *id = renumbered;
                true
            }
            None => false,
        });
    }

    /// Every name with its ID, in the order of the names.
    fn sorted(&self) -> Vec<(&str, u32)> {
        let mut names: Vec<(&str, u32)> =
            self.ids.iter().map(|(name, id)| (&**name, *id)).collect();
        names.sort_unstable();
        names
    }

    /// The name as the index holds it, with its ID.
    #[cfg(test)]
    fn held(&self, name: &str) -> Option<(&Arc<str>, u32)> {
        self.ids.get_key_value(name).map(|(name, id)| (name, *id))
    }
}

/// The names in their own order: the order the map holds them in differs from one load to
/// the next.
impl std::fmt::Debug for NameIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.sorted()).finish()
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq, Eq))]
pub struct Graph {
    pub path: String,
    /// interned target names (row targets AND dep references)
    pub targets: Vec<Arc<str>>,
    /// name -> target id
    pub index: NameIndex,
    /// target i appeared as some row's `"t"`; a dep reference alone
    /// does not set this
    pub is_key: Vec<bool>,
    /// target i's defining row carried `"j":1`: a zero-weight join node.
    /// Joins are transparent to reachability and contribute no work;
    /// analyses must never count them as actions nor collapse them.
    pub is_join: Vec<bool>,
    /// CSR: `preds[pred_off[i]..pred_off[i + 1]]` = dep target ids of target
    /// i, in declared file order (repeated `t` rows concatenate)
    pub pred_off: Vec<u32>,
    pub preds: Vec<u32>,
    /// Test oracle only; the stitched DAG owns the production successor index.
    #[cfg(test)]
    pub succ_off: Vec<u32>,
    #[cfg(test)]
    pub succs: Vec<u32>,
    pub n_edges: usize,
    pub n_rows: usize,
    #[cfg(test)]
    pub rows: Rows,
    pub meta: GraphMeta,
    /// lines that are not JSON, over the whole file
    pub dropped_lines: u64,
    /// of `dropped_lines`, those followed by an accepted line; the rest
    /// are the torn tail, and only a torn tail relaxes the
    /// undefined-reference refusal
    pub dropped_interior: u64,
    /// row lines that are JSON but of the wrong shape: no `"t"` string,
    /// or a `"d"`/`"o"` that is not an array of strings
    pub bad_rows: u64,
    /// distinct `tset:` names referenced but never defined by a row
    pub undefined_joins: u64,
    /// distinct non-tset names referenced but never a row target
    pub undefined_deps: u64,
    /// a few undefined names, for messages
    pub undefined_samples: Vec<String>,
    /// targets on a dependency cycle (a strongly connected component of
    /// more than one target, or a self-dependency); non-zero only under
    /// `GraphLoadOpts::repair_cycles`, the loader refuses otherwise
    pub targets_in_cycles: u64,
    /// a few `consumer -> dependency` edges inside cycles, for messages
    pub cycle_samples: Vec<String>,
    pub load_ms: u128,
}

impl Graph {
    pub fn id(&self, name: &str) -> Option<u32> {
        self.index.get(name)
    }

    pub fn n_targets(&self) -> usize {
        self.targets.len()
    }

    /// Declared deps of target `t`.
    pub fn merged_deps(&self, t: u32) -> &[u32] {
        match self.pred_off.get(t as usize + 1) {
            Some(&e) => &self.preds[self.pred_off[t as usize] as usize..e as usize],
            None => &[],
        }
    }

    #[cfg(test)]
    pub fn merged_succs(&self, t: u32) -> &[u32] {
        match self.succ_off.get(t as usize + 1) {
            Some(&e) => &self.succs[self.succ_off[t as usize] as usize..e as usize],
            None => &[],
        }
    }

    /// `t` has a defining row.
    pub fn merged_has(&self, t: u32) -> bool {
        self.is_key.get(t as usize).copied().unwrap_or(false)
    }

    /// This graph, unless it has a cycle and `repair_cycles` does not ask for it all the
    /// same: see [`GraphLoadOpts::repair_cycles`].
    pub(crate) fn cycles_allowed(self, repair_cycles: bool) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.targets_in_cycles == 0 || repair_cycles,
            "{}: {} target(s) lie on a dependency cycle; a build graph is never cyclic, so the \
             graph is corrupt or two different actions share one name (first: {}); rerun with \
             --json, --stats or --summary plus --repair-cycles to analyse anyway with the cycle \
             edges dropped and every result marked partial; the viewer window cannot repair \
             cycles",
            self.path,
            self.targets_in_cycles,
            self.cycle_samples.join(", ")
        );
        Ok(self)
    }
}

/// What a conversion file keeps of a [`Graph`] besides its header line and its two tables of
/// dependencies: the names in the order of their IDs, which of them a row defined and which
/// are joins, how many rows there were, the six counts of what was wrong with the rows
/// (dropped lines, those inside the file, bad rows, undefined joins, undefined dependencies,
/// targets in cycles) and the samples of undefined names and of cycles.
pub(crate) type SavedGraph = (
    Vec<Arc<str>>,
    Vec<bool>,
    Vec<bool>,
    usize,
    [u64; 6],
    Vec<String>,
    Vec<String>,
);

impl Graph {
    /// This graph as a conversion file keeps it, less `pred_off` and `preds`.
    pub(crate) fn saved(&self) -> impl bincode::Encode + '_ {
        (
            &self.targets,
            &self.is_key,
            &self.is_join,
            self.n_rows,
            [
                self.dropped_lines,
                self.dropped_interior,
                self.bad_rows,
                self.undefined_joins,
                self.undefined_deps,
                self.targets_in_cycles,
            ],
            &self.undefined_samples,
            &self.cycle_samples,
        )
    }

    /// The graph that was kept as `saved` with its two tables of dependencies. `header` is
    /// the header line its rows came with, read here as the loader reads it, and `path`
    /// stands where the path of a graph file would. The index of the names is made again.
    /// A graph with cycles is given as it is: whether to refuse it is the caller's to say.
    ///
    /// In a test build the graph has no rows in file order and no table of successors:
    /// they are not kept.
    pub(crate) fn of_saved(
        path: &str,
        header: &[u8],
        saved: SavedGraph,
        (pred_off, preds): (Vec<u32>, Vec<u32>),
        started: Instant,
    ) -> anyhow::Result<Graph> {
        let mut meta = None;
        parse_graph_header(path, header, &mut meta)?;
        let meta = meta.with_context(|| format!("{path}: the graph's header is not one"))?;
        let (targets, is_key, is_join, n_rows, counts, undefined_samples, cycle_samples) = saved;
        let [
            dropped_lines,
            dropped_interior,
            bad_rows,
            undefined_joins,
            undefined_deps,
            targets_in_cycles,
        ] = counts;
        let mut index = NameIndex::default();
        index.ids.reserve(targets.len());
        for (id, name) in targets.iter().enumerate() {
            index.insert(name.clone(), id as u32);
        }
        Ok(Graph {
            path: path.to_owned(),
            targets,
            index,
            is_key,
            is_join,
            pred_off,
            n_edges: preds.len(),
            preds,
            #[cfg(test)]
            succ_off: Vec::new(),
            #[cfg(test)]
            succs: Vec::new(),
            n_rows,
            #[cfg(test)]
            rows: Rows::default(),
            meta,
            dropped_lines,
            dropped_interior,
            bad_rows,
            undefined_joins,
            undefined_deps,
            undefined_samples,
            targets_in_cycles,
            cycle_samples,
            load_ms: started.elapsed().as_millis(),
        })
    }
}

/// Test support: the graph JSON that goes with the trace JSON at `trace_path`, by their
/// names, as the fixtures of `testdata/` are named. The basename must contain the literal
/// "trace"; EVERY occurrence is replaced by "graph". Returns the path only when that file
/// exists; a second probe swaps the extension to `.jsonl`, the suffix of the checked-in
/// fixtures. Nothing that the program opens is found this way.
pub fn sibling_graph_path(trace_path: &str) -> Option<String> {
    let p = std::path::Path::new(trace_path);
    let name = p.file_name()?.to_str()?;
    if !name.contains("trace") {
        return None;
    }
    let cand = p.with_file_name(name.replace("trace", "graph"));
    if cand.exists() {
        return Some(cand.to_string_lossy().into_owned());
    }
    let jsonl = cand.with_extension("jsonl");
    if jsonl.exists() {
        return Some(jsonl.to_string_lossy().into_owned());
    }
    None
}

// ---------------------------------------------------------------- reading a graph JSON

/// The keys of a JSON object with their values, in the order its text has them. The names of
/// a row are numbered in that order; a `serde_json::Value` of the whole line would give its
/// keys in their own order instead.
struct InOrder(Vec<(String, serde_json::Value)>);

impl<'de> serde::Deserialize<'de> for InOrder {
    fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Pairs;

        impl<'de> serde::de::Visitor<'de> for Pairs {
            type Value = InOrder;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<InOrder, A::Error> {
                let mut pairs = Vec::new();
                while let Some(pair) = map.next_entry()? {
                    pairs.push(pair);
                }
                Ok(InOrder(pairs))
            }
        }

        from.deserialize_map(Pairs)
    }
}

/// What a line of a graph JSON is.
enum Rec {
    Header,
    /// A footer, or a record of a kind that is not read.
    Unknown,
    /// A row: its target, where it names one, its dependencies (those of `d`, then those of
    /// `o`), and whether it is a join.
    Row(Option<u32>, Vec<u32>, bool),
}

/// Why a line was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowErr {
    /// not a JSON object
    Malformed,
    /// a key that is read has the wrong shape: `t` is not a string, or `d` or `o` is not
    /// an array of strings
    Shape,
}

struct Interner {
    targets: Vec<Arc<str>>,
    index: NameIndex,
}

impl Interner {
    fn new() -> Self {
        Self {
            targets: Vec::new(),
            index: NameIndex::default(),
        }
    }

    #[inline]
    fn get_or(&mut self, s: &str) -> u32 {
        if let Some(i) = self.index.get(s) {
            return i;
        }
        let i = self.targets.len() as u32;
        let s: Arc<str> = Arc::from(s);
        self.targets.push(s.clone());
        self.index.insert(s, i);
        i
    }

    fn mark(&self) -> usize {
        self.targets.len()
    }

    /// Forgets every name interned since `mark`, so a rejected row
    /// leaves nothing `Graph::id` could resolve.
    fn rollback(&mut self, mark: usize) {
        for name in self.targets.drain(mark..) {
            self.index.remove(&name);
        }
    }
}

/// Reads `line`, one line of a graph JSON, and numbers the names of its `t`, `d` and `o` in
/// the order the line has them. A header or footer key wins over the row keys that follow
/// it, and of a key that is written twice the last one counts: the names of what does not
/// count are numbered all the same. So are those of a line that is rejected for its shape,
/// which the caller forgets ([`Interner::rollback`]).
fn read_line(line: &[u8], it: &mut Interner) -> Result<Rec, RowErr> {
    use serde_json::Value;

    let InOrder(pairs) = serde_json::from_slice(line).map_err(|_| RowErr::Malformed)?;
    let (mut header, mut footer, mut shape, mut row) = (false, false, false, false);
    let (mut target, mut join) = (None, false);
    let (mut deps, mut others) = (Vec::new(), Vec::new());
    for (key, value) in pairs {
        match key.as_str() {
            "graph" => header = true,
            // the completeness footer of an early writer; none is written now
            "graph_end" => footer = true,
            _ if header || footer => {}
            "t" => match value {
                Value::String(name) => {
                    target = Some(it.get_or(&name));
                    row = true;
                }
                _ => shape = true,
            },
            // the writer emits `"j":1`; any other JSON value is a valid row that is not a join
            "j" => join = value.as_u64() == Some(1) || value.as_bool() == Some(true),
            "d" | "o" => {
                let into = if key == "d" { &mut deps } else { &mut others };
                into.clear();
                row = true;
                let Value::Array(names) = value else {
                    shape = true;
                    continue;
                };
                for name in names {
                    let Value::String(name) = name else {
                        shape = true;
                        into.clear();
                        break;
                    };
                    into.push(it.get_or(&name));
                }
            }
            _ => {}
        }
    }
    if header {
        Ok(Rec::Header)
    } else if footer {
        Ok(Rec::Unknown)
    } else if shape {
        Err(RowErr::Shape)
    } else if row {
        deps.extend(others);
        Ok(Rec::Row(target, deps, join))
    } else {
        Ok(Rec::Unknown)
    }
}

/// Targets on a dependency cycle, found once at load by an iterative
/// Tarjan pass over the CSR: a target in a strongly connected component
/// of more than one target, or one that depends on itself. Samples are
/// edges with both ends in the same component. One O(V+E) sweep, the
/// same shape as the transpose.
fn find_cycles<F: Fn() -> anyhow::Result<()>>(
    pred_off: &[u32],
    preds: &[u32],
    names: &[Arc<str>],
    check: &F,
) -> anyhow::Result<(u64, Vec<String>)> {
    let nt = pred_off.len().saturating_sub(1);
    const NONE: u32 = u32::MAX;
    let mut index = vec![NONE; nt];
    let mut low = vec![0u32; nt];
    let mut on_stack = vec![false; nt];
    let mut comp = vec![NONE; nt];
    let mut comp_size: Vec<u32> = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    // (target, next edge position)
    let mut work: Vec<(u32, u32)> = Vec::new();
    let mut next_index = 0u32;
    let mut visits = 0usize;
    for root in 0..nt {
        if root & 4095 == 0 {
            check()?;
        }
        if index[root] != NONE {
            continue;
        }
        index[root] = next_index;
        low[root] = next_index;
        next_index += 1;
        stack.push(root as u32);
        on_stack[root] = true;
        work.push((root as u32, pred_off[root]));
        while let Some(&(v, pos)) = work.last() {
            visits = visits.wrapping_add(1);
            if visits & 4095 == 0 {
                check()?;
            }
            let vi = v as usize;
            if pos < pred_off[vi + 1] {
                work.last_mut().expect("just peeked").1 = pos + 1;
                let w = preds[pos as usize] as usize;
                if index[w] == NONE {
                    index[w] = next_index;
                    low[w] = next_index;
                    next_index += 1;
                    stack.push(w as u32);
                    on_stack[w] = true;
                    work.push((w as u32, pred_off[w]));
                } else if on_stack[w] {
                    low[vi] = low[vi].min(index[w]);
                }
                continue;
            }
            if low[vi] == index[vi] {
                let id = comp_size.len() as u32;
                let mut size = 0u32;
                loop {
                    let w = stack.pop().expect("v is on the stack") as usize;
                    on_stack[w] = false;
                    comp[w] = id;
                    size += 1;
                    if w == vi {
                        break;
                    }
                }
                comp_size.push(size);
            }
            work.pop();
            if let Some(&(u, _)) = work.last() {
                let ui = u as usize;
                low[ui] = low[ui].min(low[vi]);
            }
        }
    }
    let mut n = 0u64;
    let mut samples = Vec::new();
    for t in 0..nt {
        if t & 4095 == 0 {
            check()?;
        }
        let c = comp[t];
        let deps = &preds[pred_off[t] as usize..pred_off[t + 1] as usize];
        let in_cycle = comp_size[c as usize] > 1 || deps.contains(&(t as u32));
        if !in_cycle {
            continue;
        }
        n += 1;
        if samples.len() < 5
            && let Some(&d) = deps.iter().find(|&&d| comp[d as usize] == c)
        {
            samples.push(format!("{} -> {}", names[t], names[d as usize]));
        }
    }
    Ok((n, samples))
}

// ------------------------------------------------------------------ loader

struct GraphRows {
    it: Interner,
    rows: Rows,
    meta: Option<GraphMeta>,
    dropped_interior: u64,
    pending_drops: u64,
    bad_rows: u64,
}

impl GraphRows {
    fn new() -> Self {
        let mut rows = Rows::default();
        rows.off.push(0);
        Self {
            it: Interner::new(),
            rows,
            meta: None,
            dropped_interior: 0,
            pending_drops: 0,
            bad_rows: 0,
        }
    }
}

fn parse_graph_header(path: &str, b: &[u8], meta: &mut Option<GraphMeta>) -> anyhow::Result<bool> {
    if meta.is_some() {
        anyhow::bail!(
            "{path}: a second graph header appeared — appended graph captures are \
             not supported; convert each build to its own graph file"
        );
    }
    let v: serde_json::Value = match serde_json::from_slice(b) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };
    let Some(g) = v.get("graph") else {
        return Ok(true);
    };
    let note = g.get("note").and_then(|x| x.as_str()).map(|x| x.to_owned());
    let kind_s = match g.get("kind").and_then(|x| x.as_str()) {
        Some(k) if !k.is_empty() => k.to_owned(),
        _ => {
            if note.as_deref().unwrap_or("").starts_with("cp-chain-only") {
                "cp_chain".to_owned()
            } else {
                "full".to_owned()
            }
        }
    };
    let enc = g.get("enc").and_then(|x| x.as_i64());
    if kind_s == "cp_chain" {
        anyhow::bail!(
            "{path}: this is a critical-path-chain export, not the real dependency \
             graph — capture with --log-action-graph and re-convert"
        );
    }
    let activity_scope = kind_s == "current_action_ancestors";
    let required_encoding = if activity_scope { 3 } else { 2 };
    if enc != Some(required_encoding) {
        anyhow::bail!(
            "{path}: header carries enc {} where {required_encoding} is required — a flattened or \
             pre-RFC export; analyzing it as the real graph would produce confident \
             nonsense, re-convert with a current trace-buck.py",
            enc.map(|e| e.to_string())
                .unwrap_or_else(|| "<absent>".into())
        );
    }
    let cov = g.get("coverage").map(|c| Coverage {
        nodes: c.get("nodes").and_then(|x| x.as_i64()),
        edges: c.get("edges").and_then(|x| x.as_i64()),
        dangling_deps: c.get("dangling_deps").and_then(|x| x.as_i64()),
        dangling_tsets: c.get("dangling_tsets").and_then(|x| x.as_i64()),
        action_rows: c.get("action_rows").and_then(|x| x.as_i64()),
        join_rows: c.get("join_rows").and_then(|x| x.as_i64()),
        structural_rows: c.get("structural_rows").and_then(|x| x.as_i64()),
        canonical_aliases: c.get("canonical_aliases").and_then(|x| x.as_i64()),
        dep_capture: c.get("dep_capture").and_then(CaptureState::from_json),
    });
    let scope = cov
        .as_ref()
        .and_then(|c| c.dep_capture.as_ref())
        .and_then(CaptureState::scope);
    if scope == Some(CaptureScope::Unknown)
        || activity_scope != (scope == Some(CaptureScope::CurrentActionAncestors))
    {
        anyhow::bail!(
            "{path}: graph encoding/kind contradicts or omits its capture scope; \
             re-run `retrace ingest` with a reader supporting this capture"
        );
    }
    *meta = Some(GraphMeta {
        dir: g
            .get("dir")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned(),
        goals: g
            .get("goals")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .map(|x| match x {
                        serde_json::Value::String(s) => s.clone(),
                        o => o.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        run: g.get("run").and_then(|x| x.as_str()).map(|x| x.to_owned()),
        enc,
        kind: kind_s,
        note,
        coverage: cov,
        capture: g
            .get("capture")
            .and_then(|x| x.as_str())
            .map(|x| x.to_owned()),
    });
    Ok(true)
}

/// Where a row's dependencies end among all those read so far, as the row table keeps it.
fn end_of_row(path: &str, dependencies: usize) -> anyhow::Result<u32> {
    u32::try_from(dependencies).map_err(|_| {
        anyhow::anyhow!(
            "{path}: more than {} dependency edges — the CSR uses u32 offsets; \
             this is far past any real build and almost certainly a corrupt file",
            u32::MAX
        )
    })
}

/// The rows of a graph that is in no file, handed over by what would have written them.
///
/// It holds what a scan of the written file would have read: the header line as text, and
/// the rows with their names numbered in the order the file would have shown them. The
/// graph is then made by the second half of the loader, as for a file.
pub(crate) struct UnwrittenRows {
    path: String,
    header: Vec<u8>,
    scanned: GraphRows,
    /// The loader's number for each of the writer's numbers that a row has shown.
    numbers: Vec<u32>,
    started: Instant,
}

impl UnwrittenRows {
    const NOT_SHOWN: u32 = u32::MAX;

    /// `path` stands where the path of the file would. `header` is the header line the
    /// file would start with. The writer's numbers for its names are all below `names`,
    /// and it has `rows` rows to give that hold `edges` dependencies between them.
    pub(crate) fn new(
        path: &str,
        header: Vec<u8>,
        names: usize,
        (rows, edges): (usize, usize),
    ) -> Self {
        let mut scanned = GraphRows::new();
        scanned.rows.t.reserve_exact(rows);
        scanned.rows.j.reserve_exact(rows);
        scanned.rows.off.reserve_exact(rows);
        scanned.rows.deps.reserve_exact(edges);
        Self {
            path: path.to_owned(),
            header,
            scanned,
            numbers: vec![Self::NOT_SHOWN; names],
            started: Instant::now(),
        }
    }

    fn number<'a>(&mut self, theirs: u32, name: &impl Fn(u32) -> &'a str) -> anyhow::Result<u32> {
        let number = self
            .numbers
            .get_mut(theirs as usize)
            .with_context(|| format!("{}: a row names a target that has no name", self.path))?;
        if *number == Self::NOT_SHOWN {
            // By name, as a scan of the file does: two of the writer's numbers that have
            // one name are one target.
            *number = self.scanned.it.get_or(name(theirs));
        }
        Ok(*number)
    }

    /// The row that follows those given so far: `target` depends on `dependencies`, in
    /// that order, and is a join where `join` says so. `name` gives the name of one of the
    /// writer's numbers.
    pub(crate) fn row<'a>(
        &mut self,
        target: u32,
        dependencies: &[u32],
        join: bool,
        name: &impl Fn(u32) -> &'a str,
    ) -> anyhow::Result<()> {
        // A row is written as `{"d":[...],"t":"..."}`, its dependencies before its target,
        // and the names are numbered in the order the file shows them.
        for &dependency in dependencies {
            let number = self.number(dependency, name)?;
            self.scanned.rows.deps.push(number);
        }
        let target = self.number(target, name)?;
        self.scanned.rows.t.push(target);
        self.scanned.rows.j.push(join);
        let end = end_of_row(&self.path, self.scanned.rows.deps.len())?;
        self.scanned.rows.off.push(end);
        Ok(())
    }

    /// The header line that the rows came with.
    pub(crate) fn header(&self) -> &[u8] {
        &self.header
    }

    /// The graph, or why the rows do not make one: what loading the written file would
    /// have given. `check` is asked now and then whether to go on.
    pub(crate) fn into_graph<F: Fn() -> anyhow::Result<()>>(
        mut self,
        opts: GraphLoadOpts,
        check: &F,
    ) -> anyhow::Result<Graph> {
        drop(self.numbers);
        let is_header = parse_graph_header(&self.path, &self.header, &mut self.scanned.meta)?;
        anyhow::ensure!(is_header, "{}: the graph's header is not JSON", self.path);
        graph_from_rows(&self.path, self.scanned, opts, check, self.started)
    }
}

/// Test support: the dependency graph of the graph JSON at `path`, read whole and on this
/// thread. The fixtures of `testdata/` are such files, and so are the graphs that tests
/// write for themselves. Nothing that the program opens is read here: the graph of a build
/// comes from its event log (`UnwrittenRows`) or from its conversion file
/// (`Graph::of_saved`).
pub fn load_graph(path: &str) -> anyhow::Result<Graph> {
    load_graph_opts(path, &GraphLoadOpts::default())
}

/// How a graph is made of its rows.
#[derive(Debug, Clone, Copy, Default)]
pub struct GraphLoadOpts {
    /// load a cyclic graph instead of refusing it; the walks then drop
    /// and count the edges that close a cycle, and every result built
    /// on the graph must be reported as partial with no bound
    pub repair_cycles: bool,
}

/// Test support: [`load_graph`], with a cycle refused or repaired as `opts` say.
pub fn load_graph_opts(path: &str, opts: &GraphLoadOpts) -> anyhow::Result<Graph> {
    let started = Instant::now();
    let text = std::fs::read(path).with_context(|| path.to_owned())?;
    let mut read = GraphRows::new();
    let lines = text.split(|byte| *byte == b'\n').map(<[u8]>::trim_ascii);
    for line in lines.filter(|line| !line.is_empty()) {
        let mark = read.it.mark();
        let line_read = read_line(line, &mut read.it);
        if line_read.as_ref().err() == Some(&RowErr::Malformed) {
            read.pending_drops += 1;
            continue;
        }
        // A line that is not JSON is inside the file once a line after it is JSON; what is
        // still pending at the end is the torn tail.
        read.dropped_interior += std::mem::take(&mut read.pending_drops);
        match line_read {
            Err(_) => {
                read.it.rollback(mark);
                read.bad_rows += 1;
            }
            Ok(Rec::Header) => {
                parse_graph_header(path, line, &mut read.meta)?;
            }
            Ok(Rec::Unknown) => {}
            // a row with no header above it means the head of the file is gone; the
            // refusal of a file with no header says so
            Ok(Rec::Row(..)) if read.meta.is_none() => read.pending_drops += 1,
            Ok(Rec::Row(None, ..)) => read.bad_rows += 1,
            Ok(Rec::Row(Some(target), deps, join)) => {
                read.rows.t.push(target);
                read.rows.j.push(join);
                read.rows.deps.extend(deps);
                read.rows.off.push(end_of_row(path, read.rows.deps.len())?);
            }
        }
    }
    graph_from_rows(path, read, *opts, &|| Ok(()), started)
}

/// The graph of the rows that were read. This is the second half of loading a graph, whatever
/// its rows were read from: it says which names are defined and which are only referred to,
/// refuses what the contract refuses, and lays the dependencies out target by target.
///
/// `t_start` is when the load began.
fn graph_from_rows<F: Fn() -> anyhow::Result<()>>(
    path: &str,
    scanned: GraphRows,
    opts: GraphLoadOpts,
    check: &F,
    t_start: Instant,
) -> anyhow::Result<Graph> {
    let GraphRows {
        mut it,
        mut rows,
        meta,
        dropped_interior,
        pending_drops,
        bad_rows,
    } = scanned;

    // The names must fit the ID space before any ID is used.
    check_target_count(path, it.targets.len())?;
    let Some(meta) = meta else {
        anyhow::bail!("{path}: no graph header found — not a graph capture, or its head was lost");
    };

    let torn_tail = pending_drops;
    let dropped = dropped_interior + torn_tail;

    let mut nt = it.targets.len();
    let mut is_key = vec![false; nt];
    let mut is_join = vec![false; nt];
    for r in 0..rows.len() {
        if r & 4095 == 0 {
            check()?;
        }
        let t = rows.t[r] as usize;
        is_key[t] = true;
        // |= so a repeated target's join marking cannot depend on which
        // of its rows came last in the file
        is_join[t] |= rows.j[r];
    }

    // undefined-reference accounting (distinct names), per the corrupt-
    // vs-torn contract in the module doc
    let mut undefined_joins = 0u64;
    let mut undefined_deps = 0u64;
    let mut undefined_samples: Vec<String> = Vec::new();
    let mut referenced = vec![false; nt];
    for (i, &d) in rows.deps.iter().enumerate() {
        if i & 4095 == 0 {
            check()?;
        }
        referenced[d as usize] = true;
    }
    for t in 0..nt {
        if t & 4095 == 0 {
            check()?;
        }
        if referenced[t] && !is_key[t] {
            if it.targets[t].starts_with("tset:") {
                undefined_joins += 1;
            } else {
                undefined_deps += 1;
            }
            if undefined_samples.len() < 5 {
                undefined_samples.push(it.targets[t].to_string());
            }
        }
    }
    // an interior malformed line is not evidence of a killed build, so
    // it does not relax this refusal; only a torn tail does
    if (undefined_joins > 0 || undefined_deps > 0) && torn_tail == 0 {
        anyhow::bail!(
            "{path}: {undefined_joins} tset join(s) and {undefined_deps} dep target(s) are \
             referenced but never defined, and the file has no torn tail: the file is corrupt \
             or was written by a mismatched importer — refusing to emit a silently-holed graph \
             (first: {})",
            undefined_samples.join(", ")
        );
    }

    // The reader of a line may have numbered names from ignored prefixes or an
    // overwritten JSON key. Only accepted target/dependency positions define
    // the graph's name universe. The ordinary path reuses the liveness marks
    // already needed above and does not rebuild either names or edges.
    if (0..nt).any(|i| !is_key[i] && !referenced[i]) {
        let mut remap = vec![u32::MAX; nt];
        let mut next = 0u32;
        for i in 0..nt {
            if is_key[i] || referenced[i] {
                remap[i] = next;
                next += 1;
            }
        }
        let mut i = 0;
        it.targets.retain(|_| {
            let keep = remap[i] != u32::MAX;
            i += 1;
            keep
        });
        it.index
            .renumber(|id| Some(remap[id as usize]).filter(|&next| next != u32::MAX));
        for id in rows.t.iter_mut().chain(rows.deps.iter_mut()) {
            *id = remap[*id as usize];
        }
        let mut i = 0;
        is_key.retain(|_| {
            let keep = remap[i] != u32::MAX;
            i += 1;
            keep
        });
        let mut i = 0;
        is_join.retain(|_| {
            let keep = remap[i] != u32::MAX;
            i += 1;
            keep
        });
        nt = it.targets.len();
    }
    drop(referenced);
    // dep map CSR: repeated `t` rows concatenate in file order
    let mut pred_off = vec![0u32; nt + 1];
    for r in 0..rows.len() {
        if r & 4095 == 0 {
            check()?;
        }
        let t = rows.t[r] as usize;
        pred_off[t + 1] += rows.off[r + 1] - rows.off[r];
    }
    for i in 0..nt {
        if i & 4095 == 0 {
            check()?;
        }
        pred_off[i + 1] += pred_off[i];
    }
    let mut preds = vec![0u32; *pred_off.last().unwrap_or(&0) as usize];
    {
        let mut cur: Vec<u32> = pred_off[..nt].to_vec();
        for r in 0..rows.len() {
            if r & 4095 == 0 {
                check()?;
            }
            let t = rows.t[r] as usize;
            let src = &rows.deps[rows.off[r] as usize..rows.off[r + 1] as usize];
            let at = cur[t] as usize;
            preds[at..at + src.len()].copy_from_slice(src);
            cur[t] += src.len() as u32;
        }
    }
    let n_rows = rows.len();
    #[cfg(not(test))]
    drop(rows);
    #[cfg(test)]
    let (succ_off, succs) = {
        let mut succ_off = vec![0u32; nt + 1];
        for (i, &d) in preds.iter().enumerate() {
            if i & 4095 == 0 {
                check()?;
            }
            succ_off[d as usize + 1] += 1;
        }
        for i in 0..nt {
            if i & 4095 == 0 {
                check()?;
            }
            succ_off[i + 1] += succ_off[i];
        }
        let mut succs = vec![0u32; preds.len()];
        {
            let mut cur: Vec<u32> = succ_off[..nt].to_vec();
            for t in 0..nt {
                if t & 4095 == 0 {
                    check()?;
                }
                for &d in &preds[pred_off[t] as usize..pred_off[t + 1] as usize] {
                    succs[cur[d as usize] as usize] = t as u32;
                    cur[d as usize] += 1;
                }
            }
        }
        (succ_off, succs)
    };

    let (targets_in_cycles, cycle_samples) = find_cycles(&pred_off, &preds, &it.targets, check)?;
    let n_edges = preds.len();
    let graph = Graph {
        path: path.to_owned(),
        targets: it.targets,
        index: it.index,
        is_key,
        is_join,
        pred_off,
        preds,
        #[cfg(test)]
        succ_off,
        #[cfg(test)]
        succs,
        n_edges,
        n_rows,
        #[cfg(test)]
        rows,
        meta,
        dropped_lines: dropped,
        dropped_interior,
        bad_rows,
        undefined_joins,
        undefined_deps,
        undefined_samples,
        targets_in_cycles,
        cycle_samples,
        load_ms: t_start.elapsed().as_millis(),
    };
    graph.cycles_allowed(opts.repair_cycles)
}

fn check_target_count(path: &str, n: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        n < u32::MAX as usize,
        "{path}: more than {} distinct target names — target ids are u32; \
         this is far past any real build and almost certainly a corrupt file",
        u32::MAX - 1
    );
    Ok(())
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdata as fixture;

    /// The path of a file called `name` that holds `body`, and what keeps it there.
    fn tmp(name: &str, body: &str) -> (String, tempfile::TempDir) {
        let (p, scratch) = crate::scratch_path(name);
        std::fs::write(&p, body).unwrap();
        (p.to_string_lossy().into_owned(), scratch)
    }

    fn names(g: &Graph, ids: &[u32]) -> Vec<String> {
        ids.iter()
            .map(|&i| g.targets[i as usize].to_string())
            .collect()
    }

    #[test]
    fn target_count_reserves_the_missing_id_sentinel() {
        check_target_count("test", u32::MAX as usize - 1)
            .expect("should accept the last supported target count");
        let error = check_target_count("test", u32::MAX as usize)
            .expect_err("should reserve the missing-target sentinel");
        assert!(error.to_string().contains("target ids are u32"));
    }

    #[test]
    fn graph_names_share_allocations_with_the_lookup_index() {
        let graph = load_graph(&fixture("smoke-graph.jsonl")).expect("should load the names");
        for name in &graph.targets {
            let (key, id) = graph
                .index
                .held(name.as_ref())
                .expect("should find every interned name in the index");
            assert!(Arc::ptr_eq(name, key));
            assert!(Arc::ptr_eq(name, &graph.targets[id as usize]));
        }
    }

    #[test]
    fn cancellation_is_checked_inside_a_large_cycle_walk() {
        let n = 8192u32;
        let off: Vec<_> = (0..=n).collect();
        let preds: Vec<_> = (0..n).map(|i| (i + 1) % n).collect();
        let names: Vec<Arc<str>> = vec![Arc::from(""); n as usize];
        let checks = std::cell::Cell::new(0usize);
        let result = find_cycles(&off, &preds, &names, &|| {
            checks.set(checks.get() + 1);
            anyhow::ensure!(checks.get() < 2, "test cancellation");
            Ok(())
        });
        assert_eq!(result.unwrap_err().to_string(), "test cancellation");
        assert_eq!(checks.get(), 2);
    }

    #[test]
    fn smoke_graph_loads_with_join_rows() {
        let p = fixture("smoke-graph.jsonl");
        let g = load_graph(&p).unwrap();
        assert_eq!(g.meta.kind, "full");
        assert_eq!(g.meta.enc, Some(2));
        assert_eq!(g.meta.run.as_deref(), Some("aaaa-bbbb"));
        assert_eq!(g.rows.len(), 4);
        assert_eq!(g.n_edges, 4);
        assert_eq!(g.dropped_lines, 0);
        assert_eq!(g.undefined_joins + g.undefined_deps, 0);
        let cov = g.meta.coverage.clone().unwrap();
        assert_eq!(cov.nodes, Some(4));
        assert_eq!(cov.edges, Some(4));
        assert_eq!(cov.dangling_tsets, Some(0));

        let w = g.id("w (genrule)").unwrap();
        let y = g.id("y (rustc emit)").unwrap();
        let ts = g.id("tset:0a1b2c3d4e5f").unwrap();
        assert_eq!(
            names(&g, g.merged_deps(w)),
            ["y (rustc emit)", "tset:0a1b2c3d4e5f"]
        );
        assert!(g.is_join[ts as usize]);
        assert!(!g.is_join[w as usize]);
        assert!(g.merged_has(ts), "join rows are defined targets");
        // transpose: who consumes y? (id order: tset row precedes w)
        assert_eq!(
            names(&g, g.merged_succs(y)),
            ["tset:0a1b2c3d4e5f", "w (genrule)"]
        );
    }

    #[test]
    fn header_row_counts_and_capture_state_are_read_and_absent_on_older_files() {
        let p = fixture("smoke-graph.jsonl");
        let cov = load_graph(&p).unwrap().meta.coverage.unwrap();
        assert_eq!((cov.action_rows, cov.join_rows), (None, None));
        assert_eq!(cov.dep_capture, None);
        assert_eq!(cov.nodes, Some(4));
        let (p, _scratch) = tmp(
            "covstate.json",
            "{\"graph\":{\"enc\":2,\"coverage\":{\"nodes\":1,\"edges\":0,\"action_rows\":1,\
             \"join_rows\":0,\"dep_capture\":{\"state\":\"not-enabled\"}}}}\n\
             {\"t\":\"a\",\"d\":[]}\n",
        );
        let cov = load_graph(&p).unwrap().meta.coverage.unwrap();
        assert_eq!((cov.action_rows, cov.join_rows), (Some(1), Some(0)));
        assert_eq!(cov.dep_capture, Some(CaptureState::NotEnabled));
    }

    #[test]
    fn scoped_graph_headers_fail_closed_without_matching_encoding_and_metadata() {
        for (enc, kind, scope, accepted) in [
            (
                3,
                "current_action_ancestors",
                "current_action_ancestors",
                true,
            ),
            (2, "full", "full", true),
            (
                2,
                "current_action_ancestors",
                "current_action_ancestors",
                false,
            ),
            (3, "full", "current_action_ancestors", false),
            (3, "current_action_ancestors", "full", false),
            (3, "current_action_ancestors", "future_scope", false),
            (2, "full", "current_action_ancestors", false),
        ] {
            let header = serde_json::json!({"graph": {"enc": enc, "kind": kind,
                "coverage": {"dep_capture": {"state": "started", "scope": scope}}}});
            let mut meta = None;
            let result =
                parse_graph_header("fixture", &serde_json::to_vec(&header).unwrap(), &mut meta);
            assert_eq!(result.is_ok(), accepted, "{header}: {result:?}");
        }
        let mut meta = None;
        assert!(
            parse_graph_header(
                "fixture",
                br#"{"graph":{"enc":3,"kind":"current_action_ancestors"}}"#,
                &mut meta
            )
            .is_err()
        );
    }

    #[test]
    fn header_capture_stamp_is_read_and_absent_on_older_files() {
        let p = fixture("smoke-graph.jsonl");
        assert_eq!(load_graph(&p).unwrap().meta.capture, None);
        let (p, _scratch) = tmp(
            "stamped.json",
            "{\"graph\":{\"enc\":2,\"capture\":\"abc\"}}\n{\"t\":\"a\",\"d\":[]}\n",
        );
        assert_eq!(load_graph(&p).unwrap().meta.capture.as_deref(), Some("abc"));
    }

    #[test]
    fn check_pair_accepts_matching_and_unstamped_pairs_and_refuses_the_rest() {
        let run = |id: &str, capture: Option<&str>| RunInfo {
            run: id.to_owned(),
            capture: capture.map(|c| c.to_owned()),
            ..Default::default()
        };
        let graph = |id: Option<&str>, capture: Option<&str>| GraphMeta {
            run: id.map(|r| r.to_owned()),
            capture: capture.map(|c| c.to_owned()),
            ..Default::default()
        };
        let msg = |r: anyhow::Result<()>| format!("{:#}", r.unwrap_err());
        check_pair(&run("r", Some("abc")), &graph(Some("r"), Some("abc"))).unwrap();
        check_pair(&run("r", None), &graph(Some("r"), None)).unwrap();
        check_pair(&run("r", Some("abc")), &graph(Some(""), Some("abc"))).unwrap();
        assert!(
            msg(check_pair(
                &run("r", Some("abc")),
                &graph(Some("r"), Some("def"))
            ))
            .contains("different capture")
        );
        assert!(
            msg(check_pair(&run("r", Some("abc")), &graph(Some("r"), None)))
                .contains("different ingests")
        );
        assert!(
            msg(check_pair(&run("r", None), &graph(Some("r"), Some("abc"))))
                .contains("different ingests")
        );
        // the review's run-mismatch counterexample
        let m = msg(check_pair(
            &run("trace-run", None),
            &graph(Some("another-run"), None),
        ));
        assert!(m.contains("another-run") && m.contains("trace-run"), "{m}");
    }

    /// A file that is not the whole graph of a build is refused, and the refusal says why.
    #[test]
    fn a_file_that_is_not_a_whole_graph_is_refused_with_the_reason() {
        // what the case shows, the file's name, what it holds, what the refusal says
        for (what, name, body, said) in [
            (
                "a header with no encoding is refused as flattened",
                "noenc.json",
                "{\"graph\":{\"dir\":\"/r\",\"kind\":\"full\"}}\n",
                &["enc <absent>", "flattened"][..],
            ),
            (
                "an export of the critical path alone is refused with how to capture a graph",
                "cpchain.json",
                "{\"graph\":{\"dir\":\"/r\",\"note\":\"cp-chain-only: BuildGraphInfo\"}}\n",
                &["--log-action-graph"],
            ),
            (
                "a second header is refused",
                "twohdr.json",
                "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\",\"d\":[]}\n{\"graph\":{\"enc\":2}}\n",
                &["second graph header"],
            ),
            (
                "a file with no header is refused",
                "nohdr.json",
                "{\"t\":\"a\",\"d\":[]}\n",
                &["no graph header"],
            ),
            (
                "undefined references in a file with no torn tail are corruption",
                "corrupt.json",
                "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\",\"d\":[\"tset:dead\",\"ghost\"]}\n",
                &[
                    "1 tset join(s)",
                    "1 dep target(s)",
                    "tset:dead",
                    "no torn tail",
                ],
            ),
        ] {
            let (p, _scratch) = tmp(name, body);
            let err = format!("{:#}", load_graph(&p).expect_err(what));
            for part in said {
                assert!(err.contains(*part), "{what}: no {part:?} in: {err}");
            }
        }
    }

    /// `(t, deps, join)` as read from one accepted row.
    type RowRead = (Option<String>, Vec<String>, bool);

    /// What the loader accepts and reads from one row, by the standard
    /// parser: `None` = rejected; `Some(None)` = a header or footer
    /// record; `Some(Some(read))` = a row or unknown record.
    fn oracle(b: &[u8]) -> Option<Option<RowRead>> {
        let v: serde_json::Value = serde_json::from_slice(b).ok()?;
        let o = v.as_object()?;
        if o.contains_key("graph") || o.contains_key("graph_end") {
            return Some(None);
        }
        let t = match o.get("t") {
            None => None,
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(_) => return None,
        };
        let mut deps = Vec::new();
        for k in ["d", "o"] {
            match o.get(k) {
                None => {}
                Some(serde_json::Value::Array(a)) => {
                    for x in a {
                        deps.push(x.as_str()?.to_owned());
                    }
                }
                Some(_) => return None,
            }
        }
        let j = matches!(o.get("j"), Some(v) if *v == serde_json::json!(1) || *v == serde_json::json!(true));
        Some(Some((t, deps, j)))
    }

    /// The reader of a line reads what a `serde_json::Value` of the line holds, for every
    /// row of a small corpus and for every single-byte mutation of it, and a rejected row
    /// leaves the interner as it found it.
    #[test]
    fn a_line_is_read_as_its_json_value_says_on_mutated_rows() {
        let bases: &[&[u8]] = &[
            br#"{"t":"w (genrule)","d":["y (rustc emit)","tset:0a1b2c3d4e5f"]}"#,
            br#"{"t":"tset:0a1b2c3d4e5f","d":["y (rustc emit)"],"j":1}"#,
            br#"{"t":"a\"b","d":["c\\d","\u00e9"]}"#,
            br#"{"t":"x","d":[],"j":true}"#,
            br#"{"t":"x","d":["p"],"o":["q","r"]}"#,
            br#"{"t":"x","d":[],"x":{"y":[1,2.5e3,{"z":null}],"s":"\ud83d\ude00"}}"#,
            br#"{}"#,
            br#"{ "t" : "sp" , "d" : [ "a" , "b" ] }"#,
            br#"{"graph":{"enc":2,"run":"r"}}"#,
        ];
        let targeted: &[&[u8]] = &[
            br#"{"t":"a" "d":["b",]}"#,
            br#"{"t":"a","d":[,"b"]}"#,
            br#"{"t":"a","d":["a",,"b"]}"#,
            br#"{"t":"a","d":["b",]}"#,
            br#"{"t":"a",}"#,
            br#"{,}"#,
            br#"{"t":"a","j":01}"#,
            br#"{"t":"a","j":-}"#,
            br#"{"t":"a","j":1.}"#,
            br#"{"t":"a","j":1e5}"#,
            br#"{"t":"a","j":-0}"#,
            br#"{"t":"a","j":truex}"#,
            br#"{"t":"a","j":"1"}"#,
            br#"{"t":"a","j":null}"#,
            br#"{"t":"a","j":[1]}"#,
            br#"{"t":"a","j":{}}"#,
            br#"{"t":"\ud800"}"#,
            br#"{"t":"\udc00x"}"#,
            br#"{"t":"\ud800\u0041"}"#,
            br#"{"t":"\q"}"#,
            br#"{"t":"a","x":"\ud800"}"#,
            b"{\"t\":\"a\tb\"}",
            br#"{"t":1}"#,
            br#"{"t":"a","d":[1]}"#,
            br#"{"t":"a","d":{}}"#,
            br#"{"t":"a","d":"b"}"#,
            br#"{"t":"a","d":[]} x"#,
            br#"["t"]"#,
            br#"{"t":1,"graph":{}}"#,
            br#"{"d":[1],"graph":{}}"#,
            br#"{"d":"x","graph":{}}"#,
            br#"{"o":[1],"graph":{}}"#,
            br#"{"o":"x","graph":{}}"#,
            br#"{"t":"a","graph_end":1}"#,
            br#"{"t":1,"graph_end":1}"#,
        ];
        let inserts: &[u8] = b",\":[]{} \\x0\x01";
        let mut cases: Vec<Vec<u8>> = Vec::new();
        for &b in bases.iter().chain(targeted) {
            cases.push(b.to_vec());
            for cut in 0..b.len() {
                cases.push(b[..cut].to_vec());
                let mut del = b.to_vec();
                del.remove(cut);
                cases.push(del);
                let mut dup = b.to_vec();
                dup.insert(cut, b[cut]);
                cases.push(dup);
                for &c in inserts {
                    let mut ins = b.to_vec();
                    ins.insert(cut, c);
                    cases.push(ins);
                }
            }
        }
        assert!(cases.len() > 5000, "{}", cases.len());

        let mut it = Interner::new();
        it.get_or("seed");
        let mut n_accepted = 0;
        for b in &cases {
            let mark = it.mark();
            let got = read_line(b, &mut it);
            let want = oracle(b);
            let shown = String::from_utf8_lossy(b);
            match (got, want) {
                (Err(_), None) => {
                    it.rollback(mark);
                    assert_eq!(it.mark(), mark);
                    assert_eq!(it.index.ids.len(), mark, "{shown:?}");
                }
                (Ok(Rec::Header | Rec::Unknown), Some(None)) => {}
                // a record with none of the keys of a row
                (Ok(Rec::Unknown), Some(Some((None, deps, _)))) if deps.is_empty() => {
                    n_accepted += 1;
                }
                (Ok(Rec::Row(target, got_deps, join)), Some(Some((t, deps, j)))) => {
                    n_accepted += 1;
                    assert_eq!(
                        target.map(|i| it.targets[i as usize].to_string()),
                        t,
                        "{shown:?}"
                    );
                    let got_deps: Vec<String> = got_deps
                        .iter()
                        .map(|&i| it.targets[i as usize].to_string())
                        .collect();
                    assert_eq!(got_deps, deps, "{shown:?}");
                    assert_eq!(join, j, "{shown:?}");
                }
                (got, want) => panic!(
                    "{shown:?}: the reader {} vs serde {}",
                    match got {
                        Ok(Rec::Header) => "header",
                        Ok(Rec::Unknown) => "unknown",
                        Ok(Rec::Row(..)) => "row",
                        Err(RowErr::Malformed) => "malformed",
                        Err(RowErr::Shape) => "shape",
                    },
                    match want {
                        None => "reject".to_owned(),
                        Some(w) => format!("{w:?}"),
                    }
                ),
            }
        }
        assert!(n_accepted > 100, "{n_accepted}");
    }

    /// The names of a graph are those of its rows' targets and dependencies, numbered in the
    /// order the text first has them: a row is written target first, as the fixtures write
    /// theirs. A header or footer key wins over the row keys of its line, and of a key that
    /// is written twice the last one counts: the names of what does not count are numbered
    /// all the same, and are not the graph's.
    #[test]
    fn names_are_numbered_as_the_text_has_them_and_only_those_of_rows_are_kept() {
        let (p, _scratch) = tmp(
            "names.json",
            concat!(
                r#"{"t":"before-header","d":["early"]}"#,
                "\n",
                r#"{"t":"header-prefix","d":["header-dep"],"graph":{"enc":2}}"#,
                "\n",
                r#"{"t":"late","d":["o2",3]}"#,
                "\n",
                r#"{"t":"a","t":"b","d":["x"],"d":["d1"],"o":["o2"],"j":1,"j":false}"#,
                "\n",
                r#"{"o":["o3"],"d":["early"],"t":"c"}"#,
                "\n",
                r#"{"t":"footer-prefix","graph_end":{},"d":["after-footer"]}"#,
                "\n",
                r#"{"t":"d1"}"#,
                "\n",
                r#"{"t":"o2"}"#,
                "\n",
                r#"{"t":"o3"}"#,
                "\n",
                r#"{"t":"early"}"#,
                "\n",
                r#"{"t":"late"}"#,
                "\n",
            ),
        );
        let g = load_graph(&p).unwrap();
        // `early` was first met above the header, in a row that is dropped. `b` is met
        // before what its row depends on, and `o3` before `c`, as their rows have them.
        // `late` is last: the row of the wrong shape that named it first, and `o2` with
        // it, left no name behind.
        assert_eq!(
            names(&g, &[0, 1, 2, 3, 4, 5, 6]),
            ["early", "b", "d1", "o2", "o3", "c", "late"]
        );
        assert_eq!(g.n_targets(), 7);
        // what `d` names comes before what `o` names, whichever is written first
        let b = g.id("b").unwrap();
        assert_eq!(names(&g, g.merged_deps(b)), ["d1", "o2"]);
        assert_eq!(
            names(&g, g.merged_deps(g.id("c").unwrap())),
            ["early", "o3"]
        );
        assert!(!g.is_join[b as usize], "the last `j` counts");
        for name in [
            "before-header",
            "header-prefix",
            "header-dep",
            "a",
            "x",
            "footer-prefix",
            "after-footer",
        ] {
            assert!(g.id(name).is_none(), "{name}");
        }
        // the row above the header is as a line of a file whose head was lost
        assert_eq!((g.dropped_lines, g.dropped_interior, g.bad_rows), (1, 1, 1));
    }

    #[test]
    fn malformed_interior_row_is_counted_and_does_not_unlock_torn_tolerance() {
        let body =
            "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\" \"d\":[\"b\",]}\n{\"t\":\"b\",\"d\":[]}\n";
        let (p, _scratch) = tmp("interior.json", body);
        let g = load_graph(&p).unwrap();
        assert_eq!(g.dropped_lines, 1);
        assert_eq!(g.dropped_interior, 1);
        assert_eq!(g.bad_rows, 0);
        assert_eq!(g.rows.len(), 1);
        assert_eq!(g.n_edges, 0);
        assert!(g.id("a").is_none(), "a rejected row interns nothing");

        let (p, _scratch) = tmp(
            "interior2.json",
            &format!("{body}{{\"t\":\"c\",\"d\":[\"tset:dead\"]}}\n"),
        );
        let err = format!("{:#}", load_graph(&p).unwrap_err());
        assert!(
            err.contains("never defined") && err.contains("no torn tail"),
            "{err}"
        );
    }

    #[test]
    fn wrong_shape_but_valid_json_is_a_bad_row_not_a_torn_line() {
        let (p, _scratch) = tmp(
            "shape.json",
            "{\"graph\":{\"enc\":2}}\n{\"t\":1,\"d\":[]}\n{\"t\":\"a\",\"d\":[1]}\n\
             {\"t\":\"b\",\"d\":[]}\n",
        );
        let g = load_graph(&p).unwrap();
        assert_eq!(g.bad_rows, 2);
        assert_eq!(g.dropped_lines, 0);
        assert_eq!(g.rows.len(), 1);
        assert!(g.id("a").is_none());
    }

    #[test]
    fn cyclic_graph_is_refused_by_default_and_counted_under_repair() {
        let repair = GraphLoadOpts {
            repair_cycles: true,
        };
        let two = ["{\"t\":\"a\",\"d\":[\"b\"]}", "{\"t\":\"b\",\"d\":[\"a\"]}"];
        let self_loop = ["{\"t\":\"a\",\"d\":[\"a\"]}"];
        let join = [
            "{\"t\":\"a\",\"d\":[\"tset:x\"]}",
            "{\"t\":\"tset:x\",\"d\":[\"b\"],\"j\":1}",
            "{\"t\":\"b\",\"d\":[\"a\"]}",
        ];
        // a consumer of the cycle is not on it
        let with_consumer = [
            "{\"t\":\"a\",\"d\":[\"b\"]}",
            "{\"t\":\"b\",\"d\":[\"a\"]}",
            "{\"t\":\"c\",\"d\":[\"a\"]}",
        ];
        for (name, rows, n) in [
            ("two", &two[..], 2),
            ("self", &self_loop[..], 1),
            ("join", &join[..], 3),
            ("consumer", &with_consumer[..], 2),
        ] {
            for reversed in [false, true] {
                let mut rows: Vec<&str> = rows.to_vec();
                if reversed {
                    rows.reverse();
                }
                let body = format!("{{\"graph\":{{\"enc\":2}}}}\n{}\n", rows.join("\n"));
                let (p, _scratch) = tmp(&format!("cycle-{name}-{reversed}.json"), &body);
                let err = format!("{:#}", load_graph(&p).unwrap_err());
                assert!(
                    err.contains("dependency cycle")
                        && err.contains("--repair-cycles")
                        && err.contains("--json"),
                    "{name}: {err}"
                );
                assert!(err.contains(" -> "), "{name}: {err}");
                assert!(
                    !err.contains("c -> a"),
                    "{name}: a consumer is not a cycle edge"
                );
                // it is the graph that is said to be corrupt: a build has no file of it
                assert!(
                    err.contains("so the graph is corrupt") && !err.contains("file is corrupt"),
                    "{name}: {err}"
                );
                let g = load_graph_opts(&p, &repair).unwrap();
                assert_eq!(g.targets_in_cycles, n, "{name} reversed={reversed}");
                assert!(!g.cycle_samples.is_empty());
                assert!(g.cycle_samples.iter().all(|s| !s.starts_with("c ->")));
            }
        }
        // a clean graph is unchanged by the flag
        let p = fixture("smoke-graph.jsonl");
        let g = load_graph_opts(&p, &repair).unwrap();
        assert_eq!(g.targets_in_cycles, 0);
        assert!(g.cycle_samples.is_empty());
    }

    #[test]
    fn undefined_refs_with_torn_tail_degrade_to_counts() {
        let (p, _scratch) = tmp(
            "torn.json",
            "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\",\"d\":[\"tset:dead\"]}\n{\"t\":\"tset:de",
        );
        let g = load_graph(&p).unwrap();
        assert_eq!(g.dropped_lines, 1);
        assert_eq!(g.dropped_interior, 0, "the drop is the torn tail");
        assert_eq!(g.undefined_joins, 1);
        assert_eq!(g.undefined_samples, ["tset:dead".to_owned()]);
    }

    #[test]
    fn repeated_target_rows_concatenate() {
        let (p, _scratch) = tmp(
            "dup.json",
            "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\",\"d\":[\"x\"]}\n{\"t\":\"a\",\"d\":[\"y\"]}\n\
             {\"t\":\"x\",\"d\":[]}\n{\"t\":\"y\",\"d\":[]}\n",
        );
        let g = load_graph(&p).unwrap();
        let a = g.id("a").unwrap();
        assert_eq!(names(&g, g.merged_deps(a)), ["x", "y"]);
        assert_eq!(g.n_edges, 2);
    }

    #[test]
    fn escapes_and_unicode_targets() {
        let (p, _scratch) = tmp(
            "esc.json",
            "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\\\"b\",\"d\":[\"c\\\\d\",\"\\u00e9\"]}\n\
             {\"t\":\"c\\\\d\",\"d\":[]}\n{\"t\":\"\\u00e9\",\"d\":[]}\n",
        );
        let g = load_graph(&p).unwrap();
        let t = g.id("a\"b").unwrap();
        assert_eq!(names(&g, g.merged_deps(t)), ["c\\d", "\u{e9}"]);
    }

    #[test]
    fn row_without_t_is_counted_not_fatal() {
        let (p, _scratch) = tmp(
            "not.json",
            "{\"graph\":{\"enc\":2}}\n{\"d\":[\"x\"]}\n{\"t\":\"a\"}\n{\"t\":\"x\",\"d\":[]}\n",
        );
        let g = load_graph(&p).unwrap();
        assert_eq!(g.bad_rows, 1);
        assert_eq!(g.rows.len(), 2);
    }

    #[test]
    fn sibling_rule_replaces_every_trace_occurrence() {
        // the rule operates on names; existence is checked on disk, so
        // test against the real fixture pair. Compared as paths, not
        // strings: `with_file_name` re-emits the final separator as the
        // platform one, and RETRACE_TESTDATA arrives with `/` even on
        // Windows.
        use std::path::PathBuf;
        let t = fixture("smoke-trace.json");
        // the fixture sidecar is `.jsonl`, so this also proves the
        // extension-swap probe
        assert_eq!(
            sibling_graph_path(&t).map(PathBuf::from),
            Some(PathBuf::from(fixture("smoke-graph.jsonl")))
        );
        assert_eq!(sibling_graph_path("/tmp/nothing-here.json"), None);
    }

    #[derive(serde::Deserialize)]
    struct WrittenRow {
        t: String,
        d: Vec<String>,
        #[serde(default)]
        j: u8,
    }

    /// The header line and the rows of `text`, a graph file with no line that is not a row.
    fn header_and_rows(text: &str) -> (&str, Vec<WrittenRow>) {
        let mut lines = text.lines();
        let header = lines.next().expect("a header line");
        let rows = lines
            .map(|line| serde_json::from_str(line).expect("a row"))
            .collect();
        (header, rows)
    }

    /// The graph of `rows`, handed over as what writes a graph hands them over.
    fn handed_over(
        path: &str,
        header: &str,
        rows: &[WrittenRow],
        opts: GraphLoadOpts,
    ) -> anyhow::Result<Graph> {
        let header = header.as_bytes().to_vec();
        // The writer's numbers are in an order of its own, and it has two for every name.
        let mut names: Vec<&str> = rows
            .iter()
            .flat_map(|row| std::iter::once(&row.t).chain(&row.d))
            .map(String::as_str)
            .collect();
        names.sort_unstable();
        names.dedup();
        names.reverse();
        let number = |name: &str, nth_use: usize| {
            let at = names
                .iter()
                .position(|known| *known == name)
                .expect("known");
            (2 * at + nth_use % 2) as u32
        };
        let edges = rows.iter().map(|row| row.d.len()).sum();
        let mut unwritten = UnwrittenRows::new(path, header, 2 * names.len(), (rows.len(), edges));
        for (nth, row) in rows.iter().enumerate() {
            let deps: Vec<u32> = row
                .d
                .iter()
                .enumerate()
                .map(|(at, name)| number(name, nth + at))
                .collect();
            unwritten.row(number(&row.t, nth), &deps, row.j == 1, &|theirs| {
                names[theirs as usize / 2]
            })?;
        }
        unwritten.into_graph(opts, &|| Ok(()))
    }

    #[test]
    fn rows_handed_over_make_the_graph_that_the_file_of_them_makes() {
        let repair = GraphLoadOpts {
            repair_cycles: true,
        };
        let mut refused = 0;
        for name in [
            "smoke-graph.jsonl",
            "chain-graph.jsonl",
            "activity-graph.jsonl",
            "partial-graph.jsonl",
            "review-cycle-graph.jsonl",
            "review-declared-missing-graph.jsonl",
            "review-mismatched-run-graph.jsonl",
        ] {
            let text = std::fs::read_to_string(fixture(name)).expect("should read the fixture");
            let (header, rows) = header_and_rows(&text);
            // the file of these rows as a conversion writes it: each row's dependencies
            // come before its target
            let written: Vec<String> = std::iter::once(header.to_owned())
                .chain(rows.iter().map(|row| {
                    let d = serde_json::to_string(&row.d).expect("should print the names");
                    let t = serde_json::to_string(&row.t).expect("should print the name");
                    let j = if row.j == 1 { r#""j":1,"# } else { "" };
                    format!(r#"{{"d":{d},{j}"t":{t}}}"#)
                }))
                .collect();
            let (path, _scratch) = crate::scratch_path(&format!("handed-over-{name}"));
            std::fs::write(&path, written.join("\n") + "\n").expect("should write the graph");
            let path = path.to_string_lossy().into_owned();
            for opts in [GraphLoadOpts::default(), repair] {
                let said = |result: anyhow::Result<Graph>| {
                    result
                        .map(|mut graph| {
                            graph.load_ms = 0;
                            graph
                        })
                        .map_err(|error| format!("{error:#}"))
                };
                let from_file = said(load_graph_opts(&path, &opts));
                let handed = said(handed_over(&path, header, &rows, opts));
                assert_eq!(handed, from_file, "{name}, repair {}", opts.repair_cycles);
                refused += usize::from(from_file.is_err());
            }
        }
        // a cycle is refused both ways, and repaired both ways
        assert!(refused >= 1, "no fixture was refused");

        // a number that the writer has no name for is refused, not read out of bounds
        let mut unwritten =
            UnwrittenRows::new("no-file", br#"{"graph":{"enc":2}}"#.to_vec(), 2, (1, 1));
        let error = unwritten
            .row(0, &[2], false, &|_| "a")
            .expect_err("should refuse");
        assert!(error.to_string().contains("has no name"), "{error:#}");
        // and rows with no header make no graph
        let headless = UnwrittenRows::new("no-file", b"not JSON".to_vec(), 0, (0, 0));
        assert!(
            headless
                .into_graph(GraphLoadOpts::default(), &|| Ok(()))
                .is_err()
        );
    }
}
