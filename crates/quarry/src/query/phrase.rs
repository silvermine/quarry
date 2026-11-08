//! Phrase rescoring: the adjacent and proximity bonuses from token positions for
//! candidates in the phrase window (docs/ranking.md#phrase-rescore).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use futures::future::{try_join, try_join_all};

use crate::errors::{QuarryError, Result};
use crate::formats::document_store::Tokens;
use crate::formats::lexical::dictionary::DictionaryEntry;
use crate::formats::lexical::postings::{BlockedListHead, POSTINGS_PER_BLOCK};
use crate::formats::lexical::term_key::get_term_key;
use crate::formats::token_position::{list_distinct_words, TokenPosition};
use crate::js_math::{js_max, js_min};
use crate::query::idf::get_idf;
use crate::query::request::NormalizedRequest;
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::{FieldDefinition, IndexSchema, PhraseMode, TextField, Unit};
use crate::synonyms::expand::SynonymTerm;

/// A phrase candidate: a document in the rescore window.
#[derive(Clone)]
pub struct PhraseCandidate {
   pub segment: Arc<SegmentState>,
   pub ordinal: u32,

   /// The document's best child: when set, phrase matching reads only that child, where
   /// the query's words matched best (docs/ranking.md#phrase-rescore).
   pub child_index: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhrasePair {
   pub variant: String,
   /// The first word's alternatives.
   pub first: Vec<String>,

   /// The second word's alternatives.
   pub second: Vec<String>,

   /// Whether the second word directly follows the first in the query.
   pub is_query_adjacent: bool,
}

/// A half-open range of unit ordinals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OrdinalRange {
   start: u32,
   end: u32,
}

/// One unit's positions: an entry of a cached position group.
#[derive(Clone)]
struct UnitPositions {
   group: Arc<Vec<Vec<u32>>>,
   index: usize,
}

impl UnitPositions {
   fn as_slice(&self) -> &[u32] {
      &self.group[self.index]
   }
}

/// A term's positions by unit ordinal.
type PositionsByUnit = BTreeMap<u32, UnitPositions>;

struct TokenRead {
   entry: DictionaryEntry,
   positions: PositionsByUnit,
}

/// In proximity mode, queries with more distinct tokens pair only nearby ones.
const MAX_ALL_PAIRS_TOKENS: usize = 8;

/// Position groups or posting blocks of one list separated by at most this many bytes
/// share one read.
const PREFETCH_GAP_BYTES: u64 = 4096;

pub(crate) fn get_candidate_range(candidate: &PhraseCandidate, is_child: bool) -> OrdinalRange {
   if !is_child {
      return OrdinalRange { start: candidate.ordinal, end: candidate.ordinal + 1 };
   }

   let range = candidate.segment.get_child_range(candidate.ordinal);

   match candidate.child_index {
      None => OrdinalRange { start: range.start, end: range.end },
      Some(child) => OrdinalRange { start: range.start + child, end: range.start + child + 1 },
   }
}

/// The text field `name` when it has positions for `variant`.
pub(crate) fn get_positioned_field<'a>(schema: &'a IndexSchema, name: &str, variant: &str) -> Option<&'a TextField> {
   schema
      .fields
      .get(name)
      .and_then(FieldDefinition::as_text)
      .filter(|field| field.variants.get(variant).is_some_and(|config| config.positions))
}

/// The request's tokens for phrase rescoring: with one-word synonyms joined when phrase
/// rescoring is on.
pub fn list_phrase_tokens<'a>(request: &'a NormalizedRequest, synonym_terms: &HashMap<String, Vec<SynonymTerm>>) -> Cow<'a, Tokens> {
   if request.phrase.enabled {
      return join_synonym_tokens(request, synonym_terms);
   }

   Cow::Borrowed(&request.tokens)
}

