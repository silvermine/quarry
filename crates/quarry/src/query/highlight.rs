//! Highlight positions (docs/query.md#highlights): where a returned document holds the
//! query's words, as the token positions producers sent, so the caller can mark them in
//! its own text.

use std::sync::Arc;

use futures::future::try_join_all;
use serde::Serialize;

use crate::errors::Result;
use crate::formats::document_store::Tokens;
use crate::formats::spans::pick_spans;
use crate::formats::token_position::list_distinct_word_indexes;
use crate::formats::token_position::TokenPosition;
use crate::manifest::segment_entry::SpansRef;
use crate::query::phrase::{get_candidate_range, get_positioned_field, list_word_positions, OrdinalRange, PhraseCandidate};
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::{IndexSchema, Unit};
use bytes::Bytes;

/// The positions of the query's words in one field variant of a hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Highlight {
   pub field: String,
   pub variant: String,

   /// For a chunk-unit field, the index within its document of the chunk read: the hit's
   /// best chunk.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub chunk: Option<u32>,

   /// The token positions holding a query word, ascending, each once.
   pub positions: Vec<u32>,

   /// For each position, the index in the request's tokens for the variant of the word
   /// found there; the lowest such index when several match.
   pub words: Vec<u32>,

   /// For each position, the token found there, as searched: in a passage only
   /// (docs/query.md#passages).
   #[serde(skip_serializing_if = "Option::is_none")]
   pub forms: Option<Vec<String>>,

   /// For each position, the `[start, end]` the producer sent, when the variant keeps spans
   /// and the unit has them.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub spans: Option<Vec<[u32; 2]>>,
}

/// A field variant to highlight: one that keeps positions and that the tokens name.
pub(crate) struct HighlightField<'a> {
   pub field: &'a str,
   pub variant: &'a str,

   /// `{field}.{variant}`, as positions are keyed.
   pub field_variant: String,
   pub is_chunk: bool,

   /// Where the unit's spans are: the store and the field variant's index in it.
   pub spans: Option<(&'a SpansRef, usize)>,
}

/// List the field variants of `fields` to highlight, in field then variant order.
pub(crate) fn list_highlight_fields<'a>(
   segment: &'a SegmentState,
   fields: &'a [String],
   tokens: &'a Tokens,
   schema: &IndexSchema,
) -> Vec<HighlightField<'a>> {
   let mut variants: Vec<&String> = tokens.keys().collect();
   let mut found = Vec::new();

   variants.sort();

   for field in fields {
      for variant in &variants {
         let Some(text) = get_positioned_field(schema, field, variant) else {
            continue;
         };

         let is_chunk = text.unit == Unit::Chunk;
         let entry = &segment.reader.entry;
         let store = if is_chunk { entry.chunk_spans.as_ref() } else { entry.spans.as_ref() };
         let spans = store.and_then(|store| store.get_field_index(field, variant).map(|index| (store, index)));

         found.push(HighlightField { field, variant, field_variant: format!("{field}.{variant}"), is_chunk, spans });
      }
   }

   found
}

/// Build a unit's highlight in a field variant from its matches: (position, index of the
/// word in `request`, index of the form in the word's alternatives). A position that
/// several words hold keeps the lowest word, then its first form. With `with_forms`, the
/// highlight gives the form found at each position. `group` is the unit's span group, when
/// the field variant keeps spans. `None` when the unit holds no word there.
pub(crate) fn build_highlight(
   field: &HighlightField<'_>,
   chunk: Option<u32>,
   mut matches: Vec<(u32, u32, usize)>,
   request: &[TokenPosition],
   with_forms: bool,
   group: Option<(&Bytes, u32)>,
) -> Result<Option<Highlight>> {
   if matches.is_empty() {
      return Ok(None);
   }

   matches.sort_unstable();
   matches.dedup_by_key(|(position, _, _)| *position);

   let positions: Vec<u32> = matches.iter().map(|(position, _, _)| *position).collect();
   let words: Vec<u32> = matches.iter().map(|(_, word, _)| *word).collect();
   let forms = with_forms.then(|| matches.iter().map(|&(_, word, form)| request[word as usize].tokens()[form].clone()).collect());
   let spans = match (field.spans, group) {
      (Some((store, index)), Some((group, unit))) => {
         pick_spans(group, store.fields.len(), (unit % store.units_per_group) as usize, index, &positions)?
      }
      _ => None,
   };

   Ok(Some(Highlight { field: field.field.to_string(), variant: field.variant.to_string(), chunk, positions, words, forms, spans }))
}

/// List a hit's highlights in the given fields: for each field variant that keeps
/// positions and that the tokens name, the positions of every word. A chunk-unit field is
/// read for the best chunk only, and not at all when the hit has none.
pub async fn list_highlights(
   segment: &Arc<SegmentState>,
   ordinal: u32,
   best_chunk: Option<u32>,
   fields: &[String],
   tokens: &Tokens,
   schema: &IndexSchema,
) -> Result<Vec<Highlight>> {
   let candidate = PhraseCandidate { segment: segment.clone(), ordinal, chunk_index: best_chunk };
   let reads: Vec<(HighlightField<'_>, OrdinalRange)> = list_highlight_fields(segment, fields, tokens, schema)
      .into_iter()
      .filter(|field| !field.is_chunk || best_chunk.is_some())
      .map(|field| {
         let range = get_candidate_range(&candidate, field.is_chunk);

         (field, range)
      })
      .collect();

   let found = try_join_all(reads.iter().map(|(field, range)| async move {
      let request = &tokens[field.variant];
      let words = list_distinct_word_indexes(request);
      let positions =
         try_join_all(words.iter().map(|&word| list_word_positions(segment, &field.field_variant, request[word].tokens(), *range)));
      let group = async {
         match field.spans {
            Some((store, _)) => segment.reader.get_span_group(store, range.start()).await.map(Some),
            None => Ok(None),
         }
      };
      let (lists, group) = futures::try_join!(positions, group)?;
      let matches: Vec<(u32, u32, usize)> = words
         .iter()
         .zip(lists)
         .flat_map(|(&word, positions)| positions.into_iter().map(move |position| (position, word as u32, 0)))
         .collect();
      let chunk = best_chunk.filter(|_| field.is_chunk);

      build_highlight(field, chunk, matches, request, false, group.as_deref().map(|group| (group, range.start())))
   }))
   .await?;

   Ok(found.into_iter().flatten().collect())
}
