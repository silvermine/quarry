//! End-to-end checks of the alternative weight (docs/ranking.md#alternative-weight): a
//! match at a position that holds several tokens counts less, in the impacts that every
//! build writes and in what a search reads, and skipping still returns exactly what a
//! brute-force scorer of the documents returns.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};

use quarry::build::impacts::{get_bm25_score, get_idf, get_impact_scale, quantize_impact};
use quarry::engine::{Engine, EngineOptions};
use quarry::formats::crc64nvme::crc64nvme_base64;
use quarry::manifest::manifest::get_log_key;
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::query::search::SearchResponse;
use quarry::schema::index_schema::{parse_index_schema, Bm25};
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const HALF_AT: f64 = 20.0;
const STEEPNESS: f64 = 4.27;

/// A schema with a document-unit and a chunk-unit field, each with or without the weight.
fn get_schema(is_weighted: bool) -> Value {
   let mut variant = json!({ "weight": 1.0, "positions": true, "spans": true });

   if is_weighted {
      variant["alternativeWeight"] = json!({ "halfAt": HALF_AT, "steepness": STEEPNESS });
   }

   json!({
      "fields": {
         "body": { "kind": "text", "variants": { "exact": variant } },
         "passage": { "kind": "text", "unit": "chunk", "variants": { "exact": variant } },
      },
   })
}

/// The weight of a match at a position of `count` tokens, written out as the
/// documentation gives it, apart from the engine's own code.
fn get_weight(count: usize) -> f64 {
   1.0 / (1.0 + ((count as f64).log2() / HALF_AT.log2()).powf(STEEPNESS))
}

/// A small deterministic generator, so a failure repeats.
struct Generator(u64);

impl Generator {
   fn next(&mut self, below: usize) -> usize {
      self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
      ((self.0 >> 33) as usize) % below
   }

   /// A number below `below`, low numbers far more often than high ones.
   fn next_skewed(&mut self, below: usize) -> usize {
      let limit = 1 + self.next(below);

      self.next(limit)
   }
}

/// A document's body: positions of one common word, or of several rare ones at once.
fn make_body(generator: &mut Generator) -> Vec<Value> {
   let length = 3 + generator.next(10);

   (0..length)
      .map(|_| {
         if generator.next(100) >= 20 {
            return json!(format!("w{}", generator.next_skewed(30)));
         }

         let count = [2, 3, 5, 10, 20, 49][generator.next(6)];
         let first = generator.next(64 - count + 1);

         json!((first..first + count).map(|index| format!("v{index}")).collect::<Vec<String>>())
      })
      .collect()
}

fn get_spans(tokens: &[Value]) -> Vec<Value> {
   (0..tokens.len()).map(|index| json!([index * 4, index * 4 + 2])).collect()
}

fn make_document(id: usize, body: &[Value], passage: Option<&[Value]>) -> Value {
   let mut document = json!({
      "id": format!("d{id:04}"),
      "fields": { "body": { "exact": body } },
      "spans": { "body": { "exact": get_spans(body) } },
   });

   if let Some(passage) = passage {
      document["chunks"] = json!([
         { "key": "c0", "fields": { "passage": { "exact": [ "w0", "w1" ] } }, "spans": { "passage": { "exact": [ [0, 2], [4, 6] ] } } },
         { "key": "c1", "fields": { "passage": { "exact": passage } }, "spans": { "passage": { "exact": get_spans(passage) } } },
      ]);
   }

   document
}

fn get_documents(count: usize, seed: u64) -> Vec<Value> {
   let mut generator = Generator(seed);

   (0..count).map(|id| make_document(id, &make_body(&mut generator), None)).collect()
}

async fn build(store: &Arc<dyn BlobStore>, schema: Value, documents: &[Value]) {
   let producer = Producer::new(store.clone());
   let mut transaction = producer.begin_replace("test", Some(parse_index_schema(schema).unwrap()), Some(1)).await.unwrap();

   for document in documents {
      transaction.upsert_value(document, Some(1)).unwrap();
   }
   transaction.commit().await.unwrap();
   Engine::new(EngineOptions::new(store.clone(), store.clone())).build("test").await.unwrap();
}

