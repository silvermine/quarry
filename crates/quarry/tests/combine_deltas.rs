//! A builder that combines small deltas serves the same documents as one that does not,
//! after every epoch, and writes the segment that a direct write of the same documents
//! would be (docs/builder.md#combining-deltas).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use indexmap::IndexMap;
use serde_json::{json, Value};

use quarry::build::builder::{read_epoch, read_newest_epoch, BuildOutcome, BuildRecord, Builder, BuilderOptions, EpochSnapshot};
use quarry::build::claims::{create_claim, ClaimContext, ClaimKind, ClaimTarget};
use quarry::build::combine::HoldReason;
use quarry::build::delta::{ParentEpoch, ParentStatistics};
use quarry::build::merge::read_live_documents;
use quarry::build::segment_writer::{write_segment, CorpusStatistics, CorpusTerm, SegmentDocument, SegmentWriteOptions};
use quarry::build::settings::DEFAULT_SETTINGS;
use quarry::clock::Clock;
use quarry::engine::{Engine, EngineOptions};
use quarry::errors::{QuarryError, Result};
use quarry::gc::collect::{collect, CollectOptions};
use quarry::ids::ksuid::SystemRandom;
use quarry::manifest::manifest::{EpochKind, Manifest};
use quarry::manifest::segment_entry::{get_segment_entry_json, SegmentKind};
use quarry::producer::format::{encode_vector_value, parse_operation, Filter, ParsedOperation};
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::schema::index_schema::{parse_index_schema, IndexSchema};
use quarry::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListOptions, ListResult, PutResult};
use quarry::testing::fixed_clock::FixedClock;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const START: i64 = 1_790_000_000_000;
const SECOND: i64 = 1000;
const HOUR: i64 = 3600 * SECOND;
const DAY: i64 = 24 * HOUR;

/// How long the claim of a delta lasts, by default.
const LEASE: i64 = 900 * SECOND;

/// Every kind of field, so a combine moves each kind of data.
fn make_schema() -> IndexSchema {
   parse_index_schema(json!({
      "fields": {
         "title": {
            "kind": "text",
            "variants": {
               "exact": { "weight": 1.0, "exact": true, "positions": true, "spans": true },
               "pairs": { "weight": 1.0, "pairsOf": "exact", "commonShare": 0.3 },
            },
         },
         "body": { "kind": "text", "unit": "chunk", "variants": { "exact": { "weight": 1.0, "exact": true, "positions": true, "spans": true } } },
         "tag": { "kind": "keyword", "fast": true },
         "rank": { "kind": "number", "fast": true },
         "published": { "kind": "date", "fast": true },
         "whole": { "kind": "vector", "unit": "document", "dims": 32 },
         "passage": { "kind": "vector", "unit": "chunk", "dims": 32 },
         "access": { "kind": "permission", "defaultVisibility": "public", "entryFields": [ "shelf" ] },
      },
      "stored": [ "label" ],
   }))
   .unwrap()
}

/// One of several forms of document `id`, chosen by `form`.
fn make_document(id: usize, form: usize) -> Value {
   let vector = |salt: usize| -> Vec<f32> { (0..32).map(|k| ((id * 7 + form * 5 + salt * 3 + k * k) % 13) as f32 - 6.0).collect() };
   let title = ["storm".to_string(), format!("w{}", (id + form) % 5), "the".to_string(), format!("f{form}"), format!("x{id}")];
   let get_spans = |tokens: &[String]| -> Value {
      let mut start = 0;

      tokens
         .iter()
         .map(|token| {
            let span = json!([start, start + token.len()]);

            start += token.len() + 1;
            span
         })
         .collect()
   };
   let chunks: Vec<Value> = (0..(id + form) % 4)
      .map(|chunk| {
         let tokens = ["rain".to_string(), format!("b{}", (id + chunk + form) % 7)];

         json!({
            "key": format!("p{chunk}"),
            "anchor": format!("#p{chunk}"),
            "fields": { "body": { "exact": tokens } },
            "spans": { "body": { "exact": get_spans(&tokens) } },
            "vectors": { "passage": encode_vector_value(&vector(chunk)) },
         })
      })
      .collect();

   json!({
      "id": format!("d{id:03}"),
      "fields": {
         "title": { "exact": title },
         "tag": [ format!("t{}", (id + form) % 4) ],
         "rank": (id * 1000 + form) as f64,
         "published": format!("2020-01-{:02}", (id + form) % 28 + 1),
      },
      "spans": { "title": { "exact": get_spans(&title) } },
      "vectors": { "whole": encode_vector_value(&vector(9)) },
      "chunks": chunks,
      "stored": { "label": format!("L{id}-{form}") },
      "entries": [ { "audiences": [ { "type": "role", "value": "reader" } ], "fields": { "shelf": [ format!("s{}", form % 3) ] } } ],
   })
}

