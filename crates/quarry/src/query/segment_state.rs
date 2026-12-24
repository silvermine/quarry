//! One segment's per-request state: tombstones, filter columns, and the visibility the
//! request's claims give, deciding which documents are eligible.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::future::try_join_all;

use crate::errors::{QuarryError, Result};
use crate::formats::fast_values::{FastValueColumn, FastValueKind};
use crate::formats::permissions::{
   compile_claims, union_visible_bitmaps, AttributeKind, AttributeSpec, BitmapRange, CompiledClaims, DefaultVisibility, PermissionIndex,
};
use crate::formats::roaring::TombstoneSet;
use crate::query::request::{Claim, Filter};
use crate::query::segment_reader::SegmentReader;
use crate::schema::index_schema::{self, FieldDefinition, IndexSchema, PermissionField};

struct FilterCheck {
   filter: Filter,
   column: Option<Arc<FastValueColumn>>,

   /// For keyword filters: this segment's string IDs of the filter's values.
   allowed_ids: Option<HashSet<u32>>,
}

/// Claim sets whose visibility bitsets each permission index keeps.
const MAX_CACHED_CLAIM_SETS: usize = 16;

/// What one set of claims can see in a segment, one bit per unit.
pub struct Visibility {
   documents: Vec<u8>,

   /// The access entries the claims can see, when the segment's bitmaps mark entries.
   entries: Option<Vec<u8>>,
}

fn has_bit(bits: &[u8], position: u32) -> bool {
   bits.get((position >> 3) as usize).is_some_and(|byte| byte & (1 << (position & 7)) != 0)
}

/// Mark each document that has a marked entry.
fn fold_entries(entries: &[u8], entry_map: &[u32]) -> Vec<u8> {
   let document_count = entry_map.len().saturating_sub(1);
   let mut documents = vec![0u8; document_count.div_ceil(8)];

   for document in 0..document_count {
      if (entry_map[document]..entry_map[document + 1]).any(|entry| has_bit(entries, entry)) {
         documents[document >> 3] |= 1 << (document & 7);
      }
   }

   documents
}

/// The visibility bitsets one permission index has produced, by claim set, oldest first.
/// The handle is weak, so the memo does not keep its index alive: when the index leaves
/// the cache and is parsed again, it is a new index and starts with no bitsets.
struct VisibilityMemo {
   index: Weak<PermissionIndex>,
   by_claims: VecDeque<(String, Arc<Visibility>)>,
}

/// Every permission index's memo, by the index's address.
fn get_visibility_memos() -> &'static Mutex<HashMap<usize, VisibilityMemo>> {
   static VISIBILITY: OnceLock<Mutex<HashMap<usize, VisibilityMemo>>> = OnceLock::new();

   VISIBILITY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_memos() -> std::sync::MutexGuard<'static, HashMap<usize, VisibilityMemo>> {
   get_visibility_memos().lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn get_memoized_visibility(index: &Arc<PermissionIndex>, key: &str) -> Option<Arc<Visibility>> {
   let memos = lock_memos();
   let memo = memos.get(&(Arc::as_ptr(index) as usize))?;

   if !std::ptr::eq(memo.index.as_ptr(), Arc::as_ptr(index)) || memo.index.strong_count() == 0 {
      return None;
   }

   memo.by_claims.iter().find(|(claims, _)| claims == key).map(|(_, visibility)| Arc::clone(visibility))
}

fn memoize_visibility(index: &Arc<PermissionIndex>, key: String, visibility: Arc<Visibility>) {
   let mut memos = lock_memos();
   let address = Arc::as_ptr(index) as usize;

   // Indexes that left the cache are gone for good; their memos go with them.
   memos.retain(|_, memo| memo.index.strong_count() > 0);

   let memo = memos.entry(address).or_insert_with(|| VisibilityMemo { index: Arc::downgrade(index), by_claims: VecDeque::new() });

   if !std::ptr::eq(memo.index.as_ptr(), Arc::as_ptr(index)) {
      *memo = VisibilityMemo { index: Arc::downgrade(index), by_claims: VecDeque::new() };
   }

   if memo.by_claims.iter().any(|(claims, _)| *claims == key) {
      return;
   }

   if memo.by_claims.len() >= MAX_CACHED_CLAIM_SETS {
      memo.by_claims.pop_front();
   }

   memo.by_claims.push_back((key, visibility));
}

