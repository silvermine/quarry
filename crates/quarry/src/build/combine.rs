//! Combining small deltas (docs/builder.md#combining-deltas): choosing which of an
//! epoch's newest deltas the next delta takes in, and reading their live documents.

use serde::Serialize;

use crate::build::builder::{get_segment_bytes, EpochSnapshot};
use crate::build::delta::{DeltaPlan, ParentEpoch};
use crate::build::merge::for_each_live_document;
use crate::errors::Result;
use crate::manifest::manifest::Manifest;
use crate::manifest::segment_entry::SegmentKind;

/// The default for the most stored bytes that a batch and the deltas taken can have.
pub const DEFAULT_MAX_COMBINED_BYTES: u64 = 32 * 1024 * 1024;

/// How much larger than everything already taken a delta can be, and still be taken. The
/// builder then takes small deltas soon, and writes a large one again only after its size
/// has grown.
const MAX_SIZE_RATIO: u64 = 2;

/// The size of a delta, or of the batch that the next delta is built from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeltaSize {
   /// Live documents plus their chunks.
   pub units: u64,

   /// Stored bytes: a delta's objects, or a batch's parts.
   pub bytes: u64,
}

impl DeltaSize {
   /// The stored bytes that taking the delta costs: without live documents, none is read.
   fn get_read_bytes(&self) -> u64 {
      if self.units == 0 {
         0
      } else {
         self.bytes
      }
   }
}

/// What a delta took in, for its build record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CombineReport {
   /// The deltas taken.
   pub segments: u64,

   /// Their live documents, which the new delta holds.
   pub documents: u64,

   /// The stored bytes of the deltas that had live documents to read.
   pub bytes: u64,
}

/// Why a delta left the small deltas before it, when the rule would have taken some.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HoldReason {
   /// An epoch took a second attempt less than 24 hours ago.
   SecondAttempt,

   /// A transaction of the batch has waited for 24 hours or more. A combine can have failed
   /// on it, and the collector can have deleted the claim that would show it.
   OldTransaction,
}

/// What combining did for one delta.
#[derive(Debug, Clone, Default)]
pub struct CombineOutcome {
   pub combined: Option<CombineReport>,
   pub held_back: Option<HoldReason>,
}

/// Which deltas the next one takes in.
#[derive(Debug, Clone, Copy)]
pub struct CombineRule {
   /// The deltas an epoch can have before a merge is due (`mergeDeltaCount`).
   pub delta_limit: usize,

   /// The most bytes of the batch and the deltas taken, to keep the builder's memory low.
   pub max_bytes: u64,
}

impl CombineRule {
   /// Count how many of an epoch's deltas, listed oldest first, the delta of a batch takes
   /// in, from the newest back. Only a run at the end is taken, so no segment that stays
   /// gets another ordinal base.
   pub fn count_taken(&self, deltas: &[DeltaSize], batch: DeltaSize) -> usize {
      let is_full = deltas.len() >= self.delta_limit;
      let mut taken = batch;
      let mut count = 0;

      for delta in deltas.iter().rev() {
         let bytes = taken.bytes.saturating_add(delta.get_read_bytes());
         let is_small = delta.units <= taken.units.saturating_mul(MAX_SIZE_RATIO);
         let is_forced = is_full && count == 0;

         if bytes > self.max_bytes || !(is_small || is_forced) {
            break;
         }

         taken = DeltaSize { units: taken.units + delta.units, bytes };
         count += 1;
      }

      count
   }
}

/// List the sizes of the deltas after an epoch's base, oldest first.
pub fn list_delta_sizes(manifest: &Manifest) -> Vec<DeltaSize> {
   let first = manifest.segments.iter().rposition(|segment| segment.kind != SegmentKind::Delta).map_or(0, |last_base| last_base + 1);

   manifest.segments[first..]
      .iter()
      .map(|segment| {
         let tombstones = manifest.tombstones.as_ref().and_then(|tombstones| tombstones.get(&segment.id));
         let dead = tombstones.map_or(0, |entry| entry.count + entry.chunk_count);
         let units = u64::from(segment.doc_count) + u64::from(segment.chunk_count);

         DeltaSize { units: units.saturating_sub(dead), bytes: get_segment_bytes(segment) as u64 }
      })
      .collect()
}

