//! Tokens by position: each entry of a token list is one word of the text, holding one token
//! or several alternatives for that word (docs/producers.md#token-positions).

use std::collections::HashSet;
use std::fmt;

use serde::de::{SeqAccess, Visitor};
use serde::ser::SerializeSeq;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::schema::canonical_json::{write_js_string, JsJson};

/// The most distinct alternatives one position may hold. Every alternative is a term a query
/// reads, so a position this large is a producer's mistake rather than a word's forms.
pub const MAX_ALTERNATIVES: usize = 64;

/// One position of a token list, as JSON a string or an array of alternatives. Alternatives
/// are distinct and unordered, and at least two: fewer are always `One`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenPosition {
   One(String),
   Many(Box<[String]>),
}

/// A value's or child's tokens for one variant, in text order.
pub type TokenList = Vec<TokenPosition>;

impl TokenPosition {
   /// Make a position from its alternatives, dropping repeats. Fails when there are none or
   /// too many.
   pub fn new(alternatives: Vec<String>) -> Result<TokenPosition, String> {
      let mut seen: HashSet<String> = HashSet::with_capacity(alternatives.len());
      let mut distinct: Vec<String> = alternatives.into_iter().filter(|token| seen.insert(token.clone())).collect();

      if distinct.len() > MAX_ALTERNATIVES {
         return Err(format!("a token position holds {} alternatives; at most {MAX_ALTERNATIVES} are allowed", distinct.len()));
      }

      match distinct.len() {
         0 => Err("a token position needs at least one token".to_string()),
         1 => Ok(TokenPosition::One(distinct.remove(0))),
         _ => Ok(TokenPosition::Many(distinct.into_boxed_slice())),
      }
   }

   /// Make a position from tokens the engine derived, which no limit applies to because the
   /// source positions were already limited. Returns `None` when there are none.
   pub(crate) fn from_generated(mut tokens: Vec<String>) -> Option<TokenPosition> {
      if tokens.len() < 2 {
         return tokens.pop().map(TokenPosition::One);
      }

      let mut seen: HashSet<String> = HashSet::with_capacity(tokens.len());

      tokens.retain(|token| seen.insert(token.clone()));

      match tokens.len() {
         1 => tokens.pop().map(TokenPosition::One),
         _ => Some(TokenPosition::Many(tokens.into_boxed_slice())),
      }
   }

   /// List this position's alternatives.
   pub fn tokens(&self) -> &[String] {
      match self {
         TokenPosition::One(token) => std::slice::from_ref(token),
         TokenPosition::Many(tokens) => tokens,
      }
   }

   /// Get a key that two positions share when they hold the same alternatives, in any order.
   fn get_word_key(&self) -> Vec<&str> {
      let mut key: Vec<&str> = self.tokens().iter().map(String::as_str).collect();

      key.sort_unstable();
      key
   }
}

impl From<&str> for TokenPosition {
   fn from(token: &str) -> TokenPosition {
      TokenPosition::One(token.to_string())
   }
}

impl From<String> for TokenPosition {
   fn from(token: String) -> TokenPosition {
      TokenPosition::One(token)
   }
}

impl PartialEq<&str> for TokenPosition {
   fn eq(&self, other: &&str) -> bool {
      matches!(self, TokenPosition::One(token) if token == other)
   }
}

/// List every position's alternatives, distinct, in first-seen order.
pub fn list_distinct_tokens(positions: &[TokenPosition]) -> Vec<&str> {
   let mut seen: HashSet<&str> = HashSet::with_capacity(positions.len());

   positions.iter().flat_map(|position| position.tokens()).map(String::as_str).filter(|token| seen.insert(token)).collect()
}

/// List the distinct words: positions holding the same alternatives are one word, in
/// first-seen order. A word that shares only some alternatives with another stays its own.
pub fn list_distinct_words(positions: &[TokenPosition]) -> Vec<&TokenPosition> {
   let mut seen: HashSet<Vec<&str>> = HashSet::with_capacity(positions.len());

   positions.iter().filter(|position| seen.insert(position.get_word_key())).collect()
}

impl Serialize for TokenPosition {
   fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
      match self {
         TokenPosition::One(token) => serializer.serialize_str(token),
         TokenPosition::Many(tokens) => {
            let mut sequence = serializer.serialize_seq(Some(tokens.len()))?;

            for token in tokens {
               sequence.serialize_element(token)?;
            }

            sequence.end()
         }
      }
   }
}

struct TokenPositionVisitor;

impl<'de> Visitor<'de> for TokenPositionVisitor {
   type Value = TokenPosition;

   fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str("a token or an array of alternative tokens")
   }

   fn visit_str<E: serde::de::Error>(self, token: &str) -> Result<TokenPosition, E> {
      Ok(TokenPosition::from(token))
   }

   fn visit_string<E: serde::de::Error>(self, token: String) -> Result<TokenPosition, E> {
      Ok(TokenPosition::from(token))
   }

   fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<TokenPosition, A::Error> {
      let mut alternatives = Vec::with_capacity(items.size_hint().unwrap_or(0));

      while let Some(token) = items.next_element::<String>()? {
         alternatives.push(token);
      }

      TokenPosition::new(alternatives).map_err(serde::de::Error::custom)
   }
}

impl<'de> Deserialize<'de> for TokenPosition {
   fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<TokenPosition, D::Error> {
      deserializer.deserialize_any(TokenPositionVisitor)
   }
}

impl JsJson for TokenPosition {
   fn write_js_json(&self, out: &mut String) {
      match self {
         TokenPosition::One(token) => write_js_string(token, out),
         TokenPosition::Many(tokens) => tokens.write_js_json(out),
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn parse(json: &str) -> TokenList {
      serde_json::from_str(json).unwrap()
   }

   #[test]
   fn a_list_of_strings_reads_as_one_token_per_position() {
      assert_eq!(parse(r#"["a","b"]"#), vec![TokenPosition::from("a"), TokenPosition::from("b")]);
   }

   #[test]
   fn alternatives_read_as_one_position_and_lose_repeats() {
      let positions = parse(r#"[["a","b","a"],["c","c"],"d"]"#);

      assert_eq!(positions[0].tokens(), ["a", "b"]);
      assert_eq!(positions[1], TokenPosition::from("c"));
      assert_eq!(positions.len(), 3);
   }

   #[test]
   fn an_empty_or_oversized_position_is_rejected() {
      let oversized: Vec<String> = (0..=MAX_ALTERNATIVES).map(|index| index.to_string()).collect();

      assert!(serde_json::from_str::<TokenList>("[[]]").is_err());
      assert!(serde_json::from_value::<TokenList>(serde_json::json!([oversized])).is_err());
   }

   #[test]
   fn both_writers_match_the_input_form() {
      let text = r#"["a",["b","c"]]"#;
      let positions = parse(text);

      assert_eq!(serde_json::to_string(&positions).unwrap(), text);
      assert_eq!(serde_json::to_string(&positions[1]).unwrap(), r#"["b","c"]"#);
      assert_eq!(positions[1].to_js_json(), r#"["b","c"]"#);
   }

   #[test]
   fn distinct_words_ignore_the_order_of_alternatives() {
      let positions = parse(r#"[["a","b"],"c",["b","a"],"c",["b","d"]]"#);
      let words: Vec<&[String]> = list_distinct_words(&positions).into_iter().map(TokenPosition::tokens).collect();

      assert_eq!(words.len(), 3);
      assert_eq!(words[2], ["b", "d"]);
      assert_eq!(list_distinct_tokens(&positions), vec!["a", "b", "c", "d"]);
   }
}
