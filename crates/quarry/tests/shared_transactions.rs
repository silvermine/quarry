//! A transaction that several writers share builds like a transaction of one process,
//! with the parts of the writers that its commit names and no others
//! (docs/producers.md#shared-transactions).

use std::sync::Arc;

use serde_json::json;

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::producer::{Producer, Status};
use quarry::schema::index_schema::{parse_index_schema, IndexSchema};
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

fn get_schema() -> IndexSchema {
   parse_index_schema(json!({
      "fields": {
         "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0, "exact": true } } },
         "access": { "kind": "permission", "defaultVisibility": "public" },
      },
   }))
   .unwrap()
}

fn get_document(id: &str) -> serde_json::Value {
   json!({ "id": id, "fields": { "title": { "exact": [ "harbor" ] } } })
}

async fn write_docs(producer: &Producer, begin: &str, ids: &[&str]) -> String {
   let mut writer = producer.join("test", begin).await.unwrap();

   for id in ids {
      writer.upsert_value(&get_document(id), Some(5)).unwrap();
   }

   writer.finish().await.unwrap().as_str().to_string()
}

async fn list_found(engine: &Engine, ids: &[&str]) -> Vec<String> {
   let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
   let response = engine.get("test", &ids, None, None).await.unwrap();

   response.documents.iter().map(|document| document.id.clone()).collect()
}

#[tokio::test]
async fn a_shared_replace_builds_the_documents_of_the_named_writers() {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable.clone()).with_compressed_parts(true);
   let begin = producer.begin_replace("test", Some(get_schema()), Some(1)).await.unwrap().share().await.unwrap();

   let first = write_docs(&producer, begin.as_str(), &["a", "b"]).await;
   let empty = write_docs(&producer, begin.as_str(), &[]).await;
   let second = write_docs(&producer, begin.as_str(), &["c"]).await;

   // A writer that failed, and that its batch ran again in place of, is not named.
   write_docs(&producer, begin.as_str(), &["lost"]).await;

   let commit = producer.commit_shared("test", begin.as_str(), &[first, empty, second]).await.unwrap();
   let engine = Engine::new(EngineOptions::new(durable, serving));

   engine.build("test").await.unwrap();

   assert!(matches!(producer.status("test", &commit).await.unwrap(), Status::Applied { .. }));
   assert_eq!(list_found(&engine, &["a", "b", "c", "lost"]).await, vec!["a", "b", "c"]);
}

#[tokio::test]
async fn shared_transactions_refuse_what_belongs_to_one_side() {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable);
   let mut started = producer.begin_replace("test", Some(get_schema()), Some(1)).await.unwrap();

   started.upsert_value(&get_document("a"), Some(5)).unwrap();
   assert!(started.share().await.is_err());

   let begin = producer.begin_replace("test", Some(get_schema()), Some(1)).await.unwrap().share().await.unwrap();
   let writer = producer.join("test", begin.as_str()).await.unwrap();

   assert!(writer.commit().await.is_err());

   let mut selecting = producer.join("test", begin.as_str()).await.unwrap();

   selecting.set_synonyms(None).unwrap();
   assert!(selecting.finish().await.is_err());

   let finished = write_docs(&producer, begin.as_str(), &["a"]).await;

   assert!(producer.commit_shared("test", begin.as_str(), &[finished.clone(), finished]).await.is_err());
   assert!(producer.commit_shared("test", begin.as_str(), &[begin.as_str().to_string()]).await.is_err());
   assert!(producer.join("test", "2Ia7Lk3oK0yJ6m1VnQx8pT5sRbE").await.is_err());
}
