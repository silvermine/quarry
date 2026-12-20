//! Index-wide statistics counted by streaming over a batch, so a base can be written as
//! several segments that all score with the statistics of the whole batch, holding only
//! one segment's documents at a time (docs/builder.md#bounded-memory).

use std::cmp::Ordering;
use std::collections::HashSet;

use async_trait::async_trait;
use hashbrown::HashMap;
use serde::{Deserialize, Serialize};

use crate::build::segment_writer::{CorpusStatistics, CorpusTerm, PairWords, SegmentDocument, Tokens};
use crate::errors::Result;
use crate::formats::lexical::pairs::{choose_common_words_by_frequency, compare_utf16, list_text_pairs};
use crate::formats::token_position::{get_field_length, list_distinct_tokens, TokenPosition};
use crate::schema::index_schema::{list_pair_variants, FieldDefinition, IndexSchema, Unit};

#[derive(Debug, Clone, Copy, Default)]
struct LengthTotals {
   tokens: u64,
   units: u64,
}

/// A counter's counts as JSON, so a rebuild split into tasks can store partial counts and
/// sum them (docs/builder.md#rebuild-modes). Entries are sorted, so equal counts
/// serialize alike.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CounterState {
   pub document_count: u64,
   #[serde(alias = "childCount")]
   pub chunk_count: u64,
   pub lengths: Vec<(String, u64, u64)>,
   pub frequencies: Vec<(String, Vec<(String, u32)>)>,

   /// Vector rows by vector field.
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub vector_rows: Option<Vec<(String, u64)>>,
}

fn compare_keys<A: AsRef<str>, B: AsRef<str>>(a: &A, b: &B) -> Ordering {
   compare_utf16(a.as_ref(), b.as_ref())
}

/// Index-wide statistics counted by streaming over a batch.
#[derive(Debug, Clone)]
pub struct CorpusCounter {
   pub document_count: u64,
   pub chunk_count: u64,
   schema: IndexSchema,
   lengths: HashMap<String, LengthTotals>,
   frequencies: HashMap<String, HashMap<Box<str>, u32>>,
   vector_rows: HashMap<String, u64>,
}

/// Count a document's rows in a vector field: whether it has the vector, for a
/// document-unit field, or how many of its chunks have it. A merge's documents have
/// their rows encoded instead of as vectors.
pub(crate) fn count_vector_rows(document: &SegmentDocument, field_name: &str, unit: Unit) -> u64 {
   match unit {
      Unit::Document => u64::from(document.vectors.contains_key(field_name) || document.vector_rows.contains_key(field_name)),
      Unit::Chunk => {
         document.chunks.iter().filter(|chunk| chunk.vectors.contains_key(field_name) || chunk.vector_rows.contains_key(field_name)).count()
            as u64
      }
   }
}

impl CorpusCounter {
   pub fn new(schema: &IndexSchema) -> CorpusCounter {
      CorpusCounter {
         document_count: 0,
         chunk_count: 0,
         schema: schema.clone(),
         lengths: HashMap::new(),
         frequencies: HashMap::new(),
         vector_rows: HashMap::new(),
      }
   }

   /// Rebuild a counter from stored counts.
   pub fn from_state(schema: &IndexSchema, state: &CounterState) -> CorpusCounter {
      let mut counter = CorpusCounter::new(schema);

      counter.merge(state);
      counter
   }

   /// Add another counter's counts to this one's. Counts are sums, so merging partial
   /// counts in any order gives the counts of the whole batch.
   pub fn merge(&mut self, state: &CounterState) {
      self.document_count += state.document_count;
      self.chunk_count += state.chunk_count;

      for (field_variant, tokens, units) in &state.lengths {
         let totals = self.lengths.entry_ref(field_variant.as_str()).or_default();

         totals.tokens += tokens;
         totals.units += units;
      }

      for (field_name, rows) in state.vector_rows.iter().flatten() {
         *self.vector_rows.entry_ref(field_name.as_str()).or_default() += rows;
      }

      for (field_variant, entries) in &state.frequencies {
         let frequencies = self.frequencies.entry_ref(field_variant.as_str()).or_default();

         for (token, frequency) in entries {
            add_frequency(frequencies, token, *frequency);
         }
      }
   }