/// Run a future for each input at once, each on a thread of its own.
fn run_on_threads<I: Send, T: Send, F: Future<Output = T>>(inputs: impl IntoIterator<Item = I>, run: impl Fn(I) -> F + Sync) -> Vec<T> {
   let run = &run;

   std::thread::scope(|scope| {
      let threads: Vec<_> = inputs
         .into_iter()
         .map(|input| scope.spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(run(input))))
         .collect();

      threads.into_iter().map(|thread| thread.join().unwrap()).collect()
   })
}

/// The durable tier of a builder that loses an epoch: the builder stops for longer than
/// its lease just before it creates the log entry, and a rival commits the same epoch.
struct RacedStore {
   inner: Arc<MemoryBlobStore>,
   rival: Index,
   is_armed: AtomicBool,
}

#[async_trait]
impl BlobStore for RacedStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      self.inner.get(key, range).await
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      self.inner.head(key).await
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      self.inner.list(prefix, options).await
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      if key.contains("/log/") && self.is_armed.swap(false, Ordering::SeqCst) {
         // A build's future cannot be sent between threads, so it runs on one of its own.
         self.rival.clock.advance(HOUR);
         run_on_threads([&self.rival], |rival| async { assert_eq!(rival.build().await[0].outcome, BuildOutcome::Committed) });
      }

      self.inner.put_if_absent(key, body, crc64nvme).await
   }
}

/// An index, and how its builder runs.
#[derive(Clone)]
struct Index {
   clock: Arc<FixedClock>,
   durable: Arc<MemoryBlobStore>,
   serving: Arc<MemoryBlobStore>,
   is_combining: bool,
   is_bundling: bool,
}

impl Index {
   fn new(clock: &Arc<FixedClock>, is_combining: bool) -> Index {
      let make_store = || Arc::new(MemoryBlobStore::with_storage_time(clock.clone()));

      Index { clock: clock.clone(), durable: make_store(), serving: make_store(), is_combining, is_bundling: false }
   }

   fn make_builder(&self, durable: Arc<dyn BlobStore>) -> Builder {
      Builder::new(BuilderOptions {
         clock: Some(self.clock.clone()),
         combine_deltas: self.is_combining,
         bundle_columns: self.is_bundling,
         ..BuilderOptions::new(durable, self.serving.clone())
      })
   }

   async fn build(&self) -> Vec<BuildRecord> {
      self.make_builder(self.durable.clone()).build("test").await.unwrap()
   }

   /// Build an epoch that a rival commits first, then build again.
   async fn build_with_lost_commit(&self) -> Vec<BuildRecord> {
      let raced = RacedStore { inner: self.durable.clone(), rival: self.clone(), is_armed: AtomicBool::new(true) };
      let mut records = self.make_builder(Arc::new(raced)).build("test").await.unwrap();

      records.extend(self.build().await);
      records
   }

   fn make_producer(&self) -> Producer {
      Producer::with_sources(self.durable.clone(), self.clock.clone(), Arc::new(SystemRandom))
   }

   /// Copy the producers' files of another index, so both have the same transactions.
   async fn copy_changes(&self, other: &Index) {
      for key in other.durable.list_keys().into_iter().filter(|key| key.starts_with("changes/")) {
         self.durable.copy_if_absent(other.durable.as_ref(), &key).await.unwrap();
      }
   }

   async fn read_newest(&self) -> EpochSnapshot {
      read_newest_epoch(self.durable.as_ref(), "test").await.unwrap().unwrap()
   }

