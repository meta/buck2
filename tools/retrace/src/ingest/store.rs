/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! The local cache as a list of commands: what each one holds, how much room it takes and when
//! it was last used, and the removal of the ones nobody has open, one at a time or down to a
//! size limit.
//!
//! A command's files are named by its Command ID: `<id>-trace.json`, `<id>-graph.json`,
//! `<id>-execution.bin`, the `<id>-ingest-cache.json` receipt and a downloaded `<id>.pb.zst`.
//! Its lock files (`<id>-*.lock`) are not counted and not removed: they hold nothing of the
//! command, and a lock file that went away could be locked twice over.
//!
//! Removing a command takes its two writer locks, so that nothing a conversion or a download is
//! writing is removed, and its viewer lock, which every window shares while it has the command
//! on screen.
//!
//! One retrace at a time removes from a cache, or asks who has its commands open: each takes the
//! cache's own lock first, [`CacheLock`]. Two that trimmed at once would each count what the
//! other was still removing, and take more than the limit asks for; and asking who has a command
//! open takes its locks for a moment, which a removal would take for the command being in use.

use std::collections::BTreeMap;
use std::fs::File;
use std::fs::TryLockError;
use std::io::BufRead as _;
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use serde::Deserialize;

use super::WriterLock;
use super::is_uuid;

/// The length of a Command ID, which the name of every file of a cached command starts with.
const ID_LEN: usize = 36;

/// How much of a trace is read for its header.
const MAX_HEADER_BYTES: u64 = 4 * 1024 * 1024;

/// What a command is held by: a conversion, a download, and the windows that have it on screen.
const LOCKS: [&str; 3] = ["ingest", "download", VIEW];

/// The lock the windows share. A retrace that takes a hold on a command marks this lock's file,
/// by making it one byte long, and touches it: the time of a marked file is when the command
/// was last opened. A removal takes this lock too, and makes the file if there is none. Such a
/// file is empty, and its time says nothing: trying to remove a command is no use of it.
const VIEW: &str = "view";

/// How many times a hold tries for its lock, and how long it waits between two tries: about two
/// seconds in all.
const HOLD_TRIES: u32 = 100;
const HOLD_WAIT: Duration = Duration::from_millis(20);

/// The file a cache's own lock is taken on. Its name starts with no Command ID, so it is no
/// command's file.
const CACHE_LOCK: &str = "retrace-cache.lock";

/// How long opening a command waits for another retrace to be done with the cache before it
/// leaves the limit alone. Long enough for a listing, which has the cache for a moment. A
/// retrace that has it for longer is removing from it, and the next open sees to the limit.
const TRIM_PATIENCE: Duration = Duration::from_millis(250);

/// A cache's own lock: see the module's documentation. Held until dropped.
struct CacheLock(File);

impl CacheLock {
    /// Takes the lock of the cache at `dir`, waiting for it for as long as `patience`; `None`
    /// waits for as long as it takes. `None` back when the wait ran out, and when the lock's
    /// file cannot be opened: there is then no directory, or nothing can be written to it, and
    /// so nothing to remove from it either.
    fn acquire(dir: &Path, patience: Option<Duration>) -> Option<Self> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        // a cache that is not there is not made for the sake of its lock
        let file = options.open(dir.join(CACHE_LOCK)).ok()?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Some(Self(file)),
                Err(TryLockError::WouldBlock) => {
                    if patience.is_some_and(|patience| started.elapsed() >= patience) {
                        return None;
                    }
                    std::thread::sleep(HOLD_WAIT);
                }
                Err(TryLockError::Error(_)) => return None,
            }
        }
    }
}

impl Drop for CacheLock {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

/// What the cache holds of one command.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// The command's ID.
    pub id: String,
    /// The room its files take.
    pub bytes: u64,
    /// When it was last converted, downloaded or opened.
    pub last_used: Option<SystemTime>,
    /// Its command line, program name first, from the header of its trace. Empty when it has
    /// no trace, or the header does not say.
    pub args: Vec<String>,
    /// Whether a retrace has it on screen, or is converting or downloading it. Such a command
    /// is not removed.
    pub in_use: bool,
}

/// What removing one command did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Freed {
    /// The room made.
    pub bytes: u64,
    /// The files removed.
    pub files: usize,
    /// The room still taken by files of the command that could not be removed.
    pub left: u64,
}

/// What a removal took out of the cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    /// The commands removed whole.
    pub commands: usize,
    /// The room made.
    pub bytes: u64,
    /// The room still taken by files that were to go and could not be removed.
    pub left: u64,
    /// What the cache holds afterwards.
    pub holds: u64,
}

fn size(bytes: u64) -> String {
    crate::analyses::fmt_bytes(i64::try_from(bytes).unwrap_or(i64::MAX))
}

impl Removed {
    /// Takes in what removing the command `entry` did.
    fn count(&mut self, entry: &Entry, freed: Freed) {
        // What the command takes now is what could not be removed of it. That is so whoever
        // removed the rest: this removal, or someone else since the directory was read. Going
        // by what this removal made instead would count a command that was gone already as
        // still there, and take another in its place.
        self.holds = self
            .holds
            .saturating_sub(entry.bytes)
            .saturating_add(freed.left);
        self.bytes += freed.bytes;
        self.left += freed.left;
        // A command none of whose files were left to remove went by other means, and is not
        // this removal's to count. One whose files took no room is.
        if freed.left == 0 && freed.files > 0 {
            self.commands += 1;
        }
    }

    /// [`Self::sentence`], for a removal that was to bring the cache under `limit` bytes: it
    /// says so when the cache is over its limit all the same.
    pub fn sentence_for(&self, limit: u64) -> String {
        let mut said = self.sentence();
        if self.holds > limit {
            said.push_str(" The cache is still over its limit");
            // files that could not be removed have been told of already
            said.push_str(if self.left > 0 {
                "."
            } else {
                ": what is left is in use."
            });
        }
        said
    }

