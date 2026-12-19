/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::HashMap;
use std::collections::VecDeque;
use std::env;
use std::fs::File;
use std::hash::BuildHasherDefault;
use std::hash::Hasher;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::num::NonZeroU64;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use bytesize::ByteSize;
use pagable::ReadTimedOut;
use pagable::arc_erase::ArcEraseDyn;
use pagable::storage::data::ContentHash;
use pagable::storage::data::DataKey;
use pagable::storage::data::PagableData;
use pagable::storage::traits::CommitFrontier;
use pagable::storage::traits::DeserializedArcCache;
use pagable::storage::traits::PagableStorage;
use pagable::storage::traits::WriteTicket;
use pagable::traits::StorageContext;
use rusqlite::Connection;
use rusqlite::OptionalExtension;

use crate::storage::key_filter::KeyFilter;

const NUM_SHARDS: usize = 10;
const _: () = assert!(NUM_SHARDS <= WriteTicket::MAX_SHARDS);
/// The page size of the value files and of the key files.
const PAGE_SIZE: usize = 8192;
/// The longest row, as stored, that fits in a page of a value file. SQLite puts what does
/// not fit of a longer row on pages of its own.
const MAX_ROW_IN_PAGE: usize = PAGE_SIZE - 39;
/// A stored row starts with the lengths of its data and of its list of references, and its
/// check byte.
const ROW_HEADER_LEN: usize = 17;
/// A stored reference to a row holds the row's shard in this many bits, below its row id.
const SHARD_BITS: u32 = 4;
const _: () = assert!(NUM_SHARDS <= 1 << SHARD_BITS);

/// The check byte of a row: a byte of the hash of its content, which the row holds, as do its
/// key and every stored reference to it.
///
/// A read fails when the row it finds has another check byte than the key it was given. So
/// a key or a reference that names the wrong row is an error, and not that row's data, for
/// 255 in 256 of the rows it could name.
fn check_byte_of(content: ContentHash) -> u8 {
    (content.get() >> 120) as u8
}

/// Whether a row of `len` bytes as stored is a long one: too long for a page of a value file.
///
/// A store opened with [`SqliteOptions::long_row_files`] keeps a shard's long rows in a value
/// file of their own. They are most of a store's bytes and few of its rows, and a command
/// reads few of them. In one file with the short rows, they lie between the rows a command
/// does read, and reading those brings pages of theirs into memory as well: the kernel reads
/// ahead of the page it is asked for, and a file system that compresses reads a whole
/// compressed extent for any page of it.
#[inline]
fn is_long_row(len: usize) -> bool {
    len > MAX_ROW_IN_PAGE
}

/// Whether `id` is the id of a long row, in a store with long-row files. A shard of such a
/// store gives its short rows odd ids and its long rows even ones, so that a row's id says
/// which of the shard's value files the row is in.
#[inline]
fn is_long_row_id(id: u64) -> bool {
    id.is_multiple_of(2)
}

/// Where a row is: its shard, and its row id in that shard's value file. With it goes the
/// row's check byte ([`check_byte_of`]). A row's [`DataKey`] holds these, and so does a
/// stored reference to the row.
#[derive(Clone, Copy)]
struct RowLocation {
    shard: usize,
    id: NonZeroU64,
    check: u8,
}

impl RowLocation {
    /// The key that holds this location: the row id in its low half, and in its high half
    /// the shard in [`SHARD_BITS`] bits and above them the check byte.
    fn key(self) -> DataKey {
        DataKey::new(
            self.id,
            self.shard as u64 | (u64::from(self.check) << SHARD_BITS),
        )
    }

    /// The location a key holds, or `None` for a key this store gave no row.
    fn of_key(key: &DataKey) -> Option<Self> {
        let high = (key.get() >> 64) as u64;
        let shard = (high & ((1 << SHARD_BITS) - 1)) as usize;
        let id = NonZeroU64::new(key.get() as u64)?;
        (shard < NUM_SHARDS && high >> (SHARD_BITS + u8::BITS) == 0).then_some(Self {
            shard,
            id,
            check: (high >> SHARD_BITS) as u8,
        })
    }

    /// Appends the reference to this row that another row stores: the row id and, in the low
    /// [`SHARD_BITS`] bits, the shard, as a variable-length integer, and then the check byte.
    /// `None`, with nothing appended, for a row id that leaves no room for the shard.
    fn write_reference(self, out: &mut Vec<u8>) -> Option<()> {
        if self.id.get() >> (u64::BITS - SHARD_BITS) != 0 {
            return None;
        }
        put_varint(out, (self.id.get() << SHARD_BITS) | self.shard as u64);
        out.push(self.check);
        Some(())
    }

    /// Reads the reference that [`write_reference`](Self::write_reference) wrote at `*at`,
    /// and moves `*at` past it. `None` for one that is cut off, has row id 0, or names a
    /// shard the store does not have.
    fn read_reference(bytes: &[u8], at: &mut usize) -> Option<Self> {
        let reference = take_varint(bytes, at)?;
        let check = *bytes.get(*at)?;
        *at += 1;
        let shard = (reference & ((1 << SHARD_BITS) - 1)) as usize;
        let id = NonZeroU64::new(reference >> SHARD_BITS)?;
        (shard < NUM_SHARDS).then_some(Self { shard, id, check })
    }
}

/// How long a connection waits for a shard's file lock before its statement
/// fails with `SQLITE_BUSY`.
///
/// With `journal_mode=OFF` there is no write-ahead log, so while the page-out
/// writer commits a transaction it holds the shard's file exclusively, and
/// every reader of that shard waits: from the start of the commit until it
/// finishes, or from earlier still if the transaction's dirty pages outgrew
/// the writer's page cache and had to be written out before the commit. A read
/// that waits longer than this fails, and the page-in with it. rusqlite's
/// default is 5 seconds, and page-ins have failed that way in production when a
/// command started while a cancelled page-out was still committing what it had
/// queued. 10 seconds covers a commit of ordinary size; it is deliberately not
/// so long that a timeout stops being visible. `fetch_data_read` names these
/// timeouts distinctly so their rate in production can be read off.
///
/// The writer waits the same amount for readers to clear before it can take
/// the lock; reads are single-row lookups, so that side never comes close.
const BUSY_TIMEOUT: Duration = Duration::from_secs(10);

/// A read whose wait for the shard's lock ran out is tried again this many
/// times, each waiting `BUSY_TIMEOUT` afresh, before it fails. A page-out
/// commit holds the lock for as long as the commit takes; the timeout covers
/// most commits and the retries the tail. Each retry is logged and counted,
/// so lengthening the timeout instead would hide how often the tail is hit.
const BUSY_READ_RETRIES: u32 = 2;

/// What SQLite reports when its wait for the shard's lock runs out.
fn busy_error() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None)
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(sqlite_error, _)
            if sqlite_error.code == rusqlite::ErrorCode::DatabaseBusy
    )
}

/// The error for a failed read of `key`, where `what` is the step that failed
/// and `waits` how many times the read waited for the shard's lock. A wait
/// that ran out is reported as such, apart from every other failure, so its
/// rate can be read off production errors.
fn sqlite_read_error(
    key: &DataKey,
    what: &str,
    error: rusqlite::Error,
    waits: u32,
) -> anyhow::Error {
    if is_busy(&error) {
        return anyhow::Error::new(ReadTimedOut {
            key: *key,
            waited: BUSY_TIMEOUT,
            attempts: waits,
            waiting_for: "the shard's lock (SQLITE_BUSY): a page-out commit was in progress",
        });
    }
    anyhow::anyhow!("{what} failed for key {key:?}: {error}")
}

const DEFAULT_WRITE_BUFFER_ROWS: usize = 1 << 20;
const DEFAULT_WRITE_BUFFER_BYTES: usize = 64 << 20;
/// Buffers usually rotate on bytes well before the row cap, so preallocate
/// modestly and let the vec grow.
const WRITE_BUFFER_PREALLOC_ROWS: usize = 32768;

/// Rows a producer buffers before publishing one write transaction.
/// `BUCK2_PAGABLE_WRITE_BUFFER_ROWS` overrides, as a measurement probe:
/// shrinking it reproduces large-table index write amplification on a small
/// target.
fn write_buffer_rows() -> usize {
    static ROWS: OnceLock<usize> = OnceLock::new();
    *ROWS.get_or_init(|| {
        parse_positive_env("BUCK2_PAGABLE_WRITE_BUFFER_ROWS", DEFAULT_WRITE_BUFFER_ROWS)
    })
}

/// A set-but-unusable value is a panic: these are measurement probes, and a
/// typo silently measuring the default would produce a wrong conclusion.
/// `default` 0 = off unless set.
fn parse_positive_env(var: &str, default: usize) -> usize {
    let Some(raw) = env::var_os(var) else {
        return default;
    };
    match raw.to_str().and_then(|v| v.parse::<usize>().ok()) {
        Some(v) if v > 0 => v,
        _ => panic!("{var}={raw:?} is not a positive integer"),
    }
}

/// Serialized bytes a producer buffers before publishing one write
/// transaction; `BUCK2_PAGABLE_WRITE_BUFFER_BYTES` overrides.
///
/// The row cap alone would let byte volume swing with row size, and
/// transaction size is what page-out cost scales by: content-hash keys land
/// uniformly across the key file, the batch sort writes each touched page of
/// it once per transaction, so total churn is (rows / transaction-rows) passes
/// over a key file that grows with row count (buffer-size sweep in the diff
/// summary).
fn write_buffer_bytes() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        parse_positive_env(
            "BUCK2_PAGABLE_WRITE_BUFFER_BYTES",
            DEFAULT_WRITE_BUFFER_BYTES,
        )
    })
}
const IDLE_SPARE_WRITE_BUFFERS: usize = 1;
/// Buffers a shard may have published but not yet committed, the one being
/// written included; producers block on a full active buffer until the writer
/// is below it. Values whose rows sit in those buffers stay resident until they
/// commit, so this bounds retained memory as much as buffering: one buffer
/// filling and one draining per shard. `BUCK2_PAGABLE_QUEUE_DEPTH` overrides,
/// as a measurement probe.
const DEFAULT_QUEUE_DEPTH: usize = 1;

fn queue_depth() -> usize {
    static DEPTH: OnceLock<usize> = OnceLock::new();
    *DEPTH.get_or_init(|| parse_positive_env("BUCK2_PAGABLE_QUEUE_DEPTH", DEFAULT_QUEUE_DEPTH))
}

/// Whether a reader connection keeps its read transaction open between lookups.
///
/// Without one, every lookup of a row begins and ends its own transaction: SQLite takes and
/// releases the shared file lock, checks for a journal to roll back, and re-reads the start
/// of the file to learn whether its cached pages are still valid. With one open, the next
/// lookup on that connection does none of that. The transaction belongs to the connection;
/// nothing is shared between connections.
///
/// An open read transaction holds the shared file lock, which the writer cannot commit
/// under, so the writer ends the readers' transactions first; see
/// [`ConnectionPool::pause_readers`].
///
/// `BUCK2_PAGABLE_RETAIN_READ_TRANSACTIONS=0` turns this off.
fn retain_read_transactions() -> bool {
    static RETAIN: OnceLock<bool> = OnceLock::new();
    *RETAIN.get_or_init(|| {
        env::var_os("BUCK2_PAGABLE_RETAIN_READ_TRANSACTIONS").is_none_or(|value| value != "0")
    })
}
const INSERT_KEY_SQL: &str =
    "INSERT OR IGNORE INTO keys.pagable_keys (key_lo, key_hi, id) VALUES (?1, ?2, ?3)";
const INSERT_VALUE_SQL: &str = "INSERT INTO pagable_data (id, value) VALUES (?1, ?2)";
const INSERT_LONG_VALUE_SQL: &str =
    "INSERT INTO long_rows.pagable_data (id, value) VALUES (?1, ?2)";
const FIND_ID_SQL: &str = "SELECT id FROM keys.pagable_keys WHERE key_lo = ?1 AND key_hi = ?2";
const FETCH_VALUE_SQL: &str = "SELECT value FROM pagable_data WHERE id = ?1";
const FETCH_LONG_VALUE_SQL: &str = "SELECT value FROM long_rows.pagable_data WHERE id = ?1";
const CREATE_TABLES_SQL: &str = "CREATE TABLE IF NOT EXISTS pagable_data (
        id INTEGER PRIMARY KEY,
        value BLOB NOT NULL
    );
    CREATE TABLE IF NOT EXISTS keys.pagable_keys (
        key_lo INTEGER NOT NULL,
        key_hi INTEGER NOT NULL,
        id INTEGER NOT NULL,
        PRIMARY KEY (key_hi, key_lo)
    ) WITHOUT ROWID;";
const CREATE_LONG_ROW_TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS long_rows.pagable_data (
        id INTEGER PRIMARY KEY,
        value BLOB NOT NULL
    );";

/// More than the header SQLite puts before a row's value to make the record it stores.
const RECORD_HEADER_ALLOWANCE: usize = 16;

/// The most bytes a row may be stored as for SQLite to take it on `conn`. SQLite fails the
/// write of a longer one, and a shard takes no row after a write of its own has failed.
fn max_row_bytes(conn: &Connection) -> anyhow::Result<usize> {
    let record_bytes = conn.limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH)?;
    Ok((record_bytes as usize).saturating_sub(RECORD_HEADER_ALLOWANCE))
}

/// A key lookup the page cache served takes a few microseconds; one that read the disk, the
/// length of a read.
const SLOW_KEY_LOOKUP: Duration = Duration::from_micros(80);
const SLOW_KEY_LOOKUPS_BEFORE_READ_AHEAD: usize = 4;
const KEY_READ_AHEAD_INTERVAL: Duration = Duration::from_secs(10);

