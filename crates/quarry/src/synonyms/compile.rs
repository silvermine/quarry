//! Synonym sets on the producer side (docs/synonyms.md): parsing rules written in the Solr
//! format, compiling them for the variants that use them, linting them, and storing a
//! compiled set where builders find it, named by its content hash.

use std::collections::HashSet;

use bytes::Bytes;
use indexmap::IndexMap;
use serde_json::{json, Value};
use unicode_normalization::UnicodeNormalization;

use crate::errors::{QuarryError, Result};
use crate::formats::lexical::pairs::compare_utf16;
use crate::formats::token_position::TokenPosition;
use crate::schema::canonical_json::{canonicalize_json, get_canonical_hash};
use crate::storage::blob_store::{BlobStore, PutResult};
use crate::storage::create_with_confirmation::create_with_confirmation;
use crate::synonyms::synonym_set::{get_word_sequence_key, parse_synonym_set, SynonymEntry, SynonymSet};

/// A rule with more alternatives than this is flagged as large.
const LARGE_RULE_TERMS: usize = 20;

/// A synonym rule in the searcher's own words, before analysis.
///
/// An `Equivalent` rule makes every term an alternative for every other. A `OneWay` rule
/// adds the `to` terms as alternatives for each `from` term, and never the reverse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SynonymRule {
   Equivalent { terms: Vec<String>, line: Option<usize> },
   OneWay { from: Vec<String>, to: Vec<String>, line: Option<usize> },
}

impl SynonymRule {
   pub fn line(&self) -> Option<usize> {
      match self {
         SynonymRule::Equivalent { line, .. } | SynonymRule::OneWay { line, .. } => *line,
      }
   }

   fn list_terms(&self) -> Vec<&String> {
      match self {
         SynonymRule::Equivalent { terms, .. } => terms.iter().collect(),
         SynonymRule::OneWay { from, to, .. } => from.iter().chain(to.iter()).collect(),
      }
   }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SynonymWarningCode {
   EmptyTerm,
   SingleTerm,
   DuplicateTerm,
   SharedTerm,
   ReplacingRule,
   LargeRule,
}

impl SynonymWarningCode {
   pub fn as_str(&self) -> &'static str {
      match self {
         SynonymWarningCode::EmptyTerm => "emptyTerm",
         SynonymWarningCode::SingleTerm => "singleTerm",
         SynonymWarningCode::DuplicateTerm => "duplicateTerm",
         SynonymWarningCode::SharedTerm => "sharedTerm",
         SynonymWarningCode::ReplacingRule => "replacingRule",
         SynonymWarningCode::LargeRule => "largeRule",
      }
   }
}

/// A problem found in synonym rules that does not stop them from loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynonymWarning {
   pub code: SynonymWarningCode,
   pub line: Option<usize>,
   pub term: Option<String>,
   pub message: String,
}

/// The analysis of one variant: a term to that variant's tokens by position, each position
/// one token or several alternative forms of one word, as in token lists.
pub type Analyzer<'a> = &'a dyn Fn(&str) -> Vec<TokenPosition>;

/// The whitespace `String.prototype.trim` removes: ECMAScript white space and line
/// terminators. It differs from Rust's `char::is_whitespace` at U+0085 and U+FEFF.
fn is_js_whitespace(character: char) -> bool {
   matches!(
      character,
      '\u{9}'..='\u{d}'
         | ' '
         | '\u{a0}'
         | '\u{1680}'
         | '\u{2000}'..='\u{200a}'
         | '\u{2028}'
         | '\u{2029}'
         | '\u{202f}'
         | '\u{205f}'
         | '\u{3000}'
         | '\u{feff}'
   )
}

fn js_trim(text: &str) -> &str {
   text.trim_matches(is_js_whitespace)
}

