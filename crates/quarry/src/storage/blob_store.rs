//! Object storage as the engine sees it. Every object is immutable: there is no
//! overwrite, only create-if-absent. See docs/storage.md for the contract every
//! implementation meets.

use async_trait::async_trait;
use bytes::Bytes;

use crate::errors::{QuarryError, Result};

pub const DEFAULT_LIST_LIMIT: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
   pub offset: u64,
   pub length: u64,
}

#[derive(Debug, Clone)]
pub struct BlobMetadata {
   pub size: u64,
   pub crc64nvme: String,
   pub last_modified: i64,
}

#[derive(Debug, Clone, Default)]
pub struct ListOptions {
   pub start_after: Option<String>,
   pub delimiter: Option<String>,
   pub limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ListEntry {
   pub key: String,
   pub last_modified: i64,
}

#[derive(Debug, Clone, Default)]
pub struct ListResult {
   pub entries: Vec<ListEntry>,
   pub prefixes: Vec<String>,
   pub truncated: bool,
   pub next_start_after: Option<String>,
}

/// What a create-if-absent did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutResult {
   Created,
   Exists,
}

/// One tier of object storage. A missing object is `QuarryError::NotFound` from `get`
/// and `None` from `head`.
#[async_trait]
pub trait BlobStore: Send + Sync {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes>;

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>>;

   /// Lists keys under a prefix in ascending UTF-8 byte order.
   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult>;

   /// Creates an object only if no object with that key exists. Exactly one of several
   /// concurrent creates of the same key returns `Created`, and no reader ever sees a
   /// partial object. `crc64nvme` is the base64 checksum of `body`.
   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      let _ = (body, crc64nvme);
      Err(QuarryError::Other(format!("store is read-only: cannot write {key}")))
   }

   /// Deletes an object; succeeds when the object is already absent.
   async fn delete(&self, key: &str) -> Result<()> {
      Err(QuarryError::Other(format!("store is read-only: cannot delete {key}")))
   }
}
