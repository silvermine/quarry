//! What the tests of the hosts share.

use std::cell::RefCell;

use async_trait::async_trait;
use bytes::Bytes;
use quarry::errors::{QuarryError, Result};
use quarry::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListOptions, ListResult, PutResult};
use serde_json::Value;

thread_local! {
   static LINES: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
}

pub fn record_line(line: &Value) {
   LINES.with_borrow_mut(|lines| lines.push(line.clone()));
}

/// The failure lines that this test logged since the last call.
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
