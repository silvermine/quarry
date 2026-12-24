//! Reads one segment's objects for queries through the tiered store and the shared
//! cache, decoding and caching each object once.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use futures::future::try_join_all;
use futures::{StreamExt, TryStreamExt};

use crate::build::log::get_segment_prefix;
use crate::cache::lru_cache::LruCache;
use crate::errors::{QuarryError, Result};
use crate::formats::document_store::{
   decode_chunk_map, decode_group_offsets, decode_raw_row_group, decode_row_group, DocumentRow, IDMap, RawRowGroup,
};
use crate::formats::fast_values::{FastValueColumn, FastValueKind};
use crate::formats::header::HEADER_SIZE;
use crate::formats::lexical::alternatives::AlternativeGroup;
use crate::formats::lexical::dictionary::{
   find_block_range, parse_dictionary_index, DictionaryBlock, DictionaryBlockRange, DictionaryEntry,
};
use crate::formats::lexical::positions::decode_position_group;
use crate::formats::lexical::postings::{
   decode_block_arrays, decode_posting_arrays, get_block_range, parse_blocked_list_head, slice_block, BlockedListHead, PostingArrays,
   WHOLE_READ_LIMIT_BYTES,
};
use crate::formats::permissions::{AttributeSpec, BitmapRange, PermissionIndex};
use crate::formats::roaring::{decode_roaring, TombstoneSet};
use crate::formats::segment_meta::parse_segment_meta;
use crate::formats::spans::SpanGroup;
use crate::formats::vectors::{parse_chunk_rows, parse_partition_directory, parse_row_map, PartitionDirectory, RowOwner};
use crate::manifest::segment_entry::{AlternativesRef, SegmentEntry, SpansRef, VectorFieldRecord};
use crate::metrics::read_context::record_read;
use crate::metrics::read_trace::{is_tracing, run_traced_read, trace_read};
use crate::query::shared_dictionary::SharedDictionary;
use crate::storage::blob_store::{BlobStore, ByteRange};

/// Anything the reader decoded and cached; each reader method downcasts to the type it
/// stored under its key.
pub type CachedObject = Arc<dyn Any + Send + Sync>;

/// Merge bitmap reads separated by at most this many bytes.
const BITMAP_GAP_BYTES: u64 = 16384;

/// Bytes an array costs beyond its elements, as a rough figure.
const ARRAY_OVERHEAD_BYTES: u64 = 32;

/// Get what decoded postings occupy, so the cache budget counts memory, not stored bytes.
fn get_postings_size(postings: &PostingArrays) -> u64 {
   postings.byte_length() as u64
}

/// Get what decoded positions occupy, counted as an 8-byte number per position plus array
/// overhead, so the cache budget fills the same way in every engine.
fn get_positions_size(groups: &[Vec<u32>]) -> u64 {
   groups.iter().fold(ARRAY_OVERHEAD_BYTES, |sum, positions| sum + ARRAY_OVERHEAD_BYTES + (8 * positions.len() as u64))
}

/// Recover a cached object as the type its key always holds.
fn downcast<T: Any + Send + Sync>(object: CachedObject) -> Result<Arc<T>> {
   object.downcast::<T>().map_err(|_| QuarryError::Other("a cached object has an unexpected type".to_string()))
}

/// Get a cached object of a known type, if it is cached.
fn get_cached<T: Any + Send + Sync>(cache: &LruCache<CachedObject>, key: &str) -> Option<Arc<T>> {
   cache.get(key).and_then(|object| object.downcast::<T>().ok())
}

/// The cache key of a parsed span group.
fn get_span_group_key(object_key: &str, index: u32) -> String {
   get_unit_group_key(object_key, index, "spans")
}

/// The cache key of a parsed group of a store of unit groups, by the kind of its store.
fn get_unit_group_key(object_key: &str, index: u32, kind: &str) -> String {
   format!("{object_key}#{index}:{kind}")
}

/// The indexes of the groups of a store of unit groups that hold the units of some ranges,
/// each a start and an end before which it stops, ascending and distinct.
fn list_group_indexes(store: &SpansRef, ranges: &[(u32, u32)]) -> Vec<u32> {
   let mut indexes: Vec<u32> = ranges
      .iter()
      .filter(|(start, end)| start < end)
      .flat_map(|&(start, end)| (start / store.units_per_group)..=((end - 1) / store.units_per_group))
      .collect();

   indexes.sort_unstable();
   indexes.dedup();
   indexes
}

/// Load and cache an object once, however many callers ask concurrently.
async fn get_or_load<T, F, Fut>(cache: &LruCache<CachedObject>, key: &str, load: F) -> Result<Arc<T>>
where
   T: Any + Send + Sync,
   F: FnOnce() -> Fut,
   Fut: Future<Output = Result<(T, u64)>>,
{
   let object = cache
      .get_or_load(key, || async move {
         let (value, size) = load().await?;

         Ok((Arc::new(value) as CachedObject, size))
      })
      .await?;

   downcast(object)
}

fn to_range(offset: u64, length: u64) -> Option<ByteRange> {
   Some(ByteRange { offset, length })
}

/// Where a query reads blocks: the serving tier, falling back to the durable tier when
/// the serving tier fails or lacks an object (docs/query.md).
pub struct TieredStore {
   serving: Arc<dyn BlobStore>,

   /// `None` when the serving tier is the durable tier too: a read that failed there would
   /// only fail again.
   durable: Option<Arc<dyn BlobStore>>,
}

impl TieredStore {
   pub fn new(serving: Arc<dyn BlobStore>, durable: Arc<dyn BlobStore>) -> TieredStore {
      TieredStore { serving, durable: Some(durable) }
   }

   pub fn with_one_tier(store: Arc<dyn BlobStore>) -> TieredStore {
      TieredStore { serving: store, durable: None }
   }

   pub async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      if !is_tracing() {
         return self.get_untraced(key, range).await;
      }

      let started = Instant::now();
      let (result, is_local) = run_traced_read(self.get_untraced(key, range)).await;
      let bytes = result.as_ref().map_or(0, |bytes| bytes.len() as u64);

      trace_read(key, range, bytes, started.elapsed().as_micros() as u64, is_local);
      result
   }

   pub fn is_local(&self, key: &str) -> bool {
      self.serving.is_local(key)
   }

   async fn get_untraced(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      let bytes = match self.serving.get(key, range).await {
         Ok(bytes) => bytes,
         Err(err @ QuarryError::CorruptData(_)) => return Err(err),
         Err(err) => {
            let durable = self.durable.as_ref().ok_or(err)?;

            record_read(0);
            durable.get(key, range).await?
         }
      };

      record_read(bytes.len() as u64);
      Ok(bytes)
   }
}

/// A row range of a matrix-shaped file, for `read_matrix_ranges`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowRange {
   pub start: usize,
   pub count: usize,
}

/// Reads one segment's objects for queries, caching everything it decodes. Segments are
/// immutable, so cached objects never go stale.
pub struct SegmentReader {
   pub entry: Arc<SegmentEntry>,
   store: Arc<TieredStore>,
   prefix: String,
   cache: Arc<LruCache<CachedObject>>,
   shared: Option<Arc<SharedDictionary>>,
}

impl SegmentReader {
   /// `shared` is the epoch's shared dictionary, which replaces the segment's own
   /// dictionary when it covers the segment.
   pub fn new(
      store: Arc<TieredStore>,
      index_id: &str,
      entry: Arc<SegmentEntry>,
      cache: Arc<LruCache<CachedObject>>,
      shared: Option<Arc<SharedDictionary>>,
   ) -> SegmentReader {
      let prefix = get_segment_prefix(index_id, &entry.id);
      let shared = shared.filter(|dictionary| dictionary.is_covering(&entry.id));

      SegmentReader { entry, store, prefix, cache, shared }
   }