   /// Every live document of an epoch, whole, by ID; panics when one is there twice.
   async fn list_live(&self, epoch: u64) -> BTreeMap<String, String> {
      let snapshot = read_epoch(self.durable.as_ref(), "test", epoch).await.unwrap();
      let parent = ParentEpoch::load(self.durable.clone(), "test", snapshot.manifest.clone()).await.unwrap();
      let mut live = BTreeMap::new();
      let mut ord_base = 0;

      for (index, segment) in snapshot.manifest.segments.iter().enumerate() {
         assert_eq!(segment.ord_base, ord_base, "epoch {epoch} has a gap or an overlap in its ordinals");
         ord_base += segment.doc_count;

         for (_, document) in read_live_documents(&parent, &snapshot, index).await.unwrap() {
            let whole = format!("{document:?}");

            assert!(live.insert(document.id.clone(), whole).is_none(), "epoch {epoch} has {} twice", document.id);
         }
      }

      assert_eq!(snapshot.raw["stats"]["docCount"], json!(live.len()), "epoch {epoch} counts its documents wrong");
      live
   }

   /// What searches return, without scores: every match by a unique sort value, filtered
   /// matches, facets, and candidate counts.
   async fn list_results(&self) -> Vec<Value> {
      let requests = [
         json!({ "tokens": { "exact": [ "storm" ] }, "facets": [ { "field": "tag" }, { "field": "rank", "ranges": [ { "key": "low", "lt": 9000 } ] } ] }),
         json!({ "tokens": { "exact": [ "w1" ] }, "facets": [ { "field": "tag" } ] }),
         json!({ "tokens": { "exact": [ "storm" ] }, "filters": [ { "field": "tag", "anyOf": [ "t1", "t2" ] } ] }),
         json!({ "tokens": { "exact": [ "rain" ] }, "fields": [ "body" ] }),
      ];
      let mut results = Vec::new();

      for mut request in requests {
         request["sort"] = json!([ { "field": "rank" } ]);

         let response = self.search(request).await;
         let hits: Vec<Value> =
            response["hits"].as_array().unwrap().iter().map(|hit| json!([hit["id"], hit["sort"][0], hit["stored"]])).collect();

         results.push(json!({ "hits": hits, "candidates": response["candidates"], "facets": response["facets"] }));
      }

      results
   }

   async fn search(&self, mut request: Value) -> Value {
      request["index"] = json!("test");
      request["claims"] = json!([ { "type": "role", "value": "reader" } ]);
      request["k"] = json!(200);
      request["depth"] = json!(200);

      let engine =
         Engine::new(EngineOptions { clock: Some(self.clock.clone()), ..EngineOptions::new(self.durable.clone(), self.serving.clone()) });
      let request: SearchRequest = serde_json::from_value(request).unwrap();

      serde_json::to_value(engine.search(request).await.unwrap()).unwrap()
   }
}

fn is_combined(record: &BuildRecord) -> bool {
   record.combined.is_some()
}

/// Commit one transaction of document forms and deletes, a second after the last.
async fn write(index: &Index, upserts: &[(usize, usize)], deletes: &[usize]) {
   index.clock.advance(SECOND);

   let mut transaction = index.make_producer().begin("test").await.unwrap();

   for &(id, form) in upserts {
      transaction.upsert_value(&make_document(id, form), Some(form as u64)).unwrap();
   }

   for &id in deletes {
      transaction.delete(&format!("d{id:03}"), Some(9)).unwrap();
   }

   transaction.commit().await.unwrap();
}

/// Create the index with documents 0 to `count`, in form 0.
async fn replace(index: &Index, count: usize, settings: &[(&str, f64)]) {
   let settings: IndexMap<String, f64> = settings.iter().map(|&(name, value)| (name.to_string(), value)).collect();
   let mut transaction = index.make_producer().begin_replace("test", Some(make_schema()), Some(0)).await.unwrap();

   for id in 0..count {
      transaction.upsert_value(&make_document(id, 0), Some(0)).unwrap();
   }

   if !settings.is_empty() {
      transaction.set_settings(&settings).unwrap();
   }

   transaction.commit().await.unwrap();
}

