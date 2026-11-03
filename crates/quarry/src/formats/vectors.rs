//! Vector field objects (docs/formats/vectors.md): sign signatures, int8 rescore rows,
//! the row map, and the IVF partition directory, with the deterministic Hamming-space
//! k-means that builds the partitions.

use md5::{Digest, Md5};

use crate::errors::{QuarryError, Result};
use crate::formats::byte_writer::ByteWriter;
use crate::formats::header::{read_header, write_header, Magic, HEADER_SIZE};

pub const NO_CHILD: u32 = 0xffff_ffff;

const INT8_MAX: i32 = 127;
const MIN_PARTITIONS: usize = 64;

/// Check a vector field's dimension count: a positive multiple of 32, because Hamming
/// distance is computed over 32-bit words.
pub fn assert_valid_dims(dims: usize) -> Result<()> {
   if dims == 0 || dims % 32 != 0 {
      return Err(QuarryError::InvalidRequest(format!("vector dimensions must be a positive multiple of 32: {}", dims)));
   }

   Ok(())
}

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

pub fn encode_signature_matrix(signatures: &[u8], rows: u32) -> Vec<u8> {
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + signatures.len());

   write_header(&mut writer, Magic::BinarySignatures, rows, 0);
   writer.write_bytes(signatures);
   writer.into_bytes()
}

pub fn encode_rescore_matrix(quantized: &[i8], rows: u32) -> Vec<u8> {
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + quantized.len());

   write_header(&mut writer, Magic::RescoreVectors, rows, 0);

   for value in quantized {
      writer.write_i8(*value);
   }

   writer.into_bytes()
}

pub fn encode_row_map(owners: &[RowOwner]) -> Vec<u8> {
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + (8 * owners.len()));

   write_header(&mut writer, Magic::VectorRowMap, owners.len() as u32, 0);

   for owner in owners {
      writer.write_u32(owner.document_ordinal);
      writer.write_u32(owner.child_index);
   }

   writer.into_bytes()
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

pub fn encode_partition_directory(directory: &PartitionDirectory) -> Vec<u8> {
   let partition_count = directory.offsets.len() - 1;
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + (4 * directory.offsets.len()) + directory.centroids.len());

   write_header(&mut writer, Magic::PartitionDirectory, partition_count as u32, 0);

   for offset in &directory.offsets {
      writer.write_u32(*offset);
   }

   writer.write_bytes(&directory.centroids);
   writer.into_bytes()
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

/// Deterministic random numbers for partition builds: SplitMix64 seeded with the first
/// eight bytes, big-endian, of the MD5 digest of the segment identifier, so the same
/// inputs and segment produce byte-identical files in every implementation.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
   state: u64,
}

impl SplitMix64 {
   pub fn new(seed: u64) -> SplitMix64 {
      SplitMix64 { state: seed }
   }

   pub fn for_segment(segment_id: &str) -> SplitMix64 {
      let digest = Md5::digest(segment_id.as_bytes());
      let mut first = [0u8; 8];

      first.copy_from_slice(&digest[..8]);
      SplitMix64::new(u64::from_be_bytes(first))
   }

   pub fn next_u64(&mut self) -> u64 {
      self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);

      let mut z = self.state;

      z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
      z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
      z ^ (z >> 31)
   }

   /// A uniform-ish integer from 0 to bound - 1 (the next output mod bound).
   pub fn next_below(&mut self, bound: usize) -> usize {
      (self.next_u64() % bound as u64) as usize
   }
}

/// A vector field's partitioning settings, as the schema gives them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartitioningOptions {
   pub min_rows: usize,
   pub max_partitions: usize,
   pub kmeans_passes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionResult {
   /// The input row index stored at each output row, in partition order.
   pub order: Vec<u32>,
   pub directory: Option<PartitionDirectory>,
}

/// Get the partition count for a field: 0 below `min_rows`, else
/// min(rows, max_partitions, max(64, round(sqrt(rows)))).
pub fn get_partition_count(rows: usize, options: &PartitioningOptions) -> usize {
   if rows < options.min_rows {
      return 0;
   }

   // The square root of an integer is never exactly a half, so rounding half up and half
   // away from zero agree here.
   let root = (rows as f64).sqrt().round() as usize;

   rows.min(options.max_partitions).min(MIN_PARTITIONS.max(root))
}

struct KMeansInput<'a> {
   signatures: &'a [u8],
   rows: usize,

   /// Signature width in bytes.
   width: usize,

   /// Partition count.
   count: usize,
}

fn assign_rows(input: &KMeansInput<'_>, centroids: &[u8], assignment: &mut [u32]) {
   let width = input.width;

   for (row, slot) in assignment.iter_mut().enumerate() {
      let signature = &input.signatures[row * width..(row + 1) * width];
      let mut best = 0usize;
      let mut best_distance = u32::MAX;

      // A strict comparison keeps the lowest partition on a tie.
      for (p, centroid) in centroids.chunks_exact(width).take(input.count).enumerate() {
         let distance = hamming(signature, centroid);

         if distance < best_distance {
            best = p;
            best_distance = distance;
         }
      }

      *slot = best as u32;
   }
}