/// Split a rule side on commas, where a backslash escapes a comma that belongs to a term.
fn split_terms(text: &str) -> Vec<String> {
   let mut terms = Vec::new();
   let mut start = 0;
   let mut previous: Option<char> = None;

   for (at, character) in text.char_indices() {
      if character == ',' && previous != Some('\\') {
         terms.push(&text[start..at]);
         start = at + 1;
      }
      previous = Some(character);
   }

   terms.push(&text[start..]);
   terms.into_iter().map(|term| js_trim(&term.replace("\\,", ",")).to_string()).collect()
}

/// Parse rules in the Solr synonym format: one rule per line; `a, b, c` makes the terms
/// equivalent, and `a, b => c, d` adds c and d as alternatives for a and b. Blank lines
/// and lines starting with `#` are skipped. Unlike Solr, a one-way rule never removes the
/// searcher's own term (docs/synonyms.md#one-hop-additive-expansion).
pub fn parse_solr_synonyms(text: &str) -> Result<Vec<SynonymRule>> {
   let mut rules = Vec::new();

   for (index, raw) in text.split('\n').enumerate() {
      let line = js_trim(raw.strip_suffix('\r').unwrap_or(raw));
      let number = index + 1;

      if line.is_empty() || line.starts_with('#') {
         continue;
      }

      let parts: Vec<&str> = line.split("=>").collect();

      let rule = match parts.as_slice() {
         [terms] => SynonymRule::Equivalent { terms: split_terms(terms), line: Some(number) },
         [from, to] => SynonymRule::OneWay { from: split_terms(from), to: split_terms(to), line: Some(number) },
         _ => return Err(QuarryError::InvalidRequest(format!("synonym line {number} has more than one =>"))),
      };

      rules.push(rule);
   }

   Ok(rules)
}

fn normalize_term(term: &str) -> String {
   term.nfc().collect::<String>().to_lowercase()
}

struct BuilderEntry {
   from: Vec<TokenPosition>,
   to: IndexMap<String, Vec<TokenPosition>>,
}

#[derive(Default)]
struct EntryBuilder {
   entries: IndexMap<String, BuilderEntry>,
}

impl EntryBuilder {
   fn add(&mut self, from: &[TokenPosition], alternatives: &[Vec<TokenPosition>]) {
      let key = get_word_sequence_key(from);
      let entry = self.entries.entry(key.clone()).or_insert_with(|| BuilderEntry { from: from.to_vec(), to: IndexMap::new() });

      for alternative in alternatives {
         let alternative_key = get_word_sequence_key(alternative);

         if alternative_key != key && !entry.to.contains_key(&alternative_key) {
            entry.to.insert(alternative_key, alternative.clone());
         }
      }
   }

   fn into_entries(self) -> Vec<SynonymEntry> {
      self
         .entries
         .into_values()
         .filter(|entry| !entry.to.is_empty())
         .map(|entry| SynonymEntry { from: entry.from, to: entry.to.into_values().collect() })
         .collect()
   }
}

fn analyze_terms(terms: &[String], analyze: Analyzer) -> Vec<Vec<TokenPosition>> {
   let mut seen: HashSet<String> = HashSet::new();

   // A rule term is a sequence of words, so it keeps no empty position.
   terms
      .iter()
      .map(|term| analyze(term).into_iter().filter(|word| !word.is_empty()).collect::<Vec<TokenPosition>>())
      .filter(|words| !words.is_empty() && seen.insert(get_word_sequence_key(words)))
      .collect()
}

