//! Posting lists: each term's ordinals and one-byte impacts, stored unblocked when short
//! and behind a skip table of fixed-size blocks when long (docs/formats/lexical.md).

use std::sync::Arc;

use bytes::Bytes;

use crate::errors::{QuarryError, Result};
use crate::formats::byte_writer::ByteWriter;

/// Lists with more postings than this are blocked behind a skip table.
pub const POSTINGS_PER_BLOCK: usize = 128;

/// A query reads a posting list of at most this many bytes whole.
pub const WHOLE_READ_LIMIT_BYTES: usize = 32 * 1024;

pub const NO_POSITION_GROUP: u32 = 0xffffffff;

const SKIP_ENTRY_SIZE: usize = 16;
const BLOCKED_PREFIX_SIZE: usize = 8;
const HIGH_BITS: u64 = 0x8080_8080_8080_8080;

/// One document (or child) in a term's posting list: its segment-local ordinal and its
/// precomputed one-byte impact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Posting {
   pub ordinal: u32,
   pub impact: u8,
}

/// An encoded posting list and what its dictionary entry records about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPostingList {
   pub bytes: Vec<u8>,
   pub is_blocked: bool,

   /// For a blocked list, the bytes a query reads first: 8 + 16 x blocks. Else 0.
   pub head_length: u32,
   pub max_impact: u8,
}

/// A blocked list's skip-table entry: everything needed to decide whether to fetch the
/// block, and where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkipEntry {
   pub last_ordinal: u32,

   /// Offset of the block relative to the start of block 0.
   pub block_offset: u32,

   /// Offset of the block's position group relative to the term's position region.
   pub position_group_offset: u32,
   pub max_impact: u8,
   pub count: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedListHead {
   pub posting_count: u32,
   pub skips: Vec<SkipEntry>,
   pub head_length: usize,
}

/// A block's byte range within its list: the offset from the start of the list, and the
/// length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRange {
   pub offset: usize,
   pub length: usize,
}

/// A posting list as parallel arrays: the form queries score from, without one object
/// per posting. Cloning is cheap (shared buffers), and a clone may be a view of part of
/// a larger list, as `slice_block` returns.
#[derive(Debug, Clone)]
pub struct PostingArrays {
   ordinals: Arc<Vec<u32>>,
   start: usize,
   end: usize,
   impacts: Bytes,
}

impl PostingArrays {
   /// Build from parallel arrays of equal length.
   pub fn new(ordinals: Vec<u32>, impacts: Bytes) -> PostingArrays {
      debug_assert_eq!(ordinals.len(), impacts.len());
      let end = ordinals.len();

      PostingArrays { ordinals: Arc::new(ordinals), start: 0, end, impacts }
   }

   #[inline]
   pub fn ordinals(&self) -> &[u32] {
      &self.ordinals[self.start..self.end]
   }

   #[inline]
   pub fn impacts(&self) -> &[u8] {
      &self.impacts
   }

   #[inline]
   pub fn len(&self) -> usize {
      self.end - self.start
   }

   #[inline]
   pub fn is_empty(&self) -> bool {
      self.end == self.start
   }

   /// The bytes the arrays' elements occupy (4 per ordinal and 1 per impact), so the cache
   /// budget counts memory, not stored bytes.
   pub fn byte_length(&self) -> usize {
      (self.len() * 4) + self.impacts.len()
   }
}

fn validate_postings(postings: &[Posting]) -> Result<()> {
   if postings.is_empty() {
      return Err(QuarryError::InvalidRequest("a posting list must have at least one posting".to_string()));
   }

   let is_ascending = postings.windows(2).all(|pair| pair[1].ordinal > pair[0].ordinal);

   if !is_ascending || postings.iter().any(|posting| posting.impact == 0) {
      return Err(QuarryError::InvalidRequest("postings need strictly ascending u32 ordinals and impacts from 1 to 255".to_string()));
   }

   Ok(())
}

fn get_max_impact(postings: &[Posting]) -> u8 {
   postings.iter().map(|posting| posting.impact).max().unwrap_or(0)
}

