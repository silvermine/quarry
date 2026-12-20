//! End-to-end checks of match details: the measures of each returned hit, and the words,
//! weights, and settings they used.

use std::sync::Arc;

use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::format::encode_vector_value;
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::query::search::SearchResponse;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::synonyms::synonym_set::parse_synonym_set;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const DIMS: usize = 32;

fn get_schema() -> Value {
   json!({
      "fields": {
         "title": { "kind": "text", "variants": { "exact": { "weight": 1.0, "positions": true, "wordCounts": true } } },
         "phrases": {
            "kind": "text",
            "variants": { "exact": { "weight": 1.0, "positions": true, "wordCounts": true, "valueGap": 2 } },
         },
         "body": { "kind": "text", "unit": "chunk", "variants": { "exact": { "weight": 1.0, "positions": true } } },
         "titleVector": { "kind": "vector", "unit": "document", "dims": DIMS },
      },
   })
}

fn get_vector(axis: usize) -> String {
   let mut vector = vec![0.0f32; DIMS];

   vector[axis] = 1.0;
   encode_vector_value(&vector)
}

fn get_documents() -> Vec<Value> {
   let mut documents = vec![
      json!({
         "id": "a",
         "fields": {
            "title": { "exact": [ "harbor", "ferry", "returns" ] },
            "phrases": { "exact": [ "night", "ferry", null, null, "harbor", "ferry", "returns" ] },
         },
         "vectors": { "titleVector": get_vector(0) },
         "chunks": [
            { "key": "p0", "fields": { "body": { "exact": [ "the", "ferry", "returns", "to", "harbor" ] } } },
            { "key": "p1", "fields": { "body": { "exact": [ "quiet", "water" ] } } },
         ],
      }),
      json!({ "id": "b", "fields": { "title": { "exact": [ "ferry", "schedule" ] } } }),
   ];

   documents
      .extend((0..6).map(|index| json!({ "id": format!("filler{index}"), "fields": { "title": { "exact": [ "ferry", "times" ] } } })));
   documents
}

async fn build_engine() -> Engine {
   build_index().await.0
}

async fn build_index() -> (Engine, Producer) {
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
   (engine, producer)
}

async fn search(engine: &Engine, mut request: Value) -> SearchResponse {
   request["index"] = json!("test");
   engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await.unwrap()
}

fn get_fields(response: &SearchResponse, id: &str) -> Value {
   let hit = response.hits.iter().find(|hit| hit.id == id).unwrap();

   serde_json::to_value(&hit.match_details.as_ref().unwrap().fields).unwrap()
}

fn get_field<'a>(fields: &'a Value, field: &str) -> &'a Value {
   fields.as_array().unwrap().iter().find(|details| details["field"] == field).unwrap()
}

fn get_idf(frequency: f64, units: f64) -> f64 {
   (1.0 + (units - frequency + 0.5) / (frequency + 0.5)).ln()
}

fn assert_near(actual: &Value, expected: f64, tolerance: f64) {
   let actual = actual.as_f64().unwrap();

   assert!((actual - expected).abs() <= tolerance, "{actual} is not within {tolerance} of {expected}");
}

