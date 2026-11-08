//! Facets (docs/query.md#facets): counts of a request's candidates by the values of fast
//! fields, read from the same columns filters and tie-breaks use.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use futures::future::try_join_all;
use serde::Serialize;

use crate::errors::Result;
use crate::formats::fast_values::{FastValueColumn, FastValueKind};
use crate::js_math::{js_max, js_min};
use crate::query::request::{Facet, FacetKind};
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::{FieldDefinition, IndexSchema};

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

/// A segment's column for one facet, with its string table for a keyword.
struct SegmentColumn {
   column: Option<Arc<FastValueColumn>>,
   strings: Arc<Vec<String>>,
}

fn get_kind(schema: &IndexSchema, field: &str) -> FastValueKind {
   match schema.fields.get(field) {
      Some(FieldDefinition::Date(_)) => FastValueKind::Date,
      Some(FieldDefinition::Number(_)) => FastValueKind::Number,
      _ => FastValueKind::Keyword,
   }
}

async fn load_column(segment: &SegmentState, field: &str, kind: FastValueKind) -> Result<SegmentColumn> {
   let column = segment.reader.get_fast_column(field, kind).await?;
   let strings = match (&column, kind) {
      (Some(_), FastValueKind::Keyword) => segment.reader.get_keyword_strings(field).await?,
      _ => Arc::new(Vec::new()),
   };

   Ok(SegmentColumn { column, strings })
}

/// Count each facet over the candidates, given as (segment index, ordinal) pairs, each
/// once. Every segment's columns load at once.
pub async fn count_facets(
   facets: &[Facet],
   candidates: impl Iterator<Item = (usize, u32)>,
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
) -> Result<Vec<FacetCounts>> {
   if facets.is_empty() {
      return Ok(Vec::new());
   }

   let mut by_segment: BTreeMap<usize, Vec<u32>> = BTreeMap::new();

   for (segment_index, ordinal) in candidates {
      by_segment.entry(segment_index).or_default().push(ordinal);
   }

   let loads = facets.iter().flat_map(|facet| {
      let kind = get_kind(schema, &facet.field);

      by_segment.keys().map(move |&segment_index| load_column(&segments[segment_index], &facet.field, kind))
   });
   let mut columns = try_join_all(loads).await?.into_iter();
   let mut result = Vec::with_capacity(facets.len());

   for facet in facets {
      let segment_columns: Vec<(&[u32], SegmentColumn)> =
         by_segment.values().map(|ordinals| (&ordinals[..], columns.next().unwrap())).collect();

      result.push(match &facet.kind {
         FacetKind::Values { size } => count_values(&facet.field, *size, &segment_columns)?,
         FacetKind::Numbers { .. } => count_numbers(facet, &segment_columns)?,
      });
   }

   Ok(result)
}

fn count_values(field: &str, size: usize, segment_columns: &[(&[u32], SegmentColumn)]) -> Result<FacetCounts> {
   let mut counts: HashMap<&str, usize> = HashMap::new();
   let mut missing = 0;

   for (ordinals, SegmentColumn { column, strings }) in segment_columns {
      let Some(column) = column else {
         missing += ordinals.len();
         continue;
      };

      for &ordinal in *ordinals {
         let mut has_value = false;

         for id in column.keyword_ids(ordinal)? {
            *counts.entry(strings[id as usize].as_str()).or_default() += 1;
            has_value = true;
         }

         missing += usize::from(!has_value);
      }
   }

   let mut values: Vec<ValueCount> = counts.into_iter().map(|(value, count)| ValueCount { value: value.to_string(), count }).collect();

   values.sort_unstable_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
   values.truncate(size);

   Ok(FacetCounts { field: field.to_string(), values: Some(values), ranges: None, min: None, max: None, missing })
}

fn count_numbers(facet: &Facet, segment_columns: &[(&[u32], SegmentColumn)]) -> Result<FacetCounts> {
   let FacetKind::Numbers { ranges } = &facet.kind else {
      unreachable!("count_numbers takes a date or number facet");
   };
   let mut counts = vec![0usize; ranges.len()];
   let mut lowest: Option<f64> = None;
   let mut highest: Option<f64> = None;
   let mut missing = 0;

   for (ordinals, SegmentColumn { column, .. }) in segment_columns {
      let Some(column) = column else {
         missing += ordinals.len();
         continue;
      };

      for &ordinal in *ordinals {
         let Some(value) = column.get_number(ordinal)? else {
            missing += 1;
            continue;
         };

         lowest = Some(lowest.map_or(value, |lowest| js_min(lowest, value)));
         highest = Some(highest.map_or(value, |highest| js_max(highest, value)));

         for (count, range) in counts.iter_mut().zip(ranges) {
            *count += usize::from(range.contains(value));
         }
      }
   }

   let ranges = ranges.iter().zip(counts).map(|(range, count)| RangeCount { key: range.key.clone(), count }).collect();

   Ok(FacetCounts { field: facet.field.clone(), values: None, ranges: Some(ranges), min: lowest, max: highest, missing })
}