/// Reads a shard's key file into the page cache whole once key lookups in it have started
/// going to disk.
///
/// A page-out looks up the hash of each row a shard may hold already, which on disk is no
/// order at all,
/// so each lookup that misses the page cache is a read of its own. Reading the file front to
/// back costs less than a few hundred of those.
struct KeyReadAhead {
    /// Opened with the shard and kept for as long as it is open. Closing any descriptor of a
    /// file drops every lock the process holds on it, and SQLite holds locks on this one.
    key_file: Arc<File>,
    /// How many of the latest lookups in a row were slow, counted from zero again after each
    /// run long enough to ask for a read-ahead.
    slow_streak: AtomicUsize,
    /// No read-ahead starts before this. Lookups that are slow again straight after one mean
    /// the pages are being reclaimed as fast as they are read, and reading the file again
    /// only adds to that.
    not_before: Mutex<Instant>,
    /// Whether a read-ahead is under way.
    reading: Arc<AtomicBool>,
    /// Tells a read-ahead under way to stop, because the shard is closing.
    closing: Arc<AtomicBool>,
    /// The latest read-ahead's thread. Joined when the shard closes, so that the key file is
    /// not still open on that thread afterwards.
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl KeyReadAhead {
    fn new(key_file: File) -> Self {
        Self {
            key_file: Arc::new(key_file),
            slow_streak: AtomicUsize::new(0),
            not_before: Mutex::new(Instant::now()),
            reading: Arc::new(AtomicBool::new(false)),
            closing: Arc::new(AtomicBool::new(false)),
            thread: Mutex::new(None),
        }
    }

    /// Call after each key lookup, with how long it took.
    fn after_lookup(&self, took: Duration) {
        if self.is_due(took, Instant::now()) && !self.reading.swap(true, Ordering::Relaxed) {
            self.start();
        }
    }

    /// Whether the lookup that took `took` completes a run of slow ones long enough to read
    /// ahead for, with the last read-ahead far enough behind.
    fn is_due(&self, took: Duration, now: Instant) -> bool {
        if took < SLOW_KEY_LOOKUP {
            self.slow_streak.store(0, Ordering::Relaxed);
            return false;
        }
        if self.slow_streak.fetch_add(1, Ordering::Relaxed) + 1 < SLOW_KEY_LOOKUPS_BEFORE_READ_AHEAD
        {
            return false;
        }
        self.slow_streak.store(0, Ordering::Relaxed);
        let mut not_before = self.not_before.lock().expect("lock poisoned");
        if now < *not_before {
            return false;
        }
        *not_before = now + KEY_READ_AHEAD_INTERVAL;
        true
    }

    fn start(&self) {
        let key_file = self.key_file.clone();
        let reading = self.reading.clone();
        let closing = self.closing.clone();
        let spawned = std::thread::Builder::new()
            .name("page-key-ra".to_owned())
            .spawn(move || {
                // One read-ahead runs at a time, so nothing else moves the file's position.
                // An error is not reported: the lookups that follow read what this did not.
                let mut file = &*key_file;
                if file.seek(SeekFrom::Start(0)).is_ok() {
                    let mut chunk = vec![0u8; 1 << 20];
                    while !closing.load(Ordering::Relaxed)
                        && matches!(file.read(&mut chunk), Ok(n) if n > 0)
                    {}
                }
                // Before `reading` clears: a thread that is no longer reading no longer holds
                // the file.
                drop(key_file);
                reading.store(false, Ordering::Relaxed);
            });
        match spawned {
            Ok(thread) => *self.thread.lock().expect("lock poisoned") = Some(thread),
            Err(_) => self.reading.store(false, Ordering::Relaxed),
        }
    }
}

impl Drop for KeyReadAhead {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.get_mut().expect("lock poisoned").take() {
            // A read-ahead that panicked read less; there is nothing to report.
            drop(thread.join());
        }
    }
}

/// What a store does only if it is opened to.
#[derive(Clone, Copy, Default)]
pub struct SqliteOptions {
    /// A shard's key file is read into the page cache whole once key lookups in it have
    /// started going to disk.
    pub key_read_ahead: bool,
    /// Each shard keeps its long rows ([`is_long_row`]) in a second value file.
    pub long_row_files: bool,
}

/// SQLite-backed storage backend for pagable data.
///
/// This storage implementation persists paged-out data to SQLite database files.
/// It provides:
/// - Serialized data storage, each row read back by the `DataKey` that storing it returned
/// - Arc caching to avoid redundant deserialization
///
/// SQLite serializes writes per database file, so rows are split among shards, by
/// a hash of their content, to allow page-out workers to write independent files
/// in parallel.
///
/// A shard is two files. `pagable.N.db` holds the rows, each under a row id. A
/// row's `DataKey` is its shard and its row id, and that is how a row refers to
/// another, so reading a row is one lookup by row id. A key and a reference also
/// carry the row's check byte ([`check_byte_of`]), which says of a row read that
/// it is the one meant.
///
/// `pagable.N.keys.db` holds a hash of each row's content with the row's id, and
/// is what tells a row already stored from a new one. Looking a hash up lands
/// anywhere in that file; keeping the hashes out of the value file keeps those
/// pages together, and leaves the value file free to hold rows in the order they
/// were handed to the shard, which keeps rows that were written together next to
/// each other.
///
/// A row has its id from when it is handed to the shard, before it is written:
/// the next unused one, or the id of the row with the same content if the shard
/// was handed that before, also when that row was dropped before it was written.
/// See [`ShardInner::enqueue`].
///
/// A row is not verified when it is read: its check byte tells it from another row, not from
/// the same row with changed content. Nothing in the files records who wrote them either. The
/// store relies on its directory instead: only the process that created the store writes
/// there, and no later process is given the same files. buck2 gives each daemon a directory of
/// its own under `buck-out`, which the user can write to.
pub struct SqliteBackedPagableStorage {
    shards: Vec<Shard>,
    /// Shared with every shard; see [`ShardInner::next_seq`].
    next_seq: Arc<AtomicU64>,
    arcs: DeserializedArcCache,
    storage_context: StorageContext,
    /// Reads retried after waiting `BUSY_TIMEOUT` for a shard's lock.
    busy_read_retries: AtomicU64,
    /// The most bytes a row may be stored as; see [`max_row_bytes`].
    max_row_bytes: usize,
}

struct Shard {
    /// The inner state of the shard, shared between the writer thread and producers
    inner: Arc<ShardInner>,
    /// The writer thread that flushes pending writes to the database.
    writer: Option<JoinHandle<()>>,
}

struct ShardInner {
    /// Shared by every shard: sequence numbers order rows across the backend.
    next_seq: Arc<AtomicU64>,
    /// Asks the write in progress to commit what it has and stop, because the
    /// buffer it is writing was discarded.
    stop_write: AtomicBool,
    /// The connection pool for this shard.
    conns: ConnectionPool,
    /// The state of the writer thread.
    write_state: Mutex<ShardWriteState>,
    /// The condition variable to signal the writer thread.
    write_state_changed: Condvar,
    /// [`SqliteOptions::long_row_files`].
    long_row_files: bool,
}

/// Content hashes are hashes already.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(*byte);
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = self.0.rotate_left(32) ^ value;
    }
}

/// The ids of rows waiting to be written, by the hash of their content.
type RowIdsByHash = HashMap<ContentHash, u64, BuildHasherDefault<KeyHasher>>;

/// How many rows of earlier drops a shard remembers the ids of; see
/// [`ShardWriteState::dropped_ids`].
const MAX_DROPPED_ROWS_REMEMBERED: usize = DEFAULT_WRITE_BUFFER_ROWS;

/// Moves the ids of `from` into `into`. No key is in both.
///
/// The larger map is kept and takes the ids of the smaller, so that a large map is not built
/// a second time while it is still allocated.
fn move_ids(into: &mut RowIdsByHash, mut from: RowIdsByHash) {
    if into.len() < from.len() {
        std::mem::swap(into, &mut from);
    }
    into.extend(from);
}

/// A row waiting to be written.
struct QueuedRow {
    /// The hash of the row's content, which the key file records with the row's id.
    hash: ContentHash,
    /// The row id it is written under.
    id: u64,
    bytes: Vec<u8>,
}

/// A full buffer of rows, for the writer thread.
struct PendingBuffer {
    rows: Vec<QueuedRow>,
    ids: RowIdsByHash,
}

struct ShardWriteState {
    max_rows: usize,
    max_bytes: usize,
    /// The id the next row takes whose key the shard was not handed before. An id is given
    /// to rows with one key only: to a row, and again to a row with its key if the first
    /// was dropped before it was written.
    ///
    /// In a store with long-row files this is odd, and a long row takes the even id above
    /// it; see [`is_long_row_id`].
    next_id: u64,
    /// Says of a key that no row with it was ever handed to the shard, or that one may have
    /// been.
    filter: KeyFilter,
    /// The ids of the rows in `active_buffer`.
    active_ids: RowIdsByHash,
    /// The ids of the rows the writer thread is writing.
    writing_ids: Option<RowIdsByHash>,
    /// How many writes the writer thread has finished.
    writes_finished: u64,
    /// The ids of rows dropped before they were written, by key. A row handed over with one
    /// of these keys is that row again and takes its id back, so that the rows written
    /// before the drop that refer to the id refer to a row.
    ///
    /// A drop keeps at most [`MAX_DROPPED_ROWS_REMEMBERED`] rows of earlier drops: past
    /// that it forgets them, and they take new ids if they are handed over again.
    dropped_ids: RowIdsByHash,
    /// The buffer that producers enqueue writes into. Once full it's moved to pending_buffers
    active_buffer: Vec<QueuedRow>,
    /// First sequence number of each buffer holding rows not yet committed,
    /// oldest first. Pushed with a buffer's first row and popped when it
    /// commits, which stays in step only because a buffer is never published
    /// empty. A buffer that fails to write keeps its entry.
    unwritten_first_seqs: VecDeque<u64>,
    /// Payload bytes held in `active_buffer`. Keys and per-row index overhead
    /// are not counted; the bound is on the dominant, variable part.
    active_bytes: usize,
    /// Empty buffers available to replace active_buffer once it becomes pending.
    /// May grow dynamically during page-out; flush and release_memory trim extras.
    spare_buffers: Vec<Vec<QueuedRow>>,
    /// Buffers that are full and ready to be written to the database by the writer thread
    pending_buffers: VecDeque<PendingBuffer>,
    /// Published buffers not yet committed, the one being written included,
    /// before producers block; see [`DEFAULT_QUEUE_DEPTH`].
    queue_depth: usize,
    /// Whether the writer thread is currently writing one of the pending_buffers to the database
    writing: bool,
    /// Whether the writer thread should stop and exit
    shutdown: bool,
    /// Error message if the writer thread failed
    error: Option<String>,
}

impl ShardWriteState {
    fn trim_idle_write_buffers(&mut self) {
        while self.spare_buffers.len() > IDLE_SPARE_WRITE_BUFFERS {
            self.spare_buffers.pop();
        }
        // A buffer grown toward the byte cap can hold hundreds of thousands
        // of slots; give that back when idle. Only when empty: `shrink_to` on
        // a filled Vec reallocates and copies it.
        if self.active_buffer.is_empty() {
            self.active_buffer.shrink_to(WRITE_BUFFER_PREALLOC_ROWS);
        }
        self.dropped_ids.shrink_to_fit();
        for spare in &mut self.spare_buffers {
            spare.shrink_to(WRITE_BUFFER_PREALLOC_ROWS);
        }
    }

    fn queue_active_for_later_flush(&mut self) {
        debug_assert!(self.can_publish());
        // An empty buffer has no `unwritten_first_seqs` entry; publishing one
        // would make the writer pop the next buffer's entry when it commits.
        debug_assert!(!self.active_buffer.is_empty());
        let replacement = self
            .spare_buffers
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(WRITE_BUFFER_PREALLOC_ROWS));
        let rows = std::mem::replace(&mut self.active_buffer, replacement);
        self.pending_buffers.push_back(PendingBuffer {
            ids: std::mem::take(&mut self.active_ids),
            rows,
        });
        self.active_bytes = 0;
    }

    /// The id of the row with this content hash that is waiting to be written, if there is
    /// one.
    fn queued_id(&self, hash: ContentHash) -> Option<u64> {
        self.active_ids.get(&hash).copied().or_else(|| {
            self.pending_buffers
                .iter()
                .map(|buffer| &buffer.ids)
                .chain(&self.writing_ids)
                .find_map(|ids| ids.get(&hash).copied())
        })
    }

    /// Whether another buffer may be published within the queue depth.
    fn can_publish(&self) -> bool {
        self.pending_buffers.len() + usize::from(self.writing) < self.queue_depth
    }

    /// Sequence number of the shard's oldest row not yet committed.
    fn oldest_unwritten_seq(&self) -> Option<u64> {
        self.unwritten_first_seqs.front().copied()
    }

    fn active_is_full(&self) -> bool {
        self.is_full_at(self.max_rows, self.max_bytes)
    }

    fn is_full_at(&self, max_rows: usize, max_bytes: usize) -> bool {
        self.active_buffer.len() >= max_rows || self.active_bytes >= max_bytes
    }
}

struct ConnectionPool {
    readwrite: Mutex<Connection>,
    /// `parking_lot`, for a lock that gives up after a time: the writer holds every reader
    /// for the length of a write batch, and a read does not wait for it without limit.
    readers: Vec<parking_lot::Mutex<Connection>>,
    next_reader: AtomicUsize,
    /// How long a read waits for the shard, in milliseconds: for a reader connection, and
    /// then for SQLite's lock on the file. `BUSY_TIMEOUT`, except in tests.
    read_timeout_ms: AtomicU64,
    /// Looks up the keys of rows handed to the shard that it may hold already. It keeps its
    /// read transaction open between lookups, as the readers do, and the writer ends that
    /// before each commit.
    ///
    /// Unlike the readers it is not held for the length of a write, so that rows can be
    /// handed to the shard while it writes. Its read transaction holds the shared lock on
    /// the key file, under which the writer cannot write key file pages out before its
    /// commit; see [`Self::keep_key_pages_until_commit`].
    lookup: Mutex<Connection>,
    /// Present when the store was opened with key read-ahead. Declared last: it holds the key
    /// file open, and lets go of it only after the connections above have closed.
    key_read_ahead: Option<KeyReadAhead>,
}

/// Where the key file of the shard whose value file is `path` lives.
fn key_file_path(path: &Path) -> PathBuf {
    path.with_extension("keys.db")
}

/// Where the value file for long rows of the shard whose value file is `path` lives.
fn long_row_file_path(path: &Path) -> PathBuf {
    path.with_extension("long.db")
}

/// Creates a shard's key file, asking the file system not to compress it.
///
/// A key file is hashes, which hardly compress, and a key lookup wants one page of it.
/// BTRFS reads a whole compressed extent to return any page of it, so a compressed key
/// file makes each lookup read many times the page it wants.
///
/// BTRFS leaves a file uncompressed only if the file is made no-copy-on-write while
/// it is still empty, which leaves it without checksums too. A file system with no such
/// flag refuses it, and the file is created all the same.
fn create_key_file(key_file: &Path) -> anyhow::Result<()> {
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(key_file)?;
    if file.metadata()?.len() == 0 {
        let _ignored = set_no_copy_on_write(&file);
    }
    Ok(())
}

/// `FS_NOCOW_FL` in `linux/fs.h`: the file's data is written in place.
#[cfg(target_os = "linux")]
const FS_NOCOW_FL: libc::c_int = 0x0080_0000;

/// The file's `FS_*_FL` flags, as `lsattr` shows them.
#[cfg(target_os = "linux")]
fn file_flags(file: &File) -> io::Result<libc::c_int> {
    use std::os::fd::AsRawFd;

    let mut flags: libc::c_int = 0;
    // SAFETY: `FS_IOC_GETFLAGS` writes an `int` through its argument, which points at one;
    // the descriptor is open.
    match unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) } {
        0 => Ok(flags),
        _ => Err(io::Error::last_os_error()),
    }
}

/// `FS_COMPR_FL` and `FS_NOCOMP_FL` in `linux/fs.h`: compress the file's data, or do not.
/// A new file takes either from its directory.
#[cfg(target_os = "linux")]
const FS_COMPRESSION_FLAGS: libc::c_int = 0x0000_0004 | 0x0000_0400;

#[cfg(target_os = "linux")]
fn set_file_flags(file: &File, flags: libc::c_int) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: `FS_IOC_SETFLAGS` reads an `int` through its argument, which points at one;
    // the descriptor is open.
    match unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_SETFLAGS, &flags) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "linux")]
fn set_no_copy_on_write(file: &File) -> io::Result<()> {
    // BTRFS refuses the flag to a file that has a compression flag, going by the flags
    // the file has before the call, so those are cleared in a call of their own.
    let flags = file_flags(file)?;
    let uncompressed = flags & !FS_COMPRESSION_FLAGS;
    if uncompressed != flags {
        set_file_flags(file, uncompressed)?;
    }
    set_file_flags(file, uncompressed | FS_NOCOW_FL)
}

