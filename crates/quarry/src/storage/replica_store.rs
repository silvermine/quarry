//! A store that keeps whole local copies of chosen objects, such as a segment's vector
//! matrices, on local disk (a function host's ephemeral storage). The first read of a
//! chosen object queues a copy and goes to the inner store; a background task copies the
//! object in large ranged reads, a few at a time; once the copy is whole, every read of
//! that object, of any range, comes from the local file. Objects are immutable, so a copy
//! is correct for as long as it exists, and a copy that fails only leaves reads where
//! they were.
//!
//! When one worker serves many indexes, the replica is given their query counts: it copies
//! only objects of indexes queried often enough recently, and makes room by removing the
//! copies of indexes queried less than the one that needs it, so a rarely searched index
//! never displaces a popular one.
//!
//! A host can also decide itself which indexes to keep whole on local disk, and copy each
//! with `copy_index`. With `Eviction::LeastRecentlyQueried`, such a replica makes room by
//! removing every copy of the index queried longest ago.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{self, FuturesUnordered, StreamExt, TryStreamExt};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::{oneshot, Notify, Semaphore};

use crate::build::log::get_key_index;
use crate::cache::index_heat::IndexHeat;
use crate::errors::{QuarryError, Result};
use crate::metrics::read_context::record_local_read;
use crate::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListOptions, ListResult, PutResult};
use crate::storage::local_reads::LocalReads;

fn to_error(err: std::io::Error) -> QuarryError {
   QuarryError::Other(format!("local replica: {err}"))
}

/// How long a failed copy waits before a read may queue it again.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// The most copies kept open between reads when the options leave it out. A host's process
/// may hold few open files (1,024 on Lambda) and a replica of many indexes holds thousands
/// of copies, but a few hundred copies take nearly all of an index's reads.
pub const DEFAULT_MAX_OPEN_COPIES: usize = 256;

/// The parts that one full ranged read of a copy counts as.
const UNITS_PER_STREAM: u32 = 8;

/// Background copies may take one of this many streams, and at least one.
const BACKGROUND_SHARE: usize = 8;

/// The speed that background copies take for the full speed when too little was copied
/// before them to measure it: the baseline throughput of a common cloud volume.
const ASSUMED_BYTES_PER_SECOND: f64 = 125_000_000.0;

/// The most bytes that background copies write before they rest. Small, so that a read of a
/// search that meets a write waits a few milliseconds at most.
const BACKGROUND_WRITE_BYTES: usize = 1024 * 1024;
const PRELOADS_IN_FLIGHT: usize = 16;
const MAX_STREAMS: usize = 1024;

/// How often a copy that needs room looks whether another has freed some.
const DELETE_POLL: Duration = Duration::from_millis(5);

/// The subfolder of `ReplicaOptions::directory` that holds the copies.
const SUBFOLDER: &str = "quarry-replica";

/// Which copies a replica with query counts removes first to make room.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Eviction {
   /// One copy at a time, of the index with the lowest decayed query count, and only for an
   /// index with a higher one.
   #[default]
   LeastQueried,

   /// Every copy of the index queried longest ago, and only for an index queried since.
   LeastRecentlyQueried,
}

/// Why a host copies a whole index, which decides what is copied first: the objects of a
/// new epoch of an index that is already local, since searches wait for them to move to
/// that epoch; then the indexes the host chose; then those that their queries chose.
///
/// Background copies have a lane of their own, with one stream in 8 and at least one, so
/// they and the others go on at the same time. They write one group at a time, for at most
/// half of the time of the disk and at most half of the speed that the others reached, and
/// they leave the page cache to what searches read. In that lane, the indexes that were
/// searched go first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyReason {
   NewEpoch,
   Chosen,
   Queried,
   BackgroundSearched,
   Background,
}

impl CopyReason {
   const COUNT: usize = 5;
   const BACKGROUND: [CopyReason; 2] = [CopyReason::BackgroundSearched, CopyReason::Background];

   /// Whether these copies are made in the background.
   pub fn is_background(self) -> bool {
      CopyReason::BACKGROUND.contains(&self)
   }
}

/// Whether the copies of a queue are made in the background.
fn is_background(queue: usize) -> bool {
   CopyReason::BACKGROUND.iter().any(|reason| *reason as usize == queue)
}

pub struct ReplicaOptions {
   /// The folder in which the store keeps its own subfolder, `quarry-replica`. Only the
   /// subfolder is emptied when the store starts, so a wrong folder loses no other files.
   pub directory: PathBuf,
   /// The most bytes of copies kept; the least recently read are removed to make room.
   pub max_bytes: u64,
   /// Bytes per ranged read while copying.
   pub chunk_bytes: u64,
   /// Full ranged reads in flight while copying, at most 1,024, kept low so copies leave
   /// queries the network. A smaller read counts for as much of one as it is, down to an
   /// eighth, so that small objects, which wait more than they load, go several at once.
   pub streams: usize,
   /// Key suffixes of the objects to copy, most wanted first: a copy of an object whose
   /// suffix comes earlier starts before one whose suffix comes later.
   pub suffixes: Vec<String>,
   /// Query counts per index, when the worker serves many; without them every chosen
   /// object is copied on its first read and room is made by least-recent read.
   pub heat: Option<Arc<IndexHeat>>,
   /// With `heat`, the decayed query count an index needs before its objects are copied.
   pub min_queries: f64,
   /// With `heat`, which copies are removed first to make room.
   pub eviction: Eviction,
   /// The most copies kept open between reads.
   pub max_open_copies: usize,
   /// Reads of copies that may wait for the disk at once, for all searches together; 0 reads
   /// on the thread of the search, one after another.
   pub reads_in_flight: usize,
}

/// The vector objects of a segment, the signatures and row maps that every probe scans
/// first.
const VECTOR_SUFFIXES: [&str; 3] = ["/binary.bin", "/rowmap.bin", "/i8.bin"];

pub const DEFAULT_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
pub const DEFAULT_STREAMS: usize = 4;
pub const DEFAULT_MIN_QUERIES: f64 = 4.0;

impl ReplicaOptions {
   /// Options with every default, which copy the vector objects that reads ask for.
   pub fn new(directory: PathBuf, max_bytes: u64) -> ReplicaOptions {
      ReplicaOptions {
         directory,
         max_bytes,
         chunk_bytes: DEFAULT_CHUNK_BYTES,
         streams: DEFAULT_STREAMS,
         suffixes: VECTOR_SUFFIXES.iter().map(|suffix| suffix.to_string()).collect(),
         heat: None,
         min_queries: DEFAULT_MIN_QUERIES,
         eviction: Eviction::default(),
         max_open_copies: DEFAULT_MAX_OPEN_COPIES,
         reads_in_flight: 0,
      }
   }

   /// The units that a range counts as, of the `UNITS_PER_STREAM` of a full one.
   fn count_units(&self, bytes: u64) -> u32 {
      let chunk = self.chunk_bytes.max(1);

      (bytes.min(chunk) * u64::from(UNITS_PER_STREAM)).div_ceil(chunk) as u32
   }

   /// The slots of its lane that a copy takes. In the background, a large object takes a
   /// whole stream, so that an index that a search moves up does not wait behind many of
   /// them.
   fn count_slots(&self, size: Option<u64>, is_background: bool) -> usize {
      match is_background {
         true => self.count_units(size.unwrap_or(self.chunk_bytes)).max(1) as usize,
         false => 1,
      }
   }

   fn count_background_streams(&self) -> usize {
      self.streams.div_ceil(BACKGROUND_SHARE)
   }
}

/// The shared name of an object: every map and queue that names it holds the same text.
type Key = Arc<str>;

enum Status {
   Queued,
   Copying,
   // A read opens the copy's file and keeps it open for later reads, up to
   // `max_open_copies`. Reads use `pread`, not a map of the file: when memory is short, a
   // map's page faults read ahead and push out pages that other reads need.
   Ready { size: u64, last_read: u64, copy: u64, file: Option<Arc<File>> },
   Failed { at: Instant },
}

struct Entry {
   status: Status,

   /// The queue that the key waits in, or waited in last. The key can also be in others,
   /// which it left.
   queue: usize,

   /// The object's size, when a host gave it.
   size: Option<u64>,

   /// Whether the copy is never removed to make room for another index's.
   is_pinned: bool,

   /// Whether the host gave up the object while its copy ran, so that the copy goes when it
   /// ends.
   is_dropped: bool,
}

/// The entries of one index, so that work on an index does not look at every other.
#[derive(Default)]
struct IndexKeys {
   keys: HashSet<Key>,

   /// How many of them are ready and not pinned, which eviction can remove.
   removable: usize,

   /// The bytes of the copies that are pinned, with those that wait or run, when their size
   /// is known.
   pinned_bytes: u64,
}

/// What the copier does next.
enum Step {
   Copy {
      key: Key,
      size: Option<u64>,
      is_background: bool,
   },
   Delete,

   /// Nothing more can start until a copy that runs ends, or new work comes.
   Wait,
   Stop,
}

/// How fast the copies go that are not made in the background.
#[derive(Default)]
struct Speed {
   bytes: u64,

   /// The time in which at least one copy ran, up to the last bytes that the disk got. A
   /// copy that hangs after that adds nothing. Neither do bytes on their way, so the speed is
   /// never taken for higher than it was.
   busy: Duration,
   since: Option<Instant>,
}

impl Speed {
   fn note_running(&mut self, is_running: bool) {
      self.since = is_running.then(|| self.since.unwrap_or_else(Instant::now));
   }

   /// Count bytes that the disk has now, and the time that they took.
   fn note_copied(&mut self, bytes: u64) {
      self.bytes += bytes;
      self.busy += self.since.replace(Instant::now()).map_or(Duration::ZERO, |since| since.elapsed());
   }

   /// The seconds that a byte takes, or `None` while fewer than `enough` bytes were
   /// copied: these say more of the latency of the store than of its speed.
   fn get_seconds_per_byte(&self, enough: u64) -> Option<f64> {
      (self.bytes >= enough.max(1)).then(|| self.busy.as_secs_f64() / self.bytes as f64)
   }
}

#[derive(Default)]
struct State {
   entries: HashMap<Key, Entry>,

   /// The entries by the index of their keys; those of no index are under "".
   by_index: HashMap<String, IndexKeys>,

   /// Keys to copy, in the order of the queues: one for each `CopyReason`, and then one for
   /// each suffix. A key whose entry is no longer queued there is passed over.
   queues: Vec<VecDeque<Key>>,

   /// The indexes that lost copies to make room since a host last asked.
   evicted: HashSet<String>,

   /// Files to delete, with their sizes, which count as used until they are gone.
   garbage: Vec<(PathBuf, u64)>,

   /// The bytes of files that are being deleted now.
   deleting: u64,

   /// The bytes of the copies, of those being made, and of `garbage` and `deleting`.
   bytes: u64,
   ready: usize,
   pending: usize,
   copied_bytes: u64,
   failed_copies: u64,
   reads: u64,

   /// Copies started. Each has a number, which names its file, so that the delete of an old
   /// copy never meets a new copy of the same key.
   copies: u64,

   full_speed: Speed,

   /// The least seconds for each byte of a background write, from the first one on. It
   /// does not follow `full_speed` after that: a small copy that runs alone takes the
   /// latency of the store, and would make the background copies ever slower.
   background_pace: Option<f64>,

