//! Property checks of the order of chunks by their word scores (docs/query.md#chunks),
//! over many generated cases in one index with the default BM25 and no vectors: queries of 2 to 6 words, chunks much
//! shorter and much longer than the average chunk, query words that no chunk holds, and
//! three layouts: one field variant, two variants of one field with different IDF, and two
//! fields.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const COMMON: [&str; 3] = ["the", "of", "and"];
const CASES: usize = 30;

/// A small deterministic generator, so that every run checks the same cases.
struct Random(u64);

impl Random {
   fn next(&mut self) -> u64 {
      self.0 ^= self.0 << 13;
      self.0 ^= self.0 >> 7;
      self.0 ^= self.0 << 17;
      self.0
   }

   fn below(&mut self, count: usize) -> usize {
      (self.next() % count as u64) as usize
   }

   fn between(&mut self, low: usize, high: usize) -> usize {
      low + self.below(high - low + 1)
   }

   fn is_one_in(&mut self, count: usize) -> bool {
      self.below(count) == 0
   }
}

/// Where a case's query words are: `body.exact` only; `body.exact` and `body.stem`, whose
/// IDF differ; or `body.exact` and `side.exact`.
#[derive(Clone, Copy, Debug)]
enum Layout {
   One,
   Variants,
   Fields,
}

const LAYOUTS: [Layout; 3] = [Layout::One, Layout::Variants, Layout::Fields];

/// A query word is `c{case}w{index}`. Its `exact` form ends with `x`, another form of it with
/// `y`, and its `stem` is the word itself. Filler and common words have one form.
fn is_query_word(word: &str) -> bool {
   word.starts_with('c')
}

fn to_exact(word: &str, is_other_form: bool) -> String {
   match (is_query_word(word), is_other_form) {
      (true, false) => format!("{word}x"),
      (true, true) => format!("{word}y"),
      (false, _) => word.to_string(),
   }
}

/// Filler: words that no query has, with the common words in most of it.
fn add_filler(random: &mut Random, words: &mut Vec<String>, count: usize) {
   for _ in 0..count {
      match random.is_one_in(4) {
         true => words.push(COMMON[random.below(COMMON.len())].to_string()),
         false => words.push(format!("fill{}", random.below(400))),
      }
   }
}

/// The words of the given parts, each part a run of words kept together, with filler
/// before, between, and after the parts, so that no two parts are neighbors. Half are
/// long, with about 80 more words of filler; the average chunk of the index has about 15.
fn lay_out(random: &mut Random, parts: &[Vec<String>]) -> Vec<String> {
   let pad = if random.is_one_in(2) { 80 / (parts.len() + 1) } else { 1 };
   let mut words = Vec::new();

   add_filler(random, &mut words, pad);

   for part in parts {
      words.extend(part.iter().cloned());
      add_filler(random, &mut words, pad.max(2));
   }

   words
}

/// What one chunk holds: its parts in `body`, whether `body.exact` holds the other form of
/// each query word, and its parts in `side`, with the `Fields` layout.
struct Chunk {
   key: &'static str,
   body: Vec<Vec<String>>,
   is_other_form: bool,
   side: Vec<Vec<String>>,
}

impl Chunk {
   fn new(key: &'static str, body: Vec<Vec<String>>) -> Chunk {
      Chunk { key, body, is_other_form: false, side: Vec::new() }
   }

   fn with_side(self, side: Vec<Vec<String>>) -> Chunk {
      Chunk { side, ..self }
   }

   fn to_json(&self, random: &mut Random, layout: Layout) -> Value {
      let body = lay_out(random, &self.body);
      let exact: Vec<String> = body.iter().map(|word| to_exact(word, self.is_other_form)).collect();
      let mut fields = Map::new();

      fields.insert("body".to_string(), json!({ "exact": exact }));

      match layout {
         Layout::One => {}
         Layout::Variants => fields["body"]["stem"] = json!(body),
         Layout::Fields => {
            let side: Vec<String> = lay_out(random, &self.side).iter().map(|word| to_exact(word, false)).collect();

            fields.insert("side".to_string(), json!({ "exact": side }));
         }
      }

      json!({ "key": self.key, "fields": fields })
   }
}

/// Each word as a part of its own, `count` times, in reverse query order, so that no two
/// of them are in-order neighbors.
fn scatter(words: &[String], count: usize) -> Vec<Vec<String>> {
   (0..count).flat_map(|_| words.iter().rev().map(|word| vec![word.clone()])).collect()
}

/// Background documents set the IDF: common words in most chunks, and in `body.stem`
/// one query word of a random case in each chunk, so that the stems of the query words are
/// more common than their exact forms.
fn make_background(random: &mut Random) -> Vec<Value> {
   (0..300)
      .map(|index| {
         let chunks: Vec<Value> = (0..4)
            .map(|chunk| {
               let mut words = Vec::new();

               add_filler(random, &mut words, 12);
               words.extend(COMMON.iter().filter(|_| !random.is_one_in(10)).map(|word| word.to_string()));

               let mut stem = words.clone();
               let mut side = Vec::new();

               stem.push(format!("c{}w{}", random.below(4 * CASES * LAYOUTS.len()), random.below(6)));
               add_filler(random, &mut side, 12);
               side.extend(COMMON.iter().map(|word| word.to_string()));
               json!({ "key": format!("b{chunk}"), "fields": { "body": { "exact": words, "stem": stem }, "side": { "exact": side } } })
            })
            .collect();

         json!({ "id": format!("background{index}"), "fields": { "case": [ "background" ] }, "chunks": chunks })
      })
      .collect()
}

