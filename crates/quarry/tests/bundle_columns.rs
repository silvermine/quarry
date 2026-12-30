//! A builder that bundles the columns of small deltas writes fewer objects, and queries
//! find the same documents (docs/formats/README.md#segment-metadata).

use std::sync::Arc;

use serde_json::{json, Value};

use quarry::build::builder::{read_newest_epoch, Builder, BuilderHost, BuilderOptions, FunctionHost, UnlimitedHost};
use quarry::engine::{Engine, EngineOptions};
use quarry::formats::segment_meta::MAX_BUNDLED_COLUMN_BYTES;
use quarry::manifest::segment_entry::SegmentEntry;
use quarry::producer::format::encode_vector_value;
use quarry::producer::producer::Producer;
use quarry::schema::index_schema::parse_index_schema;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const SCHEMA: &str = r#"{
   "fields": {
      "title": { "kind": "text", "variants": { "exact": { "weight": 1.0, "exact": true } } },
      "body": { "kind": "text", "unit": "chunk", "variants": { "exact": { "weight": 1.0, "exact": true } } },
      "tag": { "kind": "keyword", "fast": true },
      "rank": { "kind": "number", "fast": true },
      "passage": { "kind": "vector", "unit": "chunk", "dims": 32 }
   }
}"#;

struct Index {
   durable: Arc<MemoryBlobStore>,
   serving: Arc<MemoryBlobStore>,
   is_bundling: bool,
}

impl Index {
   /// An index of documents 0 to 29 in one base.
   async fn new(is_bundling: bool) -> Index {
      let index = Index { durable: Arc::new(MemoryBlobStore::new()), serving: Arc::new(MemoryBlobStore::new()), is_bundling };
      let schema = parse_index_schema(serde_json::from_str::<Value>(SCHEMA).unwrap()).unwrap();
      let mut transaction = Producer::new(index.durable.clone()).begin_replace("test", Some(schema), None).await.unwrap();

      for id in 0..30 {
         transaction.upsert_value(&make_document(id, "old"), None).unwrap();
      }

      transaction.commit().await.unwrap();
      index.build(UnlimitedHost).await;
      index
   }

   async fn build(&self, host: impl BuilderHost + 'static) {
      let options = BuilderOptions {
         bundle_columns: self.is_bundling,
         host: Some(Arc::new(host)),
         ..BuilderOptions::new(self.durable.clone(), self.serving.clone())
      };

      Builder::new(options).build("test").await.unwrap();
   }

   /// Write documents as one delta, and get its entry.
   async fn write_delta(&self, documents: &[Value]) -> SegmentEntry {
      let mut transaction = Producer::new(self.durable.clone()).begin("test").await.unwrap();

      for document in documents {
         transaction.upsert_value(document, None).unwrap();
      }

      transaction.commit().await.unwrap();
      self.build(FunctionHost::default()).await;
      self.list_segments().await.pop().unwrap()
   }

   async fn list_segments(&self) -> Vec<SegmentEntry> {
      read_newest_epoch(self.durable.as_ref(), "test").await.unwrap().unwrap().manifest.segments.clone()
   }

   /// A search that needs every column: a filter, facets, a sort, and vectors.
   async fn search(&self) -> Value {
      let vector = encode_vector_value(&[0.5; 32]);
      let request = json!({
         "index": "test",
         "tokens": { "exact": [ "storm" ] },
         "vectors": [ { "field": "passage", "f32": vector, "weight": 1.0, "floor": 0.0 } ],
         "filters": [ { "field": "tag", "anyOf": [ "old", "new" ] } ],
         "facets": [ { "field": "tag" } ],
         "sort": [ { "field": "rank" } ],
         "k": 100,
      });
      let engine = Engine::new(EngineOptions::new(self.durable.clone(), self.serving.clone()));
      let response = serde_json::to_value(engine.search(serde_json::from_value(request).unwrap()).await.unwrap()).unwrap();

      json!([response["hits"], response["facets"], response["candidates"]])
   }
}

fn make_document(id: usize, tag: &str) -> Value {
   let vector: Vec<f32> = (0..32).map(|k| ((id * 7 + k * k) % 13) as f32 - 6.0).collect();

   json!({
      "id": format!("d{id:05}"),
      "fields": { "title": { "exact": [ "storm" ] }, "tag": [ tag ], "rank": id as f64 },
      "chunks": [ { "key": "p", "fields": { "body": { "exact": [ "storm", "rain" ] } }, "vectors": { "passage": encode_vector_value(&vector) } } ],
   })
}

/// The fast columns, and their string tables, that are objects of their own.
fn list_columns(segment: &SegmentEntry) -> Vec<&str> {
   segment.objects.keys().map(String::as_str).filter(|key| key.starts_with("fast/")).collect()
}

const COLUMNS: [&str; 3] = ["fast/rank.bin", "fast/tag.bin", "fast/tag.strings.json"];

#[tokio::test]
async fn a_small_delta_has_its_columns_in_the_bundle_only_when_the_option_is_on() {
   let mut results = Vec::new();

   for is_bundling in [false, true] {
      let index = Index::new(is_bundling).await;
      let delta = index.write_delta(&[make_document(3, "new"), make_document(40, "new")]).await;
      let segments = index.list_segments().await;
      let mut columns = [list_columns(&segments[0]), list_columns(&delta)];

      columns.iter_mut().for_each(|columns| columns.sort_unstable());
      assert_eq!(columns, [COLUMNS.to_vec(), if is_bundling { Vec::new() } else { COLUMNS.to_vec() }]);
      results.push(index.search().await);
   }

   assert_eq!(results[0][0].as_array().unwrap().len(), 31);
   assert_eq!(results[0], results[1]);
}

#[tokio::test]
async fn columns_over_the_limit_stay_objects_of_their_own() {
   let index = Index::new(true).await;

   // The tags take a string table of just less than the limit, and of just more.
   for (length, is_bundled) in [(MAX_BUNDLED_COLUMN_BYTES - 1000, true), (MAX_BUNDLED_COLUMN_BYTES, false)] {
      let delta = index.write_delta(&[make_document(50, &"x".repeat(length))]).await;

      assert_eq!(list_columns(&delta).is_empty(), is_bundled, "a tag of {length} bytes");
   }
}
