//! End-to-end checks of highlight words: the IDF of each query word in each highlighted
//! field variant, and which of the words are common there.

use std::sync::Arc;

use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::query::search::SearchResponse;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const DOCUMENTS: usize = 10;

fn get_schema() -> Value {
   json!({
      "fields": {
         "title": { "kind": "text", "variants": { "exact": { "weight": 1.0, "positions": true } } },
         "body": { "kind": "text", "unit": "chunk", "variants": { "exact": { "weight": 1.0, "positions": true } } },
         "site": { "kind": "keyword", "fast": true },
      },
   })
}

/// Ten documents of one chunk each. In titles, "the" is in every one, "ferry" in two, and
/// "harbor" and "haven" in one. In bodies, "harbor" is in every chunk and "the" in one.
fn get_documents() -> Vec<Value> {
   (0..DOCUMENTS)
      .map(|index| {
         let title = match index {
            0 => json!(["the", "ferry", "to", "the", "harbor"]),
            1 => json!(["the", "ferry", "haven"]),
            _ => json!(["the", "quiet", "water"]),
         };
         let body = match index {
            0 => json!(["the", "harbor", "at", "night"]),
            _ => json!(["harbor", "lights"]),
         };

         json!({
            "id": format!("d{index}"),
            "fields": { "title": { "exact": title } },
            "chunks": [ { "key": "c0", "fields": { "body": { "exact": body } } } ],
         })
      })
      .collect()
}

async fn build_engine() -> Engine {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable.clone());
   let mut transaction = producer.begin_replace("test", Some(parse_index_schema(get_schema()).unwrap()), Some(1)).await.unwrap();

   for document in get_documents() {
      transaction.upsert_value(&document, Some(1)).unwrap();
   }
   transaction.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable, serving));

   engine.build("test").await.unwrap();
   engine
}

async fn try_search(engine: &Engine, mut request: Value) -> quarry::errors::Result<SearchResponse> {
   request["index"] = json!("test");
   engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await
}

async fn search(engine: &Engine, request: Value) -> SearchResponse {
   try_search(engine, request).await.unwrap()
}

fn get_idf(frequency: f64) -> f64 {
   let units = DOCUMENTS as f64;

   (1.0 + (units - frequency + 0.5) / (frequency + 0.5)).ln()
}

fn get_words(response: &SearchResponse, field_variant: &str) -> Vec<(u64, f64, bool)> {
   let words = serde_json::to_value(&response.highlight_words).unwrap();

   words[field_variant]
      .as_array()
      .unwrap()
      .iter()
      .map(|word| (word["position"].as_u64().unwrap(), word["idf"].as_f64().unwrap(), word["common"].as_bool().unwrap()))
      .collect()
}

fn list_common(response: &SearchResponse, field_variant: &str) -> Vec<(u64, bool)> {
   get_words(response, field_variant).into_iter().map(|(position, _, common)| (position, common)).collect()
}

#[tokio::test]
async fn without_the_option_the_response_does_not_change() {
   let engine = build_engine().await;
   let request = json!({ "tokens": { "exact": [ "the", "ferry", "harbor" ] }, "highlight": { "fields": [ "title" ] } });
   let mut with_share = request.clone();

   with_share["highlight"]["commonShare"] = json!(0.5);

   let plain = search(&engine, request).await;
   let shared = search(&engine, with_share).await;
   let plain_json = serde_json::to_value(&plain).unwrap();

   assert!(plain_json.get("highlightWords").is_none());
   assert_eq!(serde_json::to_value(&plain.hits).unwrap(), serde_json::to_value(&shared.hits).unwrap());
   assert!(shared.highlight_words.is_some());
}