/// Add each one-word synonym to the positions of the word it stands for, so a phrase can
/// match through it. A synonym of several words has no one position to join.
pub fn join_synonym_tokens<'a>(request: &'a NormalizedRequest, synonym_terms: &HashMap<String, Vec<SynonymTerm>>) -> Cow<'a, Tokens> {
   if synonym_terms.is_empty() {
      return Cow::Borrowed(&request.tokens);
   }

   let with_synonym = |variant: &str, position: &TokenPosition| -> TokenPosition {
      let terms = synonym_terms.get(variant).map(Vec::as_slice).unwrap_or(&[]);
      let joining = terms.iter().filter(|term| {
         term.sequence.len() == 1
            && matches!(term.origin.as_slice(), [origin] if origin.tokens().iter().any(|token| position.tokens().contains(token)))
      });
      let tokens: Vec<String> = position.tokens().iter().cloned().chain(joining.map(|term| term.token.clone())).collect();

      TokenPosition::from_generated(tokens).unwrap_or_else(|| position.clone())
   };

   Cow::Owned(
      request
         .tokens
         .iter()
         .map(|(variant, positions)| (variant.clone(), positions.iter().map(|position| with_synonym(variant, position)).collect()))
         .collect(),
   )
}

/// List the adjacent word pairs of every variant that has positions in at least one
/// searched field and two or more query words, in variant order then word order.
pub fn list_phrase_pairs(schema: &IndexSchema, request: &NormalizedRequest, phrase_tokens: &Tokens) -> Vec<PhrasePair> {
   let mut pairs = Vec::new();

   let is_positioned = |variant: &str| request.fields.iter().any(|name| get_positioned_field(schema, name, variant).is_some());

   let mut variants: Vec<&String> = phrase_tokens.keys().collect();

   variants.sort();

   for variant in variants {
      let tokens = &phrase_tokens[variant.as_str()];

      if !is_positioned(variant) {
         continue;
      }

      if request.phrase.mode == PhraseMode::Proximity {
         pairs.extend(list_proximity_pairs(variant, tokens));
         continue;
      }

      for window in tokens.windows(2) {
         pairs.push(PhrasePair {
            variant: variant.clone(),
            first: window[0].tokens().to_vec(),
            second: window[1].tokens().to_vec(),
            is_query_adjacent: true,
         });
      }
   }

   pairs
}

/// List the blocks of a blocked list that can hold units in an ordinal range: binary
/// search the first whose last ordinal reaches the range, then take blocks until one
/// starts past it.
fn list_blocks_in_range(head: &BlockedListHead, start: u32, end: u32) -> Vec<usize> {
   let mut blocks = Vec::new();
   let mut low = 0;
   let mut high = head.skips.len();

   while low < high {
      let middle = (low + high) >> 1;

      if head.skips[middle].last_ordinal < start {
         low = middle + 1;
      } else {
         high = middle;
      }
   }

   for block_index in low..head.skips.len() {
      let first_ordinal = if block_index == 0 { 0 } else { head.skips[block_index - 1].last_ordinal as u64 + 1 };

      if first_ordinal >= end as u64 {
         break;
      }
      blocks.push(block_index);
   }

   blocks
}

/// One term list a window's phrase bonuses read, with every unit range they read in it.
struct WantedList {
   entry: DictionaryEntry,
   ranges: Vec<OrdinalRange>,
}

