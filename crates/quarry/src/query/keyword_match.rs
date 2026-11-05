//! Keyword matching: a bonus for documents holding an exact keyword value, read from the
//! field's indexed postings (docs/ranking.md#keyword-matching).

use std::collections::HashSet;
use std::sync::Arc;

use futures::future::try_join_all;

use crate::errors::Result;
use crate::formats::lexical::term_key::{get_keyword_variant, get_term_key};
use crate::query::request::{KeywordMatch, NormalizedRequest};
use crate::query::segment_state::SegmentState;

/// A document's bonus from one keyword match clause.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeywordHit {
   pub segment_index: usize,
   pub ordinal: u32,
   pub bonus: f64,
}

/// List the eligible documents a clause finds, at most `depth`, each once.
async fn list_clause_hits(segments: &[Arc<SegmentState>], clause: &KeywordMatch, depth: usize) -> Result<Vec<KeywordHit>> {
   let variant = get_keyword_variant(&clause.field);
   let keys: Vec<u64> = clause.any_of.iter().map(|value| get_term_key(&variant, value, 0)).collect();

   let lists = try_join_all(segments.iter().enumerate().flat_map(|(segment_index, segment)| {
      keys.iter().map(move |&key| async move {
         let Some(entry) = segment.reader.find_term(key).await? else {
            return Ok::<_, crate::errors::QuarryError>(None);
         };

         Ok(Some((segment_index, segment.reader.read_posting_list(&entry).await?)))
      })
   }))
   .await?;

   let mut seen: HashSet<(usize, u32)> = HashSet::new();
   let mut hits: Vec<KeywordHit> = Vec::new();

   for (segment_index, postings) in lists.into_iter().flatten() {
      for &ordinal in postings.ordinals() {
         if hits.len() == depth {
            return Ok(hits);
         }

         if segments[segment_index].is_eligible(ordinal) && seen.insert((segment_index, ordinal)) {
            hits.push(KeywordHit { segment_index, ordinal, bonus: clause.weight });
         }
      }
   }

   Ok(hits)
}

/// List the documents every clause of the request finds.
pub async fn list_keyword_hits(segments: &[Arc<SegmentState>], request: &NormalizedRequest) -> Result<Vec<KeywordHit>> {
   let found = try_join_all(request.keyword_match.iter().map(|clause| list_clause_hits(segments, clause, request.depth))).await?;

   Ok(found.into_iter().flatten().collect())
}
