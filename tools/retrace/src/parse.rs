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
    /// The executor. Nothing here goes by it, but a row whose `kind` is no text has a
    /// malformed field: it is read again without the field, and the field is counted.
    #[serde(borrow, rename = "kind")]
    _kind: Option<Cow<'a, str>>,
    #[serde(borrow)]
    src: Option<Cow<'a, str>>,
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

/// The kinds that an action's category or name can say it is of, each as its place in
/// [`CLASS_NAMES`]. With [`CLASS_OTHER`] they are the kinds of thing built.
const OBJECT: u8 = 0;
const LIBRARY: u8 = 1;
const BINARY: u8 = 2;
const GENERATED: u8 = 3;
const SCRIPT: u8 = 4;
/// The class of the bar of an action that a cache served, whatever the action builds.
const CLASS_CACHE: u8 = 6;

/// The Buck2 categories whose kind is fixed, kind by kind in the order of the rule's lines.
/// They are looked up before the words of a category are read, so that `http_archive` is no
/// archive and `cuda_compile_prepare` compiles nothing.
pub(crate) const CATEGORY_KINDS: [(&str, u8); 24] = [
    // what a genrule makes, and what Buck2 fetches
    ("genrule", GENERATED),
    ("download_file", GENERATED),
    ("cas_artifact", GENERATED),
    ("http_archive", GENERATED),
    // what Buck2 does itself, with no command: it writes a file, copies one, or makes a
    // directory of links
    ("write", SCRIPT),
    ("write_json", SCRIPT),
    ("write_macros_to_file", SCRIPT),
    ("write_hmap", SCRIPT),
    ("copy", SCRIPT),
    ("symlinked_dir", SCRIPT),
    ("assembled_dir", SCRIPT),
    // Compilers whose category does not say that they compile. The Kotlin compiler has one
    // prefix that is joined to its name with no underscore. One link makes a single object.
    ("rustc", OBJECT),
    ("javac_and_jar", OBJECT),
    ("pre_dex", OBJECT),
    ("semanticdbkotlinc", OBJECT),
    ("ocaml_complete_obj_link", OBJECT),
    // The linker where it makes the interface of a shared library, and a shared library with
    // its symbols stripped. A link with no more to its category makes a shared library: the
    // link of an executable says what it links. One link makes a library of shaders.
    ("generate_shared_library_interface", LIBRARY),
    ("strip_shared_lib", LIBRARY),
    ("cxx_link", LIBRARY),
    ("apple_metallib_link", LIBRARY),
    // an executable with its symbols stripped
    ("strip_executable", BINARY),
    // what is written down for a compile, and compiles nothing
    ("cxx_compilation_database", CLASS_OTHER),
    ("filter_modules_precompile_argsfile", CLASS_OTHER),
    ("cuda_compile_prepare", CLASS_OTHER),
];

/// The categories of the Kotlin and the Java compiler, which also end the category of the
/// compiler where it makes only a library's interface: `source_only_abi_kotlincd_jar`.
const COMPILER_ENDINGS: [&str; 3] = ["kotlinc", "javacd_jar", "kotlincd_jar"];

/// The categories of the optimiser, over one object or over one member of an archive, which
/// also begin its category for one kind of link: `thin_lto_opt_object_rust_binary`. It makes
/// an object of either.
const OPTIMISER_BEGINNINGS: [&str; 2] = ["thin_lto_opt_object", "thin_lto_opt_archive"];

/// The words of a link's category that say that it makes a shared library.
const SHARED_LIBRARY_LINKS: [&str; 7] = [
    "shared",
    "link_group",
    "stub_library",
    "interface",
    "omnibus",
    "dynamic_thunk",
    "native_extension",
];

/// The endings of the file of a shared library.
const SHARED_LIBRARY_ENDINGS: [&str; 3] = [".so", ".dylib", ".dll"];

/// What the name of a link's action holds where the link's output is in an Apple framework.
const FRAMEWORK_DIRECTORY: &str = ".framework/";

/// Whether `category` is of a link: it is `link`, or has the word `link` after an
/// underscore, as `cxx_link` and `cxx_link_executable` have. `link_groups_extract_syms`,
/// which lists symbols, has the word at its start. `symlinked_dir` and
/// `static_archive_linker` have the letters and not the word.
fn is_link(category: &str) -> bool {
    category == "link" || category.split('_').skip(1).any(|word| word == "link")
}

/// Whether `category` has `words` as words of its own: with an underscore or an end of the
/// category on each side of them. `cxx_link_rust_shared` has `shared`, and
/// `cxx_link_unshared` has only its letters.
fn has_words(category: &str, words: &str) -> bool {
    category.match_indices(words).any(|(at, _)| {
        let (before, after) = (&category[..at], &category[at + words.len()..]);
        (before.is_empty() || before.ends_with('_')) && (after.is_empty() || after.starts_with('_'))
    })
}