   pub fn get_object_key(&self, relative_key: &str) -> String {
      let mut key = String::with_capacity(self.prefix.len() + relative_key.len());

      key.push_str(&self.prefix);
      key.push_str(relative_key);
      key
   }

   fn get_posting_key(&self, entry: &DictionaryEntry) -> String {
      self.get_object_key(&self.entry.postings[entry.posting_file as usize])
   }

   fn get_position_key(&self, entry: &DictionaryEntry) -> String {
      self.get_object_key(&self.entry.positions[entry.position_file as usize])
   }

   /// Find a term's dictionary entry, or `None` when the segment does not contain it.
   pub async fn find_term(&self, term_key: u64) -> Result<Option<DictionaryEntry>> {
      if let Some(shared) = &self.shared {
         return Ok(shared.find_term(term_key).await?.get(&self.entry.id).cloned());
      }

      let ranges = self.get_block_ranges().await?;

      match find_block_range(&ranges, term_key) {
         Some(range) => self.find_in_block(range, term_key).await,
         None => Ok(None),
      }
   }

   /// Add each key's document frequency in this segment to `sums` (same length as
   /// `sorted_keys`, which must be in ascending order). Every dictionary block the keys
   /// fall in is read once, directly rather than through the cache, a few at a time: for
   /// a large batch of keys that is one read per block instead of a lookup per key, and it
   /// leaves the cache to queries.
   pub async fn add_document_frequencies(&self, sorted_keys: &[u64], sums: &mut [u64]) -> Result<()> {
      const BLOCK_READS: usize = 8;

      let ranges = self.get_block_ranges().await?;
      let key = self.get_object_key(&self.entry.dict.blocks);
      let key = &key;
      let work: Vec<(usize, usize, DictionaryBlockRange)> = ranges
         .iter()
         .filter_map(|range| {
            let low = sorted_keys.partition_point(|&term| term < range.first);
            let high = sorted_keys.partition_point(|&term| term <= range.last);

            (low < high).then_some((low, high, *range))
         })
         .collect();

      let found: Vec<(usize, Vec<u64>)> = futures::stream::iter(work)
         .map(|(low, high, range)| async move {
            let bytes = self.store.get(key, to_range(range.offset as u64, range.length as u64)).await?;
            let block = DictionaryBlock::new(bytes)?;
            let frequencies =
               sorted_keys[low..high].iter().map(|&term| block.find(term).map_or(0, |entry| u64::from(entry.document_frequency))).collect();

            Ok::<_, QuarryError>((low, frequencies))
         })
         .buffer_unordered(BLOCK_READS)
         .try_collect()
         .await?;

      for (low, frequencies) in found {
         for (offset, frequency) in frequencies.into_iter().enumerate() {
            sums[low + offset] += frequency;
         }
      }

      Ok(())
   }

   pub fn is_whole_read(&self, entry: &DictionaryEntry) -> bool {
      !entry.is_blocked || (entry.posting_length as u64) <= (WHOLE_READ_LIMIT_BYTES as u64)
   }

   /// Read a whole posting list.
   pub async fn read_posting_list(&self, entry: &DictionaryEntry) -> Result<Arc<PostingArrays>> {
      let file = self.get_posting_key(entry);
      let cache_key = format!("{}#{}", file, entry.posting_offset);

      get_or_load(&self.cache, &cache_key, || async {
         let bytes = self.store.get(&file, to_range(entry.posting_offset as u64, entry.posting_length as u64)).await?;

         let value = decode_posting_arrays(&bytes, entry.is_blocked)?;
         let size = get_postings_size(&value);

         Ok((value, size))
      })
      .await
   }

   /// Get a whole posting list only if it is already cached.
   pub fn get_cached_posting_list(&self, entry: &DictionaryEntry) -> Option<Arc<PostingArrays>> {
      get_cached(&self.cache, &format!("{}#{}", self.get_posting_key(entry), entry.posting_offset))
   }

   pub async fn read_list_head(&self, entry: &DictionaryEntry) -> Result<Arc<BlockedListHead>> {
      let file = self.get_posting_key(entry);
      let cache_key = format!("{}#{}:head", file, entry.posting_offset);

      get_or_load(&self.cache, &cache_key, || async {
         let bytes = self.store.get(&file, to_range(entry.posting_offset as u64, entry.head_length as u64)).await?;

         Ok((parse_blocked_list_head(&bytes)?, bytes.len() as u64))
      })
      .await
   }

   pub async fn read_block(&self, entry: &DictionaryEntry, head: &BlockedListHead, block_index: usize) -> Result<Arc<PostingArrays>> {
      if let Some(whole) = self.get_cached_posting_list(entry) {
         return Ok(Arc::new(slice_block(&whole, block_index)));
      }

      let file = self.get_posting_key(entry);
      let range = get_block_range(head, block_index, entry.posting_length as usize);
      let cache_key = format!("{}#{}:{}", file, entry.posting_offset, block_index);

      get_or_load(&self.cache, &cache_key, || async {
         let bytes = self.store.get(&file, to_range(entry.posting_offset as u64 + range.offset as u64, range.length as u64)).await?;

         let value = decode_block_arrays(head, block_index, &bytes)?;
         let size = get_postings_size(&value);

         Ok((value, size))
      })
      .await
   }

   /// Read several blocks of one blocked list, merging blocks that are adjacent or close
   /// into single ranged reads (docs/ranking.md#rounds-1-and-2).
   ///
   /// `blocks` are ascending; blocks separated by at most `max_gap_bytes` share a read.
   /// Returns each block's postings, by block index.
   pub async fn read_blocks(
      &self,
      entry: &DictionaryEntry,
      head: &BlockedListHead,
      blocks: &[usize],
      max_gap_bytes: u64,
   ) -> Result<HashMap<usize, Arc<PostingArrays>>> {
      let file = self.get_posting_key(entry);
      let mut result = HashMap::with_capacity(blocks.len());
      let mut runs: Vec<Vec<usize>> = Vec::new();

      if let Some(whole) = self.get_cached_posting_list(entry) {
         for &block in blocks {
            result.insert(block, Arc::new(slice_block(&whole, block)));
         }
         return Ok(result);
      }

      for &block in blocks {
         if let Some(cached) = get_cached::<PostingArrays>(&self.cache, &format!("{}#{}:{}", file, entry.posting_offset, block)) {
            result.insert(block, cached);
            continue;
         }

         let range = get_block_range(head, block, entry.posting_length as usize);

         let joins = runs.last().is_some_and(|last| {
            let previous = get_block_range(head, last[last.len() - 1], entry.posting_length as usize);

            (range.offset as i64) - ((previous.offset as i64) + (previous.length as i64)) <= max_gap_bytes as i64
         });

         match runs.last_mut() {
            Some(last) if joins => last.push(block),
            _ => runs.push(vec![block]),
         }
      }

      let decoded = try_join_all(runs.iter().map(|run| {
         let file = &file;

         async move {
            let first = get_block_range(head, run[0], entry.posting_length as usize);
            let last_range = get_block_range(head, run[run.len() - 1], entry.posting_length as usize);
            let length = ((last_range.offset as u64) + (last_range.length as u64)) - (first.offset as u64);
            let bytes = self.store.get(file, to_range(entry.posting_offset as u64 + first.offset as u64, length)).await?;

            let mut postings = Vec::with_capacity(run.len());

            for &block in run {
               let range = get_block_range(head, block, entry.posting_length as usize);
               let start = range.offset - first.offset;
               let value = decode_block_arrays(head, block, &bytes.slice(start..start + range.length))?;
               let size = get_postings_size(&value);
               let value = Arc::new(value);

               self.cache.set(&format!("{}#{}:{}", file, entry.posting_offset, block), value.clone() as CachedObject, size);
               postings.push((block, value));
            }

            Ok::<_, QuarryError>(postings)
         }
      }))
      .await?;

      result.extend(decoded.into_iter().flatten());
      Ok(result)
   }

