//! Fast-value columns (`BSFV`): one value per document in ordinal order, for filters,
//! sorts, and facets (docs/formats/fast-values.md).

use std::collections::HashMap;

use bytes::Bytes;

use crate::errors::{QuarryError, Result};
use crate::formats::byte_writer::ByteWriter;
use crate::formats::header::{read_header, write_header, Magic, HEADER_SIZE};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FastValueKind {
   Date,
   Number,
   Keyword,
}

impl FastValueKind {
   pub fn as_str(self) -> &'static str {
      match self {
         FastValueKind::Date => "date",
         FastValueKind::Number => "number",
         FastValueKind::Keyword => "keyword",
      }
   }
}

pub const MISSING_DATE: i64 = i64::MIN;

/// The fast column holding each document's count of distinct tokens in a text variant.
pub fn get_word_count_column(field: &str, variant: &str) -> String {
   format!("{field}.{variant}.count")
}

/// The fast column holding each document's count of rows in a vector field.
pub fn get_row_count_column(field: &str) -> String {
   format!("{field}.rows")
}

/// The fast column holding each document's value spans in a text variant with a
/// `valueGap` (docs/formats/fast-values.md#value-spans).
pub fn get_value_span_column(field: &str, variant: &str) -> String {
   format!("{field}.{variant}.values")
}

/// Serialize a column of `u32` lists in the `keyword` layout, without a string table: each
/// document's list, in ordinal order, as given.
pub fn encode_u32_list_column(values: &[Vec<u32>]) -> Vec<u8> {
   let total: usize = values.iter().map(Vec::len).sum();
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + (4 * (values.len() + 1)) + (4 * total));
   let mut offset = 0u32;

   write_header(&mut writer, Magic::FastValues, values.len() as u32, 0);
   writer.write_u32(0);
   for list in values {
      offset += list.len() as u32;
      writer.write_u32(offset);
   }
   for value in values.iter().flatten() {
      writer.write_u32(*value);
   }

   writer.into_bytes()
}

/// Serialize a `date` column: milliseconds since the Unix epoch, one `i64` per document,
/// with the `i64` minimum for a missing value.
pub fn encode_date_column(values: &[Option<i64>]) -> Vec<u8> {
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + (8 * values.len()));

   write_header(&mut writer, Magic::FastValues, values.len() as u32, 0);
   values.iter().for_each(|value| {
      writer.write_i64(value.unwrap_or(MISSING_DATE));
   });
   writer.into_bytes()
}

/// Serialize a `number` column: one `f64` per document, NaN when missing.
pub fn encode_number_column(values: &[Option<f64>]) -> Vec<u8> {
   let mut writer = ByteWriter::with_capacity(HEADER_SIZE + (8 * values.len()));

   write_header(&mut writer, Magic::FastValues, values.len() as u32, 0);
   values.iter().for_each(|value| {
      writer.write_f64(value.unwrap_or(f64::NAN));
   });
   writer.into_bytes()
}

/// A serialized `keyword` column and its string table (`fast/{field}.strings.json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedKeywordColumn {
   pub bytes: Vec<u8>,

   /// The distinct strings in UTF-8 byte order; a document's IDs index this list.
   pub strings: Vec<String>,
}

/// Serialize a `keyword` column from each document's values in ordinal order. Each
/// document stores its distinct string IDs, ascending.
pub fn encode_keyword_column<D, S>(values: &[D]) -> EncodedKeywordColumn
where
   D: AsRef<[S]>,
   S: AsRef<str>,
{
   let mut strings: Vec<&str> = values.iter().flat_map(|list| list.as_ref().iter().map(AsRef::as_ref)).collect();

   // Rust's `str` order is UTF-8 byte order, as the string table requires.
   strings.sort_unstable();
   strings.dedup();

   let ids: HashMap<&str, u32> = strings.iter().enumerate().map(|(index, &value)| (value, index as u32)).collect();
   let per_document: Vec<Vec<u32>> = values
      .iter()
      .map(|list| {
         let mut distinct: Vec<u32> = list.as_ref().iter().map(|value| ids[value.as_ref()]).collect();

         distinct.sort_unstable();
         distinct.dedup();
         distinct
      })
      .collect();
   EncodedKeywordColumn { bytes: encode_u32_list_column(&per_document), strings: strings.into_iter().map(str::to_string).collect() }
}

