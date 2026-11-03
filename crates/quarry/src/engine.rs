//! The engine: one entry point for every operation a host runs (docs/run-modes.md).
//! Searches and gets read through a memory cache that every index shares.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::IndexMap;

use crate::build::log::{get_index_prefix, list_all};
use crate::build::settings::get_effective_settings;
use crate::cache::lru_cache::LruCache;
use crate::clock::{Clock, SystemClock};
use crate::errors::{QuarryError, Result};
use crate::manifest::manifest::{get_epoch_from_log_key, get_log_key, parse_created_at_millis, parse_manifest};
use crate::query::get::{get_epoch, GetResponse};
use crate::query::request::{normalize_request, Claim, SearchRequest};
use crate::query::search::{search_epoch, EpochView, SearchContext, SearchResponse};
use crate::query::segment_reader::{CachedObject, TieredStore};
use crate::storage::blob_store::BlobStore;

const DEFAULT_CACHE_BYTES: u64 = 512 * 1024 * 1024;
const LIST_TIMEOUT: Duration = Duration::from_millis(2000);
const STALE_LIMIT_MILLIS: f64 = 15.0 * 60.0 * 1000.0;

/// What a host gives the engine. Build with `..EngineOptions::new(durable, serving)` and
/// set only what differs from the defaults.
pub struct EngineOptions {
   pub durable: Arc<dyn BlobStore>,
   pub serving: Arc<dyn BlobStore>,

   /// The memory cache's bound, shared by every index; 512 MiB when omitted.
   pub cache_bytes: Option<u64>,
}

impl EngineOptions {
   /// Options with every default.
   pub fn new(durable: Arc<dyn BlobStore>, serving: Arc<dyn BlobStore>) -> EngineOptions {
      EngineOptions { durable, serving, cache_bytes: None }
   }
}

#[derive(Debug, Clone, Copy)]
struct CachedEpoch {
   epoch: u64,
   confirmed_at: i64,
}

/// What a worker keeps of one epoch's manifest: its settings, for the refresh interval,
/// and the view queries read, built once rather than per query.
struct CachedManifest {
   settings: Option<IndexMap<String, f64>>,
   view: Arc<EpochView>,
}

/// The engine's entry points (docs/run-modes.md). Query workers keep each index's newest
/// epoch and its manifests in memory, re-listing the commit log at most once per refresh
/// interval (docs/query.md#reader-protocol).
pub struct Engine {
   durable: Arc<dyn BlobStore>,
   clock: Arc<dyn Clock>,
   context: SearchContext,
   epochs: Mutex<HashMap<String, CachedEpoch>>,
   manifests: Mutex<HashMap<String, Arc<CachedManifest>>>,
}

impl Engine {
   pub fn new(options: EngineOptions) -> Engine {
      Engine::with_clock(options, Arc::new(SystemClock))
   }

   /// Like `new`, with the clock that times the commit-log refresh, for tests.
   pub fn with_clock(options: EngineOptions, clock: Arc<dyn Clock>) -> Engine {
      let store = TieredStore::new(options.serving, options.durable.clone());
      let cache: LruCache<CachedObject> = LruCache::new(options.cache_bytes.unwrap_or(DEFAULT_CACHE_BYTES));

      Engine {
         durable: options.durable,
         clock,
         context: SearchContext { store: Arc::new(store), cache: Arc::new(cache) },
         epochs: Mutex::new(HashMap::new()),
         manifests: Mutex::new(HashMap::new()),
      }
   }

   /// Run one query (docs/query.md#request).
   pub async fn search(&self, request: SearchRequest) -> Result<SearchResponse> {
      let epoch = match request.epoch {
         Some(epoch) => epoch as u64,
         None => self.get_newest_epoch(&request.index).await?,
      };
      let manifest = self.get_manifest(&request.index, epoch).await?;
      let normalized = normalize_request(&request, &manifest.view.schema)?;

      search_epoch(&self.context, &manifest.view, normalized).await
   }

   /// Fetch documents by ID (docs/query.md#get-by-id): the stored fields and version of
   /// each ID eligible in the epoch, the newest when `epoch` is `None`, for `claims`.
   pub async fn get(&self, index_id: &str, ids: &[String], epoch: Option<u64>, claims: Option<Vec<Claim>>) -> Result<GetResponse> {
      let epoch = match epoch {
         Some(epoch) => epoch,
         None => self.get_newest_epoch(index_id).await?,
      };
      let manifest = self.get_manifest(index_id, epoch).await?;

      get_epoch(&self.context, &manifest.view, ids, claims.as_deref().unwrap_or(&[])).await
   }

