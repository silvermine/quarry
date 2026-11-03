//! Writes an epoch's shared dictionary: the segments' own dictionaries merged into one,
//! so a query finds a term in every segment with one lookup (docs/formats/lexical.md).
//! Each dictionary is named by a fresh KSUID, `shared/{ksuid}/`, so a retried or
//! competing build never collides with another's objects.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use indexmap::IndexMap;
use tokio::task::JoinHandle;

use crate::build::log::get_index_prefix;
use crate::errors::{QuarryError, Result};
use crate::formats::lexical::dictionary::{
   encode_dictionary_index, parse_dictionary_index, DictionaryBlock, DictionaryBlockRange, DictionaryEntry,
};
use crate::formats::lexical::shared_dictionary::{encode_shared_dictionary_block, get_shared_term_size, SharedTerm};
use crate::formats::segment_meta::parse_segment_meta;
use crate::ids::ksuid::Ksuid;
use crate::manifest::manifest::SharedDictionaryRef;
use crate::manifest::segment_entry::SegmentEntry;
use crate::query::segment_reader::TieredStore;
use crate::storage::blob_store::{BlobStore, ByteRange};

/// About how many bytes the builder puts in one shared dictionary block.
pub const TARGET_BLOCK_BYTES: usize = 65536;

/// The block index records offsets as u32.
const MAX_BLOCKS_BYTES: usize = 0xFFFF_FFFF;

/// A cursor reads at most this many bytes of consecutive dictionary blocks at once.
const CURSOR_RUN_BYTES: u64 = 8 * 1024 * 1024;

/// Yields one segment's dictionary entries, a block at a time, in ascending term-key
/// order; `None` once the segment has no entries left.
#[async_trait]
pub trait TermCursor: Send {
   async fn next_block(&mut self) -> Result<Option<Vec<DictionaryEntry>>>;
}

/// The merged dictionary: its block index (`BSDX`) and blocks (`BSSD`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedDictionaryOutput {
   pub index: Vec<u8>,
   pub blocks: Vec<u8>,
}

struct Cursor {
   source: Box<dyn TermCursor>,
   entries: Vec<DictionaryEntry>,
   index: usize,
}

impl Cursor {
   /// Load the cursor's next block; false when the segment has no entries left.
   async fn refill(&mut self) -> Result<bool> {
      self.entries = self.source.next_block().await?.unwrap_or_default();
      self.index = 0;
      Ok(!self.entries.is_empty())
   }

   fn key(&self) -> u64 {
      self.entries[self.index].term_key
   }
}

