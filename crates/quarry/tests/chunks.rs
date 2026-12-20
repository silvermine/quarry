//! End-to-end checks of chunk scores (docs/query.md#chunks): every chunk of each returned
//! hit gets a word score, a meaning score, and one chunk score, and each hit gives its top
//! chunks with their highlights and match info. The order of the hits never changes.

use std::sync::Arc;

use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::format::encode_vector_value;
use quarry::producer::producer::Producer;
use quarry::query::chunks::MAX_MEANING_CHUNKS;
use quarry::query::request::SearchRequest;
use quarry::query::search::{SearchHit, SearchResponse};
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::synonyms::synonym_set::parse_synonym_set;
use quarry::testing::latency_blob_store::LatencyBlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const DIMS: usize = 32;

fn get_schema() -> Value {
   get_schema_with(json!({ "weight": 1.0, "positions": true, "spans": true }))
}

/// The schema, with the given variant of the chunk-unit field.
fn get_schema_with(body: Value) -> Value {
   json!({
      "fields": {
         "title": { "kind": "text", "variants": { "exact": { "weight": 1.0, "positions": true } } },
         "body": { "kind": "text", "unit": "chunk", "variants": { "exact": body } },
         "titleVector": { "kind": "vector", "unit": "document", "dims": DIMS },
         "chunkVector": { "kind": "vector", "unit": "chunk", "dims": DIMS },
         "site": { "kind": "keyword", "fast": true },
      },
      "wordList": { "variants": [ "exact" ], "scope": "all" },
   })
}

/// A unit vector that points between the axes, by weight.
fn get_vector_of(weights: &[(usize, f32)]) -> Vec<f32> {
   let mut vector = vec![0.0f32; DIMS];
   let length = weights.iter().map(|(_, weight)| weight * weight).sum::<f32>().sqrt();

   for (axis, weight) in weights {
      vector[*axis] = weight / length;
   }

   vector
}

fn get_vector(axis: usize) -> String {
   encode_vector_value(&get_vector_of(&[(axis, 1.0)]))
}

/// A chunk of the given words, with a span for each of them, as if they were separated by
/// one space.
fn make_chunk(key: &str, words: &[&str]) -> Value {
   let mut spans = Vec::new();
   let mut start = 0;

   for word in words {
      spans.push(json!([start, start + word.len()]));
      start += word.len() + 1;
   }

   json!({ "key": key, "anchor": format!("#{key}"), "fields": { "body": { "exact": words } }, "spans": { "body": { "exact": spans } } })
}

/// A chunk of the given words whose vector points between axes 5 and 6, by weight.
fn make_close_chunk(key: &str, words: &[&str], weights: &[(usize, f32)]) -> Value {
   let mut chunk = make_chunk(key, words);

   chunk["vectors"] = json!({ "chunkVector": encode_vector_value(&get_vector_of(weights)) });
   chunk
}

fn get_documents() -> Vec<Value> {
   let mut documents = vec![
      // The broad form scores best, and the narrow form, which the fillers make common,
      // scores last.
      json!({
         "id": "a",
         "vectors": { "titleVector": get_vector(1) },
         "chunks": [
            make_chunk("a0", &[ "the", "ferry", "leaves", "the", "harbor" ]),
            make_chunk("a1", &[ "a", "ferryboat", "waits" ]),
            make_chunk("a2", &[ "quiet", "water" ]),
            make_chunk("a3", &[ "harbor", "lights" ]),
         ],
      }),
      // Only the broad form.
      json!({
         "id": "b",
         "vectors": { "titleVector": get_vector(1) },
         "chunks": [ make_chunk("b0", &[ "ferry", "to", "the", "harbor" ]), make_chunk("b1", &[ "one", "ferry" ]) ],
      }),
      // A match in a document-unit field only.
      json!({ "id": "c", "fields": { "title": { "exact": [ "ferry", "harbor" ] } }, "vectors": { "titleVector": get_vector(1) } }),
      // A match by its vector only.
      json!({ "id": "d", "vectors": { "titleVector": get_vector(0) }, "chunks": [ make_chunk("d0", &[ "quiet", "water" ]) ] }),
      // Chunks with vectors: one that is close and holds no word, one with a phrase that is
      // far, and one with the words apart, between them.
      json!({
         "id": "v",
         "vectors": { "titleVector": get_vector(3) },
         "chunks": [
            make_close_chunk("v0", &[ "the", "ferry", "harbor", "at", "night" ], &[(5, 0.2), (6, 1.0)]),
            make_close_chunk("v1", &[ "calm", "water", "at", "dawn" ], &[(5, 1.0)]),
            make_close_chunk("v2", &[ "harbor", "then", "a", "ferry" ], &[(5, 1.0), (6, 1.0)]),
            make_chunk("v3", &[ "ferry", "notes" ]),
         ],
      }),
   ];

   for index in 0..8 {
      let chunks = [make_chunk(&format!("f{index}"), &["ferry", "times"]), make_chunk(&format!("g{index}"), &["ferryboat", "times"])];

      documents.push(json!({ "id": format!("filler{index}"), "vectors": { "titleVector": get_vector(2) }, "chunks": chunks }));
   }

   documents
}

