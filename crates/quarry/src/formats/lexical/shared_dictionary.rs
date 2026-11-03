//! Shared dictionary blocks (`BSSD`): each term's dictionary entry in every segment of
//! an epoch that holds it, so one lookup finds a term in all of them at once
//! (docs/formats/lexical.md).

use bytes::Bytes;

use crate::errors::{QuarryError, Result};
use crate::formats::byte_writer::ByteWriter;
use crate::formats::header::{read_header, write_header, Magic, HEADER_SIZE};
use crate::formats::lexical::dictionary::{decode_entry_flags, encode_entry_flags, read_u16, read_u32, read_u64, DictionaryEntry};

const SEGMENT_ENTRY_SIZE: usize = 32;
const RECORD_PREFIX_SIZE: usize = 8 + 2;

/// One term's entries in every segment that holds it, each paired with the segment's
/// position in the shared dictionary's segment list. Entries' own `term_key` is not
/// stored; the term's is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedTerm {
   pub term_key: u64,
   pub segments: Vec<(u16, DictionaryEntry)>,
}

fn get_record_size(term: &SharedTerm) -> usize {
   RECORD_PREFIX_SIZE + (SEGMENT_ENTRY_SIZE * term.segments.len())
}

/// Get the bytes one term takes in a block, including its offset slot, for cutting
/// blocks near the target size.
pub fn get_shared_term_size(term: &SharedTerm) -> usize {
   4 + get_record_size(term)
}

/// Serialize a shared dictionary block: an offset table, then each term's key and its
/// entry in each segment that holds it. Terms must be sorted by key with no duplicates; a
/// segment the term is missing from is simply not listed.
pub fn encode_shared_dictionary_block(terms: &[SharedTerm]) -> Result<Vec<u8>> {
   if terms.is_empty() {
      return Err(QuarryError::InvalidRequest("a shared dictionary block holds at least one term".to_string()));
   }

   if terms.windows(2).any(|pair| pair[1].term_key <= pair[0].term_key) {
      return Err(QuarryError::InvalidRequest("shared dictionary terms must be in strictly ascending key order".to_string()));
   }

   let size = terms.iter().map(get_shared_term_size).sum::<usize>() + HEADER_SIZE + 4;
   let mut writer = ByteWriter::with_capacity(size);
   let mut offset = 0usize;

   write_header(&mut writer, Magic::SharedDictionary, terms.len() as u32, 0);

   for term in terms {
      writer.write_u32(offset as u32);
      offset += get_record_size(term);
   }
   writer.write_u32(offset as u32);

   for term in terms {
      writer.write_u64(term.term_key);
      writer.write_u16(term.segments.len() as u16);

      for (segment, entry) in &term.segments {
         writer.write_u16(*segment);
         writer.write_u32(entry.document_frequency);
         writer.write_u8(entry.max_impact);
         writer.write_u8(encode_entry_flags(entry));
         writer.write_u16(entry.posting_file);
         writer.write_u32(entry.posting_offset);
         writer.write_u32(entry.posting_length);
         writer.write_u16(entry.position_file);
         writer.write_u32(entry.position_offset);
         writer.write_u32(entry.position_length);
         writer.write_u32(entry.head_length);
      }
   }

   Ok(writer.into_bytes())
}

/// A parsed view over a shared dictionary block (`BSSD`). A lookup decodes only the term
/// it finds.
#[derive(Debug, Clone)]
pub struct SharedDictionaryBlock {
   bytes: Bytes,
   count: usize,
   records_start: usize,
}

fn corrupt(message: &str) -> QuarryError {
   QuarryError::CorruptData(message.to_string())
}

impl SharedDictionaryBlock {
   pub fn new(bytes: Bytes) -> Result<SharedDictionaryBlock> {
      let header = read_header(&bytes, Magic::SharedDictionary)?;
      let count = header.record_count as usize;
      let records_start = HEADER_SIZE + (4 * (count + 1));

      if bytes.len() < records_start {
         return Err(corrupt("shared dictionary block is shorter than its offset table"));
      }

      let block = SharedDictionaryBlock { bytes, count, records_start };

      if block.bytes.len() != records_start + block.offset_at(count) {
         return Err(corrupt("shared dictionary block length does not match its offsets"));
      }

      Ok(block)
   }

   pub fn term_count(&self) -> usize {
      self.count
   }

   /// Find a term's entries by binary search: each segment's entry, paired with the
   /// segment's position in the dictionary's segment list, in stored order. Empty when
   /// the term is absent.
   pub fn find(&self, term_key: u64) -> Result<Vec<(u16, DictionaryEntry)>> {
      let mut low: i64 = 0;
      let mut high: i64 = self.count as i64 - 1;

      while low <= high {
         let middle = (low + high) >> 1;
         let start = self.record_start(middle as usize)?;
         let key = read_u64(&self.bytes, start);

         if key == term_key {
            return self.decode(start, term_key);
         }

         if key < term_key {
            low = middle + 1;
         } else {
            high = middle - 1;
         }
      }

      Ok(Vec::new())
   }

   #[inline]
   fn offset_at(&self, index: usize) -> usize {
      read_u32(&self.bytes, HEADER_SIZE + (4 * index)) as usize
   }