   /// Read the positions of one posting group: the whole region for an unblocked list,
   /// or one block's group for a blocked list. `group_end` is the next group's offset,
   /// or the region length. Returns each posting's positions, in posting order.
   pub async fn read_position_group(
      &self,
      entry: &DictionaryEntry,
      group_start: u64,
      group_end: u64,
      posting_count: usize,
   ) -> Result<Arc<Vec<Vec<u32>>>> {
      let file = self.get_position_key(entry);
      let offset = entry.position_offset as u64 + group_start;
      let cache_key = format!("{}#{}", file, offset);

      get_or_load(&self.cache, &cache_key, || async {
         let bytes = self.store.get(&file, to_range(offset, group_end - group_start)).await?;

         let value = decode_position_group(&bytes, posting_count)?;
         let size = get_positions_size(&value);

         Ok((value, size))
      })
      .await
   }

   /// The byte range of a block's position group within its term's position region: from
   /// the block's group offset to the next block's, or to the region's end.
   pub fn get_position_group_range(entry: &DictionaryEntry, head: &BlockedListHead, block: usize) -> (u64, u64) {
      let end = match head.skips.get(block + 1) {
         Some(next) => next.position_group_offset as u64,
         None => entry.position_length as u64,
      };

      (head.skips[block].position_group_offset as u64, end)
   }

   /// Read the position groups of several blocks of one blocked list, merging groups
   /// that are adjacent or close into single ranged reads. Each group is cached as
   /// `read_position_group` caches it. Returns each block's group, by block index.
   pub async fn read_position_groups(
      &self,
      entry: &DictionaryEntry,
      head: &BlockedListHead,
      blocks: &[usize],
      max_gap_bytes: u64,
   ) -> Result<HashMap<usize, Arc<Vec<Vec<u32>>>>> {
      struct GroupRun {
         start: u64,
         end: u64,
         blocks: Vec<usize>,
      }

      let file = self.get_position_key(entry);
      let mut result = HashMap::with_capacity(blocks.len());
      let mut runs: Vec<GroupRun> = Vec::new();

      for &block in blocks {
         let (start, end) = SegmentReader::get_position_group_range(entry, head, block);

         if let Some(cached) = get_cached::<Vec<Vec<u32>>>(&self.cache, &format!("{}#{}", file, entry.position_offset as u64 + start)) {
            result.insert(block, cached);
            continue;
         }

         match runs.last_mut() {
            Some(last) if (start as i64) - (last.end as i64) <= max_gap_bytes as i64 => {
               last.end = end;
               last.blocks.push(block);
            }
            _ => runs.push(GroupRun { start, end, blocks: vec![block] }),
         }
      }

      let decoded = try_join_all(runs.iter().map(|run| {
         let file = &file;

         async move {
            let bytes = self.store.get(file, to_range(entry.position_offset as u64 + run.start, run.end - run.start)).await?;
            let mut groups = Vec::with_capacity(run.blocks.len());

            for &block in &run.blocks {
               let (start, end) = SegmentReader::get_position_group_range(entry, head, block);
               let group_bytes = &bytes[(start - run.start) as usize..(end - run.start) as usize];
               let positions = Arc::new(decode_position_group(group_bytes, head.skips[block].count as usize)?);
               let size = get_positions_size(&positions);

               self.cache.set(&format!("{}#{}", file, entry.position_offset as u64 + start), positions.clone() as CachedObject, size);
               groups.push((block, positions));
            }

            Ok::<_, QuarryError>(groups)
         }
      }))
      .await?;

      result.extend(decoded.into_iter().flatten());
      Ok(result)
   }

   pub async fn get_fast_column(&self, field: &str, kind: FastValueKind) -> Result<Option<Arc<FastValueColumn>>> {
      let Some(key) = self.entry.fast.get(field) else {
         return Ok(None);
      };

      Ok(Some(self.load(key, |bytes| FastValueColumn::new(bytes, kind)).await?))
   }

   pub async fn get_keyword_strings(&self, field: &str) -> Result<Arc<Vec<String>>> {
      self.load(&format!("fast/{}.strings.json", field), parse_string_list).await
   }

   /// Get a field's fast column and, for a keyword column, its string table, read at once.
   pub async fn get_fast_column_with_strings(
      &self,
      field: &str,
      kind: FastValueKind,
   ) -> Result<(Option<Arc<FastValueColumn>>, Option<Arc<Vec<String>>>)> {
      if kind != FastValueKind::Keyword || !self.entry.fast.contains_key(field) {
         return Ok((self.get_fast_column(field, kind).await?, None));
      }

      let (column, strings) = futures::try_join!(self.get_fast_column(field, kind), self.get_keyword_strings(field))?;

      Ok((column, Some(strings)))
   }

   pub async fn get_permission_index(&self, attributes: &[AttributeSpec]) -> Result<Option<Arc<PermissionIndex>>> {
      let Some(audiences) = &self.entry.audiences else {
         return Ok(None);
      };

      Ok(Some(self.load(&audiences.index, |bytes| PermissionIndex::new(&bytes, attributes)).await?))
   }

   /// Read ranges of the permission groups file, in file order, merging nearby ranges
   /// into single reads. Returns each range's bytes, in the same order.
   pub async fn read_permission_groups(&self, ranges: &[BitmapRange]) -> Result<Vec<Bytes>> {
      let Some(file) = self.entry.audiences.as_ref().map(|audiences| &audiences.groups) else {
         return Ok(Vec::new());
      };

      if ranges.is_empty() {
         return Ok(Vec::new());
      }

      let key = self.get_object_key(file);
      let mut runs: Vec<&[BitmapRange]> = Vec::new();
      let mut run_start = 0;

      for index in 1..=ranges.len() {
         let is_joining = index < ranges.len() && {
            let (previous, range) = (&ranges[index - 1], &ranges[index]);

            (range.offset as i64) - ((previous.offset as i64) + (previous.length as i64)) <= BITMAP_GAP_BYTES as i64
         };

         if !is_joining {
            runs.push(&ranges[run_start..index]);
            run_start = index;
         }
      }

      let results = try_join_all(runs.into_iter().map(|run| {
         let key = &key;

         async move {
            let first = run[0].offset as u64;
            let last = &run[run.len() - 1];
            let end = (last.offset as u64) + (last.length as u64);
            let bytes = self.store.get(key, to_range(first, end - first)).await?;

            Ok::<_, QuarryError>(
               run.iter()
                  .map(|range| {
                     let start = (range.offset as u64 - first) as usize;

                     bytes.slice(start..start + (range.length as usize))
                  })
                  .collect::<Vec<Bytes>>(),
            )
         }
      }))
      .await?;

      Ok(results.into_iter().flatten().collect())
   }

   pub async fn get_audience_strings(&self) -> Result<Arc<Vec<String>>> {
      let Some(audiences) = &self.entry.audiences else {
         return Ok(Arc::new(Vec::new()));
      };

      self.load(&audiences.strings, parse_string_list).await
   }

   /// Get the chunk map: `first_chunk[d]` for each document d, plus the total chunk
   /// count, or `None` when the segment has none.
   pub async fn get_chunk_map(&self) -> Result<Option<Arc<Vec<u32>>>> {
      self.get_count_map(self.entry.chunks.as_ref()).await
   }

