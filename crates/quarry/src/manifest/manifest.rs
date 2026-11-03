//! One epoch's manifest, commit-log entry `log/{epoch}.json` (docs/formats/manifest.md):
//! parsing, statistics, and serialization in its exact stored text (the text of
//! JavaScript's `JSON.stringify(manifest, null, 1)`, keys in a fixed order).

use indexmap::IndexMap;
use serde::Deserialize;

use crate::errors::{QuarryError, Result};
use crate::manifest::segment_entry::{ObjectRecord, SegmentEntry};
use crate::schema::index_schema::{finish_index_schema, IndexSchema};

pub const MANIFEST_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EpochKind {
   Rebuild,
   Delta,
   Merge,
   Rollback,
   Advance,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TombstoneEntry {
   pub key: String,
   pub count: u64,
   pub child_count: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestStats {
   pub doc_count: f64,
   pub child_count: f64,
   pub field_avg_len: IndexMap<String, f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Analysis {
   pub fingerprints: IndexMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SharedDictionaryRef {
   /// The `BSDX` index of the blocks, relative to the index prefix.
   pub index: String,

   /// The `BSSD` blocks file, relative to the index prefix.
   pub blocks: String,

   /// The segment IDs the dictionary covers, in the order its entries number them.
   pub segments: Vec<String>,
}

/// One epoch's manifest: commit-log entry `log/{epoch}.json` (docs/formats/manifest.md).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
   pub format_version: u32,
   pub index: String,
   pub epoch: u64,
   pub parent_epoch: Option<u64>,
   pub kind: EpochKind,
   pub created_at: String,
   pub builder: String,
   pub schema: IndexSchema,
   pub schema_hash: String,
   #[serde(default)]
   pub settings: Option<IndexMap<String, f64>>,
   pub term_key_salt: u32,
   pub state: String,
   #[serde(default)]
   pub analysis: Option<Analysis>,

   /// The content hash of the synonym set queries use (docs/synonyms.md).
   #[serde(default)]
   pub synonyms: Option<String>,
   pub stats: ManifestStats,
   #[serde(default)]
   pub deletes: Option<String>,
   pub segments: Vec<SegmentEntry>,
   #[serde(default)]
   pub tombstones: Option<IndexMap<String, TombstoneEntry>>,
   pub objects: IndexMap<String, ObjectRecord>,

   /// One dictionary for the listed segments, so a lookup reads one block in all.
   #[serde(default)]
   pub shared_dictionary: Option<SharedDictionaryRef>,
}

fn pad_epoch(epoch: u64) -> String {
   format!("{epoch:012}")
}

/// Get the commit-log key for an epoch: `log/` plus 12 zero-padded digits.
pub fn get_log_key(epoch: u64) -> String {
   format!("log/{}.json", pad_epoch(epoch))
}

/// Get the epoch number from a key ending in `log/{epoch}.json`, or `None` when the key
/// is not a log entry.
pub fn get_epoch_from_log_key(key: &str) -> Option<u64> {
   let stem = key.strip_suffix(".json")?;
   let digits = stem.get(stem.len().checked_sub(12)?..)?;
   let is_log = stem[..stem.len() - 12].ends_with("log/") && digits.bytes().all(|byte| byte.is_ascii_digit());

   is_log.then(|| digits.parse().ok()).flatten()
}

pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest> {
   let json: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| QuarryError::CorruptData("manifest is not JSON".to_string()))?;
   let mut manifest: Manifest = serde_json::from_value(json).map_err(|err| QuarryError::CorruptData(format!("invalid manifest: {err}")))?;

   if manifest.format_version != MANIFEST_FORMAT_VERSION || manifest.epoch == 0 || manifest.parent_epoch == Some(0) {
      return Err(QuarryError::CorruptData("invalid manifest: formatVersion or epoch".to_string()));
   }

   if manifest.segments.iter().any(|segment| segment.impact_scale <= 0.0) {
      return Err(QuarryError::CorruptData("invalid manifest: impactScale must be positive".to_string()));
   }

   finish_index_schema(&mut manifest.schema);
   Ok(manifest)
}

/// Parse a manifest's `createdAt` (ISO 8601) as milliseconds since the Unix epoch, as
/// `Date.parse` does for the builder's whole-second UTC timestamps.
pub fn parse_created_at_millis(created_at: &str) -> Result<i64> {
   let parsed = time::OffsetDateTime::parse(created_at, &time::format_description::well_known::Rfc3339)
      .map_err(|err| QuarryError::CorruptData(format!("invalid createdAt {created_at}: {err}")))?;

   Ok((parsed.unix_timestamp_nanos() / 1_000_000) as i64)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn maps_epochs_to_log_keys_and_back() {
      assert_eq!(get_log_key(1), "log/000000000001.json");
      assert_eq!(get_epoch_from_log_key("indexes/a/log/000000000012.json"), Some(12));
      assert_eq!(get_epoch_from_log_key("log/000000000012.json"), Some(12));
      assert_eq!(get_epoch_from_log_key("indexes/a/log/00000000012.json"), None);
      assert_eq!(get_epoch_from_log_key("indexes/a/log/000000000012.json.crc"), None);
      assert_eq!(get_epoch_from_log_key("indexes/a/xlog/000000000012.json"), Some(12));
      assert_eq!(parse_created_at_millis("2026-11-02T06:20:02Z").unwrap(), 1793600402000);
   }
}