fn get_claims_key(claims: &[Claim]) -> String {
   let mut claims: Vec<String> = claims.iter().map(|claim| serde_json::to_string(claim).unwrap_or_default()).collect();

   claims.sort();
   claims.join("\n")
}

/// Get one segment's visibility bitset for a set of claims: the union of the stored
/// bitmaps of every audience the claims satisfy (docs/formats/permissions.md). A worker
/// that happens to serve the same claims again on the same segment reuses the bitset,
/// since it depends on nothing else; nothing relies on that reuse. `compile` compiles the
/// claims, and runs only without such a bitset, because it hashes every string of the
/// segment's table.
async fn load_visibility(
   reader: &SegmentReader,
   index: &Arc<PermissionIndex>,
   claims: &[Claim],
   compile: impl FnOnce() -> CompiledClaims,
   default_visibility: DefaultVisibility,
   entry_map: Option<&[u32]>,
) -> Result<Arc<Visibility>> {
   let key = get_claims_key(claims);

   if let Some(cached) = get_memoized_visibility(index, &key) {
      return Ok(cached);
   }

   let claims = &compile();
   let listed = index.list_groups(claims, default_visibility);

   // Each range, in file order, flagged when it is the unlabeled bitmap rather than a
   // group of audiences.
   let mut ranges: Vec<(BitmapRange, bool)> = listed.groups.iter().map(|range| (*range, false)).collect();

   if let Some(unlabeled) = listed.unlabeled {
      ranges.push((unlabeled, true));
      ranges.sort_by_key(|(range, _)| range.offset);
   }

   let plain: Vec<BitmapRange> = ranges.iter().map(|(range, _)| *range).collect();
   let parts = reader.read_permission_groups(&plain).await?;

   let mut bitmaps: Vec<&[u8]> = Vec::new();

   for (bytes, (_, is_unlabeled)) in parts.iter().zip(ranges.iter()) {
      if *is_unlabeled {
         bitmaps.push(bytes);
      } else {
         bitmaps.extend(index.list_matching_bitmaps(bytes, claims)?);
      }
   }

   let unit_count = entry_map.and_then(|map| map.last().copied()).unwrap_or(reader.entry.doc_count);
   let units = union_visible_bitmaps(&bitmaps, unit_count)?;
   let visibility = Arc::new(match entry_map {
      Some(map) => Visibility { documents: fold_entries(&units, map), entries: Some(units) },
      None => Visibility { documents: units, entries: None },
   });

   memoize_visibility(index, key, Arc::clone(&visibility));
   Ok(visibility)
}

/// Bracket the document that owns a chunk at or after a starting document, in doubling
/// steps, so a chunk just past the start takes a step or two. Returns the lowest and
/// highest documents that can own the chunk.
fn gallop(first_chunk: &[u32], start: usize, chunk_ordinal: u32) -> (usize, usize) {
   let last_document = first_chunk.len().saturating_sub(2);
   let mut low = start;
   let mut step = 1;

   while start + step <= last_document {
      if first_chunk[start + step] > chunk_ordinal {
         return (low, start + step - 1);
      }

      low = start + step;
      step *= 2;
   }

   (low, last_document)
}

fn get_permission_field(schema: &IndexSchema) -> Option<&PermissionField> {
   schema.fields.values().find_map(|field| field.as_permission())
}

/// Group documents, given as (segment index, ordinal) pairs, by segment: each segment's
/// positions in the input, segments in index order.
pub fn group_by_segment(documents: &[(usize, u32)]) -> std::collections::BTreeMap<usize, Vec<usize>> {
   let mut groups: std::collections::BTreeMap<usize, Vec<usize>> = std::collections::BTreeMap::new();

   for (position, &(segment_index, _)) in documents.iter().enumerate() {
      groups.entry(segment_index).or_default().push(position);
   }

   groups
}

/// One segment's query-time state: its reader, and the visibility data that decides
/// whether each of its documents is eligible (docs/ranking.md#the-collector).
pub struct SegmentState {
   pub reader: Arc<SegmentReader>,

   tombstones: Arc<TombstoneSet>,
   filters: Vec<Arc<FilterCheck>>,