#[tokio::test]
async fn measures_each_field_and_reports_the_weights_once() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "harbor", "ferry", "returns" ] },
      "fields": [ "title", "body" ],
      "matchDetails": { "fields": [ "title", "phrases", "body" ] },
      "chunks": { "return": 1, "matchInfo": true },
   });
   let response = search(&engine, request).await;
   let summary = serde_json::to_value(&response.match_details).unwrap();
   let fields = get_fields(&response, "a");
   let title = get_field(&fields, "title");
   let weight = |index: usize| summary["words"][index]["weights"]["title.exact"].as_f64().unwrap();

   // Eight documents: "harbor" and "returns" are in one title, "ferry" in all eight.
   assert_eq!(summary["words"][0], json!({ "variant": "exact", "index": 0, "token": "harbor", "weights": summary["words"][0]["weights"] }));
   assert_near(&summary["words"][0]["weights"]["title.exact"], get_idf(1.0, 8.0), 1e-12);
   assert_near(&summary["words"][1]["weights"]["title.exact"], get_idf(8.0, 8.0), 1e-12);
   assert_eq!(summary["settings"], json!({ "maxEmptyBetween": 0, "maxGap": 4.0 }));

   // Every word, in a title of exactly the request's words, in order.
   assert_eq!(title["coverage"], json!(1.0));
   assert_eq!(title["similarity"], json!(1.0));
   assert_eq!(title["inOrder"], json!(1.0));

   // Pairs (harbor, ferry) and (ferry, returns) are neighbors; (harbor, returns) costs 1.
   let (first, second, third) = (weight(0), weight(1), weight(2));
   let pairs = (first + second) + (first + third) * 0.5 + (second + third);

   assert_near(&title["proximity"], pairs / (2.0 * (first + second + third)), 1e-12);

   // Each word is held once in a title of 3 tokens: tf × (k1 + 1) / (tf + k1 × L) over k1 + 1.
   let constants = &summary["fields"]["title.exact"];
   let (k1, b, average) =
      (constants["k1"].as_f64().unwrap(), constants["b"].as_f64().unwrap(), constants["averageLength"].as_f64().unwrap());
   let length = 1.0 - b + b * 3.0 / average;

   assert_near(&title["strength"], 1.0 / (1.0 + k1 * length), 0.02);

   // The best of two values: "harbor ferry returns", not "night ferry".
   let phrases = get_field(&fields, "phrases");

   assert_eq!((phrases["similarity"].clone(), phrases["value"].clone()), (json!(1.0), json!(1)));

   // The top chunk holds every word, and only "ferry returns" are in order. The hit
   // measures only its document-unit fields.
   let a = serde_json::to_value(response.hits.iter().find(|hit| hit.id == "a").unwrap()).unwrap();
   let body = get_field(&a["chunks"][0]["matchInfo"], "body");

   assert_eq!((a["chunks"][0]["key"].clone(), body["coverage"].clone(), body["inOrder"].clone()), (json!("p0"), json!(1.0), json!(0.5)));
   assert!(body.get("similarity").is_none());
   assert!(fields.as_array().unwrap().iter().all(|details| details["field"] != "body"));

   // A title with only the commonest word covers only its weight.
   let other = get_fields(&response, "b");

   assert_near(&get_field(&other, "title")["coverage"], second / (first + second + third), 1e-12);
   assert_eq!(get_field(&other, "phrases")["coverage"], json!(0.0));
   assert!(other.as_array().unwrap().iter().all(|details| details["field"] != "body"));
}

#[tokio::test]
async fn a_word_limit_keeps_the_words_with_the_largest_weights() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "ferry", "harbor", "returns" ] },
      "fields": [ "title" ],
      "matchDetails": { "maxWords": 2, "rankBy": "title.exact" },
   });
   let response = search(&engine, request).await;
   let summary = serde_json::to_value(&response.match_details).unwrap();
   let indexes: Vec<&Value> = summary["words"].as_array().unwrap().iter().map(|word| &word["index"]).collect();

   assert_eq!(indexes, vec![&json!(1), &json!(2)]);
   assert_eq!(summary["omitted"], json!([ { "variant": "exact", "index": 0, "token": "ferry" } ]));
   assert_eq!(get_field(&get_fields(&response, "b"), "title")["coverage"], json!(0.0));
}

#[tokio::test]
async fn the_default_fields_add_the_word_lists_and_vectors_measure_what_their_list_found() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "harbor", "ferry" ] },
      "fields": [ "title" ],
      "wordLists": [ { "fields": [ "phrases" ], "weight": 0.5 } ],
      "vectors": [ { "field": "titleVector", "f32": get_vector(0), "weight": 1.0, "floor": 0.5 } ],
      "matchDetails": {},
   });
   let response = search(&engine, request).await;
   let summary = serde_json::to_value(&response.match_details).unwrap();
   let fields = get_fields(&response, "a");
   let measured: Vec<&Value> = fields.as_array().unwrap().iter().map(|details| &details["field"]).collect();
   let vectors = serde_json::to_value(&response.hits.iter().find(|hit| hit.id == "a").unwrap().match_details).unwrap();

   assert_eq!(measured, vec![&json!("title"), &json!("phrases")]);
   assert_eq!(summary["settings"]["vectorFloors"], json!({ "titleVector": 0.5 }));
   assert_near(&vectors["vectors"]["titleVector"], 1.0, 0.02);
}