async fn build_stores(documents: &[Value], synonyms: Option<&str>) -> (Arc<dyn BlobStore>, Arc<dyn BlobStore>) {
   build_stores_with(get_schema(), documents, synonyms).await
}

async fn build_stores_with(schema: Value, documents: &[Value], synonyms: Option<&str>) -> (Arc<dyn BlobStore>, Arc<dyn BlobStore>) {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable.clone());
   let mut transaction = producer.begin_replace("test", Some(parse_index_schema(schema).unwrap()), Some(1)).await.unwrap();

   for document in documents {
      transaction.upsert_value(document, Some(1)).unwrap();
   }
   transaction.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable.clone(), serving.clone()));

   engine.build("test").await.unwrap();

   if let Some(rules) = synonyms {
      producer.write_synonyms("test", &parse_synonym_set(rules.as_bytes()).unwrap()).await.unwrap();
      engine.build("test").await.unwrap();
   }

   (durable, serving)
}

async fn build_engine() -> Engine {
   let (durable, serving) = build_stores(&get_documents(), None).await;

   Engine::new(EngineOptions::new(durable, serving))
}

fn to_request(mut request: Value) -> SearchRequest {
   request["index"] = json!("test");
   serde_json::from_value::<SearchRequest>(request).unwrap()
}

async fn search(engine: &Engine, request: Value) -> SearchResponse {
   engine.search(to_request(request)).await.unwrap()
}

async fn search_error(engine: &Engine, request: Value) -> String {
   engine.search(to_request(request)).await.unwrap_err().to_string()
}

fn get_hit<'a>(response: &'a SearchResponse, id: &str) -> &'a SearchHit {
   response.hits.iter().find(|hit| hit.id == id).unwrap()
}

fn get_hit_json(response: &SearchResponse, id: &str) -> Value {
   serde_json::to_value(get_hit(response, id)).unwrap()
}

fn get_chunks(response: &SearchResponse, id: &str) -> Value {
   get_hit_json(response, id)["chunks"].clone()
}

fn list_keys(chunks: &Value) -> Vec<String> {
   chunks.as_array().unwrap().iter().map(|chunk| chunk["key"].as_str().unwrap().to_string()).collect()
}

fn get_number(value: &Value) -> f64 {
   value.as_f64().unwrap()
}

fn get_ferry_request() -> Value {
   json!({ "tokens": { "exact": [ [ "ferryboat", "ferry" ], "harbor" ] }, "fields": [ "title", "body" ], "k": 20 })
}

fn get_meaning_request(chunks: Value) -> Value {
   json!({
      "tokens": { "exact": [ "ferry", "harbor" ] },
      "fields": [ "title", "body" ],
      "vectors": [
         { "field": "titleVector", "f32": get_vector(3), "weight": 0.03, "floor": 0.2 },
         { "field": "chunkVector", "f32": encode_vector_value(&get_vector_of(&[(5, 1.0)])), "weight": 0.03, "floor": 0.2 },
      ],
      "k": 20,
      "chunks": chunks,
   })
}

fn with(mut request: Value, key: &str, value: Value) -> Value {
   request[key] = value;
   request
}

/// The response's hits as JSON, without what the chunks option adds.
fn remove_chunks(response: &SearchResponse) -> Value {
   let mut hits = serde_json::to_value(&response.hits).unwrap();

   for hit in hits.as_array_mut().unwrap() {
      let hit = hit.as_object_mut().unwrap();

      for key in ["meaning", "chunkCount", "matchedChunks", "chunks"] {
         assert!(hit.remove(key).is_some(), "{key}");
      }
   }

   hits
}