   fn record_start(&self, index: usize) -> Result<usize> {
      let start = self.records_start + self.offset_at(index);

      if start + RECORD_PREFIX_SIZE > self.bytes.len() {
         return Err(corrupt("shared dictionary record passes end of block"));
      }

      Ok(start)
   }

   fn decode(&self, start: usize, term_key: u64) -> Result<Vec<(u16, DictionaryEntry)>> {
      let count = read_u16(&self.bytes, start + 8) as usize;
      let entries_start = start + RECORD_PREFIX_SIZE;
      let entries_end = entries_start + (SEGMENT_ENTRY_SIZE * count);

      if entries_end > self.bytes.len() {
         return Err(corrupt("shared dictionary record passes end of block"));
      }

      Ok(self.bytes[entries_start..entries_end]
         .chunks_exact(SEGMENT_ENTRY_SIZE)
         .map(|b| {
            let (is_blocked, has_positions) = decode_entry_flags(b[7]);
            let entry = DictionaryEntry {
               term_key,
               document_frequency: read_u32(b, 2),
               max_impact: b[6],
               is_blocked,
               has_positions,
               posting_file: read_u16(b, 8),
               posting_offset: read_u32(b, 10),
               posting_length: read_u32(b, 14),
               position_file: read_u16(b, 18),
               position_offset: read_u32(b, 20),
               position_length: read_u32(b, 24),
               head_length: read_u32(b, 28),
            };

            (read_u16(b, 0), entry)
         })
         .collect())
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::formats::lexical::dictionary::tests::{entry, header};

   fn encode(terms: &[(u64, Vec<(u16, DictionaryEntry)>)]) -> Vec<u8> {
      let mut out = header(b"BSSD", terms.len() as u32);
      let mut offset = 0u32;

      for (_, segments) in terms {
         out.extend_from_slice(&offset.to_le_bytes());
         offset += (RECORD_PREFIX_SIZE + SEGMENT_ENTRY_SIZE * segments.len()) as u32;
      }
      out.extend_from_slice(&offset.to_le_bytes());

      for (key, segments) in terms {
         out.extend_from_slice(&key.to_le_bytes());
         out.extend_from_slice(&(segments.len() as u16).to_le_bytes());
         for (segment, e) in segments {
            out.extend_from_slice(&segment.to_le_bytes());
            out.extend_from_slice(&e.document_frequency.to_le_bytes());
            out.push(e.max_impact);
            out.push((e.is_blocked as u8) | ((e.has_positions as u8) << 1));
            out.extend_from_slice(&e.posting_file.to_le_bytes());
            out.extend_from_slice(&e.posting_offset.to_le_bytes());
            out.extend_from_slice(&e.posting_length.to_le_bytes());
            out.extend_from_slice(&e.position_file.to_le_bytes());
            out.extend_from_slice(&e.position_offset.to_le_bytes());
            out.extend_from_slice(&e.position_length.to_le_bytes());
            out.extend_from_slice(&e.head_length.to_le_bytes());
         }
      }
      out
   }

   #[test]
   fn finds_a_term_in_every_segment_that_holds_it() {
      let terms: Vec<(u64, Vec<(u16, DictionaryEntry)>)> = (1..=40u64)
         .map(|k| {
            let key = k * 7;
            let segments = (0..(k % 4) as u16 + 1).map(|s| (s * 2, entry(key))).collect();

            (key, segments)
         })
         .collect();
      let block = SharedDictionaryBlock::new(Bytes::from(encode(&terms))).unwrap();

      assert_eq!(block.term_count(), 40);
      for (key, segments) in &terms {
         assert_eq!(&block.find(*key).unwrap(), segments);
      }
      assert!(block.find(8).unwrap().is_empty());
      assert!(block.find(0).unwrap().is_empty());
      assert!(block.find(u64::MAX).unwrap().is_empty());
   }

   #[test]
   fn encodes_what_it_reads() {
      let terms: Vec<SharedTerm> = (1..=40u64)
         .map(|k| SharedTerm { term_key: k * 7, segments: (0..(k % 4) as u16 + 1).map(|s| (s * 2, entry(k * 7))).collect() })
         .collect();
      let pairs: Vec<(u64, Vec<(u16, DictionaryEntry)>)> = terms.iter().map(|t| (t.term_key, t.segments.clone())).collect();
      let bytes = encode_shared_dictionary_block(&terms).unwrap();

      assert_eq!(bytes, encode(&pairs));
      assert_eq!(get_shared_term_size(&terms[0]), 4 + 10 + 64);

      let block = SharedDictionaryBlock::new(Bytes::from(bytes)).unwrap();

      assert!(terms.iter().all(|t| block.find(t.term_key).unwrap() == t.segments));
      assert!(encode_shared_dictionary_block(&[]).is_err());
      assert!(encode_shared_dictionary_block(&[terms[1].clone(), terms[0].clone()]).is_err());
   }

   #[test]
   fn rejects_a_block_whose_length_does_not_match_its_offsets() {
      let mut bytes = encode(&[(5, vec![(0, entry(5))])]);

      bytes.push(0);
      assert!(SharedDictionaryBlock::new(Bytes::from(bytes)).is_err());
   }
}