/// List, per segment, every term list and unit range a window's phrase bonuses read.
/// Terms are looked up once per segment, not once per candidate.
async fn list_phrase_reads(
   candidates: &[PhraseCandidate],
   pairs: &[PhrasePair],
   schema: &IndexSchema,
   request: &NormalizedRequest,
) -> Result<Vec<(Arc<SegmentState>, Vec<WantedList>)>> {
   let mut by_segment: Vec<(Arc<SegmentState>, Vec<&PhraseCandidate>)> = Vec::new();
   let mut lookups: Vec<(String, bool, &str)> = Vec::new();

   for candidate in candidates {
      match by_segment.iter_mut().find(|(segment, _)| Arc::ptr_eq(segment, &candidate.segment)) {
         Some((_, members)) => members.push(candidate),
         None => by_segment.push((candidate.segment.clone(), vec![candidate])),
      }
   }

   for pair in pairs {
      for name in &request.fields {
         let Some(field) = get_positioned_field(schema, name, &pair.variant) else {
            continue;
         };

         for token in pair.first.iter().chain(&pair.second) {
            lookups.push((format!("{}.{}", name, pair.variant), field.unit == Unit::Child, token));
         }
      }
   }

   let lookups = &lookups;

   try_join_all(by_segment.into_iter().map(|(segment, members)| async move {
      let entries =
         try_join_all(lookups.iter().map(|(field_variant, _, token)| segment.reader.find_term(get_term_key(field_variant, token, 0))))
            .await?;

      // Lookups decode a fresh entry each time, so lists are keyed by where they live.
      let mut wanted: Vec<WantedList> = Vec::new();
      let mut by_location: HashMap<(u16, u32), usize> = HashMap::new();

      for ((_, is_child, _), entry) in lookups.iter().zip(entries) {
         let Some(entry) = entry else {
            continue;
         };

         let index = *by_location.entry((entry.posting_file, entry.posting_offset)).or_insert_with(|| {
            wanted.push(WantedList { entry, ranges: Vec::new() });
            wanted.len() - 1
         });

         for member in &members {
            wanted[index].ranges.push(get_candidate_range(member, *is_child));
         }
      }

      Ok::<_, QuarryError>((segment, wanted))
   }))
   .await
}

/// List proximity pairs: every pair of distinct words, or, for long queries, the pairs of
/// distinct words at most three apart in the query, so cost stays linear in query length.
fn list_proximity_pairs(variant: &str, tokens: &[TokenPosition]) -> Vec<PhrasePair> {
   let distinct = list_distinct_words(tokens);
   let max_gap = if distinct.len() > MAX_ALL_PAIRS_TOKENS { 3 } else { distinct.len() };
   let is_adjacent = |first: &TokenPosition, second: &TokenPosition| {
      tokens.windows(2).any(|window| window[0].is_same_word(first) && window[1].is_same_word(second))
   };

   let mut pairs = Vec::new();

   for i in 0..distinct.len() {
      for j in (i + 1)..distinct.len().min(i + max_gap + 1) {
         pairs.push(PhrasePair {
            variant: variant.to_string(),
            first: distinct[i].tokens().to_vec(),
            second: distinct[j].tokens().to_vec(),
            is_query_adjacent: is_adjacent(distinct[i], distinct[j]),
         });
      }
   }

   pairs
}

/// Get the cheapest co-occurrence cost of two tokens within one unit: the forward gap
/// minus one when the second follows the first, or the gap itself when it precedes it, so
/// an exact in-order neighbor costs 0 and a swapped neighbor costs 1. Two tokens at one
/// position are not in order, so they cost the same as swapped neighbors.
fn get_pair_cost(first: &[u32], second: &[u32]) -> f64 {
   let mut best = f64::INFINITY;
   let mut j = 0;

   for &position in first {
      while j < second.len() && second[j] < position {
         j += 1;
      }

      let is_shared = second.get(j) == Some(&position);
      let following = if is_shared { j + 1 } else { j };

      if is_shared {
         best = js_min(best, 1.0);
      }

      if let Some(&next) = second.get(following) {
         best = js_min(best, (next as f64) - (position as f64) - 1.0);
      }

      if j > 0 {
         best = js_min(best, (position as f64) - (second[j - 1] as f64));
      }
   }

   best
}

fn get_best_unit_cost(first: &PositionsByUnit, second: &PositionsByUnit) -> f64 {
   let mut best = f64::INFINITY;

   for (unit, positions) in first {
      if let Some(other) = second.get(unit) {
         best = js_min(best, get_pair_cost(positions.as_slice(), other.as_slice()));
      }
   }

   best
}

fn get_token_key(field_variant: &str, token: &str) -> String {
   format!("{field_variant}\u{0}{token}")
}

