//! Word rules: which words a document must or must not hold, whatever else it scores. Each
//! rule reads its words' postings whole before retrieval starts (docs/query.md#word-rules).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::future::try_join_all;

use crate::errors::Result;
use crate::query::lexical::{get_distinct_tokens, plan_typed_terms, read_all_postings, PlannedTerm};
use crate::query::request::NormalizedRequest;
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::{IndexSchema, Unit};

async fn plan_rule(
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
   variant: &str,
   tokens: &[String],
) -> Result<Vec<(PlannedTerm, Vec<u32>)>> {
   let terms = plan_typed_terms(segments, schema, request, &request.fields, variant, tokens).await?;
   let postings = read_all_postings(&terms).await?;

   Ok(terms
      .into_iter()
      .zip(postings)
      .map(|(term, list)| {
         let segment = &segments[term.segment_index];
         let documents = list
            .ordinals()
            .iter()
            .map(|&ordinal| if term.unit == Unit::Child { segment.get_document_of_child(ordinal) } else { ordinal })
            .collect();

         (term, documents)
      })
      .collect())
}

/// Count, per segment, how many distinct tokens each document holds in any searched field.
fn count_held_tokens(held: &[(PlannedTerm, Vec<u32>)], segment_count: usize) -> Vec<HashMap<u32, u32>> {
   let mut seen: HashSet<(usize, &str, u32)> = HashSet::new();
   let mut counts = vec![HashMap::new(); segment_count];

   for (term, documents) in held {
      for &document in documents {
         if seen.insert((term.segment_index, term.token.as_str(), document)) {
            *counts[term.segment_index].entry(document).or_insert(0) += 1;
         }
      }
   }

   counts
}

async fn apply_required(
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
   variant: &str,
   tokens: &[String],
) -> Result<()> {
   let held = plan_rule(segments, schema, request, variant, tokens).await?;
   let needed = get_distinct_tokens(tokens).len() as u32;

   for (segment, counts) in segments.iter().zip(count_held_tokens(&held, segments.len())) {
      for ordinal in 0..segment.reader.entry.doc_count {
         if counts.get(&ordinal).copied().unwrap_or(0) < needed {
            segment.deny(ordinal);
         }
      }
   }

   Ok(())
}

async fn apply_excluded(
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
   variant: &str,
   tokens: &[String],
) -> Result<()> {
   for (term, documents) in plan_rule(segments, schema, request, variant, tokens).await? {
      documents.into_iter().for_each(|document| segments[term.segment_index].deny(document));
   }

   Ok(())
}

/// Limit word results to the documents holding enough of the query's words. A minimum of one
/// needs no reads, since a word result holds a word already.
async fn apply_minimum(segments: &[Arc<SegmentState>], schema: &IndexSchema, request: &NormalizedRequest) -> Result<()> {
   let Some(minimum) = &request.word_rules.minimum_should_match else {
      return Ok(());
   };

   let Some(tokens) = request.tokens.get(&minimum.variant) else {
      return Ok(());
   };

   let needed = minimum.value.resolve(get_distinct_tokens(tokens).len());

   if needed <= 1 {
      return Ok(());
   }

   let held = plan_rule(segments, schema, request, &minimum.variant, tokens).await?;

   for (segment, counts) in segments.iter().zip(count_held_tokens(&held, segments.len())) {
      segment.set_word_matches(counts.into_iter().filter(|(_, count)| *count >= needed).map(|(document, _)| document).collect());
   }

   Ok(())
}

/// Apply the request's word rules: `required` and `excluded` rule documents out of every
/// list, and the minimum limits only the word lists.
pub async fn apply_word_rules(segments: &[Arc<SegmentState>], schema: &IndexSchema, request: &NormalizedRequest) -> Result<()> {
   let rules = &request.word_rules;

   futures::try_join!(
      try_join_all(rules.required.iter().map(|(variant, tokens)| apply_required(segments, schema, request, variant, tokens))),
      try_join_all(rules.excluded.iter().map(|(variant, tokens)| apply_excluded(segments, schema, request, variant, tokens))),
      apply_minimum(segments, schema, request),
   )?;

   Ok(())
}