/// The statistics of an epoch, with document frequencies from its base segments only.
struct BaseStatistics {
   manifest: Arc<Manifest>,
   bases: ParentEpoch,
}

#[async_trait]
impl CorpusStatistics for BaseStatistics {
   fn document_count(&self) -> u64 {
      self.manifest.stats.doc_count as u64
   }

   fn chunk_count(&self) -> u64 {
      self.manifest.stats.chunk_count as u64
   }

   fn get_average_length(&self, field_variant: &str) -> Option<f64> {
      self.manifest.stats.field_avg_len.get(field_variant).copied()
   }

   async fn get_document_frequencies(&self, terms: &[CorpusTerm<'_>]) -> Result<Vec<u64>> {
      ParentStatistics { parent: &self.bases, kept_segments: self.bases.readers.len() }.get_document_frequencies(terms).await
   }
}

#[tokio::test]
async fn a_combined_delta_is_the_segment_that_a_direct_write_of_its_documents_gives() {
   let clock = Arc::new(FixedClock::new(START));
   let index = Index::new(&clock, false);

   replace(&index, 40, &[("mergeDeltaBytesRatio", 2.0)]).await;
   index.build().await;

   // Documents of these deltas are replaced and deleted, before the combine and by it.

   for (upserts, deletes) in [(vec![(1, 1), (2, 1), (50, 1), (51, 1)], vec![3]), (vec![(1, 2), (52, 2), (53, 2)], vec![50])] {
      write(&index, &upserts, &deletes).await;
      index.build().await;
   }

   let parent = index.read_newest().await;

   write(&index, &[(52, 3), (4, 3), (60, 3)], &[51]).await;

   let records = Index { is_combining: true, ..index.clone() }.build().await;
   let newest = index.read_newest().await;
   let report = records[0].combined.clone().expect("the delta takes in the two before it");

   assert_eq!((report.segments, report.documents), (2, 3));
   assert_eq!(newest.manifest.kind, EpochKind::Delta);

   let [base, combined] = newest.manifest.segments.as_slice() else {
      panic!("the epoch has {} segments", newest.manifest.segments.len());
   };
   let expected_documents: Vec<SegmentDocument> = [(1, 2), (2, 1), (4, 3), (52, 3), (53, 2), (60, 3)]
      .into_iter()
      .map(|(id, form)| {
         let mut line = make_document(id, form);

         line["op"] = json!("upsert");
         line["version"] = json!(form);

         match parse_operation(&line, &newest.manifest.schema, None).unwrap() {
            ParsedOperation::Upsert { document, .. } => document,
            ParsedOperation::Delete { .. } => unreachable!(),
         }
      })
      .collect();
   let bases = Manifest { segments: vec![base.clone()], tombstones: None, ..(*parent.manifest).clone() };
   let bases = ParentEpoch::load(index.durable.clone(), "test", Arc::new(bases)).await.unwrap();
   let pair_words = bases.get_pair_words();
   let statistics = BaseStatistics { manifest: parent.manifest.clone(), bases };
   let expected = write_segment(
      &expected_documents,
      &SegmentWriteOptions {
         schema: &newest.manifest.schema,
         segment_id: &combined.id,
         kind: SegmentKind::Delta,
         ord_base: 40,
         term_key_salt: newest.manifest.term_key_salt,
         corpus: Some(&statistics),
         is_corpus_total: false,
         is_collision_fatal: false,
         pair_words: Some(&pair_words),
         bundle_columns: false,
      },
   )
   .await
   .unwrap();

   assert_eq!(
      newest.get_raw_segment(&combined.id).unwrap().to_string(),
      get_segment_entry_json(&expected.entry, Some(&expected.source)).unwrap().to_string()
   );

   for (key, bytes) in &expected.files {
      let written = index.durable.get(&format!("indexes/test/segments/{}/{key}", combined.id), None).await.unwrap();

      assert!(written == *bytes, "{key} differs");
   }
}

/// A durable tier on which no source rows can be read, as when a combine runs out of
/// memory: the build stops, and its claim stays.
struct NoSourceStore(Arc<MemoryBlobStore>);

#[async_trait]
impl BlobStore for NoSourceStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      match key.contains("/src/") {
         true => Err(QuarryError::Other("the process died".to_string())),
         false => self.0.get(key, range).await,
      }
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      self.0.head(key).await
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      self.0.list(prefix, options).await
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      self.0.put_if_absent(key, body, crc64nvme).await
   }
}