/// Add documents in one more transaction, with settings that keep a delta from a merge
/// or that merge it, and build.
async fn add(store: &Arc<dyn BlobStore>, documents: &[Value], delta_ratio: f64) {
   let producer = Producer::new(store.clone());
   let mut transaction = producer.begin("test").await.unwrap();

   transaction.set_settings(&[("mergeDeltaBytesRatio".to_string(), delta_ratio)].into_iter().collect()).unwrap();

   for document in documents {
      transaction.upsert_value(document, Some(1)).unwrap();
   }
   transaction.commit().await.unwrap();
   Engine::new(EngineOptions::new(store.clone(), store.clone())).build("test").await.unwrap();
}

async fn build_store(schema: Value, documents: &[Value]) -> Arc<dyn BlobStore> {
   let store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());

   build(&store, schema, documents).await;
   store
}

async fn search(store: &Arc<dyn BlobStore>, mut request: Value) -> SearchResponse {
   request["index"] = json!("test");
   Engine::new(EngineOptions::new(store.clone(), store.clone()))
      .search(serde_json::from_value::<SearchRequest>(request).unwrap())
      .await
      .unwrap()
}

async fn read_newest_manifest(store: &Arc<dyn BlobStore>) -> Value {
   let mut epoch = 1;

   while store.get(&format!("indexes/test/{}", get_log_key(epoch + 1)), None).await.is_ok() {
      epoch += 1;
   }

   serde_json::from_slice(&store.get(&format!("indexes/test/{}", get_log_key(epoch)), None).await.unwrap()).unwrap()
}

/// Each document's body as (token, count of tokens at its position) for each token.
fn list_occurrences(document: &Value) -> Vec<(String, usize)> {
   let body = document["fields"]["body"]["exact"].as_array().unwrap();

   body
      .iter()
      .flat_map(|position| match position {
         Value::Array(tokens) => tokens.iter().map(|token| (token.as_str().unwrap().to_string(), tokens.len())).collect(),
         other => vec![(other.as_str().unwrap().to_string(), 1)],
      })
      .collect()
}

/// Score every document by the documentation's rules, with nothing skipped, in one base
/// segment: BM25 with the summed weights as term frequency, quantized by the segment's
/// largest score, each query word's contribution added in query order. Returns the
/// documents with a score above 0, best first, ties to the earlier document.
fn score_brute_force(documents: &[Value], query: &[&str]) -> Vec<(String, f64)> {
   let bm25 = Bm25 { k1: 1.2, b: 0.5 };
   let units = documents.len() as f64;
   let lengths: Vec<f64> = documents.iter().map(|document| document["fields"]["body"]["exact"].as_array().unwrap().len() as f64).collect();
   let average = lengths.iter().sum::<f64>() / units;
   let mut frequencies: Vec<HashMap<String, f64>> = Vec::new();
   let mut holders: HashMap<String, f64> = HashMap::new();

   for document in documents {
      let mut unit: HashMap<String, f64> = HashMap::new();

      for (token, count) in list_occurrences(document) {
         *unit.entry(token).or_default() += get_weight(count);
      }
      for token in unit.keys() {
         *holders.entry(token.clone()).or_default() += 1.0;
      }
      frequencies.push(unit);
   }

   let get_score =
      |index: usize, token: &str, frequency: f64| get_bm25_score(get_idf(units, holders[token]), frequency, lengths[index], average, &bm25);
   let largest = frequencies
      .iter()
      .enumerate()
      .flat_map(|(index, unit)| unit.iter().map(move |(token, &frequency)| get_score(index, token, frequency)))
      .fold(0.0, f64::max);
   let scale = get_impact_scale(largest);
   let mut scored: Vec<(String, f64)> = documents
      .iter()
      .enumerate()
      .map(|(index, document)| {
         let score = query
            .iter()
            .filter_map(|token| frequencies[index].get(*token).map(|&frequency| (token, frequency)))
            .fold(0.0, |sum, (token, frequency)| sum + (f64::from(quantize_impact(get_score(index, token, frequency), scale)) / scale));

         (document["id"].as_str().unwrap().to_string(), score)
      })
      .filter(|(_, score)| *score > 0.0)
      .collect();

   scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
   scored
}