   /// The filters on entry fields, which one access entry must pass together with the
   /// claims.
   entry_filters: Vec<Arc<FilterCheck>>,

   chunk_map: Option<Arc<Vec<u32>>>,
   entry_map: Option<Arc<Vec<u32>>>,

   // 0 = not yet decided, 1 = eligible, 2 = not eligible. Atomics only so the state can
   // be shared; a query decides each verdict on one thread.
   verdicts: Vec<AtomicU8>,

   /// One bit per document: whether the caller may see it; absent without permissions.
   visibility: Option<Arc<Visibility>>,

   /// The documents a word list may hold, when the request's minimum limits them.
   word_matches: OnceLock<HashSet<u32>>,

   /// The document the last chunk lookup found.
   document_hint: AtomicU32,
}

/// A document's chunk ordinal range, for `get_chunk_range`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkRange {
   pub start: u32,
   pub end: u32,
}

impl SegmentState {
   /// Load a segment's visibility data for a request's filters and claims: filter
   /// columns, the permission payload and string table, and the chunk map. Callers run
   /// this in round 1.
   pub async fn load(
      reader: Arc<SegmentReader>,
      tombstones: Arc<TombstoneSet>,
      schema: &IndexSchema,
      filters: &[Filter],
      claims: &[Claim],
   ) -> Result<SegmentState> {
      let permission = get_permission_field(schema);
      let attributes = SegmentState::list_attributes(schema);

      let (entry_filters, filters): (Vec<&Filter>, Vec<&Filter>) = filters.iter().partition(|filter| schema.is_entry_field(filter.field()));

      let (filters, entry_filters, index, strings, chunk_map, entry_map) = futures::try_join!(
         try_join_all(filters.iter().map(|filter| SegmentState::load_filter(&reader, filter, schema))),
         try_join_all(entry_filters.iter().map(|filter| SegmentState::load_filter(&reader, filter, schema))),
         async {
            match permission {
               Some(_) => reader.get_permission_index(&attributes).await,
               None => Ok(None),
            }
         },
         async {
            match permission {
               Some(_) => reader.get_audience_strings().await,
               None => Ok(Arc::new(Vec::new())),
            }
         },
         reader.get_chunk_map(),
         reader.get_entry_map(),
      )?;

      let default_visibility = permission.map_or(DefaultVisibility::Public, |field| field.default_visibility.into());

      // Without its permission objects a segment cannot say who may see a document, and a
      // segment with no visibility shows every document.
      if permission.is_some() && index.is_none() {
         return Err(QuarryError::CorruptData(format!("segment {} has no permission objects", reader.entry.id)));
      }

      let compile = || compile_claims(claims, &attributes, &strings);
      let visibility = match &index {
         Some(index) => {
            Some(load_visibility(&reader, index, claims, compile, default_visibility, entry_map.as_ref().map(|map| map.as_slice())).await?)
         }
         None => None,
      };

      let verdicts = (0..reader.entry.doc_count).map(|_| AtomicU8::new(0)).collect();

      Ok(SegmentState {
         reader,
         tombstones,
         filters: filters.into_iter().map(Arc::new).collect(),
         entry_filters: entry_filters.into_iter().map(Arc::new).collect(),
         chunk_map,
         entry_map,
         verdicts,
         visibility,
         word_matches: OnceLock::new(),
         document_hint: AtomicU32::new(0),
      })
   }

   /// Derive the state of the same segment and request with more filters, as an extra word
   /// list has. It shares what this state loaded and loads only the columns of the new
   /// filters. A document that this state ruled out stays ruled out, because the filters
   /// only add conditions; every other document is decided again.
   pub async fn with_filters(&self, filters: &[Filter], schema: &IndexSchema) -> Result<SegmentState> {
      let loaded = try_join_all(filters.iter().map(|filter| SegmentState::load_filter(&self.reader, filter, schema))).await?;
      let (entry_filters, document_filters): (Vec<FilterCheck>, Vec<FilterCheck>) =
         loaded.into_iter().partition(|check| schema.is_entry_field(check.filter.field()));
      let with = |own: &[Arc<FilterCheck>], more: Vec<FilterCheck>| own.iter().cloned().chain(more.into_iter().map(Arc::new)).collect();
      let carry = |verdict: &AtomicU8| AtomicU8::new(if verdict.load(Ordering::Relaxed) == 2 { 2 } else { 0 });

      Ok(SegmentState {
         reader: self.reader.clone(),
         tombstones: self.tombstones.clone(),
         filters: with(&self.filters, document_filters),
         entry_filters: with(&self.entry_filters, entry_filters),
         chunk_map: self.chunk_map.clone(),
         entry_map: self.entry_map.clone(),
         verdicts: self.verdicts.iter().map(carry).collect(),
         visibility: self.visibility.clone(),
         word_matches: self.word_matches.clone(),
         document_hint: AtomicU32::new(0),
      })
   }