    /// What was removed, in a sentence.
    pub fn sentence(&self) -> String {
        let mut said = match self.commands {
            0 if self.bytes == 0 => "Nothing was removed.".to_owned(),
            0 => format!("Removed {} of files.", size(self.bytes)),
            1 => format!("Removed 1 command ({}).", size(self.bytes)),
            n => format!("Removed {n} commands ({}).", size(self.bytes)),
        };
        if self.left > 0 {
            said.push_str(&format!(
                " Files taking {} could not be removed.",
                size(self.left)
            ));
        }
        said
    }
}

/// What to say when opening a command had the cache remove others to stay under `limit` bytes,
/// or could not remove what it tried to, or found the cache over its limit all the same.
pub fn trimmed_note(removed: Removed, limit: u64) -> String {
    let did = match removed.commands {
        // of commands that did not go whole
        0 if removed.bytes > 0 => Some(format!("removed {} of files", size(removed.bytes))),
        0 => None,
        1 => Some(format!("removed 1 command ({})", size(removed.bytes))),
        n => Some(format!("removed {n} commands ({})", size(removed.bytes))),
    };
    // The order commands go in. It is not said that the least recently used one went: that one
    // may be in use, or may be what could not be removed.
    let order = if removed.commands > 0 {
        ", least recently used first"
    } else {
        ""
    };
    let refused = (removed.left > 0).then(|| size(removed.left));
    let holds = size(removed.holds);
    let under = removed.holds <= limit;
    let limit = size(limit);
    if under {
        return match (did, refused) {
            (Some(did), Some(refused)) => format!(
                "local cache: {did} to stay under {limit}{order}; files taking {refused} could \
                 not be removed"
            ),
            (Some(did), None) => format!("local cache: {did} to stay under {limit}{order}"),
            (None, Some(refused)) => format!(
                "local cache: files taking {refused} could not be removed; it is under its \
                 limit of {limit}"
            ),
            (None, None) => format!("local cache: under its limit of {limit}"),
        };
    }
    // Not under the limit after all: say so, rather than let "removed" read as "it fits now".
    // What is left includes the command just opened, which this retrace has in use.
    let why = match refused {
        Some(refused) => format!(
            "what is left is in use, except for files taking {refused} that could not be removed"
        ),
        None => "what is left is in use".to_owned(),
    };
    match did {
        Some(did) => format!(
            "local cache: {did}{order}; it still holds {holds}, over its limit of {limit}: {why}"
        ),
        None => format!(
            "local cache: holds {holds}, over its limit of {limit}, and nothing could be \
             removed: {why}"
        ),
    }
}

/// The Command ID a file name in the cache starts with, in lower case, and the rest of the name.
fn split(name: &str) -> Option<(String, &str)> {
    let (id, rest) = name.split_at_checked(ID_LEN)?;
    (is_uuid(id) && rest.starts_with(['-', '.'])).then(|| (id.to_ascii_lowercase(), rest))
}

/// Whether a file with this name after its Command ID is part of what the command holds: not a
/// lock, and not a file that is still being written.
fn is_data(rest: &str) -> bool {
    !rest.ends_with(".lock") && !rest.ends_with(".partial")
}

/// A file in the cache that is named for a Command ID.
struct CacheFile {
    /// Its name, as it is in the directory.
    name: String,
    /// The Command ID, in lower case.
    id: String,
    /// The name after the Command ID.
    rest: String,
    bytes: u64,
    /// When it was last written.
    modified: Option<SystemTime>,
}

/// The files in `dir` named for a Command ID that `wanted` picks. A directory that cannot be
/// read has none.
fn files(dir: &Path, wanted: impl Fn(&str) -> bool) -> Vec<CacheFile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let (id, rest) = split(&name)?;
            // before the file is looked at any closer: its name is all that this takes
            if !wanted(&id) {
                return None;
            }
            let rest = rest.to_owned();
            let metadata = entry.metadata().ok().filter(|m| m.is_file())?;
            Some(CacheFile {
                name,
                id,
                rest,
                bytes: metadata.len(),
                modified: metadata.modified().ok(),
            })
        })
        .collect()
}

/// The commands in the cache at `dir`, in the order of their IDs, as far as the directory alone
/// tells: no command lines, and nothing about who has a command open. With them, the names of
/// their traces, by Command ID.
fn scan(dir: &Path) -> (Vec<Entry>, BTreeMap<String, String>) {
    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    let mut opened: BTreeMap<String, Option<SystemTime>> = BTreeMap::new();
    let mut traces: BTreeMap<String, String> = BTreeMap::new();
    for file in files(dir, |_| true) {
        if is_data(&file.rest) {
            let entry = entries.entry(file.id.clone()).or_insert_with(|| Entry {
                id: file.id.clone(),
                bytes: 0,
                last_used: None,
                args: Vec::new(),
                in_use: false,
            });
            entry.bytes += file.bytes;
            entry.last_used = entry.last_used.max(file.modified);
            if file.rest == "-trace.json" {
                traces.insert(file.id, file.name);
            }
        } else if file.rest == format!("-{VIEW}.lock") && file.bytes > 0 {
            // marked by a retrace that had a hold on the command: see `VIEW`
            opened.insert(file.id, file.modified);
        }
    }
    let entries = entries
        .into_values()
        .map(|mut entry| {
            entry.last_used = entry
                .last_used
                .max(opened.get(&entry.id).copied().flatten());
            entry
        })
        .collect();
    (entries, traces)
}

/// The commands in the cache at `dir`, in the order of their IDs. This waits for any retrace
/// that is removing from the cache, so it is not for a thread that draws a window.
pub fn list(dir: &Path) -> Vec<Entry> {
    // The lock comes first: what is listed is what is there once a retrace that was removing
    // has finished, not what was there before the wait for it.
    let lock = CacheLock::acquire(dir, None);
    let (mut entries, traces) = scan(dir);
    for entry in &mut entries {
        entry.args = traces
            .get(&entry.id)
            .map(|name| command_line(&dir.join(name)))
            .unwrap_or_default();
    }
    // Without the cache's lock nobody is asked: a command that is in use is then listed as if
    // it were not, and removing it is refused when it is tried.
    if let Some(lock) = &lock {
        for entry in &mut entries {
            entry.in_use = in_use(dir, &entry.id, lock);
        }
    }
    entries
}

