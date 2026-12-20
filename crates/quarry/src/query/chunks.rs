//! Chunk scores (docs/query.md#chunks): every chunk of a returned hit gets a word score, a
//! meaning score, and one chunk score from the two, and the hit gives its top chunks, each
//! with its highlights. The scores choose the chunks that a hit shows; they never change
//! the order of the hits.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use futures::future::try_join_all;
use indexmap::{IndexMap, IndexSet};
use serde::Serialize;

use crate::errors::{QuarryError, Result};
use crate::formats::document_store::{get_row_chunks, DocumentRow, Tokens};
use crate::formats::lexical::alternatives::PositionCount;
use crate::formats::lexical::term_key::get_term_key;
use crate::formats::spans::SpanGroup;
use crate::formats::token_position::{list_distinct_word_indexes, list_distinct_words, TokenPosition};
use crate::formats::vectors::NO_ROW;
use crate::query::alternative_weights::{load_field_weights, plan_weighted_fields, UnitWeights, WeightedField};
use crate::query::highlight::{build_highlight, list_highlight_fields, Highlight, HighlightField};
use crate::query::idf::get_idf;
use crate::query::lexical::{score_chunks, PlannedTerm, PostingSlices};
use crate::query::match_details::FieldDetails;
use crate::query::phrase::{get_positioned_field, read_range_postings, SelectedPostings};
use crate::query::request::{ChunkOptions, MeaningScale, NormalizedRequest, MAX_MATCH_DETAIL_WORDS};
use crate::query::search::read_row;
use crate::query::segment_state::ChunkRange;
use crate::query::segment_state::SegmentState;
use crate::query::vector::{get_floored, read_row_similarities};
use crate::schema::index_schema::{IndexSchema, Unit};

/// How much a word's repeats can add to its weight: at most this share of its IDF, so that
/// repeats never outweigh a phrase (docs/query.md#chunk-scores).
const REPEAT_SHARE: f64 = 0.5;

/// One returned chunk of a hit.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HitChunk {
   pub key: String,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub anchor: Option<String>,

   /// `weight` × `meaning` + (1 − `weight`) × `words`, or `words` when `meaning` is null.
   pub score: f64,

   /// From 0 to 1: the search's words in the chunk, their repeats, and the chunk's heaviest
   /// phrase.
   pub words: f64,

   /// From 0 to 1: how close the chunk's vector is to the search's; null when the chunk
   /// has no vector, or is past the limits of meaning scores.
   pub meaning: Option<f64>,

   /// Whether the chunk holds the whole search as an in-order phrase.
   pub whole_phrase: bool,

   /// The chunk's highlights, when the request asks for highlights.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub highlights: Option<Vec<Highlight>>,

   /// How the chunk's fields match the search's words, when the request asks for it.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub match_info: Option<Vec<FieldDetails>>,

   /// The chunk's index within its document.
   #[serde(skip)]
   pub index: u32,
}

/// What a returned hit gives of its chunks.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HitChunks {
   /// How many chunks the document has.
   pub chunk_count: u32,

   /// How many of them hold a word of the search.
   pub matched_chunks: u32,

   /// The top chunks, top first: `chunks.return` of them.
   pub chunks: Vec<HitChunk>,
}

/// One searched chunk-unit field variant whose positions give the word scores.
struct PlannedText {
   field: String,
   variant: String,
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

/// The request's vector that gives chunks their meaning.
struct ChunkVector {
   field: String,
   values: Vec<f32>,

   /// The similarity that earns a meaning of 0.
   floor: f64,
}

/// How a request scores chunks: the texts whose positions give word scores, the distance of
/// one step between neighbors, and the vector that gives meaning scores.
pub struct ChunkPlan {
   texts: Vec<PlannedText>,

   /// `phrase.maxEmptyBetween` + 1.
   step: u32,

   /// Whether some text has two distinct words, so that a phrase can count.
   has_pairs: bool,

