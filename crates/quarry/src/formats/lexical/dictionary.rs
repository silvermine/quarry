//! Term dictionaries: fixed-width entry blocks (`BSDI`) a reader binary-searches in
//! place, and the index (`BSDX`) of each block's key range (docs/formats/lexical.md).

use bytes::Bytes;

use crate::errors::{QuarryError, Result};
use crate::formats::byte_writer::ByteWriter;
use crate::formats::header::{read_header, write_header, Magic, HEADER_SIZE};

pub const DICTIONARY_ENTRY_SIZE: usize = 40;
pub const MAX_ENTRIES_PER_BLOCK: usize = 8192;
pub const NO_POSITION_FILE: u16 = 0xffff;

/// Entries the builder puts in one dictionary block.
pub const DICTIONARY_BLOCK_ENTRIES: usize = 512;

const FLAG_BLOCKED: u8 = 1;
const FLAG_HAS_POSITIONS: u8 = 2;
const INDEX_RECORD_SIZE: usize = 24;

/// One term's dictionary entry: where its postings and positions are, and the statistics
/// the query planner needs before reading them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictionaryEntry {
   pub term_key: u64,
   pub document_frequency: u32,
   pub max_impact: u8,
   pub is_blocked: bool,
   pub has_positions: bool,

   /// Index into the segment's `postings` file list.
   pub posting_file: u16,
   pub posting_offset: u32,
   pub posting_length: u32,

   /// Index into the segment's `positions` file list, or 0xFFFF when there are none.
   pub position_file: u16,
   pub position_offset: u32,
   pub position_length: u32,

   /// For a blocked list, 8 + 16 x blocks; 0 when unblocked.
   pub head_length: u32,
}

/// Encode an entry's flags byte, shared by every format that stores dictionary entries.
#[inline]
pub fn encode_entry_flags(entry: &DictionaryEntry) -> u8 {
   (if entry.is_blocked { FLAG_BLOCKED } else { 0 }) | (if entry.has_positions { FLAG_HAS_POSITIONS } else { 0 })
}

/// Decode an entry's flags byte into `(is_blocked, has_positions)`.
#[inline]
pub fn decode_entry_flags(flags: u8) -> (bool, bool) {
   ((flags & FLAG_BLOCKED) != 0, (flags & FLAG_HAS_POSITIONS) != 0)
}

