//! Passages (docs/query.md#passages): the best chunks of a returned hit, each with its
//! scores and highlights, and how many of its chunks matched.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use futures::future::try_join_all;
use indexmap::IndexMap;
use serde::Serialize;

use crate::errors::Result;
use crate::formats::document_store::Tokens;
use crate::formats::lexical::term_key::get_term_key;
use crate::formats::spans::SpanGroup;
use crate::formats::token_position::{list_distinct_word_indexes, list_distinct_words, TokenPosition};
use crate::query::highlight::{build_highlight, list_highlight_fields, Highlight, HighlightField};
use crate::query::idf::get_idf;
use crate::query::lexical::{score_chunks, PlannedTerm, PostingSlices};
use crate::query::phrase::{get_positioned_field, read_range_postings, SelectedPostings};
use crate::query::request::{NormalizedRequest, PassageOptions, MAX_MATCH_DETAIL_WORDS};
use crate::query::segment_state::SegmentState;
use crate::schema::index_schema::{IndexSchema, Unit};

/// How much a word's repeats can add to its weight in `score`: at most this share of its
/// IDF, so that repeats never outweigh a phrase (docs/query.md#passages).
const REPEAT_SHARE: f64 = 0.5;

/// The passages of one hit.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HitPassages {
   /// How many chunks the document has.
   pub chunks: u32,

   /// How many of them have a `wordScore` above 0.
   pub matched: u32,

   /// The median `score` of the matched chunks, when any matched.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub median: Option<f64>,

   /// The best matched chunks, best first.
   pub best: Vec<Passage>,
}

/// One chunk of a hit.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Passage {
   /// The chunk's index within its document, as highlight `chunk` gives it.
   pub index: u32,

   /// The chunk's document store reference, `{ key, anchor? }`, as `bestChunk` gives it.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub chunk: Option<serde_json::Value>,

   /// Whether the chunk holds the whole query as an in-order phrase.
   pub whole_phrase: bool,

   /// The score that orders the passages after `preferred` and `wholePhrase`: the chunk's
   /// best share among the field variants, or `wordScore` for a query with no pair.
   pub score: f64,

   /// The chunk score that retrieval gives the chunk.
   pub word_score: f64,

   /// In the field variant where it is highest, the IDF of the heaviest phrase that the
   /// chunk holds, divided by the IDF of every query position, from 0 to 1.
   pub phrase_share: f64,

   /// How many distinct words of `prefer` the chunk holds.
   pub preferred: u32,

   /// The chunk's highlights, when the request asks for highlights.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub highlights: Option<Vec<Highlight>>,
}

/// One searched chunk-unit field variant whose positions order the passages.
struct PlannedText {
   field_variant: String,

   /// BM25 k1 of the field variant, which sets how fast repeats saturate.
   k1: f64,

   /// Each distinct word's forms, as the tokens hold them, synonyms included.
   words: Vec<Vec<String>>,

   /// The query's words in order, as indexes into `words`: its first 64 positions that hold
   /// a word.
   sequence: Vec<usize>,

   /// For each entry of `sequence` after the first, whether it is the query neighbor of the
   /// one before it: at most `phrase.maxEmptyBetween` empty positions between them.
   is_neighbor: Vec<bool>,

   /// For each word, its places in `sequence`.
   places: Vec<Vec<usize>>,
}

/// How a request orders the passages of its hits: the texts whose positions count, and the
/// distance of one step between neighbors.
pub struct PassagePlan {
   texts: Vec<PlannedText>,

   /// `phrase.maxEmptyBetween` + 1.
   step: u32,

   /// Whether some text has two distinct words, so that a phrase can count. Without one,
   /// `score` is `wordScore`.
   has_pairs: bool,
}

