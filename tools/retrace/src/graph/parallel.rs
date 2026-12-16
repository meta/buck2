/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! Bounded graph parsing by several threads.
//!
//! The caller reads the file in batches of whole lines and merges the parsed
//! batches strictly in input order; the workers do everything that looks at a
//! name. Each worker scans its batch with the existing row scanner against a
//! batch-local interner, then adds the batch's names to the maps all workers
//! share ([`SharedNames`]), one visit to each map. A name's ID among the
//! workers is handed out in the order the workers happen to get there. Its ID
//! in the graph is not: the merge gives a name its graph ID at the first batch
//! of the file that holds it, in the order that batch met its names, which is
//! the order a scan by one thread interns them in.
//!
//! The raw byte limit is a flush target, not an RSS limit: the line that
//! crosses it is read whole. While parsing, raw bytes, local names and lookup
//! maps, rows and scratch coexist; arbitrary skipped JSON values keep the
//! existing scanner's temporary allocation behavior. There is one outstanding
//! batch per worker and no all-file second interner. Vector/hash-table
//! capacity, allocator overhead, thread stacks, the final graph/CSR and
//! concurrent trace parsing are extra. Cancellation is cooperative between
//! lines/batches; a single large scan is not preemptible.

use std::collections::hash_map::Entry;
use std::io::Read as _;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::TryLockError;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::SyncSender;
use std::sync::mpsc::sync_channel;
use std::thread::ScopedJoinHandle;
use std::time::Duration;

use super::*;

const BATCH_BYTES: usize = 4 << 20;
/// The most workers one scan is given.
const MAX_WORKERS: usize = crate::parallelism::GRAPH_LOAD_MAX;
/// The graph ID of a name no merged batch has held yet.
const UNSET: u32 = u32::MAX;

#[derive(Clone, Copy)]
pub(super) struct Config {
    workers: usize,
    bytes: usize,
}

impl Config {
    pub(super) fn new(workers: usize) -> Self {
        Self {
            workers,
            bytes: BATCH_BYTES,
        }
    }
}

struct RawBatch {
    /// The batch's place in the file, counted from zero.
    ordinal: u32,
    /// Whole lines, the last of which may be the file's unterminated last line.
    bytes: Vec<u8>,
    // A read error is ordered AFTER the complete preceding lines, rather
    // than escaping from the speculative reader ahead of a schema refusal.
    read_error: Option<std::io::Error>,
}

enum Line {
    Dropped,
    Bad,
    Unknown,
    Header(Vec<u8>),
    Row {
        target: Option<u32>,
        join: bool,
        begin: usize,
        end: usize,
    },
}

struct ParsedBatch {
    /// The batch's bytes, parsed: room for the bytes of a batch to come.
    spent: Vec<u8>,
    /// For each name the batch interned, in the order it met them: the name's ID among the
    /// workers.
    shared_ids: Vec<u32>,
    /// For the same names: the name as the shared maps hold it, where no earlier batch of the
    /// file had added it by the time this one did.
    first_here: Vec<Option<Arc<str>>>,
    lines: Vec<Line>,
    /// The dependencies of the batch's rows, by their place in `shared_ids`.
    deps: Vec<u32>,
    read_error: Option<std::io::Error>,
}

/// The names of one scan, which every worker adds to.
struct SharedNames {
    maps: Vec<Mutex<FxHashMap<Arc<str>, Named>>>,
    /// The next ID among the workers.
    next: AtomicU64,
}

impl SharedNames {
    fn new() -> Self {
        Self {
            maps: (0..NameIndex::SPREAD)
                .map(|_| Mutex::new(FxHashMap::default()))
                .collect(),
            next: AtomicU64::new(0),
        }
    }

    /// Adds the names that the batch at `ordinal` interned. Returns each name's ID among the
    /// workers, and the name itself where no earlier batch of the file had added it yet.
    fn add(
        &self,
        path: &str,
        ordinal: u32,
        names: Vec<Arc<str>>,
    ) -> anyhow::Result<(Vec<u32>, Vec<Option<Arc<str>>>)> {
        let mut shared_ids = vec![0; names.len()];
        let mut first_here: Vec<Option<Arc<str>>> = names.iter().map(|_| None).collect();
        // One visit to each map, however many of the batch's names it holds.
        let mut by_map: Vec<(usize, usize)> = names
            .iter()
            .enumerate()
            .map(|(local, name)| (NameIndex::map_among(name, self.maps.len()), local))
            .collect();
        by_map.sort_unstable();
        let mut names: Vec<Option<Arc<str>>> = names.into_iter().map(Some).collect();
        let mut add_to = |map: &mut FxHashMap<Arc<str>, Named>,
                          of_one_map: &[(usize, usize)]|
         -> anyhow::Result<()> {
            for &(_, local) in of_one_map {
                let name = names[local]
                    .take()
                    .expect("should add each name of a batch once");
                match map.entry(name) {
                    Entry::Occupied(mut known) => {
                        shared_ids[local] = known.get().id;
                        if ordinal < known.get().met_in {
                            known.get_mut().met_in = ordinal;
                            first_here[local] = Some(known.key().clone());
                        }
                    }
                    Entry::Vacant(new) => {
                        let id = self.next.fetch_add(1, Ordering::Relaxed);
                        check_target_count(path, usize::try_from(id)?.saturating_add(1))?;
                        shared_ids[local] = id as u32;
                        first_here[local] = Some(new.key().clone());
                        new.insert(Named {
                            id: id as u32,
                            met_in: ordinal,
                        });
                    }
                }
            }
            Ok(())
        };
        // Workers that waited for each map in the same order would end up in step, each
        // waiting for the one ahead at every map. So a worker first takes the maps that are
        // free, starting at a place of its own, and only then waits for the rest.
        let mut maps: Vec<&[(usize, usize)]> = by_map.chunk_by(|a, b| a.0 == b.0).collect();
        if !maps.is_empty() {
            let start = ordinal as usize % maps.len();
            maps.rotate_left(start);
        }
        let mut taken = Vec::new();
        for of_one_map in maps {
            match self.maps[of_one_map[0].0].try_lock() {
                Ok(mut map) => add_to(&mut map, of_one_map)?,
                Err(TryLockError::Poisoned(poisoned)) => {
                    add_to(&mut poisoned.into_inner(), of_one_map)?
                }
                Err(TryLockError::WouldBlock) => taken.push(of_one_map),
            }
        }
        for of_one_map in taken {
            let mut map = self.maps[of_one_map[0].0]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            add_to(&mut map, of_one_map)?;
        }
        Ok((shared_ids, first_here))
    }