   /// The alternative weights of each text, in the order of `texts`.
   weighted: Vec<WeightedField>,
   vector: Option<ChunkVector>,
}

/// Plan the chunk scores: each searched chunk-unit field variant with positions and tokens,
/// with the first 64 words of its tokens, as `matchDetails` limits words, and the request's
/// first chunk-unit vector: of `vectors` in order, then `vector`.
pub fn plan_chunks(schema: &IndexSchema, request: &NormalizedRequest, held_tokens: &Tokens) -> ChunkPlan {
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
   // A request's vectors name only vector fields.
   let is_chunk_vector = |field: &str| schema.get_unit(field) == Some(Unit::Chunk);
   let similarity = request.vectors.iter().find(|vector| is_chunk_vector(&vector.query.field)).map(|vector| ChunkVector {
      field: vector.query.field.clone(),
      values: vector.query.values.clone(),
      floor: vector.floor,
   });
   let ranked = || {
      request.vector.as_ref().filter(|vector| is_chunk_vector(&vector.field)).map(|vector| ChunkVector {
         field: vector.field.clone(),
         values: vector.values.clone(),
         floor: 0.0,
      })
   };

   let weighted = plan_weighted_fields(schema, texts.iter().map(|text| (text.field.as_str(), text.variant.as_str())));

   ChunkPlan { texts, step: request.phrase.max_empty_between as u32 + 1, has_pairs, weighted, vector: similarity.or_else(ranked) }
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
      field: field.to_string(),
      variant: variant.to_string(),
      field_variant: format!("{field}.{variant}"),
      k1: schema.get_bm25(field, variant).k1,
      words: distinct[..used].iter().map(|word| word.tokens().to_vec()).collect(),
      sequence,
      is_neighbor,
      places,
   }
}

/// What every hit of a page shares to score its chunks.
pub struct ChunkPage<'a> {
   pub segments: &'a [Arc<SegmentState>],

   /// The lexical plan, in plan order.
   pub terms: &'a [PlannedTerm],
   pub options: &'a ChunkOptions,
   pub plan: &'a ChunkPlan,

   /// The request's highlight fields, when it asks for highlights.
   pub highlight: Option<&'a [String]>,

   /// The request's tokens with their one-word synonyms joined, as highlights read them.
   pub held_tokens: &'a Tokens,
   pub schema: &'a IndexSchema,
}

/// The terms a hit reads, each (field variant, token) once: its plan term when it has one,
/// and whether its positions are needed.
type TermReads<'a> = IndexMap<(String, &'a str), (Option<&'a PlannedTerm>, bool)>;

/// What a hit read for the words of its chunks, in one round.
struct WordReads<'a> {
   range: ChunkRange,
   chunk_terms: Vec<&'a PlannedTerm>,
   fields: Vec<HighlightField<'a>>,
   reads: TermReads<'a>,

   /// The index in `reads` of each of `chunk_terms`.
   term_indexes: Vec<usize>,

   /// Each read's document frequency and postings, `None` when the segment lacks the term.
   postings: Vec<Option<(u32, SelectedPostings)>>,
   groups: HashMap<u32, Arc<SpanGroup>>,

   /// The document store row, which holds each chunk's key and anchor.
   row: DocumentRow,

   /// The chunk ordinals that a chunk-unit term of retrieval holds.
   matched: HashSet<u32>,

   /// The alternative weights of each of the plan's texts in the range, `None` for a text
   /// whose matches all weigh 1.
   weights: Vec<Option<UnitWeights>>,
}