#[cfg(not(target_os = "linux"))]
fn set_no_copy_on_write(_file: &File) -> io::Result<()> {
    Ok(())
}

impl ConnectionPool {
    fn open(path: &Path, num_readers: usize, options: SqliteOptions) -> anyhow::Result<Self> {
        let writer = Connection::open(path)?;
        Self::init_pragmas(&writer)?;
        Self::init_writer_pragmas(&writer)?;
        create_key_file(&key_file_path(path))?;
        Self::attach_key_file(&writer, path)?;
        Self::keep_key_pages_until_commit(&writer)?;
        writer.execute_batch(CREATE_TABLES_SQL)?;
        if options.long_row_files {
            Self::attach_long_row_file(&writer, path)?;
            writer.execute_batch(CREATE_LONG_ROW_TABLE_SQL)?;
        }

        // Readers load the schema with their first statement and keep it. One
        // that loaded it before the table existed, or that first loads it while
        // the writer holds the file, fails its read with "no such table" rather
        // than waiting: SQLite's check for a changed schema gives up silently
        // when it cannot take the lock. So readers are opened after the table
        // exists and read it once now, while nothing can hold the file.
        let mut readers = Vec::with_capacity(num_readers);
        for _ in 0..num_readers {
            let reader = Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            Self::init_pragmas(&reader)?;
            reader.prepare_cached(FETCH_VALUE_SQL)?;
            if options.long_row_files {
                Self::attach_long_row_file(&reader, path)?;
                reader.prepare_cached(FETCH_LONG_VALUE_SQL)?;
            }
            readers.push(parking_lot::Mutex::new(reader));
        }

        let lookup = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::init_pragmas(&lookup)?;
        Self::attach_key_file(&lookup, path)?;
        lookup.prepare_cached(FIND_ID_SQL)?;

        Ok(Self {
            readwrite: Mutex::new(writer),
            lookup: Mutex::new(lookup),
            readers,
            next_reader: AtomicUsize::new(0),
            read_timeout_ms: AtomicU64::new(BUSY_TIMEOUT.as_millis() as u64),
            key_read_ahead: options
                .key_read_ahead
                .then(|| File::open(key_file_path(path)).map(KeyReadAhead::new))
                .transpose()?,
        })
    }

    /// Makes the shard's key file, which sits beside its value file as `<shard>.keys.db`,
    /// part of `conn` under the name `keys`.
    fn attach_key_file(conn: &Connection, path: &Path) -> anyhow::Result<()> {
        let key_file = key_file_path(path);
        let key_file = key_file
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("key file path {key_file:?} is not UTF-8"))?;
        conn.execute("ATTACH DATABASE ?1 AS keys", [key_file])?;
        conn.execute_batch(&format!(
            "PRAGMA keys.synchronous=OFF;
            PRAGMA keys.journal_mode=OFF;
            PRAGMA keys.page_size={PAGE_SIZE};"
        ))?;
        Ok(())
    }

    /// Makes the shard's value file for long rows, which sits beside its value file as
    /// `<shard>.long.db`, part of `conn` under the name `long_rows`.
    fn attach_long_row_file(conn: &Connection, path: &Path) -> anyhow::Result<()> {
        let file = long_row_file_path(path);
        let file = file
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("value file path {file:?} is not UTF-8"))?;
        conn.execute("ATTACH DATABASE ?1 AS long_rows", [file])?;
        conn.execute_batch(&format!(
            "PRAGMA long_rows.synchronous=OFF;
            PRAGMA long_rows.journal_mode=OFF;
            PRAGMA long_rows.page_size={PAGE_SIZE};"
        ))?;
        Ok(())
    }

    /// Has the writer keep the key file pages that a write changes in memory until the write
    /// commits, however many they are: at most the key file, a shard at a time.
    ///
    /// SQLite otherwise writes changed pages out once they outgrow its page cache, which
    /// takes the file's exclusive lock. Key lookups hold the key file's shared lock while a
    /// write is under way, so the writer would wait `BUSY_TIMEOUT` for it, give up, and wait
    /// again for the next page. The value file is not looked up in, and its pages are
    /// written out as before.
    fn keep_key_pages_until_commit(writer: &Connection) -> anyhow::Result<()> {
        // The number of pages below which the key file's are not written out early.
        writer.execute_batch(&format!("PRAGMA keys.cache_spill={};", i32::MAX))?;
        Ok(())
    }

    fn init_pragmas(conn: &Connection) -> anyhow::Result<()> {
        conn.execute_batch(&format!(
            "PRAGMA synchronous=OFF;
            PRAGMA journal_mode=OFF;
            PRAGMA page_size={PAGE_SIZE};"
        ))?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Ok(())
    }

    /// Pragmas for the writer connection only; readers keep the defaults.
    fn init_writer_pragmas(conn: &Connection) -> anyhow::Result<()> {
        // Measurement probe. The default page cache (~2MiB) is far below the
        // per-shard index working set at tens of millions of rows, so
        // transactions spill and rewrite the same index pages many times.
        // Writer-only: sizing every reader's cache too would multiply the
        // memory cost by the reader count per shard.
        // Cached so a bad value warns once, not once per shard connection.
        static CACHE_KB: OnceLock<usize> = OnceLock::new();
        let kb = *CACHE_KB.get_or_init(|| parse_positive_env("BUCK2_PAGABLE_CACHE_KB", 0));
        if kb > 0 {
            conn.execute_batch(&format!("PRAGMA cache_size=-{kb};"))?;
        }
        Ok(())
    }

    fn get_readwrite(&self) -> MutexGuard<'_, Connection> {
        self.readwrite.lock().expect("lock poisoned")
    }

    /// Ends the read transaction of every reader and returns the readers, locked. Call with
    /// the writer mutex held, and hold the result until the write has committed: a reader
    /// that began a new transaction before then would hold the shared file lock again, and
    /// the writer cannot commit under it.
    fn pause_readers(&self) -> anyhow::Result<Vec<parking_lot::MutexGuard<'_, Connection>>> {
        if !retain_read_transactions() {
            return Ok(Vec::new());
        }
        let readers: Vec<_> = self.readers.iter().map(|reader| reader.lock()).collect();
        for reader in &readers {
            Self::end_read_transaction(reader)?;
        }
        Ok(readers)
    }

    fn end_read_transaction(conn: &Connection) -> rusqlite::Result<()> {
        if !conn.is_autocommit() {
            // Nothing to write on a connection that only reads: this releases the shared
            // lock, if the connection holds it, and switches it back to autocommit mode.
            conn.execute_batch("COMMIT")?;
        }
        Ok(())
    }

    /// Round-robin with try_lock to skip connections held by other threads.
    /// Waits for a reader if all readers are busy, and gives up when the wait runs out.
    fn get_reader(&self) -> Option<parking_lot::MutexGuard<'_, Connection>> {
        let start = self.next_reader.fetch_add(1, Ordering::Relaxed);
        let len = self.readers.len();
        for i in 0..len {
            if let Some(guard) = self.readers[(start + i) % len].try_lock() {
                return Some(guard);
            }
        }
        let timeout = Duration::from_millis(self.read_timeout_ms.load(Ordering::Relaxed));
        self.readers[start % len].try_lock_for(timeout)
    }

    #[cfg(test)]
    fn set_read_timeout(&self, timeout: Duration) -> anyhow::Result<()> {
        self.read_timeout_ms
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
        for reader in &self.readers {
            reader.lock().busy_timeout(timeout)?;
        }
        Ok(())
    }
}

impl Shard {
    fn open(
        path: &Path,
        num_readers: usize,
        shard_id: usize,
        queue_depth: usize,
        next_seq: Arc<AtomicU64>,
        options: SqliteOptions,
    ) -> anyhow::Result<Self> {
        let conns = ConnectionPool::open(path, num_readers, options)?;
        let next_id: i64 = conns.get_readwrite().query_row(
            if options.long_row_files {
                // The first odd id above every id in the shard's two value files.
                "SELECT (MAX(
                    (SELECT COALESCE(MAX(id), 0) FROM pagable_data),
                    (SELECT COALESCE(MAX(id), 0) FROM long_rows.pagable_data)
                ) + 1) | 1"
            } else {
                "SELECT COALESCE(MAX(id), 0) + 1 FROM pagable_data"
            },
            [],
            |row| row.get(0),
        )?;
        // A shard opened over a store that has rows was handed the keys of those rows.
        let mut filter = KeyFilter::new();
        if next_id > 1 {
            let conn = conns.get_readwrite();
            let mut keys = conn.prepare("SELECT key_lo, key_hi FROM keys.pagable_keys")?;
            let mut rows = keys.query([])?;
            while let Some(row) = rows.next()? {
                filter.add(hash_from_parts(row.get(0)?, row.get(1)?)?);
            }
        }
        let inner = Arc::new(ShardInner {
            conns,
            next_seq,
            stop_write: AtomicBool::new(false),
            write_state: Mutex::new(ShardWriteState {
                max_rows: write_buffer_rows(),
                max_bytes: write_buffer_bytes(),
                next_id: next_id as u64,
                filter,
                active_ids: RowIdsByHash::default(),
                writing_ids: None,
                writes_finished: 0,
                dropped_ids: RowIdsByHash::default(),
                active_buffer: Vec::with_capacity(WRITE_BUFFER_PREALLOC_ROWS),
                unwritten_first_seqs: VecDeque::new(),
                active_bytes: 0,
                spare_buffers: (0..IDLE_SPARE_WRITE_BUFFERS)
                    .map(|_| Vec::with_capacity(WRITE_BUFFER_PREALLOC_ROWS))
                    .collect(),
                pending_buffers: VecDeque::with_capacity(queue_depth),
                queue_depth,
                writing: false,
                shutdown: false,
                error: None,
            }),
            write_state_changed: Condvar::new(),
            long_row_files: options.long_row_files,
        });
        let writer_inner = inner.clone();
        let writer = std::thread::Builder::new()
            .name(format!("page-sql-{shard_id}"))
            .spawn(move || writer_inner.writer_loop())
            .map_err(|e| anyhow::anyhow!("failed to spawn sqlite page-out writer: {}", e))?;
        Ok(Self {
            inner,
            writer: Some(writer),
        })
    }

    fn flush(&self) -> anyhow::Result<()> {
        self.inner.flush()
    }

    #[inline]
    fn enqueue(&self, item: (ContentHash, Vec<u8>)) -> anyhow::Result<(u64, Option<u64>)> {
        self.inner.enqueue(item)
    }
}

impl Drop for Shard {
    fn drop(&mut self) {
        {
            let mut state = self.inner.write_state.lock().expect("lock poisoned");
            if !state.active_buffer.is_empty() {
                while !state.can_publish() && state.error.is_none() {
                    state = self
                        .inner
                        .write_state_changed
                        .wait(state)
                        .expect("lock poisoned");
                }
            }
            if !state.active_buffer.is_empty() && state.error.is_none() {
                state.queue_active_for_later_flush();
            }
            state.shutdown = true;
            self.inner.write_state_changed.notify_all();
        }
        if let Some(writer) = self.writer.take() {
            if let Err(payload) = writer.join() {
                eprintln!(
                    "Warning: sqlite page-out writer thread panicked: {}",
                    panic_payload_to_string(payload.as_ref())
                );
            }
        }
    }
}

impl ShardInner {
    fn flush(&self) -> anyhow::Result<()> {
        self.flush_until(None)
    }

    /// Hands what is buffered to the writer and waits for it to commit, until `deadline` if
    /// there is one. What has not committed by then is still buffered, or being written.
    fn flush_until(&self, deadline: Option<Instant>) -> anyhow::Result<()> {
        let mut state = self.write_state.lock().expect("lock poisoned");
        Self::check_error(&state)?;
        if !state.active_buffer.is_empty() {
            while !state.can_publish() {
                let Some(changed) = self.wait_for_change(state, deadline) else {
                    return Ok(());
                };
                state = changed;
                Self::check_error(&state)?;
            }
            if !state.active_buffer.is_empty() {
                state.queue_active_for_later_flush();
                self.write_state_changed.notify_all();
            }
        }
        while !state.pending_buffers.is_empty() || state.writing {
            let Some(changed) = self.wait_for_change(state, deadline) else {
                return Ok(());
            };
            state = changed;
            Self::check_error(&state)?;
        }
        Self::check_error(&state)?;
        state.trim_idle_write_buffers();
        Ok(())
    }

