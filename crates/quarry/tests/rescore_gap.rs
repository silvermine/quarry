//! How far apart two rescore rows of a vector field can be and still share one read, from
//! object storage and from a whole copy on this machine (docs/query.md#the-cold-path).

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::json;

use quarry::engine::{Engine, EngineOptions};
use quarry::errors::Result;
use quarry::producer::format::encode_vector_value;
use quarry::producer::producer::Producer;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListOptions, ListResult};
use quarry::testing::counting_blob_store::CountingBlobStore;
use quarry::testing::memory_blob_store::MemoryBlobStore;

/// A rescore row has one byte a dimension, so each row is 1 KiB.
const DIMS: usize = 1024;
const DOCUMENTS: usize = 48;

/// A store that says whether its objects are whole copies on this machine.
struct PlacedStore {
   inner: Arc<CountingBlobStore>,
   is_local: bool,
}

#[async_trait]
impl BlobStore for PlacedStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      self.inner.get(key, range).await
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      self.inner.head(key).await
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      self.inner.list(prefix, options).await
   }

   fn is_local(&self, _key: &str) -> bool {
      self.is_local
   }
}

/// Build an index with one row a document, where only the first document and the one
/// `distance` rows after it are near the query. Returns the hits of a search that rescores
/// two rows, and the number of reads of the rescore rows.
async fn count_rescore_reads(distance: usize, is_local: bool) -> (Vec<String>, usize) {
   let store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
   let schema = parse_index_schema(json!({ "fields": { "vector": { "kind": "vector", "unit": "document", "dims": DIMS } } })).unwrap();
   let mut transaction = Producer::new(store.clone()).begin_replace("test", Some(schema), Some(1)).await.unwrap();

   for row in 0..DOCUMENTS {
      let sign = if row == 0 || row == distance { 1.0 } else { -1.0 };
      let vector = encode_vector_value(&vec![sign / (DIMS as f32).sqrt(); DIMS]);

      transaction.upsert_value(&json!({ "id": format!("d{row:02}"), "vectors": { "vector": vector } }), Some(1)).unwrap();
   }
   transaction.commit().await.unwrap();
   Engine::new(EngineOptions::new(store.clone(), store.clone())).build("test").await.unwrap();

   let counting = Arc::new(CountingBlobStore::new(store.clone()));
   let serving = Arc::new(PlacedStore { inner: counting.clone(), is_local });
   let query = encode_vector_value(&vec![1.0 / (DIMS as f32).sqrt(); DIMS]);
   let request = json!({ "index": "test", "vector": { "field": "vector", "f32": query }, "depth": 2, "k": 2, "vectorOversample": 1 });
   let response = Engine::new(EngineOptions::new(store, serving)).search(serde_json::from_value(request).unwrap()).await.unwrap();
   let reads = counting.calls().iter().filter(|call| call.key.ends_with("/i8.bin")).count();

   (response.hits.iter().map(|hit| hit.id.clone()).collect(), reads)
}

#[tokio::test]
async fn rescore_rows_share_a_read_across_32_kib_or_16_kib_in_a_local_copy() {
   for (distance, object_reads, local_reads) in [(16, 1, 1), (17, 1, 2), (32, 1, 2), (33, 2, 2)] {
      let expected = vec!["d00".to_string(), format!("d{distance:02}")];

      assert_eq!(count_rescore_reads(distance, false).await, (expected.clone(), object_reads), "{distance} rows, object storage");
      assert_eq!(count_rescore_reads(distance, true).await, (expected, local_reads), "{distance} rows, local copy");
   }
}