fn list_lexical(response: &SearchResponse) -> Vec<(String, f64)> {
   response.hits.iter().map(|hit| (hit.id.clone(), hit.lexical.as_ref().unwrap().score)).collect()
}

fn get_word_request(query: &[&str], depth: usize) -> Value {
   json!({ "tokens": { "exact": query }, "fields": [ "body" ], "k": 10, "depth": depth, "phrase": { "enabled": false } })
}

/// Check that skipping and an exhaustive search both return the brute-force scores, bit
/// for bit, in its order.
async fn assert_brute_force(store: &Arc<dyn BlobStore>, documents: &[Value]) {
   for query in [vec!["v30"], vec!["v30", "w0"], vec!["w1", "v12", "v40"], vec!["w0"]] {
      let expected: Vec<(String, f64)> = score_brute_force(documents, &query).into_iter().take(10).collect();
      let skipped = list_lexical(&search(store, get_word_request(&query, 10)).await);
      let whole = list_lexical(&search(store, get_word_request(&query, 2000)).await);

      assert_eq!(skipped, expected, "{query:?}");
      assert_eq!(whole, expected, "{query:?}");
   }
}

#[tokio::test]
async fn skipping_returns_what_a_brute_force_scorer_of_the_weights_returns() {
   let documents = get_documents(900, 7);
   let store = build_store(get_schema(true), &documents).await;
   let unweighted = score_brute_force(&documents, &["v30"]);

   // Enough holders that the lists are blocked and the depth prunes.
   assert!(unweighted.len() > 300, "{}", unweighted.len());
   assert_brute_force(&store, &documents).await;
}

#[tokio::test]
async fn a_merge_writes_the_same_weights_from_the_source_rows() {
   let documents = get_documents(900, 11);
   let store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());

   build(&store, get_schema(true), &documents[..300]).await;
   add(&store, &documents[300..], 0.25).await;

   let manifest = read_newest_manifest(&store).await;
   let segments = manifest["segments"].as_array().unwrap();

   assert_eq!(manifest["kind"], "merge");
   assert_eq!(segments.len(), 1);
   assert!(segments[0]["alternatives"]["data"].is_string());
   assert_brute_force(&store, &documents).await;
}

#[tokio::test]
async fn a_delta_weighs_its_own_matches_and_writes_its_counts() {
   let one = vec![json!("v1")];
   let three = vec![json!(["v1", "v2", "v3"])];
   let crowded = vec![json!((0..49).map(|index| format!("v{index}")).collect::<Vec<String>>())];
   let store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());

   build(&store, get_schema(true), &get_documents(50, 3)).await;
   add(&store, &[make_document(900, &crowded, None), make_document(901, &one, None), make_document(902, &three, None)], 2.0).await;

   let manifest = read_newest_manifest(&store).await;
   let delta = manifest["segments"].as_array().unwrap().last().unwrap().clone();
   let response = search(&store, get_word_request(&["v1"], 100)).await;
   let delta_hits: Vec<String> = response.hits.iter().map(|hit| hit.id.clone()).filter(|id| id.starts_with("d09")).collect();

   assert_eq!(delta["kind"], "delta");
   assert_eq!(delta["alternatives"]["fields"], json!(["body.exact"]));
   assert_eq!(delta_hits, vec!["d0901", "d0902", "d0900"]);
}

