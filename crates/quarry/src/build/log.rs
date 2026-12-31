//! The commit log and its neighbors in storage: key helpers, complete listings, listing
//! commit records, and writing a log entry (docs/builder.md#the-commit-log).

use bytes::Bytes;
use futures::future::join_all;

use crate::build::epoch_names::{create_name, delete_name, NameFailures, NAME_TIMEOUT};
use crate::clock::Clock;
use crate::errors::Result;
use crate::ids::ksuid::is_ksuid;
use crate::storage::blob_store::{BlobStore, ListEntry, ListOptions, PutResult};
use crate::storage::create_with_confirmation::create_with_confirmation;

pub use crate::manifest::manifest::{get_epoch_from_log_key, get_log_key};

const COMMIT_RECORD_SUFFIX: &str = ".json";

/// The folder that holds every index's folder.
pub const INDEXES_PREFIX: &str = "indexes/";

/// Every entry and rolled-up prefix under a listing prefix.
#[derive(Debug, Clone, Default)]
pub struct Listing {
   pub entries: Vec<ListEntry>,
   pub prefixes: Vec<String>,
}

/// A commit record found by listing `changes/{indexId}/commits/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedCommitRecord {
   /// The commit ID, a KSUID, which names the record.
   pub name: String,
   pub key: String,

   /// The record's storage last-modified time, in milliseconds since the Unix epoch.
   pub last_modified: i64,
}

/// List every entry under a prefix, following `next_start_after` until the listing is
/// complete.
pub async fn list_all(store: &dyn BlobStore, prefix: &str, start_after: Option<&str>, delimiter: Option<&str>) -> Result<Listing> {
   let mut listing = Listing::default();
   let mut next = start_after.map(str::to_string);

   loop {
      let options = ListOptions { start_after: next.take(), delimiter: delimiter.map(str::to_string), limit: None };
      let page = store.list(prefix, options).await?;

      listing.entries.extend(page.entries);
      listing.prefixes.extend(page.prefixes);

      match page.next_start_after.filter(|_| page.truncated) {
         Some(after) => next = Some(after),
         None => return Ok(listing),
      }
   }
}

/// `indexes/{indexId}/`, the prefix of everything a builder writes for an index.
pub fn get_index_prefix(index_id: &str) -> String {
   format!("indexes/{index_id}/")
}

/// `indexes/{indexId}/segments/{segmentId}/`, the folder of one segment's objects.
pub fn get_segment_prefix(index_id: &str, segment_id: &str) -> String {
   format!("{}segments/{segment_id}/", get_index_prefix(index_id))
}

/// The index a key under `indexes/{indexId}/` belongs to, the inverse of
/// `get_index_prefix`.
pub fn get_key_index(key: &str) -> Option<&str> {
   key.strip_prefix("indexes/")?.split_once('/').map(|(index, _)| index)
}

/// The index IDs that have a folder under `root`, such as `indexes/`, in name order.
pub async fn list_index_ids(store: &dyn BlobStore, root: &str) -> Result<Vec<String>> {
   let listing = list_all(store, root, None, Some("/")).await?;
   let ids = listing.prefixes.iter().filter_map(|prefix| prefix.strip_prefix(root)?.strip_suffix('/'));
   let mut ids: Vec<String> = ids.filter(|id| !id.is_empty()).map(str::to_string).collect();

   ids.sort_unstable();
   Ok(ids)
}

/// `indexes/{indexId}/log/`, the commit log.
pub fn get_log_prefix(index_id: &str) -> String {
   format!("{}log/", get_index_prefix(index_id))
}

/// `changes/{indexId}/`, the prefix of everything producers write for an index.
pub fn get_changes_prefix(index_id: &str) -> String {
   format!("changes/{index_id}/")
}

/// `changes/{indexId}/commits/`, the folder of commit records.
pub fn get_commits_prefix(index_id: &str) -> String {
   format!("{}commits/", get_changes_prefix(index_id))
}

/// The key of the commit record a commit ID names.
pub fn get_commit_record_key(index_id: &str, commit_id: &str) -> String {
   format!("{}{commit_id}{COMMIT_RECORD_SUFFIX}", get_commits_prefix(index_id))
}

/// Lists the commit records whose names sort after `start_after` (a KSUID, or `None`
/// for all), in name order, skipping any key that is not `{ksuid}.json`.
pub async fn list_commit_records(store: &dyn BlobStore, index_id: &str, start_after: Option<&str>) -> Result<Vec<ListedCommitRecord>> {
   let prefix = get_commits_prefix(index_id);
   let start_key = start_after.map(|name| format!("{prefix}{name}{COMMIT_RECORD_SUFFIX}"));
   let listing = list_all(store, &prefix, start_key.as_deref(), Some("/")).await?;

   let records = listing.entries.into_iter().filter_map(|entry| {
      let name = entry.key.get(prefix.len()..)?.strip_suffix(COMMIT_RECORD_SUFFIX)?.to_string();

      is_ksuid(&name).then_some(ListedCommitRecord { name, key: entry.key, last_modified: entry.last_modified })
   });

   Ok(records.collect())
}

/// Lists the epochs in an index's commit log after `start_after` (or all), ascending.
pub async fn list_log_epochs(store: &dyn BlobStore, index_id: &str, start_after: Option<u64>) -> Result<Vec<u64>> {
   let index_prefix = get_index_prefix(index_id);
   let start_key = start_after.map(|epoch| format!("{index_prefix}{}", get_log_key(epoch)));
   let listing = list_all(store, &get_log_prefix(index_id), start_key.as_deref(), None).await?;
   let mut epochs: Vec<u64> =
      listing.entries.iter().filter_map(|entry| get_epoch_from_log_key(&entry.key)).filter(|&epoch| epoch > 0).collect();

   epochs.sort_unstable();
   Ok(epochs)
}