#[inline]
pub(crate) fn read_u16(bytes: &[u8], at: usize) -> u16 {
   u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

#[inline]
pub(crate) fn read_u32(bytes: &[u8], at: usize) -> u32 {
   u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

#[inline]
pub(crate) fn read_u64(bytes: &[u8], at: usize) -> u64 {
   u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// Serialize a term dictionary block: from 1 to 8,192 fixed-width 40-byte entries,
/// sorted by term key with no duplicates.
pub fn encode_dictionary_block(entries: &[DictionaryEntry]) -> Result<Vec<u8>> {
   if entries.is_empty() || entries.len() > MAX_ENTRIES_PER_BLOCK {
      return Err(QuarryError::InvalidRequest("a dictionary block holds from 1 to 8,192 entries".to_string()));
   }

   if entries.windows(2).any(|pair| pair[1].term_key <= pair[0].term_key) {
      return Err(QuarryError::InvalidRequest("dictionary entries must be in strictly ascending term-key order".to_string()));
   }

   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + (DICTIONARY_ENTRY_SIZE * entries.len()));

   write_header(&mut writer, Magic::TermDictionary, entries.len() as u32, 0);

   for entry in entries {
      writer.write_u64(entry.term_key);
      writer.write_u32(entry.document_frequency);
      writer.write_u8(entry.max_impact);
      writer.write_u8(encode_entry_flags(entry));
      writer.write_u16(entry.posting_file);
      writer.write_u32(entry.posting_offset);
      writer.write_u32(entry.posting_length);
      writer.write_u16(entry.position_file);
      writer.write_u16(0);
      writer.write_u32(entry.position_offset);
      writer.write_u32(entry.position_length);
      writer.write_u32(entry.head_length);
   }

   Ok(writer.into_bytes())
}

/// A parsed view over a dictionary block (`BSDI`). Entries are decoded on demand, so
/// looking up one key touches only the entries the binary search visits.
#[derive(Debug, Clone)]
pub struct DictionaryBlock {
   bytes: Bytes,
   count: usize,
}

impl DictionaryBlock {
   pub fn new(bytes: Bytes) -> Result<DictionaryBlock> {
      let header = read_header(&bytes, Magic::TermDictionary)?;
      let count = header.record_count as usize;

      if bytes.len() != HEADER_SIZE + (DICTIONARY_ENTRY_SIZE * count) {
         return Err(QuarryError::CorruptData("dictionary block length does not match its entry count".to_string()));
      }

      Ok(DictionaryBlock { bytes, count })
   }

   pub fn entry_count(&self) -> usize {
      self.count
   }

   /// Find a term's entry by binary search; `None` when the term is not in this block.
   pub fn find(&self, term_key: u64) -> Option<DictionaryEntry> {
      let mut low: i64 = 0;
      let mut high: i64 = self.count as i64 - 1;

      while low <= high {
         let middle = (low + high) >> 1;
         let key = self.key_at(middle as usize);

         if key == term_key {
            return Some(self.decode_at(middle as usize));
         }

         if key < term_key {
            low = middle + 1;
         } else {
            high = middle - 1;
         }
      }

      None
   }

   pub fn entry_at(&self, index: usize) -> Result<DictionaryEntry> {
      if index >= self.count {
         return Err(QuarryError::CorruptData(format!("dictionary entry {} passes end of block ({} entries)", index, self.count)));
      }

      Ok(self.decode_at(index))
   }

   #[inline]
   fn key_at(&self, index: usize) -> u64 {
      read_u64(&self.bytes, HEADER_SIZE + (DICTIONARY_ENTRY_SIZE * index))
   }

   fn decode_at(&self, index: usize) -> DictionaryEntry {
      let start = HEADER_SIZE + (DICTIONARY_ENTRY_SIZE * index);
      let b = &self.bytes[start..start + DICTIONARY_ENTRY_SIZE];
      let (is_blocked, has_positions) = decode_entry_flags(b[13]);

      DictionaryEntry {
         term_key: read_u64(b, 0),
         document_frequency: read_u32(b, 8),
         max_impact: b[12],
         is_blocked,
         has_positions,
         posting_file: read_u16(b, 14),
         posting_offset: read_u32(b, 16),
         posting_length: read_u32(b, 20),
         position_file: read_u16(b, 24),
         position_offset: read_u32(b, 28),
         position_length: read_u32(b, 32),
         head_length: read_u32(b, 36),
      }
   }
}

/// One block's place in a segment's dictionary blocks file, by its first and last keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictionaryBlockRange {
   pub first: u64,
   pub last: u64,
   pub offset: u32,
   pub length: u32,
}

/// Serialize a dictionary index from its blocks' ranges, in key order.
pub fn encode_dictionary_index(ranges: &[DictionaryBlockRange]) -> Vec<u8> {
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + (INDEX_RECORD_SIZE * ranges.len()));

   write_header(&mut writer, Magic::DictionaryIndex, ranges.len() as u32, 0);

   for range in ranges {
      writer.write_u64(range.first);
      writer.write_u64(range.last);
      writer.write_u32(range.offset);
      writer.write_u32(range.length);
   }

   writer.into_bytes()
}

/// Parse a dictionary index (`BSDX`): each block's first and last term keys and its byte
/// range in the blocks file, in key order.
pub fn parse_dictionary_index(bytes: &[u8]) -> Result<Vec<DictionaryBlockRange>> {
   let header = read_header(bytes, Magic::DictionaryIndex)?;
   let count = header.record_count as usize;

   if bytes.len() != HEADER_SIZE + (INDEX_RECORD_SIZE * count) {
      return Err(QuarryError::CorruptData("dictionary index length does not match its block count".to_string()));
   }

   Ok(bytes[HEADER_SIZE..]
      .chunks_exact(INDEX_RECORD_SIZE)
      .map(|r| DictionaryBlockRange { first: read_u64(r, 0), last: read_u64(r, 8), offset: read_u32(r, 16), length: read_u32(r, 20) })
      .collect())
}

/// Find the block whose key range holds a term key, by binary search of a dictionary
/// index's ranges; `None` when no block can hold the key.
pub fn find_block_range(ranges: &[DictionaryBlockRange], term_key: u64) -> Option<&DictionaryBlockRange> {
   let mut low: i64 = 0;
   let mut high: i64 = ranges.len() as i64 - 1;

   while low <= high {
      let middle = (low + high) >> 1;
      let range = &ranges[middle as usize];

      if term_key < range.first {
         high = middle - 1;
      } else if term_key > range.last {
         low = middle + 1;
      } else {
         return Some(range);
      }
   }

   None
}

#[cfg(test)]
pub(crate) mod tests {
   use super::*;

   pub(crate) fn header(magic: &[u8; 4], count: u32) -> Vec<u8> {
      let mut out = Vec::new();

      out.extend_from_slice(magic);
      out.extend_from_slice(&1u16.to_le_bytes());
      out.extend_from_slice(&0u16.to_le_bytes());
      out.extend_from_slice(&count.to_le_bytes());
      out.extend_from_slice(&0u32.to_le_bytes());
      out
   }

