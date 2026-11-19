//! An epoch's merged word lists, indexed for the lookups wildcards and repair make
//! (docs/query.md#wildcards-and-repair): a word's document count, the most common words
//! with a prefix, the nearest words by edit distance, and splits into two words.

use std::collections::HashMap;

use unicode_normalization::char::decompose_canonical;

use crate::formats::word_list::{VariantWords, WordCounts, WordList};

/// Which facet counts apply to a request: for each filtered facet field, the facet keys of
/// the values it allows. Empty when the request filters on no facet field.
pub type FacetScope = Vec<Vec<u32>>;

struct IndexedVariant {
   words: VariantWords,

   /// Word indexes by length in characters, each list in word order.
   by_length: Vec<Vec<u32>>,
}

/// The merged word lists of one epoch.
pub struct Vocabulary {
   facet_keys: HashMap<(String, String), u32>,
   variants: HashMap<String, IndexedVariant>,
}

/// A replacement for a word: one word, or two when the typed word splits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
   pub words: Vec<String>,
   pub documents: u32,

   /// How unlikely the typo is (`get_typo_cost`), or `TYPO_SPLIT` for a split.
   pub cost: usize,
}

/// The typo cost of an ordinary edit. A likelier mistake costs less and a rarer one more.
const TYPO_EDIT: usize = 2;
const TYPO_LIKELY: usize = 1;
const TYPO_FIRST_LETTER: usize = 1;

/// A split is one edit, the missing space, and a little more, since so many short strings
/// are words that a split often finds two that were never meant together.
const TYPO_SPLIT: usize = TYPO_EDIT + 1;

impl Vocabulary {
   pub fn new(list: WordList) -> Vocabulary {
      let facet_keys = list.facet_keys.into_iter().enumerate().map(|(id, key)| (key, id as u32)).collect();
      let variants = list
         .variants
         .into_iter()
         .map(|(name, words)| {
            let mut by_length: Vec<Vec<u32>> = Vec::new();

            for (index, word) in words.words.iter().enumerate() {
               let length = word.chars().count();

               if by_length.len() <= length {
                  by_length.resize_with(length + 1, Vec::new);
               }
               by_length[length].push(index as u32);
            }
            (name, IndexedVariant { words, by_length })
         })
         .collect();

      Vocabulary { facet_keys, variants }
   }

   /// About how many bytes the decoded lists hold, for the cache's accounting.
   pub fn get_size(&self) -> u64 {
      let per_word = std::mem::size_of::<String>() + std::mem::size_of::<WordCounts>() + std::mem::size_of::<u32>();

      self
         .variants
         .values()
         .map(|variant| {
            let text: usize = variant.words.words.iter().map(String::len).sum();
            let facets: usize = variant.words.counts.iter().map(|counts| counts.facets.len() * 8).sum();

            (variant.words.words.len() * per_word + text + facets) as u64
         })
         .sum()
   }

   /// Whether the epoch lists words for a variant.
   pub fn has_variant(&self, variant: &str) -> bool {
      self.variants.contains_key(variant)
   }

