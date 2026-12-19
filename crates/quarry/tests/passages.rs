//! End-to-end checks of passages (docs/query.md#passages): the best children of each
//! returned hit, their scores and highlights, and how many children matched.

use std::sync::Arc;

use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::format::encode_vector_value;
use quarry::producer::producer::Producer;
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

/// The schema, with the given variant of the child-unit field.
fn get_schema_with(body: Value) -> Value {
   json!({
      "fields": {
         "title": { "kind": "text", "variants": { "exact": { "weight": 1.0, "positions": true } } },
         "body": { "kind": "text", "unit": "child", "variants": { "exact": body } },
         "titleVector": { "kind": "vector", "unit": "document", "dims": DIMS },
         "site": { "kind": "keyword", "fast": true },
      },
      "wordList": { "variants": [ "exact" ], "scope": "all" },
   })
}

fn get_vector(axis: usize) -> String {
   let mut vector = vec![0.0f32; DIMS];

   vector[axis] = 1.0;
   encode_vector_value(&vector)
}

/// A child of the given words, with a span for each of them, as if they were separated by
/// one space.
fn make_child(key: &str, words: &[&str]) -> Value {
   let mut spans = Vec::new();
   let mut start = 0;

   for word in words {
      spans.push(json!([start, start + word.len()]));
      start += word.len() + 1;
   }

   json!({ "key": key, "anchor": format!("#{key}"), "fields": { "body": { "exact": words } }, "spans": { "body": { "exact": spans } } })
}