   /// Get the entry map: each document's first access entry, plus the total entry count,
   /// or `None` when the segment's permission bitmaps mark documents.
   pub async fn get_entry_map(&self) -> Result<Option<Arc<Vec<u32>>>> {
      self.get_count_map(self.entry.audiences.as_ref().and_then(|audiences| audiences.entries.as_ref())).await
   }

   /// Read an object that holds a count for each document, as running totals.
   async fn get_count_map(&self, key: Option<&String>) -> Result<Option<Arc<Vec<u32>>>> {
      let Some(key) = key else {
         return Ok(None);
      };

      Ok(Some(self.load(key, |bytes| decode_chunk_map(&bytes)).await?))
   }

   pub async fn get_id_map(&self) -> Result<Arc<IDMap>> {
      self.load(&self.entry.idmap, IDMap::new).await
   }

   /// The object key of the row groups, and the byte range of one of them.
   async fn get_row_group_range(&self, index: usize) -> Result<(String, u64, u64)> {
      self.get_group_range(&self.entry.docstore.rows, &self.entry.docstore.offsets, index).await
   }

   /// The key of an object of concatenated groups, and the byte range of one of them.
   async fn get_group_range(&self, data: &str, offsets: &str, index: usize) -> Result<(String, u64, u64)> {
      let table = self.load::<Vec<u32>, _>(offsets, |bytes| decode_group_offsets(&bytes)).await?;

      match (table.get(index), table.get(index + 1)) {
         (Some(&start), Some(&end)) => Ok((self.get_object_key(data), start as u64, end as u64)),
         _ => Err(QuarryError::CorruptData(format!("no group {index} in {data}"))),
      }
   }

   /// The span group that holds a unit: a document's for `spans`, or a chunk's, by chunk
   /// ordinal, for `chunkSpans`, parsed with the offset of each list, as the memory cache
   /// keeps it.
   pub async fn get_span_group(&self, store: &SpansRef, unit: u32) -> Result<Arc<SpanGroup>> {
      let index = (unit / store.units_per_group) as usize;
      let (key, start, end) = self.get_group_range(&store.data, &store.offsets, index).await?;

      get_or_load(&self.cache, &get_span_group_key(&key, index as u32), || async {
         let group = SpanGroup::parse(
            self.store.get(&key, to_range(start, end - start)).await?,
            store.fields.len(),
            store.units_per_group as usize,
         )?;
         let size = group.byte_length() as u64;

         Ok((group, size))
      })
      .await
   }

   /// The span groups that hold the units from `start` to before `end`, by group index.
   /// The groups are adjacent in their object, so each run of groups not yet cached is
   /// one ranged read, and each group is cached as `get_span_group` caches it.
   pub async fn get_span_groups(&self, store: &SpansRef, start: u32, end: u32) -> Result<Vec<(u32, Arc<SpanGroup>)>> {
      let indexes = list_group_indexes(store, &[(start, end)]);
      let parse = |bytes: Bytes| SpanGroup::parse(bytes, store.fields.len(), store.units_per_group as usize);

      self.get_unit_groups(store, &indexes, 0, "spans", parse, SpanGroup::byte_length).await
   }

   /// The groups of alternative counts that hold the units of some ranges, each a start
   /// and an end before which it stops, by group index, read and cached as span groups are.
   /// The ranges of a phrase window are spread over the segment, and most groups are a few
   /// bytes, so groups at most `gap_bytes` apart share one read.
   pub async fn get_alternative_groups(
      &self,
      store: &AlternativesRef,
      ranges: &[(u32, u32)],
      gap_bytes: u64,
   ) -> Result<Vec<(u32, Arc<AlternativeGroup>)>> {
      let indexes = list_group_indexes(store, ranges);
      let parse = |bytes: Bytes| AlternativeGroup::parse(&bytes, store.fields.len(), store.units_per_group as usize);

      self.get_unit_groups(store, &indexes, gap_bytes, "alternatives", parse, AlternativeGroup::byte_length).await
   }

   /// Groups of a store of unit groups, by ascending group index, parsed and cached under
   /// `kind`. The groups are in index order in their object, so each run of groups not yet
   /// cached, each at most `gap_bytes` after the one before, is one ranged read.
   async fn get_unit_groups<T: Any + Send + Sync>(
      &self,
      store: &SpansRef,
      indexes: &[u32],
      gap_bytes: u64,
      kind: &str,
      parse: impl Fn(Bytes) -> Result<T>,
      get_size: impl Fn(&T) -> usize,
   ) -> Result<Vec<(u32, Arc<T>)>> {
      if indexes.is_empty() {
         return Ok(Vec::new());
      }

      let table = self.load::<Vec<u32>, _>(&store.offsets, |bytes| decode_group_offsets(&bytes)).await?;
      let key = self.get_object_key(&store.data);
      let get_range = |index: u32| match (table.get(index as usize), table.get(index as usize + 1)) {
         (Some(&start), Some(&end)) => Ok((start as u64, end as u64)),
         _ => Err(QuarryError::CorruptData(format!("no group {index} in {}", store.data))),
      };
      let mut found = Vec::new();
      let mut runs: Vec<Vec<u32>> = Vec::new();

      for &index in indexes {
         if let Some(cached) = get_cached::<T>(&self.cache, &get_unit_group_key(&key, index, kind)) {
            found.push((index, cached));
            continue;
         }

         let (start, _) = get_range(index)?;
         // Offsets that do not ascend, as in a corrupt table, start a run of their own.
         let joins = match runs.last() {
            Some(run) => start.checked_sub(get_range(run[run.len() - 1])?.1).is_some_and(|gap| gap <= gap_bytes),
            None => false,
         };

         match runs.last_mut() {
            Some(run) if joins => run.push(index),
            _ => runs.push(vec![index]),
         }
      }

      let (parse, get_size) = (&parse, &get_size);
      let read = try_join_all(runs.iter().map(|run| {
         let key = &key;

         async move {
            let (run_start, _) = get_range(run[0])?;
            let (_, run_end) = get_range(run[run.len() - 1])?;
            let bytes = self.store.get(key, to_range(run_start, run_end - run_start)).await?;
            let mut groups = Vec::with_capacity(run.len());

            for &index in run {
               let (group_start, group_end) = get_range(index)?;
               // A copy: a slice would keep the buffer of the whole read alive while the
               // cache counts only the group's bytes.
               let copy = Bytes::copy_from_slice(&bytes[(group_start - run_start) as usize..(group_end - run_start) as usize]);
               let group = Arc::new(parse(copy)?);

               self.cache.set(&get_unit_group_key(key, index, kind), group.clone() as CachedObject, get_size(&group) as u64);
               groups.push((index, group));
            }

            Ok::<_, QuarryError>(groups)
         }
      }))
      .await?;

      found.extend(read.into_iter().flatten());
      Ok(found)
   }

   /// Every row of a row group, parsed, for a builder that reads most of them.
   pub async fn get_row_group(&self, index: usize) -> Result<Arc<Vec<DocumentRow>>> {
      let (key, start, end) = self.get_row_group_range(index).await?;

      get_or_load(&self.cache, &format!("{}#{}", key, index), || async {
         let bytes = self.store.get(&key, to_range(start, end - start)).await?;

         Ok((decode_row_group(&bytes)?, (bytes.len() * 4) as u64))
      })
      .await
   }

   /// One row of a row group, for a query, which returns a few rows of a group. The cache
   /// keeps the text of the group's rows, and only this row is parsed.
   pub async fn get_row(&self, group_index: usize, row_index: usize) -> Result<DocumentRow> {
      let (key, start, end) = self.get_row_group_range(group_index).await?;

      let group: Arc<RawRowGroup> = get_or_load(&self.cache, &format!("{}#raw{}", key, group_index), || async {
         let group = decode_raw_row_group(&self.store.get(&key, to_range(start, end - start)).await?)?;
         let size = group.byte_length() as u64;

         Ok((group, size))
      })
      .await?;

      group.get_row(row_index)
   }