#[tokio::test]
async fn match_details_need_text_fields_and_a_whole_word_limit() {
   let engine = build_engine().await;
   let tokens = json!({ "exact": [ "ferry" ] });

   for details in [
      json!({ "fields": [ "titleVector" ] }),
      json!({ "maxWords": 2 }),
      json!({ "maxWords": 0, "rankBy": "title.exact" }),
      json!({ "maxWords": 2, "rankBy": "title.loose" }),
      json!({ "spans": { "exact": [ [ 0, 5 ] ] } }),
      json!({ "maxWords": 2, "rankBy": "title.exact", "spans": {} }),
      json!({ "maxWords": 2, "rankBy": "title.exact", "spans": { "exact": [] } }),
      json!({ "maxWords": 2, "rankBy": "title.exact", "spans": { "exact": [ null ] } }),
      json!({ "maxWords": 2, "rankBy": "title.exact", "spans": { "exact": [ [ 5, 0 ] ] } }),
      json!({ "maxWords": 2, "rankBy": "title.exact", "spans": { "exact": [ [ 5, 5 ] ] } }),
      json!({ "maxWords": 2, "rankBy": "title.exact", "spans": { "exact": [ [ 0, 5 ] ], "loose": [ [ 0, 5 ] ] } }),
   ] {
      let request = json!({ "index": "test", "tokens": tokens, "matchDetails": details });

      assert!(engine.search(serde_json::from_value(request).unwrap()).await.is_err(), "{details}");
   }

   let variant_engine = build_two_segments().await;
   let no_exact = json!({ "exact": [ null ], "stem": [ "ferry" ] });
   let both = json!({ "exact": [ "running", "fast" ], "stem": [ "run", "fast" ] });

   for mut request in [
      json!({ "tokens": no_exact, "matchDetails": { "maxWords": 1, "rankBy": "title.exact" } }),
      json!({ "tokens": no_exact, "matchDetails": { "maxWords": 1, "rankBy": "title.exact", "spans": { "stem": [ [ 0, 5 ] ] } } }),
      json!({ "match": "exact", "tokens": both, "fields": [ "title" ], "matchDetails": { "maxWords": 1, "rankBy": "title.stem" } }),
   ] {
      request["index"] = json!("test");

      assert!(variant_engine.search(serde_json::from_value(request.clone()).unwrap()).await.is_err(), "{request}");
   }
}

#[tokio::test]
async fn a_one_word_synonym_holds_a_word_that_keeps_its_own_weight() {
   let (engine, producer) = build_index().await;
   let set = parse_synonym_set(br#"{"formatVersion":1,"variants":{"exact":[{"from":["vessel"],"to":[["ferry"]]}]}}"#).unwrap();

   producer.write_synonyms("test", &set).await.unwrap();
   engine.build("test").await.unwrap();

   let request = json!({ "tokens": { "exact": [ "harbor", "vessel" ] }, "fields": [ "title" ], "matchDetails": {} });
   let response = search(&engine, request).await;
   let summary = serde_json::to_value(&response.match_details).unwrap();

   // No document holds "vessel" itself, so it weighs as the rarest word can.
   assert_near(&summary["words"][1]["weights"]["title.exact"], get_idf(0.0, 8.0), 1e-12);
   assert_eq!(get_field(&get_fields(&response, "a"), "title")["coverage"], json!(1.0));
}

fn get_variant_schema() -> Value {
   json!({
      "fields": {
         "title": {
            "kind": "text",
            "variants": {
               "exact": { "weight": 1.0, "positions": true, "wordCounts": true, "exact": true },
               "stem": { "weight": 1.0, "positions": true },
            },
         },
         "body": { "kind": "text", "unit": "chunk", "variants": { "exact": { "weight": 1.0, "positions": true, "exact": true } } },
      },
   })
}

fn make_titled(id: &str, exact: &[&str], stem: &[&str]) -> Value {
   json!({ "id": id, "fields": { "title": { "exact": exact, "stem": stem } } })
}

/// A base of 31 documents and a delta of one, which the settings keep from a merge.
async fn build_two_segments() -> Engine {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable.clone());
   let mut replace = producer.begin_replace("test", Some(parse_index_schema(get_variant_schema()).unwrap()), Some(1)).await.unwrap();
   let mut base = make_titled("base", &["running", "fast", "ferry"], &["run", "fast", "ferry"]);

   base["chunks"] = json!([ { "key": "p0", "fields": { "body": { "exact": [ "fast" ] } } } ]);
   replace.upsert_value(&base, Some(1)).unwrap();

   for index in 0..30 {
      replace.upsert_value(&make_titled(&format!("filler{index}"), &["runs", "slow"], &["run", "slow"]), Some(1)).unwrap();
   }

   replace.set_settings(&[("mergeDeltaBytesRatio".to_string(), 2.0)].into_iter().collect()).unwrap();
   replace.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable, serving));

   engine.build("test").await.unwrap();

   let mut delta = producer.begin("test").await.unwrap();

   delta.upsert_value(&make_titled("delta", &["running", "fast"], &["run", "fast"]), Some(2)).unwrap();
   delta.commit().await.unwrap();

   let records = engine.build("test").await.unwrap();

   assert!(records.iter().all(|record| serde_json::to_value(record.kind).unwrap() != json!("merge")), "{records:?}");
   engine
}