   /// List the schema's permission attributes, or none when it has no permission field.
   pub fn list_attributes(schema: &IndexSchema) -> Vec<AttributeSpec> {
      let Some(permission) = get_permission_field(schema) else {
         return Vec::new();
      };

      permission
         .attributes
         .iter()
         .map(|(name, spec)| AttributeSpec {
            name: name.clone(),
            id: spec.id,
            kind: match spec.kind {
               index_schema::AttributeKind::Exact => AttributeKind::Exact,
               index_schema::AttributeKind::AnyOf => AttributeKind::AnyOf,
            },
         })
         .collect()
   }

   async fn load_filter(reader: &SegmentReader, filter: &Filter, schema: &IndexSchema) -> Result<FilterCheck> {
      let field_name = filter.field();
      let declared = schema.fields.get(field_name).and_then(FieldDefinition::fast_value_kind);

      let Some(kind) = declared.or(schema.is_entry_field(field_name).then_some(FastValueKind::Keyword)) else {
         return Err(QuarryError::InvalidRequest(format!("filter field must be a fast field: {}", field_name)));
      };

      let column = reader.get_fast_column(field_name, kind).await?;

      if filter.is_numeric() {
         return Ok(FilterCheck { filter: filter.clone(), column, allowed_ids: None });
      }

      let strings = match column {
         Some(_) => reader.get_keyword_strings(field_name).await?,
         None => Arc::new(Vec::new()),
      };

      let wanted: HashSet<&str> = match filter {
         Filter::AnyOf { values, .. } | Filter::NoneOf { values, .. } => values.iter().map(String::as_str).collect(),
         _ => HashSet::new(),
      };

      let selected = strings.iter().enumerate().filter(|(_, value)| SegmentState::selects(filter, &wanted, value));
      let allowed_ids = selected.map(|(id, _)| id as u32).collect();

      Ok(FilterCheck { filter: filter.clone(), column, allowed_ids: Some(allowed_ids) })
   }

   /// Decide whether a document is eligible: not tombstoned, passing every filter, visible
   /// to the caller, and not ruled out by a word rule.
   pub fn is_eligible(&self, ordinal: u32) -> bool {
      let cached = self.verdicts[ordinal as usize].load(Ordering::Relaxed);

      if cached != 0 {
         return cached == 1;
      }

      let verdict = !self.tombstones.has(ordinal)
         && self.filters.iter().all(|check| SegmentState::passes(check, ordinal))
         && self.is_visible(ordinal)
         && (self.entry_filters.is_empty() || self.list_matched_units(ordinal).next().is_some());

      self.verdicts[ordinal as usize].store(if verdict { 1 } else { 2 }, Ordering::Relaxed);
      verdict
   }

   /// Limit this request's word lists to these documents.
   pub fn set_word_matches(&self, documents: HashSet<u32>) {
      let _ = self.word_matches.set(documents);
   }

   /// Whether a word list may hold this document: eligible, and among the word matches if
   /// the request limits them.
   pub fn is_word_eligible(&self, ordinal: u32) -> bool {
      self.word_matches.get().is_none_or(|documents| documents.contains(&ordinal)) && self.is_eligible(ordinal)
   }

   /// Rule a document out for this request, whatever else would decide it.
   pub fn deny(&self, ordinal: u32) {
      self.verdicts[ordinal as usize].store(2, Ordering::Relaxed);
   }

