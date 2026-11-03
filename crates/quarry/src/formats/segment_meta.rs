//! Segment metadata objects (`BSMB`): a segment's small, query-critical objects bundled
//! into one, so a cold query reads one small object per segment
//! (docs/formats/README.md#segment-metadata).

use std::collections::HashMap;

use bytes::Bytes;

use crate::errors::{QuarryError, Result};
use crate::formats::byte_reader::ByteReader;
use crate::formats::header::{read_header, Magic, HEADER_SIZE};

/// Split a segment metadata object (`BSMB`) into its sections, by key. Each section is a
/// zero-copy slice of the bundle.
pub fn parse_segment_meta(bytes: &Bytes) -> Result<HashMap<String, Bytes>> {
   let header = read_header(bytes, Magic::SegmentMeta)?;
   let mut reader = ByteReader::at(bytes, HEADER_SIZE);
   let mut sections = HashMap::with_capacity(header.record_count as usize);

   for _ in 0..header.record_count {
      let name_length = reader.read_u16()? as usize;
      let name = String::from_utf8_lossy(reader.read_bytes(name_length)?).into_owned();
      let offset = reader.read_u32()? as usize;
      let length = reader.read_u32()? as usize;

      if offset + length > bytes.len() {
         return Err(QuarryError::CorruptData(format!("segment metadata section {} runs past the end", name)));
      }

      sections.insert(name, bytes.slice(offset..offset + length));
   }

   Ok(sections)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn splits_sections() {
      let mut bytes = b"BSMB".to_vec();
      let names = ["a.bin", "children.bin"];
      let bodies: [&[u8]; 2] = [b"xy", b"z"];
      let table: usize = names.iter().map(|name| 2 + name.len() + 8).sum();
      let mut offset = HEADER_SIZE + table;

      bytes.extend_from_slice(&1u16.to_le_bytes());
      bytes.extend_from_slice(&0u16.to_le_bytes());
      bytes.extend_from_slice(&2u32.to_le_bytes());
      bytes.extend_from_slice(&0u32.to_le_bytes());

      for (name, body) in names.iter().zip(bodies.iter()) {
         bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
         bytes.extend_from_slice(name.as_bytes());
         bytes.extend_from_slice(&(offset as u32).to_le_bytes());
         bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
         offset += body.len();
      }
      bodies.iter().for_each(|body| bytes.extend_from_slice(body));

      let sections = parse_segment_meta(&Bytes::from(bytes.clone())).unwrap();

      assert_eq!(&sections["a.bin"][..], b"xy");
      assert_eq!(&sections["children.bin"][..], b"z");

      bytes.truncate(bytes.len() - 1);
      assert!(parse_segment_meta(&Bytes::from(bytes)).is_err());
   }
}
