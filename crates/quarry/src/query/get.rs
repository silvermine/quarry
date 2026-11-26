//! Get by ID: an epoch's eligible documents by ID, with their stored fields and versions
//! (docs/query.md#get-by-id).

use std::collections::HashSet;
use std::sync::Arc;

use futures::future::try_join_all;
use serde::{Serialize, Serializer};

use crate::errors::{QuarryError, Result};
use crate::formats::document_store::get_id_hash;
use crate::metrics::read_context::{run_with_read_stats, ReadStats};
use crate::query::request::{assert_claim_sizes, Claim};
use crate::query::search::{get_row_id, load_segments, read_row, EpochView, ReadCounts, SearchContext, StoredFields};
use crate::query::segment_state::SegmentState;

/// The most IDs one get takes, so that the work of one get stays bounded.
pub const MAX_GET_IDS: usize = 1_000;

/// One eligible document a get returns.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GetDocument {
   pub id: String,

   /// The document's version, serialized as a decimal string so 64-bit values survive
   /// JSON, as the document store keeps it.
   #[serde(serialize_with = "serialize_decimal")]
   pub version: u64,
   pub stored: StoredFields,

   /// The access entries the claims can see, each by its place in the document's entries,
   /// when the index has access entries.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub matched_entries: Option<Vec<u32>>,
}

/// What a get returns: the epoch it read, and the eligible documents among the IDs asked
/// for, in the order first asked; every other ID is absent.
#[derive(Debug, Clone, Serialize)]
pub struct GetResponse {
   pub index: String,
   pub epoch: u64,
   pub documents: Vec<GetDocument>,
   pub reads: ReadCounts,
}

fn serialize_decimal<S: Serializer>(value: &u64, serializer: S) -> std::result::Result<S::Ok, S::Error> {
   serializer.serialize_str(&value.to_string())
}

/// An eligible ID map entry whose hash matches an asked-for ID; its row confirms the ID,
/// since two IDs can share a hash.
#[derive(Debug, Clone, Copy)]
struct Match {
   wanted: usize,
   segment_index: usize,
   ordinal: u32,
   version: u64,
}

/// List the eligible entries whose hash matches each wanted ID, newest segment first, so
/// the first confirmed match per ID is the copy a search would pin.
async fn list_matches(segments: &[Arc<SegmentState>], ids: &[&str]) -> Result<Vec<Match>> {
   let maps = try_join_all(segments.iter().map(|segment| segment.reader.get_id_map())).await?;
   let hashes: Vec<u64> = ids.iter().map(|id| get_id_hash(id)).collect();

   let mut matches = Vec::new();

   for (wanted, hash) in hashes.iter().enumerate() {
      for segment_index in (0..segments.len()).rev() {
         let segment = &segments[segment_index];
         let eligible = maps[segment_index].list_by_hash(*hash).into_iter().filter(|entry| segment.is_eligible(entry.ordinal));

         matches.extend(eligible.map(|entry| Match { wanted, segment_index, ordinal: entry.ordinal, version: entry.version }));
      }
   }

   Ok(matches)
}

async fn get_in_scope(context: &SearchContext, view: &EpochView, ids: &[&str], claims: &[Claim]) -> Result<Vec<GetDocument>> {
   if ids.is_empty() {
      return Ok(Vec::new());
   }

   let segments = load_segments(context, view, &[], claims, None).await?;
   let matches = list_matches(&segments, ids).await?;

   // Row groups are cached as parsed objects, so matches that share a group share its
   // one read.
   let rows = try_join_all(matches.iter().map(|found| read_row(&segments, found.segment_index, found.ordinal))).await?;

   let mut found: Vec<Option<GetDocument>> = vec![None; ids.len()];

   for (candidate, row) in matches.iter().zip(rows) {
      let is_confirmed = found[candidate.wanted].is_none() && get_row_id(&row)? == ids[candidate.wanted];

      if !is_confirmed {
         continue;
      }

      let stored = view.schema.stored.iter().filter_map(|name| row.get(name).map(|value| (name.clone(), value.clone()))).collect();

      found[candidate.wanted] = Some(GetDocument {
         id: ids[candidate.wanted].to_string(),
         version: candidate.version,
         stored: StoredFields(stored),
         matched_entries: segments[candidate.segment_index].list_matched_entries(candidate.ordinal),
      });
   }

   Ok(found.into_iter().flatten().collect())
}