    /// The index of the finished scan: every name with the graph ID that `graph_ids` has for
    /// its ID among the workers.
    fn into_index(self, graph_ids: &[u32]) -> NameIndex {
        let mut index = NameIndex {
            maps: self
                .maps
                .into_iter()
                .map(|map| map.into_inner().unwrap_or_else(PoisonError::into_inner))
                .collect(),
        };
        index.renumber(|shared| {
            graph_ids
                .get(shared as usize)
                .copied()
                .filter(|&id| id != UNSET)
        });
        index
    }
}

/// Room for a batch: its target, and the end of an ordinary line past it, so that the bytes
/// are not copied again as the batch grows.
fn batch_capacity(config: Config) -> usize {
    config.bytes + config.bytes / 64
}

/// Reads the next batch into `bytes`, which is empty: the room of a batch that was parsed
/// already, or none.
fn read_batch<R: BufRead, F: Fn() -> anyhow::Result<()>>(
    reader: &mut R,
    ordinal: u32,
    mut bytes: Vec<u8>,
    config: Config,
    check: &F,
) -> anyhow::Result<Option<RawBatch>> {
    check()?;
    bytes.reserve(batch_capacity(config));
    // The target's worth of bytes, then the rest of the line that crosses it.
    let mut read = reader
        .by_ref()
        .take(config.bytes as u64)
        .read_to_end(&mut bytes);
    if read.is_ok() && bytes.last().is_some_and(|&b| b != b'\n') {
        read = reader.read_until(b'\n', &mut bytes);
    }
    let read_error = read.err();
    if read_error.is_some() {
        // A failed read may leave part of a line behind. The ordinary loader never scans
        // that partial line.
        let whole = bytes
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |at| at + 1);
        bytes.truncate(whole);
    }
    if bytes.is_empty() && read_error.is_none() {
        return Ok(None);
    }
    Ok(Some(RawBatch {
        ordinal,
        bytes,
        read_error,
    }))
}

fn parse_batch(
    raw: RawBatch,
    names: &SharedNames,
    path: &str,
    need_deps: bool,
    stop: &AtomicBool,
) -> anyhow::Result<ParsedBatch> {
    let mut it = Interner::new();
    let mut lines = Vec::new();
    let mut deps = Vec::new();
    let mut dbuf = Vec::new();
    let mut obuf = Vec::new();
    for line in raw.bytes.split_inclusive(|&b| b == b'\n') {
        anyhow::ensure!(!stop.load(Ordering::Relaxed), "graph parser cancelled");
        let mut a = 0;
        let mut z = line.len();
        while a < z && matches!(line[a], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
            a += 1;
        }
        while z > a && matches!(line[z - 1], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
            z -= 1;
        }
        if a == z {
            continue;
        }
        let b = &line[a..z];
        dbuf.clear();
        obuf.clear();
        let mut target = None;
        let mut join = false;
        let mark = it.mark();
        let kind = match scan_object(
            b,
            &mut it,
            &mut dbuf,
            &mut obuf,
            &mut target,
            &mut join,
            need_deps,
        ) {
            Ok(kind) => kind,
            Err(error) => {
                it.rollback(mark);
                lines.push(
                    if error == RowErr::Shape
                        && serde_json::from_slice::<serde_json::Value>(b).is_ok()
                    {
                        Line::Bad
                    } else {
                        Line::Dropped
                    },
                );
                continue;
            }
        };
        lines.push(match kind {
            Rec::Header => Line::Header(b.to_vec()),
            Rec::Unknown => Line::Unknown,
            Rec::Row => {
                let begin = deps.len();
                deps.extend_from_slice(&dbuf);
                deps.extend_from_slice(&obuf);
                Line::Row {
                    target,
                    join,
                    begin,
                    end: deps.len(),
                }
            }
        });
    }
    // The batch's own lookup map is scratch: only its names go on.
    drop(it.index);
    let (shared_ids, first_here) = names.add(path, raw.ordinal, it.targets)?;
    let mut spent = raw.bytes;
    spent.clear();
    Ok(ParsedBatch {
        spent,
        shared_ids,
        first_here,
        lines,
        deps,
        read_error: raw.read_error,
    })
}

/// What the merge has put together so far.
struct Merged {
    rows: GraphRows,
    /// The graph ID of each name, by its ID among the workers; [`UNSET`] until a merged batch
    /// has held the name.
    graph_ids: Vec<u32>,
    /// The room of batches that were parsed, for the batches to come: a batch's worth of
    /// memory is then asked for once for each worker, not once for each batch.
    spare: Vec<Vec<u8>>,
}

