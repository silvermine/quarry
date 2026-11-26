//! Facets (docs/query.md#facets): counts of a request's candidates by the values of fast
//! fields, read from the same columns filters and tie-breaks use.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::try_join_all;
use serde::Serialize;

use crate::errors::Result;
use crate::formats::fast_values::FastValueColumn;
use crate::js_math::{js_max, js_min};
use crate::query::request::{Facet, FacetKind, FacetRange};
use crate::query::segment_state::{group_by_segment, SegmentState};

/// One facet's counts, in the response's `facets`, in request order.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FacetCounts {
   pub field: String,

   /// A keyword facet's most common values, the most common first, then by value.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub values: Option<Vec<ValueCount>>,

   /// A date or number facet's count in each requested range, in request order.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub ranges: Option<Vec<RangeCount>>,

   /// A date or number facet's lowest and highest value among the candidates; dates are
   /// milliseconds since the Unix epoch.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub min: Option<f64>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub max: Option<f64>,

   /// Candidates with no value for the field.
   pub missing: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValueCount {
   pub value: String,
   pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RangeCount {
   pub key: String,
   pub count: usize,
}

/// A segment's column for one facet, with its string table for a keyword, and the
/// candidates' ordinals in that segment.
struct SegmentColumn {
   column: Option<Arc<FastValueColumn>>,
   strings: Option<Arc<Vec<String>>>,
   ordinals: Vec<u32>,

   /// The segment, when the column holds an entry field: a document then counts the
   /// values of its matched entries, each value once.
   by_entry: Option<Arc<SegmentState>>,
}

impl SegmentColumn {
   fn list_keyword_ids(&self, column: &FastValueColumn, ordinal: u32) -> Result<Vec<u32>> {
      match &self.by_entry {
         Some(segment) => segment.list_matched_keyword_ids(column, ordinal),
         None => Ok(column.keyword_ids(ordinal)?.collect()),
      }
   }
}

/// Count each facet over the candidates, given as (segment index, ordinal) pairs, each
/// once. Every segment's columns load at once.
pub async fn count_facets(facets: &[Facet], documents: &[(usize, u32)], segments: &[Arc<SegmentState>]) -> Result<Vec<FacetCounts>> {
   if facets.is_empty() {
      return Ok(Vec::new());
   }

   let groups = group_by_segment(documents);
   let loads = facets.iter().flat_map(|facet| {
      groups.keys().map(move |&segment_index| segments[segment_index].reader.get_fast_column_with_strings(&facet.field, facet.column))
   });
   let mut loaded = try_join_all(loads).await?.into_iter();
   let mut result = Vec::with_capacity(facets.len());

   for facet in facets {
      let columns: Vec<SegmentColumn> = groups
         .iter()
         .map(|(&segment_index, positions)| {
            let (column, strings) = loaded.next().unwrap();
            let by_entry = facet.is_entry_field.then(|| Arc::clone(&segments[segment_index]));

            SegmentColumn { column, strings, ordinals: positions.iter().map(|&position| documents[position].1).collect(), by_entry }
         })
         .collect();

      result.push(match &facet.kind {
         FacetKind::Values { size } => count_values(&facet.field, *size, &columns)?,
         FacetKind::Numbers { ranges } => count_numbers(&facet.field, ranges, &columns)?,
      });
   }

   Ok(result)
}

fn count_values(field: &str, size: usize, columns: &[SegmentColumn]) -> Result<FacetCounts> {
   let mut counts: HashMap<&str, usize> = HashMap::new();
   let mut missing = 0;

   for segment_column in columns {
      let SegmentColumn { column, strings, ordinals, .. } = segment_column;
      let (Some(column), Some(strings)) = (column, strings) else {
         missing += ordinals.len();
         continue;
      };

      // Counted by string ID first, so each value is hashed once per segment.
      let mut by_id = vec![0usize; strings.len()];

      for &ordinal in ordinals {
         let mut has_value = false;

         for id in segment_column.list_keyword_ids(column, ordinal)? {
            by_id[id as usize] += 1;
            has_value = true;
         }

         missing += usize::from(!has_value);
      }

      for (id, count) in by_id.into_iter().enumerate().filter(|(_, count)| *count > 0) {
         *counts.entry(strings[id].as_str()).or_default() += count;
      }
   }

   let mut values: Vec<ValueCount> = counts.into_iter().map(|(value, count)| ValueCount { value: value.to_string(), count }).collect();

   values.sort_unstable_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
   values.truncate(size);

   Ok(FacetCounts { field: field.to_string(), values: Some(values), ranges: None, min: None, max: None, missing })
}

fn count_numbers(field: &str, ranges: &[FacetRange], columns: &[SegmentColumn]) -> Result<FacetCounts> {
   let mut counts = vec![0usize; ranges.len()];
   let mut lowest: Option<f64> = None;
   let mut highest: Option<f64> = None;
   let mut missing = 0;

   for SegmentColumn { column, ordinals, .. } in columns {
      let Some(column) = column else {
         missing += ordinals.len();
         continue;
      };

      for &ordinal in ordinals {
         let Some(value) = column.get_number(ordinal)? else {
            missing += 1;
            continue;
         };

         lowest = Some(lowest.map_or(value, |lowest| js_min(lowest, value)));
         highest = Some(highest.map_or(value, |highest| js_max(highest, value)));

         for (count, range) in counts.iter_mut().zip(ranges) {
            *count += usize::from(range.bounds.contains(value));
         }
      }
   }

   let ranges = ranges.iter().zip(counts).map(|(range, count)| RangeCount { key: range.key.clone(), count }).collect();

   Ok(FacetCounts { field: field.to_string(), values: None, ranges: Some(ranges), min: lowest, max: highest, missing })
}