/// Merge the positions of a word's alternatives, unit by unit: sorted, and with a position
/// that holds several of them listed once.
fn merge_positions(reads: &[&PositionsByUnit]) -> PositionsByUnit {
   let mut units: BTreeMap<u32, Vec<u32>> = BTreeMap::new();

   for read in reads {
      for (unit, positions) in read.iter() {
         units.entry(*unit).or_default().extend_from_slice(positions.as_slice());
      }
   }

   let ordinals: Vec<u32> = units.keys().copied().collect();
   let group: Arc<Vec<Vec<u32>>> = Arc::new(
      units
         .into_values()
         .map(|mut positions| {
            positions.sort_unstable();
            positions.dedup();
            positions
         })
         .collect(),
   );

   ordinals.into_iter().enumerate().map(|(index, unit)| (unit, UnitPositions { group: group.clone(), index })).collect()
}

/// A word's positions in one field variant, and the document frequency of its most common
/// alternative there, which is what the word's weight rests on.
struct WordRead<'a> {
   positions: Cow<'a, PositionsByUnit>,
   document_frequency: u32,
}

/// Gather a word from its alternatives' reads, or `None` when the field holds none of them.
fn get_word_read<'a>(tokens: &[String], field_variant: &str, reads: &HashMap<&str, &'a TokenRead>) -> Option<WordRead<'a>> {
   let held: Vec<&TokenRead> = tokens.iter().filter_map(|token| reads.get(get_token_key(field_variant, token).as_str()).copied()).collect();
   let document_frequency = held.iter().map(|read| read.entry.document_frequency).max()?;
   let positions = match held.as_slice() {
      [only] => Cow::Borrowed(&only.positions),
      _ => Cow::Owned(merge_positions(&held.iter().map(|read| &read.positions).collect::<Vec<_>>())),
   };

   Some(WordRead { positions, document_frequency })
}

#[derive(Clone, Copy)]
struct PairScore {
   weight: f64,
   proximity: f64,
   is_in_order: bool,
}