#[tokio::test]
async fn weights_sum_every_segment_and_a_limited_word_keeps_its_joined_forms() {
   let engine = build_two_segments().await;
   let request = json!({
      "tokens": { "exact": [ "runs", "running", "fast" ], "stem": [ "run", "run", "fast" ] },
      "fields": [ "title" ],
      "matchDetails": { "maxWords": 2, "rankBy": "title.exact" },
   });
   let response = search(&engine, request).await;
   let summary = serde_json::to_value(&response.match_details).unwrap();
   let words: Vec<(Value, Value)> =
      summary["words"].as_array().unwrap().iter().map(|word| (word["variant"].clone(), word["index"].clone())).collect();

   // "runs" is the commonest exact word, so the limit drops it; "run" stays in the stem
   // variant, because it is also the kept word "running".
   assert_eq!(words, vec![(json!("exact"), json!(1)), (json!("exact"), json!(2)), (json!("stem"), json!(0)), (json!("stem"), json!(2))]);
   assert_eq!(summary["omitted"], json!([ { "variant": "exact", "index": 0, "token": "runs" } ]));

   // 32 documents over two segments; "running" is in the base and in the delta.
   assert_near(&summary["words"][0]["weights"]["title.exact"], get_idf(2.0, 32.0), 1e-12);
   assert_near(&summary["words"][2]["weights"]["title.stem"], get_idf(32.0, 32.0), 1e-12);

   // The delta's document: two words, once each, in a title of two tokens.
   let fields = get_fields(&response, "delta");
   let title = get_field(&fields, "title");
   let constants = &summary["fields"]["title.exact"];
   let (k1, b, average) =
      (constants["k1"].as_f64().unwrap(), constants["b"].as_f64().unwrap(), constants["averageLength"].as_f64().unwrap());

   assert_eq!(title["coverage"], json!(1.0));
   assert_near(&title["strength"], 1.0 / (1.0 + k1 * (1.0 - b + b * 2.0 / average)), 0.05);
}

#[tokio::test]
async fn alternatives_long_requests_and_chunk_fields_follow_their_own_rules() {
   let engine = build_two_segments().await;
   let mut tokens = vec![json!(["ferry", "ferries"])];

   tokens.extend((0..8).map(|index| json!(format!("word{index}"))));

   let request = json!({ "tokens": { "exact": tokens }, "fields": [ "title" ], "matchDetails": {} });
   let summary = serde_json::to_value(&search(&engine, request).await.match_details).unwrap();

   // A word weighs as its most common alternative, and nine words pair only nearby ones.
   assert_near(&summary["words"][0]["weights"]["title.exact"], get_idf(1.0, 32.0), 1e-12);
   assert_eq!(summary["settings"]["maxPairDistance"], json!(3));

   let request = json!({ "tokens": { "exact": [ "fast" ] }, "fields": [ "body" ], "chunks": { "matchInfo": true } });
   let response = search(&engine, request).await;
   let summary = serde_json::to_value(&response.match_details).unwrap();
   let base = serde_json::to_value(response.hits.iter().find(|hit| hit.id == "base").unwrap()).unwrap();

   // A chunk-unit field counts chunks: one of one holds "fast".
   assert_near(&summary["words"][0]["weights"]["body.exact"], get_idf(1.0, 1.0), 1e-12);
   assert_eq!(get_field(&base["chunks"][0]["matchInfo"], "body")["coverage"], json!(1.0));
}

/// The indexes of a variant's words in a list of the summary.
fn list_indexes(summary: &Value, list: &str, variant: &str) -> Vec<u64> {
   let words = summary[list].as_array().into_iter().flatten();

   words.filter(|word| word["variant"] == variant).map(|word| word["index"].as_u64().unwrap()).collect()
}

