//! An index that version 0.8 built, before "chunk" replaced "child": its schema says
//! `"unit": "child"`, its manifest `childCount` and `children`, its files `children.bin`
//! and `doc/child-spans.bin`, and its rows and source rows `children`. It also holds a
//! committed transaction, not yet built, whose part lists an upsert's `children`. The 0.8
//! builder and producer wrote the fixture; docs/testing.md tells how to make it again.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use quarry::engine::{Engine, EngineOptions};
use quarry::manifest::manifest::{get_log_key, parse_manifest};
use quarry::producer::format::encode_vector_value;
use quarry::producer::producer::Producer;
use quarry::query::request::SearchRequest;
use quarry::schema::index_schema::get_schema_hash;
use quarry::storage::blob_store::BlobStore;
use quarry::storage::fs_blob_store::FsBlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

fn get_fixture_root() -> PathBuf {
   Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/index-0.8")
}

fn list_keys(root: &Path, folder: &Path, keys: &mut Vec<String>) {
   for entry in std::fs::read_dir(folder).unwrap() {
      let path = entry.unwrap().path();

      if path.is_dir() {
         list_keys(root, &path, keys);
      } else if path.extension().is_none_or(|extension| extension != "crc") {
         keys.push(path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
      }
   }
}

/// A copy of one store of the fixture, so that a build on top of it changes no file.
async fn copy_store(name: &str) -> Arc<dyn BlobStore> {
   let root = get_fixture_root().join(name);
   let source = FsBlobStore::new(&root);
   let copy = MemoryBlobStore::new();
   let mut keys = Vec::new();

   list_keys(&root, &root, &mut keys);

   for key in keys {
      copy.copy_if_absent(&source, &key).await.unwrap();
   }

   Arc::new(copy)
}

struct Fixture {
   durable: Arc<dyn BlobStore>,
   serving: Arc<dyn BlobStore>,
}

impl Fixture {
   async fn open() -> Fixture {
      Fixture { durable: copy_store("durable").await, serving: copy_store("serving").await }
   }

   /// A new engine, so that it reads the newest manifest.
   fn get_engine(&self) -> Engine {
      Engine::new(EngineOptions::new(self.durable.clone(), self.serving.clone()))
   }
}

async fn search(engine: &Engine, mut request: Value) -> Value {
   request["index"] = json!("old");

   serde_json::to_value(engine.search(serde_json::from_value::<SearchRequest>(request).unwrap()).await.unwrap()).unwrap()
}

fn list_ids(response: &Value) -> Vec<&str> {
   response["hits"].as_array().unwrap().iter().map(|hit| hit["id"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn searches_an_index_built_with_the_old_words() {
   let engine = Fixture::open().await.get_engine();
   let request =
      json!({ "tokens": { "exact": [ "ferry", "harbor" ] }, "highlight": { "fields": [ "body" ] }, "chunks": { "matchInfo": true } });
   let response = search(&engine, request).await;
   let hit = &response["hits"][0];
   let top = &hit["chunks"][0];

   // The old segment has no chunk rows, so its chunks have no meaning.
   assert_eq!(list_ids(&response), ["a", "b"]);
   assert_eq!((hit["chunkCount"].clone(), hit["matchedChunks"].clone()), (json!(2), json!(1)));
   assert_eq!((top["key"].clone(), top["anchor"].clone(), top["meaning"].clone()), (json!("a1"), json!("#a1"), json!(null)));
   assert_eq!(top["highlights"][0]["spans"], json!([[10, 15], [40, 45]]));
   assert_eq!(top["matchInfo"][0]["coverage"], json!(1.0));
}

#[tokio::test]
async fn builds_on_an_index_built_with_the_old_words() {
   let fixture = Fixture::open().await;

   // The pending transaction, from a 0.8 producer, lists its upsert's `children`. The
   // tiny base makes its delta exceed the merge ratio, so a merge reads the old source
   // rows back.
   let records = fixture.get_engine().build("old").await.unwrap();

   assert!(records.iter().any(|record| serde_json::to_value(record.kind).unwrap() == json!("merge")), "{records:?}");

   let night = search(&fixture.get_engine(), json!({ "tokens": { "exact": [ "night" ] }, "chunks": {} })).await;
   let top = &night["hits"][0]["chunks"][0];

   assert_eq!(list_ids(&night), ["c"]);
   assert_eq!((top["key"].clone(), top["anchor"].clone()), (json!("c0"), json!("#c0")));

   let producer = Producer::new(fixture.durable.clone());
   let mut transaction = producer.begin("old").await.unwrap();

   transaction
      .upsert_value(&json!({ "id": "d", "fields": { "title": { "exact": [ "ferry" ] } }, "chunks": [ { "key": "d0" } ] }), Some(3))
      .unwrap();
   transaction.commit().await.unwrap();
   fixture.get_engine().build("old").await.unwrap();

   let engine = fixture.get_engine();

   let ferry = search(&engine, json!({ "tokens": { "exact": [ "ferry" ] }, "k": 10 })).await;
   let mut ids = list_ids(&ferry);

   ids.sort_unstable();
   assert_eq!(ids, ["a", "b", "d"]);
   assert_eq!(
      search(&engine, json!({ "tokens": { "exact": [ "quiet" ] }, "chunks": {} })).await["hits"][0]["chunks"][0]["key"],
      json!("a0")
   );
}

/// The JSON of the newest manifest of the fixture's index.
async fn read_newest_manifest(store: &Arc<dyn BlobStore>) -> Value {
   let mut epoch = 1;

   while store.get(&format!("indexes/old/{}", get_log_key(epoch + 1)), None).await.is_ok() {
      epoch += 1;
   }

   serde_json::from_slice(&store.get(&format!("indexes/old/{}", get_log_key(epoch)), None).await.unwrap()).unwrap()
}

#[tokio::test]
async fn the_new_code_gives_the_old_schema_the_same_hash() {
   let bytes = std::fs::read(get_fixture_root().join("durable/indexes/old/log/000000000001.json")).unwrap();
   let manifest = parse_manifest(&bytes).unwrap();

   assert_eq!(get_schema_hash(&manifest.schema), manifest.schema_hash);
}

#[tokio::test]
async fn a_delta_carries_the_old_segment_entry_and_scores_only_its_own_meaning() {
   let fixture = Fixture::open().await;
   let producer = Producer::new(fixture.durable.clone());
   let mut transaction = producer.begin("old").await.unwrap();
   let mut vector = vec![0.0f32; 32];

   vector[1] = 1.0;

   let chunk = json!({ "key": "e0", "fields": { "body": { "exact": [ "a", "quiet", "pier" ] } }, "vectors": { "chunkVector": encode_vector_value(&vector) } });

   transaction.set_settings(&[("mergeDeltaBytesRatio".to_string(), 2.0)].into_iter().collect()).unwrap();
   transaction.upsert_value(&json!({ "id": "e", "chunks": [ chunk ] }), Some(3)).unwrap();
   transaction.commit().await.unwrap();

   let records = fixture.get_engine().build("old").await.unwrap();

   assert!(records.iter().all(|record| serde_json::to_value(record.kind).unwrap() != json!("merge")), "{records:?}");

   // The build keeps the base that 0.8 wrote as it was stored.
   let manifest = read_newest_manifest(&fixture.durable).await;
   let segments = manifest["segments"].as_array().unwrap();
   let old = segments.iter().find(|segment| segment.get("childCount").is_some()).unwrap();

   assert_eq!((old["children"].clone(), old.get("chunkCount")), (json!("children.bin"), None));

   assert!(segments.iter().any(|segment| segment["vectors"]["chunkVector"]["chunkRows"].is_string()));

   // The chunks of the old base have no meaning, and those of the new delta have one. With
   // `meaningScale` `search`, the divisor comes from the scored chunks alone.
   let request = json!({
      "tokens": { "exact": [ "quiet" ] },
      "vectors": [ { "field": "chunkVector", "f32": encode_vector_value(&vector), "weight": 0.03, "floor": 0.0 } ],
      "chunks": { "meaningScale": "search" },
   });
   let response = search(&fixture.get_engine(), request).await;
   let meaning_of = |id: &str| {
      let hit = response["hits"].as_array().unwrap().iter().find(|hit| hit["id"] == id).unwrap();

      hit["chunks"][0]["meaning"].clone()
   };

   assert_eq!((meaning_of("a"), meaning_of("e")), (json!(null), json!(1.0)));
}

#[tokio::test]
async fn a_producer_refuses_the_old_word() {
   let producer = Producer::new(Fixture::open().await.durable);
   let mut transaction = producer.begin("old").await.unwrap();
   let error = transaction.upsert_value(&json!({ "id": "e", "children": [ { "key": "e0" } ] }), Some(3)).unwrap_err();

   assert!(error.to_string().contains("children"), "{error}");
}