#[tokio::test]
async fn without_the_option_the_response_is_the_same() {
   let request = with(get_meaning_request(json!(null)), "highlight", json!({ "fields": [ "title" ] }));
   let plain = search(&build_engine().await, request.clone()).await;
   let asked = search(&build_engine().await, with(request, "chunks", json!({ "return": 10, "meaningScale": "search" }))).await;
   let plain_json = serde_json::to_value(&plain).unwrap();

   assert!(plain.hits.iter().all(|hit| hit.chunks.is_none() && hit.meaning.is_none()));
   assert!(!plain_json.to_string().contains("forms"));

   // The ranking, scores, and highlights are the same; only the reads grow.
   assert_eq!(plain_json["hits"], remove_chunks(&asked));
   assert_eq!(plain_json["candidates"], serde_json::to_value(&asked).unwrap()["candidates"]);
}

#[tokio::test]
async fn keeps_the_results_of_each_match_mode_sort_and_pin() {
   let mut schema = get_schema_with(json!({ "weight": 1.0, "positions": true, "spans": true, "exact": true }));
   let mut documents = get_documents();

   schema["fields"]["title"]["variants"]["exact"]["exact"] = json!(true);
   documents[1]["fields"] = json!({ "site": [ "b-site" ] });

   let (durable, serving) = build_stores_with(schema, &documents, None).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let shapes = [
      json!({}),
      json!({ "match": "exact" }),
      json!({ "match": "exactFirst" }),
      json!({ "match": "exactWordsFirst" }),
      json!({ "sort": [ { "field": "site", "order": "desc" } ] }),
      json!({ "pins": [ { "id": "filler3", "rank": 1 } ] }),
   ];

   for shape in shapes {
      let mut request = get_meaning_request(json!(null));

      request.as_object_mut().unwrap().extend(shape.as_object().unwrap().clone());

      let plain = serde_json::to_value(search(&engine, request.clone()).await).unwrap();
      let asked = search(&engine, with(request, "chunks", json!({ "weight": 1.0, "meaningScale": "search" }))).await;

      assert_eq!(plain["hits"], remove_chunks(&asked), "{shape}");
      // Exact matching ignores the vectors, so words alone choose the top chunk.
      let top = if shape["match"] == "exact" { "v0" } else { "v1" };

      assert_eq!(list_keys(&get_chunks(&asked, "v"))[0], top, "{shape}");
   }
}

#[tokio::test]
async fn preferred_words_choose_the_top_chunk_of_each_document_in_one_request() {
   let engine = build_engine().await;
   let plain = search(&engine, with(get_ferry_request(), "chunks", json!({}))).await;
   let preferred = search(&engine, with(get_ferry_request(), "chunks", json!({ "prefer": { "exact": [ "ferryboat" ] } }))).await;

   // By score, the broad form comes first in both documents.
   assert_eq!(list_keys(&get_chunks(&plain, "a")), ["a0", "a3", "a1"]);
   assert_eq!(list_keys(&get_chunks(&plain, "b")), ["b0", "b1"]);

   // The chunk with the narrow form comes first where one exists, and nothing changes
   // where none does. The ranking of documents does not change.
   assert_eq!(list_keys(&get_chunks(&preferred, "a")), ["a1", "a0", "a3"]);
   assert_eq!(list_keys(&get_chunks(&preferred, "b")), ["b0", "b1"]);

   let ids = |response: &SearchResponse| response.hits.iter().map(|hit| (hit.id.clone(), hit.score.to_bits())).collect::<Vec<_>>();

   assert_eq!(ids(&plain), ids(&preferred));
}

#[tokio::test]
async fn counts_the_chunks_and_the_matched_ones() {
   let engine = build_engine().await;
   let response = search(&engine, with(get_ferry_request(), "chunks", json!({ "return": 20 }))).await;
   let a = get_hit_json(&response, "a");

   assert_eq!((a["chunkCount"].clone(), a["matchedChunks"].clone(), a["chunks"].as_array().unwrap().len()), (json!(4), json!(3), 4));
   assert_eq!(a["chunks"][3], json!({ "key": "a2", "anchor": "#a2", "score": 0.0, "words": 0.0, "meaning": null, "wholePhrase": false }));

   // `return` limits the chunks, not the counts.
   let one = search(&engine, with(get_ferry_request(), "chunks", json!({ "return": 1 }))).await;
   let a = get_hit_json(&one, "a");

   assert_eq!((a["chunks"].as_array().unwrap().len(), a["chunkCount"].clone(), a["matchedChunks"].clone()), (1, json!(4), json!(3)));
}