/// The command line in the header of the trace at `path`. Empty if there is no reading it.
fn command_line(path: &Path) -> Vec<String> {
    #[derive(Deserialize)]
    struct Header {
        args: HeaderArgs,
    }
    #[derive(Deserialize)]
    struct HeaderArgs {
        #[serde(default)]
        argv: Vec<String>,
    }
    let read = || -> Option<Vec<String>> {
        let mut reader = std::io::BufReader::new(File::open(path).ok()?.take(MAX_HEADER_BYTES));
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        (line.trim() == "[").then_some(())?;
        line.clear();
        reader.read_line(&mut line).ok()?;
        let header: Header = serde_json::from_str(line.trim().trim_end_matches(',')).ok()?;
        Some(header.args.argv)
    };
    read().unwrap_or_default()
}

/// Whether a retrace holds any of the locks of command `id`. Finding out takes each of them
/// for a moment, which is why the cache's lock is asked for.
fn in_use(dir: &Path, id: &str, _cache: &CacheLock) -> bool {
    LOCKS.iter().any(|purpose| {
        let path = dir.join(format!("{id}-{purpose}.lock"));
        // a lock that was never made is held by nobody, and looking is no reason to make it
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        else {
            return false;
        };
        matches!(file.try_lock(), Err(TryLockError::WouldBlock))
    })
}

/// Removes command `id` from the cache at `dir`, and returns the room that made and the room
/// its files that could not be removed still take. `None`, with nothing removed, when a retrace
/// has the command on screen or is writing it. This waits for any other retrace that is
/// removing from the cache, so it is not for a thread that draws a window.
pub fn remove(dir: &Path, id: &str) -> Option<Freed> {
    match CacheLock::acquire(dir, None) {
        Some(lock) => remove_under(dir, id, &lock),
        None => Some(refused(dir, id)),
    }
}

/// What removing command `id` comes to when the cache's lock is not to be had, as when the
/// cache cannot be written to: there is no removing from such a cache, and all of the command
/// is left.
fn refused(dir: &Path, id: &str) -> Freed {
    let id = id.to_ascii_lowercase();
    let left = files(dir, |file_id| file_id == id)
        .iter()
        .filter(|file| is_data(&file.rest))
        .map(|file| file.bytes)
        .sum();
    Freed {
        left,
        ..Freed::default()
    }
}

/// [`remove`], for a caller that has the cache's lock.
fn remove_under(dir: &Path, id: &str, _cache: &CacheLock) -> Option<Freed> {
    let id = id.to_ascii_lowercase();
    let _held = [
        WriterLock::try_acquire(dir, &id, LOCKS[0])?,
        WriterLock::try_acquire(dir, &id, LOCKS[1])?,
        WriterLock::try_acquire(dir, &id, LOCKS[2])?,
    ];
    let mut data: Vec<CacheFile> = files(dir, |file_id| file_id == id)
        .into_iter()
        .filter(|file| is_data(&file.rest))
        .collect();
    // The receipt goes first: what a removal that was cut short leaves behind is then a command
    // to convert again, not one to trust.
    data.sort_by_key(|file| file.rest != "-ingest-cache.json");
    let mut freed = Freed::default();
    for file in data {
        match std::fs::remove_file(dir.join(&file.name)) {
            Ok(()) => {
                freed.bytes += file.bytes;
                freed.files += 1;
            }
            // a file that is gone already takes no room
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => freed.left += file.bytes,
        }
    }
    Some(freed)
}

/// Removes the least recently used commands from the cache at `dir` until it holds no more than
/// `limit` bytes. A command in use stays, and so do the ones in `keep`, whatever the cache
/// holds. This waits for any other retrace that is removing from the cache, so it is not for a
/// thread that draws a window. When the cache's lock is not to be had, nothing is removed, and
/// every command that was to go is told of as one that could not be removed.
pub fn trim(dir: &Path, limit: u64, keep: &[&str]) -> Removed {
    match CacheLock::acquire(dir, None) {
        Some(lock) => trim_with(dir, Some(limit), keep, |dir, id| {
            remove_under(dir, id, &lock)
        }),
        None => trim_with(dir, Some(limit), keep, |dir, id| Some(refused(dir, id))),
    }
}

/// Removes every command that no retrace has open from the cache at `dir`, whatever room it
/// takes: a command whose files are empty goes too, which no trim to a size would get to. This
/// waits for any other retrace that is removing from the cache, so it is not for a thread that
/// draws a window. When the cache's lock is not to be had, it does as [`trim`] does.
pub fn remove_all(dir: &Path) -> Removed {
    match CacheLock::acquire(dir, None) {
        Some(lock) => trim_with(dir, None, &[], |dir, id| remove_under(dir, id, &lock)),
        None => trim_with(dir, None, &[], |dir, id| Some(refused(dir, id))),
    }
}

/// [`trim`], for a caller that has the cache's lock: `remove` is how one command is removed
/// under it. With no `limit`, every command goes that can.
fn trim_with(
    dir: &Path,
    limit: Option<u64>,
    keep: &[&str],
    mut remove: impl FnMut(&Path, &str) -> Option<Freed>,
) -> Removed {
    // Sizes and times are all a trim goes by. It does not ask who has a command open: a removal
    // finds that out for itself.
    let (mut entries, _) = scan(dir);
    let mut removed = Removed {
        holds: entries.iter().map(|entry| entry.bytes).sum(),
        ..Removed::default()
    };
    // a command with no time to go by is taken to be the oldest
    entries.sort_by_key(|entry| entry.last_used);
    for entry in entries {
        if limit.is_some_and(|limit| removed.holds <= limit) {
            break;
        }
        // however the ID to keep is written: the names of the files are what say it here
        if keep.iter().any(|kept| kept.eq_ignore_ascii_case(&entry.id)) {
            continue;
        }
        // a command in use stays, and still takes what it took
        if let Some(freed) = remove(dir, &entry.id) {
            removed.count(&entry, freed);
        }
    }
    removed
}