   /// Find which row group holds a segment-local ordinal.
   pub fn get_row_group_index(&self, ordinal: u32) -> Result<usize> {
      if (ordinal as u64) >= (self.entry.doc_count as u64) {
         return Err(QuarryError::CorruptData(format!("no row group holds ordinal {}", ordinal)));
      }

      Ok((ordinal as usize) / (self.entry.docstore.rows_per_group as usize))
   }

   pub async fn get_row_map(&self, field: &VectorFieldRecord) -> Result<Arc<Vec<RowOwner>>> {
      self.load(&field.rowmap, |bytes| parse_row_map(&bytes)).await
   }

   /// Each chunk's vector row in a chunk-unit field, by chunk ordinal; `None` for a
   /// segment built before the file existed.
   pub async fn get_chunk_rows(&self, field: &VectorFieldRecord) -> Result<Option<Arc<Vec<u32>>>> {
      let Some(key) = &field.chunk_rows else {
         return Ok(None);
      };

      Ok(Some(self.load(key, |bytes| parse_chunk_rows(&bytes)).await?))
   }

   /// Read several row ranges of a matrix-shaped file (a header, then fixed-size rows):
   /// ranges at most `max_gap_rows` apart share one ranged read, and each range gets its
   /// own rows back, never the rows between. Returns each range's rows, in the order
   /// given.
   pub async fn read_matrix_ranges(&self, key: &str, row_bytes: usize, ranges: &[RowRange], max_gap_rows: usize) -> Result<Vec<Bytes>> {
      let mut order: Vec<usize> = (0..ranges.len()).collect();
      let mut runs: Vec<Vec<usize>> = Vec::new();

      order.sort_by_key(|&index| ranges[index].start);

      for index in order {
         let joins = runs.last().is_some_and(|last| {
            let previous = &ranges[last[last.len() - 1]];

            (ranges[index].start as i64) - ((previous.start + previous.count) as i64) <= max_gap_rows as i64
         });

         match runs.last_mut() {
            Some(last) if joins => last.push(index),
            _ => runs.push(vec![index]),
         }
      }

      let parts = try_join_all(runs.iter().map(|run| async move {
         let first = ranges[run[0]].start;
         let end = run.iter().map(|&index| ranges[index].start + ranges[index].count).max().unwrap_or(first);
         let bytes = self.read_matrix_range(key, row_bytes, first, end - first).await?;

         Ok::<_, QuarryError>(
            run.iter()
               .map(|&index| {
                  let offset = (ranges[index].start - first) * row_bytes;

                  (index, bytes.slice(offset..offset + (ranges[index].count * row_bytes)))
               })
               .collect::<Vec<_>>(),
         )
      }))
      .await?;

      let mut result = vec![Bytes::new(); ranges.len()];

      for (index, bytes) in parts.into_iter().flatten() {
         result[index] = bytes;
      }

      Ok(result)
   }

   pub async fn get_partition_directory(&self, field: &VectorFieldRecord) -> Result<Option<Arc<PartitionDirectory>>> {
      let Some(key) = &field.partition_dir else {
         return Ok(None);
      };

      let dims = field.dims as usize;

      Ok(Some(self.load(key, |bytes| parse_partition_directory(&bytes, dims)).await?))
   }

   /// Get a vector matrix's row bytes (the part after the header), whole.
   pub async fn get_matrix_rows(&self, key: &str) -> Result<Bytes> {
      let rows = self.load::<Bytes, _>(key, |bytes| Ok(bytes.slice(HEADER_SIZE.min(bytes.len())..))).await?;

      Ok(Bytes::clone(&rows))
   }

   /// Read a contiguous run of matrix rows: from the cached whole matrix when it is
   /// cached, else by one ranged read.
   pub async fn read_matrix_range(&self, key: &str, row_bytes: usize, start_row: usize, row_count: usize) -> Result<Bytes> {
      let object_key = self.get_object_key(key);

      if let Some(cached) = get_cached::<Bytes>(&self.cache, &object_key) {
         return Ok(cached.slice(start_row * row_bytes..(start_row + row_count) * row_bytes));
      }

      self.store.get(&object_key, to_range((HEADER_SIZE + (start_row * row_bytes)) as u64, (row_count * row_bytes) as u64)).await
   }

   /// Whether this machine has a whole copy of an object, which answers its ranged reads.
   pub fn is_local(&self, relative_key: &str) -> bool {
      self.store.is_local(&self.get_object_key(relative_key))
   }

   pub fn is_cached(&self, relative_key: &str) -> bool {
      self.cache.get(&self.get_object_key(relative_key)).is_some()
   }

   /// Read rows of a vector matrix by ranged reads, merging nearby ranges. `rows` are
   /// ascending; rows at most `max_gap_rows` apart share a read. Returns the bytes of each
   /// wanted row, in the order of `rows`.
   pub async fn read_matrix_rows(&self, key: &str, row_bytes: usize, rows: &[usize], max_gap_rows: usize) -> Result<Vec<Bytes>> {
      debug_assert!(rows.is_sorted(), "the wanted rows of {key} are not ascending");

      let object_key = &self.get_object_key(key);

      if let Some(cached) = get_cached::<Bytes>(&self.cache, object_key) {
         return Ok(rows.iter().map(|&row| cached.slice(row * row_bytes..(row + 1) * row_bytes)).collect());
      }

      let parts = try_join_all(rows.chunk_by(|previous, next| next - previous <= max_gap_rows).map(|run| async move {
         let (start, end) = (run[0], run[run.len() - 1] + 1);
         let range = to_range((HEADER_SIZE + (start * row_bytes)) as u64, ((end - start) * row_bytes) as u64);
         let bytes = self.store.get(object_key, range).await?;

         Ok::<_, QuarryError>(run.iter().map(move |row| bytes.slice((row - start) * row_bytes..(row - start + 1) * row_bytes)))
      }))
      .await?;

      Ok(parts.into_iter().flatten().collect())
   }

   async fn get_block_ranges(&self) -> Result<Arc<Vec<DictionaryBlockRange>>> {
      self.load(&self.entry.dict.index, |bytes| parse_dictionary_index(&bytes)).await
   }

   async fn find_in_block(&self, range: &DictionaryBlockRange, term_key: u64) -> Result<Option<DictionaryEntry>> {
      let key = self.get_object_key(&self.entry.dict.blocks);
      let cache_key = format!("{}#{}", key, range.offset);

      let dictionary = get_or_load(&self.cache, &cache_key, || async {
         let bytes = self.store.get(&key, to_range(range.offset as u64, range.length as u64)).await?;
         let size = bytes.len() as u64;

         Ok((DictionaryBlock::new(bytes)?, size))
      })
      .await?;

      Ok(dictionary.find(term_key))
   }

   /// Load and cache a decoded object.
   async fn load<T, F>(&self, relative_key: &str, parse: F) -> Result<Arc<T>>
   where
      T: Any + Send + Sync,
      F: FnOnce(Bytes) -> Result<T>,
   {
      let key = self.get_object_key(relative_key);

      get_or_load(&self.cache, &key, || async {
         let bytes = self.read_object(relative_key).await?;
         let size = bytes.len().max(1024) as u64;

         Ok((parse(bytes)?, size))
      })
      .await
   }

