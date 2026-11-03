//! Vector field objects (docs/formats/vectors.md): sign signatures, int8 rescore rows,
//! the row map, and the IVF partition directory.

use crate::errors::{QuarryError, Result};
use crate::formats::header::{read_header, Magic, HEADER_SIZE};

pub const NO_CHILD: u32 = 0xffff_ffff;

const INT8_MAX: i32 = 127;

/// Get a vector's 1-bit signature: bit i is bit (i & 7) of byte (i >> 3), set when
/// component i is zero or more.
pub fn get_signature(vector: &[f32]) -> Vec<u8> {
   let mut signature = vec![0u8; vector.len() / 8];

   for (i, value) in vector.iter().enumerate() {
      if *value >= 0.0 {
         signature[i >> 3] |= 1 << (i & 7);
      }
   }

   signature
}

/// Quantize the leading components of a vector to int8, normalized over those components
/// only: clamp(round(127 x v_i / ||v_0..v_{n-1}||), -127, 127), rounding half away from
/// zero. An all-zero prefix quantizes to all zeros.
///
/// Every step is in f64, so every builder and query agrees byte for byte.
pub fn quantize_int8(vector: &[f32], i8_dims: usize) -> Vec<i8> {
   let mut result = vec![0i8; i8_dims];
   let mut sum_of_squares = 0f64;

   for value in &vector[..i8_dims] {
      let v = *value as f64;

      sum_of_squares += v * v;
   }

   if sum_of_squares == 0.0 {
      return result;
   }

   let norm = sum_of_squares.sqrt();

   for (slot, value) in result.iter_mut().zip(&vector[..i8_dims]) {
      // f64::round rounds half away from zero, which is exactly
      // Math.sign(x) * Math.round(Math.abs(x)).
      let scaled = ((INT8_MAX as f64 * *value as f64) / norm).round();

      *slot = scaled.clamp(-(INT8_MAX as f64), INT8_MAX as f64) as i8;
   }

   result
}

/// Get the Hamming distance between two signatures of `length` bytes (a multiple of 4).
pub fn get_hamming_distance(a: &[u8], a_offset: usize, b: &[u8], b_offset: usize, length: usize) -> u32 {
   hamming(&a[a_offset..a_offset + length], &b[b_offset..b_offset + length])
}

/// The Hamming distance between two equal-length byte strings whose length is a multiple
/// of 4. The format defines it over 32-bit little-endian words, but the count of
/// differing bits is the same over any word size, so this compares eight bytes at a time.
#[inline]
pub fn hamming(a: &[u8], b: &[u8]) -> u32 {
   let mut distance = 0u32;
   let a_wide = a.chunks_exact(8);
   let b_wide = b.chunks_exact(8);
   let (a_rest, b_rest) = (a_wide.remainder(), b_wide.remainder());

   for (x, y) in a_wide.zip(b_wide) {
      let x = u64::from_le_bytes(x.try_into().unwrap());
      let y = u64::from_le_bytes(y.try_into().unwrap());

      distance += (x ^ y).count_ones();
   }

   for (x, y) in a_rest.chunks_exact(4).zip(b_rest.chunks_exact(4)) {
      let x = u32::from_le_bytes(x.try_into().unwrap());
      let y = u32::from_le_bytes(y.try_into().unwrap());

      distance += (x ^ y).count_ones();
   }

   distance
}

/// Get the similarity of two int8 vectors: the dot product divided by 127 squared. The
/// sum is an exact integer, so only the division is floating point.
#[inline]
pub fn get_int8_similarity(rows: &[u8], row_offset: usize, query: &[i8]) -> f64 {
   let stored = &rows[row_offset..row_offset + query.len()];
   let mut sum = 0i32;

   for (s, q) in stored.iter().zip(query) {
      sum += (*s as i8 as i32) * (*q as i32);
   }

   sum as f64 / (INT8_MAX * INT8_MAX) as f64
}

/// A vector row's owner: the segment-local document ordinal and the child index within
/// that document, or `NO_CHILD` when the vector belongs to the document itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowOwner {
   pub document_ordinal: u32,
   pub child_index: u32,
}

#[inline]
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
   u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