    /// Waits for the write state to change: for as long as that takes, or until `deadline`.
    /// `None` once the deadline has passed.
    fn wait_for_change<'a>(
        &self,
        state: MutexGuard<'a, ShardWriteState>,
        deadline: Option<Instant>,
    ) -> Option<MutexGuard<'a, ShardWriteState>> {
        let Some(deadline) = deadline else {
            return Some(self.write_state_changed.wait(state).expect("lock poisoned"));
        };
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())?;
        let (state, _timed_out) = self
            .write_state_changed
            .wait_timeout(state, left)
            .expect("lock poisoned");
        Some(state)
    }

    fn release_memory(&self) {
        let mut state = self.write_state.lock().expect("lock poisoned");
        state.trim_idle_write_buffers();
    }

    /// Takes a row for the shard and returns its id, and the sequence number that a ticket
    /// for it carries, or `None` if the row is committed already.
    ///
    /// A row with a key the shard was never handed takes the next id and is buffered for
    /// the writer thread. The filter says so of most such rows, and only the others are
    /// looked up: among the rows waiting to be written, then among the rows dropped before
    /// they were written, then in the key file. One found waiting or in the key file is not
    /// buffered again, and has the id it was given then. One found among the dropped rows is
    /// buffered under the id it had.
    ///
    /// Sequence numbers are assigned under the state lock, so the shard's rows are in
    /// sequence order.
    fn enqueue(&self, (hash, bytes): (ContentHash, Vec<u8>)) -> anyhow::Result<(u64, Option<u64>)> {
        // How many writes the shard had finished when the hash was last looked up.
        let mut looked_up_after = None;
        loop {
            let mut state = self.write_state.lock().expect("lock poisoned");
            Self::check_error(&state)?;
            state = self.queue_full_active_for_later_flush(state)?;
            debug_assert!(!state.active_is_full());

            let may_hold = state.filter.may_hold(hash);
            let mut dropped_id = None;
            if may_hold {
                if let Some(id) = state.queued_id(hash) {
                    // Later than the sequence number of the row waiting, so not covered
                    // before that row commits.
                    return Ok((id, Some(self.next_seq.fetch_add(1, Ordering::Relaxed))));
                }
                dropped_id = state.dropped_ids.remove(&hash);
                if dropped_id.is_none() && looked_up_after != Some(state.writes_finished) {
                    // The key file is read without the state lock. A row handed over
                    // meanwhile is among those waiting when the lock is taken again, unless
                    // a write finished in between and took it to the key file: then the
                    // key file is read again.
                    looked_up_after = Some(state.writes_finished);
                    drop(state);
                    if let Some(id) = self.find_stored(hash)? {
                        return Ok((id, None));
                    }
                    continue;
                }
            }

            let id = match dropped_id {
                Some(id) => id,
                None => {
                    let id = if self.long_row_files {
                        let id = state.next_id + u64::from(is_long_row(bytes.len()));
                        state.next_id += 2;
                        id
                    } else {
                        let id = state.next_id;
                        state.next_id += 1;
                        id
                    };
                    // The filter already answers "may hold" for the hash, as it does for a
                    // dropped row whose id is no longer remembered and that is handed over
                    // again. Adding it again would count towards the filter's next part.
                    if !may_hold {
                        state.filter.add(hash);
                    }
                    id
                }
            };
            state.active_ids.insert(hash, id);
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            if state.active_buffer.is_empty() {
                state.unwritten_first_seqs.push_back(seq);
            }
            state.active_bytes += bytes.len();
            state.active_buffer.push(QueuedRow { hash, id, bytes });
            if state.active_is_full() {
                drop(self.queue_full_active_for_later_flush(state)?);
            }
            return Ok((id, Some(seq)));
        }
    }

    /// The id of the committed row with this content hash, if there is one.
    fn find_stored(&self, hash: ContentHash) -> anyhow::Result<Option<u64>> {
        let lookup = self.conns.lookup.lock().expect("lock poisoned");
        if lookup.is_autocommit() {
            lookup.execute_batch("BEGIN")?;
        }
        let (key_lo, key_hi) = hash_parts(hash);
        let started = Instant::now();
        let id: Option<i64> = lookup
            .prepare_cached(FIND_ID_SQL)?
            .query_row(rusqlite::params![key_lo, key_hi], |row| row.get(0))
            .optional()?;
        if let Some(key_read_ahead) = &self.conns.key_read_ahead {
            key_read_ahead.after_lookup(started.elapsed());
        }
        Ok(id.map(|id| id as u64))
    }

    fn oldest_unwritten_seq(&self) -> Option<u64> {
        self.write_state
            .lock()
            .expect("lock poisoned")
            .oldest_unwritten_seq()
    }

    /// See [`PagableStorage::discard_unwritten`]. The rows a cut write already
    /// inserted stay in the file as orphans of a content-addressed cache, which
    /// a later page-out finds already present.
    fn discard_unwritten(&self) {
        let mut guard = self.write_state.lock().expect("lock poisoned");
        let state = &mut *guard;
        if state.writing {
            self.stop_write.store(true, Ordering::Relaxed);
        }
        // A row dropped here is not written, so it is no longer a row waiting to be written.
        // Its id is kept for when a row with its key is handed over again: rows committed
        // before now may refer to it.
        let dropped = state.active_buffer.len()
            + state
                .pending_buffers
                .iter()
                .map(|buffer| buffer.rows.len())
                .sum::<usize>();
        if state.dropped_ids.len() + dropped > MAX_DROPPED_ROWS_REMEMBERED {
            state.dropped_ids.clear();
        }
        for PendingBuffer { mut rows, ids } in state.pending_buffers.drain(..) {
            move_ids(&mut state.dropped_ids, ids);
            rows.clear();
            state.spare_buffers.push(rows);
        }
        let active_ids = std::mem::take(&mut state.active_ids);
        move_ids(&mut state.dropped_ids, active_ids);
        state.active_buffer.clear();
        state.active_bytes = 0;
        state.unwritten_first_seqs.clear();
        // The ids of the rows in the write in progress are not kept. Those it has taken are
        // found in the key file once it has committed; until then, a row handed over with the
        // key of one of them takes a new id and is written under it as well. Those it has
        // not taken are dropped, and take new ids if they are handed over again.
        state.writing_ids = None;
        self.write_state_changed.notify_all();
    }

    fn queue_full_active_for_later_flush<'a>(
        &self,
        mut state: MutexGuard<'a, ShardWriteState>,
    ) -> anyhow::Result<MutexGuard<'a, ShardWriteState>> {
        if !state.active_is_full() {
            return Ok(state);
        }

        while !state.can_publish() {
            state = self.write_state_changed.wait(state).expect("lock poisoned");
            Self::check_error(&state)?;
            if !state.active_is_full() {
                return Ok(state);
            }
        }

        if state.active_is_full() {
            state.queue_active_for_later_flush();
            // Blocked producers share the condvar with the writer; a single
            // wake-up could land on one of them and leave the writer asleep.
            self.write_state_changed.notify_all();
        }
        Ok(state)
    }

    fn writer_loop(&self) {
        let mut state = self.write_state.lock().expect("lock poisoned");
        loop {
            // Wait until producers publish a buffer, final flush asks us
            // to drain a partial one, or shutdown/error stops the writer.
            while state.pending_buffers.is_empty() && !state.shutdown && state.error.is_none() {
                state = self.write_state_changed.wait(state).expect("lock poisoned");
            }
            if state.error.is_some() || (state.pending_buffers.is_empty() && state.shutdown) {
                return;
            }
            state.writing = true;

            while state.error.is_none() && !state.pending_buffers.is_empty() {
                // Fetch a pending buffer for writing to the database.
                let PendingBuffer {
                    rows: mut items,
                    ids,
                } = state
                    .pending_buffers
                    .pop_front()
                    .expect("writer was woken with no pending work");
                state.writing_ids = Some(ids);
                // One freed pending slot can only unblock one producer.
                self.write_state_changed.notify_one();
                drop(state);

                // Write the items to the database, catching any panics so that we can clean up.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.write_items_impl(&items)
                }))
                .map_err(|payload| {
                    format!(
                        "sqlite page-out writer panicked: {}",
                        panic_payload_to_string(payload.as_ref())
                    )
                })
                .and_then(|result| result.map_err(|e| format!("{e:#}")));

                // Return the empty buffer back to the spares.
                items.clear();
                state = self.write_state.lock().expect("lock poisoned");
                state.spare_buffers.push(items);
                // Committed rows are found in the key file.
                state.writing_ids = None;
                state.writes_finished += 1;
                // A discard during the write already dropped this buffer's
                // frontier entry, whether or not the write finished.
                let discarded = self.stop_write.swap(false, Ordering::Relaxed);
                if let Err(e) = result {
                    state.error = Some(e);
                } else if !discarded {
                    state.unwritten_first_seqs.pop_front();
                }
            }

            state.writing = false;
            // Draining or error completion can satisfy every concurrent flush waiter.
            self.write_state_changed.notify_all();
        }
    }

    fn write_items_impl(&self, items: &[QueuedRow]) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }

        let mut conn = self.conns.get_readwrite();
        // Declared before the transaction, so released after it has committed.
        let _readers = self.conns.pause_readers()?;
        let tx = conn.transaction()?;
        insert_items(&tx, items, &self.stop_write, self.long_row_files)?;
        // A key lookup's read transaction holds the shared lock on the key file, which the
        // commit cannot be made under. Held until the commit is done.
        let lookup = self.conns.lookup.lock().expect("lock poisoned");
        ConnectionPool::end_read_transaction(&lookup)?;
        tx.commit()?;
        Ok(())
    }

    #[inline]
    fn check_error(state: &ShardWriteState) -> anyhow::Result<()> {
        match &state.error {
            Some(e) => Err(anyhow::anyhow!("sqlite page-out writer failed: {}", e)),
            None => Ok(()),
        }
    }
}

fn panic_payload_to_string(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}

impl SqliteBackedPagableStorage {
    /// Creates a new SQLite-backed storage in the given directory.
    pub fn try_new(path: &Path) -> anyhow::Result<Self> {
        Self::try_new_with(path, SqliteOptions::default())
    }

    /// As [`Self::try_new`], doing what `options` says as well.
    pub fn try_new_with(path: &Path, options: SqliteOptions) -> anyhow::Result<Self> {
        std::fs::create_dir_all(path)?;

        // Readers only serve page-in. Keep the total connection count bounded
        // now that writers are sharded across database files.
        let num_shards = NUM_SHARDS;
        let queue_depth = queue_depth();
        let next_seq = Arc::new(AtomicU64::new(1));
        let readers_per_shard = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .div_ceil(num_shards)
            .clamp(1, 2);
        let shards = (0..num_shards)
            .map(|i| {
                Shard::open(
                    &path.join(format!("pagable.{i}.db")),
                    readers_per_shard,
                    i,
                    queue_depth,
                    next_seq.clone(),
                    options,
                )
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        // Every shard's connections are opened alike.
        let max_row_bytes = max_row_bytes(&shards[0].inner.conns.get_readwrite())?;

        Ok(Self {
            shards,
            next_seq,
            arcs: DeserializedArcCache::new(),
            storage_context: StorageContext::new(),
            busy_read_retries: AtomicU64::new(0),
            max_row_bytes,
        })
    }

    /// How many reads so far waited `BUSY_TIMEOUT` for a shard's lock and were
    /// tried again.
    pub fn busy_read_retries(&self) -> u64 {
        self.busy_read_retries.load(Ordering::Relaxed)
    }

    /// The shard that holds the rows whose content has this hash.
    #[inline]
    fn shard_of_content(&self, content: ContentHash) -> usize {
        (content.get() % self.shards.len() as u128) as usize
    }

    /// Where the row with this key is.
    #[inline]
    fn location_of(key: &DataKey) -> anyhow::Result<RowLocation> {
        RowLocation::of_key(key)
            .ok_or_else(|| anyhow::anyhow!("{key:?} is not the key of a row of this store"))
    }

    /// The shard that holds the row with this key.
    #[cfg(test)]
    fn shard_for(&self, key: &DataKey) -> anyhow::Result<&Shard> {
        Ok(&self.shards[Self::location_of(key)?.shard])
    }

    fn fetch_data_read(&self, key: &DataKey) -> anyhow::Result<Arc<PagableData>> {
        let location = Self::location_of(key)?;
        let shard = &self.shards[location.shard];
        let id = location.id.get() as i64;
        let read_once = || -> Result<Option<Vec<u8>>, (&'static str, rusqlite::Error)> {
            // No reader in time means a write batch has them all. That is the same wait,
            // for the same write, as SQLite's for the file's lock, and is reported as one.
            let conn = shard
                .inner
                .conns
                .get_reader()
                .ok_or_else(|| ("wait for a reader connection", busy_error()))?;
            if retain_read_transactions() && conn.is_autocommit() {
                // Switches the connection out of autocommit mode, and nothing more: the
                // lookup below takes the shared lock, and now keeps it when it is done.
                conn.execute_batch("BEGIN")
                    .map_err(|e| ("begin read transaction", e))?;
            }
            let long = shard.inner.long_row_files && is_long_row_id(location.id.get());
            let mut fetch_value = conn
                .prepare_cached(if long {
                    FETCH_LONG_VALUE_SQL
                } else {
                    FETCH_VALUE_SQL
                })
                .map_err(|e| ("prepare", e))?;
            fetch_value
                .query_row([id], |row| row.get(0))
                .optional()
                .map_err(|e| ("fetch", e))
        };
        // Each attempt takes and releases a reader, so a retry does not hold
        // one across its wait.
        let read = || -> anyhow::Result<Option<Vec<u8>>> {
            let mut waits = 0;
            loop {
                match read_once() {
                    Ok(row) => return Ok(row),
                    Err((_, error)) if is_busy(&error) && waits < BUSY_READ_RETRIES => {
                        waits += 1;
                        self.busy_read_retries.fetch_add(1, Ordering::Relaxed);
                    }
                    Err((what, error)) => {
                        return Err(sqlite_read_error(key, what, error, waits + 1));
                    }
                }
            }
        };
        let bytes = match read()? {
            Some(bytes) => bytes,
            None => {
                // A returned key may still be in the shard's write buffers.
                // `read` releases its SQLite reader before waiting for the writer.
                shard.flush()?;
                read()?.ok_or_else(|| anyhow::anyhow!("fetch failed for key {:?}: no row", key))?
            }
        };
        Self::decode_pagable_data(&bytes, key)
    }

    /// A row as stored: the lengths of its data and of its list of references, its check
    /// byte, the data, then each reference ([`RowLocation::write_reference`]).
    fn encode_pagable_data(data: &PagableData, check: u8) -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(ROW_HEADER_LEN + data.data.len() + data.arcs.len() * 6);
        bytes.extend_from_slice(&(data.data.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&(data.arcs.len() as u64).to_le_bytes());
        bytes.push(check);
        bytes.extend_from_slice(&data.data);
        for arc in &data.arcs {
            RowLocation::of_key(arc)
                .and_then(|location| location.write_reference(&mut bytes))
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "a row refers to {arc:?}, which is not the key of a row of this store"
                    )
                })?;
        }
        Ok(bytes)
    }

    pub fn shrink_memory(&self) {
        for shard in &self.shards {
            if let Ok(conn) = shard.inner.conns.readwrite.lock() {
                let _unused = conn.execute_batch("PRAGMA shrink_memory;");
            }
            for reader in &shard.inner.conns.readers {
                let conn = reader.lock();
                let _unused = ConnectionPool::end_read_transaction(&conn);
                let _unused = conn.execute_batch("PRAGMA shrink_memory;");
            }
            if let Ok(conn) = shard.inner.conns.lookup.lock() {
                let _unused = ConnectionPool::end_read_transaction(&conn);
                let _unused = conn.execute_batch("PRAGMA shrink_memory;");
            }
        }
    }

    fn decode_pagable_data(bytes: &[u8], key: &DataKey) -> anyhow::Result<Arc<PagableData>> {
        let corrupt = |what: &str| anyhow::anyhow!("corrupt sqlite entry for key {key:?}: {what}");
        if bytes.len() < ROW_HEADER_LEN {
            return Err(corrupt("too short for header"));
        }
        let data_len = u64::from_le_bytes(bytes[..8].try_into()?) as usize;
        let arcs_len = u64::from_le_bytes(bytes[8..16].try_into()?) as usize;
        let check = bytes[16];
        if RowLocation::of_key(key).is_none_or(|location| location.check != check) {
            return Err(anyhow::anyhow!(
                "the row read for key {key:?} is not the row the key names: its check byte is \
                 {check:#04x}"
            ));
        }
        let data_end = data_len
            .checked_add(ROW_HEADER_LEN)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| corrupt("its data is longer than the entry"))?;
        // A reference takes two bytes or more.
        if arcs_len > (bytes.len() - data_end) / 2 {
            return Err(corrupt("more references than bytes left for them"));
        }
        let data = bytes[ROW_HEADER_LEN..data_end].to_vec();
        let mut at = data_end;
        let arcs = (0..arcs_len)
            .map(|_| {
                let location = RowLocation::read_reference(bytes, &mut at).ok_or_else(|| {
                    corrupt("a reference is cut off or names no row of the store")
                })?;
                Ok(location.key())
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Arc::new(PagableData { data, arcs }))
    }
}

/// Appends `value` in 7-bit groups, lowest first, each but the last with its top bit set.
fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Reads what [`put_varint`] wrote at `*at`, and moves `*at` past it.
fn take_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..u64::BITS).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

#[async_trait::async_trait]
impl PagableStorage for SqliteBackedPagableStorage {
    fn arc_cache(&self) -> &DeserializedArcCache {
        &self.arcs
    }

    fn fetch_data_blocking(&self, key: &DataKey) -> anyhow::Result<Arc<PagableData>> {
        self.fetch_data_read(key)
    }

    #[cfg(any(feature = "tokio", test))]
    async fn fetch_data(&self, key: &DataKey) -> anyhow::Result<Arc<PagableData>> {
        self.fetch_data_read(key)
    }

    #[cfg(not(any(feature = "tokio", test)))]
    async fn fetch_data(&self, _key: &DataKey) -> anyhow::Result<Arc<PagableData>> {
        Err(anyhow::anyhow!("sqlite backend requires tokio feature"))
    }

    fn schedule_for_paging(&self, _arc: Box<dyn ArcEraseDyn>) {
        panic!("schedule_for_paging not implemented");
    }