   /// The keys whose copies are open, so that closing some does not look at every copy.
   open: HashSet<Key>,
   is_copying: bool,
}

/// The name that `State::by_index` has for a key's index.
fn get_group(key: &str) -> &str {
   get_key_index(key).unwrap_or_default()
}

impl State {
   /// Change an entry, and keep the counts that depend on its status and its pin.
   fn update(&mut self, key: &str, change: impl FnOnce(&mut Entry)) {
      let Some(entry) = self.entries.get_mut(key) else {
         return;
      };
      let count = |entry: &Entry| {
         let (is_ready, size) = match entry.status {
            Status::Ready { size, .. } => (true, size),
            Status::Queued | Status::Copying => (false, entry.size.unwrap_or(0)),
            Status::Failed { .. } => (false, 0),
         };
         let is_pending = matches!(entry.status, Status::Queued | Status::Copying);

         (is_ready, is_pending, is_ready && !entry.is_pinned, if entry.is_pinned { size } else { 0 })
      };
      let before = count(entry);

      change(entry);

      let after = count(entry);

      self.ready = self.ready + usize::from(after.0) - usize::from(before.0);
      self.pending = self.pending + usize::from(after.1) - usize::from(before.1);

      if let Some(group) = self.by_index.get_mut(get_group(key)) {
         group.removable = group.removable + usize::from(after.2) - usize::from(before.2);
         group.pinned_bytes = group.pinned_bytes + after.3 - before.3;
      }
   }

   /// Whether a key needs a copy queued: it has none, or its last copy failed a while ago.
   fn is_wanted(&self, key: &str) -> bool {
      match self.entries.get(key) {
         None => true,
         Some(Entry { status: Status::Failed { at }, .. }) => at.elapsed() >= RETRY_AFTER,
         Some(_) => false,
      }
   }

   /// Queue a copy of a key that needs one. A pin that the key had stays.
   fn add_queued(&mut self, key: &str, size: Option<u64>, queue: usize) {
      let key: Key = match self.entries.get_key_value(key) {
         Some((key, _)) => key.clone(),
         None => {
            let key: Key = key.into();

            self.by_index.entry(get_group(&key).to_string()).or_default().keys.insert(key.clone());
            self.entries.insert(
               key.clone(),
               Entry { status: Status::Failed { at: Instant::now() }, queue, size, is_pinned: false, is_dropped: false },
            );
            key
         }
      };

      self.update(&key, |entry| {
         entry.status = Status::Queued;
         entry.queue = queue;
         entry.size = size.or(entry.size);
      });
      self.queues[queue].push_back(key);
   }

   /// Move a key that waits for its copy to a queue that comes earlier. One that is there,
   /// or is copied now, stays where it is.
   fn move_up(&mut self, key: &str, queue: usize) {
      let Some((key, _)) =
         self.entries.get_key_value(key).filter(|(_, entry)| matches!(entry.status, Status::Queued) && queue < entry.queue)
      else {
         return;
      };
      let key = key.clone();

      self.update(&key, |entry| entry.queue = queue);
      self.queues[queue].push_back(key);
   }

   /// Take the first key that waits in a queue.
   fn pop_queued(&mut self, queue: usize) -> Option<Key> {
      while let Some(key) = self.queues[queue].pop_front() {
         if self.entries.get(&key).is_some_and(|entry| matches!(entry.status, Status::Queued) && entry.queue == queue) {
            return Some(key);
         }
      }

      None
   }

   fn set_pinned(&mut self, key: &str, is_pinned: bool) {
      self.update(key, |entry| entry.is_pinned = is_pinned);
   }

   /// Keep the copy that runs now for a key, also when the host gave it up before.
   fn keep(&mut self, key: &str) {
      self.update(key, |entry| entry.is_dropped = false);
   }

   fn is_dropped(&self, key: &str) -> bool {
      self.entries.get(key).is_some_and(|entry| entry.is_dropped)
   }

   /// Forget an entry. Returns the number and the size of its copy, when it was ready, whose
   /// file the caller must leave for the copier to delete.
   #[must_use]
   fn remove(&mut self, key: &str) -> Option<(u64, u64)> {
      // As a failed copy, the entry is in no count.
      let mut ready = None;

      self.update(key, |entry| {
         if let Status::Ready { size, copy, .. } = entry.status {
            ready = Some((copy, size));
         }
         entry.status = Status::Failed { at: Instant::now() };
      });
      self.entries.remove(key);
      self.open.remove(key);

      let group = get_group(key);

      if let Some(keys) = self.by_index.get_mut(group) {
         keys.keys.remove(key);

         if keys.keys.is_empty() {
            self.by_index.remove(group);
         }
      }

      ready
   }

   /// The keys of an index that `is_chosen` takes.
   fn list_keys(&self, index: &str, is_chosen: impl Fn(&Key, &Entry) -> bool) -> Vec<Key> {
      let keys = self.by_index.get(index).into_iter().flat_map(|group| &group.keys);

      keys.filter(|key| self.entries.get(*key).is_some_and(|entry| is_chosen(key, entry))).cloned().collect()
   }

   fn has_work(&self) -> bool {
      !self.garbage.is_empty() || self.queues.iter().any(|queue| !queue.is_empty())
   }

   /// Close the tenth of the open copies that were read least recently, so that a worker
   /// whose reads need more copies than it may keep open does not sort them on each read.
   /// A read that holds a closed copy's file finishes.
   fn close_least_recent(&mut self) {
      let entries = &self.entries;
      let get_last_read = |key: &Key| match entries.get(key).map(|entry| &entry.status) {
         Some(Status::Ready { last_read, .. }) => *last_read,
         _ => 0,
      };
      let mut oldest_first: Vec<(u64, Key)> = self.open.iter().map(|key| (get_last_read(key), key.clone())).collect();

      oldest_first.sort_unstable();

      for (_, key) in oldest_first.into_iter().take(self.open.len().div_ceil(10)) {
         self.open.remove(&key);

         if let Some(Entry { status: Status::Ready { file, .. }, .. }) = self.entries.get_mut(&key) {
            *file = None;
         }
      }
   }
}

struct Shared {
   inner: Arc<dyn BlobStore>,
   options: ReplicaOptions,
   state: Mutex<State>,

   /// The network, and the memory, that copies may use, in `UNITS_PER_STREAM` for each stream.
   network: Semaphore,

   /// The part of `network` that background copies may use.
   background: Semaphore,

   background_writer: Arc<BackgroundWriter>,

   /// Tells the copier of new work while it waits for copies that run.
   has_work: Notify,
   local_reads: LocalReads,
}

/// What a replica holds, for reporting.
#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaStats {
   pub ready_objects: usize,
   pub ready_bytes: u64,
   pub pending_objects: usize,

   /// Bytes copied, and copies that failed or did not fit, since the replica was made.
   pub copied_bytes: u64,
   pub failed_copies: u64,
}

pub struct ReplicaStore {
   shared: Arc<Shared>,
}

impl ReplicaStore {
   pub fn new(inner: Arc<dyn BlobStore>, options: ReplicaOptions) -> Result<ReplicaStore> {
      let options =
         ReplicaOptions { directory: options.directory.join(SUBFOLDER), streams: options.streams.clamp(1, MAX_STREAMS), ..options };
      let _ = std::fs::remove_dir_all(&options.directory);

      std::fs::create_dir_all(&options.directory).map_err(to_error)?;

      let state = State { queues: vec![VecDeque::new(); CopyReason::COUNT + options.suffixes.len()], ..State::default() };
      let network = Semaphore::new(options.streams * UNITS_PER_STREAM as usize);
      let background = Semaphore::new(options.count_background_streams() * UNITS_PER_STREAM as usize);
      let local_reads = LocalReads::new(options.reads_in_flight);

      Ok(ReplicaStore {
         shared: Arc::new(Shared {
            inner,
            options,
            state: Mutex::new(state),
            network,
            background,
            background_writer: Arc::default(),
            has_work: Notify::new(),
            local_reads,
         }),
      })
   }

   /// Queue copies of these keys, with their sizes when known, in order, ahead of any a
   /// read queued, whatever their suffixes and query counts, and pin them: a host seeds the
   /// objects of the indexes it expects to be busy before their queries arrive
   /// (docs/query.md#warming-a-new-worker). Between two pinned copies, the one made first
   /// stays.
   pub fn seed(&self, keys: impl IntoIterator<Item = (String, Option<u64>)>) {
      let mut state = self.shared.lock();

      for (key, size) in keys {
         state.keep(&key);

         if state.is_wanted(&key) {
            state.add_queued(&key, size, CopyReason::Chosen as usize);
            state.set_pinned(&key, true);
         }
      }
      self.shared.start_copier(state);
   }

   /// Queue copies of these objects of one index, in order, whatever their suffixes and
   /// query counts. An object that has a copy keeps it, and one whose copy is queued moves
   /// up when `reason` comes before the one that it waits for. With `is_pinned`, the
   /// copies of all of them are never removed for another index's; without it, they are
   /// ordinary copies, and lose the pins that they had.
   pub fn copy_index(&self, objects: &[(String, Option<u64>)], reason: CopyReason, is_pinned: bool) {
      let mut state = self.shared.lock();

      for (key, size) in objects {
         state.keep(key);

         if state.is_wanted(key) {
            state.add_queued(key, *size, reason as usize);
         } else {
            state.move_up(key, reason as usize);
         }
         state.set_pinned(key, is_pinned);
      }
      self.shared.start_copier(state);
   }

   /// Whether each of these keys has a whole copy. It stops at the first that has none, so
   /// give the key that is copied last first.
   pub fn has_all<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> bool {
      let state = self.shared.lock();

      keys.into_iter().all(|key| matches!(state.entries.get(key), Some(Entry { status: Status::Ready { .. }, .. })))
   }

   /// Whether one of these keys needs its copy asked for again: its last copy failed a while
   /// ago, or it was removed.
   pub fn needs_copies<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> bool {
      let state = self.shared.lock();

      keys.into_iter().any(|key| state.is_wanted(key))
   }

   /// The bytes that copies of an index could take, if it displaced every other index whose
   /// copies are not pinned.
   pub fn get_room(&self, index: &str) -> u64 {
      let state = self.shared.lock();
      let others = state.by_index.iter().filter(|(other, _)| other.as_str() != index);

      self.shared.options.max_bytes.saturating_sub(others.map(|(_, group)| group.pinned_bytes).sum())
   }

   #[cfg(test)]
   fn count_missing<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> usize {
      keys.into_iter().filter(|key| !self.has_all([*key])).count()
   }

   /// Remove the copies of an index's objects that `kept` does not name, pinned ones
   /// included, and forget those that are queued. A copy that runs now stops, or goes when it
   /// ends.
   pub fn retain_index(&self, index: &str, kept: &HashSet<&str>) {
      let mut state = self.shared.lock();
      let dropped = state.list_keys(index, |key, _| !kept.contains(&**key));

      self.shared.drop_copies(&mut state, &dropped);
      self.shared.start_copier(state);
   }

   /// Take the pins of an index's copies, which then are ordinary copies.
   pub fn unpin_index(&self, index: &str) {
      let mut state = self.shared.lock();

      for key in state.list_keys(index, |_, entry| entry.is_pinned) {
         state.set_pinned(&key, false);
      }
   }