/// The hits of a search as JSON, without its reads, for comparing two indexes.
async fn get_hits(store: &Arc<dyn BlobStore>, request: Value) -> Value {
   serde_json::to_value(search(store, request).await).unwrap()["hits"].clone()
}

fn list_full_requests() -> Vec<Value> {
   let chunks = json!({ "return": 2, "matchInfo": true });

   [vec!["w0"], vec!["w0", "w1"], vec!["w2", "w0", "w5"]]
      .into_iter()
      .flat_map(|query| {
         let fields = json!(["body", "passage"]);

         [
            json!({ "tokens": { "exact": query }, "fields": fields, "k": 10, "chunks": chunks, "highlight": { "fields": [ "body" ] } }),
            json!({ "tokens": { "exact": query }, "fields": fields, "k": 10, "phrase": { "mode": "adjacent" }, "matchDetails": {} }),
         ]
      })
      .collect()
}

#[tokio::test]
async fn with_one_token_at_each_position_the_weight_changes_nothing() {
   let mut generator = Generator(5);
   let documents: Vec<Value> = (0..200)
      .map(|id| {
         let words = |generator: &mut Generator| -> Vec<Value> {
            (0..3 + generator.next(8)).map(|_| json!(format!("w{}", generator.next_skewed(10)))).collect()
         };
         let body = words(&mut generator);
         let passage = words(&mut generator);

         make_document(id, &body, Some(&passage))
      })
      .collect();
   let plain = build_store(get_schema(false), &documents).await;
   let weighted = build_store(get_schema(true), &documents).await;
   let plain_manifest = read_newest_manifest(&plain).await;
   let weighted_manifest = read_newest_manifest(&weighted).await;

   assert!(plain_manifest["segments"][0].get("alternatives").is_none());
   assert!(weighted_manifest["segments"][0]["chunkAlternatives"]["data"].is_string());
   assert_eq!(plain_manifest["segments"][0]["impactScale"], weighted_manifest["segments"][0]["impactScale"]);

   for request in list_full_requests() {
      assert_eq!(get_hits(&plain, request.clone()).await, get_hits(&weighted, request).await);
   }
}

/// A document whose first chunk holds a word among 20 alternatives, like a heading that
/// lists many items, and whose second chunk holds it alone.
fn make_heading_document() -> Value {
   let crowded = json!((0..20).map(|index| format!("v{index}")).collect::<Vec<String>>());
   let chunk = |key: &str, tokens: Value| {
      let spans = get_spans(tokens.as_array().unwrap());

      json!({ "key": key, "fields": { "passage": { "exact": tokens } }, "spans": { "passage": { "exact": spans } } })
   };

   json!({
      "id": "heading",
      "fields": { "body": { "exact": [ "w0" ] } },
      "spans": { "body": { "exact": [ [0, 2] ] } },
      "chunks": [ chunk("list", json!([ crowded ])), chunk("one", json!([ "w1", "v7" ])) ],
   })
}

fn get_top_chunk(response: &SearchResponse) -> String {
   serde_json::to_value(&response.hits[0]).unwrap()["chunks"][0]["key"].as_str().unwrap().to_string()
}

fn get_chunk_request() -> Value {
   json!({ "tokens": { "exact": [ "v7" ] }, "fields": [ "passage" ], "k": 1, "chunks": { "return": 2 } })
}

/// Rewrite the newest manifest without the alternative counts of its segments, as a
/// segment built before version 0.10 has none.
async fn remove_alternative_counts(store: &Arc<dyn BlobStore>) {
   let mut epoch = 1;

   while store.get(&format!("indexes/test/{}", get_log_key(epoch + 1)), None).await.is_ok() {
      epoch += 1;
   }

   let key = format!("indexes/test/{}", get_log_key(epoch));
   let mut manifest: Value = serde_json::from_slice(&store.get(&key, None).await.unwrap()).unwrap();

   for segment in manifest["segments"].as_array_mut().unwrap() {
      let segment = segment.as_object_mut().unwrap();

      assert!(segment.remove("alternatives").is_some() | segment.remove("chunkAlternatives").is_some());
   }

   let body = bytes::Bytes::from(serde_json::to_vec(&manifest).unwrap());

   store.delete(&key).await.unwrap();
   store.put_if_absent(&key, body.clone(), &crc64nvme_base64(&body)).await.unwrap();
}