/// The Command ID of the cached command whose trace is at `trace`, if `trace` is a trace of the
/// cache at `cache`. The trace is the cache's by whatever path it is named: a relative one, or
/// one through a symbolic link. A window that showed such a trace without a hold would have it
/// removed from under it.
fn cached_id_in(trace: &Path, cache: &Path) -> Option<String> {
    // where the file really is; a path that cannot be followed is taken as it is written
    let real = trace.canonicalize().unwrap_or_else(|_| trace.to_path_buf());
    let (id, rest) = split(real.file_name()?.to_str()?)?;
    let dir = real.parent()?;
    let in_cache = dir == cache || cache.canonicalize().is_ok_and(|cache| dir == cache);
    (rest == "-trace.json" && in_cache).then_some(id)
}

/// Brings the local cache back under `limit` bytes after the command whose trace is at `trace`
/// was opened into it, by removing the least recently used of its other commands. Does nothing
/// when `trace` is not in the local cache: a directory named with `--out=` is its owner's to
/// look after. `None` when there is nothing to say: the cache is under its limit, and nothing
/// was removed or refused to be; or another retrace has the cache for longer than an open
/// waits.
pub fn keep_under(limit: u64, trace: &Path) -> Option<Removed> {
    keep_under_in(limit, trace, &super::default_out_dir(), TRIM_PATIENCE)
}

/// [`keep_under`], for the cache at `cache`, waiting for its lock for as long as `patience`.
/// Opening a command is not held up by a retrace that is busy removing from the cache: the
/// limit is then left alone, and `None` comes back.
fn keep_under_in(limit: u64, trace: &Path, cache: &Path, patience: Duration) -> Option<Removed> {
    let id = cached_id_in(trace, cache)?;
    let lock = CacheLock::acquire(cache, Some(patience))?;
    let removed = trim_with(cache, Some(limit), &[&id], |dir, id| {
        remove_under(dir, id, &lock)
    });
    // worth saying: something was removed, or could not be, or the cache is over its limit all
    // the same
    (removed.commands > 0 || removed.left > 0 || removed.holds > limit).then_some(removed)
}

/// A hold on a cached command for as long as a window has it on screen, so that no retrace
/// removes it from under the window.
#[derive(Debug)]
pub struct Viewing(File);

impl Viewing {
    /// Holds the command whose trace is at `trace`, when that is a command of the local cache.
    pub fn of_trace(trace: &Path) -> Option<Self> {
        Self::of_trace_in(trace, &super::default_out_dir())
    }

    /// [`Self::of_trace`], for the cache at `cache`.
    fn of_trace_in(trace: &Path, cache: &Path) -> Option<Self> {
        let id = cached_id_in(trace, cache)?;
        // a trace that is not there has nothing to hold, and is no reason to make a lock file
        if !trace.exists() {
            return None;
        }
        let held = Self::hold(cache, &id)?;
        // A trace opened by its path has had no lock on it until now: a removal that had the
        // command's locks a moment ago has taken the trace with it.
        trace.exists().then_some(held)
    }

    /// Holds command `id` of the cache at `dir`. Opening a command counts as using it.
    fn hold(dir: &Path, id: &str) -> Option<Self> {
        Self::hold_within(dir, id, HOLD_TRIES)
    }