/// Compile rules for the variants that use them. Each term is analyzed with its variant's
/// own analysis, so alternatives match the tokens a query sends for that variant, and
/// terms that analyze alike collapse. A word the analysis gives several forms keeps them
/// all: a query finds the entry through any one of them, and an alternative's forms score
/// as one word. A term expands to the union of the alternatives of
/// every rule it appears in, one hop only: alternatives are never expanded again.
pub fn compile_synonym_set(rules: &[SynonymRule], analyze: &IndexMap<String, Analyzer>) -> SynonymSet {
   let mut names: Vec<&String> = analyze.keys().collect();
   let mut variants = IndexMap::new();

   names.sort_by(|a, b| compare_utf16(a, b));

   for variant in names {
      let analyze_term = analyze[variant];
      let mut builder = EntryBuilder::default();

      for rule in rules {
         match rule {
            SynonymRule::Equivalent { terms, .. } => {
               let terms = analyze_terms(terms, analyze_term);

               terms.iter().for_each(|term| builder.add(term, &terms));
            }
            SynonymRule::OneWay { from, to, .. } => {
               let to = analyze_terms(to, analyze_term);

               analyze_terms(from, analyze_term).iter().for_each(|term| builder.add(term, &to));
            }
         }
      }

      let entries = builder.into_entries();

      if !entries.is_empty() {
         variants.insert(variant.clone(), entries);
      }
   }

   SynonymSet { format_version: 1, variants }
}

fn lint_rule(rule: &SynonymRule) -> Vec<SynonymWarning> {
   let terms = rule.list_terms();
   let normalized: Vec<String> = terms.iter().map(|term| normalize_term(term)).collect();
   let distinct: HashSet<&String> = normalized.iter().filter(|term| !term.is_empty()).collect();
   let has_repeat = normalized.iter().collect::<HashSet<_>>().len() < normalized.len();
   let is_equivalent = matches!(rule, SynonymRule::Equivalent { .. });
   let line = rule.line();
   let mut warnings = Vec::new();

   let warn = |code: SynonymWarningCode, term: Option<String>, message: String| SynonymWarning { code, line, term, message };

   if normalized.iter().any(String::is_empty) {
      warnings.push(warn(SynonymWarningCode::EmptyTerm, None, "the rule has an empty term".to_string()));
   }

   if distinct.len() < 2 {
      let message = "the rule names fewer than two distinct terms, often a missing separator".to_string();

      warnings.push(warn(SynonymWarningCode::SingleTerm, None, message));
   } else if is_equivalent && has_repeat {
      warnings.push(warn(SynonymWarningCode::DuplicateTerm, None, "the rule repeats a term".to_string()));
   }

   if let SynonymRule::OneWay { from, to, .. } = rule {
      let to: HashSet<String> = to.iter().map(|term| normalize_term(term)).collect();

      for term in from.iter().filter(|term| !to.contains(&normalize_term(term))) {
         let message =
            format!("one-way rule for \"{term}\" does not list it on the right; it still matches itself, and gains every alternative");

         warnings.push(warn(SynonymWarningCode::ReplacingRule, Some(term.clone()), message));
      }
   }

   if terms.len() > LARGE_RULE_TERMS {
      let message = format!("the rule has {} terms; queries use only the first alternatives", terms.len());

      warnings.push(warn(SynonymWarningCode::LargeRule, None, message));
   }

   warnings
}

/// Find problems in rules written by people who may not see their effect: empty and
/// single-term rules, repeated terms, one-way rules that would replace the searcher's term
/// in other engines, large rules, and terms shared by several rules, which often name
/// different things (two people with one name) and so widen a query in two directions at
/// once. The warnings come back in line order.
pub fn lint_synonym_rules(rules: &[SynonymRule]) -> Vec<SynonymWarning> {
   let mut warnings: Vec<SynonymWarning> = rules.iter().flat_map(lint_rule).collect();
   let mut lines: IndexMap<String, Vec<usize>> = IndexMap::new();

   for rule in rules {
      let mut seen = HashSet::new();

      for term in rule.list_terms().into_iter().map(|term| normalize_term(term)) {
         if seen.insert(term.clone()) {
            lines.entry(term).or_default().push(rule.line().unwrap_or(0));
         }
      }
   }

   for (term, shared) in lines.into_iter().filter(|(term, shared)| shared.len() > 1 && !term.is_empty()) {
      let listed: Vec<String> = shared.iter().map(usize::to_string).collect();
      let message = format!("\"{term}\" appears in rules on lines {}; check that each means the same thing", listed.join(", "));

      warnings.push(SynonymWarning { code: SynonymWarningCode::SharedTerm, line: Some(shared[0]), term: Some(term), message });
   }

   warnings.sort_by_key(|warning| warning.line.unwrap_or(0));
   warnings
}