   /// The facet scope of a request's `anyOf` filters, as (field, allowed values).
   pub fn get_facet_scope<'a>(&self, filters: impl IntoIterator<Item = (&'a str, &'a [String])>) -> FacetScope {
      filters
         .into_iter()
         .filter(|(field, _)| self.facet_keys.keys().any(|(facet, _)| facet == field))
         .map(|(field, values)| {
            values.iter().filter_map(|value| self.facet_keys.get(&(field.to_string(), value.clone())).copied()).collect()
         })
         .collect()
   }

   fn get_count(&self, variant: &IndexedVariant, index: usize, scope: &FacetScope) -> u32 {
      let counts = &variant.words.counts[index];

      // A document with several allowed values counts toward each, so a field's sum can
      // overcount; across fields, the smallest sum bounds the documents that pass them all.
      scope
         .iter()
         .map(|keys| counts.facets.iter().filter(|(key, _)| keys.contains(key)).map(|&(_, documents)| documents).sum::<u32>())
         .min()
         .unwrap_or(counts.documents)
   }

   /// How many counted documents in scope hold a word.
   pub fn count(&self, variant: &str, word: &str, scope: &FacetScope) -> u32 {
      let Some(indexed) = self.variants.get(variant) else {
         return 0;
      };

      match indexed.words.words.binary_search_by(|other| other.as_str().cmp(word)) {
         Ok(index) => self.get_count(indexed, index, scope),
         Err(_) => 0,
      }
   }

   /// The most common words in scope that start with a prefix, most common first, then in
   /// word order.
   pub fn list_prefixed(&self, variant: &str, prefix: &str, limit: usize, scope: &FacetScope) -> Vec<String> {
      let Some(indexed) = self.variants.get(variant) else {
         return Vec::new();
      };

      let words = &indexed.words.words;
      let start = words.partition_point(|word| word.as_str() < prefix);
      let mut found: Vec<(u32, usize)> = (start..words.len())
         .take_while(|&index| words[index].starts_with(prefix))
         .map(|index| (self.get_count(indexed, index, scope), index))
         .filter(|&(documents, _)| documents > 0)
         .collect();

      found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
      found.into_iter().take(limit).map(|(_, index)| words[index].clone()).collect()
   }

   /// The nearest word in scope within `max_edits` of `word` that at least `min_documents`
   /// hold: the lowest typo cost, then the most documents, then word order. A word never replaces itself, and a candidate
   /// keeps the letter under each accent the word has, since a typed accent is deliberate:
   /// an accent may change or drop, but the letter may not.
   pub fn find_nearest(&self, variant: &str, word: &str, max_edits: usize, min_documents: u32, scope: &FacetScope) -> Option<Candidate> {
      let indexed = self.variants.get(variant)?;
      let typed: Vec<char> = word.chars().collect();
      let accented: Vec<char> = typed.iter().filter_map(|&character| get_accented_base(character)).collect();
      let low = typed.len().saturating_sub(max_edits);
      let high = (typed.len() + max_edits).min(indexed.by_length.len().saturating_sub(1));
      let mut best: Option<(usize, u32, u32)> = None;
      let mut scratch = EditScratch::default();

      for length in low..=high {
         for &index in &indexed.by_length[length] {
            let candidate = &indexed.words.words[index as usize];

            if candidate == word || !is_keeping_letters(&accented, candidate) {
               continue;
            }

            if scratch.measure(&typed, candidate, max_edits).is_none() {
               continue;
            }

            let documents = self.get_count(indexed, index as usize, scope);
            let cost = get_typo_cost(&typed, &scratch.other);
            let is_better = best.is_none_or(|(best_cost, best_documents, best_index)| {
               (cost, std::cmp::Reverse(documents), index) < (best_cost, std::cmp::Reverse(best_documents), best_index)
            });

            if documents >= min_documents.max(1) && is_better {
               best = Some((cost, documents, index));
            }
         }
      }

      best.map(|(cost, documents, index)| Candidate { words: vec![indexed.words.words[index as usize].clone()], documents, cost })
   }

   /// The best split of `word` into two words in scope, each at least `min_part` characters
   /// and in at least `min_documents` documents: the split whose rarer part is in the most.
   pub fn find_split(&self, variant: &str, word: &str, min_part: usize, min_documents: u32, scope: &FacetScope) -> Option<Candidate> {
      let boundaries: Vec<usize> = word.char_indices().map(|(at, _)| at).skip(min_part).collect();
      let characters = word.chars().count();
      let mut best: Option<Candidate> = None;

      for (offset, &at) in boundaries.iter().enumerate() {
         if characters - (offset + min_part) < min_part {
            break;
         }

         let (left, right) = word.split_at(at);
         let documents = self.count(variant, left, scope).min(self.count(variant, right, scope));

         if documents >= min_documents.max(1) && best.as_ref().is_none_or(|best| documents > best.documents) {
            best = Some(Candidate { words: vec![left.to_string(), right.to_string()], documents, cost: TYPO_SPLIT });
         }
      }

      best
   }
}