#[tokio::test]
async fn a_hit_shows_the_chunk_where_the_word_stands_alone() {
   let documents = vec![make_heading_document()];
   let plain = build_store(get_schema(false), &documents).await;
   let weighted = build_store(get_schema(true), &documents).await;

   // Unweighted, the two chunks tie, and the earlier one wins.
   assert_eq!(get_top_chunk(&search(&plain, get_chunk_request()).await), "list");
   assert_eq!(get_top_chunk(&search(&weighted, get_chunk_request()).await), "one");

   // A segment without the counts scores its chunks as before.
   remove_alternative_counts(&weighted).await;
   assert_eq!(get_top_chunk(&search(&weighted, get_chunk_request()).await), "list");
}

#[tokio::test]
async fn a_phrase_through_a_crowded_position_earns_its_lower_weight() {
   let crowded = json!((0..49).map(|index| format!("v{index}")).collect::<Vec<String>>());
   let documents = vec![make_document(0, &[json!("w9"), crowded], None), make_document(1, &[json!("w9"), json!("v3")], None)];
   let store = build_store(get_schema(true), &documents).await;
   let get_scores =
      |response: SearchResponse| -> HashMap<String, f64> { response.hits.into_iter().map(|hit| (hit.id, hit.score)).collect() };
   let request = |mode: &str, is_enabled: bool| json!({ "tokens": { "exact": [ "w9", "v3" ] }, "fields": [ "body" ], "phrase": { "enabled": is_enabled, "mode": mode } });

   for mode in ["adjacent", "proximity"] {
      let with = get_scores(search(&store, request(mode, true)).await);
      let without = get_scores(search(&store, request(mode, false)).await);
      let bonus = |id: &str| with[id] - without[id];
      let ratio = bonus("d0000") / bonus("d0001");

      assert!((ratio - get_weight(49)).abs() < 1e-9, "{mode}: {ratio}");
   }
}

/// One posting space of the brute-force scorer: each unit's occurrences, as (token, count
/// of tokens at its position), and its length.
struct Space {
   units: Vec<Vec<(String, usize)>>,
   lengths: Vec<f64>,
}

impl Space {
   fn from_lists<'a>(lists: impl Iterator<Item = &'a Value>) -> Space {
      let positions: Vec<&Vec<Value>> = lists.map(|list| list.as_array().unwrap()).collect();
      let units = positions.iter().map(|list| list.iter().flat_map(list_tokens).collect()).collect();
      let lengths = positions.iter().map(|list| list.len() as f64).collect();

      Space { units, lengths }
   }

   /// Each unit's term frequencies, as the sum of the weights of its occurrences.
   fn list_frequencies(&self) -> Vec<HashMap<String, f64>> {
      self
         .units
         .iter()
         .map(|unit| {
            let mut frequencies: HashMap<String, f64> = HashMap::new();

            for (token, count) in unit {
               *frequencies.entry(token.clone()).or_default() += get_weight(*count);
            }
            frequencies
         })
         .collect()
   }
}

/// The tokens of one position, each with the count of tokens there.
fn list_tokens(position: &Value) -> Vec<(String, usize)> {
   match position {
      Value::Array(tokens) => tokens.iter().map(|token| (token.as_str().unwrap().to_string(), tokens.len())).collect(),
      other => vec![(other.as_str().unwrap().to_string(), 1)],
   }
}

fn get_pair_token(first: &str, second: &str) -> String {
   let (low, high) = if first < second { (first, second) } else { (second, first) };

   format!("{low}\u{0000}{high}")
}

