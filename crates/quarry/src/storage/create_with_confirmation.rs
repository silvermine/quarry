//! Create-if-absent that treats an `Exists` caused by this writer's own earlier,
//! lost-response attempt as `Created`. Every engine write goes through here
//! (docs/storage.md).

use bytes::Bytes;

use crate::errors::Result;
use crate::formats::crc64nvme::crc64nvme_base64;
use crate::storage::blob_store::{BlobStore, PutResult};

/// Creates an object if absent. A create can succeed while its response is lost, and the
/// retry then reports `Exists`; comparing the stored checksum and size with this body's
/// tells the two cases apart. Returns `Created` when this body is now stored under the
/// key, `Exists` when a different object holds it.
pub async fn create_with_confirmation(store: &dyn BlobStore, key: &str, body: Bytes) -> Result<PutResult> {
   let checksum = crc64nvme_base64(&body);
   let length = body.len() as u64;

   if store.put_if_absent(key, body, &checksum).await? == PutResult::Created {
      return Ok(PutResult::Created);
   }

   let is_ours = store.head(key).await?.is_some_and(|existing| existing.crc64nvme == checksum && existing.size == length);

   Ok(if is_ours { PutResult::Created } else { PutResult::Exists })
}