/// The letter under a character's accent, or `None` when it has no accent.
fn get_accented_base(character: char) -> Option<char> {
   let mut base = None;
   let mut is_accented = false;

   decompose_canonical(character, |part| match part as u32 {
      0x0300..=0x036F => is_accented = true,
      _ => base = base.or(Some(part)),
   });
   base.filter(|_| is_accented)
}

/// Whether `candidate` holds each of `letters`, with or without an accent, as many times.
fn is_keeping_letters(letters: &[char], candidate: &str) -> bool {
   letters.is_empty() || {
      let mut held: Vec<char> = candidate.chars().map(|character| get_accented_base(character).unwrap_or(character)).collect();

      letters.iter().all(|letter| held.iter().position(|other| other == letter).map(|at| held.swap_remove(at)).is_some())
   }
}

/// How likely `typed` is a mistyping of `candidate`, as an edit distance where each edit
/// costs `TYPO_EDIT`, but a doubled or undoubled letter or a changed accent costs only
/// `TYPO_LIKELY`, and an edit at the first letter costs `TYPO_FIRST_LETTER` more: typists
/// often double a letter wrong and seldom get the first one wrong.
pub fn get_typo_cost(typed: &[char], candidate: &[char]) -> usize {
   let is_doubled = |word: &[char], at: usize| (at > 0 && word[at - 1] == word[at]) || word.get(at + 1) == Some(&word[at]);
   let get_extra = |at: usize| if at == 0 { TYPO_FIRST_LETTER } else { 0 };
   let delete = |at: usize| (if is_doubled(typed, at) { TYPO_LIKELY } else { TYPO_EDIT }) + get_extra(at);
   let insert = |at: usize| (if is_doubled(candidate, at) { TYPO_LIKELY } else { TYPO_EDIT }) + get_extra(at);
   let substitute = |i: usize, j: usize| {
      let fold = |character: char| get_accented_base(character).unwrap_or(character);
      let cost = match (typed[i], candidate[j]) {
         (a, b) if a == b => return 0,
         (a, b) if fold(a) == fold(b) => TYPO_LIKELY,
         _ => TYPO_EDIT,
      };

      cost + if i == 0 && j == 0 { TYPO_FIRST_LETTER } else { 0 }
   };
   let width = candidate.len() + 1;
   let mut costs = vec![0; (typed.len() + 1) * width];

   for j in 1..width {
      costs[j] = costs[j - 1] + insert(j - 1);
   }
   for i in 1..=typed.len() {
      costs[i * width] = costs[(i - 1) * width] + delete(i - 1);
      for j in 1..width {
         let mut cost = (costs[(i - 1) * width + j] + delete(i - 1))
            .min(costs[i * width + j - 1] + insert(j - 1))
            .min(costs[(i - 1) * width + j - 1] + substitute(i - 1, j - 1));

         if i > 1 && j > 1 && typed[i - 1] == candidate[j - 2] && typed[i - 2] == candidate[j - 1] {
            cost = cost.min(costs[(i - 2) * width + j - 2] + TYPO_EDIT);
         }
         costs[i * width + j] = cost;
      }
   }

   costs[typed.len() * width + candidate.len()]
}

/// Whether a word is written in a script that runs words together, where a missing space is
/// a likelier mistake than a wrong letter: Hangul, kana, or Han characters.
pub fn is_dense_script(word: &str) -> bool {
   word.chars().any(|character| {
      matches!(character as u32,
         0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF
         | 0x3040..=0x30FF
         | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF)
   })
}

/// Buffers one scan of many candidates reuses, so each comparison allocates nothing.
#[derive(Default)]
struct EditScratch {
   other: Vec<char>,
   before: Vec<usize>,
   previous: Vec<usize>,
   current: Vec<usize>,
}

