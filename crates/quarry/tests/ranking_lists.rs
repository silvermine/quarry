//! End-to-end checks of how a request's filters and retrieval lists shape results, on a
//! small index built in memory.

use std::sync::Arc;

use base64::Engine as _;
use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const DIMS: usize = 32;

fn get_schema() -> Value {
   let vector = json!({ "kind": "vector", "unit": "document", "dims": DIMS });

   json!({
      "fields": {
         "title": {
            "kind": "text",
            "unit": "document",
            "variants": {
               "exact": { "weight": 1.0, "positions": true, "exact": true },
            },
         },
         "tag": { "kind": "keyword", "fast": true },
         "titleVector": vector,
         "contentVector": vector,
      },
      "stored": [ "title" ],
   })
}

/// A unit vector along one axis, or between two axes for a cosine of about 0.7 with each.
fn get_axis_vector(axes: &[usize]) -> Vec<f32> {
   let mut values = vec![0.0f32; DIMS];
   let size = 1.0 / (axes.len() as f32).sqrt();

   for axis in axes {
      values[*axis] = size;
   }
   values
}

fn encode(values: &[f32]) -> String {
   let bytes: Vec<u8> = values.iter().flat_map(|value| value.to_le_bytes()).collect();

   base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn make_document(id: &str, title: &str, tags: &[&str], title_axes: &[usize], content_axes: &[usize]) -> Value {
   let tokens: Vec<String> = title.split(' ').map(str::to_string).collect();

   json!({
      "id": id,
      "fields": { "title": { "exact": tokens }, "tag": tags },
      "vectors": { "titleVector": encode(&get_axis_vector(title_axes)), "contentVector": encode(&get_axis_vector(content_axes)) },
      "stored": { "title": title },
   })
}

async fn build_engine(documents: &[Value]) -> Engine {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable.clone());
   let schema = parse_index_schema(get_schema()).unwrap();
   let mut transaction = producer.begin_replace("test", Some(schema), Some(1)).await.unwrap();

   for document in documents {
      transaction.upsert_value(document, Some(1)).unwrap();
   }
   transaction.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable, serving));

   engine.build("test").await.unwrap();
   engine
}

async fn list_ids(engine: &Engine, request: Value) -> Vec<String> {
   let mut request = request;

   request["index"] = json!("test");

   let parsed: SearchRequest = serde_json::from_value(request).unwrap();
   let response = engine.search(parsed).await.unwrap();

   response.hits.iter().map(|hit| hit.id.clone()).collect()
}

#[tokio::test]
async fn none_of_keeps_documents_without_the_values_or_any_value() {
   let engine = build_engine(&[
      make_document("plain", "harbor", &[], &[0], &[0]),
      make_document("other", "harbor", &["keep"], &[0], &[0]),
      make_document("gone", "harbor", &["hide"], &[0], &[0]),
      make_document("both", "harbor", &["keep", "hide"], &[0], &[0]),
   ])
   .await;

   let mut ids =
      list_ids(&engine, json!({ "tokens": { "exact": [ "harbor" ] }, "filters": [ { "field": "tag", "noneOf": [ "hide" ] } ] })).await;

   ids.sort();
   assert_eq!(ids, vec!["other", "plain"]);
}

#[tokio::test]
async fn a_keyword_filter_takes_one_of_any_of_and_none_of() {
   let engine = build_engine(&[make_document("a", "harbor", &[], &[0], &[0])]).await;
   let both = json!({ "index": "test", "tokens": { "exact": [ "harbor" ] }, "filters": [ { "field": "tag", "anyOf": [ "x" ], "noneOf": [ "y" ] } ] });
   let parsed: SearchRequest = serde_json::from_value(both).unwrap();

   assert!(engine.search(parsed).await.is_err());
}
