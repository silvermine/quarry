//! Request-time sort (docs/query.md#sort): ordering by fast-field values, and the
//! `searchAfter` cursor that pages through that order.

use std::cmp::Ordering;
use std::sync::Arc;

use futures::future::try_join_all;
use serde_json::Value;

use crate::errors::Result;
use crate::query::request::SortKey;
use crate::query::segment_state::{group_by_segment, SegmentState};

/// One sort value: a date or number, or a keyword.
#[derive(Debug, Clone, PartialEq)]
pub enum SortScalar {
   Number(f64),
   Text(String),
}

impl SortScalar {
   fn compare(&self, other: &SortScalar) -> Ordering {
      match (self, other) {
         (SortScalar::Number(a), SortScalar::Number(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
         (SortScalar::Text(a), SortScalar::Text(b)) => a.cmp(b),
         (SortScalar::Number(_), SortScalar::Text(_)) => Ordering::Less,
         (SortScalar::Text(_), SortScalar::Number(_)) => Ordering::Greater,
      }
   }

   pub fn to_json(value: &Option<SortScalar>) -> Value {
      match value {
         Some(SortScalar::Number(number)) => Value::from(*number),
         Some(SortScalar::Text(text)) => Value::from(text.as_str()),
         None => Value::Null,
      }
   }
}

/// Compare two documents' sort values key by key: a missing value sorts after every
/// value in either order, and `desc` reverses the rest.
pub fn compare_sort_values(keys: &[SortKey], a: &[Option<SortScalar>], b: &[Option<SortScalar>]) -> Ordering {
   for ((key, left), right) in keys.iter().zip(a).zip(b) {
      let order = match (left, right) {
         (None, None) => Ordering::Equal,
         (None, Some(_)) => Ordering::Greater,
         (Some(_), None) => Ordering::Less,
         (Some(left), Some(right)) if key.descending => right.compare(left),
         (Some(left), Some(right)) => left.compare(right),
      };

      if order != Ordering::Equal {
         return order;
      }
   }

   Ordering::Equal
}

/// Read each document's sort values, given as (segment index, ordinal) pairs, in input
/// order. Each segment's columns load once, all segments at once. A document with several
/// keyword values sorts by its first in the key's order: the least for `asc`, the
/// greatest for `desc`.
pub async fn list_sort_values(
   keys: &[SortKey],
   documents: &[(usize, u32)],
   segments: &[Arc<SegmentState>],
) -> Result<Vec<Vec<Option<SortScalar>>>> {
   let by_segment = group_by_segment(documents);
   let loaded = try_join_all(by_segment.keys().map(|&segment_index| {
      let reader = &segments[segment_index].reader;

      try_join_all(keys.iter().map(move |key| reader.get_fast_column_with_strings(&key.field, key.kind)))
   }))
   .await?;

   let mut values: Vec<Vec<Option<SortScalar>>> = vec![Vec::new(); documents.len()];

   for ((_, positions), columns) in by_segment.iter().zip(loaded) {
      for &position in positions {
         let ordinal = documents[position].1;
         let mut row = Vec::with_capacity(keys.len());

         for (key, (column, strings)) in keys.iter().zip(&columns) {
            let Some(column) = column else {
               row.push(None);
               continue;
            };

            let value = match strings {
               Some(strings) => {
                  let texts = column.keyword_ids(ordinal)?.map(|id| strings[id as usize].as_str());
                  let first = if key.descending { texts.max() } else { texts.min() };

                  first.map(|text| SortScalar::Text(text.to_string()))
               }
               None => column.get_number(ordinal)?.map(SortScalar::Number),
            };

            row.push(value);
         }

         values[position] = row;
      }
   }

   Ok(values)
}