/// One generated case: its query words as base words, and what the order must show.
struct Case {
   id: String,
   layout: Layout,
   words: Vec<String>,
   check: Check,
}

enum Check {
   /// This chunk comes first, and is the only one that holds the whole phrase.
   WholeFirst(&'static str),

   /// The chunks come in this order, each before the next.
   Before(Vec<&'static str>),

   /// The chunks come in this order: the most repeats first, ties to the earlier chunk.
   Repeats(Vec<&'static str>),
}

/// Makes one case of a rule: its chunks, its query, and its check.
type MakeCase = fn(&mut Random, usize, Layout) -> (Vec<Chunk>, Vec<String>, Check);

fn make_words(case: usize, count: usize) -> Vec<String> {
   (0..count).map(|word| format!("c{case}w{word}")).collect()
}

/// Rule 1: the whole query as an in-order phrase comes before every chunk without it,
/// whatever the repeats, also before a chunk that holds all but one word as a phrase.
fn make_whole_case(random: &mut Random, case: usize, _layout: Layout) -> (Vec<Chunk>, Vec<String>, Check) {
   let words = make_words(case, random.between(2, 6));
   let mut chunks = vec![Chunk::new("whole", vec![words.clone()])];

   for rival in ["repeats0", "repeats1", "repeats2"] {
      let parts = scatter(&words, random.between(1, 8));

      chunks.push(Chunk::new(rival, parts.clone()).with_side(parts));
   }

   let mut parts = vec![words[..words.len() - 1].to_vec()];

   parts.extend(scatter(&words, random.between(1, 8)));
   chunks.push(Chunk::new("almost", parts.clone()).with_side(parts));

   (chunks, words, Check::WholeFirst("whole"))
}

/// Rule 2: of chunks that hold the same words once each, a longer part of the query as
/// a phrase comes before a shorter part inside it, and both come before the words apart.
/// With two variants, the longer part is at times in the stem only, the exact variant
/// holding other forms. With two fields, the longer part is in `body` only, and the
/// shorter part in both fields.
fn make_part_case(random: &mut Random, case: usize, layout: Layout) -> (Vec<Chunk>, Vec<String>, Check) {
   let words = make_words(case, random.between(3, 6));
   let shorter = random.between(2, words.len() - 1);
   let parts_of = |length: usize| {
      let mut parts = vec![words[..length].to_vec()];

      parts.extend(scatter(&words[length..], 1));
      parts
   };
   let mut longer = Chunk::new("longer", parts_of(shorter + 1));

   longer.is_other_form = matches!(layout, Layout::Variants) && random.is_one_in(2);

   let chunks = vec![
      longer,
      Chunk::new("shorter", parts_of(shorter)).with_side(parts_of(shorter)),
      Chunk::new("apart", scatter(&words, 1)).with_side(scatter(&words, 1)),
   ];
   let mut query = words.clone();

   if random.is_one_in(2) {
      query.push(format!("c{case}unheld"));
   }

   (chunks, query, Check::Before(vec!["longer", "shorter", "apart"]))
}

/// Rule 3: a chunk of only very common words, as a run and repeated, never comes before a
/// chunk that holds the rare words once each, apart.
fn make_common_case(random: &mut Random, case: usize, _layout: Layout) -> (Vec<Chunk>, Vec<String>, Check) {
   let rare = make_words(case, random.between(1, 3));
   let common: Vec<String> = COMMON[..random.between(1, 3)].iter().map(|word| word.to_string()).collect();
   let mut query = Vec::new();

   for index in 0..rare.len().max(common.len()) {
      query.extend(common.get(index).cloned());
      query.extend(rare.get(index).cloned());
   }

   if random.is_one_in(2) {
      query.push(format!("c{case}unheld"));
   }

   let held_common: Vec<String> = query.iter().filter(|word| common.contains(word)).cloned().collect();
   let repeats: Vec<Vec<String>> = (0..random.between(1, 8)).map(|_| held_common.clone()).collect();
   let chunks = vec![Chunk::new("common", repeats.clone()).with_side(repeats), Chunk::new("rare", scatter(&rare, 1))];

   (chunks, query, Check::Before(vec!["rare", "common"]))
}

/// Rule 4: with one word, the chunk with more repeats comes first, however long it is.
fn make_one_word_case(random: &mut Random, case: usize, _layout: Layout) -> (Vec<Chunk>, Vec<String>, Check) {
   const KEYS: [&str; 5] = ["one0", "one1", "one2", "one3", "one4"];

   let word = make_words(case, 1);
   let counts: Vec<usize> = KEYS.iter().map(|_| random.between(1, 8)).collect();
   let chunks = KEYS.iter().zip(&counts).map(|(key, count)| Chunk::new(key, scatter(&word, *count))).collect();
   let mut order: Vec<usize> = (0..KEYS.len()).collect();

   order.sort_by(|a, b| counts[*b].cmp(&counts[*a]).then(a.cmp(b)));

   (chunks, word, Check::Repeats(order.into_iter().map(|index| KEYS[index]).collect()))
}

async fn build(documents: &[Value]) -> Engine {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let variant = json!({ "weight": 1.0, "positions": true });
   let schema = json!({
      "fields": {
         "body": { "kind": "text", "unit": "chunk", "variants": { "exact": variant, "stem": variant } },
         "side": { "kind": "text", "unit": "chunk", "variants": { "exact": variant } },
         "case": { "kind": "keyword", "fast": true, "indexed": true },
      },
   });
   let producer = Producer::new(durable.clone());
   let mut transaction = producer.begin_replace("test", Some(parse_index_schema(schema).unwrap()), Some(1)).await.unwrap();

   for document in documents {
      transaction.upsert_value(document, Some(1)).unwrap();
   }
   transaction.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable, serving));

   engine.build("test").await.unwrap();
   engine
}

fn to_request(case: &Case) -> Value {
   let exact: Vec<String> = case.words.iter().map(|word| to_exact(word, false)).collect();
   let (tokens, fields) = match case.layout {
      Layout::One => (json!({ "exact": exact }), json!(["body"])),
      Layout::Variants => (json!({ "exact": exact, "stem": case.words }), json!(["body"])),
      Layout::Fields => (json!({ "exact": exact }), json!(["body", "side"])),
   };

   json!({
      "index": "test",
      "tokens": tokens,
      "fields": fields,
      "filters": [ { "field": "case", "anyOf": [ case.id ] } ],
      "chunks": { "return": 20 },
   })
}

fn check(case: &Case, chunks: &Value) {
   let top = chunks.as_array().unwrap();
   let keys: Vec<&str> = top.iter().map(|chunk| chunk["key"].as_str().unwrap()).collect();
   let place = |key: &str| keys.iter().position(|listed| *listed == key).unwrap_or_else(|| panic!("{}: no {key} in {keys:?}", case.id));
   let context = format!("{} ({:?}): {chunks}", case.id, case.layout);
   let words: Vec<f64> = top.iter().map(|chunk| chunk["words"].as_f64().unwrap()).collect();

   // With no vector, the chunk score is the word score, from 0 to 1, and it orders the
   // chunks.
   assert!(top.iter().all(|chunk| chunk["meaning"].is_null() && chunk["score"] == chunk["words"]), "{context}");
   assert!(words.iter().all(|words| (0.0..=1.0).contains(words)), "{context}");
   assert!(words.windows(2).all(|pair| pair[0] >= pair[1]), "{context}");

   match &case.check {
      Check::WholeFirst(key) => {
         assert_eq!(keys[0], *key, "{context}");
         assert_eq!(top.iter().filter(|chunk| chunk["wholePhrase"] == json!(true)).count(), 1, "{context}");
         assert!(words[0] > words[1], "{context}");
      }
      Check::Before(order) => {
         for pair in order.windows(2) {
            assert!(place(pair[0]) < place(pair[1]), "{} before {}: {context}", pair[0], pair[1]);
         }
      }
      Check::Repeats(order) => {
         assert_eq!(&keys[..order.len()], &order[..], "{context}");
         assert!(top.iter().all(|chunk| chunk["wholePhrase"] == json!(false)), "{context}");
      }
   }
}

#[tokio::test]
async fn chunks_follow_the_four_rules_of_their_word_scores() {
   let mut random = Random(0x2545f4914f6cdd1d);
   let mut documents = make_background(&mut random);
   let mut cases = Vec::new();
   let makers: [MakeCase; 4] = [make_whole_case, make_part_case, make_common_case, make_one_word_case];

   for (kind, make) in makers.iter().enumerate() {
      for (place, layout) in LAYOUTS.iter().enumerate() {
         for index in 0..CASES {
            let number = (((kind * LAYOUTS.len()) + place) * CASES) + index;
            let (chunks, words, check) = make(&mut random, number, *layout);
            let id = format!("case{number}");
            let chunks: Vec<Value> = chunks.iter().map(|chunk| chunk.to_json(&mut random, *layout)).collect();

            documents.push(json!({ "id": id, "fields": { "case": [ id ] }, "chunks": chunks }));
            cases.push(Case { id, layout: *layout, words, check });
         }
      }
   }

   let engine = build(&documents).await;

   for case in &cases {
      let response = engine.search(serde_json::from_value::<SearchRequest>(to_request(case)).unwrap()).await.unwrap();
      let hit = response.hits.iter().find(|hit| hit.id == case.id).unwrap_or_else(|| panic!("{}: no hit", case.id));

      check(case, &serde_json::to_value(&hit.chunks.as_ref().unwrap().chunks).unwrap());
   }
}