impl EditScratch {
   fn measure(&mut self, typed: &[char], candidate: &str, limit: usize) -> Option<usize> {
      self.other.clear();
      self.other.extend(candidate.chars());
      get_edit_distance_with(typed, &self.other, limit, &mut self.before, &mut self.previous, &mut self.current)
   }
}

/// The edit distance between two words, counting a swap of neighboring letters as one edit
/// (optimal string alignment), or `None` when it exceeds `limit`.
pub fn get_edit_distance(a: &[char], b: &[char], limit: usize) -> Option<usize> {
   get_edit_distance_with(a, b, limit, &mut Vec::new(), &mut Vec::new(), &mut Vec::new())
}

fn get_edit_distance_with(
   a: &[char],
   b: &[char],
   limit: usize,
   before: &mut Vec<usize>,
   previous: &mut Vec<usize>,
   current: &mut Vec<usize>,
) -> Option<usize> {
   if a.len().abs_diff(b.len()) > limit {
      return None;
   }

   let width = b.len() + 1;

   before.clear();
   before.resize(width, 0);
   previous.clear();
   previous.extend(0..width);
   current.clear();
   current.resize(width, 0);

   for i in 1..=a.len() {
      current[0] = i;

      let mut row_min = current[0];

      for j in 1..=b.len() {
         let cost = usize::from(a[i - 1] != b[j - 1]);
         let mut value = (previous[j] + 1).min(current[j - 1] + 1).min(previous[j - 1] + cost);

         if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
            value = value.min(before[j - 2] + 1);
         }
         current[j] = value;
         row_min = row_min.min(value);
      }

      if row_min > limit {
         return None;
      }
      std::mem::swap(before, previous);
      std::mem::swap(previous, current);
   }

   Some(previous[b.len()]).filter(|&distance| distance <= limit)
}

#[cfg(test)]
mod tests {
   use super::*;

   type TestWord<'a> = (&'a str, u32, &'a [(u32, u32)]);