/// Merge the dictionaries of an epoch's segments into one shared dictionary. Each cursor
/// yields one segment's entries in ascending term-key order; every segment uses the same
/// term-key salt, so equal keys name the same term. `dictionaries` are in the order the
/// output numbers the segments.
pub async fn write_shared_dictionary(dictionaries: Vec<Box<dyn TermCursor>>, target_block_bytes: usize) -> Result<SharedDictionaryOutput> {
   if dictionaries.len() > usize::from(u16::MAX) + 1 {
      return Err(QuarryError::InvalidRequest("a shared dictionary covers at most 65,536 segments".to_string()));
   }

   let mut cursors: Vec<Cursor> = dictionaries.into_iter().map(|source| Cursor { source, entries: Vec::new(), index: 0 }).collect();

   // A min-heap by current term key, then segment, so equal keys come out in segment
   // order, which the block format requires.
   let mut heap: BinaryHeap<Reverse<(u64, usize)>> = BinaryHeap::with_capacity(cursors.len());
   let mut blocks: Vec<u8> = Vec::new();
   let mut ranges: Vec<DictionaryBlockRange> = Vec::new();
   let mut pending: Vec<SharedTerm> = Vec::new();
   let mut pending_bytes = 0usize;
   let mut holders: Vec<usize> = Vec::new();

   for (segment, cursor) in cursors.iter_mut().enumerate() {
      if cursor.refill().await? {
         heap.push(Reverse((cursor.key(), segment)));
      }
   }

   let mut flush = |pending: &mut Vec<SharedTerm>, blocks: &mut Vec<u8>| -> Result<()> {
      let bytes = encode_shared_dictionary_block(pending)?;

      if blocks.len() + bytes.len() > MAX_BLOCKS_BYTES {
         return Err(QuarryError::InvalidRequest("the shared dictionary passes 4 GiB of blocks".to_string()));
      }

      ranges.push(DictionaryBlockRange {
         first: pending[0].term_key,
         last: pending[pending.len() - 1].term_key,
         offset: blocks.len() as u32,
         length: bytes.len() as u32,
      });
      blocks.extend_from_slice(&bytes);
      pending.clear();
      Ok(())
   };

   while let Some(&Reverse((key, _))) = heap.peek() {
      holders.clear();

      while let Some(&Reverse((next, segment))) = heap.peek() {
         if next != key {
            break;
         }

         heap.pop();
         holders.push(segment);
      }

      let term = SharedTerm {
         term_key: key,
         segments: holders.iter().map(|&segment| (segment as u16, cursors[segment].entries[cursors[segment].index])).collect(),
      };
      let size = get_shared_term_size(&term);

      if pending_bytes > 0 && pending_bytes + size > target_block_bytes {
         flush(&mut pending, &mut blocks)?;
         pending_bytes = 0;
      }

      pending.push(term);
      pending_bytes += size;

      for &segment in &holders {
         let cursor = &mut cursors[segment];

         cursor.index += 1;

         if cursor.index < cursor.entries.len() || cursor.refill().await? {
            heap.push(Reverse((cursor.key(), segment)));
         }
      }
   }

   if !pending.is_empty() {
      flush(&mut pending, &mut blocks)?;
   }

   Ok(SharedDictionaryOutput { index: encode_dictionary_index(&ranges), blocks })
}

/// Consecutive dictionary blocks read by one request.
struct BlockRun {
   start: u64,
   length: u64,
   ranges: Vec<DictionaryBlockRange>,
}

/// Group a dictionary's blocks into runs of at most `CURSOR_RUN_BYTES`, at least one
/// block each.
fn group_block_runs(ranges: &[DictionaryBlockRange]) -> Vec<BlockRun> {
   let mut runs: Vec<BlockRun> = Vec::new();

   for range in ranges {
      let end = u64::from(range.offset) + u64::from(range.length);

      match runs.last_mut() {
         Some(last) if end - last.start <= CURSOR_RUN_BYTES => {
            last.ranges.push(*range);
            last.length = end - last.start;
         }
         _ => runs.push(BlockRun { start: u64::from(range.offset), length: u64::from(range.length), ranges: vec![*range] }),
      }
   }

   runs
}

/// Where a segment's dictionary blocks come from: the epoch's unwritten files, or else
/// storage.
#[derive(Clone)]
enum BlockSource {
   Pending(Bytes),
   Stored { store: Arc<TieredStore>, key: String },
}

impl BlockSource {
   fn fetch(&self, run: &BlockRun) -> JoinHandle<Result<Bytes>> {
      let range = ByteRange { offset: run.start, length: run.length };

      match self {
         BlockSource::Pending(bytes) => {
            let slice = slice_range(bytes, range);

            tokio::spawn(async move { slice })
         }
         BlockSource::Stored { store, key } => {
            let (store, key) = (store.clone(), key.clone());

            // Started ahead of need, so the next run's read overlaps this run's merge.
            tokio::spawn(async move { store.get(&key, Some(range)).await })
         }
      }
   }
}

fn slice_range(bytes: &Bytes, range: ByteRange) -> Result<Bytes> {
   let start = range.offset as usize;
   let end = start + range.length as usize;

   if end > bytes.len() {
      return Err(QuarryError::CorruptData("dictionary block range runs past its file".to_string()));
   }

   Ok(bytes.slice(start..end))
}

async fn join(handle: JoinHandle<Result<Bytes>>) -> Result<Bytes> {
   handle.await.map_err(QuarryError::other)?
}

