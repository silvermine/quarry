//! Character spans (`BSSN`): for each token position a producer sent in a text variant
//! that keeps spans, the `[start, end]` of the text it analyzed, which highlights return
//! (docs/formats/document-store.md#spans-bssn).

use std::fmt::Write;

use bytes::Bytes;
use indexmap::IndexMap;

use crate::errors::{QuarryError, Result};
use crate::formats::byte_reader::ByteReader;
use crate::formats::byte_writer::ByteWriter;
use crate::formats::header::{read_header, write_header, Magic, HEADER_SIZE};
use crate::formats::token_position::TokenPosition;
use crate::schema::canonical_json::JsJson;

/// The span of one token position, or `None` for an empty position.
pub type Span = Option<[u32; 2]>;

/// A variant's spans, one per token position.
pub type SpanList = Vec<Span>;

/// A unit's spans: field, then variant, then the spans in position order.
pub type FieldSpans = IndexMap<String, IndexMap<String, SpanList>>;

/// Units in each span group.
pub const UNITS_PER_GROUP: usize = 128;

/// The largest start or end a span can have, so a delta between two starts fits a
/// zigzag-encoded u32.
pub const MAX_SPAN_OFFSET: u32 = i32::MAX as u32;

/// Say what is wrong with the spans of a list of tokens; `None` when the spans are right.
/// The tokens need one span for each position, `None` exactly where the position is empty.
/// `name` is what the sender calls the list.
pub fn find_span_problem(name: &str, tokens: &[TokenPosition], spans: &[Span]) -> Option<String> {
   if spans.len() != tokens.len() {
      return Some(format!("{name} has {} spans for {} token positions", spans.len(), tokens.len()));
   }

   tokens.iter().zip(spans).enumerate().find_map(|(index, (token, span))| match (token.is_empty(), span) {
      (true, Some(_)) => Some(format!("{name}[{index}] must be null, because its position is empty")),
      (false, None) => Some(format!("{name}[{index}] must be a span, because its position holds a token")),
      (false, Some([start, end])) if start > end || *end > MAX_SPAN_OFFSET => {
         Some(format!("{name}[{index}] must have start <= end, and end at most {MAX_SPAN_OFFSET}"))
      }
      _ => None,
   })
}

/// The name a span store lists a field variant under.
pub fn get_span_field_name(field: &str, variant: &str) -> String {
   format!("{field}.{variant}")
}

/// Encode one group: for each unit in order, for each listed field variant, the count of
/// its spans, then each span as its length plus one (0 for an empty position, which ends
/// there) and its start's zigzag delta from the previous start. A unit with no spans for a
/// field variant has a count of 0.
pub fn encode_span_group(units: &[Vec<Option<&SpanList>>]) -> Vec<u8> {
   let mut writer = ByteWriter::new();

   write_header(&mut writer, Magic::Spans, units.len() as u32, 0);

   for lists in units {
      for list in lists {
         let spans = list.map_or(&[][..], Vec::as_slice);
         let mut previous = 0_i64;

         writer.write_varint(spans.len() as u32);

         for span in spans {
            let Some([start, end]) = span else {
               writer.write_varint(0);
               continue;
            };
            let delta = *start as i64 - previous;

            writer.write_varint(end - start + 1);
            writer.write_varint(((delta << 1) ^ (delta >> 63)) as u32);
            previous = *start as i64;
         }
      }
   }

   writer.into_bytes()
}

/// A span group, with the byte offset of each list, found once when the group is loaded,
/// so that a highlight reads only the list it needs and not every list before that list.
#[derive(Debug, Clone)]
pub struct SpanGroup {
   bytes: Bytes,
   field_count: usize,

   /// The offset of list `unit` × `field_count` + `field`, for each list of the group.
   list_starts: Vec<u32>,
}