   /// Say whether a document is already known to be ineligible, without deciding
   /// anything new: a verdict this request reached, a tombstone, or a visibility verdict
   /// another request with the same claims reached.
   pub fn is_known_ineligible(&self, ordinal: u32) -> bool {
      self.verdicts[ordinal as usize].load(Ordering::Relaxed) == 2 || !self.is_visible(ordinal) || self.tombstones.has(ordinal)
   }

   /// Find a chunk's document by binary search of the chunk map.
   pub fn get_document_of_chunk(&self, chunk_ordinal: u32) -> u32 {
      let Some(first_chunk) = self.chunk_map.as_deref() else {
         return chunk_ordinal;
      };

      // Postings arrive in ordinal order, so the last document found usually owns the
      // next chunk too, and a miss is usually just past it: search forward from there
      // in doubling steps, and from the start only when the chunk is before it.
      let hint = self.document_hint.load(Ordering::Relaxed) as usize;
      let last_document = first_chunk.len().saturating_sub(2);

      if first_chunk[hint] <= chunk_ordinal && chunk_ordinal < first_chunk[hint + 1] {
         return hint as u32;
      }

      let (mut low, mut high) =
         if first_chunk[hint] <= chunk_ordinal { gallop(first_chunk, hint, chunk_ordinal) } else { (0, last_document) };

      // The last document whose first chunk is at or before the chunk owns it;
      // documents without chunks share their successor's first chunk and sort
      // before it.
      while low < high {
         let middle = (low + high + 1) >> 1;

         if first_chunk[middle] <= chunk_ordinal {
            low = middle;
         } else {
            high = middle - 1;
         }
      }

      self.document_hint.store(low as u32, Ordering::Relaxed);
      low as u32
   }

   /// Get a document's chunk ordinal range: the first chunk ordinal and one past the
   /// last.
   pub fn get_chunk_range(&self, ordinal: u32) -> ChunkRange {
      match self.chunk_map.as_deref() {
         Some(first_chunk) => ChunkRange { start: first_chunk[ordinal as usize], end: first_chunk[ordinal as usize + 1] },
         None => ChunkRange { start: 0, end: 0 },
      }
   }

   /// The access entries, as the segment numbers them, through which the caller reaches a
   /// document: each one that the claims can see and that passes every entry filter. A
   /// segment whose bitmaps mark documents has none.
   fn list_matched_units(&self, ordinal: u32) -> impl Iterator<Item = u32> + '_ {
      let range = match self.entry_map.as_deref() {
         Some(map) => map[ordinal as usize]..map[ordinal as usize + 1],
         None => 0..0,
      };
      let visible = self.visibility.as_deref().and_then(|visibility| visibility.entries.as_deref());