/// Plan the order of passages: each searched chunk-unit field variant with positions and
/// tokens, with the first 64 words of its tokens, as `matchDetails` limits words.
pub fn plan_passages(schema: &IndexSchema, request: &NormalizedRequest, held_tokens: &Tokens) -> PassagePlan {
   let mut variants: Vec<&String> = held_tokens.keys().collect();
   let mut texts = Vec::new();

   variants.sort();

   for field in &request.fields {
      for variant in &variants {
         let is_chunk = get_positioned_field(schema, field, variant).is_some_and(|text| text.unit == Unit::Chunk);

         if is_chunk {
            texts.push(plan_text(field, variant, &held_tokens[variant.as_str()], schema, request.phrase.max_empty_between));
         }
      }
   }

   texts.retain(|text| !text.sequence.is_empty());

   let has_pairs = texts.iter().any(|text| text.words.len() > 1);

   PassagePlan { texts, step: request.phrase.max_empty_between as u32 + 1, has_pairs }
}

fn plan_text(field: &str, variant: &str, tokens: &[TokenPosition], schema: &IndexSchema, max_empty_between: usize) -> PlannedText {
   let distinct = list_distinct_words(tokens);
   let mut sequence = Vec::new();
   let mut is_neighbor = Vec::new();
   let mut empty = 0;

   for position in tokens {
      if sequence.len() == MAX_MATCH_DETAIL_WORDS {
         break;
      }

      let Some(word) = distinct.iter().position(|word| word.is_same_word(position)) else {
         empty += 1;
         continue;
      };

      if !sequence.is_empty() {
         is_neighbor.push(empty <= max_empty_between);
      }
      sequence.push(word);
      empty = 0;
   }

   let used = sequence.iter().copied().max().map_or(0, |last| last + 1);
   let places = (0..used).map(|word| (0..sequence.len()).filter(|&place| sequence[place] == word).collect()).collect();

   PlannedText {
      field_variant: format!("{field}.{variant}"),
      k1: schema.get_bm25(field, variant).k1,
      words: distinct[..used].iter().map(|word| word.tokens().to_vec()).collect(),
      sequence,
      is_neighbor,
      places,
   }
}

/// What a hit needs to list its passages.
pub struct PassageInput<'a> {
   pub segments: &'a [Arc<SegmentState>],
   pub segment_index: usize,
   pub ordinal: u32,

   /// The lexical plan, in plan order.
   pub terms: &'a [PlannedTerm],
   pub options: &'a PassageOptions,
   pub plan: &'a PassagePlan,

   /// The request's highlight fields, when it asks for highlights.
   pub highlight: Option<&'a [String]>,

   /// The request's tokens with their one-word synonyms joined, as highlights read them.
   pub held_tokens: &'a Tokens,
   pub schema: &'a IndexSchema,
}

/// The terms a hit reads, each (field variant, token) once: its plan term when it has one,
/// and whether its positions are needed.
type TermReads<'a> = IndexMap<(String, &'a str), (Option<&'a PlannedTerm>, bool)>;

/// What a hit read for its passages, in one round.
pub struct PassageReads<'a> {
   chunk_terms: Vec<&'a PlannedTerm>,
   fields: Vec<HighlightField<'a>>,
   reads: TermReads<'a>,

   /// The index in `reads` of each of `chunk_terms`.
   term_indexes: Vec<usize>,

   /// Each read's document frequency and postings, `None` when the segment lacks the term.
   postings: Vec<Option<(u32, SelectedPostings)>>,
   groups: HashMap<u32, Arc<SpanGroup>>,
}

