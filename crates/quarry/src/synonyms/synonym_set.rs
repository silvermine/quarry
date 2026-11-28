//! Compiled synonym sets as queries read them: parsing and validating a stored set, its
//! storage key, and the sequence keys entries are looked up by. Compiling rules is in
//! `synonyms::compile`.

use indexmap::IndexMap;
use serde::Deserialize;

use crate::errors::{QuarryError, Result};
use crate::formats::token_position::TokenPosition;

/// One compiled entry: a word sequence and its alternatives, each a word sequence. A word
/// is one token or, as in token lists, several alternative forms of one word.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SynonymEntry {
   pub from: Vec<TokenPosition>,
   pub to: Vec<Vec<TokenPosition>>,
}

/// A compiled synonym set: for each text variant, the entries that apply to its tokens.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SynonymSet {
   pub format_version: u32,
   pub variants: IndexMap<String, Vec<SynonymEntry>>,
}

/// Get the key that identifies a token sequence.
pub fn get_sequence_key<S: AsRef<str>>(tokens: &[S]) -> String {
   let mut key = String::new();

   for (index, token) in tokens.iter().enumerate() {
      if index > 0 {
         key.push('\u{0}');
      }
      key.push_str(token.as_ref());
   }

   key
}

/// Get the key that identifies a word sequence, whatever order each word's forms are in. A
/// sequence of one-token words has the same key as its tokens.
pub fn get_word_sequence_key(words: &[TokenPosition]) -> String {
   let keys: Vec<String> = words.iter().map(|word| word.get_word_key().join("\u{1}")).collect();

   get_sequence_key(&keys)
}

/// Get a set's storage key, relative to the index prefix.
pub fn get_synonym_set_key(hash: &str) -> String {
   format!("synonyms/{}.json", hash.replacen("sha256:", "", 1))
}

fn is_valid_sequence(words: &[TokenPosition]) -> bool {
   !words.is_empty()
      && words.iter().all(|word| !word.is_empty())
      && words.iter().flat_map(TokenPosition::tokens).all(|token| !token.is_empty())
}

/// Parse and validate a serialized set.
pub fn parse_synonym_set(bytes: &[u8]) -> Result<SynonymSet> {
   let set: SynonymSet = serde_json::from_slice(bytes).map_err(|err| QuarryError::InvalidRequest(format!("invalid synonym set: {err}")))?;

   let is_valid = set.format_version == 1
      && set
         .variants
         .values()
         .flatten()
         .all(|entry| is_valid_sequence(&entry.from) && !entry.to.is_empty() && entry.to.iter().all(|to| is_valid_sequence(to)));

   if !is_valid {
      return Err(QuarryError::InvalidRequest("invalid synonym set".to_string()));
   }

   Ok(set)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn parses_and_keys_sets() {
      let set = parse_synonym_set(br#"{"formatVersion":1,"variants":{"loose":[{"from":["tv"],"to":[["television"]]}]}}"#).unwrap();

      assert_eq!(set.variants["loose"][0].to, vec![vec![TokenPosition::from("television")]]);
      assert!(parse_synonym_set(br#"{"formatVersion":1,"variants":{"loose":[{"from":[],"to":[["x"]]}]}}"#).is_err());
      assert!(parse_synonym_set(br#"{"formatVersion":2,"variants":{}}"#).is_err());
      assert!(parse_synonym_set(br#"{"formatVersion":1,"variants":{"loose":[{"from":["a",null,"b"],"to":[["x"]]}]}}"#).is_err());
      assert!(parse_synonym_set(br#"{"formatVersion":1,"variants":{"loose":[{"from":["a"],"to":[[null]]}]}}"#).is_err());
      assert_eq!(get_sequence_key(&["a", "b"]), "a\u{0}b");

      let forms: Vec<TokenPosition> = serde_json::from_str(r#"["a", ["c", "b"]]"#).unwrap();
      let reordered: Vec<TokenPosition> = serde_json::from_str(r#"["a", ["b", "c"]]"#).unwrap();

      assert_eq!(get_word_sequence_key(&forms), get_word_sequence_key(&reordered));
      assert_eq!(get_word_sequence_key(&[TokenPosition::from("a"), TokenPosition::from("b")]), "a\u{0}b");
      assert_eq!(get_synonym_set_key("sha256:abc"), "synonyms/abc.json");
   }
}