/// Move the live documents of the parent's newest deltas, whose sizes are `taken`, into a
/// plan, so the delta of the plan replaces those deltas. A document that the plan deletes or
/// replaces stays out.
pub async fn take_deltas(
   parent: &ParentEpoch,
   snapshot: &EpochSnapshot,
   plan: &mut DeltaPlan,
   taken: &[DeltaSize],
) -> Result<CombineReport> {
   let kept_segments = parent.readers.len() - taken.len();
   let replaced = plan.tombstones.split_off(&kept_segments);
   let own_documents = plan.upserts.len();

   for segment_index in kept_segments..parent.readers.len() {
      let is_kept = |ordinal: u32| !replaced.get(&segment_index).is_some_and(|ordinals| ordinals.contains(&ordinal));

      for_each_live_document(parent, snapshot, segment_index, is_kept, |_, document| {
         plan.upserts.push(document);
         Ok(())
      })
      .await?;
   }

   plan.kept_segments = kept_segments;
   plan.upserts.sort_unstable_by(|a, b| a.id.as_bytes().cmp(b.id.as_bytes()));

   Ok(CombineReport {
      segments: taken.len() as u64,
      documents: (plan.upserts.len() - own_documents) as u64,
      bytes: taken.iter().map(DeltaSize::get_read_bytes).sum(),
   })
}

#[cfg(test)]
mod tests {
   use super::*;

   const MB: u64 = 1024 * 1024;

   fn rule() -> CombineRule {
      CombineRule { delta_limit: 8, max_bytes: 32 * MB }
   }

   /// Deltas of these units, oldest first, that take next to no bytes.
   fn sized(units: &[u64]) -> Vec<DeltaSize> {
      units.iter().map(|&units| DeltaSize { units, bytes: units }).collect()
   }

   fn batch(units: u64) -> DeltaSize {
      DeltaSize { units, bytes: units }
   }

   #[test]
   fn takes_the_newest_deltas_that_are_not_much_larger_than_what_is_taken() {
      assert_eq!(rule().count_taken(&sized(&[900, 100, 3]), batch(2)), 1);
      assert_eq!(rule().count_taken(&sized(&[900, 100, 5]), batch(40)), 1);
      assert_eq!(rule().count_taken(&sized(&[900, 100, 45]), batch(10)), 0);
      assert_eq!(rule().count_taken(&sized(&[900, 100, 45, 10]), batch(30)), 3);
   }

   #[test]
   fn takes_a_delta_of_exactly_twice_the_size_taken() {
      assert_eq!(rule().count_taken(&sized(&[10]), batch(5)), 1);
      assert_eq!(rule().count_taken(&sized(&[11]), batch(5)), 0);
   }

   #[test]
   fn takes_the_newest_delta_when_the_epoch_has_as_many_as_a_merge_allows() {
      let large = sized(&[1000; 8]);

      assert_eq!(rule().count_taken(&large[..7], batch(1)), 0);

      // What the first one adds then makes the others small enough.
      assert_eq!(rule().count_taken(&large, batch(1)), 8);
      assert_eq!(rule().count_taken(&sized(&[9000, 9000, 9000, 9000, 9000, 9000, 9000, 100]), batch(1)), 1);
   }

   #[test]
   fn takes_no_more_bytes_than_fit_beside_the_batch() {
      let delta = DeltaSize { units: 1, bytes: 10 * MB };
      let batch = |bytes| DeltaSize { units: 1, bytes };

      assert_eq!(rule().count_taken(&[delta; 8], batch(2 * MB)), 3);
      assert_eq!(rule().count_taken(&[delta; 8], batch(2 * MB + 1)), 2);
      assert_eq!(rule().count_taken(&[delta; 8], batch(32 * MB)), 0);
      assert_eq!(rule().count_taken(&[delta; 8], batch(u64::MAX)), 0);
   }

   #[test]
   fn takes_deltas_without_live_documents_whatever_their_bytes() {
      let dead = DeltaSize { units: 0, bytes: 100 * MB };

      assert_eq!(rule().count_taken(&[dead, dead], batch(1)), 2);
      assert_eq!(rule().count_taken(&[], batch(1)), 0);
   }
}