/// The newest epoch in an index's commit log, or `None` when it has no entries yet.
pub async fn get_newest_epoch(store: &dyn BlobStore, index_id: &str) -> Result<Option<u64>> {
   Ok(list_log_epochs(store, index_id, None).await?.last().copied())
}

/// An epoch to commit.
pub struct NewEntry<'a> {
   pub index_id: &'a str,
   pub epoch: u64,

   /// The newest epoch before it, when the index has one.
   pub previous: Option<u64>,
   pub manifest: Bytes,
}

/// When a commit must not happen any more, in milliseconds since the Unix epoch, by a clock.
#[derive(Clone, Copy)]
pub struct Deadline<'a> {
   pub clock: &'a dyn Clock,
   pub at: i64,
}

impl Deadline<'_> {
   fn has_passed(&self) -> bool {
      self.clock.now() > self.at
   }

   /// Whether a request for a name can end before the deadline, however slow it is.
   fn has_time_for_name(&self) -> bool {
      self.at - self.clock.now() > NAME_TIMEOUT.as_millis() as i64
   }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitResult {
   /// With what failed of the epoch's name.
   Committed(NameFailures),

   /// Another writer's entry holds the epoch: the work starts over on the winner.
   Lost,

   /// The deadline passed before the commit wrote the log entry.
   OutOfTime,
}

/// Commits an epoch: its name, its log entry, and then the delete of the name before it
/// (docs/builder.md#epoch-names). When the first create of the name worked, a crash in
/// between leaves one name too many, and never one too few. The result reports a name that
/// fails, which changes nothing about the commit.
pub async fn write_log_entry(store: &dyn BlobStore, entry: NewEntry<'_>, deadline: Option<Deadline<'_>>) -> Result<CommitResult> {
   let NewEntry { index_id, epoch, previous, manifest } = entry;
   let has_name = deadline.is_none_or(|deadline| deadline.has_time_for_name()) && create_name(store, index_id, epoch).await.is_ok();

   if deadline.is_some_and(|deadline| deadline.has_passed()) {
      return Ok(CommitResult::OutOfTime);
   }

   let key = format!("{}{}", get_index_prefix(index_id), get_log_key(epoch));

   if create_with_confirmation(store, &key, manifest).await? != PutResult::Created {
      return Ok(CommitResult::Lost);
   }

   let create_again = async {
      match has_name {
         true => Ok(()),
         false => create_name(store, index_id, epoch).await,
      }
   };

   // The older name goes also when the new one failed: servers list the log of an index that
   // has no name, and trust one that has an old name.
   let deletes = join_all(previous.map(|previous| delete_name(store, index_id, previous)));
   let (created, deletes) = futures::join!(create_again, deletes);

   Ok(CommitResult::Committed(NameFailures::new(created, deletes)))
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::formats::crc64nvme::crc64nvme_base64;
   use crate::testing::memory_blob_store::MemoryBlobStore;

   async fn put(store: &MemoryBlobStore, key: &str, body: &'static [u8]) {
      let body = Bytes::from_static(body);
      let checksum = crc64nvme_base64(&body);

      store.put_if_absent(key, body, &checksum).await.unwrap();
   }

   #[tokio::test]
   async fn lists_index_ids_in_name_order() {
      let store = MemoryBlobStore::new();

      for key in
         ["indexes/notes/log/1.json", "indexes/articles/log/1.json", "indexes/articles/state/1.json", "changes/books/commits/1.json"]
      {
         put(&store, key, b"{}").await;
      }

      assert_eq!(list_index_ids(&store, INDEXES_PREFIX).await.unwrap(), ["articles", "notes"]);
      assert_eq!(list_index_ids(&store, "changes/").await.unwrap(), ["books"]);
   }

   #[tokio::test]
   async fn lists_commit_records_and_log_epochs() {
      let store = MemoryBlobStore::new();
      let names = ["2YBXZHqCHEdmhp5sdLmoTEW73NQ", "2YBXZHqCjn9u9XPqNaTCk9OXKKF"];

      for name in names {
         put(&store, &get_commit_record_key("i", name), b"{}").await;
      }

      put(&store, "changes/i/commits/not-a-ksuid.json", b"{}").await;
      put(&store, "changes/i/commits/sub/2YBXZHqCHEdmhp5sdLmoTEW73NQ.json", b"{}").await;

      let all = list_commit_records(&store, "i", None).await.unwrap();
      let after = list_commit_records(&store, "i", Some(names[0])).await.unwrap();

      assert_eq!(all.iter().map(|record| record.name.as_str()).collect::<Vec<_>>(), names);
      assert_eq!(after.len(), 1);
      assert_eq!(after[0].key, "changes/i/commits/2YBXZHqCjn9u9XPqNaTCk9OXKKF.json");

      let write = async |epoch: u64, manifest: &'static [u8]| {
         let entry = NewEntry { index_id: "i", epoch, previous: None, manifest: Bytes::from_static(manifest) };

         write_log_entry(&store, entry, None).await.unwrap()
      };

      assert_eq!(write(1, b"one").await, CommitResult::Committed(NameFailures::default()));
      assert_eq!(write(1, b"one").await, CommitResult::Committed(NameFailures::default()));
      assert_eq!(write(1, b"two").await, CommitResult::Lost);
      assert_eq!(write(2, b"two").await, CommitResult::Committed(NameFailures::default()));
      assert_eq!(list_log_epochs(&store, "i", None).await.unwrap(), vec![1, 2]);
      assert_eq!(list_log_epochs(&store, "i", Some(1)).await.unwrap(), vec![2]);
      assert_eq!(get_newest_epoch(&store, "j").await.unwrap(), None);
   }
}