/// A parsed fast-value column. The file does not record its kind; the caller passes it
/// from the schema.
#[derive(Debug, Clone)]
pub struct FastValueColumn {
   bytes: Bytes,
   kind: FastValueKind,
   count: usize,
   ids_start: usize,
}

#[inline]
fn u32_at(bytes: &[u8], offset: usize) -> u32 {
   u32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]])
}

#[inline]
fn u64_at(bytes: &[u8], offset: usize) -> u64 {
   let mut out = [0u8; 8];

   out.copy_from_slice(&bytes[offset..offset + 8]);
   u64::from_le_bytes(out)
}

impl FastValueColumn {
   pub fn new(bytes: Bytes, kind: FastValueKind) -> Result<FastValueColumn> {
      let header = read_header(&bytes, Magic::FastValues)?;
      let count = header.record_count as usize;
      let ids_start = HEADER_SIZE + (4 * (count + 1));

      let expected = if kind == FastValueKind::Keyword {
         let total_offset = HEADER_SIZE + (4 * count);

         if total_offset + 4 > bytes.len() {
            return Err(QuarryError::CorruptData(format!(
               "read of 4 bytes at {} passes end of data ({} bytes)",
               total_offset,
               bytes.len()
            )));
         }

         ids_start + (4 * u32_at(&bytes, total_offset) as usize)
      } else {
         HEADER_SIZE + (8 * count)
      };

      if bytes.len() != expected {
         return Err(QuarryError::CorruptData("fast-value column length does not match its kind and count".to_string()));
      }

      Ok(FastValueColumn { bytes, kind, count, ids_start })
   }

   pub fn kind(&self) -> FastValueKind {
      self.kind
   }

   pub fn document_count(&self) -> usize {
      self.count
   }

   /// Get a `date` or `number` value, or `None` when missing. Dates convert from `i64`
   /// milliseconds the way JS `Number(bigint)` does: round to nearest, ties to even.
   pub fn get_number(&self, ordinal: u32) -> Result<Option<f64>> {
      self.check(ordinal)?;

      let offset = HEADER_SIZE + (8 * ordinal as usize);

      match self.kind {
         FastValueKind::Date => {
            let value = u64_at(&self.bytes, offset) as i64;

            Ok(if value == MISSING_DATE { None } else { Some(value as f64) })
         }
         FastValueKind::Number => {
            let value = f64::from_bits(u64_at(&self.bytes, offset));

            Ok(if value.is_nan() { None } else { Some(value) })
         }
         FastValueKind::Keyword => Err(QuarryError::InvalidRequest("getNumber called on a keyword column".to_string())),
      }
   }

   /// Get a `keyword` document's distinct string IDs, ascending.
   pub fn list_keyword_ids(&self, ordinal: u32) -> Result<Vec<u32>> {
      Ok(self.keyword_ids(ordinal)?.collect())
   }

   /// The same IDs as `list_keyword_ids` without allocating, for per-candidate filters.
   pub fn keyword_ids(&self, ordinal: u32) -> Result<impl Iterator<Item = u32> + '_> {
      self.check(ordinal)?;

      if self.kind != FastValueKind::Keyword {
         return Err(QuarryError::InvalidRequest(format!("listKeywordIDs called on a {} column", self.kind.as_str())));
      }

      let bytes: &[u8] = &self.bytes;
      let start = u32_at(bytes, HEADER_SIZE + (4 * ordinal as usize)) as usize;
      let end = u32_at(bytes, HEADER_SIZE + (4 * (ordinal as usize + 1))) as usize;
      let ids_start = self.ids_start;