async fn summarize_words(engine: &Engine, tokens: Value, details: Value) -> Value {
   let request = json!({ "tokens": tokens, "fields": [ "title" ], "matchDetails": details });

   serde_json::to_value(&search(engine, request).await.match_details).unwrap()
}

#[tokio::test]
async fn a_variant_within_the_word_limit_keeps_every_word() {
   let engine = build_two_segments().await;
   // "stem" joins the words that "exact" keeps apart, so its second word has an index
   // that "exact" has no word at.
   let tokens = json!({ "exact": [ "fa", "st", null, "fer", "ry" ], "stem": [ "fast", null, "ferry" ] });
   let summary = summarize_words(&engine, tokens, json!({ "maxWords": 4, "rankBy": "title.exact" })).await;

   assert_eq!(list_indexes(&summary, "words", "exact"), vec![0, 1, 3, 4]);
   assert_eq!(list_indexes(&summary, "words", "stem"), vec![0, 2]);
   assert!(summary.get("omitted").is_none());

   // Two words that "stem" joins are two words of "exact", and it is within the limit.
   let tokens = json!({ "exact": [ "running", "runs" ], "stem": [ "run", "run" ] });
   let summary = summarize_words(&engine, tokens, json!({ "maxWords": 2, "rankBy": "title.stem" })).await;

   assert_eq!(list_indexes(&summary, "words", "exact"), vec![0, 1]);
   assert!(summary.get("omitted").is_none());
}

#[tokio::test]
async fn variants_over_the_word_limit_keep_the_same_parts_of_the_query() {
   let engine = build_two_segments().await;
   // "exact" cuts the text into "runs", "slow", "fast", "ferry", of which the last two are
   // the rarest, and "stem" into "r", "unss", "low", "fastfer", "ry".
   let tokens = json!({ "exact": [ "runs", "slow", "fast", "ferry" ], "stem": [ "r", "unss", "low", "fastfer", "ry" ] });
   let spans = json!({
      "exact": [ [ 0, 4 ], [ 4, 8 ], [ 8, 12 ], [ 12, 17 ] ],
      "stem": [ [ 0, 1 ], [ 1, 5 ], [ 5, 8 ], [ 8, 15 ], [ 15, 17 ] ],
   });
   let details = json!({ "maxWords": 2, "rankBy": "title.exact", "spans": spans });
   let summary = summarize_words(&engine, tokens.clone(), details).await;

   assert_eq!(list_indexes(&summary, "words", "exact"), vec![2, 3]);
   assert_eq!(list_indexes(&summary, "words", "stem"), vec![3, 4]);
   assert_eq!(list_indexes(&summary, "omitted", "stem"), vec![0, 1, 2]);

   // Without spans, the variants line up by index.
   let summary = summarize_words(&engine, tokens, json!({ "maxWords": 2, "rankBy": "title.exact" })).await;

   assert_eq!(list_indexes(&summary, "words", "stem"), vec![2, 3]);
}

#[tokio::test]
async fn no_variant_keeps_more_words_than_the_limit() {
   let engine = build_two_segments().await;
   // Each "stem" word shares text with the one word that "exact" keeps, or the next.
   let tokens = json!({ "exact": [ "ferry", "runs" ], "stem": [ "ru", "ns", "fe", "rr", "y" ] });
   let spans = json!({ "exact": [ [ 4, 9 ], [ 0, 4 ] ], "stem": [ [ 0, 2 ], [ 2, 4 ], [ 4, 6 ], [ 6, 8 ], [ 8, 9 ] ] });
   let summary = summarize_words(&engine, tokens, json!({ "maxWords": 4, "rankBy": "title.exact", "spans": spans })).await;

   // The words of "ferry", the rarer word, come first; "runs" fills what is left.
   assert_eq!(list_indexes(&summary, "words", "exact"), vec![0, 1]);
   assert_eq!(list_indexes(&summary, "words", "stem"), vec![0, 2, 3, 4]);
   assert_eq!(list_indexes(&summary, "omitted", "stem"), vec![1]);
}

