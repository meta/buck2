/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The conversion of an event log, kept as one file: `<Command ID>.retrace`.
//!
//! The file is a header and then its parts, one after another with nothing between:
//!
//! | Part | Holds | Form |
//! |---|---|---|
//! | header | the format, what the conversion is of, the file's length, where each part is | JSON, padded with spaces to 1024 bytes |
//! | store | what each action ran: an execution store, its own header first | as [`crate::execution`] writes one |
//! | rows | the rows of the trace, as a trace file holds them | JSON, a row a line |
//! | table | the per-action table of the analyses, in chunks of rows | `bincode`, a value a chunk |
//! | trace | the tables of the trace, less its runs | `bincode` |
//! | graph | the graph's header line and its tables; absent where the log holds no graph | `bincode` |
//! | note | what the conversion had to say, and which log it is of | JSON |
//!
//! What was chosen, and why:
//!
//! - **One block says it all.** The list of the parts is in the header, not at the end of
//!   the file: one read tells where everything is. The header is written last, over the
//!   room left for it, and the file gets its name by one rename, so a file that has its
//!   name is whole.
//! - **A file that is not the file that was written is refused.** The header says how long
//!   the file is: a shorter file is cut, and any other length is a change. Each part that
//!   is decoded whole (table, trace, graph, note) has its BLAKE3 hash in the header, and
//!   is held to it before a byte of it is decoded: `bincode` does not describe itself, so
//!   changed bytes would be read as other numbers. The rows that are not rows of actions
//!   are read whole at every open and say what the build was: they are held to a hash in
//!   the header too. The store and the rows of actions are not hashed: they are most of
//!   the file and are read a record at a time, when one is asked for, and hashing
//!   gigabytes at every open is what keeping the tables is there to avoid.
//! - **The rows are found as in a trace file.** An action's row is where its `Act::off`
//!   says, counted from the start of the rows, so every reader of one row reads on. The
//!   runs are not kept twice: they are read again from the rows that are not rows of
//!   actions, which are found as the gaps between those that are.
//! - **The table's chunks are as the converter makes them**: each holds its rows' entries
//!   and its own two tables of names, so a thread can encode a chunk without knowing the
//!   others. They follow one another and are read from the first to the last: the table is
//!   wanted whole or not at all, so there is no index of them.
//! - **Numbers are of variable length**, but for the graph's two tables of IDs, which take
//!   four bytes each: most IDs of a large graph would take five.
//! - **Structs with no optional keys only.** What is kept in `bincode` is tables of
//!   numbers, flags and names. The header rows of a run, the command profile and the
//!   graph's header skip what is empty, which `bincode` cannot hold: they stay the JSON
//!   they are.
//!
//! [`FORMAT`] is raised with every change to this layout, and to any struct kept in
//! `bincode`: a test holds a small file to its bytes.

use std::fs::File;
use std::io;
use std::io::BufRead as _;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::FileExt as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
#[cfg(windows)]
use std::os::windows::fs::FileExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Context as _;
use serde::Deserialize;
use serde::Serialize;

use crate::analyses;
use crate::analyses::ChunkForAnalyses;
use crate::analyses::Extras;
use crate::analyses::ExtrasFromChunks;
use crate::analyses::SavedChunk;
use crate::execution::DetailReader;
use crate::execution::DetailWriter;
use crate::execution::StoreInfo;
use crate::graph::Graph;
use crate::graph::SavedGraph;
use crate::ingest::Staged;
use crate::parse;
use crate::types::Act;
use crate::types::AtOnce;
use crate::types::Band;
use crate::types::CLASS_NAMES;
use crate::types::Health;
use crate::types::Lane;
use crate::types::Trace;
use crate::types::TraceSource;

/// The format of the file. A file of another format is refused.
pub const FORMAT: u32 = 5;
const HEADER_BYTES: u64 = 1024;
const BUFFER_BYTES: usize = 1 << 20;
/// The action rows of one chunk of a table that is written from memory: as many as the
/// converter makes at a time.
const CHUNK_ROWS: usize = 256;
const VARIABLE: bincode::config::Configuration = bincode::config::standard();
const NOT_THESE_ROWS: &str = "the rows of the trace's actions are not the rows that were written";

/// What follows the Command ID in the name of a conversion file.
const EXTENSION: &str = "retrace";

/// Whether `path` is named as a conversion file is: `<Command ID>.retrace`.
pub fn is_named(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == EXTENSION)
}

/// Refuses `file` where its rows are more bytes than `max` allows; a `max` of 0 allows any.
/// The rows are the text of the build: what a limit on the size of an input is held
/// against, as it is for a trace file.
pub(crate) fn check_rows_bytes(file: &Conversion, max: u64) -> anyhow::Result<()> {
    let bytes = file.rows_bytes();
    anyhow::ensure!(
        max == 0 || bytes <= max,
        "{}: the rows of this conversion are {bytes} bytes, over the {max} byte input cap; pass \
         --max-input-bytes=N (0 = uncapped) if this is really the file you mean",
        file.path()
    );
    Ok(())
}

/// Integers at their full width, for the graph's two tables of IDs.
fn fixed() -> impl bincode::config::Config {
    VARIABLE.with_fixed_int_encoding()
}

/// What a conversion file is the conversion of.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Of {
    /// The version of the converter that made it. A file of another version is refused.
    pub conversion_version: u32,
    /// The Command ID of the build.
    pub run: String,
    /// The conversion's stamp, as the header row of the run has it.
    pub capture: String,
    /// Whether the build's phases were converted as well as its actions.
    pub phases: bool,
}

/// What a conversion had to say, and which event log it is of: what the cache has to know
/// of a conversion besides its header, and what a list of conversions shows of it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Note {
    /// The event log: where it is, and which file it was when it was converted.
    pub log: serde_json::Value,
    /// The command line of the build, the program's name first. Empty where the log does
    /// not say.
    pub command_line: Vec<String>,
    pub status_lines: Vec<String>,
    pub warnings: Vec<String>,
    /// How the build ended: one of `crate::types::Outcome::as_str`.
    pub outcome: String,
    /// The state of the dependency capture: `crate::types::CaptureState::to_json`.
    pub dep_capture: serde_json::Value,
}

/// Where a part is in the file and, for a part that is decoded whole, the BLAKE3 hash of
/// its bytes. The rows have the hash of those of them that are not rows of actions, one
/// after another.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Part {
    at: u64,
    len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hash: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Header {
    retrace_conversion: u32,
    of: Of,
    /// How long the file is.
    bytes: u64,
    store: Part,
    rows: Part,
    table: Part,
    trace: Part,
    graph: Option<Part>,
    note: Part,
}