/// List the terms to read for a hit: the chunk-unit terms of the plan, then the terms of
/// the highlighted chunk-unit fields and of the passage plan's texts, with positions.
/// Returns them with the index of each chunk term among them.
fn list_reads<'a>(
   chunk_terms: &[&'a PlannedTerm],
   fields: &[HighlightField<'_>],
   held_tokens: &'a Tokens,
   plan: &'a PassagePlan,
) -> (TermReads<'a>, Vec<usize>) {
   let mut reads = TermReads::new();
   let indexes = chunk_terms
      .iter()
      .map(|term| {
         let entry = reads.entry((format!("{}.{}", term.field, term.variant), term.token.as_str()));
         let index = entry.index();

         entry.or_insert((Some(*term), false));
         index
      })
      .collect();
   let highlighted = fields.iter().flat_map(|field| {
      let tokens = held_tokens[field.variant].iter().flat_map(|position| position.tokens());

      tokens.map(|token| (field.field_variant.clone(), token.as_str()))
   });
   // A query with no pair orders by `wordScore` alone, so it reads no positions to order.
   let texts = plan.texts.iter().filter(|_| plan.has_pairs);
   let ordering = texts.flat_map(|text| text.words.iter().flatten().map(|token| (text.field_variant.clone(), token.as_str())));

   for key in highlighted.chain(ordering) {
      reads.entry(key).or_insert((None, true)).1 = true;
   }

   (reads, indexes)
}

/// Read one term's postings in the chunk range, with its document frequency: from the
/// plan's entry, or after a dictionary lookup for a term that the plan does not search.
async fn read_term(
   segment: &SegmentState,
   field_variant: &str,
   token: &str,
   planned: Option<&PlannedTerm>,
   start: u32,
   end: u32,
   has_positions: bool,
) -> Result<Option<(u32, SelectedPostings)>> {
   let entry = match planned {
      Some(term) => Some(term.entry),
      None => segment.reader.find_term(get_term_key(field_variant, token, 0)).await?,
   };
   let Some(entry) = entry else {
      return Ok(None);
   };

   Ok(Some((entry.document_frequency, read_range_postings(segment, &entry, start, end, has_positions).await?)))
}

/// Read what a hit's passages need, all in one round: the postings of every term in the
/// hit's chunk range, positions for the terms that order or highlight, and the span groups
/// of the range for the highlighted field variants that keep spans.
pub async fn read_passages<'a>(input: &PassageInput<'a>) -> Result<PassageReads<'a>> {
   let segment = &input.segments[input.segment_index];
   let range = segment.get_chunk_range(input.ordinal);
   let chunk_terms: Vec<&PlannedTerm> =
      input.terms.iter().filter(|term| term.segment_index == input.segment_index && term.unit == Unit::Chunk).collect();
   let highlight = input.highlight.unwrap_or(&[]);
   let fields: Vec<HighlightField<'a>> =
      list_highlight_fields(segment, highlight, input.held_tokens, input.schema).into_iter().filter(|field| field.is_chunk).collect();
   let (reads, term_indexes) = list_reads(&chunk_terms, &fields, input.held_tokens, input.plan);
   let postings = try_join_all(reads.iter().map(|((field_variant, token), (planned, has_positions))| {
      read_term(segment, field_variant, token, *planned, range.start, range.end, *has_positions)
   }));
   let store = fields.iter().find_map(|field| field.spans.map(|(store, _)| store));
   let groups = async {
      match store {
         Some(store) => segment.reader.get_span_groups(store, range.start, range.end).await,
         None => Ok(Vec::new()),
      }
   };
   let (postings, groups) = futures::try_join!(postings, groups)?;

   Ok(PassageReads { chunk_terms, fields, reads, term_indexes, postings, groups: groups.into_iter().collect() })
}

/// Count, for each chunk, the distinct words of `prefer` that it holds in a planned term
/// of the word's own variant: the request's own tokens, not a synonym or a pair.
fn count_preferred(prefer: &Tokens, chunk_terms: &[&PlannedTerm], postings: &[&SelectedPostings]) -> HashMap<u32, u32> {
   let mut counts: HashMap<u32, u32> = HashMap::new();

   for (variant, positions) in prefer {
      for word in list_distinct_words(positions) {
         let holders: HashSet<u32> = chunk_terms
            .iter()
            .zip(postings)
            .filter(|(term, _)| term.synonym.is_none() && &term.variant == variant && word.tokens().contains(&term.token))
            .flat_map(|(_, postings)| postings.ordinals.iter().copied())
            .collect();

         for ordinal in holders {
            *counts.entry(ordinal).or_default() += 1;
         }
      }
   }

   counts
}

