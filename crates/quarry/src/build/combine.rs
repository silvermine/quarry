//! Combining small deltas (docs/builder.md#combining-deltas): choosing which of an
//! epoch's newest deltas the next delta takes in.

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
         // Nothing of a delta without live documents is read.
         let bytes = if delta.units == 0 { taken.bytes } else { taken.bytes.saturating_add(delta.bytes) };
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