    fn storage_context(&self) -> &StorageContext {
        &self.storage_context
    }

    fn store_data_ticketed(&self, data: PagableData) -> anyhow::Result<(DataKey, WriteTicket)> {
        // A row names the rows it refers to by their keys, and equal rows have one key, so
        // this is a hash of all the row holds.
        let content = data.content_hash();
        let check = check_byte_of(content);
        let bytes = Self::encode_pagable_data(&data, check)?;
        if bytes.len() > self.max_row_bytes {
            return Err(anyhow::anyhow!(
                "A row of {} ({} bytes) is over the {} ({} bytes) that a row of the SQLite paging store can hold",
                ByteSize::b(bytes.len() as u64).display().iec(),
                bytes.len(),
                ByteSize::b(self.max_row_bytes as u64).display().iec(),
                self.max_row_bytes,
            ));
        }
        let shard = self.shard_of_content(content);
        let (id, seq) = self.shards[shard].enqueue((content, bytes))?;
        let id = NonZeroU64::new(id).ok_or_else(|| anyhow::anyhow!("a row was given id 0"))?;
        let ticket = seq.map_or(WriteTicket::DURABLE, |seq| WriteTicket::new(shard, seq));
        Ok((RowLocation { shard, id, check }.key(), ticket))
    }

    fn commit_frontier(&self) -> CommitFrontier {
        // A shard with nothing unwritten has committed every row it was given
        // so far. Sequence numbers are assigned under the shard's state lock,
        // so a row enqueued after the shard is inspected gets at least the
        // value read here.
        let next_seq = self.next_seq.load(Ordering::Relaxed);
        CommitFrontier::new(
            self.shards
                .iter()
                .map(|shard| shard.inner.oldest_unwritten_seq().unwrap_or(next_seq))
                .collect(),
        )
    }

    fn discard_unwritten(&self) {
        for shard in &self.shards {
            shard.inner.discard_unwritten();
        }
    }

    fn flush(&self) -> anyhow::Result<()> {
        std::thread::scope(|scope| {
            let handles: Vec<_> = self
                .shards
                .iter()
                .map(|shard| scope.spawn(move || shard.flush().map(drop)))
                .collect();
            for handle in handles {
                handle.join().expect("flush thread panicked")?;
            }
            anyhow::Ok(())
        })?;
        Ok(())
    }

    fn flush_within(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        std::thread::scope(|scope| {
            for shard in &self.shards {
                // A writer that has failed says so to the flush that waits for all of it.
                scope.spawn(move || drop(shard.inner.flush_until(Some(deadline))));
            }
        });
    }

    fn release_memory(&self) {
        for shard in &self.shards {
            shard.inner.release_memory();
        }
        self.shrink_memory();
    }
}

/// The two halves of a content hash, as the key file records them.
fn hash_parts(hash: ContentHash) -> (i64, i64) {
    (
        (hash.get() as u64) as i64,
        ((hash.get() >> 64) as u64) as i64,
    )
}

/// The content hash that [`hash_parts`] gave these two halves for.
fn hash_from_parts(key_lo: i64, key_hi: i64) -> anyhow::Result<ContentHash> {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&(key_lo as u64).to_ne_bytes());
    bytes[8..].copy_from_slice(&(key_hi as u64).to_ne_bytes());
    ContentHash::from_stored_bytes(bytes)
}