/// The tables of a trace as the file keeps them: `acts`, `names`, `lanes`, `bands` with
/// `at_once`, `dirs`, `whys`, `run_ids`, `span`, `t0_abs`, `busy`, `n_failed`, `n_hits`,
/// `class_count`, `class_time`, and of its health the warnings and the counts of dropped
/// lines, rejected fields and runs with no end.
type SavedTrace = (
    Vec<Act>,
    Vec<String>,
    Vec<Lane>,
    (Vec<Band>, AtOnce),
    Vec<String>,
    Vec<String>,
    Vec<String>,
    i64,
    i64,
    i64,
    usize,
    usize,
    [usize; CLASS_NAMES.len()],
    [i64; CLASS_NAMES.len()],
    (Vec<String>, usize, usize, usize),
);

/// Counts and hashes what is written through it.
struct Hashed<W> {
    to: W,
    hasher: blake3::Hasher,
    bytes: u64,
}

impl<W: Write> Write for Hashed<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.to.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

/// Reads `left` bytes of a file from `at` on, by position: several can read one open file
/// at once, and none moves where another reads.
struct PartReader<'a> {
    file: &'a File,
    at: u64,
    left: u64,
}

impl Read for PartReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let most = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        #[cfg(unix)]
        let read = self.file.read_at(&mut buf[..most], self.at)?;
        #[cfg(windows)]
        let read = self.file.seek_read(&mut buf[..most], self.at)?;
        self.at += read as u64;
        self.left -= read as u64;
        Ok(read)
    }
}

/// A new file that only its owner can read, to write and to read back.
fn new_file(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

/// Where, among the `len` bytes of rows that `trace` was read from, the rows are that are
/// not rows of actions: each stretch of them as where it starts and how long it is. They
/// are what lies between the rows of the actions, before the first and after the last.
fn other_rows(trace: &Trace, len: u64) -> anyhow::Result<Vec<(u64, u64)>> {
    let mut in_row_order = vec![u32::MAX; trace.acts.len()];
    for (at, act) in trace.acts.iter().enumerate() {
        *in_row_order
            .get_mut(act.seq as usize)
            .context(NOT_THESE_ROWS)? = at as u32;
    }
    let mut others = Vec::new();
    let mut end = 0;
    for at in in_row_order {
        let act = trace.acts.get(at as usize).context(NOT_THESE_ROWS)?;
        anyhow::ensure!(act.len != 0 && act.off >= end, NOT_THESE_ROWS);
        if act.off > end {
            others.push((end, act.off - end));
        }
        end = act.off + u64::from(act.len);
    }
    anyhow::ensure!(end <= len, NOT_THESE_ROWS);
    if end < len {
        others.push((end, len - end));
    }
    Ok(others)
}

/// The text of `stretches` of the rows that start `rows_at` bytes into `file`, one after
/// another.
fn text_of(file: &File, rows_at: u64, stretches: &[(u64, u64)]) -> io::Result<Vec<u8>> {
    let mut text = Vec::new();
    for &(at, left) in stretches {
        let at = rows_at + at;
        PartReader { file, at, left }.read_to_end(&mut text)?;
    }
    Ok(text)
}

/// A chunk of a per-action table as the file keeps it, for [`Writer::table_chunk`].
pub(crate) fn chunk_bytes(chunk: &ChunkForAnalyses) -> anyhow::Result<Vec<u8>> {
    Ok(bincode::encode_to_vec(chunk.saved(), VARIABLE)?)
}

/// A conversion file while it is written, under a staging name beside its own. Its parts are
/// given in the order of the file: the store; the rows, and the chunks of the table as the
/// rows are made; the tables of the trace; those of the graph; and with the note the file
/// gets its name. Dropped before that, it leaves nothing behind.
pub struct Writer {
    staged: Staged,
    file: File,
    /// How long the file is so far, which is where its next part starts.
    at: u64,
    store: Part,
    rows: Part,
    table: Part,
    trace: Part,
    graph: Option<Part>,
    /// The chunks of the table, kept beside the file until its rows are all written.
    spool: Option<(Staged, File)>,
}

impl Writer {
    /// Starts the file that is to be published at `publish_at`.
    pub fn create(publish_at: &Path) -> anyhow::Result<Self> {
        let staged = Staged::beside(publish_at.to_owned());
        let mut file = new_file(&staged.write_to)?;
        file.write_all(&[b' '; HEADER_BYTES as usize])?;
        Ok(Self {
            staged,
            file,
            at: HEADER_BYTES,
            store: Part {
                at: HEADER_BYTES,
                ..Part::default()
            },
            rows: Part::default(),
            table: Part::default(),
            trace: Part::default(),
            graph: None,
            spool: None,
        })
    }

    /// Where the file is once it is published.
    pub(crate) fn publish_at(&self) -> &Path {
        &self.staged.publish_at
    }

    /// The writer of the store, which is the first part. Once it has finished, what it
    /// gave is handed to [`Self::stored`]. A file can do without a store.
    pub fn store(&mut self) -> anyhow::Result<DetailWriter> {
        anyhow::ensure!(
            self.at == HEADER_BYTES,
            "the store is the first part of a conversion file"
        );
        DetailWriter::in_part(self.file.try_clone()?)
    }

    /// Takes the store that the writer of [`Self::store`] finished as `info`.
    pub fn stored(&mut self, info: &StoreInfo) -> anyhow::Result<()> {
        let end = self.file.stream_position()?;
        anyhow::ensure!(
            self.at == HEADER_BYTES && end == HEADER_BYTES + info.bytes,
            "the store is not what was written after the header"
        );
        self.store.len = info.bytes;
        self.at = end;
        Ok(())
    }

    /// Adds `text` to the rows, and says where among them it starts.
    pub fn rows(&mut self, text: &[u8]) -> anyhow::Result<u64> {
        anyhow::ensure!(
            self.trace.len == 0,
            "the rows come before the trace's tables"
        );
        self.file.write_all(text)?;
        let place = self.rows.len;
        self.rows.len += text.len() as u64;
        self.at += text.len() as u64;
        Ok(place)
    }

    /// Adds a chunk of the per-action table, as [`chunk_bytes`] made it. The chunks are
    /// given in the order of their rows.
    pub fn table_chunk(&mut self, chunk: &[u8]) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.trace.len == 0,
            "the table's chunks come before the trace's tables"
        );
        let (_, spool) = match &mut self.spool {
            Some(spool) => spool,
            None => {
                let name = self.staged.publish_at.with_extension("retrace-table");
                let staged = Staged::beside(name);
                let file = new_file(&staged.write_to)?;
                self.spool.insert((staged, file))
            }
        };
        Ok(spool.write_all(chunk)?)
    }

    /// Adds the whole of `table`, the per-action table of `trace`, once the rows that
    /// `trace` was read from have all been given to [`Self::rows`].
    pub fn table(&mut self, table: &Extras, trace: &Trace) -> anyhow::Result<()> {
        anyhow::ensure!(
            table.source_error.is_none() && table.args.len() == trace.acts.len(),
            "the table is not that of the trace"
        );
        // by a file of its own: where this one writes next is not to move
        let rows = File::open(&self.staged.write_to)?;
        let rows_at = self.at - self.rows.len;
        let others = text_of(&rows, rows_at, &other_rows(trace, self.rows.len)?)?;
        for chunk in table.chunks(trace, CHUNK_ROWS, &others) {
            self.table_chunk(&chunk_bytes(&chunk)?)?;
        }
        Ok(())
    }

    /// Ends the rows, and writes after them the table's chunks and the tables of `trace`,
    /// the trace of those rows.
    pub fn trace(&mut self, trace: &Trace) -> anyhow::Result<()> {
        anyhow::ensure!(self.trace.len == 0, "the trace's tables are written once");
        let others = other_rows(trace, self.rows.len)?;
        self.rows.at = self.at - self.rows.len;
        // The rows that are not rows of actions are held to a hash. They are read by a
        // file of its own: where this one writes next is not to move.
        let rows = File::open(&self.staged.write_to)?;
        let others = text_of(&rows, self.rows.at, &others)?;
        self.rows.hash = Some(blake3::hash(&others).to_hex().to_string());
        let spool = self.spool.take();
        self.table = self.part(|to| {
            if let Some((_staged, mut chunks)) = spool {
                chunks.seek(SeekFrom::Start(0))?;
                io::copy(&mut chunks, to)?;
            }
            Ok(())
        })?;
        self.trace = self.part(|to| {
            let health = &trace.health;
            let tables = (
                &trace.acts,
                &trace.names,
                &trace.lanes,
                (&trace.bands, &trace.at_once),
                &trace.dirs,
                &trace.whys,
                &trace.run_ids,
                trace.span,
                trace.t0_abs,
                trace.busy,
                trace.n_failed,
                trace.n_hits,
                trace.class_count,
                trace.class_time,
                (
                    &health.warnings,
                    health.dropped,
                    health.rejected_fields,
                    health.unended,
                ),
            );
            bincode::encode_into_std_write(tables, to, VARIABLE)?;
            Ok(())
        })?;
        Ok(())
    }

    /// Writes the tables of `graph`, whose rows came with the header line `header`. The
    /// conversion of a log that holds no graph has none.
    pub fn graph(&mut self, header: &[u8], graph: &Graph) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.trace.len != 0 && self.graph.is_none(),
            "the graph's tables are written once, after the trace's"
        );
        let part = self.part(|to| {
            bincode::encode_into_std_write((header, graph.saved()), to, VARIABLE)?;
            bincode::encode_into_std_write((&graph.pred_off, &graph.preds), to, fixed())?;
            Ok(())
        })?;
        self.graph = Some(part);
        Ok(())
    }

    /// Writes the note and the headers, and gives the file its name, which is returned.
    /// `of` is what the store, if there is one, and the file say they are the conversion of.
    pub fn publish(mut self, of: &Of, note: &Note) -> anyhow::Result<PathBuf> {
        anyhow::ensure!(
            self.trace.len != 0,
            "a conversion file has the tables of its trace"
        );
        let note = self.part(|to| Ok(serde_json::to_writer(to, note)?))?;
        if self.store.len != 0 {
            let info = StoreInfo {
                bytes: self.store.len,
            };
            let header = crate::execution::header(&of.run, &of.capture, &info)?;
            self.file.seek(SeekFrom::Start(self.store.at))?;
            self.file.write_all(&header)?;
        }
        let header = Header {
            retrace_conversion: FORMAT,
            of: of.clone(),
            bytes: self.at,
            store: self.store,
            rows: self.rows,
            table: self.table,
            trace: self.trace,
            graph: self.graph,
            note,
        };
        let mut raw = serde_json::to_vec(&header)?;
        anyhow::ensure!(
            raw.len() < HEADER_BYTES as usize,
            "the header of the conversion file is too large"
        );
        raw.resize(HEADER_BYTES as usize, b' ');
        raw[HEADER_BYTES as usize - 1] = b'\n';
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&raw)?;
        drop(self.file);
        self.staged.publish()
    }

    /// Writes the next part, which is decoded whole, with `write`.
    fn part(
        &mut self,
        write: impl FnOnce(&mut BufWriter<Hashed<&mut File>>) -> anyhow::Result<()>,
    ) -> anyhow::Result<Part> {
        let hashed = Hashed {
            to: &mut self.file,
            hasher: blake3::Hasher::new(),
            bytes: 0,
        };
        let mut to = BufWriter::with_capacity(BUFFER_BYTES, hashed);
        write(&mut to)?;
        let Hashed { hasher, bytes, .. } = to.into_inner().map_err(|error| error.into_error())?;
        let part = Part {
            at: self.at,
            len: bytes,
            hash: Some(hasher.finalize().to_hex().to_string()),
        };
        self.at += bytes;
        Ok(part)
    }
}