   /// Read a whole segment object, from the segment's metadata bundle when it is one of
   /// the small objects the builder bundles.
   async fn read_object(&self, relative_key: &str) -> Result<Bytes> {
      // The entry lists every object of its own; anything else is a bundle section.
      let meta = match &self.entry.meta {
         Some(meta) if !self.entry.objects.contains_key(relative_key) => meta,
         _ => return self.store.get(&self.get_object_key(relative_key), None).await,
      };

      // The bundle is itself one of the entry's objects, so it is read directly rather
      // than through `load`, which would recurse.
      let key = self.get_object_key(meta);

      let sections = get_or_load(&self.cache, &key, || async {
         let bytes = self.store.get(&key, None).await?;
         let size = bytes.len().max(1024) as u64;

         Ok((parse_segment_meta(&bytes)?, size))
      })
      .await?;

      sections
         .get(relative_key)
         .cloned()
         .ok_or_else(|| QuarryError::CorruptData(format!("segment metadata has no section {}", relative_key)))
   }
}

fn parse_string_list(bytes: Bytes) -> Result<Vec<String>> {
   serde_json::from_slice(&bytes).map_err(|err| QuarryError::CorruptData(err.to_string()))
}

/// Load a tombstone set for a segment. `key` is the tombstone file's key relative to the
/// index.
pub async fn load_tombstones(
   store: &TieredStore,
   index_id: &str,
   key: &str,
   document_count: u32,
   cache: &LruCache<CachedObject>,
) -> Result<Arc<TombstoneSet>> {
   let full_key = format!("indexes/{}/{}", index_id, key);

   get_or_load(cache, &full_key, || async {
      let bytes = store.get(&full_key, None).await?;

      Ok((TombstoneSet::new(&decode_roaring(&bytes)?, document_count)?, bytes.len() as u64))
   })
   .await
}

#[cfg(test)]
mod tests {
   use super::*;

   use std::sync::Mutex;

   use async_trait::async_trait;
   use serde_json::{json, Value};

   use crate::formats::lexical::term_key::parse_term_key;
   use crate::metrics::read_context::{run_with_read_stats, ReadCounter};
   use crate::storage::blob_store::{BlobMetadata, ListOptions, ListResult};
   use crate::storage::fs_blob_store::FsBlobStore;

   /// An in-memory store that records each read it serves.
   struct MemoryStore {
      objects: HashMap<String, Bytes>,
      reads: Mutex<Vec<(String, Option<ByteRange>)>>,
   }

   #[async_trait]
   impl BlobStore for MemoryStore {
      async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
         self.reads.lock().unwrap().push((key.to_string(), range));

         let bytes = self.objects.get(key).ok_or_else(|| QuarryError::NotFound(key.to_string()))?;

         Ok(match range {
            Some(range) => bytes.slice(range.offset as usize..(range.offset + range.length) as usize),
            None => bytes.clone(),
         })
      }

      async fn head(&self, _key: &str) -> Result<Option<BlobMetadata>> {
         Ok(None)
      }