fn get_documents() -> Vec<Value> {
   let mut documents = vec![
      // The broad form scores best, and the narrow form, which the fillers make common,
      // scores last.
      json!({
         "id": "a",
         "vectors": { "titleVector": get_vector(1) },
         "children": [
            make_child("a0", &[ "the", "ferry", "leaves", "the", "harbor" ]),
            make_child("a1", &[ "a", "ferryboat", "waits" ]),
            make_child("a2", &[ "quiet", "water" ]),
            make_child("a3", &[ "harbor", "lights" ]),
         ],
      }),
      // Only the broad form.
      json!({
         "id": "b",
         "vectors": { "titleVector": get_vector(1) },
         "children": [ make_child("b0", &[ "ferry", "to", "the", "harbor" ]), make_child("b1", &[ "one", "ferry" ]) ],
      }),
      // A match in a document-unit field only.
      json!({ "id": "c", "fields": { "title": { "exact": [ "ferry", "harbor" ] } }, "vectors": { "titleVector": get_vector(1) } }),
      // A match by its vector only.
      json!({ "id": "d", "vectors": { "titleVector": get_vector(0) }, "children": [ make_child("d0", &[ "quiet", "water" ]) ] }),
   ];

   for index in 0..8 {
      let children = [make_child(&format!("f{index}"), &["ferry", "times"]), make_child(&format!("g{index}"), &["ferryboat", "times"])];

      documents.push(json!({ "id": format!("filler{index}"), "vectors": { "titleVector": get_vector(2) }, "children": children }));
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

fn get_passages(response: &SearchResponse, id: &str) -> Value {
   serde_json::to_value(get_hit(response, id).passages.as_ref().unwrap()).unwrap()
}

fn list_keys(passages: &Value) -> Vec<String> {
   passages["best"].as_array().unwrap().iter().map(|passage| passage["child"]["key"].as_str().unwrap().to_string()).collect()
}

fn get_ferry_request() -> Value {
   json!({ "tokens": { "exact": [ [ "ferryboat", "ferry" ], "harbor" ] }, "fields": [ "title", "body" ], "k": 20 })
}

fn with(mut request: Value, key: &str, value: Value) -> Value {
   request[key] = value;
   request
}

#[tokio::test]
async fn without_the_option_the_response_is_the_same() {
   let request = with(get_ferry_request(), "highlight", json!({}));
   let plain = search(&build_engine().await, request.clone()).await;
   let asked = search(&build_engine().await, with(request, "passages", json!({ "k": 10 }))).await;
   let plain_json = serde_json::to_value(&plain).unwrap();
   let mut asked_json = serde_json::to_value(&asked).unwrap();

   for hit in asked_json["hits"].as_array_mut().unwrap() {
      assert!(hit.as_object_mut().unwrap().remove("passages").is_some());
   }

   assert!(plain.hits.iter().all(|hit| hit.passages.is_none()));
   assert!(!plain_json.to_string().contains("passages") && !plain_json.to_string().contains("forms"));

   // The ranking, scores, best children, and highlights are the same; only the reads grow.
   assert_eq!(plain_json["hits"], asked_json["hits"]);
   assert_eq!(plain_json["candidates"], asked_json["candidates"]);
}

#[tokio::test]
async fn the_first_passage_is_the_lexical_best_child_with_the_same_score() {
   let engine = build_engine().await;
   let request = json!({ "tokens": { "exact": [ [ "ferryboat", "ferry" ] ] }, "fields": [ "title", "body" ], "k": 20, "passages": {} });
   let response = search(&engine, request).await;

   // A query of one word has no pair, so the phrase share is 0 and the order is the
   // lexical one.
   for hit in response.hits.iter().filter(|hit| hit.best_child.is_some()) {
      let passages = hit.passages.as_ref().unwrap();
      let first = &passages.best[0];

      // No document-unit match and no breadth bonus: the lexical score is the child score.
      assert_eq!(first.child, hit.best_child, "{}", hit.id);
      assert_eq!(first.score.to_bits(), hit.lexical.unwrap().score.to_bits(), "{}", hit.id);
      assert!(passages.best.iter().all(|passage| passage.phrase_share == 0.0 && !passage.whole_phrase), "{}", hit.id);
   }
}

#[tokio::test]
async fn preferred_words_choose_the_passage_of_each_document_in_one_request() {
   let engine = build_engine().await;
   let plain = search(&engine, with(get_ferry_request(), "passages", json!({}))).await;
   let preferred = search(&engine, with(get_ferry_request(), "passages", json!({ "prefer": { "exact": [ "ferryboat" ] } }))).await;

   // By score, the broad form leads in both documents.
   assert_eq!(list_keys(&get_passages(&plain, "a")), ["a0", "a3", "a1"]);
   assert_eq!(list_keys(&get_passages(&plain, "b")), ["b0", "b1"]);

   // The child with the narrow form comes first where one exists, and nothing changes
   // where none does. The ranking of documents does not change.
   let a = get_passages(&preferred, "a");

   assert_eq!(list_keys(&a), ["a1", "a0", "a3"]);
   assert_eq!(a["best"][0]["preferred"], json!(1));
   assert_eq!(a["best"][1]["preferred"], json!(0));
   assert_eq!(list_keys(&get_passages(&preferred, "b")), ["b0", "b1"]);

   let ids = |response: &SearchResponse| response.hits.iter().map(|hit| (hit.id.clone(), hit.score.to_bits())).collect::<Vec<_>>();

   assert_eq!(ids(&plain), ids(&preferred));
}

#[tokio::test]
async fn counts_the_children_and_the_matched_ones_with_their_median() {
   let engine = build_engine().await;
   let response = search(&engine, with(get_ferry_request(), "passages", json!({ "k": 20 }))).await;
   let a = get_passages(&response, "a");
   let b = get_passages(&response, "b");
   let score = |passages: &Value, index: usize| passages["best"][index]["score"].as_f64().unwrap();
   let mut scores = [score(&a, 0), score(&a, 1), score(&a, 2)];

   scores.sort_by(f64::total_cmp);
   assert_eq!((a["children"].clone(), a["matched"].clone()), (json!(4), json!(3)));
   assert_eq!(a["median"].as_f64().unwrap(), scores[1]);
   assert_eq!((b["children"].clone(), b["matched"].clone()), (json!(2), json!(2)));
   assert_eq!(b["median"].as_f64().unwrap(), (score(&b, 0) + score(&b, 1)) / 2.0);

   // `k` limits the passages, not the counts.
   let one = search(&engine, with(get_ferry_request(), "passages", json!({ "k": 1 }))).await;
   let a = get_passages(&one, "a");

   assert_eq!((a["best"].as_array().unwrap().len(), a["matched"].clone()), (1, json!(3)));
}

#[tokio::test]
async fn a_hit_with_no_matched_child_has_no_passage() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "ferry", "harbor" ] },
      "fields": [ "title", "body" ],
      "vector": { "field": "titleVector", "f32": get_vector(0) },
      "passages": {},
      "k": 20,
   });
   let response = search(&engine, request).await;

   // A match in the document's own field, and a match by the vector alone.
   assert_eq!(get_passages(&response, "c"), json!({ "children": 0, "matched": 0, "best": [] }));
   assert_eq!(get_passages(&response, "d"), json!({ "children": 1, "matched": 0, "best": [] }));
   assert!(get_hit(&response, "d").vector.is_some());
}