      range
         .filter(move |&entry| visible.is_none_or(|visible| has_bit(visible, entry)))
         .filter(|&entry| self.entry_filters.iter().all(|check| SegmentState::passes(check, entry)))
   }

   /// The same entries by their place in the document's list, first is 0, or `None` when
   /// the index has no access entries.
   pub fn list_matched_entries(&self, ordinal: u32) -> Option<Vec<u32>> {
      let first = self.entry_map.as_deref()?[ordinal as usize];

      Some(self.list_matched_units(ordinal).map(|entry| entry - first).collect())
   }

   /// The distinct values an entry field's column holds over a document's matched
   /// entries, as string IDs.
   pub fn list_matched_keyword_ids(&self, column: &FastValueColumn, ordinal: u32) -> Result<Vec<u32>> {
      let mut ids = Vec::new();

      for entry in self.list_matched_units(ordinal) {
         ids.extend(column.keyword_ids(entry)?);
      }

      ids.sort_unstable();
      ids.dedup();
      Ok(ids)
   }

   #[inline]
   fn is_visible(&self, ordinal: u32) -> bool {
      match self.visibility.as_deref() {
         Some(visibility) => has_bit(&visibility.documents, ordinal),
         None => true,
      }
   }

   /// Whether a keyword filter names this value: one of its wanted values, or a value that
   /// starts with one of its prefixes.
   fn selects(filter: &Filter, wanted: &HashSet<&str>, value: &str) -> bool {
      match filter {
         Filter::StartsWith { prefixes, .. } => prefixes.iter().any(|prefix| value.starts_with(prefix.as_str())),
         _ => wanted.contains(value),
      }
   }

   /// Whether a document passes a keyword filter. A document whose values cannot be read
   /// fails, whichever way the filter points.
   fn passes_keyword(check: &FilterCheck, column: &FastValueColumn, ordinal: u32) -> bool {
      let Ok(ids) = column.keyword_ids(ordinal) else {
         return false;
      };
      let mut ids = ids.peekable();

      if ids.peek().is_none() {
         return check.filter.passes_missing();
      }

      let allowed = check.allowed_ids.as_ref();
      let holds = ids.any(|id| allowed.is_some_and(|allowed| allowed.contains(&id)));

      holds != matches!(check.filter, Filter::NoneOf { .. })
   }

   fn passes(check: &FilterCheck, ordinal: u32) -> bool {
      // A segment with no column holds no value.
      let Some(column) = &check.column else {
         return check.filter.passes_missing();
      };

      if !check.filter.is_numeric() {
         return SegmentState::passes_keyword(check, column, ordinal);
      }

      match column.get_number(ordinal) {
         Ok(Some(value)) => check.filter.keeps_number(value),
         Ok(None) => check.filter.passes_missing(),
         Err(_) => false,
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn gallop_brackets_the_owning_document() {
      // Documents 0..5 own chunks [0,2), [2,2), [2,5), [5,6), [6,9).
      let first_chunk = [0, 2, 2, 5, 6, 9];

      assert_eq!(gallop(&first_chunk, 0, 5), (2, 3));
      assert_eq!(gallop(&first_chunk, 0, 8), (4, 4));
      assert_eq!(gallop(&first_chunk, 3, 5), (3, 3));
   }

   #[tokio::test]
   async fn compiles_claims_only_without_a_memoized_visibility() {
      use serde_json::json;

      use crate::cache::lru_cache::LruCache;
      use crate::engine::{Engine, EngineOptions};
      use crate::manifest::manifest::{get_log_key, parse_manifest};
      use crate::producer::producer::Producer;
      use crate::query::segment_reader::{CachedObject, TieredStore};
      use crate::schema::index_schema::parse_index_schema;
      use crate::storage::blob_store::BlobStore;
      use crate::testing::memory_blob_store::MemoryBlobStore;

      let store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
      let schema = parse_index_schema(json!({ "fields": { "access": { "kind": "permission", "defaultVisibility": "none" } } })).unwrap();
      let mut transaction = Producer::new(store.clone()).begin_replace("test", Some(schema.clone()), Some(1)).await.unwrap();

      for (id, role) in [("a", "member"), ("b", "editor")] {
         transaction.upsert_value(&json!({ "id": id, "audiences": [ { "type": "role", "value": role } ] }), Some(1)).unwrap();
      }
      transaction.commit().await.unwrap();
      Engine::new(EngineOptions::new(store.clone(), store.clone())).build("test").await.unwrap();

      let manifest = parse_manifest(&store.get(&format!("indexes/test/{}", get_log_key(1)), None).await.unwrap()).unwrap();
      let entry = Arc::new(manifest.segments.into_iter().next().unwrap());
      let cache = Arc::new(LruCache::<CachedObject>::new(1 << 30));
      let reader = SegmentReader::new(Arc::new(TieredStore::with_one_tier(store)), "test", entry, cache, None);
      let attributes = SegmentState::list_attributes(&schema);
      let index = reader.get_permission_index(&attributes).await.unwrap().unwrap();
      let strings = reader.get_audience_strings().await.unwrap();
      let make_claims = |roles: &[&str]| -> Vec<Claim> {
         roles.iter().map(|role| serde_json::from_value(json!({ "type": "role", "value": role })).unwrap()).collect()
      };
      let load = async |roles: &[&str], is_memoized: bool| {
         let claims = make_claims(roles);
         let compile = || {
            assert!(!is_memoized, "compiled {:?} again", roles);
            compile_claims(&claims, &attributes, &strings)
         };

         load_visibility(&reader, &index, &claims, compile, DefaultVisibility::None, None).await.unwrap().documents.clone()
      };

      assert_eq!(load(&["member"], false).await, [0b01]);
      assert_eq!(load(&["member"], true).await, [0b01]);

      // Other claims do not get the bitset of the first ones, and the order does not matter.
      assert_eq!(load(&["member", "editor"], false).await, [0b11]);
      assert_eq!(load(&["editor", "member"], true).await, [0b11]);
      assert_eq!(load(&["guest"], false).await, [0]);
   }

   /// Compares verdicts and chunk lookups with a golden dump of the same requests over a
   /// real index. Set `QUARRY_STATE_GOLDEN` to the dumped JSON and
   /// `QUARRY_GOLDEN_DATA` to the index's data folder to run it.
   #[tokio::test]
   async fn matches_the_golden_state_on_a_real_index() {
      use crate::cache::lru_cache::LruCache;
      use crate::manifest::segment_entry::SegmentEntry;
      use crate::query::request::{normalize_request, SearchRequest};
      use crate::query::segment_reader::{CachedObject, TieredStore};
      use crate::schema::index_schema::parse_index_schema;
      use crate::storage::fs_blob_store::FsBlobStore;
      use serde_json::Value;

      let (Ok(golden), Ok(data)) = (std::env::var("QUARRY_STATE_GOLDEN"), std::env::var("QUARRY_GOLDEN_DATA")) else {
         return;
      };

      let golden: Value = serde_json::from_slice(&std::fs::read(golden).unwrap()).unwrap();
      let index = golden["index"].as_str().unwrap();
      let schema = parse_index_schema(golden["schema"].clone()).unwrap();
      let store = Arc::new(TieredStore::new(
         Arc::new(FsBlobStore::new(format!("{}/serving", data))),
         Arc::new(FsBlobStore::new(format!("{}/durable", data))),
      ));
      let cache = Arc::new(LruCache::<CachedObject>::new(1 << 30));
      let entries: Vec<Arc<SegmentEntry>> =
         golden["segments"].as_array().unwrap().iter().map(|raw| Arc::new(serde_json::from_value(raw.clone()).unwrap())).collect();

      for case in golden["cases"].as_array().unwrap() {
         let input: SearchRequest = serde_json::from_value(case["request"].clone()).unwrap();
         let request = normalize_request(&input, &schema).unwrap();
         let entry = entries.iter().find(|entry| entry.id == case["segment"].as_str().unwrap()).unwrap();
         let reader = Arc::new(SegmentReader::new(store.clone(), index, entry.clone(), cache.clone(), None));
         let tombstones = Arc::new(TombstoneSet::empty(entry.doc_count));
         let state = SegmentState::load(reader, tombstones, &schema, &request.filters, &request.claims).await.unwrap();
         let eligible: Vec<u32> = (0..entry.doc_count).filter(|&ordinal| state.is_eligible(ordinal)).collect();
         let known = (0..entry.doc_count).filter(|&ordinal| state.is_known_ineligible(ordinal)).count();
         let total = entry.chunk_count as i64;
         let step = (total / 997).max(1) as usize;
         let mut chunks: Vec<u32> = (0..total).step_by(step).map(|chunk| state.get_document_of_chunk(chunk as u32)).collect();

         for chunk in [total - 1, 0, 5, total / 3, (total / 3) + 1, 2, total - 2] {
            if chunk >= 0 && chunk < total {
               chunks.push(state.get_document_of_chunk(chunk as u32));
            }
         }

         let ranges: Vec<[u32; 2]> = [0, 1, 7, entry.doc_count - 1]
            .iter()
            .map(|&ordinal| {
               let range = state.get_chunk_range(ordinal);

               [range.start, range.end]
            })
            .collect();

         let label = format!("{} {}", case["segment"], case["request"]);
         let sum: u64 = eligible.iter().map(|&ordinal| ordinal as u64).sum();

         assert_eq!(eligible.len() as u64, case["eligible"].as_u64().unwrap(), "eligible {}", label);
         assert_eq!(sum, case["sum"].as_u64().unwrap(), "sum {}", label);
         assert_eq!(known as u64, case["known"].as_u64().unwrap(), "known {}", label);
         // Golden files written before the rename to "chunk" name the list `children`.
         let expected = case.get("chunks").unwrap_or(&case["children"]);

         assert_eq!(&serde_json::to_value(&chunks).unwrap(), expected, "chunks {}", label);
         assert_eq!(serde_json::to_value(&ranges).unwrap(), case["ranges"], "ranges {}", label);
      }
   }
}
