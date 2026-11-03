//! Position regions: each term's token positions, in one group per posting block so a
//! phrase query reads only the blocks it scores (docs/formats/lexical.md).

use crate::errors::{QuarryError, Result};
use crate::formats::byte_reader::ByteReader;

/// Decode one position group: for each posting in order, `varint` count then that many
/// varint deltas, the first the position itself and the rest gaps. Anything after the
/// group is ignored.
pub fn decode_position_group(bytes: &[u8], posting_count: usize) -> Result<Vec<Vec<u32>>> {
   let mut reader = ByteReader::new(bytes);
   let mut result = Vec::with_capacity(posting_count.min(bytes.len()));

   for _ in 0..posting_count {
      let count = reader.read_varint()? as usize;

      // Every delta takes at least a byte, so a count above the remaining bytes is a
      // truncated group; checking first keeps a corrupt count from sizing the vector.
      if count > reader.remaining() {
         return Err(QuarryError::CorruptData("position group is truncated".to_string()));
      }

      let mut positions = Vec::with_capacity(count);
      let mut previous: u32 = 0;

      for _ in 0..count {
         // Only a corrupt group could pass u32 here; wrapping keeps it from panicking.
         previous = previous.wrapping_add(reader.read_varint()?);
         positions.push(previous);
      }

      result.push(positions);
   }

   Ok(result)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn decodes_groups() {
      // Posting 0: [3, 5, 135]; posting 1: []; posting 2: [0].
      let bytes = [3, 3, 2, 0x82, 0x01, 0, 1, 0, 0xee];

      assert_eq!(decode_position_group(&bytes, 3).unwrap(), vec![vec![3, 5, 135], vec![], vec![0]]);
      assert_eq!(decode_position_group(&bytes, 0).unwrap(), Vec::<Vec<u32>>::new());
   }

   #[test]
   fn rejects_truncated_groups() {
      assert!(decode_position_group(&[3, 1, 1], 1).is_err());
      assert!(decode_position_group(&[1, 1], 2).is_err());
   }
}