fn merge_batch<F: Fn() -> anyhow::Result<()>>(
    batch: ParsedBatch,
    out: &mut Merged,
    path: &str,
    need_deps: bool,
    check: &F,
) -> anyhow::Result<()> {
    // The batches arrive in the order of the file, and each lists its names in the order it
    // met them. So a name gets its graph ID where a scan by one thread would intern it:
    // names from overwritten keys and prefix/header-like rows included, not merely the
    // dependencies that are kept.
    let mut remap = Vec::with_capacity(batch.shared_ids.len());
    for (i, (shared, first_here)) in batch.shared_ids.iter().zip(batch.first_here).enumerate() {
        if i & 4095 == 0 {
            check()?;
        }
        let shared = *shared as usize;
        if let Some(name) = first_here {
            if out.graph_ids.len() <= shared {
                out.graph_ids.resize(shared + 1, UNSET);
            }
            // A later batch may have added the name before this one did, and then both
            // say that they were first.
            if out.graph_ids[shared] == UNSET {
                check_target_count(path, out.rows.it.targets.len().saturating_add(1))?;
                out.graph_ids[shared] = out.rows.it.targets.len() as u32;
                out.rows.it.targets.push(name);
            }
        }
        let id = out
            .graph_ids
            .get(shared)
            .copied()
            .filter(|&id| id != UNSET)
            .context("a graph parser worker named a target that no earlier row has")?;
        remap.push(id);
    }
    out.spare.push(batch.spent);
    let out = &mut out.rows;
    for line in batch.lines {
        check()?;
        if matches!(line, Line::Dropped) {
            out.pending_drops += 1;
            continue;
        }
        out.dropped_interior += out.pending_drops;
        out.pending_drops = 0;
        match line {
            Line::Dropped => unreachable!(),
            Line::Bad => out.bad_rows += 1,
            Line::Unknown => {}
            Line::Header(bytes) => {
                if !parse_graph_header(path, &bytes, &mut out.meta)? {
                    out.pending_drops += 1;
                }
            }
            Line::Row {
                target,
                join,
                begin,
                end,
            } => {
                if out.meta.is_none() {
                    out.pending_drops += 1;
                    continue;
                }
                if !need_deps {
                    continue;
                }
                let Some(target) = target else {
                    out.bad_rows += 1;
                    continue;
                };
                out.rows.t.push(remap[target as usize]);
                out.rows.j.push(join);
                out.rows
                    .deps
                    .extend(batch.deps[begin..end].iter().map(|&id| remap[id as usize]));
                let Ok(off) = u32::try_from(out.rows.deps.len()) else {
                    anyhow::bail!(
                        "{path}: more than {} dependency edges — the CSR uses u32 offsets; \
                         this is far past any real build and almost certainly a corrupt file",
                        u32::MAX
                    );
                };
                out.rows.off.push(off);
            }
        }
    }
    if let Some(error) = batch.read_error {
        return Err(error).with_context(|| path.to_owned());
    }
    Ok(())
}

struct Worker<'scope> {
    input: Option<SyncSender<RawBatch>>,
    output: Option<Receiver<anyhow::Result<ParsedBatch>>>,
    join: Option<ScopedJoinHandle<'scope, ()>>,
}

fn receive<F: Fn() -> anyhow::Result<()>>(
    worker: &Worker<'_>,
    check: &F,
) -> anyhow::Result<ParsedBatch> {
    loop {
        check()?;
        match worker
            .output
            .as_ref()
            .expect("worker output open")
            .recv_timeout(Duration::from_millis(50))
        {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                anyhow::bail!("graph parser worker stopped before its ordered result")
            }
        }
    }
}

pub(super) fn scan<R: BufRead, F: Fn() -> anyhow::Result<()>>(
    reader: &mut R,
    path: &str,
    need_deps: bool,
    config: Config,
    check: &F,
) -> anyhow::Result<GraphRows> {
    scan_with_parser(reader, path, need_deps, config, check, parse_batch)
}

fn scan_with_parser<R: BufRead, F: Fn() -> anyhow::Result<()>, P>(
    reader: &mut R,
    path: &str,
    need_deps: bool,
    config: Config,
    check: &F,
    parse: P,
) -> anyhow::Result<GraphRows>
where
    P: Fn(RawBatch, &SharedNames, &str, bool, &AtomicBool) -> anyhow::Result<ParsedBatch> + Sync,
{
    scan_starting(reader, path, need_deps, config, check, parse, &|_| Ok(()))
}

