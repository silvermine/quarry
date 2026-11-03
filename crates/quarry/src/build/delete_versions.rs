//! Remembered deletes: an epoch's ID deletes and filter deletes with their versions, kept
//! across epochs in the delete-versions file (`deletes/{ksuid}.bin`, `BSDV`), so a
//! delayed, older upsert cannot bring a deleted document back (docs/builder.md, the
//! version rule; the file's layout is docs/formats/document-store.md).

use std::collections::HashMap;

use bytes::Bytes;

use crate::build::log::get_index_prefix;
use crate::build::settings::IndexSettings;
use crate::errors::{QuarryError, Result};
use crate::formats::document_store as store;
use crate::producer::format::Filter;
use crate::schema::canonical_json::canonicalize_json;
use crate::storage::blob_store::BlobStore;

const DAY_MILLIS: f64 = 86_400_000.0;

/// One remembered ID delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdDelete {
   pub document_id: String,
   pub version: u64,

   /// Milliseconds since the Unix epoch, from the builder's clock; it decides only how
   /// long the delete is remembered.
   pub deleted_at: i64,
}

/// The name the delete-versions format gives an ID delete.
pub type DeleteVersion = IdDelete;

/// Whether a document matches one filter: any of its values for the filter's fast
/// keyword field is listed. `has_value(field, value)` answers for the document.
pub fn is_filter_matched(filter: &Filter, has_value: &dyn Fn(&str, &str) -> bool) -> bool {
   filter.any_of.iter().any(|value| has_value(&filter.field, value))
}

/// One remembered filter delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterDelete {
   pub filters: Vec<Filter>,
   pub version: u64,
   pub deleted_at: i64,
}

impl FilterDelete {
   /// Whether a document matches every filter; no filters match every document, as a
   /// replace's implicit delete does.
   pub fn matches(&self, has_value: &dyn Fn(&str, &str) -> bool) -> bool {
      self.filters.iter().all(|filter| is_filter_matched(filter, has_value))
   }

   /// The filters as the canonical JSON of the commit record's `filters` array.
   pub fn get_filter_bytes(&self) -> Vec<u8> {
      let value = serde_json::to_value(&self.filters).expect("filters always serialize");

      canonicalize_json(&value).expect("filters hold only strings").into_bytes()
   }
}

/// The deletes an epoch remembers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteVersions {
   ids: HashMap<String, IdDelete>,
   filters: Vec<FilterDelete>,
}

impl DeleteVersions {
   /// Read a delete-versions file.
   pub fn new(bytes: impl AsRef<[u8]>) -> Result<DeleteVersions> {
      DeleteVersions::decode(bytes.as_ref())
   }

   pub fn from_entries(ids: impl IntoIterator<Item = IdDelete>, filters: impl IntoIterator<Item = FilterDelete>) -> DeleteVersions {
      let mut versions = DeleteVersions::default();

      versions.add(ids, filters);
      versions
   }

   pub fn is_empty(&self) -> bool {
      self.ids.is_empty() && self.filters.is_empty()
   }

   /// Find a document's recorded ID delete.
   pub fn find(&self, document_id: &str) -> Option<&IdDelete> {
      self.ids.get(document_id)
   }

   pub fn entry_count(&self) -> usize {
      self.ids.len()
   }

   /// Every remembered ID delete, in no particular order.
   pub fn list_all(&self) -> Result<Vec<IdDelete>> {
      Ok(self.ids.values().cloned().collect())
   }

   pub fn list_filter_deletes(&self) -> &[FilterDelete] {
      &self.filters
   }

   /// Get the highest version of a remembered filter delete the document matches, if any.
   pub fn get_filter_version(&self, has_value: &dyn Fn(&str, &str) -> bool) -> Option<u64> {
      self.filters.iter().filter(|delete| delete.matches(has_value)).map(|delete| delete.version).max()
   }