   async fn get_newest_epoch(&self, index_id: &str) -> Result<u64> {
      let cached = lock(&self.epochs).get(index_id).copied();
      let now = self.clock.now();
      let cached_settings = cached.and_then(|cached| {
         lock(&self.manifests).get(&get_manifest_key(index_id, cached.epoch)).and_then(|manifest| manifest.settings.clone())
      });
      let refresh_millis = match cached {
         Some(_) => get_effective_settings(cached_settings.as_ref()).refresh_seconds * 1000.0,
         None => 0.0,
      };

      if let Some(cached) = cached.filter(|cached| ((now - cached.confirmed_at) as f64) < refresh_millis) {
         return Ok(cached.epoch);
      }

      match self.list_newest_epoch(index_id, cached).await {
         Ok(newest) => {
            lock(&self.epochs).insert(index_id.to_string(), CachedEpoch { epoch: newest, confirmed_at: now });
            Ok(newest)
         }
         Err(err) => {
            let is_listing_failure = !matches!(err, QuarryError::NotFound(_));
            let usable =
               cached.filter(|cached| is_listing_failure && ((now - cached.confirmed_at) as f64) < refresh_millis + STALE_LIMIT_MILLIS);

            usable.map(|cached| cached.epoch).ok_or(err)
         }
      }
   }

   async fn list_newest_epoch(&self, index_id: &str, cached: Option<CachedEpoch>) -> Result<u64> {
      let prefix = get_index_prefix(index_id);
      let log_prefix = format!("{prefix}log/");
      let start_after = cached.map(|cached| format!("{prefix}{}", get_log_key(cached.epoch)));
      let listing = tokio::time::timeout(LIST_TIMEOUT * 2, list_all(&*self.durable, &log_prefix, start_after.as_deref(), None))
         .await
         .map_err(|_| QuarryError::Other("timed out".to_string()))??;

      let listed = listing.entries.iter().map(|entry| get_epoch_from_log_key(&entry.key).unwrap_or(0));
      let newest = listed.fold(cached.map_or(0, |cached| cached.epoch), u64::max);

      if newest == 0 {
         return Err(QuarryError::NotFound(log_prefix));
      }

      Ok(newest)
   }

   async fn get_manifest(&self, index_id: &str, epoch: u64) -> Result<Arc<CachedManifest>> {
      let key = get_manifest_key(index_id, epoch);

      if let Some(cached) = lock(&self.manifests).get(&key) {
         return Ok(cached.clone());
      }

      let bytes = self.durable.get(&format!("{}{}", get_index_prefix(index_id), get_log_key(epoch)), None).await?;
      let manifest = parse_manifest(&bytes)?;

      let view = EpochView {
         created_at_millis: parse_created_at_millis(&manifest.created_at)?,
         index: manifest.index,
         epoch: manifest.epoch,
         schema: Arc::new(manifest.schema),
         segments: manifest.segments.into_iter().map(Arc::new).collect(),
         tombstones: manifest.tombstones.unwrap_or_default(),
         synonyms: manifest.synonyms,
         shared_dictionary: manifest.shared_dictionary,
      };
      let cached = Arc::new(CachedManifest { settings: manifest.settings, view: Arc::new(view) });

      lock(&self.manifests).insert(key, cached.clone());
      Ok(cached)
   }
}