      async fn list(&self, _prefix: &str, _options: ListOptions) -> Result<ListResult> {
         Ok(ListResult::default())
      }
   }

   fn memory(objects: &[(&str, Vec<u8>)]) -> Arc<MemoryStore> {
      Arc::new(MemoryStore {
         objects: objects.iter().map(|(key, bytes)| (key.to_string(), Bytes::from(bytes.clone()))).collect(),
         reads: Mutex::new(Vec::new()),
      })
   }

   fn sum_of<T: Copy + Into<u64>>(values: &[T]) -> String {
      values.iter().map(|&value| value.into() as u128).sum::<u128>().to_string()
   }

   #[tokio::test]
   async fn matrix_rows_come_in_order_and_share_a_read_when_they_are_near() {
      let matrix: Vec<u8> = std::iter::repeat_n(0, HEADER_SIZE).chain((0..40u8).flat_map(|row| [row, row])).collect();
      let store = memory(&[("indexes/test/segments/s/i8.bin", matrix)]);
      let entry: SegmentEntry = serde_json::from_value(json!({
         "id": "s", "kind": "base", "ordBase": 0, "docCount": 0, "chunkCount": 0, "impactScale": 1.0, "idmap": "idmap.bin",
         "dict": { "index": "dict.idx", "blocks": "dict.blk", "terms": 0 }, "postings": [], "positions": [], "fast": {}, "vectors": {},
         "docstore": { "rowsPerGroup": 1, "groups": 0, "rows": "rows.bin", "offsets": "offsets.bin" }, "objects": {},
      }))
      .unwrap();
      let tiers = Arc::new(TieredStore::with_one_tier(store.clone()));
      let reader = SegmentReader::new(tiers, "test", Arc::new(entry), Arc::new(LruCache::new(1 << 20)), None);
      let read = |rows: &'static [usize], gap: usize| {
         let (reader, store) = (&reader, &store);

         async move {
            store.reads.lock().unwrap().clear();

            let read = reader.read_matrix_rows("i8.bin", 2, rows, gap).await.unwrap();
            let values: Vec<usize> = read.iter().map(|bytes| bytes[0] as usize).collect();

            assert!(read.iter().all(|bytes| bytes.len() == 2 && bytes[0] == bytes[1]));
            assert_eq!(values, rows);

            let reads = store.reads.lock().unwrap();

            reads
               .iter()
               .map(|(_, range)| range.unwrap())
               .map(|range| (range.offset as usize - HEADER_SIZE, range.length))
               .collect::<Vec<_>>()
         }
      };

      assert_eq!(read(&[1, 2, 5, 9, 39], 3).await, [(2, 10), (18, 2), (78, 2)]);
      assert_eq!(read(&[1, 2, 5, 9, 39], 4).await, [(2, 18), (78, 2)]);
      assert_eq!(read(&[3, 4], 0).await, [(6, 2), (8, 2)]);
      assert!(read(&[], 4).await.is_empty());
   }

   #[tokio::test]
   async fn span_groups_of_one_read_are_cached_as_buffers_of_their_own() {
      use crate::build::log::get_index_prefix;
      use crate::engine::{Engine, EngineOptions};
      use crate::manifest::manifest::{get_log_key, parse_manifest};
      use crate::producer::producer::Producer;
      use crate::schema::index_schema::parse_index_schema;
      use crate::testing::memory_blob_store::MemoryBlobStore;

      let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
      let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
      let variant = json!({ "weight": 1.0, "positions": true, "spans": true });
      let schema =
         parse_index_schema(json!({ "fields": { "body": { "kind": "text", "unit": "chunk", "variants": { "exact": variant } } } }));
      let chunk =
         json!({ "fields": { "body": { "exact": [ "harbor", "ferry" ] } }, "spans": { "body": { "exact": [ [ 0, 6 ], [ 7, 12 ] ] } } });
      let chunks: Vec<Value> =
         (0..400).map(|index| json!({ "key": format!("c{index}"), "fields": chunk["fields"], "spans": chunk["spans"] })).collect();
      let producer = Producer::new(durable.clone());
      let mut transaction = producer.begin_replace("test", Some(schema.unwrap()), Some(1)).await.unwrap();

      transaction.upsert_value(&json!({ "id": "long", "chunks": chunks }), Some(1)).unwrap();
      transaction.commit().await.unwrap();
      Engine::new(EngineOptions::new(durable.clone(), serving.clone())).build("test").await.unwrap();

      let mut epoch = 1;

      while durable.get(&format!("{}{}", get_index_prefix("test"), get_log_key(epoch + 1)), None).await.is_ok() {
         epoch += 1;
      }

      let manifest =
         parse_manifest(&durable.get(&format!("{}{}", get_index_prefix("test"), get_log_key(epoch)), None).await.unwrap()).unwrap();
      let entry = Arc::new(manifest.segments.into_iter().find(|entry| entry.chunk_spans.is_some()).unwrap());
      let store = entry.chunk_spans.clone().unwrap();
      let cache = Arc::new(LruCache::<CachedObject>::new(1 << 30));
      let reader = SegmentReader::new(Arc::new(TieredStore::new(serving, durable)), "test", entry.clone(), cache.clone(), None);

      // One group in the middle is already cached, so the read is two runs.
      let middle = reader.get_span_group(&store, store.units_per_group).await.unwrap();
      let before = cache.get_stats().bytes;
      let groups = reader.get_span_groups(&store, 0, entry.chunk_count).await.unwrap();
      let read: Vec<&Arc<SpanGroup>> = groups.iter().filter(|(index, _)| *index != 1).map(|(_, group)| group).collect();

      assert!(groups.len() >= 4);
      assert!(groups.iter().any(|(index, group)| *index == 1 && Arc::ptr_eq(group, &middle)));

      // Each group read owns a buffer of its own length, so the cache counts what it holds.
      assert!(read.iter().all(|group| group.is_buffer_unique()));
      assert_eq!(cache.get_stats().bytes - before, read.iter().map(|group| group.byte_length() as u64).sum::<u64>());
   }

   #[tokio::test]
   async fn count_groups_with_a_gap_between_them_share_one_read() {
      use crate::build::log::get_index_prefix;
      use crate::engine::{Engine, EngineOptions};
      use crate::manifest::manifest::{get_log_key, parse_manifest};
      use crate::producer::producer::Producer;
      use crate::schema::index_schema::parse_index_schema;
      use crate::testing::memory_blob_store::MemoryBlobStore;

      let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
      let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
      let variant = json!({ "weight": 1.0, "alternativeWeight": { "halfAt": 20, "steepness": 4.27 } });
      let schema = parse_index_schema(json!({ "fields": { "body": { "kind": "text", "variants": { "exact": variant } } } }));
      let producer = Producer::new(durable.clone());
      let mut transaction = producer.begin_replace("test", Some(schema.unwrap()), Some(1)).await.unwrap();

      // Units 5 and 300 are in groups 0 and 2, and group 1 holds no count.
      for id in 0..400 {
         let body = match id {
            5 => json!(["a", ["x", "y"]]),
            300 => json!([["p", "q", "r"], "b"]),
            _ => json!(["a"]),
         };

         transaction.upsert_value(&json!({ "id": format!("d{id:03}"), "fields": { "body": { "exact": body } } }), Some(1)).unwrap();
      }
      transaction.commit().await.unwrap();
      Engine::new(EngineOptions::new(durable.clone(), serving.clone())).build("test").await.unwrap();

      let mut epoch = 1;

      while durable.get(&format!("{}{}", get_index_prefix("test"), get_log_key(epoch + 1)), None).await.is_ok() {
         epoch += 1;
      }

      let manifest =
         parse_manifest(&durable.get(&format!("{}{}", get_index_prefix("test"), get_log_key(epoch)), None).await.unwrap()).unwrap();
      let entry = Arc::new(manifest.segments.into_iter().next().unwrap());
      let store = entry.alternatives.clone().unwrap();
      let tiers = Arc::new(TieredStore::new(serving, durable));
      let read = |gap_bytes: u64| {
         let reader = SegmentReader::new(tiers.clone(), "test", entry.clone(), Arc::new(LruCache::<CachedObject>::new(1 << 30)), None);
         let store = store.clone();

         async move {
            let stats = Arc::new(ReadCounter::new());
            let groups =
               run_with_read_stats(stats.clone(), reader.get_alternative_groups(&store, &[(5, 6), (300, 301)], gap_bytes)).await.unwrap();

            (groups, stats.snapshot().requests)
         }
      };
      let (joined, joined_requests) = read(4096).await;
      let (apart, apart_requests) = read(0).await;
      let listed: Vec<(u32, Vec<(u32, u8)>)> =
         joined.iter().map(|(index, group)| (*index, group.get_counts((if *index == 0 { 5 } else { 300 }) % 128, 0).to_vec())).collect();

      assert_eq!(store.groups, 4);
      assert_eq!(listed, vec![(0, vec![(1, 2)]), (2, vec![(0, 3)])]);
      assert_eq!(apart.len(), 2);
      assert_eq!(apart_requests - joined_requests, 1);
   }

   #[tokio::test]
   async fn the_chunk_rows_of_a_build_agree_with_its_row_map() {
      use crate::engine::{Engine, EngineOptions};
      use crate::formats::vectors::NO_ROW;
      use crate::manifest::manifest::{get_log_key, parse_manifest};
      use crate::producer::format::encode_vector_value;
      use crate::producer::producer::Producer;
      use crate::schema::index_schema::parse_index_schema;
      use crate::testing::memory_blob_store::MemoryBlobStore;

      let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
      let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
      let schema = parse_index_schema(json!({
         "fields": {
            "titleVector": { "kind": "vector", "unit": "document", "dims": 32 },
            "chunkVector": { "kind": "vector", "unit": "chunk", "dims": 32 },
         },
      }));
      let vector = |axis: usize| {
         let mut values = vec![0.0f32; 32];

         values[axis] = 1.0;
         encode_vector_value(&values)
      };
      let with_vector = |key: &str, axis: usize| json!({ "key": key, "vectors": { "chunkVector": vector(axis) } });
      let producer = Producer::new(durable.clone());
      let mut transaction = producer.begin_replace("test", Some(schema.unwrap()), Some(1)).await.unwrap();

      transaction
         .upsert_value(
            &json!({ "id": "a", "vectors": { "titleVector": vector(0) }, "chunks": [ with_vector("a0", 1), { "key": "a1" } ] }),
            Some(1),
         )
         .unwrap();
      transaction.upsert_value(&json!({ "id": "b", "chunks": [ with_vector("b0", 2), with_vector("b1", 3) ] }), Some(1)).unwrap();
      transaction.commit().await.unwrap();
      Engine::new(EngineOptions::new(durable.clone(), serving.clone())).build("test").await.unwrap();

      let manifest = parse_manifest(&durable.get(&format!("indexes/test/{}", get_log_key(1)), None).await.unwrap()).unwrap();
      let entry = Arc::new(manifest.segments.into_iter().next().unwrap());
      let cache = Arc::new(LruCache::<CachedObject>::new(1 << 30));
      let reader = SegmentReader::new(Arc::new(TieredStore::new(serving, durable)), "test", entry.clone(), cache, None);
      let field = &entry.vectors["chunkVector"];
      let rows = reader.get_chunk_rows(field).await.unwrap().unwrap();
      let owners = reader.get_row_map(field).await.unwrap();
      let chunk_owners: Vec<Option<(u32, u32)>> = rows
         .iter()
         .map(|&row| (row != NO_ROW).then(|| (owners[row as usize].document_ordinal, owners[row as usize].chunk_index)))
         .collect();

      assert_eq!(chunk_owners, vec![Some((0, 0)), None, Some((1, 0)), Some((1, 1))]);
      assert!(reader.get_chunk_rows(&entry.vectors["titleVector"]).await.unwrap().is_none());
   }

   #[tokio::test]
   async fn falls_back_to_the_durable_tier() {
      let serving = memory(&[]);
      let durable = memory(&[("a", vec![1, 2, 3])]);
      let store = TieredStore::new(serving.clone(), durable.clone());
      let stats = Arc::new(ReadCounter::new());

      let bytes = run_with_read_stats(stats.clone(), store.get("a", None)).await.unwrap();

      assert_eq!(&bytes[..], &[1, 2, 3]);
      assert_eq!(serving.reads.lock().unwrap().len(), 1);
      assert_eq!(durable.reads.lock().unwrap().len(), 1);
      assert_eq!((stats.snapshot().requests, stats.snapshot().bytes), (2, 3));
   }

   /// Replays the reads recorded in a golden dump of a real index, and compares every
   /// value and request count. Set `QUARRY_READER_GOLDEN` to the dumped JSON and
   /// `QUARRY_GOLDEN_DATA` to the index's data folder to run it.
   #[tokio::test]
   async fn matches_the_golden_reads_on_a_real_index() {
      let (Ok(golden), Ok(data)) = (std::env::var("QUARRY_READER_GOLDEN"), std::env::var("QUARRY_GOLDEN_DATA")) else {
         return;
      };

      let golden: Value = serde_json::from_slice(&std::fs::read(golden).unwrap()).unwrap();
      let index = golden["index"].as_str().unwrap().to_string();
      let store = Arc::new(TieredStore::new(
         Arc::new(FsBlobStore::new(format!("{}/serving", data))),
         Arc::new(FsBlobStore::new(format!("{}/durable", data))),
      ));
      let cache = Arc::new(LruCache::<CachedObject>::new(1 << 30));
      let mut steps = golden["steps"].as_array().unwrap().iter();
      let mut compared = 0;

      macro_rules! step {
         ($name:expr, $work:expr) => {{
            let expected = steps.next().unwrap();
            let stats = Arc::new(ReadCounter::new());
            let value: Value = run_with_read_stats(stats.clone(), async { $work }).await;

            assert_eq!(expected["name"].as_str().unwrap(), $name);
            assert_eq!(value, expected["value"], "{}", $name);
            assert_eq!(stats.snapshot().requests, expected["requests"].as_u64().unwrap(), "{} requests", $name);
            assert_eq!(stats.snapshot().bytes, expected["bytes"].as_u64().unwrap(), "{} bytes", $name);
            compared += 1;
         }};
      }

      for raw in golden["segments"].as_array().unwrap() {
         let entry: Arc<SegmentEntry> = Arc::new(serde_json::from_value(raw.clone()).unwrap());
         let reader = SegmentReader::new(store.clone(), &index, entry.clone(), cache.clone(), None);
         let id = entry.id.clone();

         step!(format!("{}:chunkmap", id), {
            let map = reader.get_chunk_map().await.unwrap().unwrap();
            json!([map.len(), map[map.len() - 1], sum_of(&map)])
         });
         step!(format!("{}:idmap", id), json!(reader.get_id_map().await.unwrap().entry_count()));
         step!(format!("{}:rowgroup", id), {
            let rows = reader.get_row_group(1).await.unwrap();
            json!([rows.len(), rows[0]["id"]])
         });
         step!(format!("{}:audiences", id), json!(reader.get_audience_strings().await.unwrap().len()));
         step!(format!("{}:keyword", id), {
            let column = reader.get_fast_column("type", FastValueKind::Keyword).await.unwrap().unwrap();
            json!([column.list_keyword_ids(0).unwrap(), column.list_keyword_ids(5).unwrap()])
         });
         step!(format!("{}:strings", id), {
            let strings = reader.get_keyword_strings("type").await.unwrap();
            json!(strings.iter().take(5).collect::<Vec<_>>())
         });

         for field in ["content.exact", "title.exact", "content.loose"] {
            for token in std::env::var("QUARRY_READER_TOKENS").unwrap_or_else(|_| "the,storm,xyzzynotaword".to_string()).split(',') {
               let label = format!("{}:{}:{}", id, field, token);
               let expected_find = &steps.clone().next().unwrap()["value"];
               let hex = expected_find["hex"].as_str().unwrap().to_string();
               let key = parse_term_key(&hex).unwrap();
               let mut found = None;

               step!(format!("{}:find", label), {
                  found = reader.find_term(key).await.unwrap();
                  match &found {
                     Some(e) => {
                        json!({ "hex": hex, "df": e.document_frequency, "blocked": e.is_blocked, "len": e.posting_length })
                     }
                     None => json!({ "hex": hex }),
                  }
               });

               let Some(found) = found else {
                  continue;
               };

               if found.is_blocked && !reader.is_whole_read(&found) {
                  let mut head = None;

                  step!(format!("{}:head", label), {
                     head = Some(reader.read_list_head(&found).await.unwrap());
                     json!(head.as_ref().unwrap().skips.len())
                  });

                  let head = head.unwrap();
                  let n = head.skips.len() as i64;
                  let mut wanted: Vec<usize> = [0, 1, 3, 4, n / 2, n - 1]
                     .into_iter()
                     .filter(|&block| block >= 0 && block < n)
                     .map(|block| block as usize)
                     .collect::<std::collections::BTreeSet<_>>()
                     .into_iter()
                     .collect();

                  wanted.sort();

                  step!(format!("{}:blocks", label), {
                     let got = reader.read_blocks(&found, &head, &wanted, 4096).await.unwrap();
                     json!(wanted
                        .iter()
                        .map(|block| {
                           let p = &got[block];
                           json!([block, p.len(), sum_of(p.ordinals()), sum_of(p.impacts())])
                        })
                        .collect::<Vec<_>>())
                  });
                  step!(format!("{}:block1", label), {
                     let block = reader.read_block(&found, &head, 2.min(n as usize - 1)).await.unwrap();
                     json!([block.len(), sum_of(block.ordinals())])
                  });

                  if found.has_positions {
                     step!(format!("{}:prefetch", label), {
                        reader.read_position_groups(&found, &head, &wanted, 4096).await.unwrap();
                        Value::Null
                     });
                     step!(format!("{}:positions", label), {
                        let group = &head.skips[wanted[0]];
                        let end =
                           head.skips.get(wanted[0] + 1).map_or(found.position_length as u64, |next| next.position_group_offset as u64);
                        let groups =
                           reader.read_position_group(&found, group.position_group_offset as u64, end, group.count as usize).await.unwrap();
                        let flat: Vec<u32> = groups.iter().flatten().copied().collect();
                        json!([groups.len(), sum_of(&flat)])
                     });
                  }
               }

               step!(format!("{}:list", label), {
                  let list = reader.read_posting_list(&found).await.unwrap();
                  json!([list.len(), sum_of(list.ordinals()), sum_of(list.impacts())])
               });
            }
         }

         step!(format!("{}:groups", id), {
            let ranges =
               [BitmapRange { offset: 0, length: 16 }, BitmapRange { offset: 40, length: 8 }, BitmapRange { offset: 40000, length: 4 }];
            let parts = reader.read_permission_groups(&ranges).await.unwrap();
            json!(parts.iter().map(|part| sum_of(part)).collect::<Vec<_>>())
         });

         if let Some(field) = entry.vectors.get("contentVector") {
            step!(format!("{}:matrixRanges", id), {
               let ranges = [
                  RowRange { start: 50, count: 3 },
                  RowRange { start: 0, count: 4 },
                  RowRange { start: 6, count: 2 },
                  RowRange { start: 400, count: 1 },
               ];
               let parts = reader.read_matrix_ranges(&field.binary, field.dims as usize / 8, &ranges, 8).await.unwrap();
               json!(parts.iter().map(|part| json!([part.len(), sum_of(part)])).collect::<Vec<_>>())
            });
            step!(format!("{}:matrixRows", id), {
               let rows = reader.read_matrix_rows(&field.i8, field.i8_dims as usize, &[1, 2, 9, 30, 31, 500], 4).await.unwrap();
               json!([1, 2, 9, 30, 31, 500].iter().zip(&rows).map(|(row, part)| json!([row, sum_of(part)])).collect::<Vec<_>>())
            });
            step!(format!("{}:rowmap", id), {
               let map = reader.get_row_map(field).await.unwrap();
               json!([map.len(), { "documentOrdinal": map[3].document_ordinal, "chunkIndex": map[3].chunk_index }])
            });
         }
      }

      assert_eq!(compared, golden["steps"].as_array().unwrap().len());
   }
}
