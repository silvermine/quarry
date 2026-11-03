//! A `BlobStore` wrapper that records every call, failed ones included, so read-budget
//! tests can assert requests and bytes (docs/testing.md).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;

use crate::errors::Result;
use crate::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListOptions, ListResult, PutResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoreOperation {
   Get,
   Head,
   PutIfAbsent,
   List,
   Delete,
}

/// One call a counting store recorded.
#[derive(Debug, Clone)]
pub struct RecordedCall {
   pub operation: StoreOperation,
   pub key: String,
   pub range: Option<ByteRange>,

   /// Bytes returned by a get, or written by a put; 0 otherwise.
   pub bytes: u64,

   /// The dependent read round in progress, if any. Rounds are not tracked yet, so this
   /// is always `None`.
   pub round: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoundTotals {
   pub requests: u64,
   pub bytes: u64,
}

pub struct CountingBlobStore {
   inner: Arc<dyn BlobStore>,
   calls: Mutex<Vec<RecordedCall>>,
}

impl CountingBlobStore {
   pub fn new(inner: Arc<dyn BlobStore>) -> CountingBlobStore {
      CountingBlobStore { inner, calls: Mutex::new(Vec::new()) }
   }

   /// A copy of every call recorded so far, in order.
   pub fn calls(&self) -> Vec<RecordedCall> {
      self.lock().clone()
   }

   /// Requests and bytes per round name; calls outside any round are under "".
   pub fn get_totals_by_round(&self) -> HashMap<String, RoundTotals> {
      let mut totals: HashMap<String, RoundTotals> = HashMap::new();

      for call in self.lock().iter() {
         let total = totals.entry(call.round.clone().unwrap_or_default()).or_default();

         total.requests += 1;
         total.bytes += call.bytes;
      }

      totals
   }

   pub fn reset(&self) {
      self.lock().clear();
   }

   fn lock(&self) -> std::sync::MutexGuard<'_, Vec<RecordedCall>> {
      self.calls.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
   }

   fn record(&self, operation: StoreOperation, key: &str, range: Option<ByteRange>, bytes: u64) {
      self.lock().push(RecordedCall { operation, key: key.to_string(), range, bytes, round: None });
   }
}

#[async_trait]
impl BlobStore for CountingBlobStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      let result = self.inner.get(key, range).await;
      let bytes = result.as_ref().map_or(0, |body| body.len() as u64);

      self.record(StoreOperation::Get, key, range, bytes);
      result
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      let result = self.inner.head(key).await;

      self.record(StoreOperation::Head, key, None, 0);
      result
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      let result = self.inner.list(prefix, options).await;

      self.record(StoreOperation::List, prefix, None, 0);
      result
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      let length = body.len() as u64;
      let result = self.inner.put_if_absent(key, body, crc64nvme).await;

      self.record(StoreOperation::PutIfAbsent, key, None, length);
      result
   }

   async fn delete(&self, key: &str) -> Result<()> {
      let result = self.inner.delete(key).await;

      self.record(StoreOperation::Delete, key, None, 0);
      result
   }
}