#[tokio::test]
async fn a_hit_with_no_matched_chunk_lists_its_chunks_in_order() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "ferry", "harbor" ] },
      "fields": [ "title", "body" ],
      "vector": { "field": "titleVector", "f32": get_vector(0) },
      "chunks": {},
      "k": 20,
   });
   let response = search(&engine, request).await;
   let d = get_hit_json(&response, "d");

   // A match in the document's own field, and a match by the vector alone.
   assert_eq!((get_hit_json(&response, "c")["chunkCount"].clone(), get_chunks(&response, "c")), (json!(0), json!([])));
   assert_eq!((d["chunkCount"].clone(), d["matchedChunks"].clone(), list_keys(&d["chunks"])), (json!(1), json!(0), vec!["d0".to_string()]));
   assert!(get_hit(&response, "d").vector.is_some());
}

#[tokio::test]
async fn chunk_highlights_name_the_form_found_with_its_span() {
   let engine = build_engine().await;
   let request = with(with(get_ferry_request(), "highlight", json!({})), "chunks", json!({ "return": 3 }));
   let response = search(&engine, request).await;
   let a = get_chunks(&response, "a");

   assert_eq!(
      a[0]["highlights"],
      json!([ {
         "field": "body", "variant": "exact", "positions": [ 1, 4 ], "words": [ 0, 1 ], "forms": [ "ferry", "harbor" ],
         "spans": [ [ 4, 9 ], [ 21, 27 ] ],
      } ])
   );
   assert_eq!(a[2]["key"], json!("a1"));
   assert_eq!(a[2]["highlights"][0]["forms"], json!(["ferryboat"]));
   assert_eq!(a[2]["highlights"][0]["words"], json!([0]));

   // The hit's own highlights have only its document-unit fields.
   assert_eq!(serde_json::to_value(get_hit(&response, "c").highlights.as_ref().unwrap()).unwrap()[0]["field"], json!("title"));
   assert!(get_hit(&response, "a").highlights.as_ref().unwrap().is_empty());
}

#[tokio::test]
async fn a_repeated_word_counts_once_and_a_synonym_is_not_a_preferred_word() {
   let (durable, serving) =
      build_stores(&get_documents(), Some(r#"{"formatVersion":1,"variants":{"exact":[{"from":["vessel"],"to":[["ferry"]]}]}}"#)).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let repeated = json!({ "exact": [ "ferryboat", null, [ "ferryboat" ], "ferryboat" ] });
   let response = search(&engine, with(get_ferry_request(), "chunks", json!({ "prefer": repeated }))).await;

   assert_eq!(list_keys(&get_chunks(&response, "a"))[0], "a1");

   // "vessel" finds "ferry" through its synonym, which the highlight names, but a chunk
   // that holds only the synonym does not hold the preferred word: b0 still comes first by
   // its score, and b1 does not move up.
   let request = json!({
      "tokens": { "exact": [ "vessel", "harbor" ] },
      "fields": [ "body" ],
      "highlight": {},
      "chunks": { "prefer": { "exact": [ "vessel" ] } },
      "k": 20,
   });
   let response = search(&engine, request).await;
   let b = get_chunks(&response, "b");

   assert_eq!(list_keys(&b), ["b0", "b1"]);
   assert_eq!(b[0]["highlights"][0]["forms"], json!(["ferry", "harbor"]));
   assert_eq!(b[0]["highlights"][0]["words"], json!([0, 1]));
}

#[tokio::test]
async fn a_repaired_word_is_not_held_as_typed_and_highlights_name_the_typed_index() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "ferry", "harbr" ] },
      "fields": [ "body" ],
      "repair": { "variant": "exact", "minDocs": 1, "minGain": 1 },
      "highlight": {},
      "chunks": { "prefer": { "exact": [ "harbr" ] } },
      "k": 20,
   });
   let response = search(&engine, request).await;
   let a = get_chunks(&response, "a");

   // a3 holds "harbor", which repair found for "harbr", so it is not preferred.
   assert_eq!(response.rewrites[0].replacement, vec!["harbor".to_string()]);
   assert_eq!(list_keys(&a)[0], "a0");
   assert_eq!(a[0]["highlights"][0]["forms"], json!(["ferry", "harbor"]));
   assert_eq!(a[0]["highlights"][0]["words"], json!([0, 1]));
}

