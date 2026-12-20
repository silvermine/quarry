//! Alternative counts (`BSAC`): for each unit of a text variant with an alternative weight,
//! the positions that hold more than one token and how many each holds, which chunk scores
//! and phrase rescoring weigh matches by (docs/formats/lexical.md#alternative-counts-bsac).

use bytes::Bytes;

use crate::errors::{QuarryError, Result};
use crate::formats::byte_reader::ByteReader;
use crate::formats::byte_writer::ByteWriter;
use crate::formats::header::{read_header, write_header, Magic, HEADER_SIZE};
use crate::formats::token_position::{TokenPosition, MAX_ALTERNATIVES};

/// Units in each group of alternative counts.
pub const UNITS_PER_GROUP: usize = 128;

/// A position that holds more than one token, and how many it holds.
pub type PositionCount = (u32, u8);

/// List the positions of a token list that hold more than one token, with their counts.
pub fn list_position_counts(positions: &[TokenPosition]) -> Vec<PositionCount> {
   positions
      .iter()
      .enumerate()
      .filter(|(_, position)| position.tokens().len() > 1)
      .map(|(at, position)| (at as u32, position.tokens().len() as u8))
      .collect()
}

/// Encode one group from its units' lists, each unit with one list per listed field
/// variant. Only the lists that hold a count are written, so a unit with none takes
/// no bytes.
pub fn encode_alternative_group(units: &[Vec<Vec<PositionCount>>]) -> Vec<u8> {
   let mut writer = ByteWriter::new();
   let lists: Vec<(usize, usize, &Vec<PositionCount>)> = units
      .iter()
      .enumerate()
      .flat_map(|(unit, lists)| lists.iter().enumerate().map(move |(field, counts)| (unit, field, counts)))
      .filter(|(_, _, counts)| !counts.is_empty())
      .collect();

   write_header(&mut writer, Magic::AlternativeCounts, lists.len() as u32, 0);

   for (unit, field, counts) in lists {
      let mut previous = 0;

      writer.write_varint(unit as u32);
      writer.write_varint(field as u32);
      writer.write_varint(counts.len() as u32);

      for &(position, count) in counts {
         writer.write_varint(position - previous);
         writer.write_u8(count);
         previous = position;
      }
   }

   writer.into_bytes()
}

/// One unit's counts for one field variant.
#[derive(Debug, Clone, PartialEq)]
struct CountList {
   unit: u32,
   field: u32,
   counts: Vec<PositionCount>,
}

/// A group of alternative counts, decoded and checked when it is loaded.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AlternativeGroup {
   /// The lists in ascending unit, then field, order.
   lists: Vec<CountList>,
}

impl AlternativeGroup {
   /// Decode a group. A group whose lists are out of order, name a unit or field past the
   /// store's, hold positions out of order or a count outside 2 to 64, or leave bytes after
   /// the last list, is corrupt data.
   pub fn parse(bytes: &Bytes, field_count: usize, units_per_group: usize) -> Result<AlternativeGroup> {
      let corrupt = |message: &str| QuarryError::CorruptData(format!("alternative counts: {message}"));
      let header = read_header(bytes, Magic::AlternativeCounts)?;
      let list_count = header.record_count as usize;

      // Each list takes at least five bytes: its unit, field, count, and one entry.
      if list_count > bytes.len().saturating_sub(HEADER_SIZE) / 5 {
         return Err(corrupt("more lists than its bytes can hold"));
      }

      let mut reader = ByteReader::at(bytes, HEADER_SIZE);
      let mut lists: Vec<CountList> = Vec::with_capacity(list_count);

      for _ in 0..list_count {
         let unit = reader.read_varint()?;
         let field = reader.read_varint()?;
         let count = reader.read_varint()? as usize;
         let is_after = lists.last().is_none_or(|last| (last.unit, last.field) < (unit, field));

         if unit as usize >= units_per_group || field as usize >= field_count || !is_after {
            return Err(corrupt("a list is out of order or outside the store"));
         }

         if count == 0 || count > reader.remaining() / 2 {
            return Err(corrupt("a list's length is wrong"));
         }

         let mut counts = Vec::with_capacity(count);
         let mut position = 0u32;

         for index in 0..count {
            let delta = reader.read_varint()?;
            let held = reader.read_u8()?;

            if (index > 0 && delta == 0) || held < 2 || held as usize > MAX_ALTERNATIVES {
               return Err(corrupt("a position or its count is out of range"));
            }

            position = position.checked_add(delta).ok_or_else(|| corrupt("a position is out of range"))?;
            counts.push((position, held));
         }

         lists.push(CountList { unit, field, counts });
      }

      if reader.remaining() != 0 {
         return Err(corrupt("bytes after the last list"));
      }

      Ok(AlternativeGroup { lists })
   }