#[tokio::test]
async fn a_combine_that_fails_costs_one_lease_a_day_and_rejects_nothing() {
   let clock = Arc::new(FixedClock::new(START));
   let index = Index::new(&clock, true);
   let failing = index.make_builder(Arc::new(NoSourceStore(index.durable.clone())));

   // No merge is due, because that would fail too.
   replace(&index, 200, &[("mergeDeltaBytesRatio", 2.0), ("mergeDeltaCount", 64.0)]).await;
   index.build().await;
   write(&index, &[(300, 1)], &[]).await;
   index.build().await;

   let mut failures = Vec::new();

   for hour in 0..50 {
      write(&index, &[(301 + hour, 1)], &[]).await;

      if failing.build("test").await.is_err() {
         failures.push(clock.now());
         assert_eq!(failing.build("test").await.unwrap()[0].outcome, BuildOutcome::ClaimHeld);
         clock.advance(LEASE);

         let retry = failing.build("test").await.unwrap();

         assert_eq!((retry[0].outcome, retry[0].changes.upserts), (BuildOutcome::Committed, 1));
      }

      assert!(index.list_live(index.read_newest().await.epoch).await.contains_key(&format!("d{}", 301 + hour)));
      clock.advance(HOUR);
   }

   assert_eq!(failures.len(), 3, "failed at {failures:?}");
   assert!(failures.windows(2).all(|pair| pair[1] - pair[0] >= DAY), "failed at {failures:?}");
   assert!(!index.durable.list_keys().iter().any(|key| key.contains("/quarantine/")), "a good transaction was rejected");
}

#[tokio::test]
async fn combines_only_when_no_epoch_of_the_last_day_took_a_second_attempt() {
   let clock = Arc::new(FixedClock::new(START));
   let index = Index::new(&clock, true);

   replace(&index, 40, &[("mergeDeltaBytesRatio", 2.0)]).await;
   index.build().await;
   write(&index, &[(50, 1)], &[]).await;
   index.build().await;

   // Another builder claims epoch 3 and dies.
   let claims = ClaimContext {
      store: index.durable.as_ref(),
      clock: clock.as_ref(),
      random: &SystemRandom,
      settings: &DEFAULT_SETTINGS,
      builder_id: "build-z",
   };

   create_claim(&claims, "test", 3, 0, ClaimTarget::of(ClaimKind::Delta)).await.unwrap().unwrap();
   clock.advance(LEASE);

   for (wait, is_expected) in [(0, false), (HOUR, false), (DAY - HOUR, true)] {
      clock.advance(wait);

      let form = 1 + (wait / HOUR) as usize;

      write(&index, &[(51, form), (52, form)], &[]).await;

      let record = &index.build().await[0];
      let held_back = if is_expected { None } else { Some(HoldReason::SecondAttempt) };

      assert_eq!((is_combined(record), record.combine_held_back), (is_expected, held_back), "{} hours later", wait / HOUR);
   }
}

#[tokio::test]
async fn a_second_attempt_at_a_merge_holds_combines_back_too() {
   let clock = Arc::new(FixedClock::new(START));
   let index = Index::new(&clock, true);

   replace(&index, 40, &[("mergeDeltaBytesRatio", 2.0)]).await;
   index.build().await;
   write(&index, &[(51, 1)], &[]).await;

   let first = &index.build().await[0];

   assert_eq!((first.combined.as_ref(), first.combine_held_back), (None, None), "there was nothing to take");

   // A merge took a second attempt at an earlier epoch, so this build's own claim is a first.
   let claims = ClaimContext {
      store: index.durable.as_ref(),
      clock: clock.as_ref(),
      random: &SystemRandom,
      settings: &DEFAULT_SETTINGS,
      builder_id: "build-z",
   };

   create_claim(&claims, "test", 2, 1, ClaimTarget::of(ClaimKind::Merge)).await.unwrap().unwrap();
   write(&index, &[(50, 1)], &[]).await;
   assert_eq!(index.build().await[0].combine_held_back, Some(HoldReason::SecondAttempt));

   clock.advance(DAY);
   write(&index, &[(50, 2), (54, 1)], &[]).await;
   assert!(is_combined(&index.build().await[0]));
}