/// Get documents by ID from one epoch: each ID that exists, is not tombstoned, and is
/// visible to `claims` returns its stored fields and version; any other ID is absent, so
/// a caller cannot tell a document it may not see from one that does not exist.
pub async fn get_epoch(context: &SearchContext, view: &EpochView, ids: &[String], claims: &[Claim]) -> Result<GetResponse> {
   if ids.len() > MAX_GET_IDS {
      return Err(QuarryError::InvalidRequest(format!("a get takes at most {MAX_GET_IDS} IDs")));
   }

   assert_claim_sizes(claims)?;

   let mut seen = HashSet::with_capacity(ids.len());
   let distinct: Vec<&str> = ids.iter().map(String::as_str).filter(|id| seen.insert(*id)).collect();

   let stats = Arc::new(ReadStats::new());
   let documents = run_with_read_stats(stats.clone(), get_in_scope(context, view, &distinct, claims)).await?;

   Ok(GetResponse { index: view.index.clone(), epoch: view.epoch, documents, reads: ReadCounts::from_stats(&stats) })
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn versions_serialize_as_decimal_strings() {
      let document = GetDocument {
         id: "d1".to_string(),
         version: u64::MAX,
         stored: StoredFields(vec![("title".to_string(), serde_json::json!("T"))]),
         matched_entries: None,
      };

      assert_eq!(serde_json::to_string(&document).unwrap(), r#"{"id":"d1","version":"18446744073709551615","stored":{"title":"T"}}"#);
   }

   /// Checks gets against searches on a real index: every hit a search returns comes back
   /// from a get, in order, with the hit's stored fields, and unknown and repeated IDs
   /// change nothing. Set QUARRY_GOLDEN_DATA (the
   /// folder with `durable` and `serving`) and QUARRY_GOLDEN_REQUESTS (a JSON Lines file
   /// of `{ "request" }` objects).
   #[tokio::test]
   #[ignore]
   async fn gets_what_searches_return() {
      use crate::engine::{Engine, EngineOptions};
      use crate::query::request::SearchRequest;
      use crate::storage::blob_store::BlobStore;
      use crate::storage::fs_blob_store::FsBlobStore;
      use serde_json::Value;

      let data = std::env::var("QUARRY_GOLDEN_DATA").unwrap();
      let lines = std::fs::read_to_string(std::env::var("QUARRY_GOLDEN_REQUESTS").unwrap()).unwrap();
      let durable: Arc<dyn BlobStore> = Arc::new(FsBlobStore::new(format!("{data}/durable")));
      let serving: Arc<dyn BlobStore> = Arc::new(FsBlobStore::new(format!("{data}/serving")));
      let engine = Engine::new(EngineOptions::new(durable, serving));

      for line in lines.lines().take(50) {
         let request: Value = serde_json::from_str::<Value>(line).unwrap()["request"].clone();
         let search: SearchRequest = serde_json::from_value(request.clone()).unwrap();
         let index = search.index.clone();
         let response = engine.search(search).await.unwrap();
         let mut ids: Vec<String> = response.hits.iter().map(|hit| hit.id.clone()).collect();

         ids.push("no-such-document".to_string());
         ids.extend(ids.clone());

         let got = engine.get(&index, &ids, Some(response.epoch), None).await.unwrap();

         assert_eq!(got.epoch, response.epoch);
         assert_eq!(got.documents.len(), response.hits.len());

         for (document, hit) in got.documents.iter().zip(&response.hits) {
            assert_eq!(document.id, hit.id);
            assert_eq!(document.stored, hit.stored);
            assert!(document.version > 0);
         }
      }
   }
}