/// Whether `name`, in small letters, holds the file of a shared library: an ending of such
/// a file at the end of the name or before a space, a closing bracket or a version (a dot
/// and a digit, as in `libx.so.1`), or the directory of a framework. The letters of an
/// ending inside a word are no file: `json.sorter` is none.
fn names_a_shared_library(name: &str) -> bool {
    let ends_a_file = |after: &str| {
        let mut rest = after.chars();
        match rest.next() {
            None | Some(' ' | ')') => true,
            Some('.') => rest.next().is_some_and(|digit| digit.is_ascii_digit()),
            Some(_) => false,
        }
    };
    name.contains(FRAMEWORK_DIRECTORY)
        || SHARED_LIBRARY_ENDINGS.iter().any(|ending| {
            name.match_indices(ending)
                .any(|(at, _)| ends_a_file(&name[at + ending.len()..]))
        })
}

/// What kind of thing an action builds, as its place in [`CLASS_NAMES`]: one of the six from
/// `object` to `other`. Everything that says what kind an action is asks here: the colour of
/// its bar on the timeline and the chip that names the colour, its detail, the tables and
/// `--json`. So they agree.
///
/// `category` is Buck2's category of the action, the `args.src` of its row, and it decides,
/// by the first line of the rule that fits it. A link is the one category that can leave
/// the kind open: it is a `library` where its category has a word that says that it makes a
/// shared library or `name` holds the file of one, and a `binary` otherwise. The words of
/// the rule are words: they are cut off by underscores. A category that is not known
/// here is `other`, whatever the action is called: a name holds a target and a file, and
/// their words say nothing of what the action does. Only a row with no category at all
/// goes by its name.
pub fn kind_of(category: &str, name: &str) -> u8 {
    if category.is_empty() {
        return kind_of_name(name);
    }
    let lowered;
    let category = if category.bytes().any(|b| b.is_ascii_uppercase()) {
        lowered = category.to_ascii_lowercase();
        lowered.as_str()
    } else {
        category
    };
    if let Some((_, kind)) = CATEGORY_KINDS.iter().find(|(known, _)| *known == category) {
        return *kind;
    }
    if category.starts_with("genrule_") {
        // a genrule that says what type of thing it generates
        GENERATED
    } else if COMPILER_ENDINGS.iter().any(|compiler| {
        let before = category.strip_suffix(compiler);
        before.is_some_and(|before| before.is_empty() || before.ends_with('_'))
    }) || OPTIMISER_BEGINNINGS.iter().any(|optimiser| {
        let after = category.strip_prefix(optimiser);
        after.is_some_and(|after| after.is_empty() || after.starts_with('_'))
    }) {
        OBJECT
    } else if is_link(category) {
        let shared = SHARED_LIBRARY_LINKS
            .iter()
            .any(|words| has_words(category, words))
            || names_a_shared_library(&name.to_ascii_lowercase());
        if shared { LIBRARY } else { BINARY }
    } else if category.contains("archive") {
        // a static library
        LIBRARY
    } else if category.contains("compile") {
        OBJECT
    } else {
        CLASS_OTHER
    }
}

/// [`kind_of`] as the name of the kind: what the tables and an action's detail call it.
pub fn kind_name(category: &str, name: &str) -> &'static str {
    CLASS_NAMES[usize::from(kind_of(category, name))]
}