impl SpanGroup {
   /// Find where each list of a group starts. A group holds at most `units_per_group`
   /// units, each list takes at least one byte, and the last list ends at the end of the
   /// group, so any other group is corrupt data. The spans of a list are checked when a
   /// highlight reads them.
   pub fn parse(bytes: Bytes, field_count: usize, units_per_group: usize) -> Result<SpanGroup> {
      let corrupt = |message: &str| QuarryError::CorruptData(format!("span group: {message}"));
      let header = read_header(&bytes, Magic::Spans)?;
      let units = header.record_count as usize;
      let lists = units.saturating_mul(field_count);

      if units > units_per_group {
         return Err(corrupt(&format!("{units} units, more than the {units_per_group} of a group")));
      }

      if lists > bytes.len().saturating_sub(HEADER_SIZE) {
         return Err(corrupt("more lists than its bytes can hold"));
      }

      let mut list_starts = Vec::with_capacity(lists);
      let mut reader = ByteReader::at(&bytes, HEADER_SIZE);

      for _ in 0..lists {
         list_starts.push(reader.position() as u32);

         let count = read_count(&mut reader)?;

         for _ in 0..count {
            if reader.read_varint()? != 0 {
               reader.read_varint()?;
            }
         }
      }

      if reader.remaining() != 0 {
         return Err(corrupt("bytes after the last list"));
      }

      Ok(SpanGroup { bytes, field_count, list_starts })
   }

   /// Whether the group holds the only handle to its bytes, so that no larger buffer stays
   /// alive behind it.
   #[cfg(test)]
   pub(crate) fn is_buffer_unique(&self) -> bool {
      self.bytes.is_unique()
   }

   /// What the group takes in memory.
   pub fn byte_length(&self) -> usize {
      self.bytes.len() + (4 * self.list_starts.len())
   }

   /// Read the `field`th list of unit `unit`, calling `visit` with each span in position
   /// order. Returns the list's length, 0 when the unit has no spans for the field variant.
   fn visit_list(&self, unit: usize, field: usize, mut visit: impl FnMut(Span)) -> Result<usize> {
      let corrupt = |message: String| QuarryError::CorruptData(format!("span group: {message}"));
      let Some(&start) = self.list_starts.get(unit * self.field_count + field).filter(|_| field < self.field_count) else {
         return Err(corrupt(format!("no list {field} of unit {unit}")));
      };
      let mut reader = ByteReader::at(&self.bytes, start as usize);
      let count = read_count(&mut reader)?;
      let mut previous = 0_i64;

      for _ in 0..count {
         let length = reader.read_varint()?;
         let span = match length {
            0 => None,
            _ => {
               let zigzag = reader.read_varint()?;
               let start = previous + (((zigzag >> 1) as i64) ^ -((zigzag & 1) as i64));

               if start < 0 || start + (length as i64 - 1) > MAX_SPAN_OFFSET as i64 {
                  return Err(corrupt("a span is out of range".to_string()));
               }

               previous = start;
               Some([start as u32, start as u32 + length - 1])
            }
         };

         visit(span);
      }

      Ok(count)
   }

   /// One unit's spans for the `field`th field variant of the group, empty when it has none.
   #[cfg(test)]
   fn list_spans(&self, unit: usize, field: usize) -> Result<SpanList> {
      let mut spans = SpanList::new();

      self.visit_list(unit, field, |span| spans.push(span))?;
      Ok(spans)
   }

   /// The spans at ascending `positions` of one unit's list, or `None` when the unit has
   /// no spans for the field variant. Only the wanted spans are kept.
   pub fn pick_spans(&self, unit: usize, field: usize, positions: &[u32]) -> Result<Option<Vec<[u32; 2]>>> {
      let mut picked = Vec::with_capacity(positions.len());
      let mut wanted = positions.iter().copied().peekable();
      let mut index = 0_u32;
      let mut is_missing = false;
      let count = self.visit_list(unit, field, |span| {
         if wanted.next_if_eq(&index).is_some() {
            match span {
               Some(span) => picked.push(span),
               None => is_missing = true,
            }
         }
         index += 1;
      })?;

      if count == 0 {
         return Ok(None);
      }

      if is_missing || picked.len() != positions.len() {
         return Err(QuarryError::CorruptData("a highlighted position has no span".to_string()));
      }

      Ok(Some(picked))
   }
}

