//! Field collapse (docs/query.md#collapse): one result per value of a keyword field, the
//! best of each group, with a count of the documents it stands for.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use crate::errors::Result;
use crate::formats::fast_values::FastValueKind;
use crate::query::request::SortKey;
use crate::query::segment_state::SegmentState;
use crate::query::sort::{list_sort_values, SortScalar};

/// Read each document's group in a keyword field, given as (segment index, ordinal)
/// pairs, in input order: its least value, as an ascending sort reads it, so a document
/// with several values belongs to one group, or `None` when it has no value and so stands
/// alone.
pub async fn list_collapse_keys(field: &str, documents: &[(usize, u32)], segments: &[Arc<SegmentState>]) -> Result<Vec<Option<String>>> {
   let key = SortKey { field: field.to_string(), kind: FastValueKind::Keyword, descending: false };
   let values = list_sort_values(std::slice::from_ref(&key), documents, segments).await?;

   Ok(values
      .into_iter()
      .map(|mut row| match row.pop().flatten() {
         Some(SortScalar::Text(text)) => Some(text),
         _ => None,
      })
      .collect())
}

/// Keep the best item of each group, in the items' order, with the number of other items
/// its group held. `compare` orders items best first; an exact tie keeps the earlier one.
/// Items with no group each stand alone.
pub fn collapse<T>(items: Vec<T>, keys: &[Option<String>], compare: impl Fn(&T, &T) -> Ordering) -> Vec<(T, usize)> {
   // Each group's best position and size.
   let mut groups: HashMap<&str, (usize, usize)> = HashMap::new();

   for (position, key) in keys.iter().enumerate() {
      let Some(key) = key.as_deref() else {
         continue;
      };

      let group = groups.entry(key).or_insert((position, 0));

      group.1 += 1;

      if compare(&items[position], &items[group.0]) == Ordering::Less {
         group.0 = position;
      }
   }

   items
      .into_iter()
      .enumerate()
      .filter_map(|(position, item)| match keys[position].as_deref().map(|key| groups[key]) {
         None => Some((item, 0)),
         Some((best, size)) if best == position => Some((item, size - 1)),
         Some(_) => None,
      })
      .collect()
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn keeps_the_best_of_each_group_in_order() {
      let keys = [Some("x"), None, Some("x"), Some("y"), Some("x"), None].map(|key| key.map(str::to_string));
      let scores = [3, 9, 5, 1, 5, 2];
      let kept = collapse(scores.to_vec(), &keys, |a, b| b.cmp(a));

      // The two x items tied at 5 keep the earlier.
      assert_eq!(kept, vec![(9, 0), (5, 2), (1, 0), (2, 0)]);
   }
}