#[tokio::test]
async fn variants_that_line_up_keep_the_first_word_of_each_kept_form() {
   let engine = build_two_segments().await;
   // "stem" gives one form to two words of "exact", and keeps that form and "fast". The
   // second of the two words does not push out "fast".
   let tokens = json!({ "exact": [ "ferry", "ferries", "fast" ], "stem": [ "ferry", "ferry", "fast" ] });
   let summary = summarize_words(&engine, tokens, json!({ "maxWords": 2, "rankBy": "title.stem" })).await;

   assert_eq!(list_indexes(&summary, "words", "stem"), vec![0, 2]);
   assert_eq!(list_indexes(&summary, "words", "exact"), vec![0, 2]);
   assert_eq!(list_indexes(&summary, "omitted", "exact"), vec![1]);
}

#[tokio::test]
async fn spans_go_with_empty_positions_and_alternatives() {
   let engine = build_two_segments().await;
   // "ferry" is the rarest word, and has an alternative in "stem".
   let tokens = json!({
      "exact": [ "runs", null, "ferry" ],
      "stem": [ "ru", "ns", null, [ "fer", "ferries" ], [ "ferries", "fer" ], "ry" ],
   });
   let spans = json!({
      "exact": [ [ 0, 4 ], null, [ 5, 10 ] ],
      "stem": [ [ 0, 2 ], [ 2, 4 ], null, [ 5, 8 ], [ 11, 14 ], [ 8, 10 ] ],
   });
   let summary = summarize_words(&engine, tokens, json!({ "maxWords": 1, "rankBy": "title.exact", "spans": spans })).await;

   assert_eq!(list_indexes(&summary, "words", "exact"), vec![2]);
   assert_eq!(list_indexes(&summary, "words", "stem"), vec![3]);
   assert_eq!(list_indexes(&summary, "omitted", "stem"), vec![0, 1, 5]);
}

#[tokio::test]
async fn words_at_the_first_place_of_a_kept_word_come_before_those_at_a_later_place() {
   let engine = build_two_segments().await;
   // "exact" keeps "ferry", the rarest word, at two places, and "fast".
   let tokens = json!({ "exact": [ "ferry", "ferry", "fast", "runs" ], "stem": [ "a", "b", "c", "d" ] });
   let spans = json!({
      "exact": [ [ 0, 5 ], [ 6, 11 ], [ 12, 16 ], [ 17, 21 ] ],
      "stem": [ [ 6, 11 ], [ 12, 16 ], [ 0, 5 ], [ 17, 21 ] ],
   });
   let details = |max_words: usize| json!({ "maxWords": max_words, "rankBy": "title.exact", "spans": spans });
   let summary = summarize_words(&engine, tokens.clone(), details(2)).await;

   assert_eq!(list_indexes(&summary, "words", "exact"), vec![0, 2]);
   assert_eq!(list_indexes(&summary, "words", "stem"), vec![1, 2]);

   // A word at a later place fills the room that is left.
   let tokens = json!({ "exact": [ "ferry", "ferry", "fast", "runs" ], "stem": [ "a", "b", "d", "e" ] });
   let spans = json!({
      "exact": [ [ 0, 5 ], [ 6, 11 ], [ 12, 16 ], [ 17, 21 ] ],
      "stem": [ [ 6, 11 ], [ 12, 16 ], [ 17, 19 ], [ 19, 21 ] ],
   });
   let summary = summarize_words(&engine, tokens, json!({ "maxWords": 2, "rankBy": "title.exact", "spans": spans })).await;

   assert_eq!(list_indexes(&summary, "words", "stem"), vec![0, 1]);
}

#[tokio::test]
async fn a_variant_with_only_empty_positions_is_not_measured_and_needs_no_spans() {
   let engine = build_two_segments().await;
   let tokens = json!({ "exact": [ "ferry" ], "stem": [ null ] });
   let response = search(&engine, json!({ "tokens": tokens, "fields": [ "title" ], "matchDetails": {} })).await;
   let fields = get_fields(&response, "base");

   assert_eq!(fields.as_array().unwrap().iter().map(|details| &details["variant"]).collect::<Vec<_>>(), vec![&json!("exact")]);

   for spans in [json!({ "exact": [ [ 0, 5 ] ] }), json!({ "exact": [ [ 0, 5 ] ], "stem": [ null ] })] {
      let details = json!({ "maxWords": 1, "rankBy": "title.exact", "spans": spans });
      let summary = summarize_words(&engine, tokens.clone(), details).await;

      assert_eq!(list_indexes(&summary, "words", "exact"), vec![0]);
      assert_eq!(list_indexes(&summary, "words", "stem"), Vec::<u64>::new());
   }
}