/// The pair space of `body`: the common words are the tokens in more than 5% of the
/// documents, at most 256 of them; each two neighbors make one pair position, with each
/// distinct pair of their tokens that holds a common word, at the larger of their counts.
fn make_pair_space(documents: &[Value]) -> (Space, Vec<String>) {
   let bodies: Vec<&Vec<Value>> = documents.iter().map(|document| document["fields"]["body"]["exact"].as_array().unwrap()).collect();
   let mut holders: HashMap<String, usize> = HashMap::new();

   for body in &bodies {
      let distinct: std::collections::HashSet<String> = body.iter().flat_map(list_tokens).map(|(token, _)| token).collect();

      for token in distinct {
         *holders.entry(token).or_default() += 1;
      }
   }

   let mut common: Vec<(String, usize)> = holders.into_iter().filter(|(_, count)| *count as f64 / documents.len() as f64 > 0.05).collect();

   common.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
   common.truncate(256);

   let common: Vec<String> = common.into_iter().map(|(token, _)| token).collect();
   let is_common = |token: &str| common.iter().any(|word| word == token);
   let mut units = Vec::new();
   let mut lengths = Vec::new();

   for body in &bodies {
      let mut unit = Vec::new();
      let mut length = 0.0;

      for neighbors in body.windows(2) {
         let (first, second) = (list_tokens(&neighbors[0]), list_tokens(&neighbors[1]));
         let count = first.len().max(second.len());
         let mut pairs: Vec<String> = first
            .iter()
            .flat_map(|(a, _)| second.iter().map(move |(b, _)| (a.clone(), b.clone())))
            .filter(|(a, b)| a != b && (is_common(a) || is_common(b)))
            .map(|(a, b)| get_pair_token(&a, &b))
            .collect();

         pairs.sort();
         pairs.dedup();

         if !pairs.is_empty() {
            length += 1.0;
            unit.extend(pairs.into_iter().map(|pair| (pair, count)));
         }
      }

      units.push(unit);
      lengths.push(length);
   }

   (Space { units, lengths }, common)
}

/// Each space's BM25 score of a token in a unit, before quantization: N is the space's
/// units, and the average length is over the units with a token.
fn make_scorer(space: &Space) -> impl Fn(usize, &str, f64) -> f64 + '_ {
   let bm25 = Bm25 { k1: 1.2, b: 0.5 };
   let units = space.units.len() as f64;
   let filled: Vec<f64> = space.lengths.iter().copied().filter(|&length| length > 0.0).collect();
   let average = if filled.is_empty() { 1.0 } else { filled.iter().sum::<f64>() / filled.len() as f64 };
   let mut holders: HashMap<String, f64> = HashMap::new();

   for unit in &space.units {
      let distinct: std::collections::HashSet<&String> = unit.iter().map(|(token, _)| token).collect();

      for token in distinct {
         *holders.entry(token.clone()).or_default() += 1.0;
      }
   }

   move |unit: usize, token: &str, frequency: f64| {
      get_bm25_score(get_idf(units, holders[token]), frequency, space.lengths[unit], average, &bm25)
   }
}

