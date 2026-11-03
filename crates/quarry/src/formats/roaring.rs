//! Roaring bitmaps in the portable serialization format, and the tombstone set built from
//! one.

use crate::errors::{QuarryError, Result};
use crate::formats::byte_reader::ByteReader;
use crate::formats::byte_writer::ByteWriter;

// The Roaring portable serialization format for 32-bit values, specified at
// https://github.com/RoaringBitmap/RoaringFormatSpec. Writers emit the no-run form;
// readers also accept run containers, since other Roaring libraries may write them.
const SERIAL_COOKIE_NO_RUN: u32 = 12346;
const SERIAL_COOKIE_RUN: u32 = 12347;
const NO_OFFSET_THRESHOLD: usize = 4;
const ARRAY_CONTAINER_MAX: usize = 4096;
const BITMAP_CONTAINER_BYTES: usize = 8192;

/// Serialize a set of 32-bit integers as a portable Roaring bitmap, in the no-run form.
/// The integers may come in any order; duplicates are ignored.
pub fn encode_roaring(values: impl IntoIterator<Item = u32>) -> Vec<u8> {
   let mut sorted: Vec<u32> = values.into_iter().collect();

   sorted.sort_unstable();
   sorted.dedup();

   // Each container is its high 16 bits and the range of `sorted` it covers.
   let mut containers: Vec<(u16, usize, usize)> = Vec::new();

   for (index, &value) in sorted.iter().enumerate() {
      let key = (value >> 16) as u16;

      match containers.last_mut() {
         Some(last) if last.0 == key => last.2 = index + 1,
         _ => containers.push((key, index, index + 1)),
      }
   }

   let container_bytes = |count: usize| if count > ARRAY_CONTAINER_MAX { BITMAP_CONTAINER_BYTES } else { count * 2 };
   let header_size = 8 + (containers.len() * 8);
   let body_size: usize = containers.iter().map(|&(_, start, end)| container_bytes(end - start)).sum();
   let mut writer = ByteWriter::with_capacity(header_size + body_size);

   writer.write_u32(SERIAL_COOKIE_NO_RUN);
   writer.write_u32(containers.len() as u32);

   for &(key, start, end) in &containers {
      writer.write_u16(key);
      writer.write_u16((end - start - 1) as u16);
   }

   let mut offset = header_size;

   for &(_, start, end) in &containers {
      writer.write_u32(offset as u32);
      offset += container_bytes(end - start);
   }

   for &(_, start, end) in &containers {
      let lows = sorted[start..end].iter().map(|&value| value as u16);

      if end - start > ARRAY_CONTAINER_MAX {
         let mut bitmap = [0u8; BITMAP_CONTAINER_BYTES];

         lows.for_each(|low| bitmap[(low >> 3) as usize] |= 1 << (low & 7));
         writer.write_bytes(&bitmap);
      } else {
         lows.for_each(|low| {
            writer.write_u16(low);
         });
      }
   }

   writer.into_bytes()
}

/// Parse a portable Roaring bitmap into the integers it holds, ascending.
pub fn decode_roaring(bytes: &[u8]) -> Result<Vec<u32>> {
   let mut values = Vec::new();

   for_each_roaring(bytes, |value| values.push(value))?;
   Ok(values)
}

/// Visit a portable Roaring bitmap's integers in ascending order without collecting
/// them, for callers that only set bits.
pub fn for_each_roaring(bytes: &[u8], mut visit: impl FnMut(u32)) -> Result<()> {
   let mut reader = ByteReader::new(bytes);
   let cookie = reader.read_u32()?;
   let has_runs = (cookie & 0xffff) == SERIAL_COOKIE_RUN;

   if !has_runs && cookie != SERIAL_COOKIE_NO_RUN {
      return Err(QuarryError::CorruptData("not a portable Roaring bitmap".to_string()));
   }

   let count = if has_runs { ((cookie >> 16) + 1) as usize } else { reader.read_u32()? as usize };
   let run_flags: &[u8] = if has_runs { reader.read_bytes(count.div_ceil(8))? } else { &[] };
   let mut keys = Vec::with_capacity(count.min(reader.remaining() / 4));
   let mut cardinalities = Vec::with_capacity(keys.capacity());

   for _ in 0..count {
      keys.push(reader.read_u16()?);
      cardinalities.push(reader.read_u16()? as usize + 1);
   }

   if !has_runs || count >= NO_OFFSET_THRESHOLD {
      reader.read_bytes(count * 4)?;
   }

   for i in 0..count {
      // `Uint32Array.from` wraps out-of-range values modulo 2^32, so wrap the same way.
      let base = u32::from(keys[i]) << 16;
      let is_run = has_runs && (run_flags[i >> 3] & (1 << (i & 7))) != 0;

      if is_run {
         let runs = reader.read_u16()?;

         for _ in 0..runs {
            let start = u32::from(reader.read_u16()?);
            let length = u32::from(reader.read_u16()?);

            for low in start..=(start + length) {
               visit(base.wrapping_add(low));
            }
         }
      } else if cardinalities[i] > ARRAY_CONTAINER_MAX {
         let bitmap = reader.read_bytes(BITMAP_CONTAINER_BYTES)?;

         for (index, &byte) in bitmap.iter().enumerate() {
            let mut bits = byte;

            while bits != 0 {
               let bit = bits.trailing_zeros();

               visit(base + ((index as u32) << 3) + bit);
               bits &= bits - 1;
            }
         }
      } else {
         for _ in 0..cardinalities[i] {
            visit(base + u32::from(reader.read_u16()?));
         }
      }
   }

   Ok(())
}