fn get_median(mut scores: Vec<f64>) -> Option<f64> {
   if scores.is_empty() {
      return None;
   }

   scores.sort_by(f64::total_cmp);

   let middle = scores.len() / 2;

   if scores.len() % 2 == 1 {
      return Some(scores[middle]);
   }

   Some((scores[middle - 1] + scores[middle]) / 2.0)
}

/// How much a word's repeats saturate, from 0 at one occurrence towards 1, as BM25
/// saturates term frequency with k1, but without the length of the chunk.
fn get_saturation(frequency: usize, k1: f64) -> f64 {
   let extra = frequency.saturating_sub(1) as f64;

   if extra == 0.0 {
      return 0.0;
   }

   extra / (extra + k1)
}

/// A text in one hit's segment: each word's IDF there, the read postings of each of the
/// word's forms that the segment holds, and what its query can earn.
struct HitText<'p> {
   text: &'p PlannedText,
   idfs: Vec<f64>,
   forms: Vec<Vec<&'p SelectedPostings>>,

   /// The IDF of the query positions before each position of `sequence`, and of all.
   prefix: Vec<f64>,

   /// The most that a chunk can score: every word saturated, and the whole query a phrase.
   most: f64,
}

/// How one chunk holds a text's words.
struct TextMatch {
   /// The chunk's score in the text, as a share of `most`.
   share: f64,

   /// The IDF of the heaviest phrase that the chunk holds, as a share of all positions.
   phrase: f64,
   is_whole: bool,

   /// How many positions of the chunk's words the pass went over.
   positions: usize,
}

/// A word's sorted positions in one chunk, from the postings of its forms.
fn list_chunk_positions(forms: &[&SelectedPostings], chunk: u32) -> Vec<u32> {
   let mut positions: Vec<u32> = forms
      .iter()
      .filter_map(|postings| postings.ordinals.binary_search(&chunk).ok().map(|index| postings.get_positions(index)))
      .flatten()
      .copied()
      .collect();

   positions.sort_unstable();
   positions.dedup();
   positions
}

/// A query position that no run reaches.
const NO_START: u8 = u8::MAX;

/// Measure how a chunk holds a text: its words with their repeats, and its heaviest phrase.
/// One pass over the chunk's positions, in order: at each position, a run ends at each
/// query position of the word there, and starts where the run that ends at the query
/// position before it, at most one step earlier, starts. Thus the work grows with the
/// positions of the chunk, not with their product.
fn match_text(hit_text: &HitText<'_>, chunk: u32, step: u32) -> TextMatch {
   let text = hit_text.text;
   let last = text.sequence.len() - 1;
   let mut words = 0.0;
   let mut held: Vec<(u32, usize)> = Vec::new();

   for (word, forms) in hit_text.forms.iter().enumerate() {
      let positions = list_chunk_positions(forms, chunk);

      if !positions.is_empty() {
         words += hit_text.idfs[word] * (1.0 + (REPEAT_SHARE * get_saturation(positions.len(), text.k1)));
      }
      held.extend(positions.into_iter().map(|position| (position, word)));
   }

   held.sort_unstable();

   let mut recent: VecDeque<(u32, [u8; MAX_MATCH_DETAIL_WORDS])> = VecDeque::new();
   let (mut run, mut is_whole) = (0.0, false);

   for at_position in held.chunk_by(|first, second| first.0 == second.0) {
      let position = at_position[0].0;
      let mut starts = [NO_START; MAX_MATCH_DETAIL_WORDS];

      while recent.front().is_some_and(|(earlier, _)| position - earlier > step) {
         recent.pop_front();
      }

      for index in at_position.iter().flat_map(|&(_, word)| &text.places[word]).copied() {
         let follows = index > 0 && text.is_neighbor[index - 1];
         let earlier = recent.iter().filter(|_| follows).map(|(_, starts)| starts[index - 1]).min().unwrap_or(NO_START);
         let start = earlier.min(index as u8);

         starts[index] = starts[index].min(start);

         if (start as usize) < index {
            run = f64::max(run, hit_text.prefix[index + 1] - hit_text.prefix[start as usize]);
            is_whole |= start == 0 && index == last && text.words.len() > 1;
         }
      }

      recent.push_back((position, starts));
   }

   TextMatch { share: (words + run) / hit_text.most, phrase: run / hit_text.prefix[last + 1], is_whole, positions: held.len() }
}