#[tokio::test]
async fn a_combine_that_failed_is_not_tried_again_after_its_claim_is_collected() {
   let clock = Arc::new(FixedClock::new(START));
   let index = Index::new(&clock, true);
   let failing = index.make_builder(Arc::new(NoSourceStore(index.durable.clone())));

   replace(&index, 40, &[("mergeDeltaBytesRatio", 2.0)]).await;
   index.build().await;
   write(&index, &[(51, 1)], &[]).await;
   index.build().await;
   write(&index, &[(50, 1)], &[]).await;
   assert!(failing.build("test").await.is_err());

   // No builder runs for a day, and the collector deletes the claim of the failed attempt.
   clock.advance(DAY + SECOND);

   let options = CollectOptions {
      durable: index.durable.as_ref(),
      serving: index.serving.as_ref(),
      has_one_tier: false,
      clock: clock.as_ref(),
      random: &SystemRandom,
      sweep_serving: false,
      local_roots: Vec::new(),
      trace_id: String::new(),
      mode: String::new(),
   };

   collect("test", &options).await.unwrap();
   assert!(!index.durable.list_keys().iter().any(|key| key.contains("/claims/")), "the claims are deleted");

   let records = failing.build("test").await.unwrap();

   assert_eq!((records[0].outcome, records[0].combine_held_back), (BuildOutcome::Committed, Some(HoldReason::OldTransaction)));
   assert!(index.list_live(index.read_newest().await.epoch).await.contains_key("d050"));
}

#[tokio::test]
async fn a_full_epoch_gives_up_its_newest_delta_whatever_its_size() {
   let index = Index::new(&Arc::new(FixedClock::new(START)), true);
   let list_forms = |ids: std::ops::Range<usize>| ids.map(|id| (id, 1)).collect::<Vec<_>>();

   replace(&index, 200, &[("mergeDeltaBytesRatio", 2.0)]).await;
   index.build().await;

   for ids in [300..340, 400..412] {
      write(&index, &list_forms(ids), &[]).await;
      assert!(!is_combined(&index.build().await[0]));
   }

   // The batch itself makes two deltas the most that the epoch can have.
   let mut transaction = index.make_producer().begin("test").await.unwrap();

   transaction.set_settings(&[("mergeDeltaCount".to_string(), 2.0)].into_iter().collect()).unwrap();
   transaction.upsert_value(&make_document(500, 1), None).unwrap();
   transaction.commit().await.unwrap();

   let records = index.build().await;
   let sizes: Vec<u32> = index.read_newest().await.manifest.segments.iter().map(|segment| segment.doc_count).collect();

   assert_eq!(records[0].combined.as_ref().map(|report| (report.segments, report.documents)), Some((1, 12)));
   assert_eq!(sizes, [200, 40, 13], "no merge was due");
}