#[tokio::test]
async fn the_chunk_score_combines_meaning_and_words_by_the_weight() {
   let engine = build_engine().await;
   let response = search(&engine, get_meaning_request(json!({ "return": 4, "weight": 0.25 }))).await;
   let v = get_hit_json(&response, "v");
   let by_key = |key: &str| v["chunks"].as_array().unwrap().iter().find(|chunk| chunk["key"] == key).unwrap().clone();
   let floored = |similarity: f64| (similarity - 0.2) / 0.8;

   // v1 points along the query, v2 halfway, and v0 nearly away; v3 has no vector.
   for (key, similarity) in [("v0", 0.2 / 1.04f64.sqrt()), ("v1", 1.0), ("v2", 0.5f64.sqrt())] {
      let chunk = by_key(key);
      let meaning = get_number(&chunk["meaning"]);
      let expected = floored(similarity).max(0.0);

      assert!((meaning - expected).abs() < 0.02, "{key}: {meaning} against {expected}");
      assert_eq!(get_number(&chunk["score"]), (0.25 * meaning) + (0.75 * get_number(&chunk["words"])), "{key}");
   }

   assert_eq!(by_key("v3")["meaning"], json!(null));
   assert_eq!(by_key("v3")["score"], by_key("v3")["words"]);
   assert_eq!(v["meaning"], json!({ "titleVector": 1.0 }));

   // By words, the phrase comes first; by meaning alone, the closest chunk does.
   assert_eq!(by_key("v0")["wholePhrase"], json!(true));
   assert_eq!(list_keys(&get_chunks(&search(&engine, get_meaning_request(json!({ "weight": 0.0 }))).await, "v"))[0], "v0");
   assert_eq!(list_keys(&get_chunks(&search(&engine, get_meaning_request(json!({ "weight": 1.0 }))).await, "v"))[0], "v1");
}

#[tokio::test]
async fn the_search_scale_makes_the_closest_chunk_of_the_page_1() {
   let engine = build_engine().await;
   let scaled = search(&engine, get_meaning_request(json!({ "return": 4, "meaningScale": "search" }))).await;
   let plain = search(&engine, get_meaning_request(json!({ "return": 4 }))).await;
   let meanings = |response: &SearchResponse| -> Vec<f64> {
      response.hits.iter().flat_map(|hit| hit.chunks.iter().flat_map(|chunks| &chunks.chunks)).filter_map(|chunk| chunk.meaning).collect()
   };
   let most = meanings(&plain).into_iter().fold(0.0, f64::max);

   assert!(most > 0.0 && most < 1.0 + 1e-9);
   assert_eq!(meanings(&scaled).into_iter().fold(0.0, f64::max), 1.0);
   assert!(meanings(&scaled).iter().zip(meanings(&plain)).all(|(scaled, plain)| (scaled - (plain / most)).abs() < 1e-12));

   // Words, and the meaning of the documents, do not scale.
   assert_eq!(get_hit_json(&scaled, "v")["meaning"], get_hit_json(&plain, "v")["meaning"]);
}

#[tokio::test]
async fn a_request_without_a_chunk_vector_has_no_meaning() {
   let engine = build_engine().await;
   let mut request = get_meaning_request(json!({ "return": 4 }));

   request["vectors"].as_array_mut().unwrap().pop();

   let response = search(&engine, request).await;

   assert!(get_chunks(&response, "v")
      .as_array()
      .unwrap()
      .iter()
      .all(|chunk| chunk["meaning"].is_null() && chunk["score"] == chunk["words"]));
}

#[tokio::test]
async fn the_ranked_vector_gives_meaning_with_no_floor() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "ferry" ] },
      "fields": [ "body" ],
      "vector": { "field": "chunkVector", "f32": encode_vector_value(&get_vector_of(&[(5, 1.0)])) },
      "k": 20,
      "chunks": { "return": 4 },
   });
   let response = search(&engine, request).await;
   let v = get_chunks(&response, "v");
   let v1 = v.as_array().unwrap().iter().find(|chunk| chunk["key"] == "v1").unwrap();

   assert!((get_number(&v1["meaning"]) - 1.0).abs() < 0.02);
   assert_eq!(get_hit_json(&response, "v")["meaning"], json!({}));
}

