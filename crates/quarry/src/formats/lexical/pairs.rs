//! Pair terms: order-independent keys for adjacent tokens where at least one token is a
//! common word, so a phrase made of common words becomes a rare term BM25 can weigh
//! (docs/ranking.md#pair-terms).

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::formats::token_position::{list_distinct_words, list_token_groups, TokenList, TokenPosition};

/// Separates the two tokens of a pair key; producers' tokens never hold it.
const PAIR_SEPARATOR: char = '\u{0000}';

/// Queries with more distinct tokens than this pair only tokens at most 3 apart.
pub const MAX_ALL_PAIRS_TOKENS: usize = 8;

const NEARBY_PAIR_GAP: usize = 3;

/// Compare strings as JS `<` does: by UTF-16 code units, which differs from Rust's byte
/// order for characters above U+FFFF against those from U+E000 to U+FFFF.
pub fn compare_utf16(a: &str, b: &str) -> Ordering {
   if a.is_ascii() && b.is_ascii() {
      return a.cmp(b);
   }
   a.encode_utf16().cmp(b.encode_utf16())
}

/// Get the key of an unordered token pair: the same key for (a, b) and (b, a).
pub fn get_pair_token(first: &str, second: &str) -> String {
   let (low, high) = if compare_utf16(first, second) == Ordering::Less { (first, second) } else { (second, first) };
   let mut key = String::with_capacity(low.len() + high.len() + 1);

   key.push_str(low);
   key.push(PAIR_SEPARATOR);
   key.push_str(high);
   key
}

/// List the pair tokens of one value or child, in order: one position per adjacent pair of
/// positions that yields a pair, holding a pair for each combination of their alternatives
/// that has two distinct tokens and includes a common word. `positions` are the source
/// variant's. Alternatives at one position never pair with each other.
pub fn list_text_pairs(positions: &[TokenPosition], common: &HashSet<String>) -> TokenList {
   positions
      .windows(2)
      .filter_map(|pair| {
         let tokens: Vec<String> = pair[0]
            .tokens()
            .iter()
            .flat_map(|first| pair[1].tokens().iter().map(move |second| (first.as_str(), second.as_str())))
            .filter(|(first, second)| first != second && (common.contains(*first) || common.contains(*second)))
            .map(|(first, second)| get_pair_token(first, second))
            .collect();

         TokenPosition::from_generated(tokens)
      })
      .collect()
}

/// Choose the common words from per-unit token lists: tokens in more than `share` of the
/// units, the most frequent first, at most `limit`, ties broken by token order. Returns
/// them sorted.
pub fn choose_common_words<U, S>(units: impl IntoIterator<Item = U>, share: f64, limit: usize) -> Vec<String>
where
   U: AsRef<[S]>,
   S: AsRef<str>,
{
   let mut frequencies: HashMap<String, u32> = HashMap::new();
   let mut count = 0usize;

   for unit in units {
      let tokens = unit.as_ref();
      let mut seen: HashSet<&str> = HashSet::with_capacity(tokens.len());

      count += 1;

      for token in tokens.iter().map(AsRef::as_ref) {
         if !seen.insert(token) {
            continue;
         }

         match frequencies.get_mut(token) {
            Some(frequency) => *frequency += 1,
            None => {
               frequencies.insert(token.to_string(), 1);
            }
         }
      }
   }

   choose_common_words_by_frequency(frequencies, count, share, limit)
}

/// Choose the common words from document frequencies already counted: each token's
/// number of units, out of `count` units. Returns them sorted.
pub fn choose_common_words_by_frequency<K, F>(
   frequencies: impl IntoIterator<Item = (K, F)>,
   count: usize,
   share: f64,
   limit: usize,
) -> Vec<String>
where
   K: AsRef<str>,
   F: Borrow<u32>,
{
   let mut chosen: Vec<(K, u32)> = frequencies
      .into_iter()
      .map(|(token, frequency)| (token, *frequency.borrow()))
      .filter(|(_, frequency)| f64::from(*frequency) / (count as f64) > share)
      .collect();

   chosen.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| compare_utf16(a.0.as_ref(), b.0.as_ref())));
   chosen.truncate(limit);

   let mut words: Vec<String> = chosen.into_iter().map(|(token, _)| token.as_ref().to_string()).collect();

   words.sort_by(|a, b| compare_utf16(a, b));
   words
}

/// A query's pair token. Pairs from the same two words, when those words hold alternatives,
/// share a group: they are alternatives too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryPair {
   pub token: String,
   pub group: Option<u32>,
}

/// List a query's pair tokens: every pair of tokens from two distinct query words that
/// includes a common word, so any order the searcher types matches; long queries pair only
/// nearby words. Returns the distinct pair tokens in first-seen order.
pub fn list_query_pairs(positions: &[TokenPosition], common: &HashSet<String>) -> Vec<QueryPair> {
   let words = list_distinct_words(positions);
   let max_gap = if words.len() > MAX_ALL_PAIRS_TOKENS { NEARBY_PAIR_GAP } else { words.len() };
   let mut word_pairs: TokenList = Vec::new();

   for i in 0..words.len() {
      for j in (i + 1)..words.len().min(i + max_gap + 1) {
         let mut tokens: Vec<String> = Vec::new();

         for first in words[i].tokens() {
            for second in words[j].tokens() {
               if first != second && (common.contains(first) || common.contains(second)) {
                  tokens.push(get_pair_token(first, second));
               }
            }
         }

         word_pairs.extend(TokenPosition::from_generated(tokens));
      }
   }

   list_token_groups(&word_pairs)
      .into_iter()
      .enumerate()
      .flat_map(|(index, tokens)| {
         let group = (tokens.len() > 1).then_some(index as u32);

         tokens.into_iter().map(move |token| QueryPair { token: token.to_string(), group })
      })
      .collect()
}

