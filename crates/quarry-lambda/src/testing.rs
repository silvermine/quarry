//! What the tests of the hosts share.

use std::cell::RefCell;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use quarry::build::epoch_names::NAMES_PREFIX;
use quarry::errors::{QuarryError, Result};
use quarry::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListOptions, ListResult, PutResult};
use serde_json::{json, Value};

thread_local! {
   static LINES: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
}

pub fn record_line(line: &Value) {
   LINES.with_borrow_mut(|lines| lines.push(line.clone()));
}

/// The lines about failures that this test logged since the last call.
pub fn take_lines() -> Vec<Value> {
   LINES.take()
}

/// A store that answers no request.
pub struct BrokenStore;

fn fail<T>() -> Result<T> {
   Err(QuarryError::Other("no store".to_string()))
}

#[async_trait]
impl BlobStore for BrokenStore {
   async fn get(&self, _: &str, _: Option<ByteRange>) -> Result<Bytes> {
      fail()
   }

   async fn head(&self, _: &str) -> Result<Option<BlobMetadata>> {
      fail()
   }

   async fn list(&self, _: &str, _: ListOptions) -> Result<ListResult> {
      fail()
   }
}

/// A store that takes every object and keeps none.
pub struct ForgetfulStore;

#[async_trait]
impl BlobStore for ForgetfulStore {
   async fn get(&self, key: &str, _: Option<ByteRange>) -> Result<Bytes> {
      Err(QuarryError::NotFound(key.to_string()))
   }

   async fn head(&self, _: &str) -> Result<Option<BlobMetadata>> {
      Ok(None)
   }

   async fn list(&self, _: &str, _: ListOptions) -> Result<ListResult> {
      Ok(ListResult::default())
   }

   async fn put_if_absent(&self, _: &str, _: Bytes, _: &str) -> Result<PutResult> {
      Ok(PutResult::Created)
   }
}

/// A store that refuses to create epoch names, as without the permission.
pub struct NamelessStore(pub Arc<dyn BlobStore>);

#[async_trait]
impl BlobStore for NamelessStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      self.0.get(key, range).await
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      self.0.head(key).await
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      self.0.list(prefix, options).await
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      match key.starts_with(NAMES_PREFIX) {
         true => Err(QuarryError::Other("access denied".to_string())),
         false => self.0.put_if_absent(key, body, crc64nvme).await,
      }
   }

   async fn delete(&self, key: &str) -> Result<()> {
      self.0.delete(key).await
   }
}

/// Check that a host logged one metric line, for one name that it could not create.
pub fn assert_name_failure(host: &str, index: &str) {
   let lines = take_lines();
   let [line] = lines.as_slice() else {
      panic!("not one line: {lines:?}");
   };
   let metrics = &line["_aws"]["CloudWatchMetrics"][0];

   assert_eq!((&line["host"], &line["indexId"], &line["error"]), (&json!(host), &json!(index), &json!("access denied")));
   assert_eq!((&line["failedEpochNames"], &metrics["Metrics"][0]["Name"]), (&json!(1), &json!("failedEpochNames")));
   assert_eq!((&metrics["Namespace"], &metrics["Dimensions"]), (&json!("Quarry"), &json!([["host"]])));
}