/// Compute a candidate's proximity bonus (proximity mode): each pair of query tokens
/// scores 1/(1 + cost) for its cheapest co-occurrence in either order, below
/// `phrase.maxGap`, weighted by the pair's summed IDF; `phrase.inOrderShare` of the bonus
/// instead rewards query neighbors that appear as exact in-order neighbors.
///
/// Returns the bonus to add to the fused score.
pub async fn get_proximity_bonus(
   candidate: &PhraseCandidate,
   pairs: &[PhrasePair],
   schema: &IndexSchema,
   request: &NormalizedRequest,
) -> Result<f64> {
   let segment = &candidate.segment;
   let doc_count = segment.reader.entry.doc_count;
   let child_count = if doc_count > 0 { segment.get_child_range(doc_count - 1).end } else { 0 };

   // Pairs share tokens, so each token's entry and positions are read once per
   // candidate. A token's range depends only on its field, so its key names it.
   let mut wanted: Vec<(String, String, &str, OrdinalRange)> = Vec::new();
   let mut seen: HashSet<String> = HashSet::new();

   for pair in pairs {
      for name in &request.fields {
         let Some(field) = get_positioned_field(schema, name, &pair.variant) else {
            continue;
         };

         let field_variant = format!("{}.{}", name, pair.variant);
         let range = get_candidate_range(candidate, field.unit == Unit::Child);

         if range.start == range.end {
            continue;
         }

         for token in pair.first.iter().chain(&pair.second) {
            let key = get_token_key(&field_variant, token);

            if seen.insert(key.clone()) {
               wanted.push((key, field_variant.clone(), token, range));
            }
         }
      }
   }

   let reads = try_join_all(wanted.iter().map(|(_, field_variant, token, range)| async move {
      let Some(entry) = segment.reader.find_term(get_term_key(field_variant, token, 0)).await? else {
         return Ok::<_, QuarryError>(None);
      };

      let positions = read_positions_in_range(segment, &entry, range.start, range.end).await?;

      Ok(Some(TokenRead { entry, positions }))
   }))
   .await?;

   let reads: HashMap<&str, &TokenRead> =
      wanted.iter().zip(&reads).filter_map(|((key, _, _, _), read)| read.as_ref().map(|read| (key.as_str(), read))).collect();

   let scored: Vec<PairScore> = pairs
      .iter()
      .map(|pair| {
         let mut best = PairScore { weight: 0.0, proximity: 0.0, is_in_order: false };

         for name in &request.fields {
            let Some(field) = get_positioned_field(schema, name, &pair.variant) else {
               continue;
            };

            let field_variant = format!("{}.{}", name, pair.variant);
            let range = get_candidate_range(candidate, field.unit == Unit::Child);
            let units = if field.unit == Unit::Child { child_count } else { doc_count } as f64;

            if range.start == range.end {
               continue;
            }

            let first_read = get_word_read(&pair.first, &field_variant, &reads);
            let second_read = get_word_read(&pair.second, &field_variant, &reads);

            let (Some(first_read), Some(second_read)) = (first_read, second_read) else {
               continue;
            };

            let first = first_read.positions.as_ref();
            let second = second_read.positions.as_ref();
            let cost = get_best_unit_cost(first, second);
            let weight = get_idf(first_read.document_frequency as f64, units) + get_idf(second_read.document_frequency as f64, units);
            let proximity = if cost < request.phrase.max_gap { 1.0 / (1.0 + cost) } else { 0.0 };

            if weight * proximity > best.weight * best.proximity {
               best = PairScore { weight, proximity, is_in_order: cost == 0.0 && has_adjacent_positions(first, second) };
            }

            best.weight = js_max(best.weight, weight);
         }

         best
      })
      .collect();

   let total_weight = scored.iter().fold(0.0, |sum, score| sum + score.weight);
   let proximity = scored.iter().fold(0.0, |sum, score| sum + (score.weight * score.proximity));
   let query_adjacent = pairs.iter().filter(|pair| pair.is_query_adjacent).count();
   let in_order = scored.iter().zip(pairs).filter(|(score, pair)| pair.is_query_adjacent && score.is_in_order).count();
   let proximity_share = if total_weight > 0.0 { proximity / total_weight } else { 0.0 };
   let order_share = if query_adjacent > 0 { in_order as f64 / query_adjacent as f64 } else { 0.0 };

   Ok(request.phrase.weight * (((1.0 - request.phrase.in_order_share) * proximity_share) + (request.phrase.in_order_share * order_share)))
}

/// Read, in as few requests as possible, every posting block and position group a
/// window's phrase bonuses will read, so the per-candidate reads all hit the cache.
pub async fn prefetch_phrase_positions(
   candidates: &[PhraseCandidate],
   pairs: &[PhrasePair],
   schema: &IndexSchema,
   request: &NormalizedRequest,
) -> Result<()> {
   let wanted = list_phrase_reads(candidates, pairs, schema, request).await?;

   let reads = wanted.iter().flat_map(|(segment, lists)| {
      let blocked = lists.iter().filter(|list| list.entry.document_frequency as usize > POSTINGS_PER_BLOCK);

      blocked.map(move |WantedList { entry, ranges }| async move {
         let head = segment.reader.read_list_head(entry).await?;

         let mut blocks = BTreeSet::new();

         for range in ranges {
            blocks.extend(list_blocks_in_range(&head, range.start, range.end));
         }

         let sorted: Vec<usize> = blocks.into_iter().collect();

         try_join(
            segment.reader.read_blocks(entry, &head, &sorted, PREFETCH_GAP_BYTES),
            segment.reader.prefetch_position_groups(entry, &head, &sorted, PREFETCH_GAP_BYTES),
         )
         .await?;

         Ok::<_, QuarryError>(())
      })
   });

   try_join_all(reads).await?;
   Ok(())
}