#[cfg(test)]
mod tests {
   use super::*;

   fn set(words: &[&str]) -> HashSet<String> {
      words.iter().map(|word| word.to_string()).collect()
   }

   fn list_flat_query_pairs(tokens: &[&str], common: &HashSet<String>) -> Vec<String> {
      let positions: TokenList = tokens.iter().map(|token| TokenPosition::from(*token)).collect();

      list_query_pairs(&positions, common).into_iter().map(|pair| pair.token).collect()
   }

   #[test]
   fn orders_pair_tokens() {
      assert_eq!(get_pair_token("of", "lake"), "lake\u{0}of");
      assert_eq!(get_pair_token("lake", "of"), "lake\u{0}of");

      // U+FF21 sorts after U+1F600 in bytes but before it in UTF-16 code units.
      assert_eq!(get_pair_token("\u{1F600}", "\u{FF21}"), "\u{1F600}\u{0}\u{FF21}");
   }

   #[test]
   fn lists_query_pairs() {
      let common = set(&["the", "of"]);

      assert_eq!(list_flat_query_pairs(&["lake", "of", "bay"], &common), vec!["lake\u{0}of", "bay\u{0}of"]);
      assert!(list_flat_query_pairs(&["lake", "bay"], &common).is_empty());
      assert_eq!(list_flat_query_pairs(&["the", "the", "end"], &common), vec!["end\u{0}the"]);
   }

   #[test]
   fn query_pairs_from_two_words_with_alternatives_share_a_group() {
      let common = set(&["the"]);
      let positions: TokenList = serde_json::from_value(serde_json::json!(["the", ["run", "ran"], "fast"])).unwrap();
      let pairs = list_query_pairs(&positions, &common);

      assert_eq!(
         pairs,
         vec![
            QueryPair { token: "run\u{0}the".to_string(), group: Some(0) },
            QueryPair { token: "ran\u{0}the".to_string(), group: Some(0) },
            QueryPair { token: "fast\u{0}the".to_string(), group: None },
         ]
      );
   }

   #[test]
   fn alternatives_of_one_query_word_never_pair() {
      let positions: TokenList = serde_json::from_value(serde_json::json!([["the", "of"]])).unwrap();

      assert!(list_query_pairs(&positions, &set(&["the", "of"])).is_empty());
   }

   #[test]
   fn lists_text_pairs() {
      let common = set(&["the", "of"]);

      let flat = |tokens: &[&str]| -> TokenList { tokens.iter().map(|token| TokenPosition::from(*token)).collect() };

      assert_eq!(list_text_pairs(&flat(&["lake", "of", "the", "bay", "bay"]), &common), vec!["lake\u{0}of", "of\u{0}the", "bay\u{0}the"]);
      assert!(list_text_pairs(&flat(&["the", "the"]), &common).is_empty());
      assert!(list_text_pairs(&[], &common).is_empty());
   }

   #[test]
   fn pairs_cross_positions_and_never_pair_within_one() {
      let common = set(&["of"]);
      let positions: TokenList = serde_json::from_value(serde_json::json!([["lake", "lakes"], "of", ["bay", "bays"], "x"])).unwrap();
      let pairs = list_text_pairs(&positions, &common);

      assert_eq!(pairs.len(), 2);
      assert_eq!(pairs[0].tokens(), ["lake\u{0}of", "lakes\u{0}of"]);
      assert_eq!(pairs[1].tokens(), ["bay\u{0}of", "bays\u{0}of"]);
   }

   #[test]
   fn an_empty_position_breaks_text_pairs_but_not_query_pairs() {
      let common = set(&["of"]);
      let positions: TokenList = serde_json::from_value(serde_json::json!(["lake", null, "of", "bay", null])).unwrap();
      let query = list_query_pairs(&positions, &common).into_iter().map(|pair| pair.token).collect::<Vec<_>>();

      assert_eq!(list_text_pairs(&positions, &common), vec!["bay\u{0}of"]);
      assert_eq!(query, vec!["lake\u{0}of", "bay\u{0}of"]);
   }

   #[test]
   fn chooses_common_words() {
      let units = vec![vec!["a", "b", "c", "c"], vec!["b", "c"], vec!["c", "d"], vec!["b"]];

      // c and b are in 3 of 4 units, a and d in 1; ties go by token order.
      assert_eq!(choose_common_words(&units, 0.5, 10), vec!["b", "c"]);
      assert_eq!(choose_common_words(&units, 0.2, 3), vec!["a", "b", "c"]);
      assert_eq!(choose_common_words(&units, 0.75, 10), Vec::<String>::new());

      let frequencies: HashMap<String, u32> = [("x".to_string(), 3), ("\u{FF21}".to_string(), 3), ("\u{1F600}".to_string(), 3)].into();

      assert_eq!(choose_common_words_by_frequency(&frequencies, 4, 0.5, 2), vec!["x", "\u{1F600}"]);
   }

   #[test]
   fn long_queries_pair_only_nearby_tokens() {
      let tokens = ["the", "a", "b", "c", "d", "e", "f", "g", "h"];
      let pairs = list_flat_query_pairs(&tokens, &set(&["the"]));

      assert_eq!(pairs, vec!["a\u{0}the", "b\u{0}the", "c\u{0}the"]);
   }
}