/// List the terms to read for a hit: the chunk-unit terms of the plan, then the terms of
/// the highlighted chunk-unit fields and of the plan's texts, with positions. Returns them
/// with the index of each chunk term among them.
fn list_reads<'a>(
   chunk_terms: &[&'a PlannedTerm],
   fields: &[HighlightField<'_>],
   held_tokens: &'a Tokens,
   plan: &'a ChunkPlan,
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
   let measured = plan.texts.iter().flat_map(|text| text.words.iter().flatten().map(|token| (text.field_variant.clone(), token.as_str())));

   for key in highlighted.chain(measured) {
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

/// Read what the words of a hit's chunks need, all in one round: the postings of every
/// term in the hit's chunk range, positions for the terms that score or highlight, the
/// span groups of the range for the highlighted field variants that keep spans, and the
/// document store row.
async fn read_words<'a>(page: &ChunkPage<'a>, segment_index: usize, ordinal: u32) -> Result<WordReads<'a>> {
   let segment = &page.segments[segment_index];
   let range = segment.get_chunk_range(ordinal);
   let chunk_terms: Vec<&PlannedTerm> =
      page.terms.iter().filter(|term| term.segment_index == segment_index && term.unit == Unit::Chunk).collect();
   let highlight = page.highlight.unwrap_or(&[]);
   let fields: Vec<HighlightField<'a>> =
      list_highlight_fields(segment, highlight, page.held_tokens, page.schema).into_iter().filter(|field| field.is_chunk).collect();
   let (reads, term_indexes) = list_reads(&chunk_terms, &fields, page.held_tokens, page.plan);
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
   let row = read_row(page.segments, segment_index, ordinal);
   let weights = load_field_weights(segment, &page.plan.weighted, |_| vec![(range.start, range.end)]);
   let (postings, groups, row, weights) = futures::try_join!(postings, groups, row, weights)?;
   let matched = list_matched(page, &chunk_terms, &term_indexes, &postings);

   Ok(WordReads { range, chunk_terms, fields, reads, term_indexes, postings, groups: groups.into_iter().collect(), row, matched, weights })
}

/// The postings of each chunk-unit term of retrieval, in plan order, from a hit's reads.
fn list_term_postings<'r>(
   term_indexes: &[usize],
   postings: &'r [Option<(u32, SelectedPostings)>],
   empty: &'r SelectedPostings,
) -> Vec<&'r SelectedPostings> {
   term_indexes.iter().map(|&index| postings[index].as_ref().map_or(empty, |(_, postings)| postings)).collect()
}

/// The chunks that a chunk-unit term of retrieval holds: those with a chunk score above 0.
fn list_matched(
   page: &ChunkPage<'_>,
   chunk_terms: &[&PlannedTerm],
   term_indexes: &[usize],
   postings: &[Option<(u32, SelectedPostings)>],
) -> HashSet<u32> {
   let empty = SelectedPostings::default();
   let term_postings = list_term_postings(term_indexes, postings, &empty);
   let slices: Vec<PostingSlices<'_>> =
      term_postings.iter().map(|postings| PostingSlices { ordinals: &postings.ordinals, impacts: &postings.impacts }).collect();

   score_chunks(chunk_terms, &slices, page.segments).into_iter().filter(|(_, score)| *score > 0.0).map(|(chunk, _)| chunk).collect()
}

/// The most chunks of one hit that get a meaning score.
pub const MAX_MEANING_CHUNKS: usize = 200;

/// The most int8 rows that the meaning scores of one page read.
pub const MAX_MEANING_ROWS: usize = 2_000;

/// A hit of a page to score: its place in a segment, and the chunk that retrieval named
/// for it, when a list gave one.
#[derive(Debug, Clone, Copy)]
pub struct PageHit {
   pub segment_index: usize,
   pub ordinal: u32,
   pub best_chunk: Option<u32>,
}

/// The chunks of one hit that have a vector row, as chunk indexes with their rows: those
/// that retrieval matched, then the others, each in text order.
#[derive(Debug, Clone, Default, PartialEq)]
struct MeaningCandidates {
   matched: Vec<(u32, u32)>,
   others: Vec<(u32, u32)>,
}

/// Choose the chunks that get a meaning score: at most `per_hit` of each hit, the matched
/// ones first, and at most `per_page` in all. The matched chunks of every hit, in page
/// order, come before the other chunks of any hit, so that the chunks likely to be shown
/// are scored first. Returns the chosen (chunk index, row) of each hit.
fn choose_meaning_chunks(candidates: &[MeaningCandidates], per_hit: usize, per_page: usize) -> Vec<Vec<(u32, u32)>> {
   let mut chosen: Vec<Vec<(u32, u32)>> = vec![Vec::new(); candidates.len()];
   let mut left = per_page;

   for is_matched in [true, false] {
      for (hit, list) in candidates.iter().zip(chosen.iter_mut()) {
         let offered = if is_matched { &hit.matched } else { &hit.others };
         let count = offered.len().min(per_hit.saturating_sub(list.len())).min(left);

         list.extend_from_slice(&offered[..count]);
         left -= count;
      }
   }

   chosen
}

