//! The names of the newest epochs, `epochs/{indexId}/{epoch}`: empty objects that tell a
//! reader of many indexes in one listing where to look (docs/builder.md#epoch-names).
//!
//! The log stays the only truth: a name is a hint to look at the log, and an epoch exists
//! only when its log entry does. So no fault here may fail a commit.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use bytes::Bytes;
use serde::Serialize;

use crate::build::log::list_all;
use crate::errors::{QuarryError, Result};
use crate::formats::crc64nvme::crc64nvme_base64;
use crate::manifest::manifest::{pad_epoch, parse_epoch};
use crate::storage::blob_store::BlobStore;

/// The folder that holds the names of every index.
pub const NAMES_PREFIX: &str = "epochs/";

/// The most time that a commit gives to one request for a name.
pub const NAME_TIMEOUT: Duration = Duration::from_secs(2);

/// What a commit or a collection run could not do with the names of an index.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NameFailures {
   /// 1 when the newest epoch has no name.
   pub creates: u64,

   /// The older names that are still there.
   pub deletes: u64,

   /// Why, when one of them failed.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub error: Option<String>,
}

impl NameFailures {
   /// The failures of one create and of any number of deletes.
   pub fn new(created: Result<()>, deletes: Vec<Result<()>>) -> NameFailures {
      let creates = u64::from(created.is_err());
      let failed: Vec<QuarryError> = deletes.into_iter().filter_map(|delete| delete.err()).collect();

      NameFailures { creates, deletes: failed.len() as u64, error: created.err().or(failed.into_iter().next()).map(|err| err.to_string()) }
   }
}

/// `epochs/{indexId}/`, the folder of the names of one index.
pub fn get_names_prefix(index_id: &str) -> String {
   format!("{NAMES_PREFIX}{index_id}/")
}

/// The key of the name of an epoch.
pub fn get_name_key(index_id: &str, epoch: u64) -> String {
   format!("{}{}", get_names_prefix(index_id), pad_epoch(epoch))
}

/// The index and the epoch that a key names, or `None` when it is not a name.
pub fn parse_name_key(key: &str) -> Option<(&str, u64)> {
   let (index_id, digits) = key.strip_prefix(NAMES_PREFIX)?.split_once('/')?;

   parse_epoch(digits).map(|epoch| (index_id, epoch))
}

async fn limit_time<T>(request: impl Future<Output = Result<T>>) -> Result<T> {
   let timeout = |_| QuarryError::Other(format!("storage did not answer in {} seconds", NAME_TIMEOUT.as_secs()));

   tokio::time::timeout(NAME_TIMEOUT, request).await.map_err(timeout)?
}

/// Create the name of an epoch. Another writer's is as good.
pub async fn create_name(store: &dyn BlobStore, index_id: &str, epoch: u64) -> Result<()> {
   let body = Bytes::new();
   let checksum = crc64nvme_base64(&body);

   limit_time(store.put_if_absent(&get_name_key(index_id, epoch), body, &checksum)).await.map(|_| ())
}

pub async fn delete_name(store: &dyn BlobStore, index_id: &str, epoch: u64) -> Result<()> {
   limit_time(store.delete(&get_name_key(index_id, epoch))).await
}

/// Whether an epoch has a name.
pub async fn has_name(store: &dyn BlobStore, index_id: &str, epoch: u64) -> Result<bool> {
   limit_time(store.head(&get_name_key(index_id, epoch))).await.map(|found| found.is_some())
}

/// The epochs that the names of one index name, in ascending order.
pub async fn list_index_names(store: &dyn BlobStore, index_id: &str) -> Result<Vec<u64>> {
   let listing = list_all(store, &get_names_prefix(index_id), None, None).await?;

   Ok(listing.entries.iter().filter_map(|entry| parse_name_key(&entry.key)).map(|(_, epoch)| epoch).collect())
}

/// The epochs that the names of each index name, in ascending order, by index ID.
pub async fn list_names(store: &dyn BlobStore) -> Result<HashMap<String, Vec<u64>>> {
   let listing = list_all(store, NAMES_PREFIX, None, None).await?;
   let mut names: HashMap<String, Vec<u64>> = HashMap::new();

   for (index_id, epoch) in listing.entries.iter().filter_map(|entry| parse_name_key(&entry.key)) {
      names.entry(index_id.to_string()).or_default().push(epoch);
   }

   Ok(names)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn maps_epochs_to_names_and_back() {
      assert_eq!(get_name_key("a", 12), "epochs/a/000000000012");
      assert_eq!(parse_name_key("epochs/a/000000000012"), Some(("a", 12)));

      for other in ["epochs/a/12", "epochs/a/000000000012.json", "epochs/a/b/000000000012", "epochs/000000000012", "log/a/000000000012"] {
         assert_eq!(parse_name_key(other), None, "{other}");
      }
   }
}