   pub(crate) fn entry(key: u64) -> DictionaryEntry {
      DictionaryEntry {
         term_key: key,
         document_frequency: key as u32 * 3,
         max_impact: (key % 250) as u8 + 1,
         is_blocked: key % 2 == 0,
         has_positions: key % 3 == 0,
         posting_file: 2,
         posting_offset: 1000 + key as u32,
         posting_length: 77,
         position_file: if key % 3 == 0 { 1 } else { NO_POSITION_FILE },
         position_offset: 5,
         position_length: 6,
         head_length: if key % 2 == 0 { 24 } else { 0 },
      }
   }

   #[test]
   fn encodes_what_it_reads() {
      let entries: Vec<DictionaryEntry> = (1..=101).map(|k| entry(k * 10)).collect();
      let bytes = encode_dictionary_block(&entries).unwrap();

      assert_eq!(bytes, encode_block(&entries));

      let block = DictionaryBlock::new(Bytes::from(bytes)).unwrap();

      assert!(entries.iter().enumerate().all(|(index, e)| block.entry_at(index).unwrap() == *e));
      assert!(encode_dictionary_block(&[]).is_err());
      assert!(encode_dictionary_block(&[entry(2), entry(2)]).is_err());

      let ranges = vec![
         DictionaryBlockRange { first: 1, last: 10, offset: 0, length: 100 },
         DictionaryBlockRange { first: 20, last: u64::MAX, offset: 100, length: 50 },
      ];

      assert_eq!(parse_dictionary_index(&encode_dictionary_index(&ranges)).unwrap(), ranges);
      assert_eq!(parse_dictionary_index(&encode_dictionary_index(&[])).unwrap(), vec![]);
   }

   fn encode_block(entries: &[DictionaryEntry]) -> Vec<u8> {
      let mut out = header(b"BSDI", entries.len() as u32);

      for e in entries {
         out.extend_from_slice(&e.term_key.to_le_bytes());
         out.extend_from_slice(&e.document_frequency.to_le_bytes());
         out.push(e.max_impact);
         out.push((e.is_blocked as u8) | ((e.has_positions as u8) << 1));
         out.extend_from_slice(&e.posting_file.to_le_bytes());
         out.extend_from_slice(&e.posting_offset.to_le_bytes());
         out.extend_from_slice(&e.posting_length.to_le_bytes());
         out.extend_from_slice(&e.position_file.to_le_bytes());
         out.extend_from_slice(&0u16.to_le_bytes());
         out.extend_from_slice(&e.position_offset.to_le_bytes());
         out.extend_from_slice(&e.position_length.to_le_bytes());
         out.extend_from_slice(&e.head_length.to_le_bytes());
      }
      out
   }

   #[test]
   fn finds_every_entry_and_misses_absent_keys() {
      let entries: Vec<DictionaryEntry> = (1..=101).map(|k| entry(k * 10)).collect();
      let block = DictionaryBlock::new(Bytes::from(encode_block(&entries))).unwrap();

      assert_eq!(block.entry_count(), 101);
      for e in &entries {
         assert_eq!(block.find(e.term_key), Some(*e));
      }
      for k in [0u64, 5, 15, 1011, u64::MAX] {
         assert_eq!(block.find(k), None);
      }
      assert_eq!(block.entry_at(3).unwrap(), entries[3]);
      assert!(block.entry_at(101).is_err());
   }

   #[test]
   fn rejects_a_block_whose_length_does_not_match() {
      let mut bytes = encode_block(&[entry(1)]);

      bytes.push(0);
      assert!(DictionaryBlock::new(Bytes::from(bytes)).is_err());
   }

   #[test]
   fn parses_an_index_and_finds_ranges() {
      let ranges = vec![
         DictionaryBlockRange { first: 1, last: 10, offset: 0, length: 100 },
         DictionaryBlockRange { first: 20, last: 30, offset: 100, length: 50 },
         DictionaryBlockRange { first: 31, last: u64::MAX, offset: 150, length: 70 },
      ];
      let mut bytes = header(b"BSDX", 3);

      for r in &ranges {
         bytes.extend_from_slice(&r.first.to_le_bytes());
         bytes.extend_from_slice(&r.last.to_le_bytes());
         bytes.extend_from_slice(&r.offset.to_le_bytes());
         bytes.extend_from_slice(&r.length.to_le_bytes());
      }

      let parsed = parse_dictionary_index(&bytes).unwrap();

      assert_eq!(parsed, ranges);
      assert_eq!(find_block_range(&parsed, 0), None);
      assert_eq!(find_block_range(&parsed, 10), Some(&ranges[0]));
      assert_eq!(find_block_range(&parsed, 15), None);
      assert_eq!(find_block_range(&parsed, 20), Some(&ranges[1]));
      assert_eq!(find_block_range(&parsed, u64::MAX), Some(&ranges[2]));
      assert_eq!(find_block_range(&[], 5), None);
   }
}