/// A segment's tombstoned ordinals, for constant-time membership checks.
#[derive(Debug, Clone)]
pub struct TombstoneSet {
   bits: Vec<u8>,
   count: usize,
}

impl TombstoneSet {
   pub fn new(ordinals: &[u32], document_count: u32) -> Result<TombstoneSet> {
      let mut bits = vec![0u8; (document_count as usize).div_ceil(8)];

      for &ordinal in ordinals {
         if ordinal >= document_count {
            return Err(QuarryError::CorruptData(format!("tombstone ordinal {} is outside the segment", ordinal)));
         }
         bits[(ordinal >> 3) as usize] |= 1 << (ordinal & 7);
      }

      Ok(TombstoneSet { bits, count: ordinals.len() })
   }

   pub fn empty(document_count: u32) -> TombstoneSet {
      TombstoneSet { bits: vec![0u8; (document_count as usize).div_ceil(8)], count: 0 }
   }

   pub fn count(&self) -> usize {
      self.count
   }

   /// Ordinals past the bitset are not tombstoned.
   #[inline]
   pub fn has(&self, ordinal: u32) -> bool {
      self.bits.get((ordinal >> 3) as usize).is_some_and(|byte| (byte & (1 << (ordinal & 7))) != 0)
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn no_run(containers: &[(u16, Vec<u16>)]) -> Vec<u8> {
      let mut bytes = Vec::new();
      let mut offset = 8 + (containers.len() * 8);

      bytes.extend_from_slice(&SERIAL_COOKIE_NO_RUN.to_le_bytes());
      bytes.extend_from_slice(&(containers.len() as u32).to_le_bytes());

      for (key, low) in containers {
         bytes.extend_from_slice(&key.to_le_bytes());
         bytes.extend_from_slice(&((low.len() - 1) as u16).to_le_bytes());
      }

      for (_, low) in containers {
         bytes.extend_from_slice(&(offset as u32).to_le_bytes());
         offset += if low.len() > ARRAY_CONTAINER_MAX { BITMAP_CONTAINER_BYTES } else { low.len() * 2 };
      }

      for (_, low) in containers {
         if low.len() > ARRAY_CONTAINER_MAX {
            let mut bitmap = vec![0u8; BITMAP_CONTAINER_BYTES];

            low.iter().for_each(|&value| bitmap[(value >> 3) as usize] |= 1 << (value & 7));
            bytes.extend_from_slice(&bitmap);
         } else {
            low.iter().for_each(|value| bytes.extend_from_slice(&value.to_le_bytes()));
         }
      }

      bytes
   }

   #[test]
   fn decodes_array_and_bitmap_containers() {
      let dense: Vec<u16> = (0..5000).map(|i| i * 3).collect();
      let bytes = no_run(&[(0, vec![1, 5, 9]), (2, dense.clone())]);
      let mut expected = vec![1, 5, 9];

      expected.extend(dense.iter().map(|&low| 0x20000 + u32::from(low)));
      assert_eq!(decode_roaring(&bytes).unwrap(), expected);
   }

   #[test]
   fn encodes_what_it_decodes() {
      let dense: Vec<u16> = (0..5000).map(|i| i * 3).collect();
      let mut values: Vec<u32> = dense.iter().map(|&low| 0x20000 + u32::from(low)).collect();

      values.extend([9, 1, 5, 1, u32::MAX]);

      let bytes = encode_roaring(values.iter().copied());
      let mut expected = no_run(&[(0, vec![1, 5, 9]), (2, dense.clone()), (0xffff, vec![0xffff])]);

      assert_eq!(bytes, expected);
      values.sort_unstable();
      values.dedup();
      assert_eq!(decode_roaring(&bytes).unwrap(), values);

      expected = no_run(&[(0, (0..4096).collect())]);
      assert_eq!(encode_roaring(0..4096), expected);
      assert_eq!(decode_roaring(&encode_roaring(0..4097)).unwrap(), (0..4097).collect::<Vec<u32>>());
      assert_eq!(encode_roaring([]), vec![0x3a, 0x30, 0, 0, 0, 0, 0, 0]);
   }

   #[test]
   fn decodes_run_containers() {
      // Two containers, the first a run container, under the threshold so no offsets.
      let mut bytes = Vec::new();

      bytes.extend_from_slice(&(SERIAL_COOKIE_RUN | (1 << 16)).to_le_bytes());
      bytes.push(0b01);
      bytes.extend_from_slice(&[0, 0, 4, 0]);
      bytes.extend_from_slice(&[1, 0, 0, 0]);
      bytes.extend_from_slice(&1u16.to_le_bytes());
      bytes.extend_from_slice(&10u16.to_le_bytes());
      bytes.extend_from_slice(&4u16.to_le_bytes());
      bytes.extend_from_slice(&7u16.to_le_bytes());

      assert_eq!(decode_roaring(&bytes).unwrap(), vec![10, 11, 12, 13, 14, 0x10007]);
   }

   #[test]
   fn rejects_bad_cookies_and_truncation() {
      assert!(decode_roaring(&[0, 0, 0, 0]).is_err());

      let bytes = no_run(&[(0, vec![1, 2, 3])]);

      assert!(decode_roaring(&bytes[..bytes.len() - 1]).is_err());
   }

   #[test]
   fn tombstone_set_checks_membership() {
      let set = TombstoneSet::new(&[0, 9], 10).unwrap();

      assert!(set.has(0) && set.has(9) && !set.has(1) && !set.has(100));
      assert_eq!(set.count(), 2);
      assert!(TombstoneSet::new(&[10], 10).is_err());
      assert!(!TombstoneSet::empty(10).has(3));
   }
}