fn write_run(writer: &mut ByteWriter, postings: &[Posting], previous_ordinal: u32) {
   let mut previous = previous_ordinal;

   for posting in postings {
      writer.write_varint(posting.ordinal - previous);
      previous = posting.ordinal;
   }

   for posting in postings {
      writer.write_u8(posting.impact);
   }
}

/// Split postings (or anything kept per posting, such as positions) into the runs a
/// blocked list stores: 128 per block, the last possibly shorter.
pub fn split_into_blocks<T>(postings: &[T]) -> std::slice::Chunks<'_, T> {
   postings.chunks(POSTINGS_PER_BLOCK)
}

/// Encode a term's posting list. At most 128 postings are stored unblocked:
/// `varint n | varint deltas | u8 impacts`. Longer lists are blocked behind a skip table
/// so each block can be fetched alone.
///
/// For a blocked list, `position_group_offsets` holds each block's position-group offset
/// within the term's position region; `None` means the term has no positions.
pub fn encode_posting_list(postings: &[Posting], position_group_offsets: Option<&[u32]>) -> Result<EncodedPostingList> {
   validate_postings(postings)?;

   let max_impact = get_max_impact(postings);

   if postings.len() <= POSTINGS_PER_BLOCK {
      let mut writer = ByteWriter::with_capacity(5 + (postings.len() * 6));

      writer.write_varint(postings.len() as u32);
      write_run(&mut writer, postings, 0);

      return Ok(EncodedPostingList { bytes: writer.into_bytes(), is_blocked: false, head_length: 0, max_impact });
   }

   let block_count = postings.len().div_ceil(POSTINGS_PER_BLOCK);

   if position_group_offsets.is_some_and(|offsets| offsets.len() != block_count) {
      return Err(QuarryError::InvalidRequest("need one position-group offset per posting block".to_string()));
   }

   let mut blocks = ByteWriter::with_capacity(postings.len() * 3);
   let mut skips = Vec::with_capacity(block_count);
   let mut previous = 0;

   for (index, block) in split_into_blocks(postings).enumerate() {
      let block_offset = blocks.len() as u32;

      write_run(&mut blocks, block, previous);
      previous = block[block.len() - 1].ordinal;
      skips.push(SkipEntry {
         last_ordinal: previous,
         block_offset,
         position_group_offset: position_group_offsets.map_or(NO_POSITION_GROUP, |offsets| offsets[index]),
         max_impact: get_max_impact(block),
         count: block.len() as u8,
      });
   }

   let head_length = BLOCKED_PREFIX_SIZE + (SKIP_ENTRY_SIZE * block_count);
   let mut writer = ByteWriter::with_capacity(head_length + blocks.len());

   writer.write_u32(postings.len() as u32);
   writer.write_u32(block_count as u32);

   for skip in &skips {
      writer.write_u32(skip.last_ordinal);
      writer.write_u32(skip.block_offset);
      writer.write_u32(skip.position_group_offset);
      writer.write_u8(skip.max_impact);
      writer.write_u8(skip.count);
      writer.write_u16(0);
   }

   writer.write_bytes(blocks.as_bytes());

   Ok(EncodedPostingList { bytes: writer.into_bytes(), is_blocked: true, head_length: head_length as u32, max_impact })
}

fn corrupt(message: &str) -> QuarryError {
   QuarryError::CorruptData(message.to_string())
}

