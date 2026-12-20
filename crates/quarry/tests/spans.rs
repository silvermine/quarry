//! End-to-end checks of character spans: producers send them beside a text variant's
//! tokens, the builder keeps them through merges, and highlights return them.

use std::sync::Arc;

use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::format::{encode_upsert, parse_operation, Document, ParsedOperation};
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

fn get_schema() -> Value {
   json!({
      "fields": {
         "title": { "kind": "text", "variants": { "exact": { "weight": 1.0, "positions": true, "spans": true } } },
         "body": { "kind": "text", "unit": "chunk", "variants": { "exact": { "weight": 1.0, "positions": true, "spans": true } } },
      },
   })
}

fn get_document() -> Value {
   json!({
      "id": "a",
      "fields": { "title": { "exact": [ "harbor", null, "ferry", null, "returns" ] } },
      "spans": { "title": { "exact": [ [0, 6], null, [7, 12], null, [13, 20] ] } },
      "chunks": [
         { "key": "p0", "fields": { "body": { "exact": [ "quiet", "ferry" ] } }, "spans": { "body": { "exact": [ [0, 5], [6, 11] ] } } },
         {
            "key": "p1",
            "fields": { "body": { "exact": [ "the", "ferry", "returns" ] } },
            "spans": { "body": { "exact": [ [0, 3], [4, 9], [10, 17] ] } },
         },
      ],
   })
}

struct Index {
   engine: Engine,
   producer: Producer,
   durable: Arc<dyn BlobStore>,
   serving: Arc<dyn BlobStore>,
}

async fn build_index(documents: &[Value]) -> Index {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable.clone());
   let schema = parse_index_schema(get_schema()).unwrap();
   let mut transaction = producer.begin_replace("test", Some(schema), Some(1)).await.unwrap();

   for document in documents {
      transaction.upsert_value(document, Some(1)).unwrap();
   }
   transaction.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable.clone(), serving.clone()));

   engine.build("test").await.unwrap();
   Index { engine, producer, durable, serving }
}

/// A hit's highlights: those of its top chunk, with the chunk's key, then its own.
async fn get_highlights(engine: &Engine, id: &str, tokens: Value) -> Value {
   let request =
      json!({ "index": "test", "tokens": { "exact": tokens }, "highlight": { "fields": [ "body", "title" ] }, "chunks": { "return": 1 } });
   let response = engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await.unwrap();
   let hit = response.hits.iter().find(|hit| hit.id == id).unwrap_or_else(|| panic!("{response:?}"));
   let top = serde_json::to_value(hit.chunks.as_ref().unwrap().chunks.first()).unwrap();

   json!([top["key"], top["highlights"], hit.highlights])
}

fn get_expected() -> Value {
   json!([
      "p1",
      [ { "field": "body", "variant": "exact", "positions": [1, 2], "words": [0, 1], "forms": ["ferry", "returns"], "spans": [[4, 9], [10, 17]] } ],
      [ { "field": "title", "variant": "exact", "positions": [2, 4], "words": [0, 1], "spans": [[7, 12], [13, 20]] } ],
   ])
}

#[tokio::test]
async fn highlights_return_the_span_of_each_position_through_a_merge() {
   let index = build_index(&[get_document()]).await;

   assert_eq!(get_highlights(&index.engine, "a", json!(["ferry", "returns"])).await, get_expected());

   // The tiny base makes the delta's bytes exceed the ratio, so a merge rewrites document
   // "a" from its source row.
   let mut transaction = index.producer.begin("test").await.unwrap();

   transaction.upsert_value(&json!({ "id": "b", "fields": { "title": { "exact": [ "ferry" ] } } }), Some(2)).unwrap();
   transaction.commit().await.unwrap();

   let records = index.engine.build("test").await.unwrap();

   // A new engine reads the newest epoch; the first still holds the epoch it read.
   let merged = Engine::new(EngineOptions::new(index.durable.clone(), index.serving.clone()));

   assert!(records.iter().any(|record| serde_json::to_value(record.kind).unwrap() == json!("merge")), "{records:?}");
   assert_eq!(get_highlights(&merged, "a", json!(["ferry", "returns"])).await, get_expected());

   // A document sent without spans has highlights without them.
   assert_eq!(
      get_highlights(&merged, "b", json!(["ferry"])).await,
      json!([ null, null, [ { "field": "title", "variant": "exact", "positions": [0], "words": [0] } ] ])
   );
}