/// Plan the texts of a hit's segment: each word's IDF there, from the document frequency of
/// its most common form, and the postings of its forms.
fn plan_hit_texts<'p>(plan: &'p PassagePlan, by_key: &HashMap<(&str, &str), (u32, &'p SelectedPostings)>, units: f64) -> Vec<HitText<'p>> {
   plan
      .texts
      .iter()
      .map(|text| {
         let held = |token: &String| by_key.get(&(text.field_variant.as_str(), token.as_str())).copied();
         let forms: Vec<Vec<(u32, &SelectedPostings)>> = text.words.iter().map(|tokens| tokens.iter().filter_map(held).collect()).collect();
         let idfs: Vec<f64> =
            forms.iter().map(|held| get_idf(held.iter().map(|(frequency, _)| *frequency).max().unwrap_or(0) as f64, units)).collect();
         let prefix: Vec<f64> = std::iter::once(0.0)
            .chain(text.sequence.iter().scan(0.0, |sum, &word| {
               *sum += idfs[word];
               Some(*sum)
            }))
            .collect();
         let most = ((1.0 + REPEAT_SHARE) * idfs.iter().sum::<f64>()) + prefix[prefix.len() - 1];
         let forms = forms.into_iter().map(|held| held.into_iter().map(|(_, postings)| postings).collect()).collect();

         HitText { text, idfs, forms, prefix, most }
      })
      .collect()
}

/// Positions measured between two yields, so that one long hit is not one long poll.
const POSITIONS_PER_YIELD: usize = 1 << 16;

/// Order a hit's passages and give the best `k`, from what `read_passages` read: every
/// chunk is scored as retrieval scores chunks, then measured against the plan.
pub async fn list_passages(input: &PassageInput<'_>, read: &PassageReads<'_>) -> Result<HitPassages> {
   let segment = &input.segments[input.segment_index];
   let range = segment.get_chunk_range(input.ordinal);
   let empty = SelectedPostings::default();
   let by_key: HashMap<(&str, &str), (u32, &SelectedPostings)> = read
      .reads
      .keys()
      .zip(&read.postings)
      .filter_map(|((field_variant, token), found)| {
         found.as_ref().map(|(frequency, postings)| ((field_variant.as_str(), *token), (*frequency, postings)))
      })
      .collect();
   let term_postings: Vec<&SelectedPostings> =
      read.term_indexes.iter().map(|&index| read.postings[index].as_ref().map_or(&empty, |(_, postings)| postings)).collect();
   let slices: Vec<PostingSlices<'_>> =
      term_postings.iter().map(|postings| PostingSlices { ordinals: &postings.ordinals, impacts: &postings.impacts }).collect();

   let preferred = count_preferred(&input.options.prefer, &read.chunk_terms, &term_postings);
   let matched: Vec<(u32, f64)> =
      score_chunks(&read.chunk_terms, &slices, input.segments).into_iter().filter(|(_, score)| *score > 0.0).collect();
   let hit_texts = plan_hit_texts(input.plan, &by_key, segment.reader.entry.chunk_count as f64);

   // Each passage with the sum of its shares over the texts, which breaks a tie of its best
   // share: the typed form in an exact variant comes before the stem alone. A query with no
   // pair measures nothing, and its ties go to the index.
   let mut ranked: Vec<(Passage, f64)> = Vec::with_capacity(matched.len());
   let mut measured = 0;

   for (ordinal, word_score) in matched {
      if measured >= POSITIONS_PER_YIELD {
         tokio::task::yield_now().await;
         measured = 0;
      }

      let found: Vec<TextMatch> = match input.plan.has_pairs {
         true => hit_texts.iter().map(|text| match_text(text, ordinal, input.plan.step)).collect(),
         false => Vec::new(),
      };
      let best = found.iter().map(|found| found.share).fold(0.0, f64::max);
      let passage = Passage {
         index: ordinal - range.start,
         chunk: None,
         whole_phrase: found.iter().any(|found| found.is_whole),
         score: if input.plan.has_pairs { best } else { word_score },
         word_score,
         phrase_share: found.iter().map(|found| found.phrase).fold(0.0, f64::max),
         preferred: preferred.get(&ordinal).copied().unwrap_or(0),
         highlights: None,
      };

      measured += found.iter().map(|found| found.positions).sum::<usize>();
      ranked.push((passage, found.iter().map(|found| found.share).sum()));
   }

   let matched = ranked.len() as u32;
   let median = get_median(ranked.iter().map(|(passage, _)| passage.score).collect());

   ranked.sort_by(|(a, a_sum), (b, b_sum)| {
      let by_tier = b.preferred.cmp(&a.preferred).then(b.whole_phrase.cmp(&a.whole_phrase));

      by_tier.then(b.score.total_cmp(&a.score)).then(b_sum.total_cmp(a_sum)).then(a.index.cmp(&b.index))
   });

   let mut best: Vec<Passage> = ranked.into_iter().take(input.options.k).map(|(passage, _)| passage).collect();

   for passage in best.iter_mut().filter(|_| input.highlight.is_some()) {
      let chunk = range.start + passage.index;
      let built = read.fields.iter().map(|field| {
         let request = &input.held_tokens[field.variant];
         let matches = list_chunk_matches(field, chunk, request, &by_key);
         let group =
            field.spans.and_then(|(store, _)| read.groups.get(&(chunk / store.units_per_group))).map(|group| (group.as_ref(), chunk));

         build_highlight(field, None, matches, request, true, group)
      });

      passage.highlights = Some(built.filter_map(Result::transpose).collect::<Result<Vec<_>>>()?);
   }

   Ok(HitPassages { chunks: range.end - range.start, matched, median, best })
}

/// A chunk's matches in a field variant, as `build_highlight` takes them: each position
/// that holds a form of a word, with the word's index and the form's.
fn list_chunk_matches(
   field: &HighlightField<'_>,
   chunk: u32,
   request: &[TokenPosition],
   read: &HashMap<(&str, &str), (u32, &SelectedPostings)>,
) -> Vec<(u32, u32, usize)> {
   let mut matches = Vec::new();

   for word in list_distinct_word_indexes(request) {
      for (form, token) in request[word].tokens().iter().enumerate() {
         let Some((_, postings)) = read.get(&(field.field_variant.as_str(), token.as_str())) else {
            continue;
         };
         let Ok(index) = postings.ordinals.binary_search(&chunk) else {
            continue;
         };

         matches.extend(postings.get_positions(index).iter().map(|&position| (position, word as u32, form)));
      }
   }

   matches
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn the_median_takes_the_middle_or_the_mean_of_the_two_middles() {
      assert_eq!(get_median(vec![]), None);
      assert_eq!(get_median(vec![3.0, 1.0, 2.0]), Some(2.0));
      assert_eq!(get_median(vec![4.0, 1.0, 2.0, 3.0]), Some(2.5));
   }

   #[test]
   fn saturation_starts_at_0_and_stays_below_1() {
      assert_eq!(get_saturation(0, 1.2), 0.0);
      assert_eq!(get_saturation(1, 1.2), 0.0);
      assert_eq!(get_saturation(2, 1.2), 1.0 / 2.2);
      assert!(get_saturation(1_000_000, 1.2) < 1.0);
   }
}