   /// Whether an upsert at `version` is stale against the remembered deletes alone: an ID
   /// delete wins a tie, a filter delete removes only versions less than its own.
   pub fn is_upsert_stale(&self, document_id: &str, version: u64, has_value: &dyn Fn(&str, &str) -> bool) -> bool {
      let is_id_deleted = self.find(document_id).is_some_and(|delete| version <= delete.version);

      is_id_deleted || self.get_filter_version(has_value).is_some_and(|filter_version| version < filter_version)
   }

   /// Add deletes. A later ID delete of the same document replaces the earlier one only
   /// when its version is not lower; an identical filter delete is kept once.
   pub fn add(&mut self, ids: impl IntoIterator<Item = IdDelete>, filters: impl IntoIterator<Item = FilterDelete>) {
      for delete in ids {
         let is_newer = self.ids.get(&delete.document_id).is_none_or(|existing| delete.version >= existing.version);

         if is_newer {
            self.ids.insert(delete.document_id.clone(), delete);
         }
      }

      for delete in filters {
         let existing = self.filters.iter_mut().find(|existing| existing.version == delete.version && existing.filters == delete.filters);

         match existing {
            Some(existing) => existing.deleted_at = existing.deleted_at.max(delete.deleted_at),
            None => self.filters.push(delete),
         }
      }
   }

   /// Drop entries deleted before `cutoff`, whichever kind they are.
   pub fn retain_since(&mut self, cutoff: i64) {
      self.ids.retain(|_, delete| delete.deleted_at >= cutoff);
      self.filters.retain(|delete| delete.deleted_at >= cutoff);
   }

   /// Serialize as a `BSDV` file (docs/formats/document-store.md#delete-versions-bsdv).
   pub fn encode(&self) -> Vec<u8> {
      let ids: Vec<store::DeleteVersion> = self
         .ids
         .values()
         .map(|delete| store::DeleteVersion {
            document_id: delete.document_id.clone(),
            version: delete.version,
            deleted_at: delete.deleted_at.max(0) as u64,
         })
         .collect();
      let filters: Vec<store::FilterDelete> = self
         .filters
         .iter()
         .map(|delete| store::FilterDelete {
            version: delete.version,
            deleted_at: delete.deleted_at.max(0) as u64,
            filters: String::from_utf8(delete.get_filter_bytes()).expect("canonical JSON is UTF-8"),
         })
         .collect();

      store::encode_delete_versions(&ids, &filters)
   }

   pub fn decode(bytes: &[u8]) -> Result<DeleteVersions> {
      let file = store::DeleteVersions::new(Bytes::copy_from_slice(bytes))?;
      let mut versions = DeleteVersions::default();

      for delete in file.list_all()? {
         let delete = IdDelete { document_id: delete.document_id, version: delete.version, deleted_at: delete.deleted_at as i64 };

         versions.ids.insert(delete.document_id.clone(), delete);
      }

      for delete in file.filter_deletes() {
         let filters = serde_json::from_str(&delete.filters)
            .map_err(|_| QuarryError::CorruptData("delete-versions file: a filter delete is not valid filters JSON".to_string()))?;

         versions.filters.push(FilterDelete { filters, version: delete.version, deleted_at: delete.deleted_at as i64 });
      }

      Ok(versions)
   }
}

/// Serialize ID deletes and filter deletes as a `BSDV` file. A later ID delete of the
/// same document replaces an earlier one with a lower version.
pub fn encode_delete_versions(deletes: &[IdDelete], filters: &[FilterDelete]) -> Vec<u8> {
   DeleteVersions::from_entries(deletes.iter().cloned(), filters.iter().cloned()).encode()
}

/// Get the oldest deletion time an epoch keeps: entries younger than
/// `changeRetentionDays` survive.
pub fn get_retention_cutoff(now: i64, settings: &IndexSettings) -> i64 {
   now - (settings.change_retention_days * DAY_MILLIS) as i64
}