#[tokio::test]
async fn passage_highlights_name_the_form_found_with_its_span() {
   let engine = build_engine().await;
   let request = with(with(get_ferry_request(), "highlight", json!({})), "passages", json!({ "k": 3 }));
   let response = search(&engine, request).await;
   let a = get_passages(&response, "a");

   assert_eq!(
      a["best"][0],
      json!({
         "index": 0,
         "child": { "key": "a0", "anchor": "#a0" },
         "wholePhrase": false,
         "score": a["best"][0]["score"],
         "wordScore": a["best"][0]["wordScore"],
         "phraseShare": 0.0,
         "preferred": 0,
         "highlights": [ {
            "field": "body", "variant": "exact", "positions": [ 1, 4 ], "words": [ 0, 1 ], "forms": [ "ferry", "harbor" ],
            "spans": [ [ 4, 9 ], [ 21, 27 ] ],
         } ],
      })
   );
   assert_eq!(a["best"][2]["child"]["key"], json!("a1"));
   assert_eq!(a["best"][2]["highlights"][0]["forms"], json!(["ferryboat"]));
   assert_eq!(a["best"][2]["highlights"][0]["words"], json!([0]));

   // The hit's own highlights still have `child` and no `forms`.
   let own = serde_json::to_value(get_hit(&response, "a").highlights.as_ref().unwrap()).unwrap();

   assert_eq!(
      own,
      json!([ { "field": "body", "variant": "exact", "child": 0, "positions": [ 1, 4 ], "words": [ 0, 1 ], "spans": [ [ 4, 9 ], [ 21, 27 ] ] } ])
   );
}