#[tokio::test]
async fn spans_must_match_the_tokens_they_describe() {
   let index = build_index(&[]).await;
   let mut transaction = index.producer.begin("test").await.unwrap();
   let mut reject = |spans: Value, chunk_spans: Value| {
      let mut document = get_document();

      document["spans"]["title"]["exact"] = spans;
      document["chunks"][0]["spans"] = chunk_spans;

      transaction.upsert_value(&document, Some(2)).unwrap_err().to_string()
   };
   let chunk_spans = json!({ "body": { "exact": [ [0, 5], [6, 11] ] } });

   assert!(reject(json!([[0, 6], null, [7, 12], null]), chunk_spans.clone()).contains("has 4 spans for 5 token positions"));
   assert!(reject(json!([[0, 6], [6, 7], [7, 12], null, [13, 20]]), chunk_spans.clone()).contains("[1] must be null"));
   assert!(reject(json!([null, null, [7, 12], null, [13, 20]]), chunk_spans.clone()).contains("[0] must be a span"));
   assert!(reject(json!([[6, 0], null, [7, 12], null, [13, 20]]), chunk_spans.clone()).contains("start <= end"));
   assert!(reject(json!([[-1, 6], null, [7, 12], null, [13, 20]]), chunk_spans.clone()).contains("pairs of integers"));

   let title = json!([[0, 6], null, [7, 12], null, [13, 20]]);

   assert!(reject(title.clone(), json!({ "title": { "exact": [] } })).contains("misplaced text field: title"));
   assert!(reject(title.clone(), json!({ "body": { "other": [] } })).contains("does not keep spans"));
}

#[test]
fn spans_need_positions() {
   let schema = json!({ "fields": { "title": { "kind": "text", "variants": { "exact": { "weight": 1.0, "spans": true } } } } });
   let error = parse_index_schema(schema).unwrap_err().to_string();

   assert!(error.contains("spans on title.exact needs positions"), "{error}");
}

#[test]
fn a_typed_document_carries_its_spans_and_drops_those_of_only_empty_positions() {
   let schema = parse_index_schema(get_schema()).unwrap();
   let mut sent = get_document();

   sent["chunks"][0]["fields"]["body"]["exact"] = json!([null, null]);
   sent["chunks"][0]["spans"]["body"]["exact"] = json!([null, null]);

   let document = Document::from_json(&sent, &schema).unwrap();
   let encoded = encode_upsert(&document, 1);
   let parsed = parse_operation(&encoded, &schema, None).unwrap();
   let ParsedOperation::Upsert { document: parsed, .. } = parsed else { panic!("expected an upsert") };

   assert_eq!(encoded["spans"], get_document()["spans"]);
   assert_eq!(encoded["chunks"][1]["spans"], get_document()["chunks"][1]["spans"]);
   assert_eq!(serde_json::to_value(&parsed.spans).unwrap(), get_document()["spans"]);
   assert!(parsed.chunks[0].spans.is_empty());
}

#[tokio::test]
async fn spans_of_documents_and_chunks_past_the_first_group_come_back_whole() {
   let documents: Vec<Value> = (0..300_u32)
      .map(|index| {
         let chunks: Vec<Value> = (0..3_u32)
            .map(|chunk| {
               let start = 1000 * index + chunk;

               json!({
                  "key": format!("p{chunk}"),
                  "fields": { "body": { "exact": [ "ferry", format!("c{index}x{chunk}") ] } },
                  "spans": { "body": { "exact": [ [start, start + 5], [start + 6, start + 9] ] } },
               })
            })
            .collect();

         json!({
            "id": format!("d{index}"),
            "fields": { "title": { "exact": [ "harbor", format!("t{index}") ] } },
            "spans": { "title": { "exact": [ [index, index + 6], [index + 7, index + 9] ] } },
            "chunks": chunks,
         })
      })
      .collect();
   let index = build_index(&documents).await;

   // Documents and chunks on both sides of the 128 and 256 unit boundaries.
   for (document, chunk) in [(0, 0), (42, 1), (42, 2), (43, 0), (85, 0), (85, 1), (127, 2), (128, 0), (299, 2)] {
      let start = 1000 * document + chunk;
      let word = format!("c{document}x{chunk}");
      let tokens = json!([format!("t{document}"), word]);

      assert_eq!(
         get_highlights(&index.engine, &format!("d{document}"), tokens).await,
         json!([
            format!("p{chunk}"),
            [ { "field": "body", "variant": "exact", "positions": [1], "words": [1], "forms": [word], "spans": [[start + 6, start + 9]] } ],
            [ { "field": "title", "variant": "exact", "positions": [1], "words": [0], "spans": [[document + 7, document + 9]] } ],
         ]),
         "document {document}, chunk {chunk}"
      );
   }
}