#[tokio::test]
async fn match_info_measures_each_returned_chunk_and_match_details_only_the_document() {
   let engine = build_engine().await;
   let request = with(
      with(get_ferry_request(), "chunks", json!({ "return": 2, "matchInfo": true })),
      "matchDetails",
      json!({ "fields": [ "title", "body" ] }),
   );
   let response = search(&engine, request).await;
   let a = get_hit_json(&response, "a");

   assert_eq!(a["matchDetails"]["fields"].as_array().unwrap().len(), 1);
   assert_eq!(a["matchDetails"]["fields"][0]["field"], json!("title"));
   assert_eq!(a["chunks"][0]["matchInfo"][0]["field"], json!("body"));
   assert_eq!(a["chunks"][0]["matchInfo"][0]["coverage"], json!(1.0));
   assert_eq!(a["chunks"][1]["key"], json!("a3"));
   assert!(get_number(&a["chunks"][1]["matchInfo"][0]["coverage"]) < 1.0);

   // Match info alone gives no match details on the hits, but the words and weights.
   let info = search(&engine, with(get_ferry_request(), "chunks", json!({ "matchInfo": true }))).await;

   assert!(info.hits.iter().all(|hit| hit.match_details.is_none()));
   assert!(info.match_details.as_ref().unwrap().fields.contains_key("body.exact"));
   assert!(!info.match_details.as_ref().unwrap().fields.contains_key("title.exact"));
   assert!(get_chunks(&info, "a")[0]["matchInfo"].is_array());

   // Without `matchInfo`, the chunks have no match info.
   let plain = search(&engine, with(get_ferry_request(), "chunks", json!({}))).await;

   assert!(get_chunks(&plain, "a")[0].get("matchInfo").is_none());
}

#[tokio::test]
async fn refuses_invalid_chunks() {
   let engine = build_engine().await;
   let ask = |chunks: Value| with(get_ferry_request(), "chunks", chunks);

   assert!(search_error(&engine, ask(json!({ "return": 0 }))).await.contains("chunks.return"));
   assert!(search_error(&engine, ask(json!({ "return": 21 }))).await.contains("chunks.return"));
   assert!(search_error(&engine, ask(json!({ "return": 1.5 }))).await.contains("chunks.return"));
   assert!(search_error(&engine, ask(json!({ "weight": -0.1 }))).await.contains("chunks.weight"));
   assert!(search_error(&engine, ask(json!({ "weight": 1.1 }))).await.contains("chunks.weight"));
   assert!(search_error(&engine, ask(json!({ "prefer": { "exact": [ "ferries" ] } }))).await.contains("tokens.exact sends: ferries"));
   assert!(search_error(&engine, ask(json!({ "prefer": { "loose": [ "ferry" ] } }))).await.contains("tokens.loose sends: ferry"));
   assert!(engine.search(to_request(ask(json!({})))).await.is_ok());
   assert!(serde_json::from_value::<SearchRequest>(json!({ "index": "test", "chunks": { "meaningScale": "page" } })).is_err());
   assert!(serde_json::from_value::<SearchRequest>(json!({ "index": "test", "chunks": { "k": 3 } })).is_err());

   let wildcard =
      json!({ "tokens": { "exact": [ "ferr" ] }, "prefix": { "tokens": [ "ferr" ] }, "chunks": { "prefer": { "exact": [ "ferr" ] } } });

   assert!(search_error(&engine, wildcard).await.contains("chunks.prefer takes no wildcard word: ferr"));
   assert!(search_error(&engine, with(ask(json!({})), "k", json!(201)))
      .await
      .contains("at most 200 hits, and its k (sent or queryDefaults.k) is 201"));
   search(&engine, with(ask(json!({})), "k", json!(200))).await;
}

#[tokio::test]
async fn a_named_chunk_unit_field_is_left_out_without_chunks_as_a_default_one_is() {
   let engine = build_engine().await;
   let highlighted = with(get_ferry_request(), "highlight", json!({ "fields": [ "title", "body" ] }));
   let measured = with(get_ferry_request(), "matchDetails", json!({ "fields": [ "title", "body" ] }));

   // The request of a caller of 0.8 still gets an answer, with no chunk-unit field.
   let plain = search(&engine, highlighted.clone()).await;

   assert!(plain.hits.iter().all(|hit| hit.chunks.is_none()));
   assert_eq!(serde_json::to_value(get_hit(&plain, "c").highlights.as_ref().unwrap()).unwrap()[0]["field"], json!("title"));
   assert!(get_hit(&plain, "a").highlights.as_ref().unwrap().is_empty());

   let plain = search(&engine, measured.clone()).await;
   let fields = serde_json::to_value(&get_hit(&plain, "a").match_details.as_ref().unwrap().fields).unwrap();

   assert_eq!(fields.as_array().unwrap().iter().map(|details| details["field"].clone()).collect::<Vec<_>>(), vec![json!("title")]);
   assert!(!plain.match_details.as_ref().unwrap().fields.contains_key("body.exact"));

   // With chunks, and match info, the chunks give them.
   let chunked = search(&engine, with(highlighted, "chunks", json!({}))).await;

   assert_eq!(get_chunks(&chunked, "a")[0]["highlights"][0]["field"], json!("body"));

   let chunked = search(&engine, with(measured, "chunks", json!({ "matchInfo": true }))).await;

   assert_eq!(get_chunks(&chunked, "a")[0]["matchInfo"][0]["field"], json!("body"));
}

