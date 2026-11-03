//! Tombstone files: one segment's deleted segment-local ordinals as a portable Roaring
//! bitmap, with no Quarry file header (docs/formats/tombstones.md).

use crate::errors::Result;
use crate::formats::roaring::{decode_roaring, encode_roaring, TombstoneSet};

/// Get a tombstone file's key, relative to the index's prefix:
/// `tombstones/{ksuid}/{segmentId}.roar`, with one folder per builder attempt so two
/// attempts never write the same name.
pub fn get_tombstone_key(attempt_ksuid: &str, segment_id: &str) -> String {
   format!("tombstones/{}/{}.roar", attempt_ksuid, segment_id)
}

/// Serialize a segment's tombstoned ordinals, in any order; duplicates are ignored. A
/// file holds every tombstoned ordinal of its segment, so a builder passes the union of
/// the parent's set and its own.
pub fn encode_tombstones(ordinals: impl IntoIterator<Item = u32>) -> Vec<u8> {
   encode_roaring(ordinals)
}

/// Parse a tombstone file into its ordinals, ascending.
pub fn decode_tombstones(bytes: &[u8]) -> Result<Vec<u32>> {
   decode_roaring(bytes)
}

/// Parse a tombstone file into a membership set, checking every ordinal is inside the
/// segment.
pub fn read_tombstone_set(bytes: &[u8], document_count: u32) -> Result<TombstoneSet> {
   TombstoneSet::new(&decode_tombstones(bytes)?, document_count)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn round_trips_a_union() {
      let parent = decode_tombstones(&encode_tombstones([7, 2])).unwrap();
      let bytes = encode_tombstones(parent.into_iter().chain([2, 40_000, 70_000]));

      assert_eq!(decode_tombstones(&bytes).unwrap(), vec![2, 7, 40_000, 70_000]);

      let set = read_tombstone_set(&bytes, 70_001).unwrap();

      assert_eq!(set.count(), 4);
      assert!(set.has(70_000) && !set.has(3));
      assert!(read_tombstone_set(&bytes, 70_000).is_err());
   }

   #[test]
   fn names_files_per_attempt() {
      assert_eq!(get_tombstone_key("2abc", "2seg"), "tombstones/2abc/2seg.roar");
   }
}
