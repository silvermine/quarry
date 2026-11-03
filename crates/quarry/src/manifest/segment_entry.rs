//! One segment's entry in a manifest (docs/formats/manifest.md), read and written with
//! the keys in their fixed stored order.

use indexmap::IndexMap;
use serde::Deserialize;

/// An object's recorded length and checksum, from a manifest's object tables.
#[derive(Debug, Clone, Deserialize)]
pub struct ObjectRecord {
   pub bytes: u64,
   pub crc64nvme: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VectorFieldRecord {
   pub rows: u32,
   pub dims: u32,
   pub i8_dims: u32,
   pub partitions: u32,
   pub binary: String,
   pub i8: String,
   pub rowmap: String,
   #[serde(default)]
   pub partition_dir: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct FieldStats {
   pub tokens: u64,
   pub units: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DictionaryRef {
   pub index: String,
   pub blocks: String,
   pub terms: u64,
}

/// The document store: row groups of `rows_per_group` documents, concatenated in `rows`,
/// at the byte offsets in `offsets`, so the manifest stays small however many groups.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocstoreRef {
   pub rows_per_group: u32,
   pub groups: u32,
   pub rows: String,
   pub offsets: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudiencesRef {
   pub index: String,
   pub groups: String,
   pub strings: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SegmentKind {
   Base,
   Delta,
}

/// One segment's entry in a manifest (docs/formats/manifest.md). Paths are relative to
/// `indexes/{indexId}/segments/{id}/`. The durable-only `source` is not read: queries
/// never use it, and a writer passes it to `get_segment_entry_json`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SegmentEntry {
   pub id: String,
   pub kind: SegmentKind,
   pub ord_base: u32,
   pub doc_count: u32,
   pub child_count: u32,
   pub impact_scale: f64,
   #[serde(default)]
   pub field_stats: IndexMap<String, FieldStats>,
   #[serde(default)]
   pub children: Option<String>,
   pub idmap: String,
   pub dict: DictionaryRef,
   pub postings: Vec<String>,
   pub positions: Vec<String>,
   pub fast: IndexMap<String, String>,
   pub vectors: IndexMap<String, VectorFieldRecord>,
   pub docstore: DocstoreRef,

   /// The bundle of small objects most queries read (docs/formats/README.md).
   #[serde(default)]
   pub meta: Option<String>,
   #[serde(default)]
   pub audiences: Option<AudiencesRef>,

   /// The common words each pair variant was built with, keyed `{field}.{variant}`.
   /// Queries form pair tokens from this segment's own list.
   #[serde(default)]
   pub pair_words: Option<IndexMap<String, Vec<String>>>,
   pub objects: IndexMap<String, ObjectRecord>,
}

/// Get a document store row group's ordinal range by index, as `(from_ord, to_ord)`.
pub fn get_row_group_record(entry: &SegmentEntry, index: u32) -> (u32, u32) {
   let from_ord = index * entry.docstore.rows_per_group;
   let to_ord = entry.doc_count.min(from_ord + entry.docstore.rows_per_group) - 1;

   (from_ord, to_ord)
}