   /// Get the counts as JSON-ready state, sorted.
   pub fn to_state(&self) -> CounterState {
      let mut lengths: Vec<(String, u64, u64)> =
         self.lengths.iter().map(|(key, totals)| (key.clone(), totals.tokens, totals.units)).collect();
      let mut frequencies: Vec<(String, Vec<(String, u32)>)> = self
         .frequencies
         .iter()
         .map(|(key, map)| {
            let mut entries: Vec<(String, u32)> = map.iter().map(|(token, &count)| (token.to_string(), count)).collect();

            entries.sort_by(|a, b| compare_keys(&a.0, &b.0));
            (key.clone(), entries)
         })
         .collect();
      let mut vector_rows: Vec<(String, u64)> = self.vector_rows.iter().map(|(key, &rows)| (key.clone(), rows)).collect();

      lengths.sort_by(|a, b| compare_keys(&a.0, &b.0));
      frequencies.sort_by(|a, b| compare_keys(&a.0, &b.0));
      vector_rows.sort_by(|a, b| compare_keys(&a.0, &b.0));

      CounterState {
         document_count: self.document_count,
         chunk_count: self.chunk_count,
         lengths,
         frequencies,
         vector_rows: Some(vector_rows),
      }
   }

   /// Count one document's units, lengths, and sent-variant document frequencies.
   pub fn add_sources(&mut self, document: &SegmentDocument) {
      self.document_count += 1;
      self.chunk_count += document.chunks.len() as u64;

      let CorpusCounter { schema, lengths, frequencies, vector_rows, .. } = self;

      for_each_unit(schema, document, |field_variant, tokens, source| {
         if source.is_none() {
            count(lengths, frequencies, field_variant, tokens);
         }
      });

      for (field_name, field) in &schema.fields {
         let Some(field) = field.as_vector() else {
            continue;
         };
         *vector_rows.entry_ref(field_name.as_str()).or_default() += count_vector_rows(document, field_name, field.unit);
      }
   }

   /// Count one document's pair-variant frequencies and lengths, once the common words
   /// are known.
   pub fn add_pairs(&mut self, document: &SegmentDocument, pair_words: &PairWords) {
      let CorpusCounter { schema, lengths, frequencies, .. } = self;
      let commons: std::collections::HashMap<&str, HashSet<String>> =
         pair_words.iter().map(|(key, words)| (key.as_str(), words.iter().cloned().collect())).collect();
      let empty = HashSet::new();

      for_each_unit(schema, document, |field_variant, _tokens, source| {
         if let Some((source_tokens, max_empty_between)) = source {
            let pairs = list_text_pairs(source_tokens, commons.get(field_variant).unwrap_or(&empty), max_empty_between);

            count(lengths, frequencies, field_variant, &pairs);
         }
      });
   }

   /// Choose each pair variant's common words from the counted source frequencies.
   pub fn get_pair_words(&self) -> PairWords {
      let mut result = PairWords::new();
      let empty = HashMap::new();

      for (field_name, field) in &self.schema.fields {
         let Some(field) = field.as_text() else {
            continue;
         };

         for (variant, source) in list_pair_variants(field) {
            let config = &field.variants[&variant];
            let units = if field.unit == Unit::Chunk { self.chunk_count } else { self.document_count };
            let frequencies = self.frequencies.get(format!("{field_name}.{source}").as_str()).unwrap_or(&empty);
            let words = choose_common_words_by_frequency(
               frequencies.iter().map(|(token, count)| (&**token, count)),
               units as usize,
               config.common_share,
               config.max_common_words as usize,
            );

            result.insert(format!("{field_name}.{variant}"), words);
         }
      }

      result
   }

   /// Get the counts as corpus statistics whose frequencies are totals for the batch. A
   /// segment asks only for its own terms, looked up by token, so the statistics hold no
   /// copy of the corpus's vocabulary.
   pub fn to_statistics(&self) -> &dyn CorpusStatistics {
      self
   }
}

fn add_frequency(frequencies: &mut HashMap<Box<str>, u32>, token: &str, count: u32) {
   match frequencies.get_mut(token) {
      Some(frequency) => *frequency += count,
      None => {
         frequencies.insert(token.into(), count);
      }
   }
}

fn count(
   lengths: &mut HashMap<String, LengthTotals>,
   frequencies: &mut HashMap<String, HashMap<Box<str>, u32>>,
   field_variant: &str,
   positions: &[TokenPosition],
) {
   let length = get_field_length(positions);

   if length == 0 {
      return;
   }

   let totals = lengths.entry_ref(field_variant).or_default();

   totals.tokens += length as u64;
   totals.units += 1;

   let frequencies = frequencies.entry_ref(field_variant).or_default();

   for token in list_distinct_tokens(positions) {
      add_frequency(frequencies, token, 1);
   }
}

