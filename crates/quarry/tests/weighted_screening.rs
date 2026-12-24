//! Weighted screening of vector rows (docs/ranking.md#weighted-screening) on an index of
//! several segments, with filters, claims, and replaced documents.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};

use quarry::build::builder::{BuilderHost, FunctionHost};
use quarry::engine::{Engine, EngineOptions};
use quarry::manifest::manifest::{get_log_key, parse_manifest};
use quarry::producer::format::encode_vector_value;
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const DIMS: usize = 32;

/// The documents that each epoch adds or replaces.
const EPOCHS: [std::ops::Range<usize>; 3] = [0..160, 140..200, 0..20];

struct Random(u64);

impl Random {
   fn get_vector(&mut self) -> String {
      let values: Vec<f32> = (0..DIMS)
         .map(|_| {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((self.0 >> 33) % 2001) as f32 / 1000.0 - 1.0
         })
         .collect();

      encode_vector_value(&values)
   }
}

fn get_tag(document: usize) -> String {
   format!("t{}", document % 4)
}

fn get_role(document: usize) -> &'static str {
   if document % 3 == 0 {
      "member"
   } else {
      "editor"
   }
}

/// Each epoch after the first adds a segment, and replaces documents of an earlier one.
async fn build_engine() -> Engine {
   let store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let schema = parse_index_schema(json!({
      "fields": {
         "tag": { "kind": "keyword", "fast": true, "indexed": true },
         "access": { "kind": "permission", "defaultVisibility": "none" },
         "chunkVector": { "kind": "vector", "unit": "chunk", "dims": DIMS },
      },
   }))
   .unwrap();
   let producer = Producer::new(store.clone());
   let mut random = Random(3);

   for (epoch, documents) in (1u64..).zip(EPOCHS) {
      let mut transaction = match epoch {
         1 => producer.begin_replace("test", Some(schema.clone()), Some(1)).await.unwrap(),
         _ => producer.begin("test").await.unwrap(),
      };

      for document in documents {
         let chunks: Vec<Value> =
            ["a", "b"].iter().map(|key| json!({ "key": key, "vectors": { "chunkVector": random.get_vector() } })).collect();
         let value = json!({
            "id": format!("d{document}"),
            "fields": { "tag": [ get_tag(document) ] },
            "audiences": [ { "type": "role", "value": get_role(document) } ],
            "chunks": chunks,
         });

         transaction.upsert_value(&value, Some(epoch)).unwrap();
      }
      transaction.commit().await.unwrap();

      let host = (epoch > 1).then(|| -> Arc<dyn BuilderHost> { Arc::new(FunctionHost::default()) });
      let options = EngineOptions { host, ..EngineOptions::new(store.clone(), store.clone()) };

      Engine::new(options).build("test").await.unwrap();
   }

   let log = store.get(&format!("indexes/test/{}", get_log_key(EPOCHS.len() as u64)), None).await.unwrap();

   assert_eq!(parse_manifest(&log).unwrap().segments.len(), EPOCHS.len());
   Engine::new(EngineOptions::new(store.clone(), store))
}

fn make_request(vector: &str, roles: &[&str], tags: &[&str], extra: Value) -> Value {
   let claims: Vec<Value> = roles.iter().map(|role| json!({ "type": "role", "value": role })).collect();
   let filters = if tags.is_empty() { json!([]) } else { json!([ { "field": "tag", "anyOf": tags } ]) };
   let mut request = json!({
      "index": "test",
      "vector": { "field": "chunkVector", "f32": vector },
      "claims": claims,
      "filters": filters,
   });

   for (key, value) in extra.as_object().unwrap() {
      request[key] = value.clone();
   }

   request
}

/// Each hit's ID with its score, in order.
async fn search(engine: &Engine, request: Value) -> Vec<(String, f64)> {
   let response = engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await.unwrap();

   response.hits.iter().map(|hit| (hit.id.clone(), hit.score)).collect()
}

#[tokio::test]
async fn a_budget_of_every_row_gives_the_same_answer_as_hamming_screening() {
   let engine = build_engine().await;
   let mut random = Random(8);
   let cases: [(&[&str], &[&str], usize); 5] = [
      (&["member", "editor"], &[], 200),
      (&["member"], &[], 67),
      (&["member", "editor"], &["t1"], 50),
      (&["editor"], &["t1", "t2"], 67),
      (&["guest"], &[], 0),
   ];

   for (roles, tags, matches) in cases {
      let vector = random.get_vector();
      let make = |screening: &str| {
         let extra = json!({ "k": 200, "depth": 200, "vectorOversample": 1000, "vectorScreening": screening });

         make_request(&vector, roles, tags, extra)
      };
      let weighted = search(&engine, make("weighted")).await;

      assert_eq!(weighted.len(), matches, "{roles:?} {tags:?}");
      assert_eq!(weighted, search(&engine, make("hamming")).await, "{roles:?} {tags:?}");
   }
}

#[tokio::test]
async fn rows_that_a_request_cannot_return_take_no_part_of_the_budget() {
   let engine = build_engine().await;
   let mut random = Random(21);

   for _ in 0..20 {
      // The budget is 10 rows, at most 1 of a document, so 10 documents come back.
      let extra = json!({ "k": 10, "depth": 10, "vectorOversample": 1, "vectorRowsPerDocument": 1, "vectorScreening": "weighted" });
      let hits = search(&engine, make_request(&random.get_vector(), &["member"], &["t2"], extra)).await;
      let ids: HashSet<usize> = hits.iter().map(|(id, _)| id[1..].parse().unwrap()).collect();

      assert_eq!(ids.len(), 10);
      assert!(ids.iter().all(|&id| get_role(id) == "member" && get_tag(id) == "t2"), "{ids:?}");
   }
}

#[test]
fn a_request_takes_only_a_known_way_of_screening() {
   let parse = |screening: &str| serde_json::from_value::<SearchRequest>(json!({ "index": "test", "vectorScreening": screening }));

   assert!(parse("weighted").is_ok());
   assert!(parse("hamming").is_ok());
   assert!(parse("other").is_err());
}