/// Writes `items` under their row ids, in the order given, and records with its row id each
/// key that the shard did not already hold.
///
/// Once `stop` is set no further row is taken. The transaction stays committable either way.
///
/// `long_row_files` is [`SqliteOptions::long_row_files`].
fn insert_items(
    tx: &rusqlite::Transaction<'_>,
    items: &[QueuedRow],
    stop: &AtomicBool,
    long_row_files: bool,
) -> anyhow::Result<()> {
    // Keys are content hashes. Recording them in key order writes each page of the key file
    // once, whatever order their values are in.
    let mut by_key: Vec<usize> = (0..items.len()).collect();
    by_key.sort_unstable_by_key(|&i| items[i].hash.get());
    let mut taken = vec![false; items.len()];
    let mut insert_key = tx.prepare_cached(INSERT_KEY_SQL)?;
    for i in by_key {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let (key_lo, key_hi) = hash_parts(items[i].hash);
        insert_key.execute(rusqlite::params![key_lo, key_hi, items[i].id as i64])?;
        taken[i] = true;
    }

    // Every row taken above is written, `stop` or not: a later page-out takes a row whose key
    // it finds for stored, so a key without its row would stay that way. Taking the keys back
    // out instead is another pass over the key file, which costs more than writing the rows.
    //
    // That includes a row whose key was recorded with another row's id already. Its own id
    // has been handed out, and an id handed out is one its row is stored under. It happens
    // only to a row handed over while a write that a discard cut short was still committing
    // a row equal to it.
    let mut insert_value = tx.prepare_cached(INSERT_VALUE_SQL)?;
    let mut insert_long_value = long_row_files
        .then(|| tx.prepare_cached(INSERT_LONG_VALUE_SQL))
        .transpose()?;
    for (row, taken) in items.iter().zip(taken) {
        if taken {
            let insert = match &mut insert_long_value {
                Some(insert_long_value) if is_long_row_id(row.id) => insert_long_value,
                _ => &mut insert_value,
            };
            insert.execute(rusqlite::params![row.id as i64, row.bytes])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    use pagable::storage::data::ContentHash;

    use super::*;

    struct TempStorageDir {
        path: PathBuf,
    }

    impl TempStorageDir {
        fn new(test_name: &str) -> anyhow::Result<Self> {
            let id = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
            let path = std::env::temp_dir().join(format!(
                "pagable_storage_sqlite_{test_name}_{}_{}",
                std::process::id(),
                id
            ));
            std::fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempStorageDir {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.path));
        }
    }

    fn pagable_data(data: &[u8], arcs: Vec<DataKey>) -> PagableData {
        PagableData {
            data: data.to_vec(),
            arcs,
        }
    }

    /// The shard of the row with this key.
    fn shard_id_of(key: DataKey) -> u128 {
        RowLocation::of_key(&key).expect("the key of a row").shard as u128
    }

    /// The row id of the row with this key.
    fn row_id_of(key: DataKey) -> i64 {
        key.get() as u64 as i64
    }

    fn data_in_shard(shard_id: u128, label: &str) -> PagableData {
        (0..10000)
            .map(|i| pagable_data(format!("{label}-{i}").as_bytes(), Vec::new()))
            .find(|data| data.content_hash().get() % NUM_SHARDS as u128 == shard_id)
            .expect("fixture should find a key in the requested shard")
    }

    fn warm_retained_readers(
        storage: &SqliteBackedPagableStorage,
        key: DataKey,
    ) -> anyhow::Result<()> {
        let pool = &storage.shard_for(&key)?.inner.conns;
        for _ in &pool.readers {
            storage.fetch_data_blocking(&key)?;
        }
        for reader in &pool.readers {
            assert!(!reader.lock().is_autocommit());
        }
        Ok(())
    }

    #[test]
    fn sqlite_retained_readers_see_pending_rows_and_release_snapshots() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("retained_pending_read")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let warm = storage.store_data(pagable_data(b"warm", Vec::new()))?;
        storage.flush()?;
        warm_retained_readers(&storage, warm)?;

        let data = data_in_shard(shard_id_of(warm), "pending");
        let expected = data.data.clone();
        let key = storage.store_data(data)?;
        assert_eq!(storage.fetch_data_blocking(&key)?.data, expected);
        storage.release_memory();
        for shard in &storage.shards {
            for reader in &shard.inner.conns.readers {
                assert!(reader.lock().is_autocommit());
            }
        }
        assert_eq!(storage.fetch_data_blocking(&key)?.data, expected);
        Ok(())
    }

    #[test]
    fn sqlite_retained_readers_do_not_block_automatic_writes() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("retained_automatic_write")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let warm = storage.store_data(pagable_data(b"concurrent warm", Vec::new()))?;
        storage.flush()?;
        warm_retained_readers(&storage, warm)?;
        let shard = storage.shard_for(&warm)?;
        shard.inner.write_state.lock().unwrap().max_rows = 1;
        let start = std::sync::Barrier::new(3);

        std::thread::scope(|scope| -> anyhow::Result<()> {
            let readers: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| -> anyhow::Result<()> {
                        start.wait();
                        for _ in 0..200 {
                            assert_eq!(
                                storage.fetch_data_blocking(&warm)?.data,
                                b"concurrent warm"
                            );
                        }
                        Ok(())
                    })
                })
                .collect();
            start.wait();
            let shard_id = shard_id_of(warm);
            let first = storage.store_data(data_in_shard(shard_id, "automatic first"))?;
            let second = storage.store_data(data_in_shard(shard_id, "automatic second"))?;

            let state = shard.inner.write_state.lock().unwrap();
            let (state, timeout) = shard
                .inner
                .write_state_changed
                .wait_timeout_while(state, Duration::from_secs(5), |state| {
                    !state.pending_buffers.is_empty() || state.writing
                })
                .unwrap();
            assert!(
                !timeout.timed_out(),
                "automatic writer should drain without a flush"
            );
            ShardInner::check_error(&state)?;
            drop(state);
            assert_eq!(
                shard.inner.conns.get_readwrite().query_row(
                    "SELECT COUNT(*) FROM pagable_data WHERE id=?",
                    [row_id_of(first)],
                    |row| row.get::<_, usize>(0),
                )?,
                1,
            );
            for reader in readers {
                reader.join().expect("reader should not panic")?;
            }
            storage.fetch_data_blocking(&second)?;
            Ok(())
        })
    }

    #[test]
    fn sqlite_reads_pending_rows_without_explicit_flush() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("pending_read")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let arcs = vec![DataKey::testing_new(17)];
        let key = storage.store_data(pagable_data(b"pending", arcs.clone()))?;
        assert_eq!(
            key,
            storage.store_data(pagable_data(b"pending", arcs.clone()))?
        );
        let fetched = storage.fetch_data_blocking(&key)?;
        assert_eq!(fetched.data, b"pending");
        assert_eq!(fetched.arcs, arcs);
        assert_eq!(shard_row_count(storage.shard_for(&key)?)?, 1);
        assert!(
            storage
                .fetch_data_blocking(&DataKey::testing_new(123))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn sqlite_pending_read_reports_writer_failure() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("pending_read_failure")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let key = storage.store_data(pagable_data(b"pending failure", Vec::new()))?;
        storage
            .shard_for(&key)?
            .inner
            .write_state
            .lock()
            .unwrap()
            .error = Some("injected write failure".to_owned());
        let error = storage
            .fetch_data_blocking(&key)
            .err()
            .expect("pending row must report the writer failure");
        assert!(format!("{error:#}").contains("injected write failure"));
        Ok(())
    }

    /// Has SQLite take records of at most `record_bytes` in every shard of `storage`, and
    /// `storage` know it.
    fn limit_record_bytes(
        storage: &mut SqliteBackedPagableStorage,
        record_bytes: i32,
    ) -> anyhow::Result<()> {
        for shard in &storage.shards {
            shard
                .inner
                .conns
                .get_readwrite()
                .set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, record_bytes)?;
        }
        storage.max_row_bytes = max_row_bytes(&storage.shards[0].inner.conns.get_readwrite())?;
        Ok(())
    }

    #[test]
    fn sqlite_refuses_a_row_over_the_length_limit_and_goes_on_writing() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("row_over_length_limit")?;
        let mut storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        limit_record_bytes(&mut storage, 100_000)?;
        let data_stored_as = |bytes: usize| vec![7; bytes - ROW_HEADER_LEN];

        let before = storage.store_data(pagable_data(b"before", Vec::new()))?;
        let over = data_stored_as(storage.max_row_bytes + 1);
        let error = storage
            .store_data(pagable_data(&over, Vec::new()))
            .expect_err("SQLite does not take the row");
        assert!(
            format!("{error:#}").contains("(99985 bytes) is over the 97.6 KiB (99984 bytes)"),
            "{error:#}"
        );

        let longest = data_stored_as(storage.max_row_bytes);
        let longest_key = storage.store_data(pagable_data(&longest, Vec::new()))?;
        storage.flush()?;
        assert_eq!(storage.fetch_data_blocking(&before)?.data, b"before");
        assert_eq!(storage.fetch_data_blocking(&longest_key)?.data, longest);
        Ok(())
    }

    /// A shard held exclusively, as it is while the writer commits, times a
    /// read out with a message that names the cause; the read succeeds once
    /// the lock is released.
    #[test]
    fn sqlite_read_reports_a_busy_timeout_distinctly() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("busy_timeout")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let key = storage.store_data(pagable_data(b"busy", Vec::new()))?;
        storage.flush()?;
        let shard = storage.shard_for(&key)?;
        // The production timeout would make this test take that long.
        shard
            .inner
            .conns
            .set_read_timeout(Duration::from_millis(50))?;

        let writer = shard.inner.conns.readwrite.lock().unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE;")?;
        let error = storage
            .fetch_data_blocking(&key)
            .err()
            .expect("a read of an exclusively locked shard times out");
        writer.execute_batch("COMMIT;")?;
        drop(writer);
        assert!(
            format!("{error:#}").contains("SQLITE_BUSY"),
            "the timeout is named as such: {error:#}"
        );
        assert!(
            format!("{error:#}").contains("gave up after 3 waits"),
            "the error counts every wait: {error:#}"
        );
        assert_eq!(storage.busy_read_retries(), 2);
        assert_eq!(storage.fetch_data_blocking(&key)?.data, b"busy");
        Ok(())
    }

    /// Reads race the writer for rows that are stored but not written yet, in
    /// every shard and across many small write batches. A read that finds no
    /// row waits for the write and then sees it, whichever reader connection
    /// it gets and whatever transaction that connection had open.
    #[test]
    fn sqlite_reads_see_rows_being_written_in_many_batches() -> anyhow::Result<()> {
        const ROWS: usize = 2000;
        let dir = TempStorageDir::new("read_while_writing")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        for shard in &storage.shards {
            shard.inner.write_state.lock().unwrap().max_rows = 4;
        }
        let (send, receive) = std::sync::mpsc::channel::<(DataKey, Vec<u8>)>();
        let receive = Mutex::new(receive);

        std::thread::scope(|scope| -> anyhow::Result<()> {
            let readers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| -> anyhow::Result<usize> {
                        let mut read = 0;
                        loop {
                            let next = receive.lock().unwrap().recv();
                            let Ok((key, expected)) = next else {
                                return Ok(read);
                            };
                            assert_eq!(storage.fetch_data_blocking(&key)?.data, expected);
                            read += 1;
                        }
                    })
                })
                .collect();
            for i in 0..ROWS {
                let bytes = format!("row {i}").into_bytes();
                let key = storage.store_data(pagable_data(&bytes, Vec::new()))?;
                send.send((key, bytes)).unwrap();
            }
            drop(send);
            let mut read = 0;
            for reader in readers {
                read += reader.join().expect("reader should not panic")?;
            }
            assert_eq!(read, ROWS);
            Ok(())
        })
    }

    /// A write batch holds every reader connection of its shard. A read that
    /// arrives meanwhile gives up after the same waits as one that meets
    /// SQLite's lock, and the readers are usable afterwards.
    #[test]
    fn sqlite_read_gives_up_waiting_for_a_reader_connection() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("reader_wait")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let key = storage.store_data(pagable_data(b"waited", Vec::new()))?;
        storage.flush()?;
        let shard = storage.shard_for(&key)?;
        shard
            .inner
            .conns
            .set_read_timeout(Duration::from_millis(50))?;

        let readers = &shard.inner.conns.readers;
        let held: Vec<_> = readers.iter().map(|reader| reader.lock()).collect();
        let error = storage
            .fetch_data_blocking(&key)
            .err()
            .expect("a read gives up when every reader is held");
        drop(held);
        assert!(
            format!("{error:#}").contains("gave up after 3 waits"),
            "the error counts every wait: {error:#}"
        );
        assert!(pagable::is_transient_read_error(&error));
        assert_eq!(storage.busy_read_retries(), 2);
        assert_eq!(storage.fetch_data_blocking(&key)?.data, b"waited");
        Ok(())
    }

    /// A read that meets the lock while a commit is in progress succeeds once
    /// the commit is done, on one of its retries.
    #[test]
    fn sqlite_read_retries_after_a_busy_timeout() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("busy_retry")?;
        let storage = Arc::new(SqliteBackedPagableStorage::try_new(&dir.path)?);
        let key = storage.store_data(pagable_data(b"retried", Vec::new()))?;
        storage.flush()?;
        let shard = storage.shard_for(&key)?;
        shard
            .inner
            .conns
            .set_read_timeout(Duration::from_millis(50))?;

        let writer = shard.inner.conns.readwrite.lock().unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE;")?;
        let reader = std::thread::spawn({
            let storage = Arc::clone(&storage);
            move || storage.fetch_data_blocking(&key)
        });
        // Release the lock once the read has waited for it once, so the read
        // succeeds on a retry whatever the thread timing.
        while storage.busy_read_retries() == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        writer.execute_batch("COMMIT;")?;
        drop(writer);
        let data = reader
            .join()
            .expect("the reading thread does not panic")
            .expect("the read succeeds once the commit is done");
        assert_eq!(data.data, b"retried");
        assert!(storage.busy_read_retries() >= 1);
        Ok(())
    }

    fn shard_row_count(shard: &Shard) -> anyhow::Result<usize> {
        shard.flush()?;
        let conn = shard.inner.conns.readwrite.lock().expect("lock poisoned");
        Ok(
            conn.query_row("SELECT COUNT(*) FROM pagable_data", [], |row| {
                row.get::<_, i64>(0)
            })? as usize,
        )
    }

    /// A queued row is not covered by the frontier until its buffer commits.
    #[test]
    fn sqlite_frontier_covers_a_row_once_its_buffer_commits() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("frontier")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let (_key, ticket) = storage.store_data_ticketed(pagable_data(b"queued", Vec::new()))?;
        assert_ne!(ticket, WriteTicket::DURABLE);
        assert!(!storage.commit_frontier().covers(&ticket));
        assert!(storage.commit_frontier().covers(&WriteTicket::DURABLE));
        storage.flush()?;
        assert!(storage.commit_frontier().covers(&ticket));
        Ok(())
    }

    /// The evictor compares tickets against a frontier it took earlier; a row
    /// enqueued on an idle shard after that must not count as committed.
    #[test]
    fn sqlite_frontier_does_not_cover_rows_enqueued_after_it() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("stale_frontier")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let idle = storage.commit_frontier();
        let (_key, ticket) = storage.store_data_ticketed(pagable_data(b"later", Vec::new()))?;
        assert!(!idle.covers(&ticket));
        storage.flush()?;
        assert!(
            !idle.covers(&ticket),
            "a frontier describes the commits as of when it was taken"
        );
        assert!(storage.commit_frontier().covers(&ticket));
        Ok(())
    }

    /// A store opened over the files of an earlier one holds that store's rows: a row equal to
    /// one of them is that row, and is not written again.
    #[test]
    fn sqlite_reopened_store_does_not_store_a_row_again() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("reopened")?;
        let key = {
            let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
            let key = storage.store_data(data_in_shard(0, "row"))?;
            storage.flush()?;
            key
        };

        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let (again, ticket) = storage.store_data_ticketed(data_in_shard(0, "row"))?;
        assert_eq!(again, key);
        assert_eq!(ticket, WriteTicket::DURABLE, "the row is stored already");
        assert_eq!(shard_row_count(&storage.shards[0])?, 1);
        let (other, _) = storage.store_data_ticketed(data_in_shard(0, "other row"))?;
        assert_ne!(other, key);
        assert_eq!(shard_row_count(&storage.shards[0])?, 2);
        assert_eq!(
            storage.fetch_data_blocking(&key)?.data,
            data_in_shard(0, "row").data
        );
        Ok(())
    }

    /// A row handed over while a row with its key waits to be written is that row: it has
    /// the same id, and is committed when that row is.
    #[test]
    fn sqlite_row_handed_over_twice_before_its_write_is_one_row() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("handed_over_twice")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let shard = &storage.shards[0];
        let key = ContentHash::testing_new(1);

        let (id, seq) = shard.enqueue((key, b"row".to_vec()))?;
        let (again, again_seq) = shard.enqueue((key, b"row".to_vec()))?;
        assert_eq!(again, id);
        let ticket = WriteTicket::new(0, again_seq.expect("the row is not committed yet"));
        assert!(again_seq > seq);
        assert!(!storage.commit_frontier().covers(&ticket));

        // A row handed over meanwhile takes the next id.
        let (other, _) = shard.enqueue((ContentHash::testing_new(2), b"other".to_vec()))?;
        assert_eq!(other, id + 1);

        shard.flush()?;
        assert!(storage.commit_frontier().covers(&ticket));
        assert_eq!(shard_row_count(shard)?, 2);
        Ok(())
    }

    /// A row handed over after a row with its key was committed is that row, and needs no
    /// write waited for.
    #[test]
    fn sqlite_row_handed_over_after_its_write_is_committed_already() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("handed_over_after_commit")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let shard = &storage.shards[0];
        let key = ContentHash::testing_new(1);

        let (id, _) = shard.enqueue((key, b"row".to_vec()))?;
        shard.flush()?;
        assert_eq!(shard.enqueue((key, b"row".to_vec()))?, (id, None));
        assert!(
            shard
                .inner
                .write_state
                .lock()
                .unwrap()
                .active_buffer
                .is_empty(),
            "the row is not buffered again"
        );
        Ok(())
    }

    /// A write of more key file pages than the writer's page cache holds does not ask for the
    /// lock that key lookups keep on the key file. It would wait `BUSY_TIMEOUT` for it, and
    /// again for the next page.
    #[test]
    fn sqlite_write_larger_than_the_page_cache_does_not_wait_for_key_lookups() -> anyhow::Result<()>
    {
        static WAITS: AtomicUsize = AtomicUsize::new(0);
        fn count_and_give_up(_waits_so_far: i32) -> bool {
            WAITS.fetch_add(1, Ordering::Relaxed);
            false
        }
        const ROWS: usize = 20_000;
        let key = |n: usize| ContentHash::compute(n, b"key", &[]);

        let dir = TempStorageDir::new("write_during_lookups")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let shard = &storage.shards[0];
        {
            let writer = shard.inner.conns.get_readwrite();
            // Called whenever the writer finds a lock it needs held, in place of waiting.
            writer.busy_handler(Some(count_and_give_up))?;
            // A page cache of a few pages for each file, so that this write outgrows both.
            writer.execute_batch("PRAGMA cache_size=16; PRAGMA keys.cache_size=16;")?;
        }

        let (id, _) = shard.enqueue((key(0), b"row".to_vec()))?;
        shard.flush()?;
        // Looks the key up, which leaves the lookup connection holding the key file's lock.
        assert_eq!(shard.enqueue((key(0), b"row".to_vec()))?, (id, None));
        assert!(!shard.inner.conns.lookup.lock().unwrap().is_autocommit());

        for n in 1..ROWS {
            shard.enqueue((key(n), vec![0u8; 100]))?;
        }
        assert_eq!(shard_row_count(shard)?, ROWS);
        assert_eq!(
            WAITS.load(Ordering::Relaxed),
            0,
            "the write asked for a lock that a key lookup held"
        );
        Ok(())
    }

    /// A row dropped before it was written has an id that nothing was written under. A row
    /// handed over later with its key is that row, and is written under that id.
    #[test]
    fn sqlite_row_handed_over_after_a_discard_takes_its_id_back() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("handed_over_after_discard")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let shard = &storage.shards[0];
        let key = ContentHash::testing_new(1);

        let (dropped, _) = shard.enqueue((key, b"row".to_vec()))?;
        storage.discard_unwritten();
        assert_eq!(shard_row_count(shard)?, 0);

        let (id, seq) = shard.enqueue((key, b"row".to_vec()))?;
        assert_eq!(id, dropped);
        assert!(seq.is_some(), "the row is written this time");
        assert_eq!(shard_row_count(shard)?, 1);
        assert_eq!(shard.enqueue((key, b"row".to_vec()))?, (id, None));
        Ok(())
    }

    /// A row committed before a discard may refer to a row the discard dropped. Stored
    /// again, the dropped row has its key back, so the row that refers to it is the one
    /// already stored, and is not written a second time.
    #[test]
    fn sqlite_row_that_refers_to_a_dropped_row_is_not_stored_twice() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("refers_to_dropped_row")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let child = storage.store_data(data_in_shard(0, "child"))?;
        // In another shard than the child, so that it can be written and the child not.
        let parent_data = || {
            (0..100)
                .map(|i| pagable_data(format!("parent {i}").as_bytes(), vec![child]))
                .find(|data| data.content_hash().get() % NUM_SHARDS as u128 != 0)
                .expect("fixture should find a parent outside shard 0")
        };
        let parent = storage.store_data(parent_data())?;
        let parent_shard = storage.shard_for(&parent)?;
        parent_shard.flush()?;
        storage.discard_unwritten();
        assert!(
            storage.fetch_data_blocking(&child).is_err(),
            "the child was dropped"
        );

        assert_eq!(storage.store_data(data_in_shard(0, "child"))?, child);
        let (again, ticket) = storage.store_data_ticketed(parent_data())?;
        assert_eq!(again, parent);
        assert_eq!(ticket, WriteTicket::DURABLE, "the parent is stored already");
        storage.flush()?;
        assert_eq!(shard_row_count(parent_shard)?, 1);
        assert_eq!(storage.fetch_data_blocking(&parent)?.arcs, vec![child]);
        storage.fetch_data_blocking(&child)?;
        Ok(())
    }

    /// A drop that would leave a shard remembering more rows than its limit forgets the rows
    /// of earlier drops, which then take new ids.
    #[test]
    fn sqlite_discard_forgets_rows_of_earlier_drops_past_the_limit() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("forgets_earlier_drops")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let shard = &storage.shards[0];
        let earlier = |n: usize| ContentHash::compute(n, b"dropped earlier", &[]);
        shard
            .inner
            .write_state
            .lock()
            .unwrap()
            .dropped_ids
            .extend((0..MAX_DROPPED_ROWS_REMEMBERED).map(|n| (earlier(n), n as u64 + 1000)));
        let key = ContentHash::testing_new(1);

        let (dropped, _) = shard.enqueue((key, b"row".to_vec()))?;
        storage.discard_unwritten();
        assert_eq!(shard.inner.write_state.lock().unwrap().dropped_ids.len(), 1);
        let (id, _) = shard.enqueue((key, b"row".to_vec()))?;
        assert_eq!(id, dropped);
        let (id, _) = shard.enqueue((earlier(0), b"earlier".to_vec()))?;
        assert_ne!(id, 1000);
        Ok(())
    }

    /// A drop keeps the id map its rows already had, and adds the rows of a smaller drop to
    /// it: the ids of a large drop are not copied into a second map.
    #[test]
    fn sqlite_discard_keeps_the_id_map_of_the_dropped_rows() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("keeps_id_map")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let shard = &storage.shards[0];
        let key = |n: usize| ContentHash::compute(n, b"dropped", &[]);
        let rows = 100;
        // Room that a map built for these rows alone would not have.
        let capacity = {
            let mut state = shard.inner.write_state.lock().unwrap();
            state.active_ids.reserve(16 * rows);
            state.active_ids.capacity()
        };

        let ids = (0..rows)
            .map(|n| Ok(shard.enqueue((key(n), b"row".to_vec()))?.0))
            .collect::<anyhow::Result<Vec<_>>>()?;
        storage.discard_unwritten();
        let (later, _) = shard.enqueue((key(rows), b"row".to_vec()))?;
        storage.discard_unwritten();

        {
            let state = shard.inner.write_state.lock().unwrap();
            assert_eq!(state.dropped_ids.len(), rows + 1);
            assert_eq!(
                state.dropped_ids.capacity(),
                capacity,
                "the map of the larger drop is the one kept"
            );
        }
        for (n, id) in ids.into_iter().enumerate() {
            assert_eq!(shard.enqueue((key(n), b"row".to_vec()))?.0, id, "row {n}");
        }
        assert_eq!(shard.enqueue((key(rows), b"row".to_vec()))?.0, later);
        Ok(())
    }

    /// A flush with a deadline commits what is queued if the writer is done by then, and
    /// otherwise returns with the rows still on their way. The writer cannot commit while
    /// the test holds the connections that look keys up.
    #[test]
    fn sqlite_flush_within_gives_up_at_its_deadline() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("flush_within")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let (key, ticket) = storage.store_data_ticketed(pagable_data(b"queued", Vec::new()))?;

        let lookups: Vec<_> = storage
            .shards
            .iter()
            .map(|shard| shard.inner.conns.lookup.lock().expect("lock poisoned"))
            .collect();
        storage.flush_within(Duration::from_millis(50));
        assert!(
            !storage.commit_frontier().covers(&ticket),
            "the writer is held up"
        );
        drop(lookups);

        storage.flush_within(Duration::from_secs(60));
        assert!(storage.commit_frontier().covers(&ticket));
        assert_eq!(storage.fetch_data_blocking(&key)?.data, b"queued");
        Ok(())
    }

    /// Discarding drops queued rows; a later page-out writes them afresh, under the keys they
    /// had.
    #[test]
    fn sqlite_discard_drops_queued_rows() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("discard")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let (key, ticket) = storage.store_data_ticketed(pagable_data(b"dropped", Vec::new()))?;
        storage.discard_unwritten();
        storage.flush()?;
        assert!(
            storage.fetch_data_blocking(&key).is_err(),
            "a discarded row is not in the file"
        );
        assert!(
            storage.commit_frontier().covers(&ticket),
            "nothing is left for the frontier to wait on"
        );
        let (again, _) = storage.store_data_ticketed(pagable_data(b"dropped", Vec::new()))?;
        storage.flush()?;
        assert_eq!(again, key, "the row has the key it had");
        assert_eq!(storage.fetch_data_blocking(&key)?.data, b"dropped");
        Ok(())
    }

    /// Rows that are dropped before they are written and handed over again, as a cancelled
    /// page-out's are, do not make the filter larger each time.
    #[test]
    fn sqlite_rows_handed_over_again_after_a_discard_do_not_grow_the_filter() -> anyhow::Result<()>
    {
        let dir = TempStorageDir::new("discard_filter")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let shard = &storage.shards[0];
        let rows = 100;
        for _ in 0..3 {
            for n in 0..rows {
                let key = ContentHash::compute(n, &[], &[]);
                shard.enqueue((key, vec![0u8; 1]))?;
            }
            storage.discard_unwritten();
        }
        let state = shard.inner.write_state.lock().expect("lock poisoned");
        assert_eq!(
            rows,
            state.filter.keys_added(),
            "each key is added to the filter once, however often its row is dropped"
        );
        Ok(())
    }

    /// An arc a page-out writes is bound to its key only once its row has
    /// committed and the caller asks, never by the write itself.
    #[test]
    fn sqlite_arcs_are_bound_once_their_rows_commit() -> anyhow::Result<()> {
        use pagable::PagableArc;
        use pagable::PagableSerialize;
        use pagable::storage::handle::PagableStorageHandle;
        use pagable::storage::support::SerializerForPaging;
        use pagable::storage::traits::ArcSerCache;
        use pagable::storage::traits::PageOutError;

        let dir = TempStorageDir::new("bind")?;
        let storage = Arc::new(SqliteBackedPagableStorage::try_new(&dir.path)?);
        let handle = PagableStorageHandle::new(storage.clone() as Arc<dyn PagableStorage>);
        let arc = PagableArc::new(vec![7u8; 64], handle);
        let context = storage.storage_context();
        let mut serializer = SerializerForPaging::new(context);
        1u8.pagable_serialize(&mut serializer)?;
        arc.pagable_serialize(&mut serializer)?;
        let (data, arcs) = serializer.finish();
        let finished = ArcSerCache::new();
        let (item_key, ticket, _rows) = storage
            .page_out_item_ticketed(data, arcs, &finished, context, &|| false)
            .map_err(|error| match error {
                PageOutError::Failed(error) => error,
                PageOutError::Cancelled => panic!("unexpected Cancelled"),
                PageOutError::AlreadyFailed => anyhow::anyhow!("a fresh cache cannot have failed"),
            })?;

        finished.bind_covered(&*storage, &storage.commit_frontier());
        assert!(!storage.commit_frontier().covers(&ticket));
        assert_eq!(
            ArcEraseDyn::data_key(&arc),
            None,
            "nothing binds before the commit"
        );
        storage.flush()?;
        assert_eq!(
            ArcEraseDyn::data_key(&arc),
            None,
            "committing alone binds nothing"
        );
        finished.bind_covered(&*storage, &storage.commit_frontier());
        let arc_key = storage.fetch_data_blocking(&item_key)?.arcs[0];
        assert_eq!(ArcEraseDyn::data_key(&arc), Some(arc_key));
        // The binding keeps the arc alive, and the arc keeps the storage alive,
        // until the sweep that follows a command. The serialization cache keeps
        // the arc's allocation alive too, so it goes before the sweep.
        drop(arc);
        drop(finished);
        storage.arc_cache().evict_expired();
        Ok(())
    }

    #[test]
    fn sqlite_write_buffer_fills_on_bytes_or_rows() {
        let mut state = ShardWriteState {
            max_rows: 2,
            max_bytes: 100,
            next_id: 1,
            filter: KeyFilter::new(),
            active_ids: RowIdsByHash::default(),
            writing_ids: None,
            writes_finished: 0,
            dropped_ids: RowIdsByHash::default(),
            active_buffer: Vec::new(),
            active_bytes: 0,
            unwritten_first_seqs: VecDeque::new(),
            spare_buffers: Vec::new(),
            pending_buffers: VecDeque::new(),
            queue_depth: 2,
            writing: false,
            shutdown: false,
            error: None,
        };
        state.active_buffer.push(QueuedRow {
            hash: ContentHash::testing_new(1),
            id: 1,
            bytes: Vec::new(),
        });
        state.active_bytes = 99;
        assert!(
            !state.is_full_at(2, 100),
            "1 of 2 rows and 99 of 100 bytes is not full"
        );
        assert!(state.is_full_at(1, 100), "the row cap alone must rotate");
        assert!(state.is_full_at(2, 99), "the byte cap alone must rotate");
    }

    #[test]
    fn sqlite_enqueue_accumulates_payload_bytes() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("enqueue_bytes")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let shard = &storage.shards[0];
        {
            let mut state = shard.inner.write_state.lock().unwrap();
            state.max_rows = 10;
            state.max_bytes = 19;
        }

        shard.enqueue((ContentHash::testing_new(1), vec![0u8; 7]))?;
        shard.enqueue((ContentHash::testing_new(2), vec![0u8; 11]))?;

        let state = shard.inner.write_state.lock().expect("lock poisoned");
        assert_eq!(
            18, state.active_bytes,
            "active_bytes must be the payload lengths (7 + 11), or byte \
             rotation silently degrades to row-only"
        );
        assert_eq!(2, state.active_buffer.len());
        drop(state);
        shard.enqueue((ContentHash::testing_new(3), vec![0u8; 1]))?;
        let state = shard.inner.write_state.lock().unwrap();
        assert_eq!(
            0, state.active_bytes,
            "reaching the byte cap rotates the buffer"
        );
        assert!(state.active_buffer.is_empty());
        drop(state);
        assert_eq!(shard_row_count(shard)?, 3);
        Ok(())
    }

    #[test]
    fn sqlite_write_buffer_rotation_allocates_replacement_when_no_spare_exists() {
        let queue_depth = 2;
        let mut state = ShardWriteState {
            max_rows: DEFAULT_WRITE_BUFFER_ROWS,
            max_bytes: DEFAULT_WRITE_BUFFER_BYTES,
            // The rows put in the buffer below have the ids before this one.
            next_id: WRITE_BUFFER_PREALLOC_ROWS as u64 + 1,
            filter: KeyFilter::new(),
            active_ids: RowIdsByHash::default(),
            writing_ids: None,
            writes_finished: 0,
            dropped_ids: RowIdsByHash::default(),
            active_buffer: Vec::with_capacity(WRITE_BUFFER_PREALLOC_ROWS),
            active_bytes: 0,
            unwritten_first_seqs: VecDeque::new(),
            spare_buffers: Vec::new(),
            pending_buffers: VecDeque::with_capacity(queue_depth),
            queue_depth,
            writing: false,
            shutdown: false,
            error: None,
        };

        state
            .active_buffer
            .extend((1..=WRITE_BUFFER_PREALLOC_ROWS as u64).map(|id| QueuedRow {
                hash: ContentHash::testing_new(u128::from(id)),
                id,
                bytes: Vec::new(),
            }));
        state.active_bytes = 1;
        state.queue_active_for_later_flush();

        assert_eq!(1, state.pending_buffers.len());
        assert!(state.active_buffer.is_empty());
        assert_eq!(
            0, state.active_bytes,
            "rotation should reset the byte count for the fresh buffer"
        );
        assert!(
            state.active_buffer.capacity() >= WRITE_BUFFER_PREALLOC_ROWS,
            "rotation should leave active with enough capacity for the next writes",
        );
    }

    #[test]
    fn sqlite_flush_trims_hot_write_buffers() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("trim_hot_buffers")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let shard = &storage.shards[0];

        {
            let mut state = shard.inner.write_state.lock().expect("lock poisoned");
            state
                .spare_buffers
                .push(Vec::with_capacity(WRITE_BUFFER_PREALLOC_ROWS));
            state
                .spare_buffers
                .push(Vec::with_capacity(WRITE_BUFFER_PREALLOC_ROWS));
            assert!(state.spare_buffers.len() > IDLE_SPARE_WRITE_BUFFERS);
        }

        shard.flush()?;

        let state = shard.inner.write_state.lock().expect("lock poisoned");
        assert_eq!(IDLE_SPARE_WRITE_BUFFERS, state.spare_buffers.len());
        Ok(())
    }

    #[test]
    fn sqlite_sharded_storage_round_trips_data_and_arcs() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("sharded_round_trip")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;

        let mut expected = Vec::new();
        for i in 0..128 {
            let data = pagable_data(
                format!("serialized payload {i}").as_bytes(),
                vec![DataKey::testing_new(i + 1), DataKey::testing_new(i + 1000)],
            );
            let expected_data = data.data.clone();
            let expected_arcs = data.arcs.clone();
            let key = storage.store_data(data)?;
            expected.push((key, expected_data, expected_arcs));
        }
        storage.flush()?;

        let nonempty_shards = storage
            .shards
            .iter()
            .map(shard_row_count)
            .collect::<anyhow::Result<Vec<_>>>()?
            .into_iter()
            .filter(|count| *count > 0)
            .count();
        assert!(
            nonempty_shards > 1,
            "expected writes to use multiple shards"
        );

        for (key, expected_data, expected_arcs) in expected {
            let fetched = storage.fetch_data_blocking(&key)?;
            assert_eq!(expected_data, fetched.data);
            assert_eq!(expected_arcs, fetched.arcs);
        }
        Ok(())
    }

    #[test]
    fn sqlite_sharded_storage_ignores_duplicate_keys() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("duplicate_keys")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;

        let data = pagable_data(b"duplicate payload", vec![DataKey::testing_new(11)]);
        let key = storage.store_data(data)?;
        assert_eq!(
            key,
            storage.store_data(pagable_data(
                b"duplicate payload",
                vec![DataKey::testing_new(11)]
            ))?
        );
        storage.flush()?;

        let row_count = storage
            .shards
            .iter()
            .map(shard_row_count)
            .try_fold(0, |acc, count| count.map(|count| acc + count))?;
        assert_eq!(1, row_count);

        let fetched = storage.fetch_data_blocking(&key)?;
        assert_eq!(b"duplicate payload", fetched.data.as_slice());
        assert_eq!(vec![DataKey::testing_new(11)], fetched.arcs);
        Ok(())
    }

    /// A row refers to another by a few bytes, and reads back with the key it was given.
    #[test]
    fn sqlite_row_refers_to_another_by_its_shard_and_row_id() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("row_references")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let child = storage.store_data(pagable_data(b"child", Vec::new()))?;
        let parent = storage.store_data(pagable_data(b"parent", vec![child, child]))?;
        storage.flush()?;

        let stored: Vec<u8> = storage
            .shard_for(&parent)?
            .inner
            .conns
            .get_readwrite()
            .query_row(FETCH_VALUE_SQL, [row_id_of(parent)], |row| row.get(0))?;
        // The header, the data, and for each reference to the first row of a shard a byte and
        // that row's check byte.
        assert_eq!(stored.len(), ROW_HEADER_LEN + b"parent".len() + 2 * 2);
        let fetched = storage.fetch_data_blocking(&parent)?;
        assert_eq!(fetched.data, b"parent");
        assert_eq!(fetched.arcs, vec![child, child]);
        assert_eq!(storage.fetch_data_blocking(&child)?.data, b"child");
        Ok(())
    }

    /// A key carries a byte of the hash of its row's content. A key with the id of another
    /// row does not read that row.
    #[test]
    fn sqlite_read_fails_for_a_key_that_names_another_row() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("check_byte")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let rows = (0..8)
            .map(|i| {
                let data = data_in_shard(0, &format!("row {i}"));
                let check = check_byte_of(data.content_hash());
                let key = storage.store_data(data)?;
                let location = RowLocation::of_key(&key).expect("the key of a row");
                assert_eq!((location.shard, location.check), (0, check));
                Ok((key, check))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        storage.flush()?;
        let (key, check) = rows[0];
        let (other, _) = *rows
            .iter()
            .find(|(_, other_check)| *other_check != check)
            .expect("eight rows do not all have one check byte");

        let other_id = NonZeroU64::new(row_id_of(other) as u64).unwrap();
        let error = storage
            .fetch_data_blocking(
                &RowLocation {
                    shard: 0,
                    id: other_id,
                    check,
                }
                .key(),
            )
            .err()
            .expect("the row with that id is another row");
        assert!(
            format!("{error:#}").contains("is not the row the key names"),
            "{error:#}"
        );
        storage.fetch_data_blocking(&key)?;
        storage.fetch_data_blocking(&other)?;
        Ok(())
    }

    /// A reference survives being stored whatever the row id and shard.
    #[test]
    fn sqlite_references_round_trip() -> anyhow::Result<()> {
        let key = DataKey::testing_new(1);
        let arcs: Vec<DataKey> = [1, 127, 128, u64::from(u32::MAX), u64::MAX >> SHARD_BITS]
            .into_iter()
            .flat_map(|id| {
                [(0, 0), (NUM_SHARDS - 1, u8::MAX)].map(|(shard, check)| {
                    RowLocation {
                        shard,
                        id: NonZeroU64::new(id).unwrap(),
                        check,
                    }
                    .key()
                })
            })
            .collect();
        // The check byte of `key`.
        let stored = SqliteBackedPagableStorage::encode_pagable_data(
            &pagable_data(b"data", arcs.clone()),
            0,
        )?;
        let read = SqliteBackedPagableStorage::decode_pagable_data(&stored, &key)?;
        assert_eq!(read.data, b"data");
        assert_eq!(read.arcs, arcs);

        assert!(
            SqliteBackedPagableStorage::decode_pagable_data(&stored[..stored.len() - 1], &key)
                .is_err(),
            "an entry cut short is corrupt"
        );
        Ok(())
    }

    /// A row that refers to something that is not a row of the store is refused, not stored
    /// with a reference to another row.
    #[test]
    fn sqlite_refuses_a_reference_that_is_not_a_row_of_the_store() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("foreign_reference")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let a_hash = DataKey::from_content_hash(ContentHash::compute(0, b"not a row", &[]));
        assert!(
            storage
                .store_data(pagable_data(b"parent", vec![a_hash]))
                .is_err()
        );
        assert!(storage.fetch_data_blocking(&a_hash).is_err());
        Ok(())
    }

    /// Reading a row takes its value file alone.
    #[test]
    fn sqlite_reads_a_row_without_the_key_file() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("read_without_keys")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let key = storage.store_data(pagable_data(b"value", Vec::new()))?;
        storage.flush()?;
        storage
            .shard_for(&key)?
            .inner
            .conns
            .get_readwrite()
            .execute("DELETE FROM keys.pagable_keys", [])?;
        assert_eq!(storage.fetch_data_blocking(&key)?.data, b"value");
        Ok(())
    }

    /// A row is written under its own id also when its key is recorded with another row's.
    #[test]
    fn sqlite_insert_writes_a_row_whose_key_is_recorded_already() -> anyhow::Result<()> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch("ATTACH DATABASE ':memory:' AS keys;")?;
        conn.execute_batch(CREATE_TABLES_SQL)?;
        let row_with_id = |id| {
            [QueuedRow {
                hash: ContentHash::testing_new(1),
                id,
                bytes: vec![1],
            }]
        };
        let tx = conn.transaction()?;
        insert_items(&tx, &row_with_id(1), &AtomicBool::new(false), false)?;
        insert_items(&tx, &row_with_id(2), &AtomicBool::new(false), false)?;
        tx.commit()?;

        let ids = |table: &str| -> anyhow::Result<Vec<i64>> {
            Ok(conn
                .prepare(&format!("SELECT id FROM {table} ORDER BY id"))?
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?)
        };
        assert_eq!(ids("pagable_data")?, [1, 2]);
        assert_eq!(ids("keys.pagable_keys")?, [1]);
        Ok(())
    }

    /// A store reads its key files ahead only when opened to, and reads back what it stored
    /// either way.
    #[test]
    fn sqlite_reads_key_files_ahead_only_when_asked() -> anyhow::Result<()> {
        for key_read_ahead in [false, true] {
            let dir = TempStorageDir::new("key_read_ahead_setting")?;
            let options = SqliteOptions {
                key_read_ahead,
                ..Default::default()
            };
            let storage = SqliteBackedPagableStorage::try_new_with(&dir.path, options)?;
            for shard in &storage.shards {
                assert_eq!(shard.inner.conns.key_read_ahead.is_some(), key_read_ahead);
            }
            let key = storage.store_data(pagable_data(b"value", Vec::new()))?;
            assert_eq!(storage.fetch_data_blocking(&key)?.data, b"value");
        }
        Ok(())
    }

    /// A read-ahead leaves SQLite's locks on the key file in place. Closing any descriptor of
    /// a file drops every lock the process holds on it, SQLite's included.
    #[cfg(target_os = "linux")]
    #[test]
    fn key_read_ahead_keeps_sqlite_locks_on_the_key_file() -> anyhow::Result<()> {
        use std::os::fd::AsRawFd;

        /// Whether this process holds a lock on `file`. The kernel is asked which lock stands
        /// in the way of locking the file through `file` alone, which the process's own
        /// locks do. `/proc/locks` would not do: a read of it can miss a lock while other
        /// locks are taken and released, as the tests running beside this one do.
        fn process_holds_lock_on(file: &File) -> io::Result<bool> {
            let mut lock = libc::flock {
                l_type: libc::F_WRLCK as libc::c_short,
                l_whence: libc::SEEK_SET as libc::c_short,
                l_start: 0,
                l_len: 0,
                l_pid: 0,
            };
            // SAFETY: `F_OFD_GETLK` reads and writes a `flock` through its argument, which
            // points at one; the descriptor is open.
            match unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_GETLK, &mut lock) } {
                0 => Ok(lock.l_type != libc::F_UNLCK as libc::c_short
                    && lock.l_pid == std::process::id() as libc::pid_t),
                _ => Err(io::Error::last_os_error()),
            }
        }

        let dir = TempStorageDir::new("key_read_ahead_locks")?;
        let options = SqliteOptions {
            key_read_ahead: true,
            ..Default::default()
        };
        let storage = SqliteBackedPagableStorage::try_new_with(&dir.path, options)?;
        let conns = &storage.shards[0].inner.conns;
        let read_ahead = conns
            .key_read_ahead
            .as_ref()
            .expect("the store was opened with key read-ahead");

        let mut conn = conns.get_readwrite();
        let tx = conn.transaction()?;
        tx.execute(INSERT_KEY_SQL, rusqlite::params![1, 1, 1])?;
        assert!(
            process_holds_lock_on(&read_ahead.key_file)?,
            "a write in progress should hold a lock on the key file"
        );

        read_ahead.reading.store(true, Ordering::Relaxed);
        read_ahead.start();
        while read_ahead.reading.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            process_holds_lock_on(&read_ahead.key_file)?,
            "the read-ahead should leave the lock in place"
        );
        tx.commit()?;
        Ok(())
    }

    /// Closing a shard ends a read-ahead under way and waits for it, so the key file is not
    /// left open on the read-ahead's thread.
    #[test]
    fn key_read_ahead_is_over_once_dropped() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("key_read_ahead_drop")?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.path.join("keys"))?;
        // Long enough to read that the read-ahead is still going when it is dropped.
        file.set_len(1 << 30)?;
        let read_ahead = KeyReadAhead::new(file);
        let key_file = Arc::downgrade(&read_ahead.key_file);
        read_ahead.reading.store(true, Ordering::Relaxed);
        read_ahead.start();
        drop(read_ahead);
        assert!(
            key_file.upgrade().is_none(),
            "nothing should hold the key file once the read-ahead is dropped"
        );
        Ok(())
    }

    /// The key file is due a read-ahead after four slow lookups in a row, and not again
    /// until the interval has passed.
    #[test]
    fn key_read_ahead_waits_for_a_run_of_slow_lookups() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("key_read_ahead_runs")?;
        let read_ahead = KeyReadAhead::new(File::create(dir.path.join("keys"))?);
        let slow = SLOW_KEY_LOOKUP * 2;
        let fast = SLOW_KEY_LOOKUP / 2;
        let start = Instant::now() + KEY_READ_AHEAD_INTERVAL;

        for took in [slow, slow, slow, fast, slow, slow, slow] {
            assert!(
                !read_ahead.is_due(took, start),
                "three slow lookups either side of a fast one are not a run of four"
            );
        }
        assert!(read_ahead.is_due(slow, start));

        let run_of_slow_lookups = |now: Instant| {
            (0..SLOW_KEY_LOOKUPS_BEFORE_READ_AHEAD)
                .map(|_| read_ahead.is_due(slow, now))
                .last()
                .expect("a run is at least one lookup")
        };
        assert!(
            !run_of_slow_lookups(start + KEY_READ_AHEAD_INTERVAL / 2),
            "lookups slow again within the interval do not make another due"
        );
        assert!(run_of_slow_lookups(start + KEY_READ_AHEAD_INTERVAL));
        Ok(())
    }

    /// The options of a store that keeps long rows in value files of their own.
    fn long_row_files() -> SqliteOptions {
        SqliteOptions {
            long_row_files: true,
            ..Default::default()
        }
    }

    /// In a store opened with `long_row_files`, a row is a long one, with an even id and in
    /// its shard's value file for long rows, from the length at which SQLite puts part of it
    /// on a page of its own.
    #[test]
    fn sqlite_keeps_rows_too_long_for_a_page_in_a_file_of_their_own() -> anyhow::Result<()> {
        // The id of a row of `len` bytes as stored, and how many pages its shard's two value
        // files have with only that row in them.
        let stored_alone = |len: usize| -> anyhow::Result<(i64, i64, i64)> {
            let dir = TempStorageDir::new("long_rows")?;
            let storage = SqliteBackedPagableStorage::try_new_with(&dir.path, long_row_files())?;
            let data = || pagable_data(&vec![7; len - ROW_HEADER_LEN], Vec::new());
            let key = storage.store_data(data())?;
            assert_eq!(storage.store_data(data())?, key, "stored once");
            storage.flush()?;
            assert_eq!(storage.fetch_data_blocking(&key)?.data, data().data);
            let value_file = dir.path.join(format!("pagable.{}.db", shard_id_of(key)));
            let page_count = |file: &Path| -> anyhow::Result<i64> {
                Ok(Connection::open(file)?.query_row("PRAGMA page_count", [], |row| row.get(0))?)
            };
            Ok((
                row_id_of(key),
                page_count(&value_file)?,
                page_count(&long_row_file_path(&value_file))?,
            ))
        };

        // A file's first page is its schema's and its second the table's, with or without
        // a row that fits there.
        assert_eq!(stored_alone(MAX_ROW_IN_PAGE)?, (1, 2, 2));
        // A byte more, and the row has a page of its own for what does not fit.
        assert_eq!(stored_alone(MAX_ROW_IN_PAGE + 1)?, (2, 2, 3));
        Ok(())
    }

    /// A store opened without `long_row_files` keeps a row of any length in its shard's one
    /// value file.
    #[test]
    fn sqlite_keeps_long_rows_with_the_others_unless_asked() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("no_long_row_files")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let data = || pagable_data(&vec![7; MAX_ROW_IN_PAGE + 1], Vec::new());
        let key = storage.store_data(data())?;
        storage.flush()?;

        assert_eq!(row_id_of(key), 1);
        assert_eq!(storage.fetch_data_blocking(&key)?.data, data().data);
        let value_file = dir.path.join(format!("pagable.{}.db", shard_id_of(key)));
        assert!(!long_row_file_path(&value_file).exists());
        Ok(())
    }

    /// A store that is opened again gives no row the id of a row in either of a shard's value
    /// files, and reads back the rows of both.
    #[test]
    fn sqlite_reopened_store_gives_no_row_the_id_of_a_long_row() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("long_row_ids")?;
        let long_data = || pagable_data(&vec![7; MAX_ROW_IN_PAGE], Vec::new());
        let long_row = {
            let storage = SqliteBackedPagableStorage::try_new_with(&dir.path, long_row_files())?;
            let key = storage.store_data(long_data())?;
            storage.flush()?;
            key
        };

        let storage = SqliteBackedPagableStorage::try_new_with(&dir.path, long_row_files())?;
        let next = storage.store_data(data_in_shard(shard_id_of(long_row), "next"))?;
        assert_eq!(row_id_of(next), row_id_of(long_row) + 1);
        storage.flush()?;
        assert_eq!(
            storage.fetch_data_blocking(&long_row)?.data,
            long_data().data
        );
        assert_eq!(
            storage.fetch_data_blocking(&next)?.data,
            data_in_shard(shard_id_of(long_row), "next").data
        );
        Ok(())
    }

    /// A shard's values take row ids in the order they were handed to it.
    #[test]
    fn sqlite_values_keep_the_order_they_arrive_in() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("arrival_order")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let in_shard_0: Vec<PagableData> = (0..2000)
            .map(|i| pagable_data(format!("value-{i}").as_bytes(), Vec::new()))
            .filter(|data| data.content_hash().get() % NUM_SHARDS as u128 == 0)
            .collect();
        assert!(
            in_shard_0.len() > 50,
            "fixture should put many rows in shard 0"
        );
        let handed_over = in_shard_0
            .iter()
            .map(|data| {
                let check = check_byte_of(data.content_hash());
                SqliteBackedPagableStorage::encode_pagable_data(data, check)
            })
            .collect::<anyhow::Result<Vec<Vec<u8>>>>()?;
        for data in in_shard_0 {
            storage.store_data(data)?;
        }
        storage.flush()?;

        let conn = storage.shards[0].inner.conns.get_readwrite();
        let stored: Vec<Vec<u8>> = conn
            .prepare("SELECT value FROM pagable_data ORDER BY id")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        assert_eq!(stored, handed_over);
        Ok(())
    }

    /// Asked to stop before it starts, a write records no key and so writes no value.
    #[test]
    fn sqlite_insert_asked_to_stop_records_nothing() -> anyhow::Result<()> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch("ATTACH DATABASE ':memory:' AS keys;")?;
        conn.execute_batch(CREATE_TABLES_SQL)?;
        let items = [1, 2].map(|id| QueuedRow {
            hash: ContentHash::testing_new(u128::from(id)),
            id,
            bytes: vec![id as u8],
        });
        let tx = conn.transaction()?;
        insert_items(&tx, &items, &AtomicBool::new(true), false)?;
        tx.commit()?;

        for table in ["keys.pagable_keys", "pagable_data"] {
            let rows: usize =
                conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })?;
            assert_eq!(rows, 0, "{table}");
        }
        Ok(())
    }

    /// In a store opened with `long_row_files`, each shard has a second value file beside its
    /// first, with the same table in it. In any other store, no shard has one.
    #[test]
    fn sqlite_shard_has_a_second_value_file_only_when_asked() -> anyhow::Result<()> {
        for long_row_files in [false, true] {
            let dir = TempStorageDir::new("second_value_file")?;
            let options = SqliteOptions {
                long_row_files,
                ..Default::default()
            };
            let storage = SqliteBackedPagableStorage::try_new_with(&dir.path, options)?;
            let key = storage.store_data(pagable_data(b"value", Vec::new()))?;
            storage.flush()?;

            for shard_id in 0..NUM_SHARDS {
                let second = long_row_file_path(&dir.path.join(format!("pagable.{shard_id}.db")));
                assert_eq!(second.exists(), long_row_files, "shard {shard_id}");
                if long_row_files {
                    let rows: usize = Connection::open(&second)?.query_row(
                        "SELECT COUNT(*) FROM pagable_data",
                        [],
                        |row| row.get(0),
                    )?;
                    assert_eq!(rows, 0, "shard {shard_id}");
                }
            }
            assert_eq!(storage.fetch_data_blocking(&key)?.data, b"value");
        }
        Ok(())
    }

    /// A shard's keys are in its key file and nowhere else: the value file holds the values
    /// by row id, with no index over them.
    #[test]
    fn sqlite_keeps_a_shards_keys_out_of_its_value_file() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("key_file")?;
        let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
        let keys = (0..200)
            .map(|i| storage.store_data(pagable_data(format!("value-{i}").as_bytes(), Vec::new())))
            .collect::<anyhow::Result<Vec<_>>>()?;
        storage.flush()?;

        for shard_id in 0..NUM_SHARDS {
            let in_shard = keys
                .iter()
                .filter(|key| shard_id_of(**key) == shard_id as u128)
                .count();
            let value_file = Connection::open(dir.path.join(format!("pagable.{shard_id}.db")))?;
            let indexes: usize = value_file.query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(indexes, 0, "shard {shard_id}");
            let key_file = Connection::open(dir.path.join(format!("pagable.{shard_id}.keys.db")))?;
            let recorded: usize =
                key_file.query_row("SELECT COUNT(*) FROM pagable_keys", [], |row| row.get(0))?;
            assert_eq!(recorded, in_shard, "shard {shard_id}");
        }
        Ok(())
    }

    /// Where the file system has a no-copy-on-write flag, a shard's key file carries it and
    /// its value file does not, whether or not the store's directory hands its files a
    /// compression flag. Elsewhere there is nothing to check.
    #[cfg(target_os = "linux")]
    #[test]
    fn sqlite_key_files_are_not_copy_on_write() -> anyhow::Result<()> {
        let probe_dir = TempStorageDir::new("key_file_no_cow_probe")?;
        let probe = File::create(probe_dir.path.join("probe"))?;
        if set_no_copy_on_write(&probe).is_err() {
            return Ok(());
        }
        // No flag, `FS_COMPR_FL`, `FS_NOCOMP_FL`.
        for directory_flag in [0, 0x0000_0004, 0x0000_0400] {
            let dir = TempStorageDir::new("key_file_no_cow")?;
            let directory = File::open(&dir.path)?;
            if set_file_flags(&directory, file_flags(&directory)? | directory_flag).is_err() {
                continue;
            }
            let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
            storage.store_data(pagable_data(b"value", Vec::new()))?;
            storage.flush()?;

            for shard_id in 0..NUM_SHARDS {
                let value_file = dir.path.join(format!("pagable.{shard_id}.db"));
                let flags = file_flags(&File::open(key_file_path(&value_file))?)?;
                assert_ne!(
                    flags & FS_NOCOW_FL,
                    0,
                    "key file of shard {shard_id}, directory flag {directory_flag:#x}"
                );
                let flags = file_flags(&File::open(&value_file)?)?;
                assert_eq!(
                    flags & FS_NOCOW_FL,
                    0,
                    "value file of shard {shard_id}, directory flag {directory_flag:#x}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn sqlite_storage_drop_drains_unflushed_active_buffer() -> anyhow::Result<()> {
        let dir = TempStorageDir::new("drop_drains")?;
        let key = {
            let storage = SqliteBackedPagableStorage::try_new(&dir.path)?;
            storage.store_data(pagable_data(
                b"drop drains payload",
                vec![DataKey::testing_new(7)],
            ))?
        };

        let path = dir.path.join(format!("pagable.{}.db", shard_id_of(key)));
        let conn = Connection::open(&path)?;
        let value: Vec<u8> = conn.query_row(FETCH_VALUE_SQL, [row_id_of(key)], |row| row.get(0))?;
        let fetched = SqliteBackedPagableStorage::decode_pagable_data(&value, &key)?;
        assert_eq!(b"drop drains payload", fetched.data.as_slice());
        assert_eq!(vec![DataKey::testing_new(7)], fetched.arcs);
        Ok(())
    }
}