/// Reads one segment's dictionary blocks in runs, reading the next run while the merge
/// works through the current one.
struct SegmentTermCursor {
   source: BlockSource,
   runs: Vec<BlockRun>,
   run_index: usize,
   block_index: usize,
   current: Option<Bytes>,
   next: Option<JoinHandle<Result<Bytes>>>,
}

#[async_trait]
impl TermCursor for SegmentTermCursor {
   async fn next_block(&mut self) -> Result<Option<Vec<DictionaryEntry>>> {
      if self.run_index >= self.runs.len() {
         return Ok(None);
      }

      if self.block_index == 0 {
         let handle = match self.next.take() {
            Some(handle) => handle,
            None => self.source.fetch(&self.runs[self.run_index]),
         };

         self.next = self.runs.get(self.run_index + 1).map(|run| self.source.fetch(run));
         self.current = Some(join(handle).await?);
      }

      let run = &self.runs[self.run_index];
      let range = run.ranges[self.block_index];
      let bytes = self.current.as_ref().expect("a run's bytes are read before its blocks");
      let start = (u64::from(range.offset) - run.start) as usize;
      let block = DictionaryBlock::new(slice_range(bytes, ByteRange { offset: start as u64, length: u64::from(range.length) })?)?;
      let run_blocks = run.ranges.len();

      self.block_index += 1;

      if self.block_index >= run_blocks {
         self.run_index += 1;
         self.block_index = 0;
         self.current = None;
      }

      (0..block.entry_count()).map(|index| block.entry_at(index)).collect::<Result<Vec<_>>>().map(Some)
   }
}

impl Drop for SegmentTermCursor {
   fn drop(&mut self) {
      if let Some(handle) = self.next.take() {
         handle.abort();
      }
   }
}

/// Reads a segment's objects from the epoch's unwritten files, or else from storage.
struct SegmentFiles<'a> {
   store: Arc<TieredStore>,
   pending: &'a IndexMap<String, Bytes>,

   /// The segment's folder, relative to the index.
   folder: String,

   /// The segment's folder as a storage key.
   prefix: String,
}

impl SegmentFiles<'_> {
   fn get_pending(&self, relative_key: &str) -> Option<Bytes> {
      self.pending.get(&format!("{}{}", self.folder, relative_key)).cloned()
   }

   async fn get(&self, relative_key: &str) -> Result<Bytes> {
      match self.get_pending(relative_key) {
         Some(bytes) => Ok(bytes),
         None => self.store.get(&format!("{}{}", self.prefix, relative_key), None).await,
      }
   }

   /// Read a whole segment object, from the segment's metadata bundle when it is one of
   /// the bundled sections.
   async fn read_object(&self, entry: &SegmentEntry, relative_key: &str) -> Result<Bytes> {
      let Some(meta) = entry.meta.as_deref().filter(|_| !entry.objects.contains_key(relative_key)) else {
         return self.get(relative_key).await;
      };
      let sections = parse_segment_meta(&self.get(meta).await?)?;

      sections.get(relative_key).cloned().ok_or_else(|| QuarryError::CorruptData(format!("segment metadata has no section {relative_key}")))
   }

   async fn open_term_cursor(&self, entry: &SegmentEntry) -> Result<SegmentTermCursor> {
      let ranges = parse_dictionary_index(&self.read_object(entry, &entry.dict.index).await?)?;
      let source = match self.get_pending(&entry.dict.blocks) {
         Some(bytes) => BlockSource::Pending(bytes),
         None => BlockSource::Stored { store: self.store.clone(), key: format!("{}{}", self.prefix, entry.dict.blocks) },
      };

      Ok(SegmentTermCursor { source, runs: group_block_runs(&ranges), run_index: 0, block_index: 0, current: None, next: None })
   }
}

/// The manifest's reference to a shared dictionary, and its files keyed relative to the
/// index.
#[derive(Debug, Clone)]
pub struct SharedDictionaryFiles {
   pub reference: SharedDictionaryRef,
   pub files: IndexMap<String, Bytes>,
}