/// A conversion file that was opened and is, as far as its header says, the file that was
/// written. Each part is read on its own, and several can be read at once.
#[derive(Debug)]
pub struct Conversion {
    path: String,
    file: File,
    header: Header,
}

/// A build as a conversion file holds it.
pub struct Build {
    pub trace: Trace,
    /// The graph, with its cycles where it has any: whether to refuse them is the caller's
    /// to say. `None` where it was not asked for, and where the file has none.
    pub graph: Option<Graph>,
    /// The per-action table, where it was asked for.
    pub table: Option<Extras>,
}

impl Conversion {
    /// Opens the file at `path`. It is refused, with a sentence that says which, if it is
    /// not a conversion file, is of another format, was made by another version of the
    /// converter than `conversion_version`, is cut short, or was changed.
    pub fn open(path: &Path, conversion_version: u32) -> anyhow::Result<Self> {
        Self::open_of(path, Some(conversion_version))
    }

    /// What the conversion at `path` had to say, whichever version of the converter made
    /// it: a note is the same in all of them.
    pub fn note_at(path: &Path) -> anyhow::Result<Note> {
        Self::open_of(path, None)?.note()
    }

    /// [`Self::open`], for a file that any version of the converter may have made where
    /// `conversion_version` names none.
    fn open_of(path: &Path, conversion_version: Option<u32>) -> anyhow::Result<Self> {
        let name = path.display().to_string();
        let file = File::open(path).with_context(|| format!("open {name}"))?;
        let bytes = file
            .metadata()
            .with_context(|| format!("stat {name}"))?
            .len();
        let mut raw = [0; HEADER_BYTES as usize];
        let whole = PartReader {
            file: &file,
            at: 0,
            left: HEADER_BYTES,
        }
        .read_exact(&mut raw);
        let header = whole
            .ok()
            .and_then(|()| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .filter(|header| header["retrace_conversion"].is_u64())
            .with_context(|| {
                format!(
                    "{name}: this is not a conversion that retrace keeps: it does not begin \
                     with the header of one"
                )
            })?;
        let format = &header["retrace_conversion"];
        anyhow::ensure!(
            *format == FORMAT,
            "{name}: this conversion is kept in format {format}, and this retrace reads format \
             {FORMAT}: another version of retrace wrote it"
        );
        let header: Header = serde_json::from_value(header)
            .with_context(|| format!("{name}: the header of this conversion cannot be read"))?;
        let made_by = header.of.conversion_version;
        if let Some(conversion_version) = conversion_version {
            anyhow::ensure!(
                made_by == conversion_version,
                "{name}: this conversion was made by version {made_by} of the converter, and \
                 this retrace converts as version {conversion_version}: the log has to be \
                 converted again"
            );
        }
        anyhow::ensure!(
            bytes >= header.bytes,
            "{name}: this conversion is cut short: it is {bytes} bytes long, and was {} when \
             it was written",
            header.bytes
        );
        // The parts follow the header and one another, up to the end of the file.
        let parts = [
            Some(&header.store),
            Some(&header.rows),
            Some(&header.table),
            Some(&header.trace),
            header.graph.as_ref(),
            Some(&header.note),
        ];
        let end = parts
            .into_iter()
            .flatten()
            .try_fold(HEADER_BYTES, |at, part| {
                at.checked_add(part.len).filter(|_| part.at == at)
            });
        anyhow::ensure!(
            end == Some(bytes) && bytes == header.bytes,
            "{name}: this conversion was changed after it was written: its parts are not \
             where its header says"
        );
        Ok(Self {
            path: name,
            file,
            header,
        })
    }

    /// What the file is the conversion of.
    pub fn of(&self) -> &Of {
        &self.header.of
    }

    /// The file's path, as it was opened.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// How long the rows are: the length of the trace file that they once were.
    pub fn rows_bytes(&self) -> u64 {
        self.header.rows.len
    }

    /// The rows of the trace as text: what a trace file of them holds.
    pub fn rows_text(&self) -> anyhow::Result<Vec<u8>> {
        let rows = &self.header.rows;
        Ok(text_of(&self.file, rows.at, &[(0, rows.len)])?)
    }

    /// Where the rows of the file's trace are read again: what a trace of this file has for
    /// its source.
    pub(crate) fn rows_source(self: &Arc<Self>) -> anyhow::Result<TraceSource> {
        let rows = &self.header.rows;
        let file = self.file.try_clone()?;
        Ok(TraceSource::part(self.clone(), file, rows.at, rows.len)?)
    }

    /// The store as it is in the file: its header, and then the records of what each action
    /// ran.
    #[cfg(test)]
    pub(crate) fn store_bytes(&self) -> Vec<u8> {
        let store = &self.header.store;
        text_of(&self.file, store.at, &[(0, store.len)]).expect("should read the store")
    }

    /// Reads the build that the file holds: the tables of its trace and then, where `table`
    /// asks for it, its per-action table, while a thread of its own reads the tables of its
    /// graph, where `graph` asks for it. `cancel` is asked now and then whether to give up.
    pub fn build(
        self: &Arc<Self>,
        graph: bool,
        table: bool,
        cancel: &dyn Fn() -> bool,
    ) -> anyhow::Result<Build> {
        std::thread::scope(|scope| {
            let reading = match graph {
                true => {
                    let apart = std::thread::Builder::new().name("retrace-graph".to_owned());
                    Some(apart.spawn_scoped(scope, || self.graph())?)
                }
                false => None,
            };
            let trace = self.trace()?;
            let table = match table {
                true => Some(self.table(&trace, cancel)?),
                false => None,
            };
            let graph = match reading {
                Some(reading) => reading.join().map_err(|_| {
                    anyhow::anyhow!("{}: the thread that read the graph panicked", self.path)
                })??,
                None => None,
            };
            Ok(Build {
                trace,
                graph,
                table,
            })
        })
    }

    /// A reader of `part`, which is decoded whole, once its bytes are seen to be the bytes
    /// that were written. `what` names the part in a refusal.
    fn whole(&self, part: &Part, what: &str) -> anyhow::Result<BufReader<PartReader<'_>>> {
        let reader = || PartReader {
            file: &self.file,
            at: part.at,
            left: part.len,
        };
        let mut hasher = blake3::Hasher::new();
        let mut from = reader();
        let mut block = vec![0; BUFFER_BYTES];
        loop {
            let read = from.read(&mut block)?;
            if read == 0 {
                break;
            }
            hasher.update(&block[..read]);
        }
        self.as_written(part, hasher.finalize(), what)?;
        Ok(BufReader::with_capacity(BUFFER_BYTES, reader()))
    }