    /// [`Self::hold`], giving up after `tries` tries.
    ///
    /// The lock is not always free for the taking. Whoever lists the cache holds it for a moment
    /// to see whether a window has it, and a removal holds it while it removes. Neither lasts,
    /// and a window that went on without its hold could have its command removed from under it
    /// at any time after, so this waits for the lock.
    fn hold_within(dir: &Path, id: &str, tries: u32) -> Option<Self> {
        let file = WriterLock::open(dir, id, VIEW).ok()?;
        for attempt in 1..=tries {
            // The mark of a retrace that has had a hold: see `VIEW`. It is made before the lock
            // is taken, because some systems let nobody write to a locked file, the one who
            // locked it included.
            drop(file.set_len(1));
            match file.try_lock_shared() {
                Ok(()) => {
                    drop(file.set_modified(SystemTime::now()));
                    return Some(Self(file));
                }
                Err(std::fs::TryLockError::WouldBlock) if attempt < tries => {
                    std::thread::sleep(HOLD_WAIT);
                }
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for Viewing {
    fn drop(&mut self) {
        drop(self.0.unlock());
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    const BUILD: &str = "8f1c0e2a-4b77-4a2c-9e31-2d5f0a6c1b83";
    const TEST: &str = "9a2d1f3b-5c88-4b3d-8f42-3e6a1b7d2c94";
    const QUERY: &str = "3d4e5f60-7182-493a-a4b5-c6d7e8f9012a";

    fn cache(name: &str) -> PathBuf {
        let dir = crate::temp_path(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes `bytes` bytes to the file `name` in `dir`, last written `age` seconds ago.
    fn file(dir: &Path, name: &str, bytes: usize, age: u64) {
        let path = dir.join(name);
        std::fs::write(&path, vec![b'x'; bytes]).unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(age))
            .unwrap();
    }

    /// A command of `bytes` bytes in all, last used `age` seconds ago.
    fn command(dir: &Path, id: &str, bytes: usize, age: u64) {
        file(dir, &format!("{id}-trace.json"), bytes - 30, age + 5);
        file(dir, &format!("{id}-graph.json"), 10, age + 5);
        file(dir, &format!("{id}-execution.bin"), 10, age + 5);
        file(dir, &format!("{id}-ingest-cache.json"), 10, age);
        file(dir, &format!("{id}-ingest.lock"), 0, age);
    }

    fn ids(dir: &Path) -> Vec<String> {
        list(dir).into_iter().map(|entry| entry.id).collect()
    }

    /// What a removal that left nothing behind returns.
    fn freed(bytes: u64, files: usize) -> Option<Freed> {
        Some(Freed {
            bytes,
            files,
            left: 0,
        })
    }

    #[test]
    fn a_removal_is_told_in_a_sentence() {
        let removed = |commands, bytes| Removed {
            commands,
            bytes,
            left: 0,
            holds: 0,
        };
        assert_eq!(removed(0, 0).sentence(), "Nothing was removed.");
        assert_eq!(removed(1, 2048).sentence(), "Removed 1 command (2.0 KiB).");
        assert_eq!(
            removed(14, 3 << 30).sentence(),
            "Removed 14 commands (3.0 GiB)."
        );
        assert_eq!(
            trimmed_note(removed(14, 3 << 30), 10 << 30),
            "local cache: removed 14 commands (3.0 GiB) to stay under 10.0 GiB, least recently \
             used first"
        );
        assert_eq!(
            trimmed_note(removed(1, 2048), 1 << 30),
            "local cache: removed 1 command (2.0 KiB) to stay under 1.0 GiB, least recently used \
             first"
        );

        // a removal that did not get the cache under its limit must not read as if it had
        let still_over = Removed {
            commands: 2,
            bytes: 3 << 30,
            left: 0,
            holds: 12 << 30,
        };
        assert_eq!(
            trimmed_note(still_over, 10 << 30),
            "local cache: removed 2 commands (3.0 GiB), least recently used first; it still \
             holds 12.0 GiB, over its limit of 10.0 GiB: what is left is in use"
        );
        assert_eq!(
            still_over.sentence_for(10 << 30),
            "Removed 2 commands (3.0 GiB). The cache is still over its limit: what is left is \
             in use."
        );
        assert_eq!(
            still_over.sentence_for(12 << 30),
            "Removed 2 commands (3.0 GiB)."
        );
        // nothing could go, and nothing was refused: what is left is all in use
        let all_in_use = Removed {
            commands: 0,
            bytes: 0,
            left: 0,
            holds: 12 << 30,
        };
        assert_eq!(
            trimmed_note(all_in_use, 10 << 30),
            "local cache: holds 12.0 GiB, over its limit of 10.0 GiB, and nothing could be \
             removed: what is left is in use"
        );
        let refused = Removed {
            commands: 0,
            bytes: 0,
            left: 2048,
            holds: 12 << 30,
        };
        assert_eq!(
            refused.sentence(),
            "Nothing was removed. Files taking 2.0 KiB could not be removed."
        );
        assert_eq!(
            trimmed_note(refused, 10 << 30),
            "local cache: holds 12.0 GiB, over its limit of 10.0 GiB, and nothing could be \
             removed: what is left is in use, except for files taking 2.0 KiB that could not be \
             removed"
        );
        // what could not be removed is told when the cache fits all the same, too
        let refused_and_fits = Removed {
            holds: 1 << 30,
            ..refused
        };
        assert_eq!(
            trimmed_note(refused_and_fits, 10 << 30),
            "local cache: files taking 2.0 KiB could not be removed; it is under its limit of \
             10.0 GiB"
        );
        let part_removed = Removed {
            bytes: 1024,
            ..refused_and_fits
        };
        assert_eq!(
            trimmed_note(part_removed, 10 << 30),
            "local cache: removed 1.0 KiB of files to stay under 10.0 GiB; files taking 2.0 KiB \
             could not be removed"
        );
        assert_eq!(
            refused.sentence_for(10 << 30),
            "Nothing was removed. Files taking 2.0 KiB could not be removed. The cache is still \
             over its limit."
        );
    }

    #[test]
    fn the_cache_is_listed_command_by_command() {
        let dir = cache("store-list");
        command(&dir, BUILD, 1000, 3600);
        command(&dir, TEST, 500, 60);
        file(&dir, &format!("{TEST}.pb.zst"), 250, 90);
        // none of these is part of a command
        file(&dir, &format!("{QUERY}-ingest.lock"), 0, 10);
        file(&dir, &format!("{QUERY}-trace.json.1234.partial"), 400, 10);
        file(&dir, "notes.txt", 7, 10);
        std::fs::create_dir(dir.join(format!("{QUERY}-trace.json"))).unwrap();

        let listed = list(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            listed.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            [BUILD, TEST]
        );
        assert_eq!(listed[0].bytes, 1000);
        assert_eq!(
            listed[1].bytes, 750,
            "a downloaded log is part of what its command holds"
        );
        let age = |entry: &Entry| {
            SystemTime::now()
                .duration_since(entry.last_used.expect("should have a time"))
                .unwrap()
                .as_secs()
        };
        assert!(
            (3600..3605).contains(&age(&listed[0])),
            "the time of the newest of a command's files is when it was last used"
        );
        assert!((60..65).contains(&age(&listed[1])));
        assert!(listed.iter().all(|entry| !entry.in_use));
        assert!(list(&dir.join("no-such-directory")).is_empty());
    }

    #[test]
    fn a_commands_line_comes_from_the_header_of_its_trace() {
        let dir = cache("store-args");
        let trace = |id: &str, text: &str| {
            std::fs::write(dir.join(format!("{id}-trace.json")), text).unwrap();
        };
        trace(
            BUILD,
            "[\n{\"args\":{\"argv\":[\"buck2\",\"build\",\"fbcode//demo:lib\"],\"run\":\"x\"},\"name\":\"run_start\"},\n{\"name\":\"later\"}\n]\n",
        );
        trace(
            TEST,
            "[\n{\"args\":{\"run\":\"x\"},\"name\":\"run_start\"}\n]\n",
        );
        trace(QUERY, "not a trace");
        let listed = list(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        let args = |id: &str| -> Vec<String> {
            listed
                .iter()
                .find(|entry| entry.id == id)
                .expect("should be listed")
                .args
                .clone()
        };
        assert_eq!(args(BUILD), ["buck2", "build", "fbcode//demo:lib"]);
        assert!(args(TEST).is_empty(), "a header with no command line");
        assert!(args(QUERY).is_empty(), "a file that is not a trace");
    }

    #[test]
    fn removing_a_command_takes_its_files_and_leaves_its_locks() {
        let dir = cache("store-remove");
        command(&dir, BUILD, 1000, 3600);
        command(&dir, TEST, 500, 60);
        file(&dir, &format!("{BUILD}.pb.zst"), 250, 3600);
        file(&dir, "notes.txt", 7, 10);

        assert_eq!(remove(&dir, BUILD), freed(1250, 5));
        assert_eq!(ids(&dir), [TEST]);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().into_string().unwrap())
            .filter(|name| name.starts_with(BUILD) || name == "notes.txt")
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                format!("{BUILD}-download.lock"),
                format!("{BUILD}-ingest.lock"),
                format!("{BUILD}-view.lock"),
                "notes.txt".to_owned(),
            ],
            "the locks stay, and so does a file that is not the command's"
        );
        assert_eq!(
            remove(&dir, BUILD),
            freed(0, 0),
            "removing it again finds nothing"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_command_on_screen_is_in_use_and_is_not_removed() {
        let dir = cache("store-in-use");
        command(&dir, BUILD, 1000, 3600);
        command(&dir, TEST, 500, 60);
        let on_screen = Viewing::hold(&dir, BUILD).expect("should hold the command");
        let again = Viewing::hold(&dir, BUILD).expect("two windows can have one command open");

        let in_use = |id: &str| list(&dir).iter().find(|e| e.id == id).unwrap().in_use;
        assert!(in_use(BUILD));
        assert!(!in_use(TEST));
        assert_eq!(remove(&dir, BUILD), None);
        assert_eq!(
            trim(&dir, 0, &[]).commands,
            1,
            "only the other command goes"
        );
        assert_eq!(ids(&dir), [BUILD]);

        drop(on_screen);
        assert_eq!(remove(&dir, BUILD), None, "the second window still has it");
        drop(again);
        assert!(!in_use(BUILD));
        assert_eq!(remove(&dir, BUILD), freed(1000, 4));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_hold_waits_for_a_lock_that_is_taken_for_a_moment() {
        let dir = cache("store-hold-waits");
        command(&dir, BUILD, 1000, 3600);
        // what listing the cache does to see whether a window has the command, only slower
        let probe = WriterLock::try_acquire(&dir, BUILD, VIEW).expect("should lock");
        assert!(
            Viewing::hold_within(&dir, BUILD, 2).is_none(),
            "two tries are not enough to see the lock freed"
        );
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(probe);
        });
        let held = Viewing::hold(&dir, BUILD);
        release.join().unwrap();
        assert!(
            held.is_some(),
            "the hold should wait for the lock rather than go without"
        );
        assert_eq!(remove(&dir, BUILD), None, "and then the command is held");
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_command_being_converted_is_in_use() {
        let dir = cache("store-converting");
        command(&dir, BUILD, 1000, 3600);
        let converting = WriterLock::try_acquire(&dir, BUILD, "ingest").expect("should lock");
        assert!(list(&dir)[0].in_use);
        assert_eq!(remove(&dir, BUILD), None);
        drop(converting);
        assert_eq!(remove(&dir, BUILD), freed(1000, 4));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn opening_a_command_counts_as_using_it() {
        let dir = cache("store-opened");
        command(&dir, BUILD, 1000, 3600);
        command(&dir, TEST, 500, 60);
        // the older command is opened, and closed again
        drop(Viewing::hold(&dir, BUILD));
        assert_eq!(
            trim(&dir, 1000, &[]),
            Removed {
                commands: 1,
                bytes: 500,
                left: 0,
                holds: 1000
            }
        );
        assert_eq!(
            ids(&dir),
            [BUILD],
            "the command opened last should outlive the one converted last"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn trimming_removes_the_least_recently_used_until_the_cache_fits() {
        let dir = cache("store-trim");
        command(&dir, BUILD, 1000, 3 * 3600);
        command(&dir, TEST, 500, 2 * 3600);
        command(&dir, QUERY, 200, 3600);

        assert_eq!(
            trim(&dir, 1700, &[]),
            Removed {
                holds: 1700,
                ..Removed::default()
            },
            "it already fits"
        );
        assert_eq!(ids(&dir).len(), 3);

        assert_eq!(
            trim(&dir, 1699, &[]),
            Removed {
                commands: 1,
                bytes: 1000,
                left: 0,
                holds: 700
            },
            "one byte over the limit costs the oldest command"
        );
        assert_eq!(ids(&dir), [QUERY, TEST]);

        // however its ID is written
        assert_eq!(
            trim(&dir, 100, &[&TEST.to_ascii_uppercase()]),
            Removed {
                commands: 1,
                bytes: 200,
                left: 0,
                holds: 500
            },
            "a command to keep stays, even when the cache is then over its limit"
        );
        assert_eq!(ids(&dir), [TEST]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_command_that_another_retrace_removed_first_costs_no_other_command() {
        let dir = cache("store-raced");
        command(&dir, BUILD, 1000, 3 * 3600);
        command(&dir, TEST, 500, 2 * 3600);
        command(&dir, QUERY, 200, 3600);
        // 1700 bytes against a limit of 800: the oldest command alone is enough. Its files go
        // by other means after this trim has read the directory, and before this trim gets to
        // it: a person, or another program, has removed them.
        let removed = trim_with(&dir, Some(800), &[], |dir, id| {
            if id == BUILD {
                assert_eq!(remove(dir, BUILD), freed(1000, 4), "the other removal");
            }
            remove(dir, id)
        });
        assert_eq!(
            ids(&dir),
            [QUERY, TEST],
            "the cache fits once the oldest command is gone: no other command should go"
        );
        assert_eq!(
            removed,
            Removed {
                commands: 0,
                bytes: 0,
                left: 0,
                holds: 700
            },
            "this trim removed nothing itself, and should not say it did"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_local_cache_is_kept_under_a_limit() {
        let dir = cache("store-elsewhere");
        command(&dir, BUILD, 1000, 3600);
        command(&dir, TEST, 500, 60);
        let trace = dir.join(format!("{TEST}-trace.json"));
        assert_eq!(
            keep_under(1, &trace),
            None,
            "a directory that is not the local cache is not trimmed"
        );
        assert!(Viewing::of_trace(&trace).is_none());
        assert_eq!(ids(&dir).len(), 2);
        assert!(
            !dir.join(format!("{TEST}-view.lock")).exists(),
            "and gets no lock file"
        );
        std::fs::remove_dir_all(&dir).unwrap();

        let cached = super::super::default_out_dir();
        let cached_id = |name: String| cached_id_in(&cached.join(name), &cached);
        assert_eq!(
            cached_id(format!("{TEST}-trace.json")).as_deref(),
            Some(TEST)
        );
        assert_eq!(cached_id(format!("{TEST}-graph.json")), None);
        assert_eq!(cached_id("build-trace.json".to_owned()), None);
    }

    #[test]
    fn trying_to_remove_a_command_is_no_use_of_it() {
        let dir = cache("store-removal-is-no-use");
        command(&dir, BUILD, 1000, 3600);
        let before = list(&dir)[0].last_used;
        assert!(!dir.join(format!("{BUILD}-view.lock")).exists());

        // A removal gets as far as the lock the windows share, which this command never had,
        // and then cannot remove the command's files.
        drop(WriterLock::try_acquire(&dir, BUILD, VIEW).expect("should lock"));
        assert!(dir.join(format!("{BUILD}-view.lock")).exists());
        assert_eq!(
            list(&dir)[0].last_used,
            before,
            "the lock file a removal made should not make the command the most recently used"
        );

        // opening the command still counts as using it
        drop(Viewing::hold(&dir, BUILD));
        assert!(list(&dir)[0].last_used > before);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_all_takes_the_commands_that_take_no_room_too() {
        let dir = cache("store-remove-all");
        command(&dir, BUILD, 1000, 3 * 3600);
        // a newer command whose files were emptied by something else
        file(&dir, &format!("{QUERY}-trace.json"), 0, 3600);
        file(&dir, &format!("{QUERY}-graph.json"), 0, 3600);
        assert_eq!(
            remove_all(&dir),
            Removed {
                commands: 2,
                bytes: 1000,
                left: 0,
                holds: 0
            },
            "the command that takes no room should go too, and be counted"
        );
        assert!(ids(&dir).is_empty());

        // a command in use stays
        command(&dir, TEST, 500, 60);
        let on_screen = Viewing::hold(&dir, TEST).expect("should hold the command");
        assert_eq!(
            remove_all(&dir),
            Removed {
                commands: 0,
                bytes: 0,
                left: 0,
                holds: 500
            }
        );
        assert_eq!(ids(&dir), [TEST]);
        drop(on_screen);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_open_says_so_when_the_cache_stays_over_its_limit() {
        let dir = cache("store-still-over");
        command(&dir, BUILD, 1000, 3600);
        command(&dir, TEST, 500, 60);
        let opened = dir.join(format!("{TEST}-trace.json"));
        let patience = Duration::from_millis(50);
        // the other command is open in a window, so nothing can be removed
        let on_screen = Viewing::hold(&dir, BUILD).expect("should hold the command");
        let removed = keep_under_in(100, &opened, &dir, patience)
            .expect("a cache that stays over its limit should be worth a note");
        assert_eq!(
            removed,
            Removed {
                commands: 0,
                bytes: 0,
                left: 0,
                holds: 1500
            }
        );
        assert_eq!(
            trimmed_note(removed, 100),
            "local cache: holds 1.5 KiB, over its limit of 100 B, and nothing could be removed: \
             what is left is in use"
        );
        drop(on_screen);

        // under its limit, with nothing to remove, there is nothing to say
        assert_eq!(keep_under_in(1 << 20, &opened, &dir, patience), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_note_after_an_open_says_what_could_not_be_removed() {
        let dir = cache("store-refused-note");
        command(&dir, BUILD, 1000, 3 * 3600);
        command(&dir, TEST, 500, 2 * 3600);
        command(&dir, QUERY, 200, 3600);
        // 1700 bytes against a limit of 1300, and the newest command is the one just opened.
        // The files of the least recently used command cannot be removed, so the next one goes,
        // and that is enough.
        let lock = CacheLock::acquire(&dir, None).expect("should lock");
        let removed = trim_with(&dir, Some(1300), &[QUERY], |dir, id| {
            if id == BUILD {
                return Some(Freed {
                    bytes: 0,
                    files: 0,
                    left: 1000,
                });
            }
            remove_under(dir, id, &lock)
        });
        drop(lock);
        assert_eq!(
            removed,
            Removed {
                commands: 1,
                bytes: 500,
                left: 1000,
                holds: 1200
            }
        );
        let note = trimmed_note(removed, 1300);
        assert!(
            note.contains("files taking 1000 B could not be removed"),
            "the note should say what could not be removed, also when the cache fits: {note}"
        );
        assert_eq!(
            note,
            "local cache: removed 1 command (500 B) to stay under 1.3 KiB, least recently used \
             first; files taking 1000 B could not be removed"
        );
        assert_eq!(ids(&dir), [QUERY, BUILD]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_trim_waits_for_the_retrace_that_has_the_cache() {
        let dir = cache("store-one-at-a-time");
        command(&dir, BUILD, 1000, 3 * 3600);
        command(&dir, TEST, 500, 2 * 3600);
        command(&dir, QUERY, 200, 3600);
        // Another retrace is in the middle of a trim to 800 bytes. It has the cache, and has
        // yet to remove the oldest command, which is all that it takes.
        let other = CacheLock::acquire(&dir, None).expect("should lock");
        let waiting = std::thread::spawn({
            let dir = dir.clone();
            move || trim(&dir, 800, &[])
        });
        // long enough for a trim that did not wait to have removed what it wanted
        std::thread::sleep(Duration::from_millis(200));
        let has = |id: &str| dir.join(format!("{id}-trace.json")).exists();
        assert!(
            has(BUILD) && has(TEST) && has(QUERY),
            "a trim should remove nothing while another retrace has the cache"
        );
        assert_eq!(remove_under(&dir, BUILD, &other), freed(1000, 4));
        drop(other);

        let removed = waiting.join().expect("should finish");
        assert_eq!(
            removed,
            Removed {
                commands: 0,
                bytes: 0,
                left: 0,
                holds: 700
            },
            "the cache fits by the time the trim that waited reads it"
        );
        assert_eq!(ids(&dir), [QUERY, TEST]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_listing_waits_for_the_retrace_that_has_the_cache() {
        let dir = cache("store-listing-waits");
        command(&dir, BUILD, 1000, 3600);
        command(&dir, TEST, 500, 60);
        let other = CacheLock::acquire(&dir, None).expect("should lock");
        let (listed, listing) = std::sync::mpsc::channel();
        let lister = std::thread::spawn({
            let dir = dir.clone();
            move || listed.send(list(&dir)).expect("should be waited for")
        });
        assert!(
            listing.recv_timeout(Duration::from_millis(200)).is_err(),
            "a listing takes each command's locks for a moment, so it should wait for a \
             retrace that is removing"
        );
        // What that retrace removes while the listing waits is not in the listing.
        assert_eq!(remove_under(&dir, TEST, &other), freed(500, 4));
        drop(other);
        let entries = listing
            .recv_timeout(Duration::from_secs(60))
            .expect("should list once the cache is free");
        lister.join().expect("should finish");
        let listed: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(
            listed,
            [BUILD],
            "the directory should be read once the cache is free, not before the wait"
        );
        assert!(!entries[0].in_use);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn opening_a_command_leaves_the_limit_alone_while_a_retrace_has_the_cache() {
        let dir = cache("store-open-does-not-wait");
        command(&dir, BUILD, 1000, 3600);
        command(&dir, TEST, 500, 60);
        let opened = dir.join(format!("{TEST}-trace.json"));
        let patience = Duration::from_millis(50);

        let other = CacheLock::acquire(&dir, None).expect("should lock");
        let started = Instant::now();
        assert_eq!(keep_under_in(1, &opened, &dir, patience), None);
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "opening a command should not wait for as long as another retrace has the cache"
        );
        // not through a listing: that would wait for the lock this test has
        let has = |id: &str| dir.join(format!("{id}-trace.json")).exists();
        assert!(has(BUILD) && has(TEST), "and nothing is removed meanwhile");
        drop(other);

        assert_eq!(
            keep_under_in(1, &opened, &dir, patience),
            Some(Removed {
                commands: 1,
                bytes: 1000,
                left: 0,
                holds: 500
            }),
            "the next open sees to the limit, and keeps the command it opened"
        );
        assert_eq!(ids(&dir), [TEST]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_trace_of_the_cache_is_known_by_any_path_to_it() {
        let dir = cache("store-paths");
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(cache_dir.join("sub")).unwrap();
        command(&cache_dir, BUILD, 1000, 3600);
        let name = format!("{BUILD}-trace.json");
        let known = |trace: PathBuf| cached_id_in(&trace, &cache_dir);

        assert_eq!(known(cache_dir.join(&name)).as_deref(), Some(BUILD));
        assert_eq!(
            known(cache_dir.join("sub").join("..").join(&name)).as_deref(),
            Some(BUILD),
            "a path that is not in its shortest form"
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&cache_dir, dir.join("linked")).unwrap();
            assert_eq!(
                known(dir.join("linked").join(&name)).as_deref(),
                Some(BUILD),
                "a path through a link to the cache"
            );
            assert_eq!(
                cached_id_in(&cache_dir.join(&name), &dir.join("linked")).as_deref(),
                Some(BUILD),
                "a cache that is itself named through a link"
            );
            std::os::unix::fs::symlink(cache_dir.join(&name), dir.join(&name)).unwrap();
            assert_eq!(
                known(dir.join(&name)).as_deref(),
                Some(BUILD),
                "a link to the trace from somewhere else"
            );
        }

        // a trace with the right kind of name that is somewhere else
        std::fs::copy(cache_dir.join(&name), cache_dir.join("sub").join(&name)).unwrap();
        assert_eq!(known(cache_dir.join("sub").join(&name)), None);
        assert_eq!(known(cache_dir.join(format!("{BUILD}-graph.json"))), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_trace_is_held_by_its_path_only_while_it_is_there() {
        let dir = cache("store-held-by-path");
        command(&dir, BUILD, 1000, 3600);
        let trace = dir.join(format!("{BUILD}-trace.json"));
        let held = Viewing::of_trace_in(&trace, &dir).expect("should hold the command");
        assert_eq!(remove(&dir, BUILD), None, "the command is held");
        drop(held);

        // a trace that is not there: no hold, and no lock file made for it
        let missing = dir.join(format!("{TEST}-trace.json"));
        assert!(Viewing::of_trace_in(&missing, &dir).is_none());
        assert!(!dir.join(format!("{TEST}-view.lock")).exists());

        // a trace that was removed a moment ago is not held either
        assert_eq!(remove(&dir, BUILD), freed(1000, 4));
        assert!(Viewing::of_trace_in(&trace, &dir).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_removed_is_not_counted_as_room_made() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = cache("store-refused");
        command(&dir, BUILD, 1000, 3600);
        command(&dir, TEST, 500, 60);
        // a removal makes the lock files it finds missing, so they are made while it still can
        for id in [BUILD, TEST] {
            for purpose in LOCKS {
                drop(WriterLock::try_acquire(&dir, id, purpose).expect("should lock"));
            }
        }
        drop(CacheLock::acquire(&dir, None).expect("should lock"));
        // nothing can be removed from a directory that cannot be written to
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let writes_anyway = std::fs::write(dir.join("probe"), b"").is_ok();
        let removed = trim(&dir, 0, &[]);
        let one = remove(&dir, BUILD);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if writes_anyway {
            // whoever runs this can write wherever they like, so nothing was refused
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        assert_eq!(
            removed,
            Removed {
                commands: 0,
                bytes: 0,
                left: 1500,
                holds: 1500
            },
            "neither command could be removed, and the trim went on to the second after the first"
        );
        assert_eq!(
            one,
            Some(Freed {
                bytes: 0,
                files: 0,
                left: 1000
            })
        );

        // The same when the cache's own lock is not to be had: its file is gone, and there is
        // no making it in a directory that cannot be written to.
        std::fs::remove_file(dir.join(CACHE_LOCK)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let removed = trim(&dir, 0, &[]);
        let fits = trim(&dir, 1500, &[]);
        let all = remove_all(&dir);
        let one = remove(&dir, BUILD);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !dir.join(CACHE_LOCK).exists(),
            "the lock should not have been there to take"
        );
        let nothing_could_go = Removed {
            commands: 0,
            bytes: 0,
            left: 1500,
            holds: 1500,
        };
        assert_eq!(
            removed, nothing_could_go,
            "what was to go should be told of as not removed"
        );
        assert_eq!(all, nothing_could_go);
        assert_eq!(
            fits,
            Removed {
                holds: 1500,
                ..Removed::default()
            },
            "nothing was to go from a cache that fits, so nothing was refused"
        );
        assert_eq!(
            one,
            Some(Freed {
                bytes: 0,
                files: 0,
                left: 1000
            }),
            "a command that cannot be removed is not one that is in use"
        );
        assert_eq!(ids(&dir).len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