/// Score every document by the documentation's rules over three spaces, `body.exact`,
/// `body.pairs`, and the chunk-unit `passage.exact`, with one impact scale for all of them:
/// a document's own terms in plan order (its words, then its pairs), then its best chunk.
fn score_brute_force_spaces(documents: &[Value], query: &[&str]) -> Vec<(String, f64)> {
   let body = Space::from_lists(documents.iter().map(|document| &document["fields"]["body"]["exact"]));
   let (pairs, common) = make_pair_space(documents);
   let chunk_lists: Vec<&Value> = documents
      .iter()
      .flat_map(|document| document["chunks"].as_array().unwrap().iter().map(|chunk| &chunk["fields"]["passage"]["exact"]))
      .collect();
   let passage = Space::from_lists(chunk_lists.into_iter());
   let spaces = [&body, &pairs, &passage];
   let frequencies: Vec<Vec<HashMap<String, f64>>> = spaces.iter().map(|space| space.list_frequencies()).collect();
   let scorers: Vec<_> = spaces.iter().map(|space| make_scorer(space)).collect();
   let largest = (0..3)
      .flat_map(|space| {
         let (frequencies, scorer) = (&frequencies[space], &scorers[space]);

         frequencies
            .iter()
            .enumerate()
            .flat_map(move |(unit, tokens)| tokens.iter().map(move |(token, &frequency)| scorer(unit, token, frequency)))
      })
      .fold(0.0, f64::max);
   let scale = get_impact_scale(largest);
   let contribution = |space: usize, unit: usize, token: &str| {
      frequencies[space][unit]
         .get(token)
         .map(|&frequency| f64::from(quantize_impact(scorers[space](unit, token, frequency), scale)) / scale)
   };
   let is_common = |token: &str| common.iter().any(|word| word == token);
   let query_pairs: Vec<String> = (0..query.len())
      .flat_map(|i| ((i + 1)..query.len()).map(move |j| (query[i], query[j])))
      .filter(|(a, b)| a != b && (is_common(a) || is_common(b)))
      .map(|(a, b)| get_pair_token(a, b))
      .collect();
   let chunks_per_document = 2;
   let mut scored: Vec<(String, f64)> = documents
      .iter()
      .enumerate()
      .filter_map(|(index, document)| {
         let own = query.iter().filter_map(|token| contribution(0, index, token));
         let paired = query_pairs.iter().filter_map(|pair| contribution(1, index, pair));
         let terms: Vec<f64> = own.chain(paired).collect();
         let chunk_scores: Vec<f64> = (0..chunks_per_document)
            .map(|chunk| {
               query
                  .iter()
                  .filter_map(|token| contribution(2, (index * chunks_per_document) + chunk, token))
                  .fold(0.0, |sum, value| sum + value)
            })
            .collect();
         let best_chunk = chunk_scores.iter().copied().fold(0.0, f64::max);
         let document_score = terms.iter().fold(0.0, |sum, value| sum + value);
         let score = if best_chunk > 0.0 { document_score + best_chunk } else { document_score };

         (score > 0.0).then(|| (document["id"].as_str().unwrap().to_string(), score))
      })
      .collect();

   scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
   scored
}

fn get_spaces_schema() -> Value {
   let weight = json!({ "halfAt": HALF_AT, "steepness": STEEPNESS });

   json!({
      "fields": {
         "body": {
            "kind": "text",
            "variants": {
               "exact": { "weight": 1.0, "positions": true, "alternativeWeight": weight },
               "pairs": { "weight": 1.0, "pairsOf": "exact" },
            },
         },
         "passage": { "kind": "text", "unit": "chunk", "variants": { "exact": { "weight": 1.0, "positions": true, "alternativeWeight": weight } } },
      },
   })
}

#[tokio::test]
async fn skipping_returns_the_brute_force_scores_of_pair_and_chunk_terms() {
   let mut generator = Generator(23);
   let documents: Vec<Value> = (0..900)
      .map(|id| {
         let body = make_body(&mut generator);
         let chunks: Vec<Value> = (0..2)
            .map(|index| json!({ "key": format!("c{index}"), "fields": { "passage": { "exact": make_body(&mut generator) } } }))
            .collect();

         json!({ "id": format!("d{id:04}"), "fields": { "body": { "exact": body } }, "chunks": chunks })
      })
      .collect();
   let store = build_store(get_spaces_schema(), &documents).await;
   let manifest = read_newest_manifest(&store).await;
   let request = |query: &[&str], depth: usize| {
      json!({
         "tokens": { "exact": query },
         "fields": [ "body", "passage" ],
         "k": 10,
         "depth": depth,
         "commonWords": "score",
         "phrase": { "enabled": false },
      })
   };

   // Pairs are written, and some query words are common, so the queries read pair terms.
   assert!(manifest["segments"][0]["pairWords"]["body.pairs"].as_array().unwrap().len() > 5);

   for query in [vec!["w0", "w1"], vec!["v30", "w0"], vec!["w2", "v12", "w0"], vec!["v40"]] {
      let expected: Vec<(String, f64)> = score_brute_force_spaces(&documents, &query).into_iter().take(10).collect();

      assert_eq!(list_lexical(&search(&store, request(&query, 10)).await), expected, "{query:?}");
      assert_eq!(list_lexical(&search(&store, request(&query, 2000)).await), expected, "{query:?}");
   }
}