/// The time a cold search takes when each store call waits 10 ms: its dependent rounds.
async fn time_cold_search(stores: &(Arc<dyn BlobStore>, Arc<dyn BlobStore>), request: Value) -> u128 {
   let durable: Arc<dyn BlobStore> = Arc::new(LatencyBlobStore::new(stores.0.clone(), 10));
   let serving: Arc<dyn BlobStore> = Arc::new(LatencyBlobStore::new(stores.1.clone(), 10));
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let started = tokio::time::Instant::now();

   search(&engine, request).await;
   started.elapsed().as_millis()
}

#[tokio::test(start_paused = true)]
async fn word_scores_add_no_round_and_meaning_adds_one() {
   let stores = build_stores(&get_documents(), None).await;
   let request = with(get_ferry_request(), "highlight", json!({ "fields": [ "title" ] }));
   let plain = time_cold_search(&stores, request.clone()).await;
   let words = time_cold_search(&stores, with(request, "chunks", json!({ "return": 10, "prefer": { "exact": [ "ferryboat" ] } }))).await;
   let meaning_plain = time_cold_search(&stores, get_meaning_request(json!(null))).await;
   let meaning = time_cold_search(&stores, get_meaning_request(json!({ "return": 10 }))).await;

   assert_eq!(plain, words);

   // The chunk rows load beside the words, and the vector rows of the chosen chunks follow
   // them: one round more, of 10 ms.
   assert_eq!(meaning, meaning_plain + 10);
}

#[tokio::test]
async fn a_whole_phrase_with_empty_positions_counts_as_the_request_says() {
   let mut documents = get_documents();

   documents.push(json!({
      "id": "e",
      "chunks": [
         { "key": "e0", "fields": { "body": { "exact": [ "harbor", "harbor", "calm", "water", "ferry", "ferry" ] } } },
         { "key": "e1", "fields": { "body": { "exact": [ "harbor", null, "ferry" ] } } },
      ],
   }));

   let (durable, serving) = build_stores(&documents, None).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let find = async |max_empty_between: u32| {
      let request = json!({
         "tokens": { "exact": [ "harbor", null, "ferry" ] },
         "fields": [ "body" ],
         "phrase": { "maxEmptyBetween": max_empty_between },
         "k": 20,
         "chunks": {},
      });
      let chunks = get_chunks(&search(&engine, request).await, "e");

      (list_keys(&chunks), chunks[0]["wholePhrase"].clone())
   };

   // Without empty steps, the words are not neighbors in the query, and the repeats come
   // first; with one, e1 holds them as the whole query in order, above the repeats.
   assert_eq!(find(0).await, (vec!["e0".to_string(), "e1".to_string()], json!(false)));
   assert_eq!(find(1).await, (vec!["e1".to_string(), "e0".to_string()], json!(true)));
}

#[tokio::test]
async fn reads_the_spans_of_chunks_in_every_span_group_of_a_long_document() {
   // 300 chunks span at least three span groups of 128.

   let mut chunks: Vec<Value> = (0..300).map(|index| make_chunk(&format!("q{index}"), &["quiet", "water"])).collect();

   chunks[3] = make_chunk("q3", &["ferry", "to", "harbor"]);
   chunks[290] = make_chunk("q290", &["a", "harbor", "ferry"]);

   let mut documents = get_documents();

   documents.push(json!({ "id": "long", "chunks": chunks }));

   let (durable, serving) = build_stores(&documents, None).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let request = json!({ "tokens": { "exact": [ "harbor", "ferry" ] }, "fields": [ "body" ], "highlight": {}, "k": 20, "chunks": {} });
   let response = search(&engine, request).await;
   let long = get_hit_json(&response, "long");
   let spans = |key: &str| {
      let chunk = long["chunks"].as_array().unwrap().iter().find(|chunk| chunk["key"] == key).unwrap();

      chunk["highlights"][0]["spans"].clone()
   };

   assert_eq!((long["chunkCount"].clone(), long["matchedChunks"].clone()), (json!(300), json!(2)));
   assert_eq!(spans("q3"), json!([[0, 5], [9, 15]]));
   assert_eq!(spans("q290"), json!([[2, 8], [9, 14]]));
}

