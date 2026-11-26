//! End-to-end checks of access entries (docs/formats/permissions.md#access-entries) on a
//! small index built in memory: the claims and the entry filters of a request must pass
//! on one and the same entry of a document.

use std::sync::Arc;

use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::query::search::SearchResponse;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

fn get_schema(default_visibility: &str) -> Value {
   json!({
      "fields": {
         "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0, "positions": true, "exact": true } } },
         "access": {
            "kind": "permission",
            "defaultVisibility": default_visibility,
            "entryFields": [ "shelf", "path", "tags" ],
         },
      },
      "wordList": { "variants": [ "exact" ], "claims": [ { "type": "role", "value": "member" } ], "facets": [ "shelf" ] },
   })
}

fn make_entry(shelf: &str, path: &str, tags: &[&str], role: &str) -> Value {
   json!({ "audiences": [ { "type": "role", "value": role } ], "fields": { "shelf": [ shelf ], "path": [ path ], "tags": tags } })
}

fn make_document(id: &str, title: &str, entries: &[Value]) -> Value {
   let tokens: Vec<&str> = title.split(' ').collect();

   json!({ "id": id, "fields": { "title": { "exact": tokens } }, "entries": entries })
}

fn get_corpus() -> Vec<Value> {
   vec![
      make_document(
         "both",
         "harbor walls",
         &[make_entry("main", "/books/history", &[], "member"), make_entry("main", "/staff/notes", &["hidden"], "editor")],
      ),
      make_document("staff", "harbor plans", &[make_entry("main", "/staff/plans", &[], "editor")]),
      make_document("draft", "harbor maps", &[make_entry("draft", "/books/new", &[], "member")]),
      json!({ "id": "open", "fields": { "title": { "exact": [ "harbor" ] } } }),
   ]
}

struct Built {
   engine: Engine,
   producer: Producer,
}

async fn build(default_visibility: &str, documents: &[Value]) -> Built {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable.clone());
   let schema = parse_index_schema(get_schema(default_visibility)).unwrap();
   let mut transaction = producer.begin_replace("test", Some(schema), Some(1)).await.unwrap();

   for document in documents {
      transaction.upsert_value(document, Some(1)).unwrap();
   }
   transaction.commit().await.unwrap();

   let engine = Engine::new(EngineOptions::new(durable, serving));

   engine.build("test").await.unwrap();
   Built { engine, producer }
}

fn make_claims(roles: &[&str]) -> Value {
   roles.iter().map(|role| json!({ "type": "role", "value": role })).collect()
}

async fn search(engine: &Engine, roles: &[&str], filters: Value) -> SearchResponse {
   let request = json!({ "index": "test", "tokens": { "exact": [ "harbor" ] }, "claims": make_claims(roles), "filters": filters });

   engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await.unwrap()
}

/// Each hit's ID with its matched entries, by ID.
fn list_matches(response: &SearchResponse) -> Vec<(String, Vec<u32>)> {
   let mut matches: Vec<(String, Vec<u32>)> =
      response.hits.iter().map(|hit| (hit.id.clone(), hit.matched_entries.clone().unwrap_or_default())).collect();

   matches.sort();
   matches
}

fn expect(matches: &[(&str, &[u32])]) -> Vec<(String, Vec<u32>)> {
   matches.iter().map(|(id, entries)| (id.to_string(), entries.to_vec())).collect()
}

#[tokio::test]
async fn claims_reach_a_document_through_the_entries_they_can_see() {
   let Built { engine, .. } = build("none", &get_corpus()).await;

   assert_eq!(list_matches(&search(&engine, &["member"], json!([])).await), expect(&[("both", &[0]), ("draft", &[0])]));
   assert_eq!(list_matches(&search(&engine, &["editor"], json!([])).await), expect(&[("both", &[1]), ("staff", &[0])]));
   assert_eq!(
      list_matches(&search(&engine, &["member", "editor"], json!([])).await),
      expect(&[("both", &[0, 1]), ("draft", &[0]), ("staff", &[0])])
   );
   assert!(search(&engine, &[], json!([])).await.hits.is_empty());
}