      // A corrupt offset pair past the ID region yields no IDs rather than a panic.
      let limit = (bytes.len() - ids_start) / 4;
      let range = start.min(limit)..end.min(limit);

      Ok(range.map(move |i| u32_at(bytes, ids_start + (4 * i))))
   }

   fn check(&self, ordinal: u32) -> Result<()> {
      if (ordinal as usize) >= self.count {
         return Err(QuarryError::CorruptData(format!("fast-value column has no document {}", ordinal)));
      }
      Ok(())
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn header(count: u32) -> Vec<u8> {
      let mut bytes = b"BSFV".to_vec();

      bytes.extend_from_slice(&1u16.to_le_bytes());
      bytes.extend_from_slice(&0u16.to_le_bytes());
      bytes.extend_from_slice(&count.to_le_bytes());
      bytes.extend_from_slice(&0u32.to_le_bytes());
      bytes
   }

   #[test]
   fn reads_dates_and_numbers() {
      let mut dates = header(2);

      dates.extend_from_slice(&1_700_000_000_000i64.to_le_bytes());
      dates.extend_from_slice(&MISSING_DATE.to_le_bytes());

      let column = FastValueColumn::new(Bytes::from(dates), FastValueKind::Date).unwrap();

      assert_eq!(column.get_number(0).unwrap(), Some(1_700_000_000_000.0));
      assert_eq!(column.get_number(1).unwrap(), None);
      assert!(column.get_number(2).is_err());
      assert!(column.list_keyword_ids(0).is_err());

      let mut numbers = header(2);

      numbers.extend_from_slice(&2.5f64.to_le_bytes());
      numbers.extend_from_slice(&f64::NAN.to_le_bytes());

      let column = FastValueColumn::new(Bytes::from(numbers), FastValueKind::Number).unwrap();

      assert_eq!(column.get_number(0).unwrap(), Some(2.5));
      assert_eq!(column.get_number(1).unwrap(), None);
   }

   #[test]
   fn encodes_what_it_reads() {
      let dates = FastValueColumn::new(Bytes::from(encode_date_column(&[Some(-5), None, Some(1_700_000_000_000)])), FastValueKind::Date);
      let dates = dates.unwrap();

      assert_eq!(dates.get_number(0).unwrap(), Some(-5.0));
      assert_eq!(dates.get_number(1).unwrap(), None);
      assert_eq!(dates.get_number(2).unwrap(), Some(1_700_000_000_000.0));

      let numbers = FastValueColumn::new(Bytes::from(encode_number_column(&[None, Some(2.5)])), FastValueKind::Number).unwrap();

      assert_eq!(numbers.get_number(0).unwrap(), None);
      assert_eq!(numbers.get_number(1).unwrap(), Some(2.5));

      let encoded = encode_keyword_column(&[vec!["b", "a", "b"], vec![], vec!["\u{e9}", "Z"]]);
      let keywords = FastValueColumn::new(Bytes::from(encoded.bytes), FastValueKind::Keyword).unwrap();

      assert_eq!(encoded.strings, vec!["Z", "a", "b", "\u{e9}"]);
      assert_eq!(keywords.list_keyword_ids(0).unwrap(), vec![1, 2]);
      assert!(keywords.list_keyword_ids(1).unwrap().is_empty());
      assert_eq!(keywords.list_keyword_ids(2).unwrap(), vec![0, 3]);
   }

   #[test]
   fn reads_keywords_and_checks_length() {
      let mut bytes = header(2);

      for value in [0u32, 2, 3, 1, 4, 0] {
         bytes.extend_from_slice(&value.to_le_bytes());
      }

      let column = FastValueColumn::new(Bytes::from(bytes.clone()), FastValueKind::Keyword).unwrap();

      assert_eq!(column.list_keyword_ids(0).unwrap(), vec![1, 4]);
      assert_eq!(column.list_keyword_ids(1).unwrap(), vec![0]);
      assert!(column.get_number(0).is_err());

      bytes.push(0);
      assert!(FastValueColumn::new(Bytes::from(bytes), FastValueKind::Keyword).is_err());
   }
}