/// Read an epoch's delete-versions file, named by its manifest's `deletes` key relative to
/// the index; an epoch without one remembers nothing.
pub async fn load_delete_versions(store: &dyn BlobStore, index_id: &str, deletes: Option<&str>) -> Result<DeleteVersions> {
   let Some(key) = deletes else {
      return Ok(DeleteVersions::default());
   };

   DeleteVersions::decode(&store.get(&format!("{}{key}", get_index_prefix(index_id)), None).await?)
}

/// The next epoch's remembered deletes: the parent's plus the epoch's own, keeping only
/// entries younger than `changeRetentionDays`; `None` when nothing changed, so the
/// epoch names its parent's file. A rebuild passes `always` to write one regardless.
pub fn carry_forward(
   parent: &DeleteVersions,
   ids: Vec<IdDelete>,
   filters: Vec<FilterDelete>,
   cutoff: i64,
   always: bool,
) -> Option<(DeleteVersions, Bytes)> {
   if ids.is_empty() && filters.is_empty() && !always {
      return None;
   }

   let mut next = parent.clone();

   next.add(ids, filters);
   next.retain_since(cutoff);

   let bytes = Bytes::from(next.encode());

   Some((next, bytes))
}

#[cfg(test)]
mod tests {
   use super::*;

   fn clause(field: &str, values: &[&str]) -> Filter {
      Filter::any_of(field, values.iter().copied())
   }

   fn sample() -> DeleteVersions {
      DeleteVersions::from_entries(
         [
            IdDelete { document_id: "b".into(), version: 5, deleted_at: 100 },
            IdDelete { document_id: "a".into(), version: 7, deleted_at: 200 },
         ],
         [FilterDelete { filters: vec![clause("collection", &["c-17"])], version: 10, deleted_at: 300 }],
      )
   }

   #[test]
   fn round_trips_both_kinds() {
      let versions = sample();
      let bytes = versions.encode();

      assert_eq!(&bytes[..4], b"BSDV");
      assert_eq!(DeleteVersions::decode(&bytes).unwrap(), versions);
      assert_eq!(versions.list_filter_deletes()[0].get_filter_bytes(), br#"[{"anyOf":["c-17"],"field":"collection"}]"#);

      let ids_only = DeleteVersions::from_entries([IdDelete { document_id: "x".into(), version: 1, deleted_at: 2 }], []);
      let bytes = ids_only.encode();

      assert_eq!(bytes.len(), 16 + 32 + 1);
      assert_eq!(&bytes[6..8], &[0, 0]);
      assert_eq!(DeleteVersions::decode(&bytes).unwrap(), ids_only);
   }

   #[test]
   fn applies_the_version_rule_to_remembered_deletes() {
      let versions = sample();
      let in_collection = |field: &str, value: &str| field == "collection" && value == "c-17";
      let elsewhere = |_: &str, _: &str| false;

      assert!(versions.is_upsert_stale("a", 7, &elsewhere));
      assert!(!versions.is_upsert_stale("a", 8, &elsewhere));
      assert!(versions.is_upsert_stale("z", 9, &in_collection));
      assert!(!versions.is_upsert_stale("z", 10, &in_collection));
      assert!(!versions.is_upsert_stale("z", 9, &elsewhere));
   }

   #[test]
   fn carries_forward_within_retention() {
      let parent = sample();
      let added = vec![IdDelete { document_id: "c".into(), version: 1, deleted_at: 400 }];

      assert!(carry_forward(&parent, vec![], vec![], 0, false).is_none());

      let (next, bytes) = carry_forward(&parent, added, vec![], 250, false).unwrap();

      assert!(next.find("b").is_none());
      assert!(next.find("a").is_none());
      assert_eq!(next.find("c").map(|delete| delete.version), Some(1));
      assert_eq!(next.list_filter_deletes().len(), 1);
      assert_eq!(DeleteVersions::decode(&bytes).unwrap(), next);
   }
}