#[tokio::test]
async fn a_repeated_word_counts_once_and_a_synonym_is_not_a_preferred_word() {
   let (durable, serving) =
      build_stores(&get_documents(), Some(r#"{"formatVersion":1,"variants":{"exact":[{"from":["vessel"],"to":[["ferry"]]}]}}"#)).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let repeated = json!({ "exact": [ "ferryboat", null, [ "ferryboat" ], "ferryboat" ] });
   let response = search(&engine, with(get_ferry_request(), "passages", json!({ "prefer": repeated }))).await;

   assert_eq!(get_passages(&response, "a")["best"][0]["preferred"], json!(1));

   // "vessel" finds "ferry" through its synonym, which the highlight names, but a child that
   // holds only the synonym does not hold the preferred word.
   let request = json!({
      "tokens": { "exact": [ "vessel", "harbor" ] },
      "fields": [ "body" ],
      "highlight": {},
      "passages": { "prefer": { "exact": [ "vessel" ] } },
      "k": 20,
   });
   let response = search(&engine, request).await;
   let b = get_passages(&response, "b");

   assert_eq!(b["best"][0]["preferred"], json!(0));
   assert_eq!(b["best"][0]["highlights"][0]["forms"], json!(["ferry", "harbor"]));
   assert_eq!(b["best"][0]["highlights"][0]["words"], json!([0, 1]));
}

#[tokio::test]
async fn a_repaired_word_is_not_held_as_typed_and_highlights_name_the_typed_index() {
   let engine = build_engine().await;
   let request = json!({
      "tokens": { "exact": [ "ferry", "harbr" ] },
      "fields": [ "body" ],
      "repair": { "variant": "exact", "minDocs": 1, "minGain": 1 },
      "highlight": {},
      "passages": { "prefer": { "exact": [ "harbr" ] } },
      "k": 20,
   });
   let response = search(&engine, request).await;
   let b = get_passages(&response, "b");

   assert_eq!(response.rewrites[0].replacement, vec!["harbor".to_string()]);
   assert_eq!(b["best"][0]["preferred"], json!(0));
   assert_eq!(b["best"][0]["highlights"][0]["forms"], json!(["ferry", "harbor"]));
   assert_eq!(b["best"][0]["highlights"][0]["words"], json!([0, 1]));
}

#[tokio::test]
async fn refuses_invalid_passages() {
   let engine = build_engine().await;
   let ask = |passages: Value| with(get_ferry_request(), "passages", passages);

   assert!(search_error(&engine, ask(json!({ "k": 0 }))).await.contains("passages.k"));
   assert!(search_error(&engine, ask(json!({ "k": 21 }))).await.contains("passages.k"));
   assert!(search_error(&engine, ask(json!({ "k": 1.5 }))).await.contains("passages.k"));
   assert!(search_error(&engine, ask(json!({ "prefer": { "exact": [ "ferries" ] } }))).await.contains("tokens.exact sends: ferries"));
   assert!(search_error(&engine, ask(json!({ "prefer": { "loose": [ "ferry" ] } }))).await.contains("tokens.loose sends: ferry"));

   let vector_only = json!({ "vector": { "field": "titleVector", "f32": get_vector(0) }, "passages": {} });

   assert!(search_error(&engine, vector_only).await.contains("passages needs tokens"));

   let wildcard =
      json!({ "tokens": { "exact": [ "ferr" ] }, "prefix": { "tokens": [ "ferr" ] }, "passages": { "prefer": { "exact": [ "ferr" ] } } });

   assert!(search_error(&engine, wildcard).await.contains("passages.prefer takes no wildcard word: ferr"));
   assert!(search_error(&engine, with(ask(json!({})), "k", json!(201)))
      .await
      .contains("at most 200 hits, and its k (sent or queryDefaults.k) is 201"));
   search(&engine, with(ask(json!({})), "k", json!(200))).await;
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
async fn passages_add_no_round() {
   let stores = build_stores(&get_documents(), None).await;
   let request = with(get_ferry_request(), "highlight", json!({}));
   let plain = time_cold_search(&stores, request.clone()).await;
   let asked = time_cold_search(&stores, with(request, "passages", json!({ "k": 10, "prefer": { "exact": [ "ferryboat" ] } }))).await;

   assert_eq!(plain, asked);
}

#[tokio::test]
async fn the_phrase_share_counts_empty_positions_as_the_request_says() {
   let mut documents = get_documents();

   documents.push(json!({
      "id": "e",
      "children": [ { "key": "e0", "fields": { "body": { "exact": [ "harbor", null, "ferry" ] } } } ],
   }));

   let (durable, serving) = build_stores(&documents, None).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let share = async |max_empty_between: u32| {
      let request = json!({
         "tokens": { "exact": [ "harbor", null, "ferry" ] },
         "fields": [ "body" ],
         "phrase": { "maxEmptyBetween": max_empty_between },
         "k": 20,
         "passages": {},
      });

      let passage = get_passages(&search(&engine, request).await, "e")["best"][0].clone();

      (passage["phraseShare"].clone(), passage["wholePhrase"].clone())
   };

   // Without empty steps, the words are not neighbors in the query; with one, they are,
   // and the child holds them as the whole query in order.
   assert_eq!(share(0).await, (json!(0.0), json!(false)));
   assert_eq!(share(1).await, (json!(1.0), json!(true)));
}

#[tokio::test]
async fn reads_the_spans_of_children_in_every_span_group_of_a_long_document() {
   // 300 children span at least three span groups of 128.

   let mut children: Vec<Value> = (0..300).map(|index| make_child(&format!("q{index}"), &["quiet", "water"])).collect();

   children[3] = make_child("q3", &["ferry", "to", "harbor"]);
   children[290] = make_child("q290", &["a", "harbor", "ferry"]);

   let mut documents = get_documents();

   documents.push(json!({ "id": "long", "children": children }));

   let (durable, serving) = build_stores(&documents, None).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let request = json!({ "tokens": { "exact": [ "harbor", "ferry" ] }, "fields": [ "body" ], "highlight": {}, "k": 20, "passages": {} });
   let passages = get_passages(&search(&engine, request).await, "long");
   let spans = |key: &str| {
      let passage = passages["best"].as_array().unwrap().iter().find(|passage| passage["child"]["key"] == key).unwrap();

      passage["highlights"][0]["spans"].clone()
   };

   assert_eq!((passages["children"].clone(), passages["matched"].clone()), (json!(300), json!(2)));
   assert_eq!(spans("q3"), json!([[0, 5], [9, 15]]));
   assert_eq!(spans("q290"), json!([[2, 8], [9, 14]]));
}

/// A document of `count` children that each hold "ferry", and every tenth "harbor" too, so
/// that the words of one hit fill several posting blocks of 128.
fn make_many(id: &str, count: usize) -> Value {
   let children: Vec<Value> = (0..count)
      .map(|index| match index % 10 {
         0 => make_child(&format!("m{index}"), &["ferry", "to", "harbor"]),
         _ => make_child(&format!("m{index}"), &["one", "ferry"]),
      })
      .collect();

   json!({ "id": id, "children": children })
}

#[tokio::test]
async fn scores_children_whose_words_fill_several_posting_blocks() {
   let mut documents = get_documents();

   documents.push(make_many("many", 300));

   let (durable, serving) = build_stores(&documents, None).await;
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let request = json!({ "tokens": { "exact": [ "ferry" ] }, "fields": [ "body" ], "k": 20, "passages": { "k": 20 } });
   let response = search(&engine, request).await;
   let hit = get_hit(&response, "many");
   let passages = hit.passages.as_ref().unwrap();

   assert_eq!((passages.children, passages.matched, passages.best.len()), (300, 300, 20));
   assert_eq!(passages.best[0].word_score.to_bits(), hit.lexical.unwrap().score.to_bits());
   assert!(passages.best.windows(2).all(|pair| pair[0].word_score >= pair[1].word_score));
}

#[tokio::test]
async fn reads_a_hit_of_a_later_segment_and_skips_a_deleted_one() {
   let (durable, serving) = build_stores(&get_documents(), None).await;
   let producer = Producer::new(durable.clone());
   let engine = Engine::new(EngineOptions::new(durable, serving));
   let mut transaction = producer.begin("test").await.unwrap();

   transaction
      .upsert_value(
         &json!({ "id": "late", "children": [ make_child("l0", &[ "ferry", "harbor" ]), make_child("l1", &[ "ferry" ]) ] }),
         Some(2),
      )
      .unwrap();
   transaction.delete("b", Some(2)).unwrap();
   transaction.commit().await.unwrap();
   engine.build("test").await.unwrap();

   let response = search(&engine, with(get_ferry_request(), "passages", json!({}))).await;
   let late = get_passages(&response, "late");

   assert!(response.hits.iter().all(|hit| hit.id != "b"));
   assert_eq!((late["children"].clone(), late["matched"].clone()), (json!(2), json!(2)));
   assert_eq!(list_keys(&late), ["l0", "l1"]);
   assert_eq!(late["best"][0]["wholePhrase"], json!(true));
   assert_eq!(list_keys(&get_passages(&response, "a")), ["a0", "a3", "a1"]);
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
      json!({ "match": "exact" }),
      json!({ "match": "exactFirst" }),
      json!({ "match": "exactWordsFirst" }),
      json!({ "sort": [ { "field": "site", "order": "desc" } ] }),
      json!({ "pins": [ { "id": "filler3", "rank": 1 } ] }),
   ];

   for shape in shapes {
      let mut request = get_ferry_request();

      request.as_object_mut().unwrap().extend(shape.as_object().unwrap().clone());

      let plain = serde_json::to_value(search(&engine, request.clone()).await).unwrap();
      let asked = search(&engine, with(request, "passages", json!({}))).await;
      let mut asked_json = serde_json::to_value(&asked).unwrap();

      for hit in asked_json["hits"].as_array_mut().unwrap() {
         assert!(hit.as_object_mut().unwrap().remove("passages").is_some(), "{shape}");
      }

      assert_eq!(plain["hits"], asked_json["hits"], "{shape}");
      assert_eq!(list_keys(&get_passages(&asked, "a"))[0], "a0", "{shape}");
   }
}