/// The chunk rows of each hit's chunks, when its segment has them for the chunk vector.
async fn load_hit_rows(page: &ChunkPage<'_>, hits: &[PageHit]) -> Result<Vec<Option<Vec<u32>>>> {
   let Some(vector) = &page.plan.vector else {
      return Ok(vec![None; hits.len()]);
   };

   try_join_all(hits.iter().map(|hit| async move {
      let segment = &page.segments[hit.segment_index];
      let Some(record) = segment.reader.entry.vectors.get(&vector.field) else {
         return Ok(None);
      };
      let Some(chunk_rows) = segment.reader.get_chunk_rows(record).await? else {
         return Ok(None);
      };
      let range = segment.get_chunk_range(hit.ordinal);

      match chunk_rows.get(range.start as usize..range.end as usize) {
         Some(rows) => Ok(Some(rows.to_vec())),
         None => Err(QuarryError::CorruptData(format!("the chunk rows of {} hold no chunk {}", vector.field, range.end - 1))),
      }
   }))
   .await
}

/// The candidates of a hit for meaning scores: its chunks with a vector row, those that
/// retrieval matched by words or named as its best chunk first.
fn list_meaning_candidates(hit: &PageHit, read: &WordReads<'_>, rows: Option<&Vec<u32>>) -> MeaningCandidates {
   let Some(rows) = rows else {
      return MeaningCandidates::default();
   };
   let is_matched = |index: u32| read.matched.contains(&(read.range.start + index)) || hit.best_chunk == Some(index);
   let with_rows = rows.iter().enumerate().filter(|(_, &row)| row != NO_ROW).map(|(index, &row)| (index as u32, row));
   let (matched, others) = with_rows.partition(|&(index, _)| is_matched(index));

   MeaningCandidates { matched, others }
}