/// `may_start` is asked before each worker's thread is started, and can refuse it as the
/// system can: a scan goes on with the workers that did start.
fn scan_starting<R: BufRead, F: Fn() -> anyhow::Result<()>, P, S>(
    reader: &mut R,
    path: &str,
    need_deps: bool,
    config: Config,
    check: &F,
    parse: P,
    may_start: &S,
) -> anyhow::Result<GraphRows>
where
    P: Fn(RawBatch, &SharedNames, &str, bool, &AtomicBool) -> anyhow::Result<ParsedBatch> + Sync,
    S: Fn(usize) -> std::io::Result<()>,
{
    anyhow::ensure!(
        config.workers > 0 && config.workers <= MAX_WORKERS && config.bytes > 0,
        "invalid graph parser batch configuration"
    );
    let stop = AtomicBool::new(false);
    let names = SharedNames::new();
    let merged = std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(config.workers);
        for index in 0..config.workers {
            // Rendezvous input plus a single output slot. The coordinator
            // consumes the prior result before assigning this worker again.
            let (input, jobs) = sync_channel::<RawBatch>(0);
            let (results, output) = sync_channel(1);
            let stop = &stop;
            let parse = &parse;
            let names = &names;
            let join = may_start(index).and_then(|()| {
                std::thread::Builder::new()
                    .name(format!("retrace-graph-{index}"))
                    .spawn_scoped(scope, move || {
                        while let Ok(raw) = jobs.recv() {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            if results
                                .send(parse(raw, names, path, need_deps, stop))
                                .is_err()
                            {
                                break;
                            }
                        }
                    })
            });
            match join {
                Ok(join) => workers.push(Worker {
                    input: Some(input),
                    output: Some(output),
                    join: Some(join),
                }),
                // The scan is refused only where it has no worker at all.
                Err(error) if workers.is_empty() => {
                    return Err(error).context("starting graph parser worker");
                }
                Err(_) => break,
            }
        }
        let started = workers.len();
        let result = (|| {
            let mut out = Merged {
                rows: GraphRows::new(),
                graph_ids: Vec::new(),
                spare: Vec::new(),
            };
            let mut sent = 0usize;
            let mut consumed = 0usize;
            loop {
                // Never retain more unmerged jobs than there are workers. Read
                // the next raw batch only after making a free slot.
                if sent - consumed == started {
                    let batch = receive(&workers[consumed % started], check)?;
                    merge_batch(batch, &mut out, path, need_deps, check)?;
                    consumed += 1;
                }
                let ordinal = u32::try_from(sent).context("too many batches of graph rows")?;
                // A line far longer than a batch leaves room that is not worth keeping.
                let room = out
                    .spare
                    .pop()
                    .filter(|room| room.capacity() <= 2 * batch_capacity(config))
                    .unwrap_or_default();
                let Some(raw) = read_batch(reader, ordinal, room, config, check)? else {
                    break;
                };
                let last = raw.read_error.is_some();
                workers[sent % started]
                    .input
                    .as_ref()
                    .expect("worker input open")
                    .send(raw)
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "graph parser worker stopped before receiving its ordered input"
                        )
                    })?;
                sent += 1;
                if last {
                    break;
                }
            }
            while consumed < sent {
                let batch = receive(&workers[consumed % started], check)?;
                merge_batch(batch, &mut out, path, need_deps, check)?;
                consumed += 1;
            }
            Ok(out)
        })();
        stop.store(true, Ordering::Relaxed);
        // Close EVERY endpoint before joining: early schema/read/cancel
        // errors must not leave another worker blocked in result.send().
        for worker in &mut workers {
            worker.input.take();
            worker.output.take();
        }
        let mut worker_panicked = false;
        for worker in &mut workers {
            worker_panicked |= worker
                .join
                .take()
                .expect("worker joined once")
                .join()
                .is_err();
        }
        // Preserve an earlier ordered refusal. An unwinding worker panic
        // can never turn otherwise successful input into clean EOF. As with
        // the rest of this binary, panic=abort terminates the process.
        if result.is_ok() && worker_panicked {
            anyhow::bail!("graph parser worker panicked");
        }
        result
    })?;
    let Merged {
        mut rows,
        graph_ids,
        spare: _,
    } = merged;
    rows.it.index = names.into_index(&graph_ids);
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Cursor;
    use std::io::Read;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn shown(rows: &GraphRows) -> String {
        format!(
            "{:?}|{:?}|{:?}|{:?}|{}|{}|{}",
            rows.it.targets,
            rows.it.index,
            rows.rows,
            rows.meta,
            rows.dropped_interior,
            rows.pending_drops,
            rows.bad_rows
        )
    }

    fn compare(body: &[u8], need_deps: bool) {
        let ordinary =
            scan_rows_serial(&mut Cursor::new(body), "test-graph", need_deps, &|| Ok(()));
        for workers in [1, 2, 3, 4, MAX_WORKERS] {
            for bytes in [1, 53, 4096] {
                let actual = scan(
                    &mut Cursor::new(body),
                    "test-graph",
                    need_deps,
                    Config { workers, bytes },
                    &|| Ok(()),
                );
                match (&ordinary, actual) {
                    (Ok(a), Ok(b)) => {
                        assert_eq!(shown(a), shown(&b), "workers={workers} bytes={bytes}")
                    }
                    (Err(a), Err(b)) => assert_eq!(format!("{a:#}"), format!("{b:#}")),
                    pair => panic!(
                        "parallel graph scanner changed admission: {} vs {}",
                        pair.0.is_ok(),
                        pair.1.is_ok()
                    ),
                }
            }
        }
    }

    #[test]
    fn local_interners_preserve_prefix_duplicates_rollback_and_drop_runs() {
        let cases: &[&[u8]] = &[
            b"",
            b" \t\n\x0b\x0c\r\n{broken}\n",
            br#"{"t":"before-header","d":["before-dep"]}
{"t":"header-prefix","d":["header-dep"],"graph":{"enc":2,"run":"r"}}
{"t":"discarded-target","t":"actual","d":["discarded-dep"],"d":["shared"],"o":["old-o"],"o":["shared","new-o"],"j":1,"j":false}
{"d":["no-target"]}
{"t":"footer-prefix","graph_end":{},"d":["ignored-after-footer"]}
{"t":"rolled-back","d":["bad-shape",3]}
{"t":"malformed","d":["bad-json"]} x
{}
{"t":"shared","d":[]}
{"t":"unicode\u00e9","d":["quote\"","slash\\","\ud83d\ude00"]}
{"t":"torn"
"#,
            b"{bad}\n{\"graph\":{\"enc\":2}}\n{bad}\n{\"t\":3}\n{bad}\n\n",
            b"{\"graph\":{\"enc\":2}}\n{\"t\":\"a\",\"d\":[]}\n{\"graph\":{\"enc\":2}}\n",
            b"{\"graph\":{\"enc\":1}}\n{bad}\n",
            b"{\"graph\":{\"enc\":2,\"kind\":\"cp_chain\"}}\n",
            b"{\"graph\":{\"enc\":2}}\n{\"t\":\"\xff\"}\n{\"t\":\"a\"}\n",
        ];
        for case in cases {
            compare(case, true);
            compare(case, false);
        }
        let rows = scan(
            &mut Cursor::new(cases[2]),
            "test-graph",
            true,
            Config {
                workers: 2,
                bytes: 53,
            },
            &|| Ok(()),
        )
        .unwrap();
        assert_eq!(
            rows.it.targets[..4]
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<&str>>(),
            ["before-header", "before-dep", "header-prefix", "header-dep"]
        );
        for retained in [
            "discarded-target",
            "discarded-dep",
            "old-o",
            "no-target",
            "footer-prefix",
        ] {
            assert!(
                rows.it.index.get(retained).is_some(),
                "lost retained prefix {retained}"
            );
        }
        for rejected in [
            "rolled-back",
            "bad-shape",
            "malformed",
            "bad-json",
            "ignored-after-footer",
        ] {
            assert!(
                rows.it.index.get(rejected).is_none(),
                "leaked rejected name {rejected}"
            );
        }
    }

    #[test]
    fn parallel_graph_preserves_full_indexes_cycles_and_refusals() {
        let path = crate::temp_path("parallel-graph.jsonl");
        let p = path.to_str().unwrap();
        let cases = [
            "{\"t\":\"a\",\"d\":[\"x\"],\"graph\":{\"enc\":2}}\n{\"t\":\"b\"}\n{\"t\":\"c\",\"graph_end\":1}\n",
            "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\",\"d\":[\"b\",\"b\"]}\n{\"t\":\"a\",\"o\":[\"tset:x\"]}\n{\"t\":\"b\"}\n{\"t\":\"tset:x\",\"d\":[\"b\"],\"j\":1}\n",
            "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\",\"d\":[\"a\"]}\n",
            "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\",\"d\":[\"ghost\"]}\n",
            "{\"graph\":{\"enc\":2}}\n{\"t\":\"a\",\"d\":[\"ghost\"]}\n{\"t\":",
            "{\"t\":\"head-lost\"}\n",
        ];
        for body in cases {
            std::fs::write(&path, body).unwrap();
            for need_deps in [false, true] {
                for repair_cycles in [false, true] {
                    let opts = GraphLoadOpts {
                        need_deps,
                        quiet: true,
                        repair_cycles,
                        max_input_bytes: crate::parse::DEFAULT_MAX_INPUT_BYTES,
                    };
                    let expected = load_graph_with_workers(p, opts, || Ok(()), 0);
                    for workers in [2, 3, 4] {
                        let actual = load_graph_with_workers(p, opts, || Ok(()), workers);
                        match (&expected, actual) {
                            (Ok(a), Ok(mut b)) => {
                                b.load_ms = a.load_ms;
                                assert_eq!(a, &b);
                            }
                            (Err(a), Err(b)) => assert_eq!(format!("{a:#}"), format!("{b:#}")),
                            pair => panic!(
                                "full graph changed admission: {} vs {}",
                                pair.0.is_ok(),
                                pair.1.is_ok()
                            ),
                        }
                    }
                }
            }
        }
        std::fs::write(&path, cases[0]).expect("should write header/footer classification fixture");
        let graph = load_graph_with_workers(p, GraphLoadOpts::default(), || Ok(()), 0)
            .expect("should load the sole action row");
        assert_eq!(graph.targets.len(), 1);
        assert_eq!(&*graph.targets[0], "b");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn raw_batches_keep_oversized_and_unterminated_lines_intact() {
        let config = Config {
            workers: 2,
            bytes: 8,
        };
        let mut reader = Cursor::new(b"12345678901234567890\nx\ny\nabcdefgh\nunterminated");
        let first = read_batch(&mut reader, 0, Vec::new(), config, &|| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(first.bytes, b"12345678901234567890\n");
        // the target's worth of bytes ends inside the third of these lines
        let second = read_batch(&mut reader, 1, Vec::new(), config, &|| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(second.bytes, b"x\ny\nabcdefgh\n");
        assert_eq!(second.ordinal, 1);
        let third = read_batch(&mut reader, 2, Vec::new(), config, &|| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(third.bytes, b"unterminated");
        assert!(
            read_batch(&mut reader, 3, Vec::new(), config, &|| Ok(()))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_batch_ends_with_a_line_break_wherever_its_target_falls() {
        let body = b"a\n\nbb\r\n \nccc\ndddd\n";
        for bytes in 1..=body.len() + 1 {
            let config = Config { workers: 1, bytes };
            let mut reader = Cursor::new(body);
            let mut joined = Vec::new();
            let mut ordinal = 0;
            while let Some(batch) =
                read_batch(&mut reader, ordinal, Vec::new(), config, &|| Ok(())).unwrap()
            {
                assert_eq!(batch.ordinal, ordinal);
                assert_eq!(batch.bytes.last(), Some(&b'\n'), "target {bytes}");
                assert!(batch.bytes.len() >= bytes.min(body.len() - joined.len()));
                joined.extend_from_slice(&batch.bytes);
                ordinal += 1;
            }
            assert_eq!(joined, body, "target {bytes}");
        }
    }

    #[test]
    fn a_batch_is_read_into_the_room_of_one_that_was_parsed() {
        let config = Config {
            workers: 1,
            bytes: 64,
        };
        let mut reader = Cursor::new(b"first\nsecond\n");
        let mut room = Vec::with_capacity(4096);
        let before = room.as_ptr();
        room.clear();
        let batch = read_batch(&mut reader, 0, room, config, &|| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(batch.bytes, b"first\nsecond\n");
        assert_eq!(
            batch.bytes.as_ptr(),
            before,
            "the room given is the room used"
        );
        assert_eq!(batch.bytes.capacity(), 4096);

        // and the scan hands that room on: what a parsed batch gives back is empty, and as
        // large as the batch it held
        let names = SharedNames::new();
        let parsed = parse_batch(batch, &names, "room", true, &AtomicBool::new(false)).unwrap();
        assert!(parsed.spent.is_empty());
        assert_eq!(parsed.spent.as_ptr(), before);
        assert_eq!(parsed.spent.capacity(), 4096);
    }

    #[test]
    fn names_wait_for_a_map_that_another_worker_holds() {
        let names = SharedNames::new();
        let wanted: Vec<Arc<str>> = (0..2000).map(|i| Arc::from(format!("t{i}"))).collect();
        let held_map = NameIndex::map_among(&wanted[0], NameIndex::SPREAD);
        let in_held_map = wanted
            .iter()
            .filter(|name| NameIndex::map_among(name, NameIndex::SPREAD) == held_map)
            .count();
        assert!((1..2000).contains(&in_held_map));
        let (shared_ids, first_here) = std::thread::scope(|scope| {
            let held = names.maps[held_map].lock().unwrap();
            let adding = scope.spawn(|| names.add("held", 7, wanted.clone()));
            // every other map gets its names while this one is held
            let limit = Instant::now() + Duration::from_secs(30);
            while names.next.load(Ordering::Relaxed) < (2000 - in_held_map) as u64 {
                assert!(Instant::now() < limit, "the free maps were not taken first");
                std::thread::yield_now();
            }
            assert!(held.is_empty());
            assert!(!adding.is_finished());
            drop(held);
            adding.join().unwrap().unwrap()
        });
        assert!(first_here.iter().all(Option::is_some));
        let mut distinct = shared_ids.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct, (0..2000).collect::<Vec<u32>>());
        let index = names.into_index(&(0..2000).collect::<Vec<u32>>());
        for (name, shared) in wanted.iter().zip(&shared_ids) {
            assert_eq!(index.get(name), Some(*shared));
        }
    }

    #[test]
    fn a_failed_read_keeps_the_whole_lines_before_it_and_no_part_of_a_line() {
        for (body, whole) in [
            (&b"one\ntwo\npart"[..], &b"one\ntwo\n"[..]),
            (b"one\ntwo\n", b"one\ntwo\n"),
            (b"part", b""),
            (b"", b""),
        ] {
            for bytes in [1, 5, 64] {
                let config = Config { workers: 1, bytes };
                let mut reader = ErrorAtEnd(Cursor::new(body.to_vec()));
                let mut joined = Vec::new();
                let mut ordinal = 0;
                let failed = loop {
                    let batch = read_batch(&mut reader, ordinal, Vec::new(), config, &|| Ok(()))
                        .unwrap()
                        .expect("should end with the failed read, not with the end of the file");
                    joined.extend_from_slice(&batch.bytes);
                    ordinal += 1;
                    if let Some(error) = batch.read_error {
                        break error;
                    }
                };
                assert_eq!(failed.to_string(), "injected graph read failure");
                assert_eq!(joined, whole, "target {bytes}");
            }
        }
    }

    struct ErrorAtEnd(Cursor<Vec<u8>>);
    impl Read for ErrorAtEnd {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let buffer = self.fill_buf()?;
            let n = out.len().min(buffer.len());
            out[..n].copy_from_slice(&buffer[..n]);
            self.consume(n);
            Ok(n)
        }
    }
    impl BufRead for ErrorAtEnd {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            if self.0.position() as usize == self.0.get_ref().len() {
                Err(std::io::Error::other("injected graph read failure"))
            } else {
                self.0.fill_buf()
            }
        }
        fn consume(&mut self, n: usize) {
            self.0.consume(n);
        }
    }

    #[test]
    fn ordered_schema_failure_precedes_later_read_failure_and_partial_line_is_ignored() {
        for body in [
            "{\"graph\":{\"enc\":1}}\n{\"t\":\"later\"}\n",
            "{\"graph\":{\"enc\":2}}\n{\"t\":\"ok\"}\n",
            "{\"graph\":{\"enc\":2}}\n{\"graph\":{\"enc\":1}}",
        ] {
            let reader = || ErrorAtEnd(Cursor::new(body.as_bytes().to_vec()));
            let expected = scan_rows_serial(&mut reader(), "read-failure", true, &|| Ok(()))
                .err()
                .unwrap();
            for bytes in [1, 4096] {
                let actual = scan(
                    &mut reader(),
                    "read-failure",
                    true,
                    Config { workers: 4, bytes },
                    &|| Ok(()),
                )
                .err()
                .unwrap();
                assert_eq!(format!("{expected:#}"), format!("{actual:#}"));
            }
        }
    }

    #[test]
    fn out_of_order_workers_are_merged_in_input_order() {
        let second_finished = AtomicBool::new(false);
        let body = b"{\"graph\":{\"enc\":2}}\n{\"t\":\"second\"}\n{\"t\":\"third\"}\n";
        let got = scan_with_parser(
            &mut Cursor::new(body),
            "ordered",
            true,
            Config {
                workers: 2,
                bytes: 1,
            },
            &|| Ok(()),
            |raw, names, path, need_deps, stop| {
                if raw.bytes.starts_with(b"{\"graph\"") {
                    let limit = Instant::now() + Duration::from_secs(5);
                    while !second_finished.load(Ordering::Acquire) {
                        anyhow::ensure!(Instant::now() < limit, "second worker never ran");
                        std::thread::yield_now();
                    }
                    parse_batch(raw, names, path, need_deps, stop)
                } else {
                    let result = parse_batch(raw, names, path, need_deps, stop);
                    second_finished.store(true, Ordering::Release);
                    result
                }
            },
        )
        .unwrap();
        let expected =
            scan_rows_serial(&mut Cursor::new(body), "ordered", true, &|| Ok(())).unwrap();
        assert_eq!(shown(&expected), shown(&got));
    }

    /// Rows that name the same targets over and over, so that most names of a batch are
    /// already known from another one.
    fn rows_that_share_names(rows: usize) -> Vec<u8> {
        let mut body = b"{\"graph\":{\"enc\":2}}\n".to_vec();
        for row in 0..rows {
            let deps: Vec<String> = (0..row % 7)
                .map(|dep| format!("\"n{}\"", (row * 31 + dep * 17) % 97))
                .collect();
            let join = if row % 5 == 0 { ",\"j\":1" } else { "" };
            body.extend_from_slice(
                format!(
                    "{{\"t\":\"n{}\",\"d\":[{}]{join}}}\n",
                    row % 89,
                    deps.join(",")
                )
                .as_bytes(),
            );
        }
        body
    }

    #[test]
    fn a_graph_of_several_batches_of_the_real_size_is_the_graph_one_thread_scans() {
        // Two and a half batches of the size a load uses. Every batch names targets that the
        // others name too, and a few lines are not rows.
        let name = |i: usize| {
            format!(
                "cell//some/package{}:target{i} (cxx_compile file{i}.cpp)",
                i % 301
            )
        };
        let mut body = b"{\"graph\":{\"enc\":2}}\n".to_vec();
        let mut row = 0usize;
        while body.len() < 2 * BATCH_BYTES + BATCH_BYTES / 2 {
            let deps: Vec<String> = (0..row % 4)
                .map(|dep| format!("\"{}\"", name((row * 7919 + dep * 104_729) % 90_000)))
                .collect();
            if row % 5000 == 17 {
                body.extend_from_slice(b"{not a row\n");
            }
            if row % 7000 == 23 {
                body.extend_from_slice(
                    format!("{{\"t\":\"{}\",\"d\":[3]}}\n", name(row)).as_bytes(),
                );
            }
            body.extend_from_slice(
                format!("{{\"t\":\"{}\",\"d\":[{}]}}\n", name(row), deps.join(",")).as_bytes(),
            );
            row += 1;
        }
        let expected = scan_rows_serial(&mut Cursor::new(&body[..]), "real-size", true, &|| Ok(()))
            .expect("should scan the rows with one thread");
        assert!(expected.dropped_interior > 0 && expected.bad_rows > 0);
        for workers in [2, MAX_WORKERS] {
            let batches = AtomicUsize::new(0);
            let short = AtomicUsize::new(0);
            let got = scan_with_parser(
                &mut Cursor::new(&body[..]),
                "real-size",
                true,
                Config::new(workers),
                &|| Ok(()),
                |raw, names, path, need_deps, stop| {
                    batches.fetch_add(1, Ordering::Relaxed);
                    if raw.bytes.len() < BATCH_BYTES {
                        short.fetch_add(1, Ordering::Relaxed);
                    }
                    parse_batch(raw, names, path, need_deps, stop)
                },
            )
            .expect("should scan the rows with several threads");
            assert_eq!(batches.load(Ordering::Relaxed), 3, "workers {workers}");
            assert_eq!(
                short.load(Ordering::Relaxed),
                1,
                "only the last batch is short"
            );
            assert!(shown(&expected) == shown(&got), "workers {workers}");
        }
    }

    #[test]
    fn a_scan_goes_on_with_the_workers_that_could_be_started() {
        let body = rows_that_share_names(600);
        let expected =
            scan_rows_serial(&mut Cursor::new(&body[..]), "few-threads", true, &|| Ok(()))
                .expect("should scan the rows with one thread");
        let config = Config {
            workers: 4,
            bytes: 53,
        };
        let none_to_be_had = || std::io::Error::other("no thread to be had");
        for started in [1, 2, 3] {
            let used = Mutex::new(std::collections::BTreeSet::new());
            let got = scan_starting(
                &mut Cursor::new(&body[..]),
                "few-threads",
                true,
                config,
                &|| Ok(()),
                |raw, names, path, need_deps, stop| {
                    let worker = std::thread::current().name().map(str::to_owned);
                    used.lock().unwrap().extend(worker);
                    parse_batch(raw, names, path, need_deps, stop)
                },
                &|index| {
                    if index < started {
                        Ok(())
                    } else {
                        Err(none_to_be_had())
                    }
                },
            )
            .expect("should scan with the workers that did start");
            assert_eq!(shown(&expected), shown(&got), "started {started}");
            // every batch went to a worker that was started, and each of those had some
            let used: Vec<String> = used.into_inner().unwrap().into_iter().collect();
            let workers: Vec<String> = (0..started)
                .map(|index| format!("retrace-graph-{index}"))
                .collect();
            assert_eq!(used, workers);
        }
        // with no worker at all there is no scan
        let refused = scan_starting(
            &mut Cursor::new(&body[..]),
            "few-threads",
            true,
            config,
            &|| Ok(()),
            parse_batch,
            &|_| Err(none_to_be_had()),
        )
        .err()
        .expect("should refuse a scan that has no worker");
        assert_eq!(
            format!("{refused:#}"),
            "starting graph parser worker: no thread to be had"
        );
    }

    #[test]
    fn names_shared_by_many_batches_get_the_ids_of_a_scan_by_one_thread() {
        let body = rows_that_share_names(600);
        compare(&body, true);
        compare(&body, false);
    }

    #[test]
    fn a_name_that_a_later_batch_added_first_keeps_its_place_in_the_file() {
        let body = concat!(
            "{\"graph\":{\"enc\":2}}\n",
            "{\"t\":\"a\",\"d\":[\"x\",\"y\"]}\n",
            "{\"t\":\"b\",\"d\":[\"y\",\"x\",\"z\"]}\n",
            "{\"t\":\"x\",\"d\":[\"z\",\"a\"]}\n",
        );
        // Four batches of one line each, all under way at once; each adds its names only
        // once the batch after it has, so the names arrive in the reverse of their order.
        let added: Vec<AtomicBool> = (0..4).map(|_| AtomicBool::new(false)).collect();
        let got = scan_with_parser(
            &mut Cursor::new(body.as_bytes()),
            "reversed",
            true,
            Config {
                workers: 4,
                bytes: 1,
            },
            &|| Ok(()),
            |raw, names, path, need_deps, stop| {
                let ordinal = raw.ordinal as usize;
                let limit = Instant::now() + Duration::from_secs(5);
                while added
                    .get(ordinal + 1)
                    .is_some_and(|later| !later.load(Ordering::Acquire))
                {
                    anyhow::ensure!(Instant::now() < limit, "the batch after never ran");
                    std::thread::yield_now();
                }
                let result = parse_batch(raw, names, path, need_deps, stop);
                added[ordinal].store(true, Ordering::Release);
                result
            },
        )
        .expect("should scan batches whose names arrive in reverse");
        assert_eq!(
            got.it
                .targets
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<&str>>(),
            ["a", "x", "y", "b", "z"]
        );
        let expected =
            scan_rows_serial(&mut Cursor::new(body.as_bytes()), "reversed", true, &|| {
                Ok(())
            })
            .expect("should scan the same rows with one thread");
        assert_eq!(shown(&expected), shown(&got));
    }

    #[test]
    fn early_failure_cancellation_and_worker_error_close_all_endpoints() {
        let body = format!(
            "{{\"graph\":{{\"enc\":2}}}}\n{}",
            "{\"t\":\"a\"}\n".repeat(64)
        );
        let checks = Cell::new(0);
        let error = scan(
            &mut Cursor::new(body.as_bytes()),
            "cancel",
            true,
            Config {
                workers: 4,
                bytes: 1,
            },
            &|| {
                checks.set(checks.get() + 1);
                anyhow::ensure!(checks.get() < 12, "injected cancellation");
                Ok(())
            },
        )
        .err()
        .unwrap();
        assert_eq!(error.to_string(), "injected cancellation");
        let parsed = AtomicUsize::new(0);
        let failed = scan_with_parser(
            &mut Cursor::new(body.as_bytes()),
            "worker",
            true,
            Config {
                workers: 4,
                bytes: 1,
            },
            &|| Ok(()),
            |_, _, _, _, _| {
                parsed.fetch_add(1, Ordering::Relaxed);
                anyhow::bail!("injected parser failure")
            },
        )
        .err()
        .unwrap();
        assert_eq!(failed.to_string(), "injected parser failure");
        assert!(parsed.load(Ordering::Relaxed) > 0);
        let body = b"{\"graph\":{\"enc\":1}}\n{\"t\":\"later\"}\n";
        let failed = scan_with_parser(
            &mut Cursor::new(body),
            "earlier",
            true,
            Config {
                workers: 2,
                bytes: 1,
            },
            &|| Ok(()),
            |raw, names, path, need_deps, stop| {
                if raw.bytes.starts_with(b"{\"graph\"") {
                    parse_batch(raw, names, path, need_deps, stop)
                } else {
                    anyhow::bail!("later parser failure")
                }
            },
        )
        .err()
        .unwrap();
        assert!(failed.to_string().contains("header carries enc 1"));
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn unwinding_worker_panic_is_not_eof_or_a_replacement_for_an_earlier_refusal() {
        for enc in [1, 2] {
            let body = format!("{{\"graph\":{{\"enc\":{enc}}}}}\n{{\"t\":\"later\"}}\n");
            let error = scan_with_parser(
                &mut Cursor::new(body.as_bytes()),
                "worker-panic",
                true,
                Config {
                    workers: 2,
                    bytes: 1,
                },
                &|| Ok(()),
                |raw, names, path, need_deps, stop| {
                    if raw.bytes.starts_with(b"{\"graph\"") {
                        parse_batch(raw, names, path, need_deps, stop)
                    } else {
                        panic!("injected graph parser panic");
                    }
                },
            )
            .err()
            .unwrap();
            if enc == 1 {
                assert!(error.to_string().contains("header carries enc 1"));
            } else {
                assert!(error.to_string().contains("graph parser worker stopped"));
            }
        }
    }
}
