//! Highlight words (docs/query.md#highlights): the IDF of each query word in each
//! highlighted field variant, and whether the word is common there, so a caller can show a
//! snippet whose marked words are all common without marks.

use std::sync::Arc;

use indexmap::IndexMap;
use serde::Serialize;

use crate::errors::Result;
use crate::query::idf::get_idf;
use crate::query::lexical::count_units;
use crate::query::match_details::list_term_entries;
use crate::query::phrase::get_positioned_field;
use crate::query::request::NormalizedRequest;
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::IndexSchema;

/// One word position of the request's tokens, as sent, in one field variant.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HighlightWord {
   pub position: usize,
   pub idf: f64,
   pub common: bool,
}

/// The highlight words of a request, by `{field}.{variant}`.
pub type HighlightWords = IndexMap<String, Vec<HighlightWord>>;

/// The IDF of one word position, and whether some unit of the field variant holds one of
/// its forms.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PositionIdf {
   idf: f64,
   is_held: bool,
}

/// A highlighted field variant's IDF of each word position of the searched tokens, as
/// indexes after rewriting.
pub struct FieldWords {
   field_variant: String,
   variant: String,
   idfs: Vec<(usize, PositionIdf)>,
}

/// Find the IDF of each word position in each highlighted field variant: that of the
/// position's rarest form that some unit holds, over every segment of the epoch, as stored.
/// A form that no unit holds would have the highest IDF of the index, so such a form
/// counts only when no unit holds a form of the position.
pub async fn plan_highlight_words(
   segments: &[Arc<SegmentState>],
   schema: &IndexSchema,
   request: &NormalizedRequest,
   fields: &[String],
) -> Result<Vec<FieldWords>> {
   let units = count_units(segments);
   let mut variants: Vec<&String> = request.tokens.keys().collect();

   variants.sort();

   let highlighted: Vec<(String, &String, f64)> = fields
      .iter()
      .flat_map(|field| variants.iter().map(move |variant| (field, *variant)))
      .filter_map(|(field, variant)| {
         let text = get_positioned_field(schema, field, variant)?;

         Some((format!("{field}.{variant}"), variant, units.get(text.unit)))
      })
      .collect();
   let looked_up = highlighted.iter().map(|(field_variant, variant, _)| (field_variant.clone(), *variant));
   let terms = list_term_entries(segments, looked_up, &request.tokens).await?;

   let found = highlighted
      .into_iter()
      .map(|(field_variant, variant, units)| {
         let held = terms.get(&field_variant);
         let get_frequency = |token: &String| held.and_then(|held| held.get(token)).map_or(0.0, |term| term.frequency);
         let idfs = request.tokens[variant]
            .iter()
            .enumerate()
            .filter(|(_, position)| !position.tokens().is_empty())
            .map(|(index, position)| {
               let frequencies: Vec<f64> = position.tokens().iter().map(get_frequency).collect();
               let is_held = frequencies.iter().any(|&frequency| frequency > 0.0);
               let counted = frequencies.into_iter().filter(|&frequency| frequency > 0.0 || !is_held);
               let idf = counted.map(|frequency| get_idf(frequency, units)).fold(0.0, f64::max);

               (index, PositionIdf { idf, is_held })
            })
            .collect();

         FieldWords { field_variant, variant: variant.clone(), idfs }
      })
      .collect();

   Ok(found)
}

/// Give each word position its index in the request as sent, from `get_typed`, and mark
/// the common words. The parts of a repaired word take the highest IDF of the held parts.
/// A word is common when its IDF is less than `share` times the highest IDF of the held
/// words of its field variant. A word that no unit holds is never common, and does not
/// count for the highest IDF.
pub fn build_highlight_words(planned: Vec<FieldWords>, share: f64, get_typed: impl Fn(&str, usize) -> usize) -> HighlightWords {
   planned
      .into_iter()
      .map(|field| {
         let mut idfs: IndexMap<usize, PositionIdf> = IndexMap::new();

         for (index, found) in field.idfs {
            let typed = idfs.entry(get_typed(&field.variant, index)).or_insert(found);

            *typed = match (typed.is_held, found.is_held) {
               (true, false) => *typed,
               (false, true) => found,
               _ => PositionIdf { idf: typed.idf.max(found.idf), is_held: typed.is_held },
            };
         }

         idfs.sort_keys();

         let most = idfs.values().filter(|found| found.is_held).map(|found| found.idf).fold(0.0, f64::max);
         let words = idfs
            .into_iter()
            .map(|(position, found)| HighlightWord { position, idf: found.idf, common: found.is_held && found.idf < share * most })
            .collect();

         (field.field_variant, words)
      })
      .collect()
}

#[cfg(test)]
mod tests {
   use super::*;

   fn plan(idfs: Vec<(usize, f64)>) -> Vec<FieldWords> {
      let idfs = idfs.into_iter().map(|(index, idf)| (index, PositionIdf { idf, is_held: true })).collect();

      vec![FieldWords { field_variant: "body.exact".to_string(), variant: "exact".to_string(), idfs }]
   }

   #[test]
   fn a_word_below_the_share_of_the_rarest_is_common() {
      let words = build_highlight_words(plan(vec![(0, 0.2), (1, 4.0), (2, 1.0)]), 0.25, |_, index| index);
      let common: Vec<bool> = words["body.exact"].iter().map(|word| word.common).collect();

      assert_eq!(common, vec![true, false, false]);
   }

   #[test]
   fn the_parts_of_a_repaired_word_give_one_position_with_the_highest_idf() {
      let words = build_highlight_words(plan(vec![(0, 0.5), (1, 3.0), (2, 2.0), (3, 0.1)]), 0.5, |_, index| [0, 1, 1, 2][index]);

      assert_eq!(
         words["body.exact"],
         vec![
            HighlightWord { position: 0, idf: 0.5, common: true },
            HighlightWord { position: 1, idf: 3.0, common: false },
            HighlightWord { position: 2, idf: 0.1, common: true },
         ]
      );
   }

   #[test]
   fn a_word_that_no_unit_holds_is_never_common_and_sets_no_bar() {
      let mut planned = plan(vec![(0, 3.1), (2, 1.0)]);

      planned[0].idfs.push((1, PositionIdf { idf: 14.5, is_held: false }));

      let words = build_highlight_words(planned, 0.5, |_, index| index);
      let common: Vec<(usize, bool)> = words["body.exact"].iter().map(|word| (word.position, word.common)).collect();

      // "ferry" (3.1) is the rarest held word, so it is not common; 1.0 is below half of it.
      assert_eq!(common, vec![(0, false), (1, false), (2, true)]);
      assert_eq!(words["body.exact"][1].idf, 14.5);
   }
}
