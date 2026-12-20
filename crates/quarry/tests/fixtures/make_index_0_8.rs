//! Writes the fixture `index-0.8`, with the builder and producer of version 0.8. It is not
//! compiled here: copy it into `crates/quarry/tests/` of a checkout of `v0.8.0`, then run
//! `FIXTURE_OUT=<folder> cargo test -p silvermine-quarry --test make_index_0_8`, and put
//! the `durable` and `serving` folders that it writes in `index-0.8` (docs/testing.md).

use std::sync::Arc;

use serde_json::json;

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::producer::Producer;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::storage::fs_blob_store::FsBlobStore;

fn vector(axis: usize) -> String {
   let mut values = vec![0.0f32; 32];
   values[axis] = 1.0;
   quarry::producer::format::encode_vector_value(&values)
}

#[tokio::test]
async fn make_index_0_8() {
   let root = std::env::var("FIXTURE_OUT").unwrap();
   let durable: Arc<dyn BlobStore> = Arc::new(FsBlobStore::new(format!("{root}/durable")));
   let serving: Arc<dyn BlobStore> = Arc::new(FsBlobStore::new(format!("{root}/serving")));
   let schema = parse_index_schema(json!({
      "fields": {
         "title": { "kind": "text", "variants": { "exact": { "weight": 2.0, "positions": true, "spans": true } } },
         "body": { "kind": "text", "unit": "child", "variants": { "exact": { "weight": 1.0, "positions": true, "spans": true } } },
         "chunkVector": { "kind": "vector", "unit": "child", "dims": 32 },
      },
      "collapse": { "key": "document", "aggregate": "max", "breadthBonus": { "perExtraChild": 0.1, "cap": 0.2 } },
   }))
   .unwrap();
   let producer = Producer::new(durable.clone());
   let mut transaction = producer.begin_replace("old", Some(schema), Some(1)).await.unwrap();
   let child = |key: &str, words: &[&str], axis: usize| {
      let spans: Vec<[u32; 2]> = (0..words.len() as u32).map(|index| [index * 10, index * 10 + 5]).collect();
      json!({ "key": key, "anchor": format!("#{key}"), "fields": { "body": { "exact": words } }, "spans": { "body": { "exact": spans } }, "vectors": { "chunkVector": vector(axis) } })
   };

   transaction
      .upsert_value(
         &json!({
            "id": "a",
            "fields": { "title": { "exact": [ "honesty", "at", "work" ] } },
            "spans": { "title": { "exact": [ [0, 7], [8, 10], [11, 15] ] } },
            "stored": { "title": "Honesty at Work" },
            "children": [ child("a0", &["a", "quiet", "morning"], 1), child("a1", &["the", "ferry", "to", "the", "harbor"], 2) ],
         }),
         Some(1),
      )
      .unwrap();
   transaction
      .upsert_value(
         &json!({
            "id": "b",
            "fields": { "title": { "exact": [ "the", "harbor" ] } },
            "stored": { "title": "The Harbor" },
            "children": [ child("b0", &["ferry", "lights"], 3) ],
         }),
         Some(1),
      )
      .unwrap();
   transaction.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable.clone(), serving));

   engine.build("old").await.unwrap();

   let mut pending = producer.begin("old").await.unwrap();

   pending
      .upsert_value(
         &json!({ "id": "c", "fields": { "title": { "exact": [ "night", "boats" ] } }, "children": [ child("c0", &["harbor", "at", "night"], 4) ] }),
         Some(2),
      )
      .unwrap();
   pending.commit().await.unwrap();
}