#[tokio::test]
async fn a_delta_can_take_some_of_the_deltas_of_one_large_transaction() {
   let index = Index::new(&Arc::new(FixedClock::new(START)), true);
   let forms: Vec<(usize, usize)> = (100..1200).map(|id| (id, 1)).collect();

   replace(&index, 600, &[("mergeDeltaBytesRatio", 2.0), ("mergeTombstoneRatio", 0.9), ("maxOpsPerEpoch", 1000.0)]).await;
   index.build().await;
   write(&index, &forms, &[]).await;

   let options = BuilderOptions { clock: Some(index.clock.clone()), ..BuilderOptions::new(index.durable.clone(), index.serving.clone()) };

   Builder::new(BuilderOptions { max_segment_units: Some(2200), ..options }).build("test").await.unwrap();

   let large = index.read_newest().await;
   let mut expected = index.list_live(large.epoch).await;

   assert_eq!(large.manifest.segments.len(), 3, "the transaction wrote two deltas");

   // Documents of both deltas and of the base get new versions, and one of each is deleted.
   let batch: Vec<(usize, usize)> = (0..50).chain(200..250).chain(1100..1150).map(|id| (id, 2)).collect();

   write(&index, &batch, &[60, 260, 1160]).await;

   let records = index.build().await;
   let newest = index.read_newest().await;
   let live = index.list_live(newest.epoch).await;

   assert_eq!(records[0].combined.as_ref().map(|report| report.segments), Some(1));
   assert_eq!(
      newest.manifest.segments[..2].iter().map(|segment| &segment.id).collect::<Vec<_>>(),
      [&large.manifest.segments[0].id, &large.manifest.segments[1].id]
   );

   for id in ["d060", "d260", "d1160"] {
      assert!(expected.remove(id).is_some());
   }

   assert_eq!(live.keys().collect::<Vec<_>>(), expected.keys().collect::<Vec<_>>());

   for (id, document) in &live {
      let is_replaced = batch.iter().any(|&(number, _)| format!("d{number:03}") == *id);

      assert_eq!(*document != expected[id], is_replaced, "{id}");
   }
}

struct Random(u64);

impl Random {
   fn next(&mut self, limit: usize) -> usize {
      self.0 ^= self.0 << 13;
      self.0 ^= self.0 >> 7;
      self.0 ^= self.0 << 17;
      (self.0 % limit as u64) as usize
   }

   fn is_one_in(&mut self, count: usize) -> bool {
      self.next(count) == 0
   }
}

/// Commit a transaction of random changes: mostly a few new versions, some of them stale,
/// with ID deletes and filter deletes.
async fn write_random(index: &Index, random: &mut Random, step: usize) {
   let now = index.clock.now() as u64;
   let mut transaction = index.make_producer().begin("test").await.unwrap();
   let count = [1, 1, 1, 2, 3, 6][random.next(6)];
   let mut ids: Vec<usize> = (0..count).map(|_| random.next(60)).collect();
   let get_version = |random: &mut Random| if random.is_one_in(5) { now - (random.next(40) as u64 * HOUR as u64) } else { now };

   ids.sort_unstable();
   ids.dedup();

   for id in ids {
      let version = get_version(random);

      match random.is_one_in(5) {
         true => transaction.delete(&format!("d{id:03}"), Some(version)).unwrap(),
         false => transaction.upsert_value(&make_document(id, step), Some(version)).unwrap(),
      }
   }

   if random.is_one_in(12) {
      let version = get_version(random);

      transaction.delete_where(&[Filter::any_of("tag", [format!("t{}", random.next(4))])], Some(version)).unwrap();
   }

   transaction.commit().await.unwrap();
}

/// What one run of random changes did, so the test can tell that it reached every case.
#[derive(Default)]
struct Coverage {
   combines: usize,
   lost_combines: usize,
   rollbacks: usize,
   merges: [usize; 2],
}