   /// Read the copies of these indexes, most wanted first, once, so that the page cache holds
   /// them: at most `max_bytes` of them, small ones first within an index. Returns the bytes
   /// read. The files just written are not always still in memory, because a kernel can give
   /// up the pages that were written back last before older ones. For the same reason, the
   /// pages of every other copy are given up first, or they could push out the ones read.
   pub async fn preload(&self, indexes: &[String], max_bytes: u64) -> u64 {
      let mut chosen: Vec<PathBuf> = Vec::new();
      let mut bytes = 0;

      for index in indexes {
         for (path, size) in self.shared.list_copies(index) {
            if bytes + size > max_bytes {
               break;
            }
            bytes += size;
            chosen.push(path);
         }
      }

      let is_chosen: HashSet<&PathBuf> = chosen.iter().collect();
      let others: Vec<String> = self.shared.lock().by_index.keys().cloned().collect();
      let others: Vec<PathBuf> = others
         .iter()
         .flat_map(|index| self.shared.list_copies(index))
         .map(|(path, _)| path)
         .filter(|path| !is_chosen.contains(path))
         .collect();

      for_each_file(others, |path| {
         let _ = File::open(path).map(|file| drop_pages(&file, 0, 0));
         0
      })
      .await;

      // The most wanted are read last, so that they are the last to leave the page cache.
      for_each_file(chosen.into_iter().rev().collect(), |path| read_through(path).unwrap_or(0)).await
   }

   /// The indexes that lost copies to make room since the last call.
   pub fn take_evicted(&self) -> Vec<String> {
      self.shared.lock().evicted.drain().collect()
   }

   /// [`seed`](Self::seed) for indexes that a host seeded before: the keys of `indexes`
   /// that an earlier seed pinned and that `keys` no longer names lose their copies, so that
   /// the objects of an epoch that a merge replaced leave room for those of the new one. A
   /// read of a removed copy goes to the store.
   pub fn reseed(&self, indexes: &[String], keys: impl IntoIterator<Item = (String, Option<u64>)>) {
      let keys: Vec<(String, Option<u64>)> = keys.into_iter().collect();
      let kept: HashSet<&str> = keys.iter().map(|(key, _)| key.as_str()).collect();

      {
         let mut state = self.shared.lock();

         for index in indexes {
            let dropped = state.list_keys(index, |key, entry| entry.is_pinned && !kept.contains(&**key));

            self.shared.drop_copies(&mut state, &dropped);
         }
         self.shared.start_copier(state);
      }
      self.seed(keys);
   }

   /// Whether copies are queued or running.
   pub fn is_copying(&self) -> bool {
      self.shared.lock().is_copying
   }

   pub fn get_stats(&self) -> ReplicaStats {
      let state = self.shared.lock();

      ReplicaStats {
         ready_objects: state.ready,
         ready_bytes: state.bytes,
         pending_objects: state.pending,
         copied_bytes: state.copied_bytes,
         failed_copies: state.failed_copies,
      }
   }
}

impl Shared {
   fn lock(&self) -> MutexGuard<'_, State> {
      self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
   }

   fn get_priority(&self, key: &str) -> Option<usize> {
      self.options.suffixes.iter().position(|suffix| key.ends_with(suffix.as_str()))
   }

   fn get_path(&self, key: &str, copy: u64) -> PathBuf {
      self.options.directory.join(format!("{}-{copy}", hex::encode(Sha256::digest(key.as_bytes()))))
   }

   /// The files of an index's whole copies and their sizes, smallest first.
   fn list_copies(&self, index: &str) -> Vec<(PathBuf, u64)> {
      let state = self.lock();
      let keys = state.by_index.get(index).into_iter().flat_map(|group| &group.keys);
      let mut copies: Vec<(PathBuf, u64)> = keys
         .filter_map(|key| match state.entries.get(key)?.status {
            Status::Ready { size, copy, .. } => Some((self.get_path(key, copy), size)),
            _ => None,
         })
         .collect();

      copies.sort_by_key(|(_, size)| *size);
      copies
   }

   /// Forget an entry, and leave the file of its copy for the copier to delete.
   fn drop_entry(&self, state: &mut State, key: &str) {
      if let Some((copy, size)) = state.remove(key) {
         state.garbage.push((self.get_path(key, copy), size));
      }
   }

   /// Forget these keys: their copies, their queued copies, and their pins. The entry of a
   /// copy that runs now goes when the copy ends.
   fn drop_copies(&self, state: &mut State, keys: &[Key]) {
      for key in keys {
         match state.entries.get(key) {
            Some(Entry { status: Status::Copying, .. }) => state.update(key, |entry| {
               entry.is_pinned = false;
               entry.is_dropped = true;
            }),
            _ => self.drop_entry(state, key),
         }
      }
   }

   /// The local copy of a key, if it is whole, marked as just read: its size, its number, and
   /// its file when it is open.
   fn get_ready(&self, key: &str) -> Option<(u64, u64, Option<Arc<File>>)> {
      let mut state = self.lock();

      state.reads += 1;

      let reads = state.reads;

      match state.entries.get_mut(key).map(|entry| &mut entry.status) {
         Some(Status::Ready { size, last_read, copy, file }) => {
            *last_read = reads;
            Some((*size, *copy, file.clone()))
         }
         _ => None,
      }
   }

   /// Open a ready copy and keep it open for later reads, closing the least recently read
   /// copies when too many are open; `None` when the copy is gone: a copy can be removed
   /// between the check that it is ready and the read, and the store still has the object.
   fn open_ready(&self, key: &str, copy: u64) -> Result<Option<Arc<File>>> {
      let file = match File::open(self.get_path(key, copy)) {
         Ok(file) => Arc::new(file),
         Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
         Err(err) => return Err(to_error(err)),
      };
      let mut state = self.lock();

      if state.open.len() >= self.options.max_open_copies {
         state.close_least_recent();
      }

      let state = &mut *state;
      let Some((name, _)) = state.entries.get_key_value(key) else {
         return Ok(Some(file));
      };
      let name = name.clone();

      match state.entries.get_mut(key).map(|entry| &mut entry.status) {
         Some(Status::Ready { file: kept @ None, copy: current, .. }) if *current == copy => {
            *kept = Some(file.clone());
            state.open.insert(name);
         }
         _ => {}
      }

      Ok(Some(file))
   }

   /// The query count of the key's index, or `None` without counts.
   fn get_key_weight(&self, key: &str) -> Option<f64> {
      self.options.heat.as_ref().map(|heat| heat.get_key_weight(key))
   }

   /// Queue a copy of a chosen key, when its index is queried enough.
   fn queue(self: &Arc<Self>, key: &str) {
      let Some(priority) = self.get_priority(key) else {
         return;
      };

      if self.get_key_weight(key).is_some_and(|weight| weight < self.options.min_queries) {
         return;
      }

      let mut state = self.lock();

      if !state.is_wanted(key) {
         return;
      }

      state.add_queued(key, None, CopyReason::COUNT + priority);
      self.start_copier(state);
   }

   fn start_copier(self: &Arc<Self>, mut state: MutexGuard<'_, State>) {
      if !state.has_work() {
         return;
      }

      if state.is_copying {
         self.has_work.notify_one();
         return;
      }

      state.is_copying = true;
      drop(state);

      let shared = self.clone();

      tokio::spawn(async move { shared.copy_queued().await });
   }

   /// The next copy of a lane that has a slot, given how many slots of each lane are
   /// taken: of the others, and of the background. The copier can stop when none is and
   /// nothing is queued.
   fn take_next(&self, running: [usize; 2]) -> Step {
      let slots = [self.options.streams, self.options.count_background_streams()].map(|streams| streams * UNITS_PER_STREAM as usize);
      let mut state = self.lock();
      let queues = 0..state.queues.len();
      let mut open = queues.filter(|queue| {
         let lane = usize::from(is_background(*queue));

         running[lane] < slots[lane]
      });

      if let Some((queue, key)) = open.find_map(|queue| Some((queue, state.pop_queued(queue)?))) {
         let size = state.entries.get(&key).and_then(|entry| entry.size);

         state.update(&key, |entry| entry.status = Status::Copying);
         return Step::Copy { key, size, is_background: is_background(queue) };
      }

      if !state.garbage.is_empty() {
         return Step::Delete;
      }

      if running != [0, 0] {
         return Step::Wait;
      }

      state.is_copying = false;
      Step::Stop
   }

   /// Delete the files of removed copies, and only then count their bytes as free. Returns
   /// whether there were any.
   async fn delete_garbage(&self) -> bool {
      let (garbage, freed) = {
         let mut state = self.lock();
         let garbage = std::mem::take(&mut state.garbage);
         let freed: u64 = garbage.iter().map(|(_, size)| size).sum();

         state.deleting += freed;
         (garbage, freed)
      };

      if garbage.is_empty() {
         return false;
      }

      let _ = tokio::task::spawn_blocking(move || {
         for (path, _) in garbage {
            let _ = std::fs::remove_file(path);
         }
      })
      .await;

      let mut state = self.lock();

      state.bytes -= freed;
      state.deleting -= freed;
      true
   }

   async fn copy_queued(self: Arc<Self>) {
      let mut copies = FuturesUnordered::new();
      let mut running = [0, 0];

      loop {
         self.delete_garbage().await;

         match self.take_next(running) {
            Step::Copy { key, size, is_background } => {
               let lane = usize::from(is_background);
               let slots = self.options.count_slots(size, is_background);
               let copy = self.copy_one(key, size, is_background);

               running[lane] += slots;
               self.lock().full_speed.note_running(running[0] > 0);
               copies.push(async move {
                  copy.await;
                  (lane, slots)
               });
               continue;
            }
            Step::Delete => continue,
            Step::Stop => return,
            Step::Wait => {}
         }

         tokio::select! {
            Some((lane, slots)) = copies.next() => {
               running[lane] -= slots;
               self.lock().full_speed.note_running(running[0] > 0);
            }
            () = self.has_work.notified() => {}
         }
      }
   }

   async fn copy_one(&self, key: Key, size: Option<u64>, is_background: bool) {
      let copied = self.copy(&key, size, is_background).await;
      let mut state = self.lock();
      let last_read = state.reads;
      let is_dropped = state.is_dropped(&key);
      let status = match copied {
         Ok(Some((size, copy))) => {
            state.copied_bytes += size;
            Status::Ready { size, last_read, copy, file: None }
         }
         Ok(None) | Err(_) => {
            state.failed_copies += u64::from(!is_dropped);
            Status::Failed { at: Instant::now() }
         }
      };

      state.update(&key, |entry| entry.status = status);

      if is_dropped {
         self.drop_entry(&mut state, &key);
      }
   }

   /// Remove copies until `size` more bytes fit for `key`, and reserve them; false when the
   /// object cannot fit. Pinned copies are never removed, and a pinned key outweighs every
   /// other.
   async fn make_room(&self, key: &str, size: u64) -> bool {
      if size > self.options.max_bytes {
         return false;
      }

      loop {
         let has_victims = {
            let mut state = self.lock();

            if state.bytes + size <= self.options.max_bytes {
               state.bytes += size;
               return true;
            }

            // Files that are going already can be room enough.
            let going = state.deleting + state.garbage.iter().map(|(_, size)| size).sum::<u64>();

            match self.options.eviction {
               _ if state.bytes + size <= self.options.max_bytes + going => true,
               Eviction::LeastQueried => self.remove_least_queried(&mut state, key, size),
               Eviction::LeastRecentlyQueried => self.remove_least_recent_index(&mut state, key),
            }
         };

         // A copy that the host removed meanwhile makes room as a victim does, and so do the
         // files that another copy is deleting now.
         let is_freed = self.delete_garbage().await;
         let is_deleting = self.lock().deleting > 0;

         if !has_victims && !is_freed && !is_deleting {
            return false;
         }

         if !is_freed && is_deleting {
            tokio::time::sleep(DELETE_POLL).await;
         }
      }
   }

   /// Remove copies of the least queried index first, then the least recently read, until
   /// `size` more bytes fit for `key`. With query counts, a copy is removed only for an index
   /// queried more than its own. Returns whether they will fit.
   fn remove_least_queried(&self, state: &mut State, key: &str, size: u64) -> bool {
      let is_pinned = state.entries.get(key).is_some_and(|entry| entry.is_pinned);
      let wanted = if is_pinned { Some(f64::INFINITY) } else { self.get_key_weight(key) };
      let mut freed: u64 = state.garbage.iter().map(|(_, size)| size).sum();

      while state.bytes + size > self.options.max_bytes + freed {
         let victim = state
            .entries
            .iter()
            .filter(|(_, entry)| !entry.is_pinned)
            .filter_map(|(key, entry)| match entry.status {
               Status::Ready { size, last_read, .. } => Some((self.get_key_weight(key).unwrap_or(0.0), last_read, key.clone(), size)),
               _ => None,
            })
            .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));

         let Some((weight, _, victim, size)) = victim else {
            return false;
         };

         if wanted.is_some_and(|wanted| weight >= wanted) {
            return false;
         }

         self.drop_entry(state, &victim);
         freed += size;
      }

      true
   }

   /// Remove every copy that is not pinned of the index queried longest ago, when that is
   /// before the last query of the key's own index. Returns whether there was one.
   fn remove_least_recent_index(&self, state: &mut State, key: &str) -> bool {
      let get_last_query = |index: &str| self.options.heat.as_ref().and_then(|heat| heat.get_last_query(index));
      let own = get_group(key);
      let is_pinned = state.entries.get(key).is_some_and(|entry| entry.is_pinned);
      let wanted = if is_pinned { Some(i64::MAX) } else { get_last_query(own) };
      let others = state.by_index.iter().filter(|(index, group)| index.as_str() != own && group.removable > 0);
      let victim = others.map(|(index, _)| (get_last_query(index), index.clone())).min();

      let Some((_, victim)) = victim.filter(|(last_query, _)| *last_query < wanted) else {
         return false;
      };

      for key in state.list_keys(&victim, |_, entry| !entry.is_pinned && matches!(entry.status, Status::Ready { .. })) {
         self.drop_entry(state, &key);
      }

      state.evicted.insert(victim);
      true
   }

   /// Copy one object whole into a local file. Returns its size and the copy's number, or
   /// `None` when the object is gone or cannot fit.
   async fn copy(&self, key: &str, size: Option<u64>, is_background: bool) -> Result<Option<(u64, u64)>> {
      let size = match size {
         Some(size) => size,
         None => match self.inner.head(key).await? {
            Some(metadata) => metadata.size,
            None => return Ok(None),
         },
      };

      if !self.make_room(key, size).await {
         return Ok(None);
      }

      let copy = {
         let mut state = self.lock();

         state.copies += 1;
         state.copies
      };
      let path = self.get_path(key, copy);
      let partial = path.with_extension("part");
      let copied = self.copy_ranges(key, size, &partial, is_background).await;
      let copied = copied.and_then(|()| std::fs::rename(&partial, &path).map_err(to_error));

      if let Err(err) = copied {
         let _ = std::fs::remove_file(&partial);

         self.lock().bytes -= size;
         return Err(err);
      }

      Ok(Some((size, copy)))
   }

   async fn copy_ranges(&self, key: &str, size: u64, partial: &Path, is_background: bool) -> Result<()> {
      let file = Arc::new(File::create(partial).map_err(to_error)?);
      let chunk = self.options.chunk_bytes.max(1);
      let offsets: Vec<u64> = (0..size).step_by(chunk as usize).collect();

      file.set_len(size).map_err(to_error)?;

      stream::iter(offsets)
         .map(|offset| {
            let file = file.clone();
            let range = ByteRange { offset, length: chunk.min(size - offset) };
            let units = self.options.count_units(range.length);

            async move {
               let _background = match is_background {
                  true => Some(self.background.acquire_many(units).await.map_err(QuarryError::other)?),
                  false => None,
               };
               let permit = self.network.acquire_many(units).await.map_err(QuarryError::other)?;

               if self.lock().is_dropped(key) {
                  return Err(QuarryError::Other(format!("{key} is wanted no more")));
               }

               let bytes = self.inner.get(key, Some(range)).await?;

               if bytes.len() as u64 != range.length {
                  return Err(QuarryError::Other(format!("short read copying {key} at {offset}")));
               }

               if is_background {
                  self.background_writer.write(&file, &bytes, offset, self.get_background_pace()).await?;
               } else {
                  tokio::task::spawn_blocking(move || write_flushed(&file, &bytes, offset))
                     .await
                     .map_err(|err| QuarryError::Other(format!("copy task failed: {err}")))?
                     .map_err(to_error)?;
                  self.lock().full_speed.note_copied(range.length);
               }

               // Until here, so that a disk slower than the network does not leave the ranges
               // that wait for it in memory without a limit.
               drop(permit);
               Ok(())
            }
         })
         .buffer_unordered(self.options.streams)
         .try_collect::<Vec<()>>()
         .await?;
      Ok(())
   }

   /// The least seconds for each byte of a background write, at half of the full speed.
   fn get_background_pace(&self) -> f64 {
      let streams_once = self.options.streams as u64 * self.options.chunk_bytes;
      let mut state = self.lock();
      let full = state.full_speed.get_seconds_per_byte(streams_once).unwrap_or(1.0 / ASSUMED_BYTES_PER_SECOND);

      *state.background_pace.get_or_insert(2.0 * full)
   }

   /// A read of a whole copy, or `None` when there is none, or it cannot be read. The store
   /// still has the object, so a fault of the local disk costs time and not the answer.
   async fn read_local(&self, key: &str, range: Option<ByteRange>) -> Option<Bytes> {
      let (size, copy, open) = self.get_ready(key)?;
      let opened = match open {
         Some(file) => Ok(file),
         None => self.open_ready(key, copy).transpose()?,
      };
      let ByteRange { offset, length } = range.unwrap_or(ByteRange { offset: 0, length: size });

      // The store fails it, as every store must.
      if offset.checked_add(length).is_none_or(|end| end > size) {
         return None;
      }

      let read = match opened {
         Ok(file) => self.local_reads.read(&file, offset, length).await.map_err(to_error),
         Err(err) => Err(err),
      };

      read.inspect_err(|err| eprintln!("cannot read a local copy of {key}: {err}")).ok()
   }
}

