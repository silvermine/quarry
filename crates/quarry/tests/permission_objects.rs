//! A segment of an index with a permission field must name its permission objects. A
//! manifest that does not is refused, and never read as "every document is visible".

use std::sync::Arc;

use bytes::Bytes;
use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::errors::QuarryError;
use quarry::formats::crc64nvme::crc64nvme_base64;
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::{BlobStore, ListOptions};
use quarry::testing::memory_blob_store::MemoryBlobStore;

fn make_stores() -> (Arc<dyn BlobStore>, Arc<dyn BlobStore>) {
   (Arc::new(MemoryBlobStore::new()), Arc::new(MemoryBlobStore::new()))
}

/// Copy a store, with the `audiences` reference taken out of each segment of each manifest.
async fn copy_without_audiences(from: &dyn BlobStore, to: &dyn BlobStore) {
   let listed = from.list("indexes/", ListOptions::default()).await.unwrap();

   assert!(!listed.truncated);

   for entry in listed.entries {
      let mut body = from.get(&entry.key, None).await.unwrap();

      if entry.key.contains("/log/") {
         let mut manifest: Value = serde_json::from_slice(&body).unwrap();

         for segment in manifest["segments"].as_array_mut().into_iter().flatten() {
            segment.as_object_mut().unwrap().remove("audiences");
         }
         body = Bytes::from(serde_json::to_vec(&manifest).unwrap());
      }

      to.put_if_absent(&entry.key, body.clone(), &crc64nvme_base64(&body)).await.unwrap();
   }
}

#[tokio::test]
async fn a_segment_with_no_permission_objects_is_refused() {
   let (durable, serving) = make_stores();
   let schema = parse_index_schema(json!({
      "fields": {
         "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0, "exact": true } } },
         "access": { "kind": "permission", "defaultVisibility": "none" },
      },
   }))
   .unwrap();
   let producer = Producer::new(durable.clone());
   let mut transaction = producer.begin_replace("test", Some(schema), Some(1)).await.unwrap();
   let document =
      json!({ "id": "a", "fields": { "title": { "exact": [ "harbor" ] } }, "audiences": [ { "type": "role", "value": "editor" } ] });

   transaction.upsert_value(&document, Some(1)).unwrap();
   transaction.commit().await.unwrap();
   Engine::new(EngineOptions::new(durable.clone(), serving.clone())).build("test").await.unwrap();

   let (bad_durable, bad_serving) = make_stores();

   copy_without_audiences(durable.as_ref(), bad_durable.as_ref()).await;
   copy_without_audiences(serving.as_ref(), bad_serving.as_ref()).await;

   let search = |engine: Engine| async move {
      let request = json!({ "index": "test", "tokens": { "exact": [ "harbor" ] }, "claims": [ { "type": "role", "value": "member" } ] });

      engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await
   };

   assert!(search(Engine::new(EngineOptions::new(durable, serving))).await.unwrap().hits.is_empty());
   assert!(matches!(search(Engine::new(EngineOptions::new(bad_durable, bad_serving))).await, Err(QuarryError::CorruptData(_))));
}