   /// What the group takes in memory.
   pub fn byte_length(&self) -> usize {
      self.lists.iter().map(|list| 32 + (8 * list.counts.len())).sum::<usize>() + 32
   }

   /// The counts of a unit, by its index in the group, for the `field`th field variant of
   /// the store, in ascending position order: empty when every position holds one token.
   pub fn get_counts(&self, unit: u32, field: usize) -> &[PositionCount] {
      let key = (unit, field as u32);

      match self.lists.binary_search_by(|list| (list.unit, list.field).cmp(&key)) {
         Ok(index) => &self.lists[index].counts,
         Err(_) => &[],
      }
   }
}

/// The count of alternatives at a position, from a unit's counts: 1 when the position is
/// not listed.
pub fn get_position_count(counts: &[PositionCount], position: u32) -> usize {
   match counts.binary_search_by_key(&position, |&(at, _)| at) {
      Ok(index) => counts[index].1 as usize,
      Err(_) => 1,
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn parse(bytes: Vec<u8>, field_count: usize) -> Result<AlternativeGroup> {
      AlternativeGroup::parse(&Bytes::from(bytes), field_count, UNITS_PER_GROUP)
   }

   #[test]
   fn lists_only_positions_that_hold_several_tokens() {
      let tokens: Vec<TokenPosition> = serde_json::from_value(serde_json::json!(["a", ["b", "c"], null, ["d", "e", "f"]])).unwrap();

      assert_eq!(list_position_counts(&tokens), vec![(1, 2), (3, 3)]);
   }

   #[test]
   fn round_trips_the_lists_of_a_group_and_skips_units_without_counts() {
      let units = vec![vec![vec![], vec![(0, 2), (300, 64)]], vec![vec![], vec![]], vec![vec![(7, 3)], vec![]]];
      let bytes = encode_alternative_group(&units);
      let group = parse(bytes.clone(), 2).unwrap();

      assert_eq!(&bytes[..4], b"BSAC");
      assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 2);
      assert_eq!(group.get_counts(0, 1), &[(0, 2), (300, 64)]);
      assert_eq!(group.get_counts(0, 0), &[]);
      assert_eq!(group.get_counts(1, 1), &[]);
      assert_eq!(group.get_counts(2, 0), &[(7, 3)]);
      assert_eq!(get_position_count(group.get_counts(0, 1), 300), 64);
      assert_eq!(get_position_count(group.get_counts(0, 1), 299), 1);
      assert_eq!(parse(encode_alternative_group(&[]), 2).unwrap(), AlternativeGroup::default());
   }

   #[test]
   fn refuses_a_damaged_group() {
      let bytes = encode_alternative_group(&[vec![vec![(4, 2), (5, 3)]]]);
      let mut longer = bytes.clone();
      let mut low_count = bytes.clone();
      let mut repeated = bytes.clone();
      let mut many = bytes.clone();

      longer.push(0);
      // The bytes after the header: unit 0, field 0, 2 entries, then delta 4 and count 2.
      low_count[HEADER_SIZE + 4] = 1;
      repeated[HEADER_SIZE + 5] = 0;
      many[8..12].copy_from_slice(&u32::MAX.to_le_bytes());

      assert!(parse(bytes.clone(), 1).is_ok());
      assert!(parse(bytes.clone(), 0).is_err());
      assert!(parse(longer, 1).is_err());
      assert!(parse(low_count, 1).is_err());
      assert!(parse(repeated, 1).is_err());
      assert!(parse(many, 1).is_err());
      assert!(parse(encode_alternative_group(&[vec![vec![(1, 65)]]]), 1).is_err());
      assert!(AlternativeGroup::parse(&Bytes::from(encode_alternative_group(&[vec![], vec![vec![(1, 2)]]])), 1, 1).is_err());
   }
}
