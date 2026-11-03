//! Ordinal ranges of posting blocks and units, for deciding which blocks hold a
//! candidate's postings.

use crate::formats::lexical::postings::BlockedListHead;
use crate::query::lexical::PlannedTerm;
use crate::schema::index_schema::Unit;

/// Merge posting block reads separated by at most this many bytes into one request.
pub const BLOCK_GAP_BYTES: u64 = 4096;

/// An inclusive range of unit ordinals. Signed, because an empty range is written
/// `last < first`, and a document without children has `last == -1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitRange {
   pub first: i64,
   pub last: i64,
}

/// Find the first index whose value is not before the target: the lower bound of a
/// binary search over `length` sorted items. Returns `length` when every item is before.
#[inline]
pub fn get_lower_bound(length: usize, mut is_before: impl FnMut(usize) -> bool) -> usize {
   let mut low = 0;
   let mut high = length;

   while low < high {
      let middle = (low + high) >> 1;

      if is_before(middle) {
         low = middle + 1;
      } else {
         high = middle;
      }
   }

   low
}

/// Get a block's ordinal range: after the previous block's last ordinal, up to and
/// including its own.
#[inline]
pub fn get_block_range(head: &BlockedListHead, block_index: usize) -> UnitRange {
   let first = if block_index == 0 { 0 } else { head.skips[block_index - 1].last_ordinal as i64 + 1 };

   UnitRange { first, last: head.skips[block_index].last_ordinal as i64 }
}

/// Get the unit ordinals a document can have postings under for a term: the document
/// itself, or its children's range (empty for a document without children).
pub fn get_unit_range(term: &PlannedTerm, ordinal: u32) -> UnitRange {
   if term.unit == Unit::Document {
      return UnitRange { first: ordinal as i64, last: ordinal as i64 };
   }

   let range = term.segment.get_child_range(ordinal);

   UnitRange { first: range.start as i64, last: range.end as i64 - 1 }
}

/// List the blocks of a list whose ordinal ranges overlap a unit range, ascending.
pub fn list_overlapping_blocks(head: &BlockedListHead, range: UnitRange) -> Vec<usize> {
   let mut blocks = Vec::new();

   if range.last < range.first {
      return blocks;
   }

   let low = get_lower_bound(head.skips.len(), |index| (head.skips[index].last_ordinal as i64) < range.first);
   let mut block = low;

   while block < head.skips.len() && get_block_range(head, block).first <= range.last {
      blocks.push(block);
      block += 1;
   }

   blocks
}

/// Check whether ascending ordinals hold any ordinal in a unit range.
#[inline]
pub fn has_ordinal_in_range(ordinals: &[u32], range: UnitRange) -> bool {
   let index = get_lower_bound(ordinals.len(), |i| (ordinals[i] as i64) < range.first);

   index < ordinals.len() && (ordinals[index] as i64) <= range.last
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::formats::lexical::postings::SkipEntry;

   fn head(lasts: &[u32]) -> BlockedListHead {
      BlockedListHead {
         posting_count: lasts.len() as u32 * 128,
         skips: lasts
            .iter()
            .map(|last| SkipEntry { last_ordinal: *last, block_offset: 0, position_group_offset: 0, max_impact: 1, count: 128 })
            .collect(),
         head_length: 8 + 16 * lasts.len(),
      }
   }

   #[test]
   fn finds_lower_bounds() {
      let values = [1, 3, 3, 7];

      assert_eq!(get_lower_bound(4, |i| values[i] < 0), 0);
      assert_eq!(get_lower_bound(4, |i| values[i] < 3), 1);
      assert_eq!(get_lower_bound(4, |i| values[i] < 4), 3);
      assert_eq!(get_lower_bound(4, |i| values[i] < 8), 4);
      assert_eq!(get_lower_bound(0, |_| true), 0);
   }

   #[test]
   fn lists_overlapping_blocks() {
      let head = head(&[99, 199, 299]);

      assert_eq!(get_block_range(&head, 0), UnitRange { first: 0, last: 99 });
      assert_eq!(get_block_range(&head, 1), UnitRange { first: 100, last: 199 });
      assert_eq!(list_overlapping_blocks(&head, UnitRange { first: 50, last: 50 }), vec![0]);
      assert_eq!(list_overlapping_blocks(&head, UnitRange { first: 99, last: 100 }), vec![0, 1]);
      assert_eq!(list_overlapping_blocks(&head, UnitRange { first: 150, last: 400 }), vec![1, 2]);
      assert!(list_overlapping_blocks(&head, UnitRange { first: 300, last: 400 }).is_empty());
      assert!(list_overlapping_blocks(&head, UnitRange { first: 0, last: -1 }).is_empty());
   }

   #[test]
   fn checks_ordinals_in_range() {
      let ordinals = [2, 5, 9];

      assert!(has_ordinal_in_range(&ordinals, UnitRange { first: 5, last: 5 }));
      assert!(has_ordinal_in_range(&ordinals, UnitRange { first: 6, last: 9 }));
      assert!(!has_ordinal_in_range(&ordinals, UnitRange { first: 6, last: 8 }));
      assert!(!has_ordinal_in_range(&ordinals, UnitRange { first: 10, last: 20 }));
      assert!(!has_ordinal_in_range(&ordinals, UnitRange { first: 0, last: -1 }));
   }
}
