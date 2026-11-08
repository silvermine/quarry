//! Highlight positions (docs/query.md#highlights): where a returned document holds the
//! query's words, as the token positions producers sent, so the caller can mark them in
//! its own text.

use std::sync::Arc;

use futures::future::try_join_all;
use serde::Serialize;

use crate::errors::Result;
use crate::formats::document_store::Tokens;
use crate::formats::token_position::list_distinct_words;
use crate::query::phrase::{get_candidate_range, get_positioned_field, list_word_positions, OrdinalRange, PhraseCandidate};
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::{IndexSchema, Unit};

/// The positions of the query's words in one field variant of a hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Highlight {
   pub field: String,
   pub variant: String,

   /// For a child-unit field, the index within its document of the child read: the hit's
   /// best child.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub child: Option<u32>,

   /// The token positions holding a query word, ascending, each once.
   pub positions: Vec<u32>,
}

/// One highlight to read: a field variant and the units of the hit it covers.
struct HighlightRead<'a> {
   field: &'a str,
   variant: &'a str,
   child: Option<u32>,
   range: OrdinalRange,
}

/// List a hit's highlights in the given fields: for each field variant that keeps
/// positions and that the tokens name, the positions of every word. A child-unit field is
/// read for the best child only, and not at all when the hit has none.
pub async fn list_highlights(
   segment: &Arc<SegmentState>,
   ordinal: u32,
   best_child: Option<u32>,
   fields: &[String],
   tokens: &Tokens,
   schema: &IndexSchema,
) -> Result<Vec<Highlight>> {
   let candidate = PhraseCandidate { segment: segment.clone(), ordinal, child_index: best_child };
   let mut variants: Vec<&String> = tokens.keys().collect();
   let mut reads = Vec::new();

   variants.sort();

   for field in fields {
      for variant in &variants {
         let Some(text) = get_positioned_field(schema, field, variant) else {
            continue;
         };

         let is_child = text.unit == Unit::Child;

         if is_child && best_child.is_none() {
            continue;
         }

         let child = best_child.filter(|_| is_child);

         reads.push(HighlightRead { field, variant, child, range: get_candidate_range(&candidate, is_child) });
      }
   }

   let found = try_join_all(reads.iter().map(|read| async move {
      let field_variant = format!("{}.{}", read.field, read.variant);
      let words = list_distinct_words(&tokens[read.variant]);
      let lists = try_join_all(words.iter().map(|word| list_word_positions(segment, &field_variant, word.tokens(), read.range))).await?;
      let mut positions: Vec<u32> = lists.into_iter().flatten().collect();

      positions.sort_unstable();
      positions.dedup();
      Ok::<_, crate::errors::QuarryError>(positions)
   }))
   .await?;

   Ok(reads
      .into_iter()
      .zip(found)
      .filter(|(_, positions)| !positions.is_empty())
      .map(|(read, positions)| Highlight { field: read.field.to_string(), variant: read.variant.to_string(), child: read.child, positions })
      .collect())
}
