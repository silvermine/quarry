//! Vector field objects (docs/formats/vectors.md): sign signatures, int8 rescore rows,
//! the row map, and the IVF partition directory, with the deterministic sign-space k-means
//! that builds the partitions.

use md5::{Digest, Md5};

use crate::errors::{QuarryError, Result};
use crate::formats::byte_writer::ByteWriter;
use crate::formats::header::{read_header, read_header_versions, write_header, write_header_version, Magic, HEADER_SIZE};

pub const NO_CHUNK: u32 = 0xffff_ffff;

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

/// How many bits a weighted query keeps of each component.
pub const QUERY_BITS: usize = 4;

/// Quantize a query to `QUERY_BITS` unsigned bits a component, on an even grid from minus
/// its largest magnitude to plus that magnitude, and transpose it: plane k holds bit k of
/// every component, with the bit order of a signature.
pub fn get_query_planes(vector: &[f32]) -> [Vec<u8>; QUERY_BITS] {
   let half = ((1 << QUERY_BITS) - 1) as f64 / 2.0;
   let largest = vector.iter().fold(0f64, |largest, value| largest.max((*value as f64).abs()));
   let mut planes = std::array::from_fn(|_| vec![0u8; vector.len() / 8]);

   if largest == 0.0 {
      return planes;
   }

   for (i, value) in vector.iter().enumerate() {
      let level = (half * ((*value as f64 / largest) + 1.0)).round() as usize;

      for (k, plane) in planes.iter_mut().enumerate() {
         plane[i >> 3] |= (((level >> k) & 1) as u8) << (i & 7);
      }
   }

   planes
}

/// The distance of a signature from a query's planes: the Hamming distance to plane k,
/// times 2^k, summed. With the query as odd integers of `QUERY_BITS` bits and the signature
/// as components of 1 and -1, their dot product is (2^QUERY_BITS - 1) x dims less twice this
/// distance, so the lowest distance is exactly the highest dot product.
#[inline]
pub fn get_weighted_hamming(signature: &[u8], planes: &[Vec<u8>; QUERY_BITS]) -> u32 {
   #[cfg(target_arch = "aarch64")]
   if is_neon_width(signature.len()) && planes.iter().all(|plane| plane.len() == signature.len()) {
      // SAFETY: NEON is part of aarch64, and the check above gives the lengths that the
      // function needs.
      return unsafe { get_weighted_hamming_neon(signature, planes) };
   }

   get_weighted_hamming_portable(signature, planes)
}

fn get_weighted_hamming_portable(signature: &[u8], planes: &[Vec<u8>; QUERY_BITS]) -> u32 {
   planes.iter().enumerate().map(|(k, plane)| hamming(signature, plane) << k).sum()
}

/// Whole blocks of 16 bytes, few enough that the 16-bit sums of the blocks cannot overflow.
#[cfg(target_arch = "aarch64")]
fn is_neon_width(bytes: usize) -> bool {
   bytes % 16 == 0 && bytes < 65536
}

/// As `get_weighted_hamming_portable`, but it loads each block of the row once for all of
/// the planes, and the bit counts stay in vector registers until the end.
///
/// # Safety
///
/// The signature and each plane must have one length, which `is_neon_width` accepts.
#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn get_weighted_hamming_neon(signature: &[u8], planes: &[Vec<u8>; QUERY_BITS]) -> u32 {
   use std::arch::aarch64::{vaddlvq_u16, vcntq_u8, vdupq_n_u16, veorq_u8, vld1q_u8, vpadalq_u8};

   // SAFETY: each load is of 16 bytes at a multiple of 16 below the length of its slice.
   unsafe {
      let mut sums = [vdupq_n_u16(0); QUERY_BITS];

      for at in (0..signature.len()).step_by(16) {
         let row = vld1q_u8(signature.as_ptr().add(at));

         for (sum, plane) in sums.iter_mut().zip(planes) {
            *sum = vpadalq_u8(*sum, vcntq_u8(veorq_u8(row, vld1q_u8(plane.as_ptr().add(at)))));
         }
      }

      sums.iter().enumerate().map(|(k, sum)| vaddlvq_u16(*sum) << k).sum()
   }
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