   fn vocabulary(words: &[TestWord<'_>]) -> Vocabulary {
      let mut sorted: Vec<&TestWord<'_>> = words.iter().collect();

      sorted.sort_by_key(|(word, _, _)| *word);
      Vocabulary::new(WordList {
         facet_keys: vec![("site".to_string(), "www".to_string()), ("site".to_string(), "docs".to_string())],
         variants: vec![(
            "exact".to_string(),
            VariantWords {
               words: sorted.iter().map(|(word, _, _)| word.to_string()).collect(),
               counts: sorted.iter().map(|(_, documents, facets)| WordCounts { documents: *documents, facets: facets.to_vec() }).collect(),
            },
         )],
      })
   }

   fn distance(a: &str, b: &str, limit: usize) -> Option<usize> {
      get_edit_distance(&a.chars().collect::<Vec<_>>(), &b.chars().collect::<Vec<_>>(), limit)
   }

   #[test]
   fn edit_distance_counts_a_swap_and_an_accent_as_one_edit() {
      assert_eq!(distance("gardene", "gardener", 2), Some(1));
      assert_eq!(distance("teh", "the", 2), Some(1));
      assert_eq!(distance("educacion", "educación", 1), Some(1));
      assert_eq!(distance("kitten", "sitting", 2), None);
      assert_eq!(distance("kitten", "sitting", 3), Some(3));
   }

   #[test]
   fn a_prefix_lists_its_most_common_words_in_scope() {
      let words =
         vocabulary(&[("gardener", 9, &[(0, 9)]), ("gardener's", 3, &[(0, 1), (1, 2)]), ("garb", 2, &[(1, 2)]), ("gates", 8, &[(0, 8)])]);
      let www = words.get_facet_scope([("site", &["www".to_string()][..])]);

      assert_eq!(words.list_prefixed("exact", "gar", 2, &Vec::new()), vec!["gardener", "gardener's"]);
      assert_eq!(words.list_prefixed("exact", "gar", 5, &www), vec!["gardener", "gardener's"]);
      assert_eq!(words.count("exact", "garb", &www), 0);
   }

   #[test]
   fn the_nearest_word_prefers_fewer_edits_then_more_documents() {
      let words = vocabulary(&[("gardener", 9, &[]), ("garlic", 4, &[]), ("boat", 5, &[]), ("boats", 1, &[]), ("bots", 3, &[])]);

      assert_eq!(words.find_nearest("exact", "gardene", 1, 0, &Vec::new()).unwrap().words, vec!["gardener"]);
      assert_eq!(words.find_nearest("exact", "bota", 1, 0, &Vec::new()).unwrap().words, vec!["boat"]);
      assert_eq!(words.find_nearest("exact", "boat", 1, 0, &Vec::new()).unwrap().words, vec!["boats"]);
      assert!(words.find_nearest("exact", "xyz", 1, 0, &Vec::new()).is_none());
   }

   #[test]
   fn the_nearest_word_and_a_split_skip_words_too_rare_to_use() {
      let words = vocabulary(&[("tattoo", 2, &[]), ("taboo", 30, &[]), ("over", 50, &[]), ("thinking", 4, &[])]);

      assert_eq!(words.find_nearest("exact", "tatoo", 1, 0, &Vec::new()).unwrap().words, vec!["tattoo"]);
      assert_eq!(words.find_nearest("exact", "tatoo", 1, 10, &Vec::new()).unwrap().words, vec!["taboo"]);
      assert!(words.find_split("exact", "overthinking", 3, 10, &Vec::new()).is_none());
   }

   fn typo_cost(typed: &str, candidate: &str) -> usize {
      get_typo_cost(&typed.chars().collect::<Vec<_>>(), &candidate.chars().collect::<Vec<_>>())
   }

   #[test]
   fn a_doubled_letter_or_an_accent_costs_less_than_another_edit_and_the_first_letter_more() {
      assert_eq!(typo_cost("tatoo", "tattoo"), TYPO_LIKELY);
      assert_eq!(typo_cost("tatoo", "taboo"), TYPO_EDIT);
      assert_eq!(typo_cost("widdows", "widows"), TYPO_LIKELY);
      assert_eq!(typo_cost("educacion", "educación"), TYPO_LIKELY);
      assert_eq!(typo_cost("bood", "good"), TYPO_EDIT + TYPO_FIRST_LETTER);
      assert_eq!(typo_cost("bood", "blood"), TYPO_EDIT);
      assert_eq!(typo_cost("teh", "the"), TYPO_EDIT);
   }

   #[test]
   fn the_nearest_word_keeps_the_letter_under_each_typed_accent() {
      let words = vocabulary(&[("sperm", 9, &[]), ("spera", 2, &[]), ("amor", 20, &[]), ("anos", 3, &[])]);

      assert_eq!(words.find_nearest("exact", "sperá", 1, 0, &Vec::new()).unwrap().words, vec!["spera"]);
      assert_eq!(words.find_nearest("exact", "añor", 2, 0, &Vec::new()).unwrap().words, vec!["anos"]);
      assert_eq!(words.find_nearest("exact", "spern", 1, 0, &Vec::new()).unwrap().words, vec!["sperm"]);
   }

   #[test]
   fn a_split_takes_the_parts_whose_rarer_part_is_most_common() {
      let words =
         vocabulary(&[("선생님", 50, &[]), ("의", 90, &[]), ("선생", 30, &[]), ("님의", 2, &[]), ("오늘", 20, &[]), ("날씨", 10, &[])]);

      assert_eq!(words.find_split("exact", "오늘날씨", 2, 0, &Vec::new()).unwrap().words, vec!["오늘", "날씨"]);
      assert!(words.find_split("exact", "선생님의", 2, 0, &Vec::new()).is_some_and(|split| split.words == vec!["선생", "님의"]));
      assert!(is_dense_script("오늘날씨") && !is_dense_script("gardener"));
   }
}
