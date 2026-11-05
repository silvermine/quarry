//! Field matching: a bonus for documents whose whole field closely matches the query as a
//! set of words, tolerating a word missing or wrong (docs/ranking.md#field-matching).

use std::collections::HashSet;
use std::sync::Arc;

use futures::future::try_join_all;

use crate::errors::Result;
use crate::formats::fast_values::{get_word_count_column, FastValueKind};
use crate::query::exact::read_ordinals_for_ranges;
use crate::query::lexical::{plan_terms, PlannedTerm};
use crate::query::posting_ranges::{get_unit_range, has_ordinal_in_range, UnitRange};
use crate::query::request::{to_field_request, FieldMatch, NormalizedRequest};
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::IndexSchema;

/// A candidate document for field matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldCandidate {
   pub segment_index: usize,
   pub ordinal: u32,
}

/// The share of words a query and a field have in common, counting both: twice the shared
/// words over the two sets' sizes.
fn get_similarity(shared: usize, query_words: usize, field_words: usize) -> f64 {
   if query_words == 0 || field_words == 0 {
      return 0.0;
   }

   (2 * shared) as f64 / (query_words + field_words) as f64
}

/// A field's bonus for a similarity: its weight at 1, scaling down to 0 at the minimum. A
/// minimum of 1 means only an exact set of words earns it, and earns all of it.
fn get_bonus(field_match: &FieldMatch, similarity: f64) -> f64 {
   if similarity < field_match.min_similarity {
      return 0.0;
   }

   if field_match.min_similarity >= 1.0 {
      return field_match.weight;
   }

   field_match.weight * (similarity - field_match.min_similarity) / (1.0 - field_match.min_similarity)
}

async fn list_shared_words(candidates: &[FieldCandidate], terms: &[PlannedTerm]) -> Result<Vec<usize>> {
   let found = try_join_all(terms.iter().map(|term| async move {
      let checks: Vec<(usize, UnitRange)> = candidates
         .iter()
         .enumerate()
         .filter(|(_, candidate)| candidate.segment_index == term.segment_index)
         .map(|(index, candidate)| (index, get_unit_range(term, candidate.ordinal)))
         .collect();

      if checks.is_empty() {
         return Ok::<_, crate::errors::QuarryError>((term, Vec::new()));
      }

      let ranges: Vec<UnitRange> = checks.iter().map(|(_, range)| *range).collect();
      let lists = read_ordinals_for_ranges(term, &ranges).await?;
      let matched = checks
         .iter()
         .filter(|(_, range)| lists.iter().any(|postings| has_ordinal_in_range(postings.ordinals(), *range)))
         .map(|(index, _)| *index)
         .collect();

      Ok((term, matched))
   }))
   .await?;

   let mut shared: Vec<HashSet<&str>> = candidates.iter().map(|_| HashSet::new()).collect();

   for (term, matched) in found {
      for index in matched {
         shared[index].insert(term.token.as_str());
      }
   }

   Ok(shared.iter().map(HashSet::len).collect())
}

/// List each candidate's total bonus across the request's field matches, in candidate order.
pub async fn list_field_match_bonuses(
   candidates: &[FieldCandidate],
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
) -> Result<Vec<f64>> {
   let mut bonuses = vec![0.0; candidates.len()];

   for field_match in &request.field_match {
      let Some(tokens) = request.tokens.get(&field_match.variant) else {
         continue;
      };

      let query_words = tokens.iter().collect::<HashSet<_>>().len();
      let terms = plan_terms(segments, schema, &to_field_request(request, field_match), &Default::default()).await?;
      let shared = list_shared_words(candidates, &terms).await?;
      let column = get_word_count_column(&field_match.field, &field_match.variant);

      for (index, candidate) in candidates.iter().enumerate() {
         let reader = &segments[candidate.segment_index].reader;

         // A segment built before the schema kept word counts earns no bonus here.
         let Some(counts) = reader.get_fast_column(&column, FastValueKind::Number).await? else {
            continue;
         };

         let field_words = counts.get_number(candidate.ordinal)?.unwrap_or(0.0) as usize;

         bonuses[index] += get_bonus(field_match, get_similarity(shared[index], query_words, field_words));
      }
   }

   Ok(bonuses)
}

#[cfg(test)]
mod tests {
   use super::*;

   fn make_match(min_similarity: f64) -> FieldMatch {
      FieldMatch { field: "f".to_string(), variant: "v".to_string(), weight: 2.0, min_similarity }
   }

   #[test]
   fn similarity_counts_both_directions() {
      assert_eq!(get_similarity(2, 2, 2), 1.0);
      assert_eq!(get_similarity(3, 3, 4), 6.0 / 7.0);
      assert_eq!(get_similarity(2, 2, 20), 4.0 / 22.0);
      assert_eq!(get_similarity(0, 0, 3), 0.0);
   }

   #[test]
   fn bonus_scales_from_the_minimum_to_the_full_weight() {
      assert_eq!(get_bonus(&make_match(0.5), 1.0), 2.0);
      assert_eq!(get_bonus(&make_match(0.5), 0.75), 1.0);
      assert_eq!(get_bonus(&make_match(0.5), 0.4), 0.0);
      assert_eq!(get_bonus(&make_match(1.0), 1.0), 2.0);
      assert_eq!(get_bonus(&make_match(1.0), 0.9), 0.0);
   }
}