#[tokio::test]
async fn an_entry_filter_must_pass_on_an_entry_the_claims_can_see() {
   let Built { engine, .. } = build("none", &get_corpus()).await;
   let under_staff = json!([ { "field": "path", "startsWith": [ "/staff/" ] } ]);
   let on_main = json!([ { "field": "shelf", "anyOf": [ "main" ] } ]);
   let on_main_books = json!([ { "field": "shelf", "anyOf": [ "main" ] }, { "field": "path", "startsWith": [ "/books/" ] } ]);

   // A member sees `both` through its first entry only, which is not under /staff/.
   assert!(search(&engine, &["member"], under_staff.clone()).await.hits.is_empty());
   assert_eq!(list_matches(&search(&engine, &["editor"], under_staff).await), expect(&[("both", &[1]), ("staff", &[0])]));
   assert_eq!(list_matches(&search(&engine, &["member"], on_main).await), expect(&[("both", &[0])]));

   // An editor's entry of `both` is on the main shelf, but it is not under /books/.
   assert!(search(&engine, &["editor"], on_main_books.clone()).await.hits.is_empty());
   assert_eq!(list_matches(&search(&engine, &["member", "editor"], on_main_books).await), expect(&[("both", &[0])]));
}

#[tokio::test]
async fn none_of_passes_through_one_entry_that_holds_none_of_the_values() {
   let Built { engine, .. } = build("none", &get_corpus()).await;
   let not_hidden = json!([ { "field": "tags", "noneOf": [ "hidden" ] } ]);

   assert_eq!(list_matches(&search(&engine, &["editor"], not_hidden.clone()).await), expect(&[("staff", &[0])]));
   assert_eq!(
      list_matches(&search(&engine, &["member", "editor"], not_hidden).await),
      expect(&[("both", &[0]), ("draft", &[0]), ("staff", &[0])])
   );
}

#[tokio::test]
async fn a_document_with_no_entries_follows_the_default_visibility() {
   let hidden = build("none", &get_corpus()).await;
   let shown = build("public", &get_corpus()).await;
   let under_books = json!([ { "field": "path", "startsWith": [ "/books/" ] } ]);

   assert!(!list_matches(&search(&hidden.engine, &["member"], json!([])).await).iter().any(|(id, _)| id == "open"));
   assert!(list_matches(&search(&shown.engine, &["member"], json!([])).await).contains(&("open".to_string(), vec![0])));
   assert!(!list_matches(&search(&shown.engine, &["member"], under_books).await).iter().any(|(id, _)| id == "open"));
}

#[tokio::test]
async fn a_facet_on_an_entry_field_counts_documents_through_matched_entries() {
   let Built { engine, .. } = build("none", &get_corpus()).await;
   let count = |roles: Value, filters: Value| {
      let request = json!({
         "index": "test",
         "tokens": { "exact": [ "harbor" ] },
         "claims": roles,
         "filters": filters,
         "facets": [ { "field": "path" }, { "field": "shelf" } ],
      });
      let engine = &engine;

      async move {
         serde_json::to_value(engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await.unwrap().facets).unwrap()
      }
   };

   assert_eq!(
      count(make_claims(&["member"]), json!([])).await,
      json!([
         { "field": "path", "values": [ { "value": "/books/history", "count": 1 }, { "value": "/books/new", "count": 1 } ], "missing": 0 },
         { "field": "shelf", "values": [ { "value": "draft", "count": 1 }, { "value": "main", "count": 1 } ], "missing": 0 },
      ])
   );

   // `both` has two matched entries on the main shelf, and counts once.
   assert_eq!(
      count(make_claims(&["member", "editor"]), json!([ { "field": "shelf", "anyOf": [ "main" ] } ])).await[1],
      json!({ "field": "shelf", "values": [ { "value": "main", "count": 2 } ], "missing": 0 })
   );
}

#[tokio::test]
async fn get_reports_the_entries_the_claims_can_see() {
   let Built { engine, .. } = build("none", &get_corpus()).await;
   let ids = ["both".to_string(), "staff".to_string(), "open".to_string()];
   let claims = serde_json::from_value(make_claims(&["member"])).unwrap();
   let response = engine.get("test", &ids, None, Some(claims)).await.unwrap();

   assert_eq!(response.documents.len(), 1);
   assert_eq!((response.documents[0].id.as_str(), response.documents[0].matched_entries.clone()), ("both", Some(vec![0])));
}