/// A vector row's owner: the segment-local document ordinal and the chunk index within
/// that document, or `NO_CHUNK` when the vector belongs to the document itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowOwner {
   pub document_ordinal: u32,
   pub chunk_index: u32,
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
      writer.write_u32(owner.chunk_index);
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

         RowOwner { document_ordinal: u32_at(bytes, at), chunk_index: u32_at(bytes, at + 4) }
      })
      .collect())
}

/// A chunk with no row in a chunk rows file.
pub const NO_ROW: u32 = 0xffff_ffff;

/// Map each chunk of a segment, by its chunk ordinal, to its vector row, or `NO_ROW`, from
/// the row map of a chunk-unit field. `first_chunks` holds each document's first chunk
/// ordinal, then the segment's chunk count.
pub fn build_chunk_rows(owners: &[RowOwner], first_chunks: &[u32]) -> Vec<u32> {
   let mut rows = vec![NO_ROW; first_chunks.last().copied().unwrap_or(0) as usize];

   for (row, owner) in owners.iter().enumerate() {
      rows[(first_chunks[owner.document_ordinal as usize] + owner.chunk_index) as usize] = row as u32;
   }

   rows
}

pub fn encode_chunk_rows(rows: &[u32]) -> Vec<u8> {
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + (4 * rows.len()));

   write_header(&mut writer, Magic::ChunkRows, rows.len() as u32, 0);

   for row in rows {
      writer.write_u32(*row);
   }

   writer.into_bytes()
}

pub fn parse_chunk_rows(bytes: &[u8]) -> Result<Vec<u32>> {
   let header = read_header(bytes, Magic::ChunkRows)?;
   let count = header.record_count as usize;

   if bytes.len() < HEADER_SIZE + (4 * count) {
      return Err(QuarryError::CorruptData("chunk rows are truncated".to_string()));
   }

   Ok((0..count).map(|index| u32_at(bytes, HEADER_SIZE + (4 * index))).collect())
}

/// The partition directory format version with P signature centroids, which builds before
/// int8 centroids wrote and readers still read.
pub const SIGNATURE_CENTROIDS_VERSION: u16 = 1;

/// The partition directory format version with P int8 centroids of dims components.
pub const INT8_CENTROIDS_VERSION: u16 = 2;

/// A partition directory's centroids, which also decide how a query ranks partitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Centroids {
   /// P signatures of dims / 8 bytes each, ranked by Hamming distance. Builders no
   /// longer write them; segments built before int8 centroids still hold them.
   Signatures(Vec<u8>),

   /// P int8 vectors of dims components each, ranked by dot product with the int8 query.
   Int8(Vec<i8>),
}

/// IVF partitions: `offsets[p]` is the first row of partition p, and `offsets[P]` the row
/// count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionDirectory {
   pub offsets: Vec<u32>,
   pub centroids: Centroids,
}

pub fn encode_partition_directory(directory: &PartitionDirectory) -> Vec<u8> {
   let partition_count = directory.offsets.len() - 1;
   let (version, centroid_bytes): (u16, Vec<u8>) = match &directory.centroids {
      Centroids::Signatures(signatures) => (SIGNATURE_CENTROIDS_VERSION, signatures.clone()),
      Centroids::Int8(vectors) => (INT8_CENTROIDS_VERSION, vectors.iter().map(|value| *value as u8).collect()),
   };
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + (4 * directory.offsets.len()) + centroid_bytes.len());

   write_header_version(&mut writer, Magic::PartitionDirectory, version, partition_count as u32, 0);

   for offset in &directory.offsets {
      writer.write_u32(*offset);
   }

   writer.write_bytes(&centroid_bytes);
   writer.into_bytes()
}

pub fn parse_partition_directory(bytes: &[u8], dims: usize) -> Result<PartitionDirectory> {
   let header = read_header_versions(bytes, Magic::PartitionDirectory, &[SIGNATURE_CENTROIDS_VERSION, INT8_CENTROIDS_VERSION])?;
   let count = header.record_count as usize;
   let centroids_at = HEADER_SIZE + (4 * (count + 1));
   let is_int8 = header.version == INT8_CENTROIDS_VERSION;
   let centroid_width = if is_int8 { dims } else { dims / 8 };
   let end = centroids_at + (count * centroid_width);

   if bytes.len() < end {
      return Err(QuarryError::CorruptData("partition directory is truncated".to_string()));
   }

   if bytes.len() != end {
      return Err(QuarryError::CorruptData("partition directory has trailing bytes".to_string()));
   }

   let offsets = (0..=count).map(|i| u32_at(bytes, HEADER_SIZE + (4 * i))).collect();
   let stored = &bytes[centroids_at..end];
   let centroids =
      if is_int8 { Centroids::Int8(stored.iter().map(|byte| *byte as i8).collect()) } else { Centroids::Signatures(stored.to_vec()) };

   Ok(PartitionDirectory { offsets, centroids })
}