pub fn parse_row_map(bytes: &[u8]) -> Result<Vec<RowOwner>> {
   let header = read_header(bytes, Magic::VectorRowMap)?;
   let count = header.record_count as usize;

   if bytes.len() < HEADER_SIZE + (8 * count) {
      return Err(QuarryError::CorruptData("row map is truncated".to_string()));
   }

   Ok((0..count)
      .map(|i| {
         let at = HEADER_SIZE + (8 * i);

         RowOwner { document_ordinal: u32_at(bytes, at), child_index: u32_at(bytes, at + 4) }
      })
      .collect())
}

/// IVF partitions: `offsets[p]` is the first row of partition p, `offsets[P]` the row
/// count, and `centroids` holds P signatures of dims / 8 bytes each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionDirectory {
   pub offsets: Vec<u32>,
   pub centroids: Vec<u8>,
}

pub fn parse_partition_directory(bytes: &[u8], dims: usize) -> Result<PartitionDirectory> {
   let header = read_header(bytes, Magic::PartitionDirectory)?;
   let count = header.record_count as usize;
   let centroids_at = HEADER_SIZE + (4 * (count + 1));
   let end = centroids_at + (count * (dims / 8));

   if bytes.len() < end {
      return Err(QuarryError::CorruptData("partition directory is truncated".to_string()));
   }

   if bytes.len() != end {
      return Err(QuarryError::CorruptData("partition directory has trailing bytes".to_string()));
   }

   let offsets = (0..=count).map(|i| u32_at(bytes, HEADER_SIZE + (4 * i))).collect();

   Ok(PartitionDirectory { offsets, centroids: bytes[centroids_at..end].to_vec() })
}

#[cfg(test)]
mod tests {
   use super::*;

   fn header(magic: &[u8; 4], records: u32) -> Vec<u8> {
      let mut bytes = magic.to_vec();

      bytes.extend_from_slice(&1u16.to_le_bytes());
      bytes.extend_from_slice(&0u16.to_le_bytes());
      bytes.extend_from_slice(&records.to_le_bytes());
      bytes.extend_from_slice(&0u32.to_le_bytes());
      bytes
   }

   #[test]
   fn signature_sets_bits_for_non_negative_components() {
      let mut vector = vec![-1f32; 32];

      vector[0] = 0.0;
      vector[9] = 2.0;
      vector[31] = -0.0;
      assert_eq!(get_signature(&vector), vec![0b0000_0001, 0b0000_0010, 0, 0b1000_0000]);
   }

   #[test]
   fn quantize_rounds_half_away_from_zero_and_handles_zero() {
      // 127 * 1 / 2 = 63.5 rounds to 64, and -63.5 to -64.
      let vector = [1f32, -1.0, 1.0, -1.0];

      assert_eq!(quantize_int8(&vector, 4), vec![64, -64, 64, -64]);
      assert_eq!(quantize_int8(&[0f32, 0.0, 5.0], 2), vec![0, 0]);
      assert_eq!(quantize_int8(&[3f32, 0.0], 1), vec![127]);
   }

   #[test]
   fn hamming_and_similarity() {
      let a = [0xffu8, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0x80];
      let b = [0u8; 12];

      assert_eq!(get_hamming_distance(&a, 0, &b, 0, 12), 10);
      assert_eq!(get_hamming_distance(&a, 4, &b, 0, 8), 2);

      let rows = [0u8, 127, 0x81];

      assert_eq!(get_int8_similarity(&rows, 1, &[127, 127]), 0.0);
      assert_eq!(get_int8_similarity(&rows, 1, &[1, 0]), 127.0 / 16129.0);
   }

   #[test]
   fn parses_row_map_and_partition_directory() {
      let mut map = header(b"BSVM", 2);

      for value in [7u32, NO_CHILD, 9, 3] {
         map.extend_from_slice(&value.to_le_bytes());
      }

      assert_eq!(
         parse_row_map(&map).unwrap(),
         vec![RowOwner { document_ordinal: 7, child_index: NO_CHILD }, RowOwner { document_ordinal: 9, child_index: 3 },]
      );

      let mut dir = header(b"BSVP", 2);

      for value in [0u32, 3, 5] {
         dir.extend_from_slice(&value.to_le_bytes());
      }

      dir.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
      assert_eq!(
         parse_partition_directory(&dir, 32).unwrap(),
         PartitionDirectory { offsets: vec![0, 3, 5], centroids: vec![1, 2, 3, 4, 5, 6, 7, 8] }
      );

      dir.push(0);
      assert!(parse_partition_directory(&dir, 32).is_err());
   }
}