/// Get a compiled set as a JSON value, in the shape its stored form takes.
pub fn get_synonym_set_json(set: &SynonymSet) -> Value {
   let variants: serde_json::Map<String, Value> = set
      .variants
      .iter()
      .map(|(variant, entries)| {
         let entries = entries.iter().map(|entry| json!({ "from": entry.from, "to": entry.to })).collect();

         (variant.clone(), Value::Array(entries))
      })
      .collect();

   json!({ "formatVersion": set.format_version, "variants": variants })
}

/// Serialize a compiled set as canonical JSON bytes, whose hash names it in storage.
pub fn serialize_synonym_set(set: &SynonymSet) -> Result<Vec<u8>> {
   Ok(canonicalize_json(&get_synonym_set_json(set))?.into_bytes())
}

/// Get a set's content hash: `sha256:` plus the hex SHA-256 digest of its canonical JSON.
pub fn get_synonym_set_hash(set: &SynonymSet) -> Result<String> {
   get_canonical_hash(&get_synonym_set_json(set))
}

/// Check that a string has the form of a synonym set's content hash.
pub fn is_synonym_set_hash(hash: &str) -> bool {
   hash.strip_prefix("sha256:").is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
}

/// Get the key under which producers store a set for an index, beside its transactions.
/// The builder copies a set into the index tree when an epoch first names it.
pub fn get_change_synonym_set_key(index_id: &str, hash: &str) -> String {
   format!("changes/{index_id}/synonyms/{}.json", hash.replacen("sha256:", "", 1))
}

/// Store a compiled set for an index, named by its content, so storing one twice is
/// harmless. The set takes effect only once a transaction selects it.
pub async fn store_synonym_set(store: &dyn BlobStore, index_id: &str, set: &SynonymSet) -> Result<String> {
   let bytes = serialize_synonym_set(set)?;
   let hash = get_synonym_set_hash(set)?;
   let key = get_change_synonym_set_key(index_id, &hash);

   match create_with_confirmation(store, &key, Bytes::from(bytes)).await? {
      PutResult::Created => Ok(hash),
      PutResult::Exists => Err(QuarryError::CorruptData(format!("{key} holds bytes that do not match its content hash"))),
   }
}

/// Load a set a transaction names, before an epoch refers to it. A missing or invalid set
/// is a validation failure of the transaction that names it.
pub async fn load_synonym_set(store: &dyn BlobStore, key: &str, hash: &str) -> Result<SynonymSet> {
   match store.get(key, None).await {
      Ok(bytes) => parse_synonym_set(&bytes),
      Err(QuarryError::NotFound(_)) => Err(QuarryError::InvalidRequest(format!("synonym set {hash} does not exist"))),
      Err(err) => Err(err),
   }
}