/// A document of `count` chunks that each hold "ferry", and every tenth "harbor" too, so
/// that the words of one hit fill several posting blocks of 128.
fn make_many(id: &str, count: usize) -> Value {
   let chunks: Vec<Value> = (0..count)
      .map(|index| match index % 10 {
         0 => make_chunk(&format!("m{index}"), &["ferry", "to", "harbor"]),
         _ => make_chunk(&format!("m{index}"), &["one", "ferry"]),
      })
      .collect();

   json!({ "id": id, "chunks": chunks })
}

#[tokio::test]
async fn scores_chunks_whose_words_fill_several_posting_blocks() {
   let mut documents = get_documents();

   documents.push(make_many("many", 300));

   let (durable, serving) = build_stores(&documents, None).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let request = json!({ "tokens": { "exact": [ "ferry", "harbor" ] }, "fields": [ "body" ], "k": 20, "chunks": { "return": 20 } });
   let response = search(&engine, request).await;
   let hit = get_hit(&response, "many");
   let listed = hit.chunks.as_ref().unwrap();
   let chunks = &listed.chunks;
   let keys: Vec<String> = chunks.iter().map(|chunk| chunk.key.clone()).collect();

   // The 30 chunks with both words come first, the earlier first.
   assert_eq!((listed.chunk_count, listed.matched_chunks, chunks.len()), (300, 300, 20));
   assert_eq!(keys[..3], ["m0", "m10", "m20"]);
   assert!(chunks.windows(2).all(|pair| pair[0].score >= pair[1].score));
}

#[tokio::test]
async fn reads_a_hit_of_a_later_segment_and_skips_a_deleted_one() {
   let (durable, serving) = build_stores(&get_documents(), None).await;
   let producer = Producer::new(durable.clone());
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let mut transaction = producer.begin("test").await.unwrap();
   let late = json!({
      "id": "late",
      "chunks": [ make_close_chunk("l0", &[ "ferry", "harbor" ], &[(5, 1.0)]), make_chunk("l1", &[ "ferry" ]) ],
   });

   transaction.upsert_value(&late, Some(2)).unwrap();
   transaction.delete("b", Some(2)).unwrap();
   transaction.commit().await.unwrap();
   engine.build("test").await.unwrap();

   let response = search(&engine, get_meaning_request(json!({}))).await;
   let late = get_hit_json(&response, "late");

   assert!(response.hits.iter().all(|hit| hit.id != "b"));
   assert_eq!((late["chunkCount"].clone(), late["matchedChunks"].clone()), (json!(2), json!(2)));
   assert_eq!(list_keys(&late["chunks"]), ["l0", "l1"]);
   assert_eq!(late["chunks"][0]["wholePhrase"], json!(true));
   assert!((get_number(&late["chunks"][0]["meaning"]) - 1.0).abs() < 0.02);
   assert_eq!(late["chunks"][1]["meaning"], json!(null));
   assert_eq!(list_keys(&get_chunks(&response, "a")), ["a0", "a3", "a1"]);
}

#[tokio::test]
async fn a_hit_scores_the_meaning_of_its_matched_chunks_first_and_no_more_than_the_limit() {
   // 250 chunks: the chunks past the limit are closer than the first ones, and chunk 240,
   // the only one with the word, is the closest.
   let chunks: Vec<Value> = (0..250)
      .map(|index| {
         let key = format!("w{index}");
         let (words, weights): (&[&str], &[(usize, f32)]) = match index {
            240 => (&["harbor", "lights"], &[(5, 1.0)]),
            index if index >= MAX_MEANING_CHUNKS => (&["calm", "water"], &[(5, 0.9), (6, 0.436)]),
            _ => (&["calm", "water"], &[(5, 0.5), (6, 0.866)]),
         };

         make_close_chunk(&key, words, weights)
      })
      .collect();
   let mut documents = get_documents();

   documents.push(json!({ "id": "wide", "chunks": chunks }));

   let (durable, serving) = build_stores(&documents, None).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let mut request = get_meaning_request(json!({ "return": 20, "weight": 1.0 }));

   request["tokens"] = json!({ "exact": [ "harbor" ] });

   let wide = get_chunks(&search(&engine, request).await, "wide");
   let keys = list_keys(&wide);
   let expected: Vec<String> = std::iter::once("w240".to_string()).chain((0..19).map(|index| format!("w{index}"))).collect();

   // Without the limit, chunks w200 and up would come right after w240.
   assert_eq!(keys, expected);
   assert!(wide.as_array().unwrap().iter().all(|chunk| chunk["meaning"].is_number()));
}
