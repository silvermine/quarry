//! Exact matching: which candidates hold every exact token of the request, for the
//! `exactFirst` and `exact` match modes (docs/ranking.md#exact-matching).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::errors::Result;
use crate::formats::document_store::Tokens;
use crate::formats::lexical::postings::PostingArrays;
use crate::query::lexical::PlannedTerm;
use crate::query::posting_ranges::{get_unit_range, has_ordinal_in_range, list_overlapping_blocks, UnitRange, BLOCK_GAP_BYTES};
use futures::future::try_join_all;

/// A candidate document for the exact-match check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExactCandidate {
   pub segment_index: usize,
   pub ordinal: u32,
}

/// A (variant, token) pair, the key exact matches are grouped by.
type TokenKey<'a> = (&'a str, &'a str);

/// List each exact word as the (variant, token) keys that satisfy it: any of its
/// alternatives. An empty position is no word, so nothing needs to hold it.
fn list_required_words(exact_tokens: &Tokens) -> Vec<Vec<TokenKey<'_>>> {
   exact_tokens
      .iter()
      .flat_map(|(variant, positions)| {
         positions
            .iter()
            .filter(|position| !position.is_empty())
            .map(move |position| position.tokens().iter().map(|token| (variant.as_str(), token.as_str())).collect())
      })
      .collect()
}

async fn read_ordinals_for_ranges(term: &PlannedTerm, ranges: &[UnitRange]) -> Result<Vec<Arc<PostingArrays>>> {
   let reader = &term.segment.reader;

   if let Some(cached) = reader.get_cached_posting_list(&term.entry) {
      return Ok(vec![cached]);
   }

   if reader.is_whole_read(&term.entry) {
      return Ok(vec![reader.read_posting_list(&term.entry).await?]);
   }

   let head = reader.read_list_head(&term.entry).await?;

   let mut wanted: Vec<usize> =
      ranges.iter().flat_map(|range| list_overlapping_blocks(&head, *range)).collect::<HashSet<usize>>().into_iter().collect();

   wanted.sort_unstable();

   let blocks = reader.read_blocks(&term.entry, &head, &wanted, BLOCK_GAP_BYTES).await?;

   Ok(blocks.into_values().collect())
}

/// List the positions in `candidates` of the candidates a term's postings hold. Only the
/// posting blocks that can hold one are read.
pub(crate) async fn list_term_matches(term: &PlannedTerm, candidates: &[ExactCandidate], positions: &[usize]) -> Result<Vec<usize>> {
   let checks: Vec<(usize, UnitRange)> = positions.iter().map(|&index| (index, get_unit_range(term, candidates[index].ordinal))).collect();
   let ranges: Vec<UnitRange> = checks.iter().map(|(_, range)| *range).collect();
   let lists = read_ordinals_for_ranges(term, &ranges).await?;

   Ok(checks
      .iter()
      .filter(|(_, range)| lists.iter().any(|postings| has_ordinal_in_range(postings.ordinals(), *range)))
      .map(|(index, _)| *index)
      .collect())
}

/// Find the candidates that match exactly: those holding every word of every exact variant
/// the request sends, in that variant of some searched field. A word with alternatives needs
/// any one of them. Only the posting blocks that can hold a candidate are read.
///
/// `terms` are the exact-only request's planned terms and `exact_tokens` the exact
/// variants' tokens, by variant. Returns a flag per candidate, in candidate order.
pub async fn list_exact_matches(candidates: &[ExactCandidate], terms: &[PlannedTerm], exact_tokens: &Tokens) -> Result<Vec<bool>> {
   let words = list_required_words(exact_tokens);
   let required: HashSet<TokenKey<'_>> = words.iter().flatten().copied().collect();
   let mut covered: Vec<HashSet<TokenKey<'_>>> = candidates.iter().map(|_| HashSet::new()).collect();
   let mut by_segment: HashMap<usize, Vec<usize>> = HashMap::new();

   for (index, candidate) in candidates.iter().enumerate() {
      by_segment.entry(candidate.segment_index).or_default().push(index);
   }

   // Pair terms are derived, so they never stand for a token the searcher typed.
   let typed = terms
      .iter()
      .filter(|term| required.contains(&(term.variant.as_str(), term.token.as_str())) && by_segment.contains_key(&term.segment_index));

   let found = try_join_all(typed.map(|term| {
      let by_segment = &by_segment;

      async move {
         let positions = by_segment.get(&term.segment_index).map(Vec::as_slice).unwrap_or(&[]);

         Ok::<_, crate::errors::QuarryError>((term, list_term_matches(term, candidates, positions).await?))
      }
   }))
   .await?;

   for (term, matched) in found {
      for index in matched {
         covered[index].insert((term.variant.as_str(), term.token.as_str()));
      }
   }

   Ok(covered.iter().map(|tokens| words.iter().all(|word| word.iter().any(|key| tokens.contains(key)))).collect())
}
