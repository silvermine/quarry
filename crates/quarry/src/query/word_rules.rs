//! Word rules: which words a document must or must not hold, whatever else it scores. Each
//! rule reads its words' postings whole before retrieval starts (docs/query.md#word-rules).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::future::try_join_all;

use crate::errors::Result;
use crate::formats::document_store::Tokens;
use crate::formats::token_position::{list_distinct_words, list_words_holding, TokenPosition};
use crate::query::lexical::{plan_typed_terms, read_all_postings, PlannedTerm};
use crate::query::request::NormalizedRequest;
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::{IndexSchema, Unit};

async fn plan_rule(
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
   variant: &str,
   tokens: &[TokenPosition],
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

/// Count, per segment, how many of the distinct words each document holds in any searched
/// field. Holding any alternative of a word holds the word.
fn count_held_words(held: &[(PlannedTerm, Vec<u32>)], tokens: &[TokenPosition], segment_count: usize) -> Vec<HashMap<u32, u32>> {
   let words = list_distinct_words(tokens);
   let mut seen: HashSet<(usize, usize, u32)> = HashSet::new();
   let mut counts = vec![HashMap::new(); segment_count];

   for (term, documents) in held {
      let term_words = list_words_holding(&words, &term.token);

      for &document in documents {
         for &word in &term_words {
            if seen.insert((term.segment_index, word, document)) {
               *counts[term.segment_index].entry(document).or_insert(0) += 1;
            }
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
   tokens: &[TokenPosition],
) -> Result<()> {
   let held = plan_rule(segments, schema, request, variant, tokens).await?;
   let needed = list_distinct_words(tokens).len() as u32;

   for (segment, counts) in segments.iter().zip(count_held_words(&held, tokens, segments.len())) {
      for ordinal in 0..segment.reader.entry.doc_count {
         if counts.get(&ordinal).copied().unwrap_or(0) < needed {
            segment.deny(ordinal);
         }
      }
   }

   Ok(())
}

/// Keep only the documents that hold a word in any of its forms: any token the entry lists,
/// in the variant it lists it for.
async fn apply_required_any(
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
   forms: &Tokens,
) -> Result<()> {
   let holders = list_holders(segments, schema, request, forms).await?;

   for (segment, held) in segments.iter().zip(holders) {
      for ordinal in 0..segment.reader.entry.doc_count {
         if !held.contains(&ordinal) {
            segment.deny(ordinal);
         }
      }
   }

   Ok(())
}

/// List the words of a query whose variants hold one token list each: one entry for each
/// position that holds a token in some variant, with the forms of that position by variant,
/// as an entry of `requiredAny` lists them. An empty position is no word.
pub(crate) fn list_word_forms(tokens: &Tokens) -> Vec<Tokens> {
   let count = tokens.values().map(Vec::len).max().unwrap_or(0);

   (0..count)
      .map(|index| {
         let forms = tokens.iter().filter_map(|(variant, positions)| positions.get(index).map(|position| (variant, position)));

         forms.filter(|(_, position)| !position.is_empty()).map(|(variant, position)| (variant.clone(), vec![position.clone()])).collect()
      })
      .filter(|forms: &Tokens| !forms.is_empty())
      .collect()
}

/// List, per segment, the documents that hold a word in any of its forms, in any searched
/// field or its children, as the index stores them.
async fn list_holders(
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
   forms: &Tokens,
) -> Result<Vec<HashSet<u32>>> {
   let mut holders = vec![HashSet::new(); segments.len()];

   for (variant, tokens) in forms {
      for (term, documents) in plan_rule(segments, schema, request, variant, tokens).await? {
         holders[term.segment_index].extend(documents);
      }
   }

   Ok(holders)
}

/// List, per segment, the documents that hold every word in any of its forms, each word in
/// any searched field, as the index stores them: eligibility is not checked. With no
/// words, no document qualifies.
pub(crate) async fn list_documents_holding_all(
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
   words: &[Tokens],
) -> Result<Vec<HashSet<u32>>> {
   let held = try_join_all(words.iter().map(|forms| list_holders(segments, schema, request, forms))).await?;
   let mut words = held.into_iter();
   let mut all = words.next().unwrap_or_else(|| vec![HashSet::new(); segments.len()]);

   for word in words {
      all.iter_mut().zip(&word).for_each(|(all, word)| all.retain(|document| word.contains(document)));
   }

   Ok(all)
}

async fn apply_excluded(
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
   variant: &str,
   tokens: &[TokenPosition],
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

   let needed = minimum.value.resolve(list_distinct_words(tokens).len());

   if needed <= 1 {
      return Ok(());
   }

   let held = plan_rule(segments, schema, request, &minimum.variant, tokens).await?;

   for (segment, counts) in segments.iter().zip(count_held_words(&held, tokens, segments.len())) {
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
      try_join_all(rules.required_any.iter().map(|forms| apply_required_any(segments, schema, request, forms))),
      try_join_all(rules.excluded.iter().map(|(variant, tokens)| apply_excluded(segments, schema, request, variant, tokens))),
      apply_minimum(segments, schema, request),
   )?;

   Ok(())
}
