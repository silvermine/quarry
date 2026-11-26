//! Every engine entry point refuses an index ID that is not one safe key segment, so no
//! request can name a path outside the folder of its index.

use std::sync::Arc;

use serde_json::json;

use quarry::engine::{Engine, EngineOptions};
use quarry::errors::QuarryError;
use quarry::query::request::SearchRequest;
use quarry::storage::blob_store::BlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

fn is_refused<T>(result: Result<T, QuarryError>) -> bool {
   matches!(result, Err(QuarryError::InvalidRequest(message)) if message.starts_with("invalid index ID"))
}

#[tokio::test]
async fn every_entry_point_refuses_an_unsafe_index_id() {
   let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let serving: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let engine = Engine::new(EngineOptions::new(durable, serving));

   for index in ["../../x", "a/segments", "..", ""] {
      let request = || serde_json::from_value::<SearchRequest>(json!({ "index": index, "tokens": { "exact": [ "a" ] } })).unwrap();

      assert!(is_refused(engine.search(request()).await), "search took {index:?}");
      assert!(is_refused(engine.suggest(request()).await), "suggest took {index:?}");
      assert!(is_refused(engine.get(index, &["a".to_string()], None, None).await), "get took {index:?}");
      assert!(is_refused(engine.get(index, &["a".to_string()], Some(1), None).await), "a pinned get took {index:?}");
      assert!(is_refused(engine.list_query_objects(index).await), "list_query_objects took {index:?}");
      assert!(is_refused(engine.build(index).await), "build took {index:?}");
      assert!(is_refused(engine.rollback(index, 1).await), "rollback took {index:?}");
      assert!(is_refused(engine.gc(index).await), "gc took {index:?}");
   }
}
