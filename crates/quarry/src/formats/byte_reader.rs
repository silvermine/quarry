//! A bounds-checked little-endian reader over an object's bytes, the read-side
//! counterpart of `ByteWriter`.

use crate::errors::{QuarryError, Result};

/// Reads little-endian binary values from a byte slice, tracking a position. Every read
/// checks bounds and returns `CorruptData` rather than garbage, because a short or
/// truncated object is corrupt.
#[derive(Debug, Clone)]
pub struct ByteReader<'a> {
   bytes: &'a [u8],
   position: usize,
}

impl<'a> ByteReader<'a> {
   #[inline]
   pub fn new(bytes: &'a [u8]) -> ByteReader<'a> {
      ByteReader { bytes, position: 0 }
   }

   /// A reader that starts at `position`. The position is not checked until the first
   /// read.
   #[inline]
   pub fn at(bytes: &'a [u8], position: usize) -> ByteReader<'a> {
      ByteReader { bytes, position }
   }

   #[inline]
   pub fn position(&self) -> usize {
      self.position
   }

   #[inline]
   pub fn remaining(&self) -> usize {
      self.bytes.len().saturating_sub(self.position)
   }

   pub fn seek(&mut self, position: usize) -> Result<&mut Self> {
      if position > self.bytes.len() {
         return Err(QuarryError::CorruptData(format!("seek past end of data: {}", position)));
      }

      self.position = position;
      Ok(self)
   }

   #[inline]
   fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
      let start = self.position;

      match start.checked_add(N).and_then(|end| self.bytes.get(start..end)) {
         Some(slice) => {
            let mut out = [0u8; N];

            out.copy_from_slice(slice);
            self.position = start + N;
            Ok(out)
         }
         None => Err(self.overrun(N)),
      }
   }

   #[cold]
   fn overrun(&self, count: usize) -> QuarryError {
      QuarryError::CorruptData(format!("read of {} bytes at {} passes end of data ({} bytes)", count, self.position, self.bytes.len()))
   }

   #[inline]
   pub fn read_u8(&mut self) -> Result<u8> {
      match self.bytes.get(self.position) {
         Some(&value) => {
            self.position += 1;
            Ok(value)
         }
         None => Err(self.overrun(1)),
      }
   }

   #[inline]
   pub fn read_i8(&mut self) -> Result<i8> {
      Ok(self.read_u8()? as i8)
   }

   #[inline]
   pub fn read_u16(&mut self) -> Result<u16> {
      Ok(u16::from_le_bytes(self.take::<2>()?))
   }

   #[inline]
   pub fn read_u32(&mut self) -> Result<u32> {
      Ok(u32::from_le_bytes(self.take::<4>()?))
   }

   #[inline]
   pub fn read_u64(&mut self) -> Result<u64> {
      Ok(u64::from_le_bytes(self.take::<8>()?))
   }

   #[inline]
   pub fn read_i64(&mut self) -> Result<i64> {
      Ok(i64::from_le_bytes(self.take::<8>()?))
   }

   /// Returns the stored `f32`; widen it with `f64::from` before doing arithmetic on it,
   /// since scores are computed in double precision.
   #[inline]
   pub fn read_f32(&mut self) -> Result<f32> {
      Ok(f32::from_le_bytes(self.take::<4>()?))
   }

   #[inline]
   pub fn read_f64(&mut self) -> Result<f64> {
      Ok(f64::from_le_bytes(self.take::<8>()?))
   }

   /// Read an unsigned LEB128 varint holding a u32. Rejects encodings longer than five
   /// bytes and values above 2^32 - 1.
   #[inline]
   pub fn read_varint(&mut self) -> Result<u32> {
      let mut value: u64 = 0;
      let mut shift = 0;

      for _ in 0..5 {
         let byte = self.read_u8()?;

         value += u64::from(byte & 0x7f) << shift;

         if (byte & 0x80) == 0 {
            if value > 0xffff_ffff {
               return Err(QuarryError::CorruptData("varint exceeds u32".to_string()));
            }
            return Ok(value as u32);
         }

         shift += 7;
      }

      Err(QuarryError::CorruptData("varint longer than five bytes".to_string()))
   }

   /// Read bytes without copying.
   #[inline]
   pub fn read_bytes(&mut self, length: usize) -> Result<&'a [u8]> {
      let start = self.position;

      match start.checked_add(length).and_then(|end| self.bytes.get(start..end)) {
         Some(slice) => {
            self.position = start + length;
            Ok(slice)
         }
         None => Err(self.overrun(length)),
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn reads_little_endian_values() {
      let bytes = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0xff];
      let mut reader = ByteReader::new(&bytes);

      assert_eq!(reader.read_u16().unwrap(), 0x0201);
      assert_eq!(reader.read_u32().unwrap(), 0x0605_0403);
      assert_eq!(reader.remaining(), 3);
      assert_eq!(reader.read_bytes(2).unwrap(), &[0x07, 0x08]);
      assert_eq!(reader.read_i8().unwrap(), -1);
      assert!(reader.read_u8().is_err());
   }

   #[test]
   fn reads_floats_and_wide_integers() {
      let mut bytes = Vec::new();

      bytes.extend_from_slice(&1.5f32.to_le_bytes());
      bytes.extend_from_slice(&(-2.25f64).to_le_bytes());
      bytes.extend_from_slice(&u64::MAX.to_le_bytes());
      bytes.extend_from_slice(&i64::MIN.to_le_bytes());

      let mut reader = ByteReader::new(&bytes);

      assert_eq!(reader.read_f32().unwrap(), 1.5);
      assert_eq!(reader.read_f64().unwrap(), -2.25);
      assert_eq!(reader.read_u64().unwrap(), u64::MAX);
      assert_eq!(reader.read_i64().unwrap(), i64::MIN);
   }

   #[test]
   fn reads_varints_and_rejects_bad_ones() {
      let mut reader = ByteReader::new(&[0x7f, 0x80, 0x01, 0xff, 0xff, 0xff, 0xff, 0x0f]);

      assert_eq!(reader.read_varint().unwrap(), 127);
      assert_eq!(reader.read_varint().unwrap(), 128);
      assert_eq!(reader.read_varint().unwrap(), u32::MAX);
      assert!(ByteReader::new(&[0xff, 0xff, 0xff, 0xff, 0x1f]).read_varint().is_err());
      assert!(ByteReader::new(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x01]).read_varint().is_err());
      assert!(ByteReader::new(&[0x80]).read_varint().is_err());
   }

   #[test]
   fn checks_seek_and_overrun() {
      let bytes = [0u8; 4];
      let mut reader = ByteReader::at(&bytes, 2);

      assert!(reader.read_u32().is_err());
      assert_eq!(reader.position(), 2);
      assert!(reader.seek(5).is_err());
      assert!(reader.seek(4).is_ok());
      assert_eq!(reader.remaining(), 0);
      assert!(reader.read_bytes(1).is_err());
      assert_eq!(reader.read_bytes(0).unwrap().len(), 0);
   }
}
