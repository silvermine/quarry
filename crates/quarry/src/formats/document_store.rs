//! The document store (docs/formats/document-store.md): row groups and source rows as
//! gzip-compressed JSON, their offsets, the child map, and the document ID map.

use std::io::Read;

use bytes::Bytes;
use flate2::read::MultiGzDecoder;
use md5::{Digest, Md5};

use crate::errors::{QuarryError, Result};
use crate::formats::header::{read_header, Magic, HEADER_SIZE};

pub const ROWS_PER_GROUP: usize = 128;

/// The most rows any row group holds; merge source groups use this many.
pub const MAX_ROWS_PER_GROUP: usize = 2000;

const ID_MAP_ENTRY_SIZE: usize = 24;

/// Get a document ID's hash: the first eight bytes of the MD5 digest of its UTF-8 bytes,
/// read big-endian. Two IDs can share a hash, so every lookup confirms the ID itself.
pub fn get_id_hash(document_id: &str) -> u64 {
   let digest = Md5::digest(document_id.as_bytes());
   let mut first = [0u8; 8];

   first.copy_from_slice(&digest[..8]);
   u64::from_be_bytes(first)
}

/// One document's display row in the document store: `ord`, `id`, `children`, and the
/// stored fields, as the JSON object the builder wrote.
pub type DocumentRow = serde_json::Map<String, serde_json::Value>;

/// Decompress and parse a row group: a gzip-compressed UTF-8 JSON array of rows.
pub fn decode_row_group(bytes: &[u8]) -> Result<Vec<DocumentRow>> {
   let mut json = Vec::with_capacity(bytes.len() * 4);

   // A gzip stream may hold concatenated members, so read them all.
   MultiGzDecoder::new(bytes)
      .read_to_end(&mut json)
      .map_err(|err| QuarryError::CorruptData(format!("row group is not gzip-compressed JSON: {}", err)))?;

   let parsed: serde_json::Value =
      serde_json::from_slice(&json).map_err(|err| QuarryError::CorruptData(format!("row group is not gzip-compressed JSON: {}", err)))?;

   let serde_json::Value::Array(items) = parsed else {
      return Err(QuarryError::CorruptData("row group is not a JSON array".to_string()));
   };

   items
      .into_iter()
      .map(|item| match item {
         serde_json::Value::Object(row) => Ok(row),
         _ => Err(QuarryError::CorruptData("row group holds a row that is not an object".to_string())),
      })
      .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IDMapEntry {
   pub id_hash: u64,
   pub version: u64,
   pub ordinal: u32,
}

#[inline]
fn u64_at(bytes: &[u8], offset: usize) -> u64 {
   let mut out = [0u8; 8];

   out.copy_from_slice(&bytes[offset..offset + 8]);
   u64::from_le_bytes(out)
}

fn find_first_with_hash(bytes: &[u8], count: usize, entry_size: usize, id_hash: u64) -> usize {
   let mut low = 0;
   let mut high = count;

   while low < high {
      let middle = (low + high) >> 1;

      if u64_at(bytes, HEADER_SIZE + (entry_size * middle)) < id_hash {
         low = middle + 1;
      } else {
         high = middle;
      }
   }

   low
}

/// A parsed document ID map.
#[derive(Debug, Clone)]
pub struct IDMap {
   bytes: Bytes,
   count: usize,
}

impl IDMap {
   pub fn new(bytes: Bytes) -> Result<IDMap> {
      let header = read_header(&bytes, Magic::DocumentIDMap)?;
      let count = header.record_count as usize;

      if bytes.len() != HEADER_SIZE + (ID_MAP_ENTRY_SIZE * count) {
         return Err(QuarryError::CorruptData("document ID map length does not match its entry count".to_string()));
      }

      Ok(IDMap { bytes, count })
   }

   pub fn entry_count(&self) -> usize {
      self.count
   }

   /// List every entry whose ID hash matches, by ascending ordinal; the caller skips
   /// tombstoned ordinals and confirms the ID against the document store.
   pub fn list_by_hash(&self, id_hash: u64) -> Vec<IDMapEntry> {
      let bytes: &[u8] = &self.bytes;
      let mut matches = Vec::new();

      for i in find_first_with_hash(bytes, self.count, ID_MAP_ENTRY_SIZE, id_hash)..self.count {
         let base = HEADER_SIZE + (ID_MAP_ENTRY_SIZE * i);

         if u64_at(bytes, base) != id_hash {
            break;
         }

         matches.push(IDMapEntry {
            id_hash,
            version: u64_at(bytes, base + 8),
            ordinal: u32::from_le_bytes([bytes[base + 16], bytes[base + 17], bytes[base + 18], bytes[base + 19]]),
         });
      }

      matches
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use flate2::write::GzEncoder;
   use flate2::Compression;
   use std::io::Write;

   #[test]
   fn hashes_ids_like_the_ts_engine() {
      // MD5("") starts d41d8cd98f00b204.
      assert_eq!(get_id_hash(""), 0xd41d_8cd9_8f00_b204);
   }

   #[test]
   fn decodes_row_groups() {
      let mut encoder = GzEncoder::new(Vec::new(), Compression::best());

      encoder.write_all(br#"[{"ord":0,"id":"a","children":[],"title":"T"}]"#).unwrap();

      let rows = decode_row_group(&encoder.finish().unwrap()).unwrap();

      assert_eq!(rows.len(), 1);
      assert_eq!(rows[0]["id"], "a");
      assert!(decode_row_group(b"not gzip").is_err());
   }

   #[test]
   fn lists_entries_by_hash() {
      let mut bytes = b"BSIM".to_vec();

      bytes.extend_from_slice(&1u16.to_le_bytes());
      bytes.extend_from_slice(&0u16.to_le_bytes());
      bytes.extend_from_slice(&3u32.to_le_bytes());
      bytes.extend_from_slice(&0u32.to_le_bytes());

      for (hash, version, ordinal) in [(5u64, 1u64, 2u32), (7, 2, 0), (7, 3, 1)] {
         bytes.extend_from_slice(&hash.to_le_bytes());
         bytes.extend_from_slice(&version.to_le_bytes());
         bytes.extend_from_slice(&ordinal.to_le_bytes());
         bytes.extend_from_slice(&0u32.to_le_bytes());
      }

      let map = IDMap::new(Bytes::from(bytes)).unwrap();
      let found = map.list_by_hash(7);

      assert_eq!(found.iter().map(|entry| entry.ordinal).collect::<Vec<_>>(), vec![0, 1]);
      assert_eq!(found[1].version, 3);
      assert!(map.list_by_hash(6).is_empty());
      assert!(map.list_by_hash(9).is_empty());
   }
}