/// The kind of an action whose row has no category, by the words and the suffix of its name.
fn kind_of_name(name: &str) -> u8 {
    let base = name.rsplit('/').next().unwrap_or(name);
    let last = base.rsplit(' ').next().unwrap_or(base);
    if last.ends_with(".o") || last.ends_with(".obj") || name.contains("compile") {
        OBJECT
    } else if last.ends_with(".a")
        || last.ends_with(".so")
        || last.ends_with(".dylib")
        || name.contains("library")
    {
        LIBRARY
    } else if name.contains("link") || name.contains("binary") {
        BINARY
    } else if name.contains("genrule")
        || name.contains("write")
        || name.contains("generated")
        || name.contains("symlink")
        || name.contains("copy")
    {
        GENERATED
    } else if last.ends_with(".sh") || last.ends_with(".py") || name.contains("script") {
        SCRIPT
    } else {
        CLASS_OTHER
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
        let (src, failed, hit) = match &r.args {
            Some(a) => (
                a.src.as_deref().unwrap_or_default(),
                a.failed.as_ref().and_then(|value| value.as_bool()) == Some(true)
                    || a.exit.unwrap_or(0) != 0
                    || a.sig.unwrap_or(0) != 0,
                a.cache.is_some(),
            ),
            None => ("", false, false),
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
            CLASS_COMMAND
        } else if hit {
            // A cache served it, whatever it builds: the one sign of that is the row's
            // `cache`, which the count of the cache hits goes by too.
            CLASS_CACHE
        } else {
            kind_of(src, name)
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
    // The clock of the timeline is the command's, from its start to its end, where the
    // trace has one run that says when it started and no bar starts before that. The end
    // is the run's, or that of the last bar where the run has none or a bar ends after it.
    // Any other trace is on the clock of its bars: from the earliest bar to the end of the
    // last. A time of a run that no bar could have is not a time of the command.
    let (origin, end) = match runs.as_slice() {
        [run] if run.start_us().is_some_and(|started| started <= min_ts) => {
            let ended = run.end_ts.filter(|ended| *ended <= MAX_TIMESTAMP_US);
            (run.ts, ended.map_or(max_end, |ended| ended.max(max_end)))
        }
        _ => (min_ts, max_end),
    };
    let mut busy = 0i64;
    let mut n_failed = 0;
    let mut n_hits = 0;
    let mut class_count = [0usize; CLASS_NAMES.len()];
    let mut class_time = [0i64; CLASS_NAMES.len()];
    for a in &mut acts {
        a.ts -= origin;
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
        at_once: layout.at_once,
        span: end - origin,
        t0_abs: origin,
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
                // the one run, from its start to its end
                assert_eq!(trace.span, 100);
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
        // The timeline is the command's: from the start of its run, 100 us before its first
        // action, to the end of its run, 500 us after its last action ends.
        assert_eq!(tr.t0_abs, 1_000_000);
        assert_eq!(tr.span, 1_500);
        assert_eq!(tr.origin(), crate::types::Origin::Command);
        let actions = tr.acts.iter().filter(|act| act.flags & F_NOT_RECIPE == 0);
        assert_eq!(actions.map(|act| act.ts).min(), Some(100));
        assert_eq!(tr.n_hits, 1);
        assert_eq!(tr.n_failed, 1);
        assert_eq!(tr.busy, 1_800); // all rows, phases included
        // cache-hit action classed "cache" via kind, the others via their categories: the
        // genrule, the compiler, and a phase, which is of no kind
        assert_eq!(tr.class_count[6], 1);
        assert_eq!(tr.class_count[3], 1);
        assert_eq!(tr.class_count[0], 1);
        assert_eq!(tr.class_count[5], 1);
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
        assert_eq!((actions.at_once, actions.span_us), (1, 100));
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
        // of the class of the command's own work, whatever the name of the file that was sent
        assert_eq!((wait.color, sent.color), (CLASS_COMMAND, CLASS_COMMAND));
        assert_eq!(CLASS_NAMES[CLASS_COMMAND as usize], "command");
        assert_eq!(tr.class_count[CLASS_COMMAND as usize], 2);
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
            (actions.actions, actions.at_once, actions.span_us),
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
    fn a_row_with_no_category_goes_by_its_name() {
        assert_eq!(kind_of("", "z (cxx_link)"), BINARY);
        assert_eq!(kind_of("", "w (genrule)"), GENERATED);
        assert_eq!(kind_of("", "y.o (cxx_compile)"), OBJECT);
        // suffix rules look at the LAST space-separated token
        assert_eq!(kind_of("", "libx.a"), LIBRARY);
        assert_eq!(kind_of("", "out/run.sh"), SCRIPT);
        assert_eq!(kind_of("", "y (rustc emit)"), CLASS_OTHER);
        assert_eq!(kind_name("", "mystery"), "other");
    }

    #[test]
    fn the_kinds_are_the_classes_of_their_names() {
        for (kind, name) in [
            (OBJECT, "object"),
            (LIBRARY, "library"),
            (BINARY, "binary"),
            (GENERATED, "generated"),
            (SCRIPT, "script"),
            (CLASS_OTHER, "other"),
            (CLASS_CACHE, "cache"),
            (CLASS_TEST, "test"),
            (CLASS_COMMAND, "command"),
        ] {
            assert_eq!(CLASS_NAMES[usize::from(kind)], name);
        }
    }

    /// Every line of the rule. Each category is tried under a name that has the words that a
    /// name is read by where there is no category: none of them counts.
    #[test]
    fn the_category_of_an_action_says_what_kind_it_is_whatever_it_is_called() {
        let kinds = [
            // the categories whose kind is fixed, each with its kind written out
            ("genrule", "generated"),
            ("download_file", "generated"),
            ("cas_artifact", "generated"),
            ("http_archive", "generated"),
            ("write", "script"),
            ("write_json", "script"),
            ("write_macros_to_file", "script"),
            ("write_hmap", "script"),
            ("copy", "script"),
            ("symlinked_dir", "script"),
            ("assembled_dir", "script"),
            ("rustc", "object"),
            ("javac_and_jar", "object"),
            ("pre_dex", "object"),
            ("semanticdbkotlinc", "object"),
            ("ocaml_complete_obj_link", "object"),
            ("generate_shared_library_interface", "library"),
            ("strip_shared_lib", "library"),
            ("cxx_link", "library"),
            ("apple_metallib_link", "library"),
            ("strip_executable", "binary"),
            ("cxx_compilation_database", "other"),
            ("filter_modules_precompile_argsfile", "other"),
            ("cuda_compile_prepare", "other"),
            // a genrule that says what it is of, whatever that is
            ("genrule_x", "generated"),
            ("genrule_compile_x", "generated"),
            // the Kotlin and the Java compiler, and what ends with an underscore and one
            ("kotlinc", "object"),
            ("ksp_kotlinc", "object"),
            ("javacd_jar", "object"),
            ("kotlincd_jar", "object"),
            ("source_only_abi_kotlincd_jar", "object"),
            ("source_abi_javacd_jar", "object"),
            // the letters of a compiler at the end of another word: no compiler
            ("notkotlinc", "other"),
            ("x_notjavacd_jar", "other"),
            ("x_notkotlincd_jar", "other"),
            // the optimiser makes an object, of a member of an archive too
            ("thin_lto_opt_object", "object"),
            ("thin_lto_opt_object_x", "object"),
            ("thin_lto_opt_archive_x", "object"),
            ("thin_lto_opt_objects", "other"),
            ("thin_lto_opt_archived_x", "library"),
            // a link is of a binary, unless its category says a shared library
            ("link", "binary"),
            ("cxx_link_executable", "binary"),
            ("go_link", "binary"),
            ("thin_lto_link_x", "binary"),
            ("cxx_link_archive_x", "binary"),
            ("cxx_link_rust_shared", "library"),
            ("ocaml_shared_link", "library"),
            ("cxx_link_link_group", "library"),
            ("cxx_link_stub_library", "library"),
            ("cxx_link_interface", "library"),
            ("cxx_link_dummy_omnibus", "library"),
            ("cxx_link_omnibus_root", "library"),
            ("cxx_link_swift_dynamic_thunk", "library"),
            ("cxx_link_native_extension", "library"),
            // the letters of such a word inside another word say nothing
            ("cxx_link_unshared", "binary"),
            ("cxx_link_link_groups", "binary"),
            ("cxx_link_stub_library2", "binary"),
            ("cxx_link_interfaces", "binary"),
            ("cxx_link_omnibuses", "binary"),
            ("cxx_link_dynamic_thunks", "binary"),
            ("cxx_link_native_extensions", "binary"),
            // the word `link` at the start of a category, or its letters: no link
            ("link_groups_extract_syms", "other"),
            ("link_tree", "other"),
            ("relinker_unrelinked_exports", "other"),
            ("rust_shared_library_symlinks", "other"),
            // an archive is a static library, and what is called its linker links nothing
            ("archive", "library"),
            ("archive_thin", "library"),
            ("static_archive_linker", "library"),
            ("c_compile", "object"),
            ("cxx_compile", "object"),
            ("cxx_modules_precompile", "object"),
            // a category that is not known is of no kind
            ("generate_hmap", "other"),
            ("strip_debug", "other"),
            ("strip_type_declarations", "other"),
            ("cxx_compilation_database_merge", "other"),
            // a category in capitals is the same category
            ("CXX_COMPILE", "object"),
            ("Write", "script"),
        ];
        for (category, kind) in kinds {
            let name = format!("a_library_compile_script ({category} generated/binary.py)");
            assert_eq!(kind_name(category, &name), kind, "{name}");
        }
        for (category, _) in CATEGORY_KINDS {
            assert!(
                kinds
                    .iter()
                    .any(|(written_out, _)| *written_out == category),
                "the kind of {category} should be written out here"
            );
        }
        // Names as buck2 gives them. A compiler links nothing, though its name has the word.
        // A link with no more to its category makes a shared library, whatever it is called.
        for (category, name, kind) in [
            ("rustc", "retrace_lib (rustc metadata [pic])", "object"),
            ("rustc", "ref-cast-build (rustc link [pic])", "object"),
            ("c_compile", "protobuf (c_compile linker/link.c)", "object"),
            ("cxx_link", "z (cxx_link)", "library"),
            ("cxx_link", "LLVMDemangle (cxx_link)", "library"),
            (
                "link_groups_extract_syms",
                "t (link_groups_extract_syms t.so)",
                "other",
            ),
        ] {
            assert_eq!(kind_name(category, name), kind, "{name}");
        }
        // A link whose category does not say what it makes is of a library where its name
        // holds the file of a shared one: an ending of such a file at the end of the name,
        // or before a space, a closing bracket or a version; or the directory of a framework.
        let link = "cxx_link_executable";
        for file in [
            "libz.so (cxx_link_executable)",
            "LIBZ.SO (cxx_link_executable)",
            "t (cxx_link_executable t.so)",
            "t (cxx_link_executable t.dylib)",
            "t (cxx_link_executable t.dll)",
            "t (cxx_link_executable libt.so.1)",
            "t (cxx_link_executable libt.so.1.2.3)",
            "t (cxx_link_executable T.framework/T)",
            "t (cxx_link_executable) libt.so",
        ] {
            assert_eq!(kind_name(link, file), "library", "{file}");
        }
        // The letters of an ending inside a word, or before anything else, are no file.
        for no_file in [
            "z (cxx_link_executable)",
            "json.sorter (cxx_link_executable)",
            "resolve.sol (cxx_link_executable resolve)",
            "t (cxx_link_executable a.solution)",
            "t (cxx_link_executable foo.sock)",
            "t (cxx_link_executable x.dllimport)",
            "t (cxx_link_executable x.dylibs)",
            "t (cxx_link_executable libt.so.debug)",
            "t (cxx_link_executable libt.so.)",
            "t (cxx_link_executable my.sol/tool)",
            "t (cxx_link_executable T.framework)",
        ] {
            assert_eq!(kind_name(link, no_file), "binary", "{no_file}");
        }
    }

    /// The rows of the table in the contract's section on what kind an action is: the words
    /// of each row's two cells, less what is in brackets. What a row says in brackets is an
    /// example or an explanation and no part of the rule, so the table can name there what
    /// a line does not fit.
    ///
    /// The section is read by its lines. The contract is in the program as the checkout has
    /// it, and a checkout on Windows ends each line in two characters.
    fn rows_of_the_rule(contract: &str) -> Vec<(String, String)> {
        fn less_what_is_in_brackets(cell: &str) -> String {
            let mut kept = String::new();
            let mut open = 0;
            for letter in cell.chars() {
                match letter {
                    '(' => open += 1,
                    ')' => open -= 1,
                    _ if open == 0 => kept.push(letter),
                    _ => {}
                }
            }
            // a bracket takes the space before it with it
            kept.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .replace(" ,", ",")
                .replace(" ;", ";")
        }
        let mut section = contract
            .lines()
            .skip_while(|line| *line != "## What kind an action is")
            .skip(1)
            .take_while(|line| !line.starts_with("## "))
            .peekable();
        assert!(
            section.peek().is_some(),
            "the contract should have the section"
        );
        section
            .filter(|line| line.starts_with("| ") && !line.starts_with("| A category"))
            .filter_map(|line| line.trim_matches('|').split_once(" | "))
            .map(|(category, kind)| {
                (
                    less_what_is_in_brackets(category),
                    less_what_is_in_brackets(kind),
                )
            })
            .collect()
    }

    /// The table is read from the contract whichever way its lines end: with one character,
    /// or with the two of a checkout on Windows.
    #[test]
    fn the_rule_is_read_from_a_contract_whose_lines_end_as_windows_ends_them() {
        let contract = include_str!("../docs/contract.md");
        let rows = rows_of_the_rule(contract);
        assert!(!rows.is_empty());
        let ended_in_one = contract.replace("\r\n", "\n");
        let ended_in_two = ended_in_one.replace('\n', "\r\n");
        assert_ne!(ended_in_one, ended_in_two);
        assert_eq!(rows_of_the_rule(&ended_in_one), rows);
        assert_eq!(rows_of_the_rule(&ended_in_two), rows);
    }

    /// The contract tells a reader the rule in a table. The table is the rule: it has the
    /// lines of the rule in their order, each in the words that are written here from the
    /// lists of the code. So a row that is moved, a name that is left out and an ending
    /// that is said to be the whole of a category are all seen.
    #[test]
    fn the_contract_has_the_rule_as_the_code_has_it() {
        // `a`, `b` or `c`
        fn listed(names: &[&str]) -> String {
            let names: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
            match names.split_last() {
                Some((last, rest)) if !rest.is_empty() => {
                    format!("{} or {last}", rest.join(", "))
                }
                _ => names.concat(),
            }
        }
        // The table of the code has its categories kind by kind, in the order of the rows.
        let mut kinds: Vec<u8> = CATEGORY_KINDS.iter().map(|(_, kind)| *kind).collect();
        kinds.dedup();
        assert_eq!(
            kinds,
            [GENERATED, SCRIPT, OBJECT, LIBRARY, BINARY, CLASS_OTHER]
        );
        let fixed = |kind: u8| {
            let names: Vec<&str> = CATEGORY_KINDS
                .iter()
                .filter(|(_, of)| *of == kind)
                .map(|(category, _)| *category)
                .collect();
            format!("is {}", listed(&names))
        };
        let row = |category: String, kind: &str| (category, kind.to_owned());
        let rule = [
            row(
                format!("{}, or starts with `genrule_`", fixed(GENERATED)),
                "`generated`",
            ),
            row(fixed(SCRIPT), "`script`"),
            row(
                format!(
                    "{}; is {}, or ends with an underscore and one of them; is {}, or starts \
                     with one of them and an underscore",
                    fixed(OBJECT),
                    listed(&COMPILER_ENDINGS),
                    listed(&OPTIMISER_BEGINNINGS),
                ),
                "`object`",
            ),
            row(fixed(LIBRARY), "`library`"),
            row(fixed(BINARY), "`binary`"),
            row(fixed(CLASS_OTHER), "`other`"),
            row(
                "is a link: it is `link`, or has the word `link` after an underscore".to_owned(),
                &format!(
                    "`library` where the category has the word {}, or the action's name has \
                     {} at its end or before a space, a closing bracket or a version, or has \
                     `{FRAMEWORK_DIRECTORY}` in it; `binary` otherwise",
                    listed(&SHARED_LIBRARY_LINKS),
                    listed(&SHARED_LIBRARY_ENDINGS),
                ),
            ),
            row("has `archive` in it".to_owned(), "`library`"),
            row("has `compile` in it".to_owned(), "`object`"),
            row("is anything else".to_owned(), "`other`"),
        ];
        let contract = rows_of_the_rule(include_str!("../docs/contract.md"));
        for (nth, (said, held)) in contract.iter().zip(&rule).enumerate() {
            assert_eq!(said, held, "row {} of the contract's table", nth + 1);
        }
        assert_eq!(contract.len(), rule.len());
    }

    /// A row whose executor is no text keeps its bar. Nothing here goes by the executor,
    /// but the field is read, so that one that is not of its type is counted among the
    /// malformed fields as any other is.
    #[test]
    fn a_row_whose_executor_is_no_text_keeps_its_bar_and_is_counted() {
        let rows = [
            r#"{"ph":"X","cat":"recipe","name":"lib (rustc)","ts":0,"dur":10,"args":{"src":"rustc","kind":7}}"#,
            r#"{"ph":"X","cat":"recipe","name":"bin (rustc)","ts":0,"dur":10,"args":{"src":"rustc","kind":"local"}}"#,
        ];
        let (path, _scratch) = tmp_file(
            "executor-trace.json",
            &format!("[\n{}\n]\n", rows.join(",\n")),
        );
        let tr = parse(&path).expect("should parse a trace with an executor that is no text");
        assert_eq!(tr.acts.len(), 2);
        assert!(tr.acts.iter().all(|act| act.color == OBJECT));
        assert_eq!(tr.health.rejected_fields, 1, "{:?}", tr.health.warnings);
    }

    #[test]
    fn a_bar_is_of_the_class_that_the_category_of_its_row_says() {
        let row = |cat: &str, name: &str, args: &str| {
            format!(
                "{{\"ph\":\"X\",\"cat\":\"{cat}\",\"name\":\"{name}\",\"ts\":0,\
                 \"dur\":10,\"args\":{{{args}}}}}"
            )
        };
        // the name of the row of each action, what its `args` hold, and the class of its bar
        let actions = [
            // the action that a person saw grey on the timeline and `object` in its detail
            ("lib (rustc metadata [pic])", r#""src":"rustc""#, OBJECT),
            ("a_library (write link.txt)", r#""src":"write""#, SCRIPT),
            ("libx.a (archive)", r#""src":"archive""#, LIBRARY),
            // A cache served it: the bar says so, whatever the action builds and whichever
            // cache it was. The sign of that is the row's `cache`, not its executor.
            (
                "cached (rustc emit)",
                r#""src":"rustc","cache":{}"#,
                CLASS_CACHE,
            ),
            (
                "ran (rustc emit)",
                r#""src":"rustc","kind":"action_cache""#,
                OBJECT,
            ),
            // no category: the name
            ("out/libx.a", r#""kind":"local""#, LIBRARY),
            // a category that is no text is none: the name, and the field is counted
            ("out/run.sh", r#""src":7"#, SCRIPT),
        ];
        // a test and a step of the command are of their own classes, whatever their rows say
        let others = [
            ("test", "a_test (test: 2 cases)", CLASS_TEST),
            ("command", "install: send libx.so", CLASS_COMMAND),
        ];
        let text = actions
            .iter()
            .map(|(name, args, _)| row("recipe", name, args))
            .chain(
                others
                    .iter()
                    .map(|(cat, name, _)| row(cat, name, r#""src":"cxx_link","cache":{}"#)),
            )
            .collect::<Vec<_>>()
            .join(",\n");
        let (path, _scratch) = tmp_file("classes-trace.json", &format!("[\n{text}\n]\n"));
        let tr = parse(&path).expect("should parse a trace of rows with categories");
        let classes = actions
            .iter()
            .map(|(name, _, class)| (name, class))
            .chain(others.iter().map(|(_, name, class)| (name, class)));
        for (name, class) in classes {
            let act = tr
                .acts
                .iter()
                .find(|act| tr.names[act.name as usize] == *name)
                .expect("should have a row of each name");
            assert_eq!(act.color, *class, "{name}");
        }
        assert_eq!(tr.acts.len(), actions.len() + others.len());
        assert_eq!(tr.health.rejected_fields, 1, "{:?}", tr.health.warnings);
        // the bars of the actions that are `cache` are those that are counted as cache hits
        for act in tr.acts.iter().filter(|act| act.flags & F_NOT_RECIPE == 0) {
            assert_eq!(act.color == CLASS_CACHE, act.flags & F_CACHE_HIT != 0);
        }
        assert_eq!(tr.n_hits, 1);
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

    /// What the footer of a run says of the tests of its command, of buck2's memory-pressure
    /// scheduler and of the rows of the command's own work is an object each. Anything
    /// else under one of those keys is ignored, and the run says nothing of it.
    #[test]
    fn a_footer_says_of_tests_holds_and_steps_only_what_is_an_object() {
        use serde_json::json;
        let read = |key: &str, said: serde_json::Value| {
            let mut rows = profile_trace_rows();
            rows[2]["args"][key] = said;
            let mut trace = parse_profile_rows(&rows, 1);
            let run = trace.runs.remove(0);
            match key {
                "tests" => run.tests,
                "guard" => run.guard,
                _ => run.steps,
            }
        };
        for key in ["tests", "guard", "steps"] {
            let footer = json!({"rows": 3, "left_out": 0});
            assert_eq!(read(key, footer.clone()), Some(footer), "{key}");
            assert_eq!(read(key, json!({})), Some(json!({})), "{key}");
            for other in [
                json!(5),
                json!("three"),
                json!([1, 2]),
                json!(null),
                json!(true),
            ] {
                assert_eq!(read(key, other.clone()), None, "{key}: {other}");
            }
        }
    }

    /// The count of the summary line is of the build: the most of the selected run's
    /// actions that were there at one time. A test that keeps an action out of a lane puts
    /// the actions in more lanes, and the count is what it is without the test.
    #[test]
    fn the_summary_counts_the_most_actions_at_one_time_whatever_lanes_they_are_in() {
        use serde_json::json;
        let bar = |run: &str, cat: &str, ts: i64, dur: i64| json!({"ph":"X","cat":cat,"name":format!("{cat} of {run}"),"ts":ts,"dur":dur,"args":{"run":run}});
        let lanes_of_actions = |trace: &Trace| {
            let actions = trace
                .acts
                .iter()
                .filter(|act| act.flags & F_NOT_RECIPE == 0);
            let mut lanes: Vec<u32> = actions.map(|act| act.lane).collect();
            lanes.sort_unstable();
            lanes.dedup();
            lanes.len()
        };
        // two actions, one after the other, and a test at a time of the first
        let build = [bar("a", "recipe", 0, 10), bar("a", "recipe", 20, 10)];
        let alone = parse_profile_rows(&build, 1);
        assert_eq!(
            (
                lanes_of_actions(&alone),
                alone.selected_summary(None).at_once
            ),
            (1, 1)
        );
        let tested = [build[0].clone(), build[1].clone(), bar("a", "test", 5, 3)];
        let tested = parse_profile_rows(&tested, 1);
        assert_eq!(lanes_of_actions(&tested), 2);
        assert_eq!(tested.selected_summary(None).at_once, 1);
        assert_eq!(tested.selected_summary(Some("a")).at_once, 1);

        // Two runs in one trace: three actions at one time, two of them of the first run
        // and one of the second. A run that the trace does not have has none.
        let two = [
            bar("a", "recipe", 0, 10),
            bar("a", "recipe", 5, 10),
            bar("b", "recipe", 0, 10),
            bar("b", "recipe", 20, 5),
        ];
        let two = parse_profile_rows(&two, 1);
        let at_once = |run: Option<&str>| {
            let summary = two.selected_summary(run);
            (summary.actions, summary.at_once)
        };
        assert_eq!(at_once(None), (4, 3));
        assert_eq!(at_once(Some("a")), (2, 2));
        assert_eq!(at_once(Some("b")), (2, 1));
        assert_eq!(at_once(Some("c")), (0, 0));
    }

    /// The timeline is the command, from its start to its end, where the trace says them:
    /// zero on its clock is the start of the command. A trace that does not say when its one
    /// command started is on the clock of its bars, which starts with the earliest of them.
    /// So is one whose command has a bar before its start.
    #[test]
    fn the_clock_of_the_timeline_is_the_commands_where_the_trace_says_its_start() {
        use serde_json::json;

        use crate::types::Origin;
        let start = |run: &str, ts: i64| json!({"ph":"M","cat":"run","name":"run_start","ts":ts,"args":{"run":run}});
        let end = |run: &str, ts: i64| json!({"ph":"M","cat":"run","name":"run_end","ts":ts,"args":{"run":run,"exit":0}});
        let bar = |run: &str, ts: i64, dur: i64| json!({"ph":"X","name":"action","ts":ts,"dur":dur,"args":{"run":run}});
        // what the trace of `rows` has: the time of zero on its clock, how long its axis is,
        // what the window tells the start of a row from, and where its bars start on the
        // clock
        let read = |rows: &[serde_json::Value]| {
            let trace = parse_profile_rows(rows, 1);
            let mut starts: Vec<i64> = trace.acts.iter().map(|act| act.ts).collect();
            starts.sort_unstable();
            (trace.t0_abs, trace.span, trace.origin(), starts)
        };

        // One run that says its start and its end: the command, from 100 to 200. Its bars
        // are 10 and 60 into it, and the time before the first and after the last is blank.
        let whole = [
            start("a", 100),
            bar("a", 110, 10),
            bar("a", 160, 20),
            end("a", 200),
        ];
        assert_eq!(read(&whole), (100, 100, Origin::Command, vec![10, 60]));
        // the rows in any order of the file
        let shuffled = [
            bar("a", 160, 20),
            end("a", 200),
            bar("a", 110, 10),
            start("a", 100),
        ];
        assert_eq!(read(&shuffled), read(&whole));
        // a bar that starts as the command does
        let at_once = [start("a", 100), bar("a", 100, 10), end("a", 200)];
        assert_eq!(read(&at_once), (100, 100, Origin::Command, vec![0]));
        // A start at the first of all times is none: a log with no start time in its
        // header was once converted so. The trace is on the clock of its bars.
        let first = [start("a", 0), bar("a", 10, 10), end("a", 100)];
        assert_eq!(read(&first), (10, 10, Origin::FirstBar, vec![0]));

        // No end of the run, as a log that is cut short has it: from the start of the
        // command to the end of its last bar.
        let torn = [start("a", 100), bar("a", 110, 10), bar("a", 160, 20)];
        assert_eq!(read(&torn), (100, 80, Origin::Command, vec![10, 60]));
        // a bar that is still there after the run's end is on the axis all the same
        let outlasts = [
            start("a", 100),
            bar("a", 110, 10),
            bar("a", 160, 70),
            end("a", 200),
        ];
        assert_eq!(read(&outlasts), (100, 130, Origin::Command, vec![10, 60]));
        // an end that is before the start, and so before every bar, lengthens nothing
        let backwards = [
            start("a", 100),
            bar("a", 110, 10),
            bar("a", 160, 20),
            end("a", 50),
        ];
        assert_eq!(read(&backwards), (100, 80, Origin::Command, vec![10, 60]));
        // and neither does an end at a time that no bar could have
        let never = [
            start("a", 100),
            bar("a", 110, 10),
            bar("a", 160, 20),
            end("a", i64::MAX),
        ];
        assert_eq!(read(&never), (100, 80, Origin::Command, vec![10, 60]));
        let latest = [
            start("a", 100),
            bar("a", 110, 10),
            end("a", MAX_TIMESTAMP_US),
        ];
        assert_eq!(
            read(&latest),
            (100, MAX_TIMESTAMP_US - 100, Origin::Command, vec![10])
        );

        // From the earliest bar to the end of the last: a trace with no start of a run,
        let no_start = [bar("a", 110, 10), bar("a", 160, 20), end("a", 200)];
        assert_eq!(read(&no_start), (110, 70, Origin::FirstBar, vec![0, 50]));
        // one with no run at all,
        let no_run = [bar("a", 110, 10), bar("a", 160, 20)];
        assert_eq!(read(&no_run), (110, 70, Origin::FirstBar, vec![0, 50]));
        // one with several runs, of which a row is told from the start of its own,
        let several = [
            start("a", 100),
            bar("a", 110, 10),
            end("a", 200),
            start("b", 300),
            bar("b", 310, 10),
            end("b", 400),
        ];
        assert_eq!(
            read(&several),
            (110, 210, Origin::SelectedRun, vec![0, 200])
        );
        // one with a bar before the start of its run,
        let early = [
            start("a", 100),
            bar("a", 90, 10),
            bar("a", 160, 20),
            end("a", 200),
        ];
        assert_eq!(read(&early), (90, 90, Origin::Command, vec![0, 70]));
        // and one whose run starts at a time that no bar could have: that is no start.
        let before_time = [
            start("a", -5),
            bar("a", 110, 10),
            bar("a", 160, 20),
            end("a", 200),
        ];
        assert_eq!(read(&before_time), (110, 70, Origin::FirstBar, vec![0, 50]));
        let lowest = [start("a", i64::MIN), bar("a", 110, 10), end("a", 200)];
        assert_eq!(read(&lowest), (110, 10, Origin::FirstBar, vec![0]));

        // What the start of a row is told from is the time that the words name: the start
        // of the command where the run says one, and else the start of the first bar. A
        // run with an end and no start does not say one, and neither does one that starts
        // at the first of all times.
        let told_from = |rows: &[serde_json::Value], run: Option<&str>| {
            parse_profile_rows(rows, 1).run_origin_us(run)
        };
        assert_eq!(told_from(&whole, None), 100);
        assert_eq!(told_from(&early, None), 100);
        for (rows, first_bar) in [
            (&no_start[..], 110),
            (&no_run[..], 110),
            (&first[..], 10),
            (&before_time[..], 110),
        ] {
            assert_eq!(told_from(rows, None), first_bar);
            assert_eq!(told_from(rows, Some("a")), first_bar);
        }
        assert_eq!(told_from(&several, Some("a")), 100);
        assert_eq!(told_from(&several, Some("b")), 300);
        // so the second bar of a run with an end and no start is told from the first
        const S: i64 = 1_000_000;
        let no_start = [
            bar("a", 1_700_000_000 * S, 5 * S),
            bar("a", 1_700_000_003 * S, 5 * S),
            end("a", 1_700_000_010 * S),
        ];
        let trace = parse_profile_rows(&no_start, 1);
        let from = trace.t0_abs - trace.run_origin_us(None);
        let said: Vec<String> = trace
            .acts
            .iter()
            .map(|act| crate::detail::bar_took(act.ts + from, act.dur, trace.origin()))
            .collect();
        assert_eq!(
            said,
            [
                "started with the first bar, took 5.0 s",
                "started 3.0 s after the first bar, took 5.0 s"
            ]
        );

        // the contract says what the start of a command is, and what is no start
        for contract in crate::with_each_line_end(include_str!("../docs/contract.md")) {
            let contract = contract.split_whitespace().collect::<Vec<_>>().join(" ");
            for said in [
                "A log from before Buck2 wrote that time has none: its command then starts \
                 with the first event of the log, the first thing that the log has, and \
                 `run_start` has that time.",
                "A `run_start` at the first of all times, or before it, is no start",
                "the first bar where the trace does not say when its command started",
            ] {
                assert!(contract.contains(said), "docs/contract.md: {said}");
            }
        }

        // a command with no bar has no timeline, and no clock of one
        let bare = [start("a", 100), end("a", 200)];
        assert_eq!(read(&bare), (0, 0, Origin::Command, vec![]));
    }
}