/// Apply a transaction's synonym selection: `None` keeps the current set, `Some(None)`
/// stops using one, and a named set is checked to exist and parse first, at the key
/// `key_of` gives for its hash.
pub async fn resolve_synonym_set(
   store: &dyn BlobStore,
   key_of: impl Fn(&str) -> String,
   named: Option<Option<&str>>,
   current: Option<&str>,
) -> Result<Option<String>> {
   match named {
      None => Ok(current.map(str::to_string)),
      Some(None) => Ok(None),
      Some(Some(hash)) => {
         load_synonym_set(store, &key_of(hash), hash).await?;
         Ok(Some(hash.to_string()))
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::testing::memory_blob_store::MemoryBlobStore;

   fn lowercase(term: &str) -> Vec<TokenPosition> {
      term.split_whitespace().map(|word| TokenPosition::from(word.to_lowercase())).collect()
   }

   fn strings(values: &[&str]) -> Vec<String> {
      values.iter().map(|value| value.to_string()).collect()
   }

   fn words(values: &[&str]) -> Vec<TokenPosition> {
      values.iter().map(|value| TokenPosition::from(*value)).collect()
   }

   #[test]
   fn parses_solr_rules() {
      let rules = parse_solr_synonyms("# comment\n\nTV, television\r\n a\\,b , c => d\n").unwrap();

      assert_eq!(
         rules,
         vec![
            SynonymRule::Equivalent { terms: strings(&["TV", "television"]), line: Some(3) },
            SynonymRule::OneWay { from: strings(&["a,b", "c"]), to: strings(&["d"]), line: Some(4) },
         ]
      );
      assert!(parse_solr_synonyms("a => b => c").is_err());
   }

   #[test]
   fn compiles_one_hop_per_variant() {
      let rules = parse_solr_synonyms("tv, television, TV\nnyc => new york\n").unwrap();
      let upper = |term: &str| vec![TokenPosition::from(term.to_uppercase())];
      let mut analyze: IndexMap<String, Analyzer> = IndexMap::new();

      analyze.insert("loose".to_string(), &lowercase);
      analyze.insert("exact".to_string(), &upper);

      let set = compile_synonym_set(&rules, &analyze);

      assert_eq!(set.variants.keys().collect::<Vec<_>>(), vec!["exact", "loose"]);
      assert_eq!(set.variants["loose"][0], SynonymEntry { from: words(&["tv"]), to: vec![words(&["television"])] });
      assert_eq!(set.variants["loose"][2], SynonymEntry { from: words(&["nyc"]), to: vec![words(&["new", "york"])] });
      assert_eq!(set.variants["exact"][2].to, vec![words(&["NEW YORK"])]);
   }

   #[test]
   fn keeps_every_form_of_a_word() {
      let rules = parse_solr_synonyms("boxes, crates\ncrate, crates\n").unwrap();
      let stem = |term: &str| vec![TokenPosition::new(vec![term.to_string(), term.trim_end_matches(['e', 's']).to_string()]).unwrap()];
      let analyze: IndexMap<String, Analyzer> = IndexMap::from([("stacked".to_string(), &stem as Analyzer)]);
      let set = compile_synonym_set(&rules, &analyze);
      let json = String::from_utf8(serialize_synonym_set(&set).unwrap()).unwrap();

      // "crates" and "crate" share a stem, but not every form, so they stay two words.
      assert!(json.contains(r#"{"from":[["boxes","box"]],"to":[[["crates","crat"]]]}"#), "{json}");
      assert!(json.contains(r#"{"from":[["crates","crat"]],"to":[[["boxes","box"]],[["crate","crat"]]]}"#), "{json}");
   }

   #[test]
   fn drops_the_empty_positions_an_analysis_gives() {
      let rules = parse_solr_synonyms("u.s., usa\n").unwrap();
      let gaps =
         |term: &str| term.split('.').map(|part| if part.is_empty() { TokenPosition::Empty } else { TokenPosition::from(part) }).collect();
      let analyze: IndexMap<String, Analyzer> = IndexMap::from([("loose".to_string(), &gaps as Analyzer)]);
      let set = compile_synonym_set(&rules, &analyze);

      assert_eq!(set.variants["loose"][0], SynonymEntry { from: words(&["u", "s"]), to: vec![words(&["usa"])] });
   }

   #[test]
   fn lints_rules() {
      let rules = parse_solr_synonyms("a, A\nb => c\nc, d\n").unwrap();
      let codes: Vec<(&str, Option<usize>)> =
         lint_synonym_rules(&rules).iter().map(|warning| (warning.code.as_str(), warning.line)).collect();

      assert_eq!(codes, vec![("singleTerm", Some(1)), ("replacingRule", Some(2)), ("sharedTerm", Some(2))]);
   }

   #[tokio::test]
   async fn stores_and_loads_sets_by_content_hash() {
      let store = MemoryBlobStore::new();
      let set = parse_synonym_set(br#"{"variants":{"loose":[{"to":[["television"]],"from":["tv"]}]},"formatVersion":1}"#).unwrap();
      let hash = store_synonym_set(&store, "news", &set).await.unwrap();
      let key = get_change_synonym_set_key("news", &hash);
      let stored = br#"{"formatVersion":1,"variants":{"loose":[{"from":["tv"],"to":[["television"]]}]}}"#;

      assert!(is_synonym_set_hash(&hash));
      assert_eq!(store_synonym_set(&store, "news", &set).await.unwrap(), hash);
      assert_eq!(&store.get(&key, None).await.unwrap()[..], stored);
      assert_eq!(load_synonym_set(&store, &key, &hash).await.unwrap().variants["loose"].len(), 1);

      let key_of = |hash: &str| get_change_synonym_set_key("news", hash);

      assert_eq!(resolve_synonym_set(&store, key_of, None, Some("kept")).await.unwrap().as_deref(), Some("kept"));
      assert_eq!(resolve_synonym_set(&store, key_of, Some(None), Some("kept")).await.unwrap(), None);
      assert!(resolve_synonym_set(&store, key_of, Some(Some("sha256:00")), None).await.is_err());
   }

   fn describe_rule(rule: &SynonymRule) -> Value {
      match rule {
         SynonymRule::Equivalent { terms, line } => json!({ "kind": "equivalent", "terms": terms, "line": line }),
         SynonymRule::OneWay { from, to, line } => json!({ "kind": "oneWay", "from": from, "to": to, "line": line }),
      }
   }

   fn describe_warning(warning: &SynonymWarning) -> Value {
      let mut object = serde_json::Map::new();

      object.insert("code".to_string(), Value::from(warning.code.as_str()));
      if let Some(line) = warning.line {
         object.insert("line".to_string(), Value::from(line));
      }

      if let Some(term) = &warning.term {
         object.insert("term".to_string(), Value::from(term.as_str()));
      }

      object.insert("message".to_string(), Value::from(warning.message.as_str()));
      Value::Object(object)
   }

   /// Compares parsing, compiling, and linting with a golden dump of every case, when
   /// `QUARRY_SYNONYM_GOLDEN` names the file.
   #[test]
   fn matches_the_golden_compiler() {
      let Ok(path) = std::env::var("QUARRY_SYNONYM_GOLDEN") else {
         return;
      };
      let golden: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
      let loose =
         |term: &str| term.split(is_js_whitespace).filter(|token| !token.is_empty()).map(|token| token.to_lowercase().into()).collect();
      let exact = |term: &str| if term.is_empty() { vec![] } else { vec![TokenPosition::from(term)] };
      let parity = |term: &str| vec![TokenPosition::from(if term.encode_utf16().count() % 2 == 1 { "odd" } else { "even" })];
      let characters = |term: &str| term.chars().map(|character| TokenPosition::from(character.to_string())).collect();
      let mut analyze: IndexMap<String, Analyzer> = IndexMap::new();

      analyze.insert("loose".to_string(), &loose);
      analyze.insert("exact".to_string(), &exact);
      analyze.insert("\u{1d49c}x".to_string(), &parity);
      analyze.insert("\u{e000}y".to_string(), &characters);

      for case in golden.as_array().unwrap() {
         let text = case["text"].as_str().unwrap();
         let rules = match parse_solr_synonyms(text) {
            Ok(rules) => rules,
            Err(err) => {
               assert_eq!(err.to_string(), format!("invalid request: {}", case["error"].as_str().unwrap()));
               continue;
            }
         };
         let set = compile_synonym_set(&rules, &analyze);
         let warnings: Vec<Value> = lint_synonym_rules(&rules).iter().map(describe_warning).collect();

         assert_eq!(Value::Array(rules.iter().map(describe_rule).collect()), case["rules"], "{text}");
         assert_eq!(String::from_utf8(serialize_synonym_set(&set).unwrap()).unwrap(), case["set"].as_str().unwrap(), "{text}");
         assert_eq!(get_synonym_set_hash(&set).unwrap(), case["hash"].as_str().unwrap(), "{text}");
         assert_eq!(Value::Array(warnings), case["warnings"], "{text}");
      }
   }
}