/// Read a term's positions for the units (a document, or a document's children) in an
/// ordinal range, fetching only the posting blocks and position groups that can hold them.
async fn read_positions_in_range(segment: &SegmentState, entry: &DictionaryEntry, start: u32, end: u32) -> Result<PositionsByUnit> {
   let reader = &segment.reader;

   let mut result = PositionsByUnit::new();

   if entry.document_frequency as usize <= POSTINGS_PER_BLOCK {
      let postings = reader.read_posting_list(entry).await?;
      let groups = reader.read_position_group(entry, 0, entry.position_length as u64, postings.len()).await?;

      for (index, &ordinal) in postings.ordinals().iter().enumerate() {
         if start <= ordinal && ordinal < end {
            result.insert(ordinal, UnitPositions { group: groups.clone(), index });
         }
      }

      return Ok(result);
   }

   let head = reader.read_list_head(entry).await?;
   let blocks = list_blocks_in_range(&head, start, end);
   let head = &head;

   let reads = try_join_all(blocks.into_iter().map(|block_index| async move {
      let skip = &head.skips[block_index];
      let group_end = match head.skips.get(block_index + 1) {
         Some(next) => next.position_group_offset as u64,
         None => entry.position_length as u64,
      };

      try_join(
         reader.read_block(entry, head, block_index),
         reader.read_position_group(entry, skip.position_group_offset as u64, group_end, skip.count as usize),
      )
      .await
   }))
   .await?;

   for (block, groups) in reads {
      for (index, &ordinal) in block.ordinals().iter().enumerate() {
         if start <= ordinal && ordinal < end {
            result.insert(ordinal, UnitPositions { group: groups.clone(), index });
         }
      }
   }

   Ok(result)
}

fn has_adjacent_positions(first: &PositionsByUnit, second: &PositionsByUnit) -> bool {
   first.iter().any(|(unit, positions)| {
      let Some(following) = second.get(unit) else {
         return false;
      };

      // Positions within a unit ascend, so membership is a binary search.
      let following = following.as_slice();

      positions.as_slice().iter().any(|&position| following.binary_search(&(position + 1)).is_ok())
   })
}

/// List the dictionary entries of a word's alternatives that the field holds.
async fn list_word_entries(segment: &SegmentState, field_variant: &str, tokens: &[String]) -> Result<Vec<DictionaryEntry>> {
   let entries = try_join_all(tokens.iter().map(|token| segment.reader.find_term(get_term_key(field_variant, token, 0)))).await?;

   Ok(entries.into_iter().flatten().collect())
}

/// List where any of a word's alternatives occurs in a field variant, in the units of a
/// range, unsorted.
pub(crate) async fn list_word_positions(
   segment: &SegmentState,
   field_variant: &str,
   tokens: &[String],
   range: OrdinalRange,
) -> Result<Vec<u32>> {
   let entries = list_word_entries(segment, field_variant, tokens).await?;
   let positions = read_word_positions(segment, &entries, range).await?;

   Ok(positions.values().flat_map(|unit| unit.as_slice().iter().copied()).collect())
}

/// Read a word's positions in a unit range, across its alternatives.
async fn read_word_positions(segment: &SegmentState, entries: &[DictionaryEntry], range: OrdinalRange) -> Result<PositionsByUnit> {
   let mut reads = try_join_all(entries.iter().map(|entry| read_positions_in_range(segment, entry, range.start, range.end))).await?;

   if reads.len() == 1 {
      return Ok(reads.remove(0));
   }

   Ok(merge_positions(&reads.iter().collect::<Vec<_>>()))
}

