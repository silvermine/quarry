//! The commit log in storage: key helpers and complete listings, which a query worker
//! uses to find an index's newest epoch (docs/builder.md#the-commit-log).

use crate::errors::Result;
use crate::storage::blob_store::{BlobStore, ListEntry, ListOptions};

pub use crate::manifest::manifest::{get_epoch_from_log_key, get_log_key};

/// Every entry and rolled-up prefix under a listing prefix.
#[derive(Debug, Clone, Default)]
pub struct Listing {
   pub entries: Vec<ListEntry>,
   pub prefixes: Vec<String>,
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
