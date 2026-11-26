//! Keyword matching: a bonus for documents holding an exact keyword value, read from the
//! field's indexed postings (docs/ranking.md#keyword-matching).

use std::sync::Arc;

use futures::future::try_join_all;

use crate::errors::Result;
use crate::formats::lexical::postings::PostingArrays;
use crate::formats::lexical::term_key::{get_keyword_variant, get_term_key};
use crate::query::request::{KeywordMatch, NormalizedRequest};
use crate::query::segment_state::SegmentState;

/// The postings of one keyword match clause: one list for each value that a segment
/// holds, in index order. A value that many documents hold has a long list, so the
/// documents are not listed apart from it.
pub struct KeywordClause {
   pub weight: f64,
   pub lists: Vec<(usize, Arc<PostingArrays>)>,
}

async fn read_clause(segments: &[Arc<SegmentState>], clause: &KeywordMatch) -> Result<KeywordClause> {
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

   Ok(KeywordClause { weight: clause.weight, lists: lists.into_iter().flatten().collect() })
}

/// Read the postings of every clause of the request.
pub async fn list_keyword_clauses(segments: &[Arc<SegmentState>], request: &NormalizedRequest) -> Result<Vec<KeywordClause>> {
   try_join_all(request.keyword_match.iter().map(|clause| read_clause(segments, clause))).await
}
