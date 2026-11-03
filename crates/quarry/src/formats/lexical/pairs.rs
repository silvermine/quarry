//! Pair terms: order-independent keys for adjacent tokens where at least one token is a
//! common word, so a phrase made of common words becomes a rare term BM25 can weigh
//! (docs/ranking.md#pair-terms).

use std::cmp::Ordering;
use std::collections::HashSet;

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

/// List a query's pair tokens: every pair of distinct query tokens that includes a common
/// word, so any order the searcher types matches; long queries pair only nearby tokens.
/// Returns the distinct pair tokens in first-seen order.
pub fn list_query_pairs<S: AsRef<str>>(tokens: &[S], common: &HashSet<String>) -> Vec<String> {
   let mut seen_tokens: HashSet<&str> = HashSet::new();
   let distinct: Vec<&str> = tokens.iter().map(AsRef::as_ref).filter(|token| seen_tokens.insert(token)).collect();
   let max_gap = if distinct.len() > MAX_ALL_PAIRS_TOKENS { NEARBY_PAIR_GAP } else { distinct.len() };
   let mut seen_pairs: HashSet<String> = HashSet::new();
   let mut pairs = Vec::new();

   for i in 0..distinct.len() {
      for j in (i + 1)..distinct.len().min(i + max_gap + 1) {
         if common.contains(distinct[i]) || common.contains(distinct[j]) {
            let pair = get_pair_token(distinct[i], distinct[j]);

            if seen_pairs.insert(pair.clone()) {
               pairs.push(pair);
            }
         }
      }
   }

   pairs
}

#[cfg(test)]
mod tests {
   use super::*;

   fn set(words: &[&str]) -> HashSet<String> {
      words.iter().map(|word| word.to_string()).collect()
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

      assert_eq!(list_query_pairs(&["lake", "of", "bay"], &common), vec!["lake\u{0}of", "bay\u{0}of"]);
      assert!(list_query_pairs(&["lake", "bay"], &common).is_empty());
      assert_eq!(list_query_pairs(&["the", "the", "end"], &common), vec!["end\u{0}the"]);
   }

   #[test]
   fn long_queries_pair_only_nearby_tokens() {
      let tokens = ["the", "a", "b", "c", "d", "e", "f", "g", "h"];
      let pairs = list_query_pairs(&tokens, &set(&["the"]));

      assert_eq!(pairs, vec!["a\u{0}the", "b\u{0}the", "c\u{0}the"]);
   }
}