/// Read the count of a list, which cannot be more than the bytes left, as each span takes
/// at least one byte.
fn read_count(reader: &mut ByteReader<'_>) -> Result<usize> {
   let count = reader.read_varint()? as usize;

   if count > reader.remaining() {
      return Err(QuarryError::CorruptData("span group: a count runs past the end".to_string()));
   }

   Ok(count)
}

impl JsJson for Span {
   fn write_js_json(&self, out: &mut String) {
      match self {
         Some([start, end]) => {
            write!(out, "[{start},{end}]").expect("writing to a string never fails");
         }
         None => out.push_str("null"),
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn round_trips_spans_that_overlap_repeat_and_skip_positions() {
      let title: SpanList = vec![Some([0, 8]), None, Some([9, 12]), Some([9, 12]), Some([4, 6]), None];
      let body: SpanList = vec![Some([MAX_SPAN_OFFSET - 2, MAX_SPAN_OFFSET]), Some([0, 0])];
      let units = vec![vec![Some(&title), None], vec![None, Some(&body)]];
      let bytes = encode_span_group(&units);
      let group = SpanGroup::parse(Bytes::from(bytes.clone()), 2, UNITS_PER_GROUP).unwrap();

      assert_eq!(&bytes[..4], b"BSSN");
      assert_eq!(group.list_spans(0, 0).unwrap(), title);
      assert_eq!(group.list_spans(0, 1).unwrap(), SpanList::new());
      assert_eq!(group.list_spans(1, 1).unwrap(), body);
      assert_eq!(group.pick_spans(0, 0, &[2, 4]).unwrap(), Some(vec![[9, 12], [4, 6]]));
      assert_eq!(group.pick_spans(0, 1, &[0]).unwrap(), None);
      assert!(group.pick_spans(0, 0, &[1]).is_err());
      assert!(group.list_spans(2, 0).is_err());
      assert!(group.list_spans(0, 2).is_err());
      assert!(SpanGroup::parse(Bytes::from(bytes[..bytes.len() - 1].to_vec()), 2, UNITS_PER_GROUP).is_err());
      assert_eq!(group.byte_length(), bytes.len() + 16);

      let mut json = String::new();

      title.write_js_json(&mut json);
      assert_eq!(json, serde_json::to_string(&title).unwrap());
   }

   fn get_corrupt_reason(bytes: Vec<u8>, units_per_group: usize) -> String {
      match SpanGroup::parse(Bytes::from(bytes), 1, units_per_group) {
         Err(QuarryError::CorruptData(reason)) => reason,
         other => panic!("expected corrupt data, got {other:?}"),
      }
   }

   #[test]
   fn refuses_a_group_whose_header_or_length_is_damaged() {
      let title: SpanList = vec![Some([0, 8])];
      let bytes = encode_span_group(&[vec![Some(&title)], vec![None]]);
      let with_count = |count: u32| {
         let mut damaged = bytes.clone();

         damaged[8..12].copy_from_slice(&count.to_le_bytes());
         damaged
      };
      let mut longer = bytes.clone();

      longer.push(0);

      // A record count the bytes cannot hold is refused before anything is allocated.
      assert!(get_corrupt_reason(with_count(u32::MAX), usize::MAX).contains("more lists than its bytes can hold"));
      assert!(get_corrupt_reason(with_count(129), UNITS_PER_GROUP).contains("129 units, more than the 128 of a group"));
      assert!(get_corrupt_reason(longer, UNITS_PER_GROUP).contains("bytes after the last list"));
      assert!(SpanGroup::parse(Bytes::from(bytes), 1, UNITS_PER_GROUP).is_ok());
   }
}