fn get_manifest_key(index_id: &str, epoch: u64) -> String {
   format!("{index_id}:{epoch}")
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
   mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::query::request::{Filter, NormalizedRequest};
   use crate::schema::index_schema::{list_exact_variants, list_text_field_variants};
   use crate::storage::blob_store::{ByteRange, ListOptions};
   use crate::storage::fs_blob_store::FsBlobStore;
   use crate::synonyms::expand::SynonymIndex;
   use crate::synonyms::synonym_set::parse_synonym_set;
   use serde_json::{json, Value};
   use sha2::{Digest, Sha256};

   fn error_kind(err: &QuarryError) -> &'static str {
      match err {
         QuarryError::NotFound(_) => "NotFoundError",
         QuarryError::CorruptData(_) => "CorruptDataError",
         QuarryError::InvalidRequest(_) | QuarryError::TermKeyCollision(_) => "ValidationError",
         QuarryError::Other(_) => "Error",
      }
   }

   fn to_json(request: &NormalizedRequest) -> Value {
      let filters: Vec<Value> = request
         .filters
         .iter()
         .map(|filter| match filter {
            Filter::AnyOf { field, values } => {
               json!({ "kind": "anyOf", "field": field, "values": values })
            }
            Filter::Range { field, gt, gte, lt, lte } => {
               let mut value = json!({ "kind": "range", "field": field });

               for (name, bound) in [("gt", gt), ("gte", gte), ("lt", lt), ("lte", lte)] {
                  if let Some(bound) = bound {
                     value[name] = json!(bound);
                  }
               }
               value
            }
         })
         .collect();
      let phrase_mode = match request.phrase.mode {
         crate::schema::index_schema::PhraseMode::Adjacent => "adjacent",
         crate::schema::index_schema::PhraseMode::Proximity => "proximity",
      };
      let common_words = match request.common_words {
         crate::schema::index_schema::CommonWords::Score => "score",
         crate::schema::index_schema::CommonWords::Pairs => "pairs",
      };

      json!({
          "index": request.index,
          "epoch": request.epoch,
          "tokens": request.tokens,
          "exactTokens": request.exact_tokens,
          "fields": request.fields,
          "boosts": request.boosts,
          "vector": request.vector.as_ref().map(|vector| json!({ "field": vector.field, "values": vector.values.iter().map(|value| *value as f64).collect::<Vec<f64>>() })),
          "filters": filters,
          "claims": request.claims,
          "phrase": { "enabled": request.phrase.enabled, "window": request.phrase.window, "weight": request.phrase.weight, "mode": phrase_mode },
          "match": request.match_mode.as_str(),
          "commonWords": common_words,
          "commonWordsShare": request.common_words_share,
          "synonyms": { "enabled": request.synonyms.enabled, "weight": request.synonyms.weight, "maxExpansions": request.synonyms.max_expansions },
          "fusion": { "rrfK": request.fusion.rrf_k, "lexicalWeight": request.fusion.lexical_weight, "vectorWeight": request.fusion.vector_weight },
          "vectorScanTarget": request.vector_scan_target,
          "pins": request.pins.iter().map(|pin| json!({ "id": pin.id, "rank": pin.rank })).collect::<Vec<_>>(),
          "k": request.k,
          "from": request.from,
          "depth": request.depth,
      })
   }

   /// Dumps what the read side sees of a local index, for comparison with a golden dump
   /// of the same cases. Set QUARRY_GOLDEN_DATA (the folder with
   /// `durable` and `serving`), QUARRY_GOLDEN_CASES, and QUARRY_GOLDEN_OUT.
   #[tokio::test]
   #[ignore]
   async fn dumps_golden_view() {
      let data = std::env::var("QUARRY_GOLDEN_DATA").unwrap();
      let cases: Value = serde_json::from_slice(&std::fs::read(std::env::var("QUARRY_GOLDEN_CASES").unwrap()).unwrap()).unwrap();
      let durable: Arc<dyn BlobStore> = Arc::new(FsBlobStore::new(format!("{data}/durable")));
      let serving: Arc<dyn BlobStore> = Arc::new(FsBlobStore::new(format!("{data}/serving")));
      let store_for = |name: &Value| {
         if name == "durable" {
            durable.clone()
         } else {
            serving.clone()
         }
      };
      let mut out = json!({ "lists": [], "gets": [], "heads": [], "requests": [], "synonyms": [] });

      for case in cases["lists"].as_array().unwrap() {
         let store = store_for(&case["store"]);
         let mut pages = Vec::new();
         let mut start_after = case["startAfter"].as_str().map(str::to_string);

         loop {
            let options = ListOptions {
               start_after: start_after.clone(),
               delimiter: case["delimiter"].as_str().map(str::to_string),
               limit: case["limit"].as_u64().map(|limit| limit as usize),
            };
            let page = store.list(case["prefix"].as_str().unwrap(), options).await.unwrap();

            pages.push(json!({
                "entries": page.entries.iter().map(|entry| json!([entry.key, entry.last_modified])).collect::<Vec<_>>(),
                "prefixes": page.prefixes,
                "truncated": page.truncated,
                "nextStartAfter": page.next_start_after,
            }));

            if !page.truncated {
               break;
            }
            start_after = page.next_start_after;
         }

         out["lists"].as_array_mut().unwrap().push(json!(pages));
      }

      for case in cases["gets"].as_array().unwrap() {
         let range = case
            .get("range")
            .map(|range| ByteRange { offset: range["offset"].as_u64().unwrap(), length: range["length"].as_u64().unwrap() });
         let result = match store_for(&case["store"]).get(case["key"].as_str().unwrap(), range).await {
            Ok(bytes) => {
               json!({ "length": bytes.len(), "sha256": hex::encode(Sha256::digest(&bytes)) })
            }
            Err(err) => json!({ "error": error_kind(&err) }),
         };

         out["gets"].as_array_mut().unwrap().push(result);
      }

      for case in cases["heads"].as_array().unwrap() {
         let head = store_for(&case["store"]).head(case["key"].as_str().unwrap()).await.unwrap();
         let result =
            head.map_or(Value::Null, |head| json!({ "size": head.size, "crc64nvme": head.crc64nvme, "lastModified": head.last_modified }));

         out["heads"].as_array_mut().unwrap().push(result);
      }

      let engine = Engine::new(EngineOptions::new(durable.clone(), serving.clone()));
      let epoch = engine.get_newest_epoch("sample").await.unwrap();
      let cached = engine.get_manifest("sample", epoch).await.unwrap();
      let bytes = durable.get("indexes/sample/log/000000000001.json", None).await.unwrap();
      let manifest = parse_manifest(&bytes).unwrap();
      let view = &cached.view;

      let mut exact_variants: Vec<&String> = list_exact_variants(&view.schema).iter().collect();

      exact_variants.sort();
      out["newestEpoch"] = json!(epoch);
      out["missingEpoch"] = json!(engine.get_newest_epoch("nope").await.err().map_or("ok", |err| error_kind(&err)));
      out["manifest"] = json!({
          "index": view.index,
          "epoch": view.epoch,
          "createdAtMillis": view.created_at_millis,
          "segments": view.segments.iter().map(|segment| json!({
              "id": segment.id,
              "kind": if segment.kind == crate::manifest::segment_entry::SegmentKind::Base { "base" } else { "delta" },
              "ordBase": segment.ord_base,
              "docCount": segment.doc_count,
              "childCount": segment.child_count,
              "impactScale": segment.impact_scale,
              "objects": segment.objects.len(),
              "postings": segment.postings.len(),
              "vectors": segment.vectors.keys().collect::<Vec<_>>(),
              "pairWords": segment.pair_words.as_ref().map(|words| words.keys().collect::<Vec<_>>()).unwrap_or_default(),
              "meta": segment.meta,
          })).collect::<Vec<_>>(),
          "textVariants": list_text_field_variants(&view.schema),
          "exactVariants": exact_variants,
          "fields": view.schema.fields.keys().collect::<Vec<_>>(),
          "refreshSeconds": get_effective_settings(cached.settings.as_ref()).refresh_seconds,
          "docCount": manifest.stats.doc_count,
          "fieldAvgLen": manifest.stats.field_avg_len,
          "tombstones": view.tombstones.len(),
          "sharedDictionary": view.shared_dictionary.as_ref().map(|shared| shared.segments.len()),
          "objects": manifest.objects.len(),
      });

      for case in cases["requests"].as_array().unwrap() {
         let parsed: std::result::Result<SearchRequest, _> = serde_json::from_value(case.clone());
         let result = match parsed {
            Ok(request) => match normalize_request(&request, &view.schema) {
               Ok(normalized) => to_json(&normalized),
               Err(err) => json!({ "error": error_kind(&err) }),
            },
            Err(_) => json!({ "error": "ValidationError" }),
         };

         out["requests"].as_array_mut().unwrap().push(result);
      }

      let set = parse_synonym_set(&serde_json::to_vec(&cases["synonyms"]["set"]).unwrap()).unwrap();
      let index = SynonymIndex::new(&set);

      for query in cases["synonyms"]["queries"].as_array().unwrap() {
         let tokens: Vec<String> = serde_json::from_value(query["tokens"].clone()).unwrap();
         let terms = index.expand(query["variant"].as_str().unwrap(), &tokens, query["max"].as_u64().unwrap() as usize);
         let terms: Vec<Value> =
            terms.iter().map(|term| json!({ "token": term.token, "sequence": term.sequence, "origin": term.origin })).collect();

         out["synonyms"].as_array_mut().unwrap().push(json!(terms));
      }

      std::fs::write(std::env::var("QUARRY_GOLDEN_OUT").unwrap(), serde_json::to_vec_pretty(&out).unwrap()).unwrap();
   }
}
