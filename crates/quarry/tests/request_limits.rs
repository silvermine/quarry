//! A request over a size limit is refused before it does any work
//! (docs/query.md#request).

use std::sync::Arc;

use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

async fn build_engine() -> Engine {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let schema = parse_index_schema(json!({
      "fields": {
         "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0, "exact": true } } },
         "tag": { "kind": "keyword", "fast": true, "indexed": true },
         "access": { "kind": "permission", "defaultVisibility": "public" },
      },
   }))
   .unwrap();
   let producer = Producer::new(durable.clone());
   let mut transaction = producer.begin_replace("test", Some(schema), Some(1)).await.unwrap();

   transaction.upsert_value(&json!({ "id": "a", "fields": { "title": { "exact": [ "harbor" ] }, "tag": [ "x" ] } }), Some(1)).unwrap();
   transaction.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable, serving));

   engine.build("test").await.unwrap();
   engine
}

fn list_words(count: usize) -> Vec<String> {
   (0..count).map(|index| format!("w{index}")).collect()
}

async fn is_refused(engine: &Engine, change: Value) -> bool {
   let mut request = json!({ "index": "test", "tokens": { "exact": [ "harbor" ] }, "claims": [ { "type": "role", "value": "any" } ] });

   for (key, value) in change.as_object().unwrap() {
      request[key] = value.clone();
   }

   let message = match engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await {
      Ok(_) => return false,
      Err(err) => err.to_string(),
   };

   assert!(message.contains("invalid search request"), "{message}");
   true
}

#[tokio::test]
async fn a_request_at_each_limit_runs_and_one_over_is_refused() {
   let engine = build_engine().await;
   let long = "x".repeat(1_025);
   let claims = |count: usize| -> Value { (0..count).map(|index| json!({ "type": "role", "value": format!("r{index}") })).collect() };

   assert!(!is_refused(&engine, json!({ "tokens": { "exact": list_words(1_000) } })).await);
   assert!(!is_refused(&engine, json!({ "filters": [ { "field": "tag", "noneOf": list_words(10_000) } ] })).await);
   assert!(!is_refused(&engine, json!({ "claims": claims(10_000) })).await);
   assert!(
      !is_refused(&engine, json!({ "vectorOversample": 1_000, "vectorScanTarget": 10_000_000, "vectorRowsPerDocument": 1_000 })).await
   );

   let over = [
      json!({ "tokens": { "exact": list_words(1_001) } }),
      json!({ "tokens": { "exact": [ long ] } }),
      json!({ "required": { "exact": list_words(1_001) } }),
      json!({ "excluded": { "exact": list_words(1_001) } }),
      json!({ "requiredAny": vec![json!({ "exact": [ "harbor" ] }); 101] }),
      json!({ "requiredAny": [ {} ] }),
      json!({ "fields": [ "title", "title" ] }),
      json!({ "filters": vec![json!({ "field": "tag", "anyOf": [ "x" ] }); 101] }),
      json!({ "filters": [ { "field": "tag", "anyOf": list_words(10_001) } ] }),
      json!({ "filters": [ { "field": "tag", "startsWith": [ long ] } ] }),
      json!({ "keywordMatch": [ { "field": "tag", "anyOf": list_words(1_001), "weight": 1.0 } ] }),
      json!({ "pins": (0..1_001).map(|index| json!({ "id": format!("p{index}"), "rank": 1 })).collect::<Vec<_>>() }),
      json!({ "prefix": { "tokens": list_words(101) } }),
      json!({ "claims": claims(10_001) }),
      json!({ "claims": [ { "type": long, "value": "v" } ] }),
      json!({ "vectorOversample": 1_001 }),
      json!({ "vectorScanTarget": 10_000_001 }),
      json!({ "vectorRowsPerDocument": 1_001 }),
   ];

   for change in over {
      let name = change.as_object().unwrap().keys().next().unwrap().clone();

      assert!(is_refused(&engine, change).await, "a request over the limit of {name} ran");
   }
}

#[tokio::test]
async fn a_get_takes_a_limited_number_of_ids_and_claims() {
   let engine = build_engine().await;
   let ids = list_words(1_001);
   let claims = (0..10_001).map(|index| serde_json::from_value(json!({ "type": "role", "value": format!("r{index}") })).unwrap()).collect();

   assert!(engine.get("test", &ids[..1_000], None, None).await.is_ok());
   assert!(engine.get("test", &ids, None, None).await.is_err());
   assert!(engine.get("test", &ids[..1], None, Some(claims)).await.is_err());
}