/// Writes a range of a copy, and waits until the disk has it. Otherwise the kernel writes it
/// later, and gigabytes of finished copies take the disk from the searches that read it.
fn write_flushed(file: &File, bytes: &[u8], offset: u64) -> std::io::Result<()> {
   file.write_all_at(bytes, offset)?;
   flush(file, offset, bytes.len() as u64)
}

/// A part of a background copy that waits to be written.
struct BackgroundWrite {
   file: Arc<File>,
   bytes: Bytes,
   offset: u64,

   /// The least time from this write to the next one.
   least: Duration,
   written: oneshot::Sender<std::io::Result<()>>,
}

#[derive(Default)]
struct BackgroundWrites {
   waiting: VecDeque<BackgroundWrite>,
   is_writing: bool,
}

impl BackgroundWrites {
   /// Take the first writes that wait, as many as may go before one rest, and at least one.
   fn take_group(&mut self) -> Vec<BackgroundWrite> {
      // The copy of a closed one has ended, so its file is gone.
      self.waiting.retain(|write| !write.written.is_closed());

      let mut bytes = 0;
      let fitting = self.waiting.iter().enumerate().take_while(|(i, write)| {
         bytes += write.bytes.len();
         *i == 0 || bytes <= BACKGROUND_WRITE_BYTES
      });
      let count = fitting.count();

      self.waiting.drain(..count).collect()
   }
}

/// Writes the copies that nobody waits for, with a rest after each group of writes, so that
/// searches have the disk at least half of the time. A rest alone is not enough on a disk with
/// a limit of throughput: the limit lets the next write go faster, and the copies take all of
/// the throughput. So each byte takes at least a given time.
///
/// Small writes go in a group, and the disk takes them at the same time. Otherwise each would
/// need the latency of the disk two times, and thousands of small objects would take longer
/// than all the bytes of the large ones.
#[derive(Default)]
struct BackgroundWriter {
   writes: Mutex<BackgroundWrites>,
}

impl BackgroundWriter {
   fn lock(&self) -> MutexGuard<'_, BackgroundWrites> {
      self.writes.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
   }

   /// Write a range of a copy, of which each byte takes at least `pace` seconds. It ends when
   /// the disk has the range, and before the last rest.
   async fn write(self: &Arc<Self>, file: &Arc<File>, bytes: &Bytes, offset: u64, pace: f64) -> Result<()> {
      for start in (0..bytes.len()).step_by(BACKGROUND_WRITE_BYTES) {
         let piece = bytes.slice(start..bytes.len().min(start + BACKGROUND_WRITE_BYTES));
         let least = Duration::from_secs_f64(pace * piece.len() as f64);
         let (written, is_written) = oneshot::channel();

         self.add(BackgroundWrite { file: file.clone(), bytes: piece, offset: offset + start as u64, least, written });
         is_written.await.map_err(QuarryError::other)?.map_err(to_error)?;
      }

      Ok(())
   }

   fn add(self: &Arc<Self>, write: BackgroundWrite) {
      let mut writes = self.lock();

      writes.waiting.push_back(write);

      if !std::mem::replace(&mut writes.is_writing, true) {
         tokio::spawn(self.clone().write_waiting());
      }
   }

   async fn write_waiting(self: Arc<Self>) {
      loop {
         let group = {
            let mut writes = self.lock();
            let group = writes.take_group();

            writes.is_writing = !group.is_empty();
            group
         };

         if group.is_empty() {
            return;
         }

         // The writes of a group whose task failed end with an error, because the task drops
         // their senders.
         let _ = tokio::task::spawn_blocking(move || {
            let least = group.iter().map(|write| write.least).sum();

            work_and_rest(least, || write_group(group));
         })
         .await;
      }
   }
}

/// Give the disk all writes of a group at once, and wait until it has them. They also give up
/// their pages, or gigabytes of copies would push out those that searches read.
fn write_group(group: Vec<BackgroundWrite>) {
   let started: Vec<(BackgroundWrite, std::io::Result<()>)> = group
      .into_iter()
      .map(|write| {
         let started = write.file.write_all_at(&write.bytes, write.offset);
         let started = started.and_then(|()| start_flush(&write.file, write.offset, write.bytes.len() as u64));

         (write, started)
      })
      .collect();

   for (BackgroundWrite { file, bytes, offset, written, .. }, started) in started {
      let flushed = started.and_then(|()| flush(&file, offset, bytes.len() as u64));

      drop_pages(&file, offset, bytes.len() as u64);

      let _ = written.send(flushed);
   }
}