#[inline]
fn read_u32(bytes: &[u8], at: usize) -> u32 {
   u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// Read an unsigned LEB128 varint holding a u32 at `position`, with the same checks as
/// `ByteReader.readVarint`; returns the value and the position after it.
fn read_varint(bytes: &[u8], position: usize) -> Result<(u32, usize)> {
   let mut value: u64 = 0;
   let mut position = position;

   for count in 0..5 {
      let byte = *bytes.get(position).ok_or_else(|| corrupt("varint passes end of data"))?;

      position += 1;
      value += ((byte & 0x7f) as u64) << (7 * count);

      if (byte & 0x80) == 0 {
         if value > 0xffffffff {
            return Err(corrupt("varint exceeds u32"));
         }
         return Ok((value as u32, position));
      }
   }

   Err(corrupt("varint longer than five bytes"))
}

/// Decode a run of postings (varint deltas, then impact bytes), appending ordinals to
/// `ordinals`. Returns the offset just past the run's deltas (where its impacts start).
///
/// Ordinals are stored as u32 and accumulate with wrapping arithmetic, so a corrupt run
/// decodes to the same ordinals in every reader.
#[inline]
fn read_run_ordinals(bytes: &[u8], start: usize, count: usize, previous_ordinal: u32, ordinals: &mut Vec<u32>) -> Result<usize> {
   let mut position = start;
   let mut previous = previous_ordinal;
   let mut remaining = count;

   ordinals.reserve(count.min(bytes.len().saturating_sub(start)));

   while remaining > 0 {
      // Most deltas in a dense list fit one byte; take eight such deltas at a time.
      if remaining >= 8 && position + 8 <= bytes.len() {
         let word = u64::from_le_bytes(bytes[position..position + 8].try_into().unwrap());

         if (word & HIGH_BITS) == 0 {
            for byte in word.to_le_bytes() {
               previous = previous.wrapping_add(byte as u32);
               ordinals.push(previous);
            }
            position += 8;
            remaining -= 8;
            continue;
         }
      }

      let byte = *bytes.get(position).ok_or_else(|| corrupt("posting run is truncated or malformed"))?;
      let mut value = (byte & 0x7f) as u32;

      position += 1;

      if (byte & 0x80) != 0 {
         let mut shift: u32 = 7;

         loop {
            if position >= bytes.len() || shift > 28 {
               return Err(corrupt("posting run is truncated or malformed"));
            }

            let byte = bytes[position];

            position += 1;
            value = value.wrapping_add(((byte & 0x7f) as u32) << shift);
            shift += 7;

            if (byte & 0x80) == 0 {
               break;
            }
         }
      }

      previous = previous.wrapping_add(value);
      ordinals.push(previous);
      remaining -= 1;
   }

   if position + count > bytes.len() {
      return Err(corrupt("posting run is truncated"));
   }

   Ok(position)
}

/// Parse a blocked list's head: its posting count and skip table.
///
/// `bytes` holds at least the head's bytes, from the start of the list.
pub fn parse_blocked_list_head(bytes: &[u8]) -> Result<BlockedListHead> {
   if bytes.len() < BLOCKED_PREFIX_SIZE {
      return Err(corrupt("blocked list head is truncated"));
   }

   let posting_count = read_u32(bytes, 0);
   let block_count = read_u32(bytes, 4) as u64;

   if block_count != (posting_count as u64).div_ceil(POSTINGS_PER_BLOCK as u64) {
      return Err(corrupt("blocked list block count does not match its posting count"));
   }

   let head_length = BLOCKED_PREFIX_SIZE + (SKIP_ENTRY_SIZE * block_count as usize);

   if bytes.len() < head_length {
      return Err(corrupt("blocked list head is truncated"));
   }

   let skips = bytes[BLOCKED_PREFIX_SIZE..head_length]
      .chunks_exact(SKIP_ENTRY_SIZE)
      .map(|s| SkipEntry {
         last_ordinal: read_u32(s, 0),
         block_offset: read_u32(s, 4),
         position_group_offset: read_u32(s, 8),
         max_impact: s[12],
         count: s[13],
      })
      .collect();

   Ok(BlockedListHead { posting_count, skips, head_length })
}

/// Get a block's byte range within its list, for a ranged read.
///
/// `list_length` is the list's total length in bytes, from its dictionary entry.
pub fn get_block_range(head: &BlockedListHead, block_index: usize, list_length: usize) -> BlockRange {
   let start = head.head_length + head.skips[block_index].block_offset as usize;
   let is_last = block_index == head.skips.len() - 1;
   let end = if is_last { list_length } else { head.head_length + head.skips[block_index + 1].block_offset as usize };

   BlockRange { offset: start, length: end.wrapping_sub(start) }
}

/// Decode an unblocked posting list (`varint n | varint deltas | u8 impacts`).
///
/// `bytes` is exactly the list's bytes; slicing it shares, not copies, the impacts.
pub fn decode_unblocked_arrays(bytes: &Bytes) -> Result<PostingArrays> {
   let (count, start) = read_varint(bytes, 0)?;
   let count = count as usize;
   let mut ordinals = Vec::new();
   let impacts_start = read_run_ordinals(bytes, start, count, 0, &mut ordinals)?;
   let end = impacts_start + count;

   if end != bytes.len() {
      return Err(corrupt("posting list does not end where its dictionary entry says"));
   }

   Ok(PostingArrays::new(ordinals, bytes.slice(impacts_start..end)))
}

fn previous_last_ordinal(head: &BlockedListHead, block_index: usize) -> u32 {
   if block_index == 0 {
      0
   } else {
      head.skips[block_index - 1].last_ordinal
   }
}

/// Decode one block's ordinals into `ordinals`, checking it against its skip entry.
/// Returns where the block's impacts start within `bytes`.
#[inline]
fn decode_block_into(head: &BlockedListHead, block_index: usize, bytes: &[u8], ordinals: &mut Vec<u32>) -> Result<usize> {
   let skip = &head.skips[block_index];
   let count = skip.count as usize;
   let first = ordinals.len();
   let impacts_start = read_run_ordinals(bytes, 0, count, previous_last_ordinal(head, block_index), ordinals)?;
   let is_last_right = count > 0 && ordinals[first + count - 1] == skip.last_ordinal;

   if impacts_start + count != bytes.len() || !is_last_right {
      return Err(corrupt("posting block does not match its skip entry"));
   }

   Ok(impacts_start)
}

/// Decode one block of a blocked list.
///
/// `bytes` is exactly the block's bytes; slicing it shares, not copies, the impacts.
pub fn decode_block_arrays(head: &BlockedListHead, block_index: usize, bytes: &Bytes) -> Result<PostingArrays> {
   let mut ordinals = Vec::with_capacity(head.skips[block_index].count as usize);
   let impacts_start = decode_block_into(head, block_index, bytes, &mut ordinals)?;

   Ok(PostingArrays::new(ordinals, bytes.slice(impacts_start..)))
}

/// Decode a whole posting list of either kind.
///
/// `bytes` is exactly the list's bytes; `is_blocked` is the dictionary entry's flag.
pub fn decode_posting_arrays(bytes: &Bytes, is_blocked: bool) -> Result<PostingArrays> {
   if !is_blocked {
      return decode_unblocked_arrays(bytes);
   }

   let head = parse_blocked_list_head(bytes)?;
   let posting_count = head.posting_count as usize;
   let mut ordinals: Vec<u32> = Vec::with_capacity(posting_count.min(bytes.len()));
   let mut impacts: Vec<u8> = Vec::with_capacity(posting_count.min(bytes.len()));

   for index in 0..head.skips.len() {
      let range = get_block_range(&head, index, bytes.len());
      let end = range.offset.checked_add(range.length).filter(|end| *end <= bytes.len() && range.offset <= *end);
      let end = end.ok_or_else(|| corrupt("posting block passes end of list"))?;
      let block = &bytes[range.offset..end];
      let impacts_start = decode_block_into(&head, index, block, &mut ordinals)?;

      impacts.extend_from_slice(&block[impacts_start..]);
   }

   // Blocks fill arrays sized by the list's posting count: more postings than that
   // fail, and fewer leave zeros.
   if ordinals.len() > posting_count {
      return Err(corrupt("posting blocks hold more postings than the list's count"));
   }
   ordinals.resize(posting_count, 0);
   impacts.resize(posting_count, 0);

   Ok(PostingArrays::new(ordinals, Bytes::from(impacts)))
}

/// Get one block's postings out of a whole decoded blocked list, as a view that shares
/// the list's buffers. Every block but the last holds exactly `POSTINGS_PER_BLOCK`
/// postings.
pub fn slice_block(list: &PostingArrays, block_index: usize) -> PostingArrays {
   let length = list.len();
   let start = (block_index * POSTINGS_PER_BLOCK).min(length);
   let end = (start + POSTINGS_PER_BLOCK).min(length);

   PostingArrays {
      ordinals: Arc::clone(&list.ordinals),
      start: list.start + start,
      end: list.start + end,
      impacts: list.impacts.slice(start..end),
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn write_varint(out: &mut Vec<u8>, mut value: u32) {
      while value >= 0x80 {
         out.push((value as u8 & 0x7f) | 0x80);
         value >>= 7;
      }
      out.push(value as u8);
   }

   fn write_run(out: &mut Vec<u8>, postings: &[(u32, u8)], previous: u32) {
      let mut previous = previous;

      for (ordinal, _) in postings {
         write_varint(out, ordinal - previous);
         previous = *ordinal;
      }
      for (_, impact) in postings {
         out.push(*impact);
      }
   }

   /// Mirrors `encodePostingList`.
   fn encode(postings: &[(u32, u8)]) -> (Vec<u8>, bool) {
      if postings.len() <= POSTINGS_PER_BLOCK {
         let mut out = Vec::new();

         write_varint(&mut out, postings.len() as u32);
         write_run(&mut out, postings, 0);
         return (out, false);
      }

      let blocks: Vec<&[(u32, u8)]> = postings.chunks(POSTINGS_PER_BLOCK).collect();
      let mut body = Vec::new();
      let mut out = Vec::new();
      let mut previous = 0;

      out.extend_from_slice(&(postings.len() as u32).to_le_bytes());
      out.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
      for (index, block) in blocks.iter().enumerate() {
         let offset = body.len() as u32;

         write_run(&mut body, block, previous);
         previous = block[block.len() - 1].0;
         out.extend_from_slice(&previous.to_le_bytes());
         out.extend_from_slice(&offset.to_le_bytes());
         out.extend_from_slice(&(index as u32 * 10).to_le_bytes());
         out.push(block.iter().map(|p| p.1).max().unwrap());
         out.push(block.len() as u8);
         out.extend_from_slice(&0u16.to_le_bytes());
      }
      out.extend_from_slice(&body);
      (out, true)
   }

   fn postings(count: usize) -> Vec<(u32, u8)> {
      let mut ordinal = 0u32;

      (0..count)
         .map(|i| {
            // Mix one-byte and multi-byte deltas so both decode paths run.
            ordinal += match i % 13 {
               0 => 300,
               5 => 70_000,
               9 => 3_000_000,
               _ => (i % 5) as u32 + 1,
            };
            (ordinal, (i % 255) as u8 + 1)
         })
         .collect()
   }

   fn assert_arrays(arrays: &PostingArrays, expected: &[(u32, u8)]) {
      let ordinals: Vec<u32> = expected.iter().map(|p| p.0).collect();
      let impacts: Vec<u8> = expected.iter().map(|p| p.1).collect();

      assert_eq!(arrays.ordinals(), &ordinals[..]);
      assert_eq!(arrays.impacts(), &impacts[..]);
      assert_eq!(arrays.byte_length(), expected.len() * 5);
   }

   #[test]
   fn decodes_unblocked_lists() {
      for count in [1, 2, 7, 8, 9, 64, 128] {
         let expected = postings(count);
         let (bytes, is_blocked) = encode(&expected);

         assert!(!is_blocked);
         assert_arrays(&decode_posting_arrays(&Bytes::from(bytes), false).unwrap(), &expected);
      }
   }

   #[test]
   fn decodes_blocked_lists_whole_and_by_block() {
      for count in [129, 256, 300, 1000] {
         let expected = postings(count);
         let (bytes, is_blocked) = encode(&expected);
         let bytes = Bytes::from(bytes);

         assert!(is_blocked);

         let whole = decode_posting_arrays(&bytes, true).unwrap();
         let head = parse_blocked_list_head(&bytes).unwrap();

         assert_arrays(&whole, &expected);
         assert_eq!(head.posting_count as usize, count);
         assert_eq!(head.head_length, 8 + 16 * head.skips.len());
         assert_eq!(head.skips[1].position_group_offset, 10);

         for (index, chunk) in expected.chunks(POSTINGS_PER_BLOCK).enumerate() {
            let range = get_block_range(&head, index, bytes.len());
            let block = bytes.slice(range.offset..range.offset + range.length);

            assert_arrays(&decode_block_arrays(&head, index, &block).unwrap(), chunk);
            assert_arrays(&slice_block(&whole, index), chunk);
            assert_eq!(head.skips[index].count as usize, chunk.len());
            assert_eq!(head.skips[index].max_impact, chunk.iter().map(|p| p.1).max().unwrap());
         }
         assert!(slice_block(&whole, 100).is_empty());
      }
   }

   fn to_postings(pairs: &[(u32, u8)]) -> Vec<Posting> {
      pairs.iter().map(|&(ordinal, impact)| Posting { ordinal, impact }).collect()
   }

   #[test]
   fn encodes_what_it_decodes() {
      for count in [1, 9, 128, 129, 256, 300, 1000] {
         let expected = postings(count);
         let (reference, is_blocked) = encode(&expected);
         let block_count = count.div_ceil(POSTINGS_PER_BLOCK);
         let offsets: Vec<u32> = (0..block_count as u32).map(|index| index * 10).collect();
         let encoded = encode_posting_list(&to_postings(&expected), Some(&offsets)).unwrap();

         assert_eq!(encoded.bytes, reference);
         assert_eq!(encoded.is_blocked, is_blocked);
         assert_eq!(encoded.max_impact, expected.iter().map(|p| p.1).max().unwrap());
         assert_eq!(encoded.head_length as usize, if is_blocked { 8 + 16 * block_count } else { 0 });
         assert_arrays(&decode_posting_arrays(&Bytes::from(encoded.bytes), is_blocked).unwrap(), &expected);
      }

      let unpositioned = encode_posting_list(&to_postings(&postings(200)), None).unwrap();

      assert!(parse_blocked_list_head(&unpositioned.bytes).unwrap().skips.iter().all(|s| s.position_group_offset == NO_POSITION_GROUP));
   }

   #[test]
   fn rejects_invalid_postings() {
      assert!(encode_posting_list(&[], None).is_err());
      assert!(encode_posting_list(&to_postings(&[(1, 1), (1, 1)]), None).is_err());
      assert!(encode_posting_list(&to_postings(&[(2, 1), (1, 1)]), None).is_err());
      assert!(encode_posting_list(&to_postings(&[(1, 0)]), None).is_err());
      assert!(encode_posting_list(&to_postings(&postings(200)), Some(&[0])).is_err());
   }

   #[test]
   fn decodes_the_largest_ordinal() {
      let expected = vec![(0xffff_fffe, 1), (0xffff_ffff, 255)];
      let (bytes, _) = encode(&expected);

      assert_arrays(&decode_unblocked_arrays(&Bytes::from(bytes)).unwrap(), &expected);
   }

   #[test]
   fn rejects_corrupt_lists() {
      let (bytes, _) = encode(&postings(10));
      let mut long = bytes.clone();

      long.push(1);
      assert!(decode_unblocked_arrays(&Bytes::from(long)).is_err());
      assert!(decode_unblocked_arrays(&Bytes::copy_from_slice(&bytes[..bytes.len() - 1])).is_err());

      let mut six_byte = vec![1u8, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01, 1];

      assert!(decode_unblocked_arrays(&Bytes::from(six_byte.clone())).is_err());
      six_byte.truncate(3);
      assert!(decode_unblocked_arrays(&Bytes::from(six_byte)).is_err());

      let (blocked, _) = encode(&postings(300));
      let mut wrong_count = blocked.clone();

      wrong_count[4] = 9;
      assert!(parse_blocked_list_head(&wrong_count).is_err());

      let head = parse_blocked_list_head(&blocked).unwrap();
      let range = get_block_range(&head, 0, blocked.len());
      let short = Bytes::copy_from_slice(&blocked[range.offset..range.offset + range.length - 1]);

      assert!(decode_block_arrays(&head, 0, &short).is_err());

      let mut wrong_last = head.clone();

      wrong_last.skips[0].last_ordinal += 1;
      let block = Bytes::copy_from_slice(&blocked[range.offset..range.offset + range.length]);

      assert!(decode_block_arrays(&wrong_last, 0, &block).is_err());
   }
}