#[tokio::test]
async fn a_word_far_more_common_than_the_rarest_is_common() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "the", "ferry", null, "the", "harbor" ] },
      "highlight": { "fields": [ "title" ], "commonShare": 0.5 },
   });
   let response = search(&engine, request).await;

   // Each word position has an entry, a repeat too, and the empty position none.
   assert_eq!(
      get_words(&response, "title.exact"),
      vec![(0, get_idf(10.0), true), (1, get_idf(2.0), false), (3, get_idf(10.0), true), (4, get_idf(1.0), false)]
   );
}

#[tokio::test]
async fn a_query_of_one_word_has_no_common_word() {
   let engine = build_engine().await;
   let request = json!({ "tokens": { "exact": [ "the", "the" ] }, "highlight": { "fields": [ "title" ], "commonShare": 1.0 } });
   let response = search(&engine, request).await;

   assert_eq!(list_common(&response, "title.exact"), vec![(0, false), (1, false)]);
}

#[tokio::test]
async fn each_field_marks_the_words_by_its_own_idf() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "the", "harbor" ] },
      "highlight": { "fields": [ "title", "body" ], "commonShare": 0.5 },
      "chunks": {},
   });
   let response = search(&engine, request).await;
   let words = serde_json::to_value(&response.highlight_words).unwrap();

   assert_eq!(words.as_object().unwrap().keys().collect::<Vec<_>>(), vec!["title.exact", "body.exact"]);
   assert_eq!(list_common(&response, "title.exact"), vec![(0, true), (1, false)]);
   assert_eq!(list_common(&response, "body.exact"), vec![(0, false), (1, true)]);

   // Chunks are the units of the body: one chunk per document here.
   assert_eq!(get_words(&response, "body.exact")[1].1, get_idf(10.0));
}

#[tokio::test]
async fn a_position_of_several_forms_takes_the_idf_of_its_rarest_form() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ [ "the", "haven" ], "ferry" ] },
      "highlight": { "fields": [ "title" ], "commonShare": 0.9 },
   });
   let response = search(&engine, request).await;

   assert_eq!(get_words(&response, "title.exact"), vec![(0, get_idf(1.0), false), (1, get_idf(2.0), true)]);
}

#[tokio::test]
async fn a_word_that_no_document_holds_sets_no_bar() {
   let engine = build_engine().await;

   // No title holds "xqz", so it would have the highest IDF of the index; it is not
   // common, and "ferry" stays the rarest word that a title holds.
   let request = json!({ "tokens": { "exact": [ "ferry", "xqz" ] }, "highlight": { "fields": [ "title" ], "commonShare": 0.5 } });
   let response = search(&engine, request).await;

   assert_eq!(get_words(&response, "title.exact"), vec![(0, get_idf(2.0), false), (1, get_idf(0.0), false)]);

   // A form that no title holds does not raise the IDF of its position either.
   let request =
      json!({ "tokens": { "exact": [ [ "ferry", "xqz" ], "the" ] }, "highlight": { "fields": [ "title" ], "commonShare": 0.5 } });
   let response = search(&engine, request).await;

   assert_eq!(get_words(&response, "title.exact"), vec![(0, get_idf(2.0), false), (1, get_idf(10.0), true)]);
}

#[tokio::test]
async fn refuses_a_share_outside_0_to_1_or_without_tokens() {
   let engine = build_engine().await;

   for share in [-0.1, 1.5] {
      let request = json!({ "tokens": { "exact": [ "the" ] }, "highlight": { "commonShare": share } });
      let error = try_search(&engine, request).await.unwrap_err().to_string();

      assert!(error.contains("highlight.commonShare is out of range"), "{error}");
   }

   for share in [0.0, 1.0] {
      let request = json!({ "tokens": { "exact": [ "the" ] }, "highlight": { "commonShare": share } });

      assert!(try_search(&engine, request).await.is_ok());
   }

   let request = json!({ "sort": [ { "field": "site" } ], "highlight": { "commonShare": 0.5 } });
   let error = try_search(&engine, request).await.unwrap_err().to_string();

   assert!(error.contains("highlight.commonShare needs tokens"), "{error}");
}