fn recompute_centroids(input: &KMeansInput<'_>, assignment: &[u32], random: &mut SplitMix64) -> Vec<u8> {
   let KMeansInput { signatures, rows, width, count } = *input;
   let bits = width * 8;
   let mut bit_counts = vec![0u32; count * bits];
   let mut members = vec![0u32; count];
   let mut centroids = vec![0u8; count * width];

   for (row, p) in assignment.iter().enumerate().take(rows) {
      let p = *p as usize;
      let counts = &mut bit_counts[p * bits..(p + 1) * bits];

      members[p] += 1;

      for (byte_index, byte) in signatures[row * width..(row + 1) * width].iter().enumerate() {
         let mut remaining = *byte;

         while remaining != 0 {
            let bit = remaining.trailing_zeros() as usize;

            counts[(byte_index * 8) + bit] += 1;
            remaining &= remaining - 1;
         }
      }
   }

   for p in 0..count {
      if members[p] == 0 {
         let source = random.next_below(rows);

         centroids[p * width..(p + 1) * width].copy_from_slice(&signatures[source * width..(source + 1) * width]);
         continue;
      }

      for bit in 0..bits {
         if 2 * u64::from(bit_counts[(p * bits) + bit]) >= u64::from(members[p]) {
            centroids[(p * width) + (bit >> 3)] |= 1 << (bit & 7);
         }
      }
   }

   centroids
}

/// Partition a field's rows with Hamming-space k-means (docs/formats/vectors.md): seed
/// centroids from evenly spaced rows, assign each row to its nearest centroid (ties to the
/// lowest partition), recompute centroids by majority vote between passes, then order
/// rows stably by partition. `segment_id` seeds the generator that reseeds empty
/// partitions; the directory is `None` when the field is unpartitioned.
pub fn build_partitions(signatures: &[u8], rows: usize, dims: usize, options: &PartitioningOptions, segment_id: &str) -> PartitionResult {
   let count = get_partition_count(rows, options);
   let width = dims / 8;

   if count == 0 {
      return PartitionResult { order: (0..rows as u32).collect(), directory: None };
   }

   let mut random = SplitMix64::for_segment(segment_id);
   let input = KMeansInput { signatures, rows, width, count };
   let mut centroids = vec![0u8; count * width];
   let mut assignment = vec![0u32; rows];

   for p in 0..count {
      let source = (p * rows) / count;

      centroids[p * width..(p + 1) * width].copy_from_slice(&signatures[source * width..(source + 1) * width]);
   }

   for pass in 0..options.kmeans_passes {
      assign_rows(&input, &centroids, &mut assignment);

      if pass + 1 < options.kmeans_passes {
         centroids = recompute_centroids(&input, &assignment, &mut random);
      }
   }

   let mut offsets = vec![0u32; count + 1];
   let mut order = vec![0u32; rows];

   for p in &assignment {
      offsets[*p as usize + 1] += 1;
   }

   for p in 0..count {
      offsets[p + 1] += offsets[p];
   }

   let mut cursor = offsets[..count].to_vec();

   for (row, p) in assignment.iter().enumerate() {
      let slot = &mut cursor[*p as usize];

      order[*slot as usize] = row as u32;
      *slot += 1;
   }

   PartitionResult { order, directory: Some(PartitionDirectory { offsets, centroids }) }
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

   #[test]
   fn split_mix_matches_the_reference_sequence() {
      assert_eq!(SplitMix64::new(0).next_u64(), 0xe220_a839_7b1d_cdaf);

      let mut random = SplitMix64::for_segment("segment-a");

      assert_eq!(random.next_u64(), 0xaf75_54b7_d401_974a);
      assert_eq!(random.next_u64(), 0xde9e_7a89_67f6_76dd);
      assert_eq!(random.next_below(1000), 688);
   }

   #[test]
   fn partition_count_is_bounded_by_rows_and_maximum() {
      let options = PartitioningOptions { min_rows: 0, max_partitions: 768, kmeans_passes: 2 };

      assert_eq!(get_partition_count(10_000, &options), 100);
      assert_eq!(get_partition_count(1_000_000, &options), 768);
      assert_eq!(get_partition_count(30, &options), 30);
      assert_eq!(get_partition_count(30, &PartitioningOptions { min_rows: 31, ..options }), 0);
   }

   #[test]
   fn builds_partitions_with_reseeding() {
      let signatures = [0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 0x0f, 0, 0, 0, 0xff, 0xff, 0, 0x01];
      let options = PartitioningOptions { min_rows: 0, max_partitions: 4, kmeans_passes: 3 };
      let result = build_partitions(&signatures, 6, 32, &options, "segment-a");
      let directory = result.directory.unwrap();

      assert_eq!(result.order, vec![0, 1, 5, 4, 2, 3]);
      assert_eq!(directory.offsets, vec![0, 3, 4, 6, 6]);
      assert_eq!(hex::encode(&directory.centroids), "ffff00000f0000000000ffffffff0000");
      assert_eq!(parse_partition_directory(&encode_partition_directory(&directory), 32).unwrap(), directory);

      let unpartitioned = build_partitions(&signatures, 6, 32, &PartitioningOptions { min_rows: 7, ..options }, "segment-a");

      assert_eq!(unpartitioned, PartitionResult { order: vec![0, 1, 2, 3, 4, 5], directory: None });
   }

   #[test]
   fn encodes_matrices_and_row_maps() {
      let owners = [RowOwner { document_ordinal: 4, child_index: NO_CHILD }, RowOwner { document_ordinal: 5, child_index: 2 }];
      let signatures = encode_signature_matrix(&[1, 2, 3, 4], 1);
      let rescore = encode_rescore_matrix(&[-1, 127], 1);

      assert_eq!(parse_row_map(&encode_row_map(&owners)).unwrap(), owners.to_vec());
      assert_eq!(&signatures[..4], b"BSVB");
      assert_eq!(&signatures[8..12], &1u32.to_le_bytes());
      assert_eq!(&signatures[16..], &[1, 2, 3, 4]);
      assert_eq!(&rescore[..4], b"BSVQ");
      assert_eq!(&rescore[16..], &[0xff, 127]);
      assert!(assert_valid_dims(64).is_ok());
      assert!(assert_valid_dims(0).is_err());
      assert!(assert_valid_dims(48).is_err());
   }
}
