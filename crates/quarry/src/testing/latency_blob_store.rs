//! A `BlobStore` wrapper that delays every call, so local wall time grows with the number
//! of dependent rounds, as it does remotely (docs/testing.md).

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

use crate::errors::Result;
use crate::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListOptions, ListResult, PutResult};

pub const DEFAULT_SERVING_DELAY_MS: u64 = 7;
pub const DEFAULT_DURABLE_DELAY_MS: u64 = 30;

/// Use the serving delay for the serving tier and the durable delay for the durable tier.
pub struct LatencyBlobStore {
   inner: Arc<dyn BlobStore>,
   delay: Duration,
}

impl LatencyBlobStore {
   pub fn new(inner: Arc<dyn BlobStore>, delay_millis: u64) -> LatencyBlobStore {
      LatencyBlobStore { inner, delay: Duration::from_millis(delay_millis) }
   }
}

#[async_trait]
impl BlobStore for LatencyBlobStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      tokio::time::sleep(self.delay).await;
      self.inner.get(key, range).await
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      tokio::time::sleep(self.delay).await;
      self.inner.head(key).await
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      tokio::time::sleep(self.delay).await;
      self.inner.list(prefix, options).await
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      tokio::time::sleep(self.delay).await;
      self.inner.put_if_absent(key, body, crc64nvme).await
   }

   async fn delete(&self, key: &str) -> Result<()> {
      tokio::time::sleep(self.delay).await;
      self.inner.delete(key).await
   }
}
