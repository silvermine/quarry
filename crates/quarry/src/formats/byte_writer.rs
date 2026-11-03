//! A growing little-endian byte buffer, the write-side counterpart of `ByteReader`.
//!
//! Every multi-byte integer in Quarry's formats is little-endian (docs/formats/README.md).

use crate::errors::{QuarryError, Result};

const INITIAL_CAPACITY: usize = 1024;

/// Appends little-endian binary values to a growing buffer.
#[derive(Debug, Clone)]
pub struct ByteWriter {
   bytes: Vec<u8>,
}

impl Default for ByteWriter {
   fn default() -> ByteWriter {
      ByteWriter::new()
   }
}

impl ByteWriter {
   pub fn new() -> ByteWriter {
      ByteWriter::with_capacity(INITIAL_CAPACITY)
   }

   pub fn with_capacity(capacity: usize) -> ByteWriter {
      ByteWriter { bytes: Vec::with_capacity(capacity.max(1)) }
   }

   /// The number of bytes written so far.
   #[inline]
   pub fn len(&self) -> usize {
      self.bytes.len()
   }

   #[inline]
   pub fn is_empty(&self) -> bool {
      self.bytes.is_empty()
   }

   #[inline]
   pub fn write_u8(&mut self, value: u8) -> &mut Self {
      self.bytes.push(value);
      self
   }

   #[inline]
   pub fn write_i8(&mut self, value: i8) -> &mut Self {
      self.bytes.push(value as u8);
      self
   }

   #[inline]
   pub fn write_u16(&mut self, value: u16) -> &mut Self {
      self.bytes.extend_from_slice(&value.to_le_bytes());
      self
   }

   #[inline]
   pub fn write_u32(&mut self, value: u32) -> &mut Self {
      self.bytes.extend_from_slice(&value.to_le_bytes());
      self
   }

   #[inline]
   pub fn write_u64(&mut self, value: u64) -> &mut Self {
      self.bytes.extend_from_slice(&value.to_le_bytes());
      self
   }

   #[inline]
   pub fn write_i64(&mut self, value: i64) -> &mut Self {
      self.bytes.extend_from_slice(&value.to_le_bytes());
      self
   }

   #[inline]
   pub fn write_f32(&mut self, value: f32) -> &mut Self {
      self.bytes.extend_from_slice(&value.to_le_bytes());
      self
   }

   #[inline]
   pub fn write_f64(&mut self, value: f64) -> &mut Self {
      self.bytes.extend_from_slice(&value.to_le_bytes());
      self
   }

   /// Write a u32 as an unsigned LEB128 varint: seven bits per byte, least significant
   /// group first, high bit set on every byte except the last.
   #[inline]
   pub fn write_varint(&mut self, value: u32) -> &mut Self {
      let mut remaining = value;

      while remaining >= 0x80 {
         self.bytes.push((remaining as u8 & 0x7f) | 0x80);
         remaining >>= 7;
      }

      self.bytes.push(remaining as u8);
      self
   }

   #[inline]
   pub fn write_bytes(&mut self, bytes: &[u8]) -> &mut Self {
      self.bytes.extend_from_slice(bytes);
      self
   }

   /// Overwrite a u32 at an earlier position, for values only known after later writes,
   /// such as offsets and lengths. The position must already be written.
   pub fn patch_u32(&mut self, position: usize, value: u32) -> Result<&mut Self> {
      match position.checked_add(4).and_then(|end| self.bytes.get_mut(position..end)) {
         Some(slot) => {
            slot.copy_from_slice(&value.to_le_bytes());
            Ok(self)
         }
         None => Err(QuarryError::InvalidRequest(format!("patch position out of range: {}", position))),
      }
   }

   /// The bytes written so far, without copying.
   #[inline]
   pub fn as_bytes(&self) -> &[u8] {
      &self.bytes
   }

   /// Take the bytes written.
   #[inline]
   pub fn into_bytes(self) -> Vec<u8> {
      self.bytes
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::formats::byte_reader::ByteReader;

   #[test]
   fn round_trips_through_the_reader() {
      let mut writer = ByteWriter::with_capacity(0);

      writer.write_u8(7).write_i8(-2).write_u16(0x0201).write_u32(0xdead_beef).write_u64(u64::MAX).write_i64(i64::MIN);
      writer.write_f32(1.5).write_f64(-2.25).write_varint(0).write_varint(300).write_varint(u32::MAX).write_bytes(b"ab");

      let bytes = writer.into_bytes();
      let mut reader = ByteReader::new(&bytes);

      assert_eq!(reader.read_u8().unwrap(), 7);
      assert_eq!(reader.read_i8().unwrap(), -2);
      assert_eq!(reader.read_u16().unwrap(), 0x0201);
      assert_eq!(reader.read_u32().unwrap(), 0xdead_beef);
      assert_eq!(reader.read_u64().unwrap(), u64::MAX);
      assert_eq!(reader.read_i64().unwrap(), i64::MIN);
      assert_eq!(reader.read_f32().unwrap(), 1.5);
      assert_eq!(reader.read_f64().unwrap(), -2.25);
      assert_eq!(reader.read_varint().unwrap(), 0);
      assert_eq!(reader.read_varint().unwrap(), 300);
      assert_eq!(reader.read_varint().unwrap(), u32::MAX);
      assert_eq!(reader.read_bytes(2).unwrap(), b"ab");
      assert_eq!(reader.remaining(), 0);
   }

   #[test]
   fn writes_varints_as_leb128() {
      let mut writer = ByteWriter::new();

      writer.write_varint(127).write_varint(128).write_varint(u32::MAX);
      assert_eq!(writer.as_bytes(), &[0x7f, 0x80, 0x01, 0xff, 0xff, 0xff, 0xff, 0x0f]);
   }

   #[test]
   fn patches_only_written_bytes() {
      let mut writer = ByteWriter::new();

      writer.write_u32(0).write_u8(9);
      writer.patch_u32(1, 0x0403_0201).unwrap();
      assert_eq!(writer.as_bytes(), &[0, 1, 2, 3, 4]);
      assert!(writer.patch_u32(2, 0).is_err());
      assert!(writer.patch_u32(usize::MAX, 0).is_err());
   }
}