    /// Refuses `what`, bytes of `part` that hash to `hash`, unless that is the hash the
    /// header has for them: they are then not the bytes that were written.
    fn as_written(&self, part: &Part, hash: blake3::Hash, what: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            part.hash.as_deref() == Some(hash.to_hex().as_str()),
            "{}: this conversion was changed after it was written: the bytes of {what} are \
             not those that were written",
            self.path
        );
        Ok(())
    }

    /// The text of the rows that are not rows of the actions of `trace`, once it is seen
    /// to be the text that was written.
    fn other_rows(&self, trace: &Trace) -> anyhow::Result<Vec<u8>> {
        let rows = &self.header.rows;
        let others = text_of(&self.file, rows.at, &other_rows(trace, rows.len)?)?;
        let what = "the rows that are not rows of actions";
        self.as_written(rows, blake3::hash(&others), what)?;
        Ok(others)
    }

    /// What the conversion had to say.
    pub fn note(&self) -> anyhow::Result<Note> {
        let from = self.whole(&self.header.note, "the note")?;
        serde_json::from_reader(from).with_context(|| format!("{}: read the note", self.path))
    }

    /// The reader of the store, which the file's rows refer to.
    pub fn store(&self) -> anyhow::Result<DetailReader> {
        let Of { run, capture, .. } = &self.header.of;
        let info = StoreInfo {
            bytes: self.header.store.len,
        };
        self.store_of(run, capture, &info)
    }

    /// The reader of the store, for rows that say they are of the run `run` of the
    /// conversion stamped `capture`, and that their store is `info`.
    pub(crate) fn store_of(
        &self,
        run: &str,
        capture: &str,
        info: &StoreInfo,
    ) -> anyhow::Result<DetailReader> {
        let Part { at, len, .. } = self.header.store;
        DetailReader::open_part(self.file.try_clone()?, (at, len), run, capture, info)
    }

    /// The trace. Its rows are read from the file by their places, as from a trace file,
    /// and its runs are read again from their rows. What each of its actions ran, and its
    /// per-action table, are read from the file too.
    pub fn trace(self: &Arc<Self>) -> anyhow::Result<Trace> {
        let started = Instant::now();
        let mut from = self.whole(&self.header.trace, "the tables of the trace")?;
        let saved: SavedTrace = bincode::decode_from_std_read(&mut from, VARIABLE)
            .with_context(|| format!("{}: read the tables of the trace", self.path))?;
        let (
            acts,
            names,
            lanes,
            (bands, at_once),
            dirs,
            whys,
            run_ids,
            span,
            t0_abs,
            busy,
            n_failed,
            n_hits,
            class_count,
            class_time,
            (warnings, dropped, rejected_fields, unended),
        ) = saved;
        let mut trace = Trace {
            path: self.path.clone(),
            source: self.rows_source()?,
            acts,
            names,
            lanes,
            at_once,
            span,
            t0_abs,
            busy,
            n_failed,
            n_hits,
            class_count,
            class_time,
            runs: Vec::new(),
            health: Health {
                warnings,
                dropped,
                rejected_fields,
                graph_warning: None,
                unended,
            },
            parse_ms: 0,
            index_ms: 0,
            dirs,
            whys,
            run_ids,
            bands,
        };
        // By what reads the runs of a trace from its text: a trace of the rows that are not
        // rows of actions has the runs of the whole.
        let others = self.other_rows(&trace)?;
        let mut read = parse::RowsRead::default();
        read.take(&others, 0, vec![parse::rows_of(&others)]);
        let of_others =
            parse::trace_of_unwritten_rows(&self.path, read, Vec::new(), 0, &|| Ok(()))?;
        trace.runs = of_others.runs;
        trace.parse_ms = started.elapsed().as_millis();
        Ok(trace)
    }

    /// The per-action table of `trace`, which is the trace of this file. `cancel` is asked
    /// before each chunk whether to give up.
    pub fn table(&self, trace: &Trace, cancel: &dyn Fn() -> bool) -> anyhow::Result<Extras> {
        let mut table = ExtrasFromChunks::new(trace.acts.len());
        table.take(analyses::chunk_for_analyses(&self.other_rows(trace)?));
        let mut chunks = self.whole(&self.header.table, "the per-action table")?;
        while !chunks.fill_buf()?.is_empty() {
            anyhow::ensure!(!cancel(), "analysis cancelled");
            let chunk = bincode::decode_from_std_read::<SavedChunk, _, _>(&mut chunks, VARIABLE)
                .ok()
                .and_then(ChunkForAnalyses::of_saved)
                .with_context(|| format!("{}: read the per-action table", self.path))?;
            table.take(chunk);
        }
        Ok(table.finish(trace))
    }

    /// The graph, where the file has one. A graph with cycles comes back as it was
    /// written: whether to refuse it is the caller's to say.
    pub fn graph(&self) -> anyhow::Result<Option<Graph>> {
        let Some(part) = &self.header.graph else {
            return Ok(None);
        };
        let started = Instant::now();
        let mut from = self.whole(part, "the tables of the graph")?;
        let read = || format!("{}: read the tables of the graph", self.path);
        let (header, saved): (Vec<u8>, SavedGraph) =
            bincode::decode_from_std_read(&mut from, VARIABLE).with_context(read)?;
        let dependencies = bincode::decode_from_std_read(&mut from, fixed()).with_context(read)?;
        Graph::of_saved(&self.path, &header, saved, dependencies, started).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::GraphLoadOpts;
    use crate::graph::Rows;
    use crate::ingest::Source;
    use crate::ingest::testlog;

    /// The version of the converter that the files of these tests say made them.
    const VERSION: u32 = 30;

    /// Loads the build whose rows are in `trace_file`, with the graph of `graph_file` if
    /// that is a graph, as the readers of those files load it. Writes the conversion file
    /// of the build at `to`, with the store of `store_file`, and holds what the file gives
    /// back to what went in. Says whether a graph went in.
    fn goes_through(
        trace_file: &Path,
        graph_file: Option<&Path>,
        store_file: Option<&Path>,
        to: &Path,
    ) -> bool {
        let name = trace_file.display().to_string();
        let mut trace = parse::parse(&name).expect("should read the trace");
        let table = analyses::load_extras(&trace);
        let opts = GraphLoadOpts {
            repair_cycles: true,
        };
        let graph_text = graph_file.map(|file| std::fs::read(file).unwrap());
        let mut graph = graph_file.and_then(|file| {
            crate::graph::load_graph_opts(&file.display().to_string(), &opts).ok()
        });
        let rows = std::fs::read(trace_file).unwrap();
        let store = store_file.map(|file| std::fs::read(file).unwrap());
        let run = trace.runs.first();
        let of = Of {
            conversion_version: VERSION,
            run: run.map(|run| run.run.clone()).unwrap_or_default(),
            capture: run.and_then(|run| run.capture.clone()).unwrap_or_default(),
            phases: false,
        };
        let note = Note {
            log: serde_json::json!({"trace_id": of.run}),
            command_line: run.and_then(|run| run.argv.clone()).into_iter().collect(),
            status_lines: vec!["retrace: converted".to_owned()],
            warnings: trace.health.warnings.clone(),
            outcome: "unknown".to_owned(),
            dep_capture: serde_json::json!({"state": "not-enabled"}),
        };

        let mut writer = Writer::create(to).unwrap();
        if let Some(store) = &store {
            let mut details = writer.store().unwrap();
            details.write_all(&store[512..]).unwrap();
            writer.stored(&details.finish().unwrap()).unwrap();
        }
        let (first, rest) = rows.split_at(rows.len() / 2);
        assert_eq!(writer.rows(first).unwrap(), 0);
        assert_eq!(writer.rows(rest).unwrap(), first.len() as u64);
        writer.table(&table, &trace).unwrap();
        writer.trace(&trace).unwrap();
        if let (Some(graph), Some(text)) = (&graph, &graph_text) {
            let header = text
                .split(|byte| *byte == b'\n')
                .find(|line| line.windows(7).any(|key| key == b"\"graph\""))
                .expect("a graph that loads has a header line");
            writer.graph(header, graph).unwrap();
        }
        assert_eq!(writer.publish(&of, &note).unwrap(), to);
        let left: Vec<_> = std::fs::read_dir(to.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.unwrap().file_name().into_string().ok())
            .filter(|name| name.ends_with(".partial"))
            .collect();
        assert!(left.is_empty(), "{name}: staging files are left: {left:?}");

        let kept = Arc::new(Conversion::open(to, VERSION).unwrap());
        assert_eq!(kept.of(), &of);
        assert_eq!(kept.note().unwrap(), note);
        // the two parts that are a file of today each, byte for byte
        let bytes = std::fs::read(to).unwrap();
        let part = |part: &Part| &bytes[part.at as usize..(part.at + part.len) as usize];
        assert!(part(&kept.header.rows) == rows, "{name}: the rows");
        match &store {
            Some(store) => {
                assert!(part(&kept.header.store) == store, "{name}: the store");
                kept.store().expect("should open the store");
            }
            None => assert!(
                kept.store().is_err(),
                "{name}: a store that was not written"
            ),
        }

        let mut back = kept.trace().unwrap();
        // the rows are read to their end and no further, where the file goes on
        let mut read = Vec::new();
        back.source_reader()
            .unwrap()
            .read_to_end(&mut read)
            .unwrap();
        assert!(read == rows, "{name}: the rows, read to their end");
        let row = |trace: &Trace, act: &Act| {
            let mut row = vec![0; act.len as usize];
            let mut from = trace.source_reader().unwrap();
            from.seek(SeekFrom::Start(act.off)).unwrap();
            from.read_exact(&mut row).unwrap();
            row
        };
        for (was, is) in trace.acts.iter().zip(&back.acts) {
            assert!(
                row(&trace, was) == row(&back, is),
                "{name}: an action's row"
            );
        }
        let table_back = kept.table(&back, &|| false).unwrap();
        // what no two loads give alike: where the rows are read from, and how long it took
        for trace in [&mut trace, &mut back] {
            trace.path = String::new();
            trace.source = TraceSource::kept(Vec::new());
            (trace.parse_ms, trace.index_ms) = (0, 0);
        }
        assert_eq!(format!("{back:#?}"), format!("{trace:#?}"), "{name}: trace");
        let shown = |table: &Extras| {
            format!(
                "{:#?}",
                (
                    &table.args,
                    &table.srcs,
                    &table.labels,
                    &table.ty,
                    &table.meta,
                    table.unmatched,
                    table.rejected_fields,
                    &table.source_error,
                )
            )
        };
        assert_eq!(shown(&table_back), shown(&table), "{name}: the table");
        let mut graph_back = kept.graph().unwrap();
        if let (Some(was), Some(is)) = (&mut graph, &mut graph_back) {
            // what a test build keeps of the rows as they were read is not kept in a file
            (was.rows, was.succ_off, was.succs) = (Rows::default(), Vec::new(), Vec::new());
            (is.path, is.load_ms) = (was.path.clone(), was.load_ms);
        }
        assert_eq!(graph_back, graph, "{name}: the graph");
        graph.is_some()
    }

    #[test]
    fn every_fixture_comes_back_from_a_conversion_file_as_it_went_in() {
        let (dir, _scratch) = crate::scratch_dir();
        let mut names: Vec<String> = std::fs::read_dir(crate::testdata(""))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        // the graph that goes with a trace by its name
        let own_graph = |name: &String| crate::graph::sibling_graph_path(&crate::testdata(name));
        let with_a_trace: Vec<String> = names.iter().filter_map(own_graph).collect();
        let (mut traces, mut graphs) = (0, 0);
        for (nth, name) in names.iter().enumerate() {
            let fixture = PathBuf::from(crate::testdata(name));
            let to = dir.join(format!("{nth}.retrace"));
            if name.contains("trace") {
                let graph = own_graph(name).map(PathBuf::from);
                graphs += usize::from(goes_through(&fixture, graph.as_deref(), None, &to));
                traces += 1;
            } else if !with_a_trace.contains(&crate::testdata(name)) {
                let trace = PathBuf::from(crate::testdata("review-trace.json"));
                graphs += usize::from(goes_through(&trace, Some(&fixture), None, &to));
            }
        }
        assert_eq!((traces, graphs), (8, 10), "of {names:?}");
    }

    /// The build that the conversion file at `path` holds, printed, with what tells one
    /// file from another put aside: where it is, and how long it took to read.
    fn build_of(path: &Path) -> String {
        let file = Arc::new(Conversion::open(path, VERSION).unwrap());
        let Build {
            mut trace,
            mut graph,
            table,
        } = file
            .build(true, true, &|| false)
            .expect("should read the build");
        let table = table.expect("the table was asked for");
        trace.path = String::new();
        trace.source = TraceSource::kept(Vec::new());
        (trace.parse_ms, trace.index_ms) = (0, 0);
        if let Some(graph) = &mut graph {
            (graph.path, graph.load_ms) = (String::new(), 0);
        }
        let table = (
            &table.args,
            &table.srcs,
            &table.labels,
            &table.ty,
            &table.meta,
            table.unmatched,
            table.rejected_fields,
            &table.source_error,
        );
        format!("{trace:#?}\n{graph:#?}\n{table:#?}")
    }

    #[test]
    fn the_conversion_of_every_kind_of_log_is_what_the_readers_of_its_text_make_of_it() {
        let (dir, _scratch) = crate::scratch_dir();
        let (mut kept, mut graphs, mut refused) = (0, 0, 0);
        for (nth, (name, log)) in testlog::every_kind_of_log(&dir).into_iter().enumerate() {
            for phases in [false, true] {
                let out = dir.join(format!("{nth}-{phases}"));
                let source = Source::Path(log.clone());
                let Ok(made) = crate::ingest::run(&source, &out, &dir, phases) else {
                    refused += 1;
                    continue;
                };
                // The rows of the trace and of the graph as text, and the store, each in a
                // file of its own: what the readers of those files make of them goes
                // through a conversion file and comes back as it went in.
                let file = made.file();
                let trace = out.join("as-text-trace.json");
                std::fs::write(&trace, file.rows_text().unwrap()).unwrap();
                let graph = made.graph_text.as_ref().map(|text| {
                    let graph = out.join("as-text-graph.json");
                    std::fs::write(&graph, text).unwrap();
                    graph
                });
                let store = out.join("as-text-execution.bin");
                std::fs::write(&store, file.store_bytes()).unwrap();
                let to = out.join(format!("{name}.retrace"));
                graphs += usize::from(goes_through(&trace, graph.as_deref(), Some(&store), &to));
                // And it is the build that the conversion put together where it made the
                // rows, and kept in its own file.
                assert!(
                    build_of(&made.path) == build_of(&to),
                    "{name}, phases {phases}: the conversion's file holds another build than \
                     the readers of its text make"
                );
                kept += 1;
            }
        }
        assert!(kept >= 50, "only {kept} conversions were kept");
        assert!(graphs >= 30, "only {graphs} of them had a graph");
        assert!(refused <= 4, "{refused} logs were not converted");
    }

    #[test]
    fn a_rejected_field_is_counted_once_whether_its_row_is_an_actions_or_not() {
        let (dir, _scratch) = crate::scratch_dir();
        let trace = dir.join("rejected-trace.json");
        std::fs::write(
            &trace,
            r#"[
{"ph":"X","cat":"recipe","name":"a","ts":10,"dur":5,"args":{"bytes_in":-1}},
{"ph":"X","cat":"recipe","name":"no duration","ts":20,"args":{"bytes_out":-2}},
{"ph":"X","cat":"recipe","name":"b","ts":30,"dur":5}
]
"#,
        )
        .unwrap();
        // One field of an action's row, and one of a row that is no action's: it has no
        // duration.
        let read = parse::parse(&trace.display().to_string()).unwrap();
        assert_eq!((read.acts.len(), read.health.dropped), (2, 1));
        assert_eq!(analyses::load_extras(&read).rejected_fields, 2);
        assert!(!goes_through(
            &trace,
            None,
            None,
            &dir.join("rejected.retrace")
        ));
    }

    #[test]
    fn every_function_that_writes_a_log_has_a_log_among_the_kinds() {
        let written: Vec<&str> = include_str!("ingest/testlog.rs")
            .lines()
            .filter_map(|line| {
                let named = ["pub fn ", "pub(super) fn ", "pub(crate) fn "]
                    .iter()
                    .find_map(|start| line.strip_prefix(start))?;
                let name = named.split(['(', '<']).next()?;
                (name.contains("_log") || ["rewrite", "zstd_copy"].contains(&name)).then_some(name)
            })
            .filter(|name| *name != "every_kind_of_log")
            .collect();
        assert!(written.len() >= 21, "found too few: {written:?}");
        let (dir, _scratch) = crate::scratch_dir();
        let kinds: Vec<&str> = testlog::every_kind_of_log(&dir)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        for name in written {
            assert!(kinds.contains(&name), "no log of {name} is among the kinds");
        }
    }

    /// A build of two actions, one of which depends on the other: its conversion file in
    /// `dir`, written from a trace file and a graph file that are made there.
    fn small(dir: &Path) -> PathBuf {
        let trace = dir.join("small-trace.json");
        std::fs::write(
            &trace,
            r#"[
{"ph":"M","cat":"run","name":"run_start","ts":1000,"args":{"run":"small","capture":"stamp"}},
{"ph":"X","cat":"recipe","name":"compile a","ts":1000,"dur":20,"args":{"run":"small","src":"cxx_compile","target":"cell//:a (cxx_compile a.o)","stages":{"execute_us":15},"dir":"d","why":"w"}},
{"ph":"X","cat":"recipe","name":"link a","ts":1020,"dur":5,"args":{"run":"small","src":"link","cache":{"bytes":7},"attempts":[{"status":"Cancelled","dur_us":3}]}},
{"ph":"M","cat":"run","name":"run_end","ts":1030,"args":{"run":"small","exit":0}}
]
"#,
        )
        .unwrap();
        let graph = dir.join("small-graph.json");
        std::fs::write(
            &graph,
            r#"{"graph":{"dir":"/repo","goals":[],"run":"small","enc":2,"kind":"full","capture":"stamp"}}
{"t":"compile a","d":[]}
{"t":"link a","d":["compile a"]}
"#,
        )
        .unwrap();
        let to = dir.join("small.retrace");
        assert!(goes_through(&trace, Some(&graph), None, &to));
        to
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn the_layout_of_a_small_file_is_held_to_its_bytes() {
        let (dir, _scratch) = crate::scratch_dir();
        let bytes = std::fs::read(small(&dir)).unwrap();
        let header = String::from_utf8_lossy(&bytes[..HEADER_BYTES as usize]).into_owned();
        assert_eq!(header.len(), 1024);
        assert!(header.ends_with(" \n"));
        assert_eq!(
            header.trim_end(),
            concat!(
                r#"{"retrace_conversion":5,"of":{"conversion_version":30,"run":"small","cap"#,
                r#"ture":"stamp","phases":false},"bytes":2133,"store":{"at":1024,"len":0},""#,
                r#"rows":{"at":1024,"len":537,"hash":"b6b402e211a2a3ccc6f230e55460f2714baa7"#,
                r#"7f7149f6c3249a93a310ac87aec"},"table":{"at":1561,"len":140,"hash":"06a036b"#,
                r#"c03818c4a743ff136a9fd966dba6e323baeace4539b999fe92af501ba"},"trace":{"at"#,
                r#"":1701,"len":120,"hash":"78e898550edad5a0926a26a315e309e5d40cf8a2e77c44b"#,
                r#"2d50e7e0790b0eb49"},"graph":{"at":1821,"len":156,"hash":"3b447315b8c987d"#,
                r#"a08156a56ce7b204f882488b119328b1cfbe8d32b75a5f5eb"},"note":{"at":1977,"l"#,
                r#"en":156,"hash":"b6fc9aa530f16764af373995f192835a39b1b17e56424b9f3726d569"#,
                r#"896f0a8e"}}"#,
            )
        );
        let kept = Arc::new(Conversion::open(&dir.join("small.retrace"), VERSION).unwrap());
        // The hash of the rows is of those that are not rows of actions: the first two
        // lines and the last two of these six.
        let rows = &kept.header.rows;
        let rows = &bytes[rows.at as usize..(rows.at + rows.len) as usize];
        let lines: Vec<&[u8]> = rows.split_inclusive(|byte| *byte == b'\n').collect();
        let others = [lines[0], lines[1], lines[4], lines[5]].concat();
        assert_eq!(
            kept.header.rows.hash.as_deref(),
            Some(blake3::hash(&others).to_hex().as_str())
        );
        // The header has room for the largest there can be: every number at its most, a
        // Command ID and a stamp as a conversion writes them, and the five hashes.
        let far = Part {
            at: u64::MAX,
            len: u64::MAX,
            hash: kept.header.rows.hash.clone(),
        };
        let largest = Header {
            retrace_conversion: u32::MAX,
            of: Of {
                conversion_version: u32::MAX,
                run: testlog::RUN_ID.to_owned(),
                capture: format!("retrace-v2-{}", "f".repeat(64)),
                phases: false,
            },
            bytes: u64::MAX,
            store: Part {
                hash: None,
                ..far.clone()
            },
            rows: far.clone(),
            table: far.clone(),
            trace: far.clone(),
            graph: Some(far.clone()),
            note: far,
        };
        let largest = serde_json::to_vec(&largest).unwrap();
        assert!(largest.len() < HEADER_BYTES as usize, "{}", largest.len());
        let part = |part: &Part| hex(&bytes[part.at as usize..(part.at + part.len) as usize]);
        // One chunk of two entries, the first all but empty and the second with a cache hit
        // and an attempt; the kinds 5 and 3; three names and one label; the counts.
        assert_eq!(
            part(&kept.header.table),
            concat!(
                "02010001000000000000000100000000000000000000fb00021e000000000000000000000000",
                "00000000000000000000000000000100000100010101010e0000000000000000000000000000",
                "0000000000010100020600000000000000000000020503030b6378785f636f6d70696c65046c",
                "696e6b0943616e63656c6c6564010863656c6c2f2f3a61020000",
            )
        );
        // Two actions of 13 fields each, their names, one lane, one band, the most actions
        // at one time (one, and no runs to tell apart), the three tables of one name each,
        // the figures, the class totals, and a health with no warning. The bar of the
        // second is of the class `cache`: a cache served the action.
        assert_eq!(
            part(&kept.header.trace),
            concat!(
                "0200280000000060c10000000000280a00060201fb2101a401fcfffffffffcffffffff000100",
                "00000000001c400209636f6d70696c652061066c696e6b206101000228010001056275636b32",
                "01000101640101770105736d616c6c3cfbd0073200010100000000000100002800000000000a",
                "000000000000",
            )
        );
        // The header line and its length before it, the two names, what each is, the
        // counts, and then at four bytes a number the two tables of dependencies.
        assert_eq!(
            part(kept.header.graph.as_ref().unwrap()),
            concat!(
                "5a7b226772617068223a7b22646972223a222f7265706f222c22676f616c73223a5b5d2c2272",
                "756e223a22736d616c6c222c22656e63223a322c226b696e64223a2266756c6c222c22636170",
                "74757265223a227374616d70227d7d0209636f6d70696c652061066c696e6b20610201010200",
                "0002000000000000000003000000000000000000000000000000010000000100000000000000",
                "00000000",
            )
        );
        let note = &bytes[kept.header.note.at as usize..];
        assert_eq!(
            String::from_utf8_lossy(note),
            concat!(
                r#"{"log":{"trace_id":"small"},"command_line":[],"status_lines":"#,
                r#"["retrace: converted"],"warnings":[],"outcome":"unknown","#,
                r#""dep_capture":{"state":"not-enabled"}}"#,
            )
        );
    }

    #[test]
    fn a_file_that_is_not_the_file_that_was_written_is_refused_with_what_is_wrong_with_it() {
        let (dir, _scratch) = crate::scratch_dir();
        let whole = small(&dir);
        let bytes = std::fs::read(&whole).unwrap();
        let said = |name: &str, bytes: &[u8], version: u32| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            match Conversion::open(&path, version) {
                Ok(_) => "opened".to_owned(),
                Err(refused) => format!("{refused:#}").replace(&path.display().to_string(), "FILE"),
            }
        };
        assert_eq!(said("same", &bytes, VERSION), "opened");
        assert_eq!(
            said("cut", &bytes[..bytes.len() - 1], VERSION),
            format!(
                "FILE: this conversion is cut short: it is {} bytes long, and was {} when it \
                 was written",
                bytes.len() - 1,
                bytes.len()
            )
        );
        assert_eq!(
            said("longer", &[&bytes[..], b"x"].concat(), VERSION),
            "FILE: this conversion was changed after it was written: its parts are not where \
             its header says"
        );
        assert_eq!(
            said("of-another-converter", &bytes, VERSION + 1),
            "FILE: this conversion was made by version 30 of the converter, and this retrace \
             converts as version 31: the log has to be converted again"
        );
        let mut later = bytes.clone();
        let format = b"{\"retrace_conversion\":5,";
        assert!(later.starts_with(format));
        later[format.len() - 2] = b'6';
        assert_eq!(
            said("of-another-format", &later, VERSION),
            "FILE: this conversion is kept in format 6, and this retrace reads format 5: \
             another version of retrace wrote it"
        );
        let not_one = "FILE: this is not a conversion that retrace keeps: it does not begin with \
                       the header of one";
        assert_eq!(said("a-trace", b"[\n]\n", VERSION), not_one);
        // a file whose header was never written, as a conversion that was killed leaves it
        let mut unfinished = bytes.clone();
        unfinished[..HEADER_BYTES as usize].fill(b' ');
        assert_eq!(said("unfinished", &unfinished, VERSION), not_one);

        // One bit of a part that is decoded whole: the file opens, and the part is refused.
        let kept = Arc::new(Conversion::open(&whole, VERSION).unwrap());
        let trace = kept.trace().unwrap();
        let graph = kept.header.graph.clone().unwrap();
        for (nth, (part, what)) in [
            (&kept.header.table, "the per-action table"),
            (&kept.header.trace, "the tables of the trace"),
            (&graph, "the tables of the graph"),
            (&kept.header.note, "the note"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut changed = bytes.clone();
            changed[(part.at + part.len / 2) as usize] ^= 1;
            let path = dir.join(format!("changed-{nth}"));
            std::fs::write(&path, changed).unwrap();
            let changed = Conversion::open(&path, VERSION).expect("the header is as it was");
            let changed = Arc::new(changed);
            let refused = match nth {
                0 => changed.table(&trace, &|| false).err(),
                1 => changed.trace().err(),
                2 => changed.graph().err(),
                _ => changed.note().err(),
            };
            assert_eq!(
                format!("{:#}", refused.expect("a changed part is not read")),
                format!(
                    "{}: this conversion was changed after it was written: the bytes of \
                     {what} are not those that were written",
                    path.display()
                )
            );
        }

        // One bit of a row. The rows that are not rows of actions are read whole for the
        // trace and for the table, and are refused by both. An action's row is read when
        // it is asked for, by a reader of its own: the build opens.
        let rows = &kept.header.rows;
        let rows = &bytes[rows.at as usize..(rows.at + rows.len) as usize];
        for (text, of_an_action) in [
            ("run_start", false),
            ("run_end", false),
            ("compile a", true),
        ] {
            let at = rows
                .windows(text.len())
                .position(|part| part == text.as_bytes());
            let mut changed = bytes.clone();
            changed[kept.header.rows.at as usize + at.expect("the rows hold it")] ^= 1;
            let path = dir.join(format!("changed-{text}"));
            std::fs::write(&path, changed).unwrap();
            let changed = Conversion::open(&path, VERSION).expect("the header is as it was");
            let changed = Arc::new(changed);
            if of_an_action {
                let build = changed.build(true, true, &|| false);
                build.expect("an action's row is not read with the build");
                continue;
            }
            for refused in [
                changed.trace().err(),
                changed.table(&trace, &|| false).err(),
            ] {
                assert_eq!(
                    format!("{:#}", refused.expect("a changed row is not read")),
                    format!(
                        "{}: this conversion was changed after it was written: the bytes of \
                         the rows that are not rows of actions are not those that were written",
                        path.display()
                    )
                );
            }
        }
    }
}