/// Deterministic random numbers for partition builds: SplitMix64 seeded with the first
/// eight bytes, big-endian, of the MD5 digest of the field's signatures in input order, so
/// the same rows produce byte-identical files in every build and implementation.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
   state: u64,
}

impl SplitMix64 {
   pub fn new(seed: u64) -> SplitMix64 {
      SplitMix64 { state: seed }
   }

   pub fn for_signatures(signatures: &[u8]) -> SplitMix64 {
      let digest = Md5::digest(signatures);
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
   dims: usize,

   /// Partition count.
   count: usize,
}

/// Expand a signature into its sign vector: 1 where the bit is set, -1 where it is not.
fn expand_signature(signature: &[u8], signs: &mut [i8]) {
   for (i, sign) in signs.iter_mut().enumerate() {
      *sign = if signature[i >> 3] & (1 << (i & 7)) != 0 { 1 } else { -1 };
   }
}

/// Get the int8 centroid that one row seeds: its sign vector, quantized as a row is.
fn get_seed_centroid(signature: &[u8], dims: usize) -> Vec<i8> {
   let mut signs = vec![0i8; dims];

   expand_signature(signature, &mut signs);
   quantize_int8(&signs.iter().map(|sign| f32::from(*sign)).collect::<Vec<f32>>(), dims)
}

/// Get the exact integer dot product of two int8 vectors of equal length.
#[inline]
pub fn get_int8_dot(a: &[i8], b: &[i8]) -> i32 {
   // Independent lanes let the compiler vectorize the sum; integer addition is exact in
   // any order.
   let mut lanes = [0i32; 32];
   let a_wide = a.chunks_exact(32);
   let b_wide = b.chunks_exact(32);
   let rest: i32 = a_wide.remainder().iter().zip(b_wide.remainder()).map(|(x, y)| i32::from(*x) * i32::from(*y)).sum();

   for (x, y) in a_wide.zip(b_wide) {
      for lane in 0..32 {
         lanes[lane] += i32::from(x[lane]) * i32::from(y[lane]);
      }
   }

   lanes.iter().sum::<i32>() + rest
}

/// Get the dot product of a sign vector (each component 1 or -1) and an int8 vector, the
/// same integer `get_int8_dot` gives. Each product is at most 127 in magnitude, so a
/// 16-bit lane holds the sum of 256 of them; summing in blocks of 256 per lane, then in
/// 32 bits, is exact and lets the compiler use lanes twice as many as 32-bit ones.
#[inline]
fn get_sign_dot(signs: &[i8], centroid: &[i8]) -> i32 {
   const LANES: usize = 32;
   const BLOCK: usize = LANES * 256;

   let mut total = 0i32;

   for (sign_block, centroid_block) in signs.chunks(BLOCK).zip(centroid.chunks(BLOCK)) {
      let mut lanes = [0i16; LANES];
      let sign_wide = sign_block.chunks_exact(LANES);
      let centroid_wide = centroid_block.chunks_exact(LANES);
      let rest: i32 =
         sign_wide.remainder().iter().zip(centroid_wide.remainder()).map(|(sign, value)| i32::from(*sign) * i32::from(*value)).sum();

      for (sign, value) in sign_wide.zip(centroid_wide) {
         for lane in 0..LANES {
            lanes[lane] += i16::from(sign[lane]) * i16::from(value[lane]);
         }
      }

      total += lanes.iter().map(|lane| i32::from(*lane)).sum::<i32>() + rest;
   }

   total
}

fn assign_rows(input: &KMeansInput<'_>, centroids: &[i8], assignment: &mut [u32]) {
   let KMeansInput { signatures, dims, count, .. } = *input;
   let width = dims / 8;
   let mut signs = vec![0i8; dims];

   for (row, slot) in assignment.iter_mut().enumerate() {
      let mut best = 0usize;
      let mut best_score = i32::MIN;

      expand_signature(&signatures[row * width..(row + 1) * width], &mut signs);

      // A strict comparison keeps the lowest partition on a tie.
      for (p, centroid) in centroids.chunks_exact(dims).take(count).enumerate() {
         let score = get_sign_dot(&signs, centroid);

         if score > best_score {
            best = p;
            best_score = score;
         }
      }

      *slot = best as u32;
   }
}

fn recompute_centroids(input: &KMeansInput<'_>, assignment: &[u32], random: &mut SplitMix64) -> Vec<i8> {
   let KMeansInput { signatures, rows, dims, count } = *input;
   let width = dims / 8;
   let mut bit_counts = vec![0u32; count * dims];
   let mut members = vec![0u32; count];
   let mut centroids = Vec::with_capacity(count * dims);

   for (row, p) in assignment.iter().enumerate().take(rows) {
      let p = *p as usize;
      let counts = &mut bit_counts[p * dims..(p + 1) * dims];

      members[p] += 1;

      for (byte_index, byte) in signatures[row * width..(row + 1) * width].iter().enumerate() {
         let mut remaining = *byte;

         while remaining != 0 {
            counts[(byte_index * 8) + remaining.trailing_zeros() as usize] += 1;
            remaining &= remaining - 1;
         }
      }
   }

   for p in 0..count {
      if members[p] == 0 {
         let source = random.next_below(rows);

         centroids.extend(get_seed_centroid(&signatures[source * width..(source + 1) * width], dims));
         continue;
      }

      // The sum of the members' signs on a dimension is (members with the bit set) minus
      // (members without it), at most the member count in magnitude. f32 holds it
      // exactly while a partition has fewer than 2^24 members; past that, the conversion
      // rounds the same way in every build. The quantization scales away the count.
      let sums: Vec<f32> =
         bit_counts[p * dims..(p + 1) * dims].iter().map(|set| ((2 * i64::from(*set)) - i64::from(members[p])) as f32).collect();

      centroids.extend(quantize_int8(&sums, dims));
   }

   centroids
}

/// Partition a field's rows with sign-space k-means (docs/formats/vectors.md): each row is
/// the sign vector of its signature, each centroid an int8 vector. Seed centroids from
/// evenly spaced rows, assign each row to the centroid with the greatest integer dot
/// product (ties to the lowest partition), recompute each centroid between passes as the
/// quantized sum of its members, then order rows stably by partition. The signatures seed
/// the generator that reseeds empty partitions; the directory is `None` when the field is
/// unpartitioned.
pub fn build_partitions(signatures: &[u8], rows: usize, dims: usize, options: &PartitioningOptions) -> PartitionResult {
   let count = get_partition_count(rows, options);
   let width = dims / 8;

   if count == 0 {
      return PartitionResult { order: (0..rows as u32).collect(), directory: None };
   }

   let mut random = SplitMix64::for_signatures(signatures);
   let input = KMeansInput { signatures, rows, dims, count };
   let mut centroids = Vec::with_capacity(count * dims);
   let mut assignment = vec![0u32; rows];

   for p in 0..count {
      let source = (p * rows) / count;

      centroids.extend(get_seed_centroid(&signatures[source * width..(source + 1) * width], dims));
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

   PartitionResult { order, directory: Some(PartitionDirectory { offsets, centroids: Centroids::Int8(centroids) }) }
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
   fn a_weighted_distance_ranks_as_the_dot_product_with_the_quantized_query() {
      let mut seed = 11u64;
      let mut next = || {
         seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
         ((seed >> 33) % 2001) as f32 / 1000.0 - 1.0
      };
      let query: Vec<f32> = (0..64).map(|_| next()).collect();
      let largest = query.iter().fold(0f64, |largest, value| largest.max(f64::from(value.abs())));
      let levels: Vec<i32> = query.iter().map(|value| 2 * (7.5 * ((f64::from(*value) / largest) + 1.0)).round() as i32 - 15).collect();
      let planes = get_query_planes(&query);

      for _ in 0..50 {
         let row: Vec<f32> = (0..64).map(|_| next()).collect();
         let dot: i32 = row.iter().zip(&levels).map(|(value, level)| if *value >= 0.0 { *level } else { -level }).sum();

         assert_eq!((15 * 64) - (2 * get_weighted_hamming(&get_signature(&row), &planes) as i32), dot);
      }

      assert_eq!(get_query_planes(&[0.0; 8]), [vec![0], vec![0], vec![0], vec![0]]);
   }

   #[test]
   fn a_weighted_distance_is_the_same_for_every_width_and_processor() {
      let mut seed = 5u64;
      let mut next = || {
         seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
         (seed >> 40) as u8
      };

      for width in [1, 8, 16, 24, 48, 128, 384, 512] {
         let planes: [Vec<u8>; QUERY_BITS] = std::array::from_fn(|_| (0..width).map(|_| next()).collect());
         let row: Vec<u8> = (0..width).map(|_| next()).collect();

         assert_eq!(get_weighted_hamming(&row, &planes), get_weighted_hamming_portable(&row, &planes), "width {}", width);
      }

      // The farthest possible row has the largest sums.
      let planes: [Vec<u8>; QUERY_BITS] = std::array::from_fn(|_| vec![0xff; 65520]);

      assert_eq!(get_weighted_hamming(&vec![0; 65520], &planes), 15 * 65520 * 8);
   }

   #[test]
   fn parses_row_map_and_partition_directory() {
      let mut map = header(b"BSVM", 2);

      for value in [7u32, NO_CHUNK, 9, 3] {
         map.extend_from_slice(&value.to_le_bytes());
      }

      assert_eq!(
         parse_row_map(&map).unwrap(),
         vec![RowOwner { document_ordinal: 7, chunk_index: NO_CHUNK }, RowOwner { document_ordinal: 9, chunk_index: 3 },]
      );

      let mut dir = header(b"BSVP", 2);

      for value in [0u32, 3, 5] {
         dir.extend_from_slice(&value.to_le_bytes());
      }

      dir.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
      assert_eq!(
         parse_partition_directory(&dir, 32).unwrap(),
         PartitionDirectory { offsets: vec![0, 3, 5], centroids: Centroids::Signatures(vec![1, 2, 3, 4, 5, 6, 7, 8]) }
      );

      dir.push(0);
      assert!(parse_partition_directory(&dir, 32).is_err());

      // In format version 2, each centroid has one signed byte per dimension.
      let mut int8_dir = header(b"BSVP", 1);

      int8_dir[4] = 2;

      for value in [0u32, 4] {
         int8_dir.extend_from_slice(&value.to_le_bytes());
      }

      int8_dir.extend((0..32).map(|i| (i as i8 - 16) as u8));
      assert_eq!(
         parse_partition_directory(&int8_dir, 32).unwrap(),
         PartitionDirectory { offsets: vec![0, 4], centroids: Centroids::Int8((0..32).map(|i| i as i8 - 16).collect()) }
      );

      int8_dir[4] = 3;
      assert!(parse_partition_directory(&int8_dir, 32).is_err());
   }

   #[test]
   fn split_mix_matches_the_reference_sequence() {
      assert_eq!(SplitMix64::new(0).next_u64(), 0xe220_a839_7b1d_cdaf);

      let mut random = SplitMix64::for_signatures(b"signatures");

      assert_eq!(random.next_u64(), 0x46cb_f381_37d4_8433);
      assert_eq!(random.next_u64(), 0xbe09_5fc4_2d30_03dd);
      assert_eq!(random.next_below(1000), 243);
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
   fn builds_partitions_in_sign_space_with_int8_centroids() {
      // Rows 0, 1, and 4 lean to bits 0 to 15; rows 2, 3, and 5 to bits 16 to 31. Seeds
      // are rows 0 and 3, each sign quantized to 22 (127 / sqrt(32), rounded).
      let signatures = [0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 0xff, 0xff, 0x0f, 0, 0, 0, 0xff, 0x7f];
      let options = PartitioningOptions { min_rows: 0, max_partitions: 2, kmeans_passes: 2 };
      let result = build_partitions(&signatures, 6, 32, &options);
      let directory = result.directory.unwrap();
      // Partition 0 sums to 3 on bits 0 to 15, -1 on bits 16 to 19, and -3 on the rest:
      // norm 16, so 127 x 3 / 16 rounds to 24 and 127 / 16 to 8. Partition 1 sums to -3,
      // 3 on bits 16 to 30, and 1 on bit 31: norm sqrt(280), so 23 and 8.
      let first = [vec![24; 16], vec![-8; 4], vec![-24; 12]].concat();
      let second = [vec![-23; 16], vec![23; 15], vec![8]].concat();

      assert_eq!(result.order, vec![0, 1, 4, 2, 3, 5]);
      assert_eq!(directory.offsets, vec![0, 3, 6]);
      assert_eq!(directory.centroids, Centroids::Int8([first, second].concat()));
      assert_eq!(parse_partition_directory(&encode_partition_directory(&directory), 32).unwrap(), directory);

      let unpartitioned = build_partitions(&signatures, 6, 32, &PartitioningOptions { min_rows: 7, ..options });

      assert_eq!(unpartitioned, PartitionResult { order: vec![0, 1, 2, 3, 4, 5], directory: None });
   }

   #[test]
   fn reseeds_empty_partitions_and_leaves_them_empty_after_the_last_pass() {
      // Identical rows all go to partition 0, so partitions 1 and 2 are reseeded, and a
      // reseed from an identical row cannot win a tie against partition 0.
      let signatures = [0x0f, 0, 0xff, 0x80].repeat(4);
      let options = PartitioningOptions { min_rows: 0, max_partitions: 3, kmeans_passes: 3 };
      let result = build_partitions(&signatures, 4, 32, &options);
      let directory = result.directory.unwrap();
      let seed = get_seed_centroid(&signatures[..4], 32);

      assert_eq!(result.order, vec![0, 1, 2, 3]);
      assert_eq!(directory.offsets, vec![0, 4, 4, 4]);
      assert_eq!(directory.centroids, Centroids::Int8(seed.repeat(3)));
   }

   #[test]
   fn sign_dot_matches_int8_dot_across_lane_blocks() {
      let dims = 8192 + 96;
      let signs: Vec<i8> = (0..dims).map(|i| if (i * 7) % 3 == 0 { 1 } else { -1 }).collect();
      let extreme = vec![-127i8; dims];
      let mixed: Vec<i8> = (0..dims).map(|i| ((i * 37) % 255) as i32 - 127).map(|v| v as i8).collect();

      assert_eq!(get_sign_dot(&signs, &extreme), get_int8_dot(&signs, &extreme));
      assert_eq!(get_sign_dot(&signs, &mixed), get_int8_dot(&signs, &mixed));
      assert_eq!(get_sign_dot(&vec![1; dims], &vec![127; dims]), 127 * dims as i32);
   }

   #[test]
   fn int8_dot_is_exact_over_any_length() {
      let a: Vec<i8> = (0..70).map(|i| (i as i8).wrapping_mul(3)).collect();
      let b: Vec<i8> = (0..70).map(|i| 127 - (i as i8)).collect();
      let expected: i32 = a.iter().zip(&b).map(|(x, y)| i32::from(*x) * i32::from(*y)).sum();

      assert_eq!(get_int8_dot(&a, &b), expected);
      assert_eq!(get_int8_dot(&[-127; 64], &[-127; 64]), 64 * 16129);
   }

   #[test]
   fn encodes_matrices_and_row_maps() {
      let owners = [RowOwner { document_ordinal: 4, chunk_index: NO_CHUNK }, RowOwner { document_ordinal: 5, chunk_index: 2 }];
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

   #[test]
   fn maps_each_chunk_to_its_row_and_a_chunk_without_a_vector_to_no_row() {
      // Documents 0 and 1 have two chunks each, and chunk 0 of document 1 has no vector.
      let owners = [
         RowOwner { document_ordinal: 1, chunk_index: 1 },
         RowOwner { document_ordinal: 0, chunk_index: 0 },
         RowOwner { document_ordinal: 0, chunk_index: 1 },
      ];
      let rows = build_chunk_rows(&owners, &[0, 2, 4]);
      let bytes = encode_chunk_rows(&rows);

      assert_eq!(rows, vec![1, 2, NO_ROW, 0]);
      assert_eq!(bytes.len(), HEADER_SIZE + 16);
      assert_eq!(parse_chunk_rows(&bytes).unwrap(), rows);
      assert!(parse_chunk_rows(&bytes[..bytes.len() - 1]).is_err());
      assert_eq!(build_chunk_rows(&[], &[0]), Vec::<u32>::new());
   }
}