#[tokio::test]
async fn a_later_upsert_replaces_the_entries_of_a_document() {
   let Built { engine, producer } = build("none", &get_corpus()).await;
   let mut transaction = producer.begin("test").await.unwrap();

   transaction.upsert_value(&make_document("both", "harbor walls", &[make_entry("main", "/staff/notes", &[], "editor")]), Some(2)).unwrap();
   transaction.upsert_value(&make_document("extra", "harbor lights", &[make_entry("main", "/books/sea", &[], "member")]), Some(2)).unwrap();
   transaction.commit().await.unwrap();
   engine.build("test").await.unwrap();

   assert_eq!(list_matches(&search(&engine, &["member"], json!([])).await), expect(&[("draft", &[0]), ("extra", &[0])]));
   assert_eq!(list_matches(&search(&engine, &["editor"], json!([])).await), expect(&[("both", &[0]), ("staff", &[0])]));
}

#[tokio::test]
async fn a_word_list_facet_on_an_entry_field_counts_entries_its_claims_can_see() {
   let Built { engine, .. } = build("none", &get_corpus()).await;
   let expand = |shelf: &'static str| {
      let request = json!({
         "index": "test",
         "tokens": { "exact": [ "map" ] },
         "prefix": { "tokens": [ "map" ] },
         "claims": make_claims(&["member"]),
         "filters": [ { "field": "shelf", "anyOf": [ shelf ] } ],
      });
      let engine = &engine;

      async move { engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await.unwrap() }
   };

   // "maps" is a word of `draft`, which the word list's claims see on the draft shelf only.
   assert_eq!(expand("draft").await.rewrites[0].replacement, vec!["maps"]);
   assert!(expand("main").await.hits.is_empty());
}

#[tokio::test]
async fn audiences_and_entries_go_where_the_schema_says() {
   let Built { producer, .. } = build("none", &[]).await;
   let mut transaction = producer.begin("test").await.unwrap();
   let with_audiences = json!({ "id": "a", "audiences": [ { "type": "role", "value": "member" } ] });
   let with_unknown_field = json!({ "id": "a", "entries": [ { "fields": { "room": [ "x" ] } } ] });
   let with_bad_values = json!({ "id": "a", "entries": [ { "fields": { "shelf": "main" } } ] });
   let with_unknown_key = json!({ "id": "a", "entries": [ { "shelf": [ "main" ] } ] });

   for document in [with_audiences, with_unknown_field, with_bad_values, with_unknown_key] {
      assert!(transaction.upsert_value(&document, Some(2)).is_err(), "{document} was accepted");
   }
}

#[test]
fn a_schema_names_entry_fields_once_and_apart_from_its_fields() {
   let make = |entry_fields: Value, word_list_facet: &str| {
      parse_index_schema(json!({
         "fields": {
            "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0 } } },
            "site": { "kind": "keyword", "fast": true },
            "access": { "kind": "permission", "defaultVisibility": "none", "entryFields": entry_fields },
         },
         "wordList": { "variants": [ "exact" ], "facets": [ word_list_facet ] },
      }))
   };

   assert!(make(json!(["shelf", "path"]), "shelf").is_ok());
   assert!(make(json!(["shelf", "shelf"]), "shelf").is_err());
   assert!(make(json!(["site"]), "site").is_err());
   assert!(make(json!([""]), "site").is_err());
   assert!(make(json!(["shelf"]), "path").is_err());
}

#[tokio::test]
async fn a_schema_with_no_entry_fields_takes_no_entries() {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let producer = Producer::new(durable);
   let schema = parse_index_schema(json!({
      "fields": {
         "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0 } } },
         "access": { "kind": "permission", "defaultVisibility": "none" },
      },
   }))
   .unwrap();
   let mut transaction = producer.begin_replace("test", Some(schema), Some(1)).await.unwrap();

   assert!(transaction.upsert_value(&json!({ "id": "a", "entries": [ { "audiences": [] } ] }), Some(1)).is_err());
   assert!(transaction.upsert_value(&json!({ "id": "a", "audiences": [ { "type": "role", "value": "member" } ] }), Some(1)).is_ok());
}