/// Each chunk's similarity to the plan's vector, by chunk index, for each hit of the page:
/// the chosen rows of every hit of a segment in one read, with the merged reads of
/// rescoring. A chunk that was not chosen, or has no vector, is `None`.
async fn read_similarities(
   page: &ChunkPage<'_>,
   hits: &[PageHit],
   words: &[WordReads<'_>],
   chosen: &[Vec<(u32, u32)>],
) -> Result<Vec<Vec<Option<f64>>>> {
   let segment_indexes: IndexSet<usize> = hits.iter().map(|hit| hit.segment_index).collect();
   let by_segment = try_join_all(segment_indexes.iter().map(|&segment_index| async move {
      let (Some(vector), segment) = (&page.plan.vector, &page.segments[segment_index]) else {
         return Ok::<_, QuarryError>(HashMap::new());
      };
      let mut wanted: Vec<usize> = hits
         .iter()
         .zip(chosen)
         .filter(|(hit, _)| hit.segment_index == segment_index)
         .flat_map(|(_, rows)| rows.iter().map(|&(_, row)| row as usize))
         .collect();

      wanted.sort_unstable();
      wanted.dedup();

      match (segment.reader.entry.vectors.get(&vector.field), wanted.is_empty()) {
         (Some(record), false) => read_row_similarities(segment, record, &vector.values, &wanted).await,
         _ => Ok(HashMap::new()),
      }
   }))
   .await?;

   Ok(hits
      .iter()
      .zip(words)
      .zip(chosen)
      .map(|((hit, read), rows)| {
         let found = &by_segment[segment_indexes.get_index_of(&hit.segment_index).unwrap_or_default()];
         let mut similarities = vec![None; (read.range.end - read.range.start) as usize];

         for &(index, row) in rows {
            similarities[index as usize] = found.get(&(row as usize)).copied();
         }

         similarities
      })
      .collect())
}

/// What the meaning scores of a search are divided by: 1, or with `meaningScale: search`
/// the highest meaning of the chunks that the search scores, when the highest is above 0.
fn get_meaning_divisor(page: &ChunkPage<'_>, similarities: &[Vec<Option<f64>>]) -> f64 {
   let floor = page.plan.vector.as_ref().map_or(0.0, |vector| vector.floor);
   let highest = similarities.iter().flatten().flatten().map(|&similarity| get_floored(similarity, floor));
   let most = match page.options.meaning_scale {
      MeaningScale::None => 1.0,
      MeaningScale::Search => highest.fold(0.0, f64::max),
   };

   if most > 0.0 {
      return most;
   }

   1.0
}

/// Score the chunks of a page's hits: every hit's reads of words beside the chunk rows of
/// its segment, then the vector rows of the chosen chunks, one read for each segment, then
/// each hit's scores, one hit at a time, yielding between hits so that a long page is not
/// one long poll. The meaning scores of every hit share one divisor.
pub async fn list_page_chunks(page: &ChunkPage<'_>, hits: &[PageHit]) -> Result<Vec<HitChunks>> {
   let words = try_join_all(hits.iter().map(|hit| read_words(page, hit.segment_index, hit.ordinal)));
   let (words, rows) = futures::try_join!(words, load_hit_rows(page, hits))?;
   let candidates: Vec<MeaningCandidates> =
      hits.iter().zip(&words).zip(&rows).map(|((hit, read), rows)| list_meaning_candidates(hit, read, rows.as_ref())).collect();
   let chosen = choose_meaning_chunks(&candidates, MAX_MEANING_CHUNKS, MAX_MEANING_ROWS);
   let similarities = read_similarities(page, hits, &words, &chosen).await?;
   let divisor = get_meaning_divisor(page, &similarities);
   let mut listed = Vec::with_capacity(hits.len());

   for ((hit, read), similarities) in hits.iter().zip(&words).zip(&similarities) {
      listed.push(list_hit_chunks(page, hit.segment_index, hit.ordinal, read, similarities, divisor).await?);
      tokio::task::yield_now().await;
   }

   Ok(listed)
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

/// How much a word's repeats saturate, from 0 at one occurrence towards 1, as BM25
/// saturates term frequency with k1, but without the length of the chunk. `frequency` is
/// the count of its occurrences, or with alternative weights their summed weights.
fn get_saturation(frequency: f64, k1: f64) -> f64 {
   let extra = (frequency - 1.0).max(0.0);

   if extra == 0.0 {
      return 0.0;
   }

   extra / (extra + k1)
}

/// A word's credit in a chunk: its IDF times the best weight among its positions,
/// increased by its repeats, which sum the weights (docs/query.md#chunk-scores). Without
/// alternative weights, each position weighs 1.
fn get_word_credit(idf: f64, positions: &[u32], weights: Option<(&UnitWeights, &[PositionCount])>, k1: f64) -> f64 {
   let (best, total) = match weights {
      None => (1.0, positions.len() as f64),
      Some((weights, counts)) => positions.iter().fold((0.0, 0.0), |(best, total), &position| {
         let weight = weights.get_weight(counts, position);

         (f64::max(best, weight), total + weight)
      }),
   };

   (idf * best) * (1.0 + (REPEAT_SHARE * get_saturation(total, k1)))
}

/// A text in one hit's segment: each word's IDF there, the read postings of each of the
/// word's forms that the segment holds, and what its query can earn.
struct HitText<'p> {
   text: &'p PlannedText,
   idfs: Vec<f64>,
   forms: Vec<Vec<&'p SelectedPostings>>,

   /// The text's alternative weights in the hit's chunks, `None` when its matches all weigh
   /// 1.
   weights: Option<&'p UnitWeights>,

   /// The IDF of the query positions before each position of `sequence`, and of all.
   prefix: Vec<f64>,

   /// The most that a chunk can earn: every word saturated, and the whole query a phrase.
   most: f64,

   /// The most that a chunk's words can earn: every word saturated.
   most_words: f64,
}

impl HitText<'_> {
   /// The highest share that a chunk without the whole phrase can reach: every word
   /// saturated, and a phrase of every position but the first or the last. Only a text of
   /// two words or more has a whole phrase.
   fn get_partial_ceiling(&self) -> f64 {
      let sequence = &self.text.sequence;
      let left_out = self.idfs[sequence[0]].min(self.idfs[sequence[sequence.len() - 1]]);

      1.0 - (left_out / self.most)
   }
}

