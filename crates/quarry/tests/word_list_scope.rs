//! `wordList.scope` decides which documents the word lists count (docs/schema.md#word-lists):
//! those that `wordList.claims` can see, or every document.

use std::sync::Arc;

use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::query::search::SearchResponse;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

fn get_schema(word_list: Value) -> Value {
   json!({
      "fields": {
         "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0, "exact": true } } },
         "access": { "kind": "permission", "defaultVisibility": "none", "entryFields": [ "shelf" ] },
      },
      "wordList": word_list,
   })
}

fn make_document(id: &str, title: &str, shelf: &str, role: &str) -> Value {
   let tokens: Vec<&str> = title.split(' ').collect();
   let entry = json!({ "audiences": [ { "type": "role", "value": role } ], "fields": { "shelf": [ shelf ] } });

   json!({ "id": id, "fields": { "title": { "exact": tokens } }, "entries": [ entry ] })
}

async fn build_engine(word_list: Value) -> Engine {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable.clone());
   let schema = parse_index_schema(get_schema(word_list)).unwrap();
   let mut transaction = producer.begin_replace("test", Some(schema), Some(1)).await.unwrap();

   transaction.upsert_value(&make_document("open", "harbor maps", "main", "member"), Some(1)).unwrap();
   transaction.upsert_value(&make_document("closed", "harbor marks", "staff", "editor"), Some(1)).unwrap();
   transaction.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable, serving));

   engine.build("test").await.unwrap();
   engine
}

/// Search as a member for the words that start with "mar", in every shelf or in one.
async fn expand(engine: &Engine, shelf: Option<&str>) -> SearchResponse {
   let filters: Vec<Value> = shelf.iter().map(|shelf| json!({ "field": "shelf", "anyOf": [ shelf ] })).collect();
   let request = json!({
      "index": "test",
      "tokens": { "exact": [ "mar" ] },
      "prefix": { "tokens": [ "mar" ] },
      "claims": [ { "type": "role", "value": "member" } ],
      "filters": filters,
   });

   engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await.unwrap()
}

#[tokio::test]
async fn the_claims_scope_lists_only_words_its_claims_can_see() {
   let engine =
      build_engine(json!({ "variants": [ "exact" ], "claims": [ { "type": "role", "value": "member" } ], "facets": [ "shelf" ] })).await;

   assert!(expand(&engine, None).await.rewrites.is_empty());
}

#[tokio::test]
async fn the_all_scope_lists_the_words_of_every_document() {
   let engine = build_engine(json!({ "variants": [ "exact" ], "scope": "all", "facets": [ "shelf" ] })).await;
   let response = expand(&engine, None).await;

   // The word of the document that a member cannot see is offered, but the document is not.
   assert_eq!(response.rewrites[0].replacement, vec!["marks"]);
   assert!(response.hits.is_empty());
   assert_eq!(expand(&engine, Some("staff")).await.rewrites[0].replacement, vec!["marks"]);
   assert!(expand(&engine, Some("main")).await.rewrites.is_empty());
}

#[test]
fn the_all_scope_takes_no_claims() {
   let claims = json!([ { "type": "role", "value": "member" } ]);

   assert!(parse_index_schema(get_schema(json!({ "variants": [ "exact" ], "scope": "all" }))).is_ok());
   assert!(parse_index_schema(get_schema(json!({ "variants": [ "exact" ], "scope": "claims", "claims": claims.clone() }))).is_ok());
   assert!(parse_index_schema(get_schema(json!({ "variants": [ "exact" ], "scope": "all", "claims": claims }))).is_err());
   assert!(parse_index_schema(get_schema(json!({ "variants": [ "exact" ], "scope": "some" }))).is_err());
}