async fn compare_random_run(seed: u64, steps: usize) -> Coverage {
   let mut random = Random(seed);
   let mut coverage = Coverage::default();
   let clock = Arc::new(FixedClock::new(START));

   // The columns of a delta are read from its bundle too when a combine or a merge takes it.
   let is_bundling = seed % 2 == 0;
   let indexes = [Index::new(&clock, false), Index { is_bundling, ..Index::new(&clock, true) }];
   let [plain, combining] = &indexes;

   // Each index's epoch after each step, because their merges come at different times.
   let mut history: Vec<[u64; 2]> = Vec::new();

   replace(plain, 40, &[("mergeDeltaBytesRatio", 2.0)]).await;

   for step in 1..=steps {
      let is_rollback = history.len() > 6 && random.is_one_in(15);
      let is_raced = random.is_one_in(8);
      let mut first_epochs = history.last().copied().unwrap_or_default().map(|epoch| epoch + 1);

      clock.advance(if random.is_one_in(5) { 25 * HOUR } else { SECOND * (1 + random.next(600) as i64) });

      if is_rollback {
         let target = history[history.len() - 2 - random.next(4)];

         coverage.rollbacks += 1;

         for (index, epoch) in indexes.iter().zip(target) {
            index.make_builder(index.durable.clone()).rollback("test", epoch).await.unwrap();
         }

         first_epochs = [u64::MAX; 2];
      }

      for _ in 0..(step > 1) as usize * (1 + random.next(2)) {
         write_random(plain, &mut random, step).await;
         clock.advance(SECOND);
      }

      combining.copy_changes(plain).await;

      let records = [plain.build().await, if is_raced { combining.build_with_lost_commit().await } else { combining.build().await }];

      for (merges, records) in coverage.merges.iter_mut().zip(&records) {
         *merges += records.iter().filter(|record| record.kind == Some(EpochKind::Merge)).count();
      }

      assert!(!records[0].iter().any(is_combined), "the option is off");
      assert!(records[1].iter().all(|record| record.changes.quarantined == 0), "a good transaction was rejected");
      coverage.combines += records[1].iter().filter(|record| is_combined(record) && record.outcome == BuildOutcome::Committed).count();
      coverage.lost_combines +=
         records[1].iter().filter(|record| is_combined(record) && record.outcome == BuildOutcome::CommitLost).count();

      let epochs = [plain.read_newest().await.epoch, combining.read_newest().await.epoch];
      let expected = plain.list_live(epochs[0]).await;

      assert_eq!(combining.list_live(epochs[1]).await, expected, "seed {seed}, step {step}");
      assert_eq!(combining.list_results().await, plain.list_results().await, "seed {seed}, step {step}");

      // A step's batch is one epoch, and any epoch after it is a merge.
      for epoch in first_epochs[1]..epochs[1] {
         assert_eq!(combining.list_live(epoch).await, expected, "seed {seed}, step {step}, epoch {epoch}");
      }

      history.push(epochs);
   }

   // One base each, from the same documents, measures every match the same. The fused score
   // of a hit is not compared: it ranks equal matches by their place in the segment.
   clock.advance(DAY);

   let mut last = plain.make_producer().begin("test").await.unwrap();

   last.set_settings(&[("mergeDeltaBytesRatio".to_string(), 0.05)].into_iter().collect()).unwrap();

   for id in 100..140 {
      last.upsert_value(&make_document(id, 1), None).unwrap();
   }

   last.commit().await.unwrap();
   combining.copy_changes(plain).await;

   let mut measures = Vec::new();

   for index in &indexes {
      index.build().await;
      assert_eq!(index.read_newest().await.manifest.segments.len(), 1, "the last merge leaves one base");

      let vector = json!([ { "field": "whole", "f32": encode_vector_value(&[0.5; 32]), "weight": 1.0, "floor": 0.0 } ]);
      let request = json!({ "tokens": { "exact": [ "storm", "w1", "f3", "rain" ] }, "vectors": vector, "matchDetails": {} });
      let response = index.search(request).await;
      let by_id: BTreeMap<String, String> =
         response["hits"].as_array().unwrap().iter().map(|hit| (hit["id"].to_string(), hit["matchDetails"].to_string())).collect();

      measures.push((response["matchDetails"].clone(), by_id));
   }

   assert!(measures[0].1.values().any(|details| details.contains("strength") && details.contains("whole")), "{:?}", measures[0]);
   assert_eq!(measures[0], measures[1]);
   coverage
}

#[test]
fn random_changes_give_the_same_index_with_combining_on_and_off() {
   let mut total = Coverage::default();

   for coverage in run_on_threads([11, 22, 33, 44], |seed| compare_random_run(seed, 60)) {
      total.combines += coverage.combines;
      total.lost_combines += coverage.lost_combines;
      total.rollbacks += coverage.rollbacks;
      total.merges = [total.merges[0] + coverage.merges[0], total.merges[1] + coverage.merges[1]];
   }

   assert!(total.combines >= 40, "only {} combines", total.combines);
   assert!(total.lost_combines >= 3, "only {} lost combines", total.lost_combines);
   assert!(total.rollbacks >= 8, "only {} rollbacks", total.rollbacks);
   assert!(total.merges[1] < total.merges[0], "combining does not save merges: {:?}", total.merges);
}
