//! Position regions: each term's token positions, in one group per posting block so a
//! phrase query reads only the blocks it scores (docs/formats/lexical.md).

use crate::errors::{QuarryError, Result};
use crate::formats::byte_reader::ByteReader;
use crate::formats::byte_writer::ByteWriter;
use crate::formats::lexical::postings::POSTINGS_PER_BLOCK;

/// A term's encoded position region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPositionRegion {
   pub bytes: Vec<u8>,

   /// Each group's offset within the region, one per posting block.
   pub group_offsets: Vec<u32>,
}

/// Encode a term's position region from each posting's ascending, distinct, 0-based token
/// positions, in list order: one group per posting block (one in total for an unblocked
/// list). A group holds, for each posting, `varint` count then that many varint deltas;
/// the first delta is the position itself and the rest are gaps.
pub fn encode_position_region<P: AsRef<[u32]>>(positions_per_posting: &[P]) -> Result<EncodedPositionRegion> {
   let is_blocked = positions_per_posting.len() > POSTINGS_PER_BLOCK;
   let group_size = if is_blocked { POSTINGS_PER_BLOCK } else { positions_per_posting.len().max(1) };
   let mut writer = ByteWriter::new();
   let mut group_offsets = Vec::with_capacity(positions_per_posting.len().div_ceil(POSTINGS_PER_BLOCK).max(1));

   // An empty list still has its one (empty) group.
   if positions_per_posting.is_empty() {
      group_offsets.push(0);
   }

   for group in positions_per_posting.chunks(group_size) {
      group_offsets.push(writer.len() as u32);

      for positions in group {
         let positions = positions.as_ref();
         let mut previous = 0;

         writer.write_varint(positions.len() as u32);

         for (index, &position) in positions.iter().enumerate() {
            if index > 0 && position <= previous {
               return Err(QuarryError::InvalidRequest("positions must be ascending and distinct".to_string()));
            }
            writer.write_varint(position - previous);
            previous = position;
         }
      }
   }

   Ok(EncodedPositionRegion { bytes: writer.into_bytes(), group_offsets })
}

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
   fn encodes_what_it_decodes() {
      let region = encode_position_region(&[vec![3, 5, 135], vec![], vec![0]]).unwrap();

      assert_eq!(region.bytes, vec![3, 3, 2, 0x82, 0x01, 0, 1, 0]);
      assert_eq!(region.group_offsets, vec![0]);

      let many: Vec<Vec<u32>> = (0..300u32).map(|i| (0..i % 4).map(|j| i + j * 200).collect()).collect();
      let region = encode_position_region(&many).unwrap();

      assert_eq!(region.group_offsets.len(), 3);
      for (index, chunk) in many.chunks(POSTINGS_PER_BLOCK).enumerate() {
         let start = region.group_offsets[index] as usize;

         assert_eq!(decode_position_group(&region.bytes[start..], chunk.len()).unwrap(), chunk);
      }

      assert_eq!(encode_position_region::<Vec<u32>>(&[]).unwrap().group_offsets, vec![0]);
      assert!(encode_position_region(&[vec![2, 2]]).is_err());
      assert!(encode_position_region(&[vec![3, 1]]).is_err());
   }

   #[test]
   fn rejects_truncated_groups() {
      assert!(decode_position_group(&[3, 1, 1], 1).is_err());
      assert!(decode_position_group(&[1, 1], 2).is_err());
   }
}