/// Get a shared dictionary's folder, relative to the index, ending in `/`.
pub fn get_shared_dictionary_folder(dictionary_id: &Ksuid) -> String {
   format!("shared/{}/", dictionary_id.as_str())
}

/// Write the shared dictionary for an epoch's segments from the segments' own
/// dictionaries, read from the epoch's unwritten files (`pending`, keyed relative to the
/// index) or else from the serving and durable tiers. `dictionary_id` is the fresh KSUID
/// that names the dictionary's folder.
pub async fn build_shared_dictionary(
   serving: Arc<dyn BlobStore>,
   durable: Arc<dyn BlobStore>,
   pending: &IndexMap<String, Bytes>,
   index_id: &str,
   dictionary_id: &Ksuid,
   segments: &[SegmentEntry],
) -> Result<SharedDictionaryFiles> {
   let store = Arc::new(TieredStore::new(serving, durable));
   let index_prefix = get_index_prefix(index_id);
   let mut cursors: Vec<Box<dyn TermCursor>> = Vec::with_capacity(segments.len());

   for entry in segments {
      let folder = format!("segments/{}/", entry.id);
      let files = SegmentFiles { store: store.clone(), pending, prefix: format!("{index_prefix}{folder}"), folder };

      cursors.push(Box::new(files.open_term_cursor(entry).await?));
   }

   let output = write_shared_dictionary(cursors, TARGET_BLOCK_BYTES).await?;
   let folder = get_shared_dictionary_folder(dictionary_id);
   let reference = SharedDictionaryRef {
      index: format!("{folder}dict-index.bin"),
      blocks: format!("{folder}dict-blocks.bin"),
      segments: segments.iter().map(|entry| entry.id.clone()).collect(),
   };
   let files =
      IndexMap::from([(reference.index.clone(), Bytes::from(output.index)), (reference.blocks.clone(), Bytes::from(output.blocks))]);

   Ok(SharedDictionaryFiles { reference, files })
}

#[cfg(test)]
mod tests {
   use super::*;

   struct ListCursor(Vec<Vec<DictionaryEntry>>);

   #[async_trait]
   impl TermCursor for ListCursor {
      async fn next_block(&mut self) -> Result<Option<Vec<DictionaryEntry>>> {
         Ok(if self.0.is_empty() { None } else { Some(self.0.remove(0)) })
      }
   }

   fn entry(term_key: u64, document_frequency: u32) -> DictionaryEntry {
      DictionaryEntry {
         term_key,
         document_frequency,
         max_impact: 1,
         is_blocked: false,
         has_positions: false,
         posting_file: 0,
         posting_offset: 16,
         posting_length: 4,
         position_file: 0xffff,
         position_offset: 0,
         position_length: 0,
         head_length: 0,
      }
   }

   #[tokio::test]
   async fn merges_equal_keys_in_segment_order_and_cuts_blocks() {
      let first = ListCursor(vec![vec![entry(1, 1), entry(5, 1)], vec![entry(9, 1)]]);
      let second = ListCursor(vec![vec![entry(5, 2), entry(7, 2)]]);
      let output = write_shared_dictionary(vec![Box::new(first), Box::new(second)], 50).await.unwrap();
      let ranges = parse_dictionary_index(&output.index).unwrap();

      assert_eq!(ranges.iter().map(|range| (range.first, range.last)).collect::<Vec<_>>(), vec![(1, 1), (5, 5), (7, 7), (9, 9)]);
   }

   #[test]
   fn groups_runs_by_size() {
      let range = |offset: u32, length: u32| DictionaryBlockRange { first: 0, last: 0, offset, length };
      let big = (CURSOR_RUN_BYTES / 2) as u32;
      let runs = group_block_runs(&[range(0, big), range(big, big), range(2 * big, 10)]);

      assert_eq!(runs.iter().map(|run| run.ranges.len()).collect::<Vec<_>>(), vec![2, 1]);
   }
}