/// Work, and then wait for as long as the work took, or until `least` has passed.
fn work_and_rest<T>(least: Duration, work: impl FnOnce() -> T) -> T {
   let started = Instant::now();
   let done = work();
   let took = started.elapsed();

   std::thread::sleep(took.max(least.saturating_sub(took)));
   done
}

/// Wait until the disk has a range of a file. Not `fsync`, which also commits the file system's
/// journal for each file: a copy need not outlive the process.
#[cfg(target_os = "linux")]
fn flush(file: &File, offset: u64, length: u64) -> std::io::Result<()> {
   let wait = libc::SYNC_FILE_RANGE_WAIT_BEFORE | libc::SYNC_FILE_RANGE_WRITE | libc::SYNC_FILE_RANGE_WAIT_AFTER;

   sync_range(file, offset, length, wait)
}

/// Let the disk begin with a range of a file, without a wait for its end.
#[cfg(target_os = "linux")]
fn start_flush(file: &File, offset: u64, length: u64) -> std::io::Result<()> {
   sync_range(file, offset, length, libc::SYNC_FILE_RANGE_WRITE)
}

#[cfg(target_os = "linux")]
fn sync_range(file: &File, offset: u64, length: u64, flags: libc::c_uint) -> std::io::Result<()> {
   use std::os::fd::AsRawFd;

   // SAFETY: the call takes no pointer, and the descriptor is open while `file` lives.
   if unsafe { libc::sync_file_range(file.as_raw_fd(), offset as libc::off64_t, length as libc::off64_t, flags) } == 0 {
      return Ok(());
   }

   let err = std::io::Error::last_os_error();

   // Any other error is a file system that cannot flush a range, whose copy is still good.
   match err.raw_os_error() {
      Some(libc::EIO | libc::ENOSPC) => Err(err),
      _ => Ok(()),
   }
}

#[cfg(not(target_os = "linux"))]
fn start_flush(_: &File, _: u64, _: u64) -> std::io::Result<()> {
   Ok(())
}

#[cfg(not(target_os = "linux"))]
fn flush(_: &File, _: u64, _: u64) -> std::io::Result<()> {
   Ok(())
}

/// Run work on files, several at a time and in order, on threads that can wait for the disk.
/// Returns the sum of what it returns.
async fn for_each_file(paths: Vec<PathBuf>, work: impl Fn(&Path) -> u64 + Send + Copy + 'static) -> u64 {
   stream::iter(paths)
      .map(|path| tokio::task::spawn_blocking(move || work(&path)))
      .buffer_unordered(PRELOADS_IN_FLIGHT)
      .map(|done| done.unwrap_or(0))
      .fold(0, |sum, done| async move { sum + done })
      .await
}

/// Give up the pages of a range of a file that the page cache has; a length of 0 is to the
/// end. They are clean, because a copy is flushed when it is made.
#[cfg(target_os = "linux")]
fn drop_pages(file: &File, offset: u64, length: u64) {
   use std::os::fd::AsRawFd;

   // SAFETY: the descriptor is open while `file` lives.
   unsafe { libc::posix_fadvise(file.as_raw_fd(), offset as libc::off_t, length as libc::off_t, libc::POSIX_FADV_DONTNEED) };
}

#[cfg(not(target_os = "linux"))]
fn drop_pages(_: &File, _: u64, _: u64) {}

/// Read a file to its end, and return its length.
fn read_through(path: &Path) -> std::io::Result<u64> {
   let file = File::open(path)?;
   let mut buffer = vec![0u8; 1024 * 1024];
   let mut offset = 0;

   loop {
      match file.read_at(&mut buffer, offset)? {
         0 => return Ok(offset),
         read => offset += read as u64,
      }
   }
}