/// How one chunk holds a text's words.
struct TextMatch {
   /// The IDF of each word that the chunk holds, increased by its repeats.
   words: f64,

   /// The IDF of the heaviest phrase that the chunk holds.
   run: f64,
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
   let weights = hit_text.weights.map(|weights| (weights, weights.get_counts(chunk))).filter(|(_, counts)| !counts.is_empty());

   for (word, forms) in hit_text.forms.iter().enumerate() {
      let positions = list_chunk_positions(forms, chunk);

      if !positions.is_empty() {
         words += get_word_credit(hit_text.idfs[word], &positions, weights, text.k1);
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

   TextMatch { words, run, is_whole, positions: held.len() }
}

/// A chunk's word score from its matches in each text, from 0 to 1.
///
/// With a phrase possible, each text of two words or more gives the chunk a share: the
/// words that the chunk holds, with their repeats, plus the heaviest phrase that the chunk
/// holds, of what they can earn. A chunk with the whole phrase scores above `ceiling`, the
/// highest share that a chunk without it can reach, and its own share orders it among such
/// chunks. Without a phrase possible, the share is the words that the chunk holds, with
/// their repeats, of what they can earn.
fn get_word_score(hit_texts: &[HitText<'_>], found: &[TextMatch], has_pairs: bool, ceiling: f64) -> f64 {
   let measured = hit_texts.iter().zip(found);

   if !has_pairs {
      return measured.map(|(text, found)| found.words / text.most_words).fold(0.0, f64::max);
   }

   let mut partial: f64 = 0.0;
   let mut whole: Option<f64> = None;

   for (text, found) in measured.filter(|(text, _)| text.text.words.len() > 1) {
      let share = (found.words + found.run) / text.most;

      match found.is_whole {
         true => whole = Some(whole.map_or(share, |best| best.max(share))),
         false => partial = partial.max(share),
      }
   }

   whole.map_or(partial, |whole| ceiling + ((1.0 - ceiling) * whole))
}

/// The highest share that a chunk without the whole phrase can reach in any text of two
/// words or more of a hit.
fn get_partial_ceiling(hit_texts: &[HitText<'_>]) -> f64 {
   hit_texts.iter().filter(|text| text.text.words.len() > 1).map(HitText::get_partial_ceiling).fold(0.0, f64::max)
}

/// Plan the texts of a hit's segment: each word's IDF there, from the document frequency of
/// its most common form, and the postings of its forms.
fn plan_hit_texts<'p>(
   plan: &'p ChunkPlan,
   by_key: &HashMap<(&str, &str), (u32, &'p SelectedPostings)>,
   weights: &'p [Option<UnitWeights>],
   units: f64,
) -> Vec<HitText<'p>> {
   plan
      .texts
      .iter()
      .zip(weights)
      .map(|(text, weights)| {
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
         let most_words = (1.0 + REPEAT_SHARE) * idfs.iter().sum::<f64>();
         let most = most_words + prefix[prefix.len() - 1];
         let forms = forms.into_iter().map(|held| held.into_iter().map(|(_, postings)| postings).collect()).collect();

         HitText { text, idfs, forms, weights: weights.as_ref(), prefix, most, most_words }
      })
      .collect()
}

/// One chunk's scores, before the top chunks are known.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ChunkScore {
   index: u32,
   score: f64,
   words: f64,
   meaning: Option<f64>,
   whole_phrase: bool,
   preferred: u32,
}

/// Compare chunks in their order: with `prefer` words, the chunks that hold the most come
/// first; then by chunk score, ties to the earlier chunk.
fn compare_chunks(a: &ChunkScore, b: &ChunkScore, has_prefer: bool) -> std::cmp::Ordering {
   let by_preferred = if has_prefer { b.preferred.cmp(&a.preferred) } else { std::cmp::Ordering::Equal };

   by_preferred.then(b.score.total_cmp(&a.score)).then(a.index.cmp(&b.index))
}

/// The first `count` chunks in their order.
fn keep_top(mut scores: Vec<ChunkScore>, count: usize, has_prefer: bool) -> Vec<ChunkScore> {
   if scores.len() > count && count > 0 {
      scores.select_nth_unstable_by(count - 1, |a, b| compare_chunks(a, b, has_prefer));
      scores.truncate(count);
   }

   scores.sort_by(|a, b| compare_chunks(a, b, has_prefer));
   scores
}

/// Positions measured between two yields, so that one long hit is not one long poll.
const POSITIONS_PER_YIELD: usize = 1 << 16;

/// Score every chunk of a hit and give its top chunks, from what `read_words` read and the
/// similarity of each chunk. `divisor` is what the search divides meaning scores by.
async fn list_hit_chunks(
   page: &ChunkPage<'_>,
   segment_index: usize,
   ordinal: u32,
   read: &WordReads<'_>,
   similarities: &[Option<f64>],
   divisor: f64,
) -> Result<HitChunks> {
   let segment = &page.segments[segment_index];
   let range = read.range;
   let options = page.options;
   let empty = SelectedPostings::default();
   let by_key: HashMap<(&str, &str), (u32, &SelectedPostings)> = read
      .reads
      .keys()
      .zip(&read.postings)
      .filter_map(|((field_variant, token), found)| {
         found.as_ref().map(|(frequency, postings)| ((field_variant.as_str(), *token), (*frequency, postings)))
      })
      .collect();
   let term_postings = list_term_postings(&read.term_indexes, &read.postings, &empty);
   let preferred = count_preferred(&options.prefer, &read.chunk_terms, &term_postings);
   let matched = &read.matched;
   let hit_texts = plan_hit_texts(page.plan, &by_key, &read.weights, segment.reader.entry.chunk_count as f64);
   let ceiling = get_partial_ceiling(&hit_texts);
   let floor = page.plan.vector.as_ref().map_or(0.0, |vector| vector.floor);
   let mut scores: Vec<ChunkScore> = Vec::with_capacity((range.end - range.start) as usize);
   let mut found: Vec<TextMatch> = Vec::with_capacity(hit_texts.len());
   let mut measured = 0;

   for chunk in range.start..range.end {
      if measured >= POSITIONS_PER_YIELD {
         tokio::task::yield_now().await;
         measured = 0;
      }

      let index = chunk - range.start;

      found.clear();

      if matched.contains(&chunk) {
         found.extend(hit_texts.iter().map(|text| match_text(text, chunk, page.plan.step)));
      }

      let words = get_word_score(&hit_texts, &found, page.plan.has_pairs, ceiling);
      let meaning = similarities[index as usize].map(|similarity| get_floored(similarity, floor) / divisor);

      measured += found.iter().map(|found| found.positions).sum::<usize>();
      scores.push(ChunkScore {
         index,
         score: meaning.map_or(words, |meaning| (options.weight * meaning) + ((1.0 - options.weight) * words)),
         words,
         meaning,
         whole_phrase: found.iter().any(|found| found.is_whole),
         preferred: preferred.get(&chunk).copied().unwrap_or(0),
      });
   }

   let references = get_row_chunks(&read.row);
   let mut top = Vec::with_capacity(options.returned);

   for score in keep_top(scores, options.returned, !options.prefer.is_empty()) {
      let reference = references.and_then(|references| references.get(score.index as usize));
      let get_text = |name: &str| reference.and_then(|reference| reference.get(name)).and_then(|value| value.as_str()).map(str::to_string);
      let Some(key) = get_text("key") else {
         return Err(QuarryError::CorruptData(format!("the document store row of ordinal {ordinal} has no chunk {}", score.index)));
      };
      let highlights = match page.highlight {
         Some(_) => Some(list_chunk_highlights(page, read, &by_key, range.start + score.index)?),
         None => None,
      };

      top.push(HitChunk {
         key,
         anchor: get_text("anchor"),
         score: score.score,
         words: score.words,
         meaning: score.meaning,
         whole_phrase: score.whole_phrase,
         highlights,
         match_info: None,
         index: score.index,
      });
   }

   Ok(HitChunks { chunk_count: range.end - range.start, matched_chunks: matched.len() as u32, chunks: top })
}

/// A chunk's highlights in the highlighted chunk-unit field variants.
fn list_chunk_highlights(
   page: &ChunkPage<'_>,
   read: &WordReads<'_>,
   by_key: &HashMap<(&str, &str), (u32, &SelectedPostings)>,
   chunk: u32,
) -> Result<Vec<Highlight>> {
   let built = read.fields.iter().map(|field| {
      let request = &page.held_tokens[field.variant];
      let matches = list_chunk_matches(field, chunk, request, by_key);
      let group = field.spans.and_then(|(store, _)| read.groups.get(&(chunk / store.units_per_group))).map(|group| (group.as_ref(), chunk));

      build_highlight(field, matches, request, group)
   });

   built.filter_map(Result::transpose).collect()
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

   fn chunk(index: u32, score: f64, preferred: u32) -> ChunkScore {
      ChunkScore { index, score, words: 0.0, meaning: None, whole_phrase: false, preferred }
   }

   fn list_indexes(scores: &[ChunkScore]) -> Vec<u32> {
      scores.iter().map(|score| score.index).collect()
   }

   #[test]
   fn a_word_s_credit_without_weights_saturates_its_repeats() {
      assert_eq!(get_word_credit(2.0, &[1, 4], None, 1.2), 2.0 * (1.0 + (0.5 * (1.0 / 2.2))));
      assert_eq!(get_word_credit(2.0, &[1], None, 1.2), 2.0);
   }

   #[test]
   fn saturation_starts_at_0_and_stays_below_1() {
      assert_eq!(get_saturation(0.0, 1.2), 0.0);
      assert_eq!(get_saturation(1.0, 1.2), 0.0);
      assert_eq!(get_saturation(2.0, 1.2), 1.0 / 2.2);
      assert_eq!(get_saturation(1.25, 1.2), 0.25 / 1.45);
      assert!(get_saturation(1_000_000.0, 1.2) < 1.0);
   }

   #[test]
   fn orders_by_preferred_words_only_when_the_request_prefers() {
      let chunks = vec![chunk(0, 0.2, 1), chunk(1, 0.9, 0), chunk(2, 0.2, 2), chunk(3, 0.9, 0)];

      assert_eq!(list_indexes(&keep_top(chunks.clone(), 4, true)), vec![2, 0, 1, 3]);
      assert_eq!(list_indexes(&keep_top(chunks.clone(), 4, false)), vec![1, 3, 0, 2]);
      assert_eq!(list_indexes(&keep_top(chunks.clone(), 2, false)), vec![1, 3]);
      assert_eq!(list_indexes(&keep_top(chunks, 9, true)), vec![2, 0, 1, 3]);
   }

   fn candidates(matched: &[u32], others: &[u32]) -> MeaningCandidates {
      let rows = |indexes: &[u32]| indexes.iter().map(|&index| (index, index + 100)).collect();

      MeaningCandidates { matched: rows(matched), others: rows(others) }
   }

   fn list_chosen(chosen: &[Vec<(u32, u32)>]) -> Vec<Vec<u32>> {
      chosen.iter().map(|rows| rows.iter().map(|(index, _)| *index).collect()).collect()
   }

   #[test]
   fn each_hit_scores_its_matched_chunks_first_up_to_its_limit() {
      let chosen = choose_meaning_chunks(&[candidates(&[7], &[0, 1, 2, 3])], 3, 100);

      assert_eq!(list_chosen(&chosen), vec![vec![7, 0, 1]]);
      assert_eq!(chosen[0][0], (7, 107));
   }

   #[test]
   fn the_page_scores_the_matched_chunks_of_every_hit_before_any_other() {
      let hits = [candidates(&[4], &[0, 1, 2]), candidates(&[5, 6], &[0, 1])];

      assert_eq!(list_chosen(&choose_meaning_chunks(&hits, 10, 5)), vec![vec![4, 0, 1], vec![5, 6]]);
      assert_eq!(list_chosen(&choose_meaning_chunks(&hits, 10, 2)), vec![vec![4], vec![5]]);
      assert_eq!(list_chosen(&choose_meaning_chunks(&hits, 10, 0)), vec![Vec::<u32>::new(), Vec::new()]);
   }
}