/// A document of the many-groups test: its body holds `w9` before `v3`, alone or among 49
/// tokens, and its first chunk holds `v7` among 20 tokens and its second alone.
fn make_grouped_document(id: usize) -> Value {
   let crowded = |word: &str, count: usize| {
      let mut tokens: Vec<String> = (100..100 + count - 1).map(|index| format!("v{index}")).collect();

      tokens.push(word.to_string());
      json!(tokens)
   };
   let body = if id % 2 == 1 { vec![json!("w9"), crowded("v3", 49)] } else { vec![json!("w9"), json!("v3")] };
   let chunk = |key: &str, tokens: Value| json!({ "key": key, "fields": { "passage": { "exact": tokens } } });

   json!({
      "id": format!("d{id:04}"),
      "fields": { "body": { "exact": body } },
      "chunks": [ chunk("list", json!([ crowded("v7", 20) ])), chunk("one", json!([ "w1", "v7" ])) ],
   })
}

#[tokio::test]
async fn a_search_reads_the_counts_of_every_group_and_of_a_delta() {
   let store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let documents: Vec<Value> = (0..300).map(make_grouped_document).collect();

   build(&store, get_schema(true), &documents).await;
   add(&store, &(300..306).map(make_grouped_document).collect::<Vec<Value>>(), 2.0).await;

   let manifest = read_newest_manifest(&store).await;
   let mut top_chunks: Vec<Value> = Vec::new();

   // A request with chunks returns at most 200 hits, so the hits come in two pages.
   for (from, k) in [(0, 200), (200, 106)] {
      let request =
         json!({ "tokens": { "exact": [ "v7" ] }, "fields": [ "passage" ], "from": from, "k": k, "depth": 306, "chunks": { "return": 1 } });

      top_chunks
         .extend(search(&store, request).await.hits.iter().map(|hit| serde_json::to_value(hit).unwrap()["chunks"][0]["key"].clone()));
   }

   // 300 documents of two chunks are 600 chunks, in five groups, and a delta of its own.
   assert_eq!(manifest["segments"].as_array().unwrap().len(), 2);
   assert_eq!(manifest["segments"][0]["chunkAlternatives"]["groups"], 5);
   assert_eq!(top_chunks.len(), 306);
   assert!(top_chunks.iter().all(|key| key == "one"));

   let request = |is_enabled: bool| {
      json!({
         "tokens": { "exact": [ "w9", "v3" ] },
         "fields": [ "body" ],
         "k": 306,
         "phrase": { "enabled": is_enabled, "mode": "adjacent", "window": 306 },
      })
   };
   let scores = |response: SearchResponse| -> HashMap<String, f64> { response.hits.into_iter().map(|hit| (hit.id, hit.score)).collect() };
   let (with, without) = (scores(search(&store, request(true)).await), scores(search(&store, request(false)).await));
   let plain = with["d0000"] - without["d0000"];

   assert_eq!(with.len(), 306);

   for (id, score) in &with {
      let number: usize = id[1..].parse().unwrap();
      let expected = if number % 2 == 1 { get_weight(49) * plain } else { plain };

      assert!(((score - without[id]) - expected).abs() < 1e-12, "{id}");
   }
}
