//! An in-memory `BlobStore` for tests. Its storage times come from a function the test
//! controls, so tests can age objects (claims, gc markers, change files) exactly, which a
//! real store cannot do.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;

use crate::clock::{Clock, SystemClock};
use crate::errors::{QuarryError, Result};
use crate::formats::crc64nvme::crc64nvme_base64;
use crate::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListEntry, ListOptions, ListResult, PutResult, DEFAULT_LIST_LIMIT};
use crate::storage::keys::{assert_valid_key, page_listing};

struct StoredObject {
   body: Bytes,
   crc64nvme: String,
   last_modified: i64,
}

pub struct MemoryBlobStore {
   objects: Mutex<BTreeMap<String, StoredObject>>,
   storage_time: Arc<dyn Clock>,
}

impl Default for MemoryBlobStore {
   fn default() -> MemoryBlobStore {
      MemoryBlobStore::new()
   }
}

impl MemoryBlobStore {
   /// A store whose storage times come from the system clock.
   pub fn new() -> MemoryBlobStore {
      MemoryBlobStore::with_storage_time(Arc::new(SystemClock))
   }

   /// A store whose storage times come from the given clock, such as a `FixedClock`.
   pub fn with_storage_time(storage_time: Arc<dyn Clock>) -> MemoryBlobStore {
      MemoryBlobStore { objects: Mutex::new(BTreeMap::new()), storage_time }
   }

   /// Every key, in order, for test assertions.
   pub fn list_keys(&self) -> Vec<String> {
      self.lock().keys().cloned().collect()
   }

   fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, StoredObject>> {
      self.objects.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
   }
}

#[async_trait]
impl BlobStore for MemoryBlobStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      assert_valid_key(key)?;

      let objects = self.lock();
      let object = objects.get(key).ok_or_else(|| QuarryError::NotFound(key.to_string()))?;

      let Some(range) = range else {
         return Ok(object.body.clone());
      };

      let end = range.offset.checked_add(range.length).filter(|&end| end <= object.body.len() as u64);

      match end {
         Some(end) => Ok(object.body.slice(range.offset as usize..end as usize)),
         None => Err(QuarryError::CorruptData(format!("range passes the end of {key}"))),
      }
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      assert_valid_key(key)?;

      Ok(self.lock().get(key).map(|object| BlobMetadata {
         size: object.body.len() as u64,
         crc64nvme: object.crc64nvme.clone(),
         last_modified: object.last_modified,
      }))
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      let items: Vec<ListEntry> = self
         .lock()
         .range(prefix.to_string()..)
         .take_while(|(key, _)| key.starts_with(prefix))
         .map(|(key, object)| ListEntry { key: key.clone(), last_modified: object.last_modified })
         .collect();

      Ok(page_listing(
         &items,
         prefix,
         options.start_after.as_deref(),
         options.delimiter.as_deref(),
         options.limit.unwrap_or(DEFAULT_LIST_LIMIT),
      ))
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      assert_valid_key(key)?;

      if crc64nvme_base64(&body) != crc64nvme {
         return Err(QuarryError::CorruptData(format!("checksum does not match the body for {key}")));
      }

      let mut objects = self.lock();

      if objects.contains_key(key) {
         return Ok(PutResult::Exists);
      }

      let last_modified = self.storage_time.now();

      objects.insert(key.to_string(), StoredObject { body, crc64nvme: crc64nvme.to_string(), last_modified });

      Ok(PutResult::Created)
   }

   async fn delete(&self, key: &str) -> Result<()> {
      assert_valid_key(key)?;
      self.lock().remove(key);

      Ok(())
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::storage::create_with_confirmation::create_with_confirmation;
   use crate::testing::fixed_clock::FixedClock;

   #[tokio::test]
   async fn creates_once_and_confirms() {
      let clock = Arc::new(FixedClock::new(5_000));
      let store = MemoryBlobStore::with_storage_time(clock.clone());
      let body = Bytes::from_static(b"hello");
      let checksum = crc64nvme_base64(&body);

      assert_eq!(store.put_if_absent("a/b", body.clone(), &checksum).await.unwrap(), PutResult::Created);
      assert_eq!(store.put_if_absent("a/b", body.clone(), &checksum).await.unwrap(), PutResult::Exists);
      assert!(store.put_if_absent("a/c", body.clone(), "AAAAAAAAAAA=").await.is_err());
      assert_eq!(create_with_confirmation(&store, "a/b", body.clone()).await.unwrap(), PutResult::Created);
      assert_eq!(create_with_confirmation(&store, "a/b", Bytes::from_static(b"other")).await.unwrap(), PutResult::Exists);

      let head = store.head("a/b").await.unwrap().unwrap();

      assert_eq!((head.size, head.last_modified), (5, 5_000));
      assert_eq!(&store.get("a/b", Some(ByteRange { offset: 1, length: 3 })).await.unwrap()[..], b"ell");
      assert!(store.get("a/b", Some(ByteRange { offset: 3, length: 3 })).await.is_err());

      store.delete("a/b").await.unwrap();
      store.delete("a/b").await.unwrap();
      assert!(matches!(store.get("a/b", None).await, Err(QuarryError::NotFound(_))));
   }
}