#[async_trait]
impl BlobStore for ReplicaStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      if let Some(bytes) = self.shared.read_local(key, range).await {
         record_local_read(bytes.len() as u64);
         return Ok(bytes);
      }

      self.shared.queue(key);
      self.shared.inner.get(key, range).await
   }

   fn is_local(&self, key: &str) -> bool {
      self.shared.lock().entries.get(key).is_some_and(|entry| matches!(entry.status, Status::Ready { .. }))
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      self.shared.inner.head(key).await
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      self.shared.inner.list(prefix, options).await
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      self.shared.inner.put_if_absent(key, body, crc64nvme).await
   }

   async fn delete(&self, key: &str) -> Result<()> {
      self.shared.inner.delete(key).await
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::storage::fs_blob_store::FsBlobStore;
   use crate::testing::counting_blob_store::CountingBlobStore;
   use crate::testing::fixed_clock::FixedClock;
   use crate::testing::memory_blob_store::MemoryBlobStore;
   use std::sync::atomic::{AtomicUsize, Ordering};

   fn make_root() -> PathBuf {
      let mut random = [0u8; 8];

      getrandom::fill(&mut random).unwrap();
      std::env::temp_dir().join(format!("quarry-replica-test-{}", hex::encode(random)))
   }

   fn make_options(directory: PathBuf, max_bytes: u64) -> ReplicaOptions {
      ReplicaOptions {
         directory,
         max_bytes,
         chunk_bytes: 7,
         streams: 2,
         suffixes: vec!["binary.bin".to_string(), "i8.bin".to_string()],
         heat: None,
         min_queries: 0.0,
         eviction: Eviction::default(),
         max_open_copies: DEFAULT_MAX_OPEN_COPIES,
         reads_in_flight: 2,
      }
   }

   #[tokio::test]
   async fn empties_only_its_own_subfolder_when_it_starts() {
      let root = make_root();
      let inner = Arc::new(FsBlobStore::with_sync(root.join("store"), false));

      std::fs::create_dir_all(root.join(SUBFOLDER)).unwrap();
      std::fs::write(root.join("other.txt"), b"keep").unwrap();
      std::fs::write(root.join(SUBFOLDER).join("old"), b"drop").unwrap();

      ReplicaStore::new(inner, make_options(root.clone(), 1000)).unwrap();

      assert!(root.join("other.txt").exists());
      assert!(!root.join(SUBFOLDER).join("old").exists());

      std::fs::remove_dir_all(&root).unwrap();
   }

   async fn wait_until_idle(store: &ReplicaStore) {
      for _ in 0..200 {
         if store.get_stats().pending_objects == 0 {
            return;
         }
         tokio::time::sleep(Duration::from_millis(5)).await;
      }
      panic!("copies never finished");
   }

   #[tokio::test]
   async fn serves_ranges_from_a_whole_copy_once_it_is_made() {
      let root = make_root();
      let inner = Arc::new(FsBlobStore::with_sync(root.join("store"), false));
      let body = Bytes::from((0u8..=200).collect::<Vec<u8>>());

      inner.put_if_absent("s/vec/f/i8.bin", body.clone(), &crate::formats::crc64nvme::crc64nvme_base64(&body)).await.unwrap();

      let store = ReplicaStore::new(inner, make_options(root.join("replica"), 1000)).unwrap();
      let range = Some(ByteRange { offset: 10, length: 20 });

      assert!(!store.is_local("s/vec/f/i8.bin"));
      assert_eq!(store.get("s/vec/f/i8.bin", range).await.unwrap(), body.slice(10..30));
      wait_until_idle(&store).await;
      assert_eq!(store.get_stats().ready_bytes, 201);
      assert!(store.is_local("s/vec/f/i8.bin"));

      // Served locally now, even with the inner object gone.
      std::fs::remove_dir_all(root.join("store")).unwrap();
      assert_eq!(store.get("s/vec/f/i8.bin", range).await.unwrap(), body.slice(10..30));
      assert_eq!(store.get("s/vec/f/i8.bin", None).await.unwrap(), body);
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn keeps_only_the_most_recently_read_copies_open() {
      let root = make_root();
      let inner = Arc::new(FsBlobStore::with_sync(root.join("store"), false));
      let keys: Vec<String> = (0..25).map(|i| format!("s{i}/binary.bin")).collect();
      let get_body = |i: usize| Bytes::from(format!("copy {i}"));

      for (i, key) in keys.iter().enumerate() {
         inner.put_if_absent(key, get_body(i), &crate::formats::crc64nvme::crc64nvme_base64(&get_body(i))).await.unwrap();
      }

      let options = ReplicaOptions { max_open_copies: 20, ..make_options(root.join("replica"), 1_000_000) };
      let store = ReplicaStore::new(inner, options).unwrap();

      store.seed(keys.iter().map(|key| (key.clone(), None)));
      wait_until_idle(&store).await;

      for (i, key) in keys.iter().enumerate() {
         assert_eq!(store.get(key, None).await.unwrap(), get_body(i));
      }

      let state = store.shared.lock();
      let is_open =
         |key: &String| matches!(state.entries.get(key.as_str()), Some(Entry { status: Status::Ready { file: Some(_), .. }, .. }));

      // Past 20 open copies, two close at a time: at the 21st, 23rd, and 25th.
      assert_eq!(state.open.len(), 19);
      assert!(keys[..6].iter().all(|key| !is_open(key)), "the least recently read copies are closed");
      assert!(keys[6..].iter().all(is_open), "the most recently read copies are open");
      drop(state);
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn copies_only_chosen_objects_within_the_byte_bound() {
      let root = make_root();
      let inner = Arc::new(FsBlobStore::with_sync(root.join("store"), false));
      let body = Bytes::from(vec![7u8; 50]);
      let crc = crate::formats::crc64nvme::crc64nvme_base64(&body);

      for key in ["a/meta.bin", "a/binary.bin", "b/binary.bin"] {
         inner.put_if_absent(key, body.clone(), &crc).await.unwrap();
      }

      let store = ReplicaStore::new(inner, make_options(root.join("replica"), 60)).unwrap();

      for key in ["a/meta.bin", "a/binary.bin"] {
         store.get(key, None).await.unwrap();
      }
      wait_until_idle(&store).await;
      assert_eq!((store.get_stats().ready_objects, store.get_stats().ready_bytes), (1, 50));

      // A second copy displaces the first, since both do not fit.
      store.get("b/binary.bin", None).await.unwrap();
      wait_until_idle(&store).await;
      assert_eq!((store.get_stats().ready_objects, store.get_stats().ready_bytes), (1, 50));
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn copies_only_indexes_queried_enough_and_keeps_the_busier_one() {
      let root = make_root();
      let inner = Arc::new(FsBlobStore::with_sync(root.join("store"), false));
      let body = Bytes::from(vec![7u8; 50]);
      let crc = crate::formats::crc64nvme::crc64nvme_base64(&body);
      let heat = Arc::new(IndexHeat::new(10));

      for key in ["indexes/busy/s/binary.bin", "indexes/rare/s/binary.bin"] {
         inner.put_if_absent(key, body.clone(), &crc).await.unwrap();
      }

      let options = ReplicaOptions { heat: Some(heat.clone()), min_queries: 2.0, ..make_options(root.join("replica"), 60) };
      let store = ReplicaStore::new(inner, options).unwrap();

      // One query is not enough to copy.
      heat.record("busy");
      store.get("indexes/busy/s/binary.bin", None).await.unwrap();
      wait_until_idle(&store).await;
      assert_eq!(store.get_stats().ready_objects, 0);

      for index in ["busy", "busy", "rare", "rare"] {
         heat.record(index);
      }
      store.get("indexes/busy/s/binary.bin", None).await.unwrap();
      wait_until_idle(&store).await;
      assert_eq!(store.get_stats().ready_bytes, 50);

      // The rarer index does not displace the busier one's copy.
      store.get("indexes/rare/s/binary.bin", None).await.unwrap();
      wait_until_idle(&store).await;
      assert!(store.shared.get_ready("indexes/busy/s/binary.bin").is_some());
      assert!(store.shared.get_ready("indexes/rare/s/binary.bin").is_none());
      std::fs::remove_dir_all(&root).unwrap();
   }

   const BODY_BYTES: u64 = 50;

   /// A replica with room for `copies` bodies over a store that holds `keys`, which removes
   /// the copies of the index queried longest ago, and the clock of its query times.
   async fn make_shared(
      root: &Path,
      keys: &[&str],
      copies: u64,
   ) -> (ReplicaStore, Arc<CountingBlobStore>, Arc<IndexHeat>, Arc<FixedClock>) {
      let files = FsBlobStore::with_sync(root.join("store"), false);
      let body = Bytes::from(vec![7u8; BODY_BYTES as usize]);

      for key in keys {
         files.put_if_absent(key, body.clone(), &crate::formats::crc64nvme::crc64nvme_base64(&body)).await.unwrap();
      }

      let inner = Arc::new(CountingBlobStore::new(Arc::new(files)));
      let clock = Arc::new(FixedClock::new(0));
      let heat = Arc::new(IndexHeat::with_clock(10, 1000.0, clock.clone()));
      let options = ReplicaOptions {
         heat: Some(heat.clone()),
         chunk_bytes: BODY_BYTES,
         // One read at a time, so that the order of the reads is the order of the copies.
         streams: 1,
         suffixes: Vec::new(),
         eviction: Eviction::LeastRecentlyQueried,
         ..make_options(root.join("replica"), copies * BODY_BYTES)
      };

      (ReplicaStore::new(inner.clone(), options).unwrap(), inner, heat, clock)
   }

   /// Let the next request for a copy that failed just now queue it again.
   fn forget_failures(store: &ReplicaStore) {
      let mut state = store.shared.lock();
      let failed: Vec<Key> =
         state.entries.iter().filter(|(_, entry)| matches!(entry.status, Status::Failed { .. })).map(|(key, _)| key.clone()).collect();

      for key in failed {
         assert!(state.remove(&key).is_none());
      }
   }

   fn to_objects(keys: &[&str]) -> Vec<(String, Option<u64>)> {
      keys.iter().map(|key| (key.to_string(), Some(BODY_BYTES))).collect()
   }

   async fn wait_until_stopped(store: &ReplicaStore) {
      for _ in 0..200 {
         if !store.is_copying() {
            return;
         }
         tokio::time::sleep(Duration::from_millis(5)).await;
      }
      panic!("the copier never stopped");
   }

   #[tokio::test]
   async fn makes_room_by_removing_the_index_queried_longest_ago() {
      let root = make_root();
      let (a, b, c) = (["indexes/a/s/1", "indexes/a/s/2"], ["indexes/b/s/1", "indexes/b/s/2"], ["indexes/c/s/1"]);
      let keys: Vec<&str> = a.iter().chain(&b).chain(&c).copied().collect();
      let (store, _, heat, clock) = make_shared(&root, &keys, 4).await;

      // Index a has the most queries, but b has the newest.
      for (index, at) in [("a", 1), ("a", 2), ("a", 3), ("b", 4)] {
         clock.set(at);
         heat.record(index);
      }
      store.copy_index(&to_objects(&a), CopyReason::Queried, false);
      store.copy_index(&to_objects(&b), CopyReason::Queried, false);
      wait_until_stopped(&store).await;
      assert!(store.has_all(a.into_iter().chain(b)) && !store.has_all(a.into_iter().chain(c)));

      // Never queried, so it displaces nothing.
      store.copy_index(&to_objects(&c), CopyReason::Queried, false);
      wait_until_stopped(&store).await;
      assert_eq!(store.count_missing(c), 1);
      assert!(store.take_evicted().is_empty());

      // Queried last, it displaces the whole of a. Its copy failed just now, so a new one is
      // asked for under a key that has not failed.
      clock.set(5);
      heat.record("c");
      forget_failures(&store);
      store.copy_index(&to_objects(&c), CopyReason::Queried, false);
      wait_until_stopped(&store).await;
      assert_eq!((store.count_missing(a), store.count_missing(b), store.count_missing(c)), (2, 0, 0));
      assert_eq!(store.take_evicted(), ["a"]);
      assert!(store.take_evicted().is_empty());
      assert_eq!(store.get_stats().ready_bytes, 3 * BODY_BYTES);
      assert_eq!(std::fs::read_dir(root.join("replica").join(SUBFOLDER)).unwrap().count(), 3);
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn never_removes_a_pinned_index_to_make_room() {
      let root = make_root();
      let (a, b) = (["indexes/a/s/1"], ["indexes/b/s/1"]);
      let (store, _, heat, clock) = make_shared(&root, &[a[0], b[0]], 1).await;

      store.copy_index(&to_objects(&a), CopyReason::Chosen, true);
      wait_until_stopped(&store).await;
      clock.set(9);
      heat.record("b");
      store.copy_index(&to_objects(&b), CopyReason::Queried, false);
      wait_until_stopped(&store).await;
      assert_eq!((store.count_missing(a), store.count_missing(b)), (0, 1));

      // Without its pin, the index is an ordinary one.
      store.copy_index(&to_objects(&a), CopyReason::Chosen, false);
      forget_failures(&store);
      store.copy_index(&to_objects(&b), CopyReason::Queried, false);
      wait_until_stopped(&store).await;
      assert_eq!((store.count_missing(a), store.count_missing(b)), (1, 0));
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn copies_a_new_epoch_before_chosen_and_queried_indexes() {
      let root = make_root();
      let keys = ["indexes/queried/s/1", "indexes/chosen/s/1", "indexes/local/s/2"];
      let (store, inner, _, _) = make_shared(&root, &keys, 10).await;

      store.copy_index(&to_objects(&keys[..1]), CopyReason::Queried, false);
      store.copy_index(&to_objects(&keys[1..2]), CopyReason::Chosen, true);
      store.copy_index(&to_objects(&keys[2..]), CopyReason::NewEpoch, false);
      wait_until_stopped(&store).await;

      let copied: Vec<String> = inner.calls().into_iter().map(|call| call.key).collect();

      assert_eq!(copied, [keys[2], keys[1], keys[0]], "one read each, with no size request");
      std::fs::remove_dir_all(&root).unwrap();
   }

   /// A store whose reads take a while, and that remembers how many ran at once.
   struct SlowStore {
      inner: MemoryBlobStore,
      running: AtomicUsize,
      peak: AtomicUsize,
   }

   #[async_trait]
   impl BlobStore for SlowStore {
      async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
         self.peak.fetch_max(self.running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
         tokio::time::sleep(Duration::from_millis(5)).await;

         if key.ends_with("/hangs") {
            std::future::pending::<()>().await;
         }

         self.running.fetch_sub(1, Ordering::SeqCst);
         self.inner.get(key, range).await
      }

      async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
         self.inner.head(key).await
      }

      async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
         self.inner.list(prefix, options).await
      }
   }

   #[tokio::test]
   async fn copies_objects_and_their_ranges_together_within_the_limit_of_reads() {
      let root = make_root();
      let inner = MemoryBlobStore::new();
      let body = Bytes::from(vec![7u8; 30]);
      let keys: Vec<String> = (0..40).map(|i| format!("indexes/a/s/{i}")).collect();

      for key in &keys {
         inner.put_if_absent(key, body.clone(), &crate::formats::crc64nvme::crc64nvme_base64(&body)).await.unwrap();
      }

      // Each object is three ranges, so objects and their ranges share the limit.
      let slow = Arc::new(SlowStore { inner, running: AtomicUsize::new(0), peak: AtomicUsize::new(0) });
      let options = ReplicaOptions { streams: 8, chunk_bytes: 10, ..make_options(root.join("replica"), 30 * 35) };
      let store = ReplicaStore::new(slow.clone(), options).unwrap();
      let objects: Vec<(String, Option<u64>)> = keys.iter().map(|key| (key.clone(), Some(30))).collect();

      store.copy_index(&objects, CopyReason::Chosen, true);
      wait_until_stopped(&store).await;

      assert_eq!(slow.peak.load(Ordering::SeqCst), 8);
      assert_eq!(store.get_stats().ready_objects, 35, "as many as fit");
      assert_eq!(store.get_stats().ready_bytes, 30 * 35);

      // Work that arrives while copies run is taken at once, and work after a stop too.
      store.retain_index("a", &HashSet::new());
      forget_failures(&store);
      store.copy_index(&objects[..2], CopyReason::Chosen, true);
      tokio::time::sleep(Duration::from_millis(2)).await;
      store.copy_index(&objects[2..4], CopyReason::NewEpoch, true);
      wait_until_stopped(&store).await;
      assert_eq!((store.get_stats().ready_objects, store.get_stats().ready_bytes), (4, 120));
      assert_eq!(store.get(&keys[3], None).await.unwrap(), body);
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn copies_in_the_background_last_and_the_searched_ones_first_among_them() {
      let root = make_root();
      let keys = ["indexes/a/s/1", "indexes/b/s/1", "indexes/c/s/1", "indexes/d/s/1", "indexes/chosen/s/1"];
      let (store, inner, _, _) = make_shared(&root, &keys, 10).await;

      store.copy_index(&to_objects(&keys[..4]), CopyReason::Background, true);

      // Searches of c and then of b move them, in that order, and a second one changes
      // nothing.
      for key in [keys[2], keys[1], keys[2]] {
         store.copy_index(&to_objects(&[key]), CopyReason::BackgroundSearched, true);
      }
      store.copy_index(&to_objects(&keys[4..]), CopyReason::Chosen, true);
      wait_until_stopped(&store).await;

      let copied: Vec<String> = inner.calls().into_iter().map(|call| call.key).collect();

      assert_eq!(copied, [keys[4], keys[2], keys[1], keys[0], keys[3]], "each is read once");
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn background_copies_take_few_streams_and_hold_up_no_others() {
      let root = make_root();
      let memory = MemoryBlobStore::new();
      let body = Bytes::from(vec![7u8; 10]);
      let to_keys = |index: &str| -> Vec<(String, Option<u64>)> { (0..40).map(|i| (format!("indexes/{index}/s/{i}"), Some(10))).collect() };
      let (later, chosen) = (to_keys("later"), to_keys("chosen"));

      for (key, _) in later.iter().chain(&chosen) {
         memory.put_if_absent(key, body.clone(), &crate::formats::crc64nvme::crc64nvme_base64(&body)).await.unwrap();
      }

      let slow = Arc::new(SlowStore { inner: memory, running: AtomicUsize::new(0), peak: AtomicUsize::new(0) });
      let options = ReplicaOptions { streams: 16, chunk_bytes: 10, ..make_options(root.join("replica"), 10_000) };
      let store = ReplicaStore::new(slow.clone(), options).unwrap();

      store.copy_index(&later, CopyReason::Background, true);

      while store.get_stats().ready_objects < 6 {
         tokio::time::sleep(Duration::from_millis(1)).await;
      }
      assert_eq!(slow.peak.load(Ordering::SeqCst), 2, "an eighth of the streams");

      store.copy_index(&chosen, CopyReason::Chosen, true);

      while !store.has_all(chosen.iter().map(|(key, _)| key.as_str())) {
         tokio::time::sleep(Duration::from_millis(1)).await;
      }
      assert!(store.get_stats().pending_objects > 0, "the background copies go on after the others");
      assert!(slow.peak.load(Ordering::SeqCst) <= 16, "all copies share the streams");
      wait_until_stopped(&store).await;
      assert_eq!(store.get_stats().ready_objects, 80);
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn background_copies_go_at_most_half_as_fast_as_the_others_went() {
      let root = make_root();
      let memory = MemoryBlobStore::new();
      let body = Bytes::from(vec![7u8; 10]);
      let to_keys = |index: &str| -> Vec<(String, Option<u64>)> { (0..20).map(|i| (format!("indexes/{index}/s/{i}"), Some(10))).collect() };
      let (chosen, later) = (to_keys("chosen"), to_keys("later"));

      for (key, _) in chosen.iter().chain(&later) {
         memory.put_if_absent(key, body.clone(), &crate::formats::crc64nvme::crc64nvme_base64(&body)).await.unwrap();
      }

      let slow = Arc::new(SlowStore { inner: memory, running: AtomicUsize::new(0), peak: AtomicUsize::new(0) });
      let options = ReplicaOptions { streams: 1, chunk_bytes: 10, ..make_options(root.join("replica"), 10_000) };
      let store = ReplicaStore::new(slow, options).unwrap();

      store.copy_index(&chosen, CopyReason::Chosen, true);
      wait_until_stopped(&store).await;

      let full = store.shared.lock().full_speed.busy;
      let started = Instant::now();

      assert!(full >= Duration::from_millis(100), "20 reads of 5 ms: {full:?}");
      store.copy_index(&later, CopyReason::Background, true);
      wait_until_stopped(&store).await;

      // Nothing waits for the rest of the last one of the 20.
      assert!(started.elapsed() >= full * 2 * 19 / 20, "{:?} after {full:?}", started.elapsed());

      // Copies that take long and bring little do not slow the background copies down.
      let pace = store.shared.get_background_pace();

      store.shared.lock().full_speed.busy += Duration::from_secs(60);
      assert_eq!(store.shared.get_background_pace(), pace);
      std::fs::remove_dir_all(&root).unwrap();
   }

   /// A store of objects of one size, and their keys with their sizes.
   async fn make_objects(count: usize, size: usize) -> (MemoryBlobStore, Vec<(String, Option<u64>)>) {
      let memory = MemoryBlobStore::new();
      let body = Bytes::from(vec![7u8; size]);
      let objects: Vec<(String, Option<u64>)> = (0..count).map(|i| (format!("indexes/a/s/{i}"), Some(size as u64))).collect();

      for (key, _) in &objects {
         memory.put_if_absent(key, body.clone(), &crate::formats::crc64nvme::crc64nvme_base64(&body)).await.unwrap();
      }

      (memory, objects)
   }

   #[tokio::test]
   async fn background_copies_have_a_limit_of_speed_when_none_was_measured() {
      let root = make_root();
      let size = 1024 * 1024;
      let (memory, objects) = make_objects(6, size).await;
      let options = ReplicaOptions { chunk_bytes: DEFAULT_CHUNK_BYTES, ..make_options(root.join("replica"), 100_000_000) };
      let store = ReplicaStore::new(Arc::new(memory), options).unwrap();
      let started = Instant::now();

      store.copy_index(&objects, CopyReason::Background, true);
      wait_until_stopped(&store).await;
      assert_eq!(store.get_stats().ready_objects, 6);

      // Nothing waits for the rest of the last one.
      assert!(started.elapsed() >= Duration::from_secs_f64((5 * size) as f64 / 62_500_000.0), "{:?}", started.elapsed());
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn small_background_writes_that_wait_together_rest_only_once() {
      let root = make_root();
      let (memory, objects) = make_objects(20, 10).await;
      let options = ReplicaOptions { streams: 32, chunk_bytes: DEFAULT_CHUNK_BYTES, ..make_options(root.join("replica"), 10_000) };
      let store = ReplicaStore::new(Arc::new(memory), options).unwrap();

      // A tenth of a second for each object, which is nearly two seconds one after
      // another.
      store.shared.lock().background_pace = Some(0.01);

      let started = Instant::now();

      store.copy_index(&objects, CopyReason::Background, true);
      wait_until_stopped(&store).await;
      assert_eq!(store.get_stats().ready_objects, 20);
      assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn a_searched_index_waits_behind_as_many_large_objects_as_background_streams() {
      let root = make_root();
      let (memory, objects) = make_objects(40, 30).await;
      let slow = SlowStore { inner: memory, running: AtomicUsize::new(0), peak: AtomicUsize::new(0) };
      let inner = Arc::new(CountingBlobStore::new(Arc::new(slow)));
      let options = ReplicaOptions { streams: 16, chunk_bytes: 10, ..make_options(root.join("replica"), 10_000) };
      let store = ReplicaStore::new(inner.clone(), options).unwrap();
      let (searched, others) = objects.split_last().unwrap();

      store.copy_index(others, CopyReason::Background, true);

      while store.get_stats().ready_objects == 0 {
         tokio::time::sleep(Duration::from_millis(1)).await;
      }

      let done = store.get_stats().ready_objects;

      store.copy_index(std::slice::from_ref(searched), CopyReason::BackgroundSearched, true);
      wait_until_stopped(&store).await;

      let before: HashSet<String> = inner.calls().into_iter().map(|call| call.key).take_while(|key| *key != searched.0).collect();

      assert!(before.len() <= done + 2, "{} objects first, and {done} were done", before.len());
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn small_background_objects_go_several_to_a_stream() {
      let root = make_root();
      let (memory, objects) = make_objects(40, 10).await;
      let slow = Arc::new(SlowStore { inner: memory, running: AtomicUsize::new(0), peak: AtomicUsize::new(0) });
      let options = ReplicaOptions { streams: 16, chunk_bytes: 80, ..make_options(root.join("replica"), 10_000) };
      let store = ReplicaStore::new(slow.clone(), options).unwrap();

      store.copy_index(&objects, CopyReason::Background, true);
      wait_until_stopped(&store).await;
      assert_eq!(slow.peak.load(Ordering::SeqCst), 16, "eight for each of two streams");
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn a_copy_that_hangs_does_not_slow_the_background_copies() {
      let root = make_root();
      let (memory, mut objects) = make_objects(40, 10).await;
      let slow = Arc::new(SlowStore { inner: memory, running: AtomicUsize::new(0), peak: AtomicUsize::new(0) });
      let options = ReplicaOptions { streams: 2, chunk_bytes: 10, ..make_options(root.join("replica"), 10_000) };
      let store = ReplicaStore::new(slow, options).unwrap();
      let started = Instant::now();

      objects.push(("indexes/a/s/hangs".to_string(), Some(10)));
      store.copy_index(&objects, CopyReason::Chosen, true);

      while store.get_stats().ready_objects < 40 {
         tokio::time::sleep(Duration::from_millis(1)).await;
      }

      let took = started.elapsed();

      tokio::time::sleep(took * 3).await;

      let pace = store.shared.get_background_pace();

      assert!(pace <= 2.0 * took.as_secs_f64() / 400.0, "{pace} s for each byte, after 400 bytes in {took:?}");
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[test]
   fn the_time_until_late_bytes_counts() {
      let mut speed = Speed::default();
      let pause = Duration::from_millis(20);

      speed.note_running(true);
      std::thread::sleep(pause);
      speed.note_copied(50);
      std::thread::sleep(pause);
      speed.note_copied(50);
      assert!(speed.busy >= pause * 2, "{:?}", speed.busy);

      let busy = speed.busy;

      std::thread::sleep(pause);
      speed.note_running(false);
      assert_eq!((speed.busy, speed.bytes), (busy, 100));
   }

   #[test]
   fn a_few_bytes_tell_no_speed() {
      let speed = Speed { bytes: 100, busy: Duration::from_secs(2), since: None };

      assert_eq!(speed.get_seconds_per_byte(101), None);
      assert_eq!(speed.get_seconds_per_byte(100), Some(0.02));
   }

   #[test]
   fn work_with_a_rest_takes_half_of_the_time_or_as_long_as_it_must() {
      let time = |least: u64| {
         let started = Instant::now();

         work_and_rest(Duration::from_millis(least), || std::thread::sleep(Duration::from_millis(20)));
         started.elapsed()
      };

      assert!(time(0) >= Duration::from_millis(40));
      assert!(time(70) >= Duration::from_millis(70));
   }

   #[tokio::test]
   async fn a_background_write_writes_every_piece() {
      let root = make_root();
      let body: Vec<u8> = (0..BACKGROUND_WRITE_BYTES * 2 + 5).map(|i| (i % 251) as u8).collect();

      std::fs::create_dir_all(&root).unwrap();

      let file = Arc::new(File::create(root.join("copy")).unwrap());

      Arc::new(BackgroundWriter::default()).write(&file, &Bytes::from(body.clone()), 3, 0.0).await.unwrap();
      assert!(std::fs::read(root.join("copy")).unwrap()[3..] == body[..]);
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[test]
   fn a_group_of_background_writes_has_at_most_the_bytes_of_one_large_one() {
      let root = make_root();

      std::fs::create_dir_all(&root).unwrap();

      let file = Arc::new(File::create(root.join("copy")).unwrap());
      let part = BACKGROUND_WRITE_BYTES / 4;
      let (waiting, copies): (VecDeque<_>, Vec<_>) = [4, 1, 2, 1, 1, 5, 1, 1]
         .map(|parts| {
            let (written, is_written) = oneshot::channel();
            let bytes = Bytes::from(vec![0; parts * part]);

            (BackgroundWrite { file: file.clone(), bytes, offset: 0, least: Duration::ZERO, written }, is_written)
         })
         .into_iter()
         .unzip();
      let mut writes = BackgroundWrites { waiting, is_writing: false };
      let take =
         |writes: &mut BackgroundWrites| -> Vec<usize> { writes.take_group().iter().map(|write| write.bytes.len() / part).collect() };

      assert_eq!([take(&mut writes), take(&mut writes), take(&mut writes)], [vec![4], vec![1, 2, 1], vec![1]]);
      assert_eq!(take(&mut writes), [5], "a write that is too large goes alone, or no other would ever go");
      drop(copies);
      assert_eq!(take(&mut writes), [0; 0], "no copy waits for the others any more");
      std::fs::remove_dir_all(&root).unwrap();
   }

   /// How many pages of a file the page cache has.
   #[cfg(target_os = "linux")]
   fn count_cached_pages(path: &Path) -> usize {
      use std::os::fd::AsRawFd;

      let file = File::open(path).unwrap();
      let size = file.metadata().unwrap().len() as usize;

      // SAFETY: `pages` has a byte for each page of the map, and the map is only asked
      // about, not read, and goes before `file` does.
      unsafe {
         let mut pages = vec![0u8; size.div_ceil(libc::sysconf(libc::_SC_PAGESIZE) as usize)];
         let map = libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ, libc::MAP_SHARED, file.as_raw_fd(), 0);

         assert_ne!(map, libc::MAP_FAILED);
         assert_eq!(libc::mincore(map, size, pages.as_mut_ptr().cast()), 0);
         libc::munmap(map, size);
         pages.into_iter().filter(|page| page & 1 == 1).count()
      }
   }

   #[cfg(target_os = "linux")]
   #[tokio::test]
   async fn background_copies_leave_the_page_cache() {
      let root = make_root();
      let memory = MemoryBlobStore::new();
      let size = 3 * 1024 * 1024 + 5;
      let body = Bytes::from(vec![7u8; size]);
      let keys = ["indexes/chosen/s/1", "indexes/later/s/1"].map(str::to_string);

      for key in &keys {
         memory.put_if_absent(key, body.clone(), &crate::formats::crc64nvme::crc64nvme_base64(&body)).await.unwrap();
      }

      let options = ReplicaOptions { chunk_bytes: DEFAULT_CHUNK_BYTES, ..make_options(root.join("replica"), 100_000_000) };
      let store = ReplicaStore::new(Arc::new(memory), options).unwrap();

      store.copy_index(&[(keys[0].clone(), Some(size as u64))], CopyReason::Chosen, true);
      store.copy_index(&[(keys[1].clone(), Some(size as u64))], CopyReason::Background, true);
      wait_until_stopped(&store).await;

      let [chosen, later] = ["chosen", "later"].map(|index| store.shared.list_copies(index)[0].0.clone());
      let (kept, left) = (count_cached_pages(&chosen), count_cached_pages(&later));

      drop_pages(&File::open(&chosen).unwrap(), 0, 0);

      // Some file systems, such as the layers of a container, cannot flush a range, and
      // then no page can go.
      if count_cached_pages(&chosen) == 0 {
         assert!(kept > 0 && left == 0, "{kept} and {left} pages");
      }
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[test]
   fn ranges_that_wait_for_the_disk_count_against_the_limit() {
      // One thread for blocking work, which the test keeps busy, so that no write ends.
      let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).max_blocking_threads(1).enable_all().build().unwrap();

      runtime.block_on(async {
         let root = make_root();
         let keys: Vec<String> = (0..30).map(|i| format!("indexes/a/s/{i}")).collect();
         let names: Vec<&str> = keys.iter().map(String::as_str).collect();
         let memory = MemoryBlobStore::new();
         let body = Bytes::from(vec![7u8; 40]);

         for key in &keys {
            memory.put_if_absent(key, body.clone(), &crate::formats::crc64nvme::crc64nvme_base64(&body)).await.unwrap();
         }

         let inner = Arc::new(CountingBlobStore::new(Arc::new(memory)));
         let options = ReplicaOptions { streams: 2, chunk_bytes: 10, ..make_options(root.join("replica"), 10_000) };
         let store = ReplicaStore::new(inner.clone(), options).unwrap();
         let (release, blocked) = std::sync::mpsc::channel::<()>();

         tokio::task::spawn_blocking(move || blocked.recv());
         store.copy_index(&names.iter().map(|key| (key.to_string(), Some(40))).collect::<Vec<_>>(), CopyReason::Chosen, true);
         tokio::time::sleep(Duration::from_millis(200)).await;
         assert_eq!(inner.calls().len(), 2, "as many ranges in memory as there are streams");

         release.send(()).unwrap();
         wait_until_stopped(&store).await;
         assert!(store.has_all(names));
         std::fs::remove_dir_all(&root).unwrap();
      });
   }

   #[tokio::test]
   async fn a_copy_that_runs_when_its_index_is_dropped_leaves_nothing() {
      let root = make_root();
      let keys = ["indexes/a/s/1"];

      for is_wanted_again in [false, true] {
         let files = MemoryBlobStore::new();
         let body = Bytes::from(vec![7u8; BODY_BYTES as usize]);

         files.put_if_absent(keys[0], body.clone(), &crate::formats::crc64nvme::crc64nvme_base64(&body)).await.unwrap();

         let slow = Arc::new(SlowStore { inner: files, running: AtomicUsize::new(0), peak: AtomicUsize::new(0) });
         let options = ReplicaOptions { chunk_bytes: BODY_BYTES, ..make_options(root.join("replica"), 4 * BODY_BYTES) };
         let store = ReplicaStore::new(slow.clone(), options).unwrap();

         store.copy_index(&to_objects(&keys), CopyReason::Chosen, true);

         while slow.running.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
         }
         store.retain_index("a", &HashSet::new());

         if is_wanted_again {
            store.copy_index(&to_objects(&keys), CopyReason::Chosen, true);
         }
         wait_until_stopped(&store).await;

         let copies = usize::from(is_wanted_again);

         assert_eq!(store.get_stats().ready_objects, copies);
         assert_eq!(store.shared.lock().bytes, copies as u64 * BODY_BYTES);
         assert_eq!(std::fs::read_dir(&store.shared.options.directory).unwrap().count(), copies);
      }
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn a_range_past_the_end_of_an_object_fails_also_from_a_copy() {
      let root = make_root();
      let keys = ["indexes/a/s/1"];
      let (store, _, _, _) = make_shared(&root, &keys, 4).await;

      store.copy_index(&to_objects(&keys), CopyReason::Chosen, true);
      wait_until_stopped(&store).await;
      assert_eq!(store.get(keys[0], Some(ByteRange { offset: 40, length: 10 })).await.unwrap().len(), 10);
      assert!(store.get(keys[0], Some(ByteRange { offset: 40, length: 11 })).await.is_err());
      assert!(store.get(keys[0], Some(ByteRange { offset: 60, length: 1 })).await.is_err());
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn the_room_of_an_index_leaves_out_what_others_have_pinned() {
      let root = make_root();
      let keys = ["indexes/a/s/1", "indexes/b/s/1"];
      let (store, _, _, _) = make_shared(&root, &keys, 4).await;

      store.copy_index(&to_objects(&keys[..1]), CopyReason::Chosen, true);
      store.copy_index(&to_objects(&keys[1..]), CopyReason::Queried, false);
      assert_eq!(store.get_room("b"), 3 * BODY_BYTES, "a copy that waits has its room");
      wait_until_stopped(&store).await;
      assert_eq!(["a", "b", "c"].map(|index| store.get_room(index) / BODY_BYTES), [4, 3, 3]);

      store.copy_index(&to_objects(&keys[..1]), CopyReason::Chosen, false);
      assert_eq!(store.get_room("b"), 4 * BODY_BYTES);
      store.copy_index(&to_objects(&keys[..1]), CopyReason::Chosen, true);
      store.retain_index("a", &HashSet::new());
      assert_eq!(store.get_room("b"), 4 * BODY_BYTES);
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn preloads_the_most_wanted_copies_that_fit() {
      let root = make_root();
      let keys = ["indexes/a/s/1", "indexes/a/s/2", "indexes/b/s/1", "indexes/b/s/2"];
      let (store, _, _, _) = make_shared(&root, &keys, 4).await;

      store.copy_index(&to_objects(&keys), CopyReason::Chosen, true);
      wait_until_stopped(&store).await;

      for (indexes, room, read) in
         [(vec!["a", "b"], 10, 4), (vec!["b", "a"], 3, 3), (vec!["a"], 10, 2), (vec!["none"], 10, 0), (vec!["a"], 0, 0)]
      {
         let indexes: Vec<String> = indexes.into_iter().map(str::to_string).collect();

         assert_eq!(store.preload(&indexes, room * BODY_BYTES).await, read * BODY_BYTES, "{indexes:?} in {room}");
      }
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn retaining_an_index_drops_its_other_copies_and_frees_their_disk() {
      let root = make_root();
      let keys = ["indexes/a/old/1", "indexes/a/both/1", "indexes/a/new/1", "indexes/ab/s/1"];
      let (store, _, _, _) = make_shared(&root, &keys, 3).await;

      store.copy_index(&to_objects(&keys[..2]), CopyReason::Chosen, true);
      store.copy_index(&to_objects(&keys[3..]), CopyReason::Chosen, true);
      wait_until_stopped(&store).await;

      // The new copy fits only when the old one's file is gone.
      store.retain_index("a", &HashSet::from([keys[1], keys[2]]));
      store.copy_index(&to_objects(&keys[1..3]), CopyReason::NewEpoch, true);
      wait_until_stopped(&store).await;
      assert_eq!(keys.map(|key| store.count_missing([key])), [1, 0, 0, 0]);
      assert_eq!(store.get_stats().ready_bytes, 3 * BODY_BYTES);

      // Queued copies are forgotten too, and the whole index can go.
      store.copy_index(&to_objects(&keys[..1]), CopyReason::Chosen, true);
      store.retain_index("a", &HashSet::new());
      wait_until_stopped(&store).await;
      assert_eq!(keys.map(|key| store.count_missing([key])), [1, 1, 1, 0]);
      assert_eq!(keys.map(|key| store.is_local(key)), [false, false, false, true]);
      assert_eq!(store.get_stats().ready_bytes, BODY_BYTES);
      assert!(store.take_evicted().is_empty(), "the host removed them, not the need for room");
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn copies_seeded_objects_first_and_keeps_pinned_copies() {
      let root = make_root();
      let inner = Arc::new(FsBlobStore::with_sync(root.join("store"), false));
      let body = Bytes::from(vec![7u8; 50]);
      let crc = crate::formats::crc64nvme::crc64nvme_base64(&body);

      for key in ["indexes/warm/s/post/0000.bin", "indexes/other/s/binary.bin"] {
         inner.put_if_absent(key, body.clone(), &crc).await.unwrap();
      }

      let store = ReplicaStore::new(inner, make_options(root.join("replica"), 60)).unwrap();

      // Seeded objects copy whatever their suffix, before any read asks for them.
      store.seed([("indexes/warm/s/post/0000.bin".to_string(), Some(50))]);
      wait_until_idle(&store).await;
      assert!(store.shared.get_ready("indexes/warm/s/post/0000.bin").is_some());

      // Another index's copy cannot displace a pinned one.
      store.get("indexes/other/s/binary.bin", None).await.unwrap();
      wait_until_idle(&store).await;
      assert!(store.shared.get_ready("indexes/warm/s/post/0000.bin").is_some());
      assert!(store.shared.get_ready("indexes/other/s/binary.bin").is_none());
      std::fs::remove_dir_all(&root).unwrap();
   }

   #[tokio::test]
   async fn reseeding_an_index_drops_the_copies_it_no_longer_names() {
      let root = make_root();
      let inner = Arc::new(FsBlobStore::with_sync(root.join("store"), false));
      let body = Bytes::from(vec![7u8; 50]);
      let crc = crate::formats::crc64nvme::crc64nvme_base64(&body);
      let old = "indexes/warm/old/post/0000.bin".to_string();
      let new = "indexes/warm/new/post/0000.bin".to_string();
      let other = "indexes/other/s/post/0000.bin".to_string();

      for key in [&old, &new, &other] {
         inner.put_if_absent(key, body.clone(), &crc).await.unwrap();
      }

      // Room for two copies: the new one fits only once the old one is gone.
      let store = ReplicaStore::new(inner, make_options(root.join("replica"), 110)).unwrap();

      store.seed([(old.clone(), Some(50)), (other.clone(), Some(50))]);
      wait_until_idle(&store).await;
      store.reseed(&["warm".to_string()], [(new.clone(), Some(50))]);
      wait_until_idle(&store).await;

      assert!(store.shared.get_ready(&old).is_none());
      assert!(store.shared.get_ready(&new).is_some());
      assert!(store.shared.get_ready(&other).is_some());
      assert_eq!(store.get_stats().ready_bytes, 100);

      // A read of the removed copy comes from the store.
      assert_eq!(store.get(&old, None).await.unwrap(), body);
      std::fs::remove_dir_all(&root).unwrap();
   }
}