/// Visit each text unit's variants: the variant, its tokens, and for a pair variant its
/// source variant's tokens with the most empty positions that a pair crosses.
fn for_each_unit(
   schema: &IndexSchema,
   document: &SegmentDocument,
   mut visit: impl FnMut(&str, &[TokenPosition], Option<(&[TokenPosition], usize)>),
) {
   for (field_name, field) in &schema.fields {
      let FieldDefinition::Text(field) = field else {
         continue;
      };
      let texts: Vec<Option<&Tokens>> = match field.unit {
         Unit::Document => vec![document.text.get(field_name)],
         Unit::Chunk => document.chunks.iter().map(|chunk| chunk.text.get(field_name)).collect(),
      };
      let names: Vec<String> = field.variants.keys().map(|variant| format!("{field_name}.{variant}")).collect();

      for text in texts {
         for ((variant, config), field_variant) in field.variants.iter().zip(&names) {
            let get = |name: &str| text.and_then(|tokens| tokens.get(name)).map(Vec::as_slice).unwrap_or(&[]);
            let source = config.pairs_of.as_deref().map(|source| (get(source), config.max_empty_between as usize));

            visit(field_variant, get(variant), source);
         }
      }
   }
}

#[async_trait]
impl CorpusStatistics for CorpusCounter {
   fn document_count(&self) -> u64 {
      self.document_count
   }

   fn chunk_count(&self) -> u64 {
      self.chunk_count
   }

   fn get_average_length(&self, field_variant: &str) -> Option<f64> {
      self.lengths.get(field_variant).filter(|totals| totals.units > 0).map(|totals| totals.tokens as f64 / totals.units as f64)
   }

   async fn get_document_frequencies(&self, terms: &[CorpusTerm<'_>]) -> Result<Vec<u64>> {
      Ok(terms
         .iter()
         .map(|term| {
            self
               .frequencies
               .get(term.field_variant)
               .and_then(|frequencies| frequencies.get(term.token))
               .map_or(0, |&count| u64::from(count))
         })
         .collect())
   }

   fn get_vector_rows(&self, field_name: &str) -> Option<u64> {
      Some(self.vector_rows.get(field_name).copied().unwrap_or(0))
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::schema::index_schema::parse_index_schema;
   use indexmap::IndexMap;

   fn document(tokens: &[&str]) -> SegmentDocument {
      let mut text = Tokens::new();

      text.insert("plain".to_string(), tokens.iter().map(|token| TokenPosition::from(*token)).collect());

      SegmentDocument { id: "d".to_string(), text: IndexMap::from([("body".to_string(), text)]), ..SegmentDocument::default() }
   }

   #[test]
   fn alternatives_count_once_toward_length_and_each_toward_frequency() {
      let schema =
         parse_index_schema(serde_json::json!({ "fields": { "body": { "kind": "text", "variants": { "plain": { "weight": 1 } } } } }))
            .unwrap();
      let mut counter = CorpusCounter::new(&schema);
      let mut text = Tokens::new();

      text.insert("plain".to_string(), serde_json::from_value(serde_json::json!([["run", "ran"], "fast"])).unwrap());
      counter.add_sources(&SegmentDocument {
         id: "d".to_string(),
         text: IndexMap::from([("body".to_string(), text)]),
         ..SegmentDocument::default()
      });

      assert_eq!(counter.get_average_length("body.plain"), Some(2.0));
      assert_eq!(counter.frequencies["body.plain"].get("ran"), Some(&1));
   }

   #[test]
   fn counts_merge_and_choose_pair_words() {
      let schema = parse_index_schema(serde_json::json!({
         "fields": {
            "body": {
               "kind": "text",
               "variants": { "plain": { "weight": 1 }, "pair": { "weight": 1, "pairsOf": "plain", "commonShare": 0.5 } },
            },
         },
      }))
      .unwrap();
      let mut first = CorpusCounter::new(&schema);
      let mut second = CorpusCounter::new(&schema);

      first.add_sources(&document(&["the", "cat", "the"]));
      second.add_sources(&document(&["the", "dog"]));
      second.add_sources(&document(&["a"]));
      first.merge(&second.to_state());

      assert_eq!(first.document_count, 3);
      assert_eq!(first.get_average_length("body.plain"), Some(2.0));
      assert_eq!(first.get_pair_words()["body.pair"], vec!["the".to_string()]);

      let pair_words = first.get_pair_words();

      first.add_pairs(&document(&["the", "cat"]), &pair_words);
      assert_eq!(first.get_average_length("body.pair"), Some(1.0));

      let state = first.to_state();

      assert_eq!(CorpusCounter::from_state(&schema, &state).to_state(), state);
   }

   #[test]
   fn reads_the_stored_counts_that_a_task_before_0_9_wrote() {
      let state: CounterState =
         serde_json::from_value(serde_json::json!({ "documentCount": 2, "childCount": 5, "lengths": [], "frequencies": [] })).unwrap();

      assert_eq!((state.document_count, state.chunk_count), (2, 5));
      assert_eq!(serde_json::to_value(&state).unwrap()["chunkCount"], 5);
   }
}