/// Compute a candidate's phrase bonus: (phraseWeight x matchedPairs) / totalPairs, where a
/// pair matches when, in any searched positions-enabled field, the first word is
/// followed immediately by the second within one value or one child
/// (docs/ranking.md#phrase-rescore).
pub async fn get_phrase_bonus(
   candidate: &PhraseCandidate,
   pairs: &[PhrasePair],
   schema: &IndexSchema,
   request: &NormalizedRequest,
) -> Result<f64> {
   let segment = &candidate.segment;

   let matches = try_join_all(pairs.iter().map(|pair| async move {
      for name in &request.fields {
         let Some(field) = get_positioned_field(schema, name, &pair.variant) else {
            continue;
         };

         let field_variant = format!("{}.{}", name, pair.variant);
         let range = get_candidate_range(candidate, field.unit == Unit::Child);

         let (first_entries, second_entries) =
            try_join(list_word_entries(segment, &field_variant, &pair.first), list_word_entries(segment, &field_variant, &pair.second))
               .await?;

         if first_entries.is_empty() || second_entries.is_empty() || range.start == range.end {
            continue;
         }

         let (first, second) =
            try_join(read_word_positions(segment, &first_entries, range), read_word_positions(segment, &second_entries, range)).await?;

         if has_adjacent_positions(&first, &second) {
            return Ok::<_, QuarryError>(true);
         }
      }

      Ok(false)
   }))
   .await?;

   let matched = matches.iter().filter(|is_match| **is_match).count();

   Ok((request.phrase.weight * matched as f64) / pairs.len() as f64)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn pair_cost_rewards_in_order_neighbors() {
      assert_eq!(get_pair_cost(&[3], &[4]), 0.0);
      assert_eq!(get_pair_cost(&[4], &[3]), 1.0);
      assert_eq!(get_pair_cost(&[1, 10], &[5, 20]), 3.0);
      assert_eq!(get_pair_cost(&[1], &[]), f64::INFINITY);
   }

   #[test]
   fn pair_cost_of_tokens_at_one_position_stays_finite() {
      assert_eq!(get_pair_cost(&[3], &[3]), 1.0);
      assert_eq!(get_pair_cost(&[3], &[3, 4]), 0.0);
      assert_eq!(get_pair_cost(&[3], &[2, 3]), 1.0);
   }

   #[test]
   fn proximity_pairs_join_words_and_never_pair_within_one() {
      let tokens: Vec<TokenPosition> = serde_json::from_value(serde_json::json!([["a", "b"], "c", ["b", "a"]])).unwrap();
      let pairs = list_proximity_pairs("v", &tokens);

      assert_eq!(pairs.len(), 1);
      assert_eq!(pairs[0].first, ["a", "b"]);
      assert_eq!(pairs[0].second, ["c"]);
      assert!(pairs[0].is_query_adjacent);
   }

   #[test]
   fn merged_positions_are_sorted_and_list_a_shared_position_once() {
      let unit = |positions: Vec<u32>| UnitPositions { group: Arc::new(vec![positions]), index: 0 };
      let first: PositionsByUnit = BTreeMap::from([(1, unit(vec![2, 5])), (4, unit(vec![0]))]);
      let second: PositionsByUnit = BTreeMap::from([(1, unit(vec![2, 3]))]);
      let merged = merge_positions(&[&first, &second]);

      assert_eq!(merged[&1].as_slice(), [2, 3, 5]);
      assert_eq!(merged[&4].as_slice(), [0]);
   }

   #[test]
   fn proximity_pairs_mark_query_neighbors() {
      let tokens: Vec<TokenPosition> = ["a", "b", "c", "a"].iter().map(|token| TokenPosition::from(*token)).collect();
      let pairs = list_proximity_pairs("v", &tokens);
      let listed: Vec<(&str, &str, bool)> =
         pairs.iter().map(|pair| (pair.first[0].as_str(), pair.second[0].as_str(), pair.is_query_adjacent)).collect();

      assert_eq!(listed, vec![("a", "b", true), ("a", "c", false), ("b", "c", true)]);
   }

   #[test]
   fn proximity_pairs_of_long_queries_stay_nearby() {
      let tokens: Vec<TokenPosition> = (0..10).map(|index| TokenPosition::from(format!("t{index}"))).collect();
      let pairs = list_proximity_pairs("v", &tokens);

      assert!(pairs.iter().all(|pair| {
         let first: usize = pair.first[0][1..].parse().unwrap();
         let second: usize = pair.second[0][1..].parse().unwrap();

         second - first <= 3
      }));
      assert_eq!(pairs.len(), 9 + 8 + 7);
   }
}
