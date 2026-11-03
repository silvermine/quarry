//! Query-time synonym expansion (docs/synonyms.md): the alternative tokens a query's
//! token sequences gain from a compiled synonym set.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;

use crate::synonyms::synonym_set::{get_sequence_key, SynonymEntry, SynonymSet};

/// An alternative token a query gains from a synonym: the token, the alternative sequence
/// it belongs to, and the query tokens that sequence stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynonymTerm {
   pub token: String,
   pub sequence: Vec<String>,
   pub origin: Vec<String>,
}

struct VariantIndex {
   entries: HashMap<String, SynonymEntry>,
   longest: usize,
}

/// A compiled set indexed for expansion, built once per set a worker loads.
pub struct SynonymIndex {
   variants: HashMap<String, VariantIndex>,
}

impl SynonymIndex {
   pub fn new(set: &SynonymSet) -> SynonymIndex {
      let mut variants = HashMap::new();

      for (variant, entries) in &set.variants {
         let longest = entries.iter().map(|entry| entry.from.len()).max().unwrap_or(0);
         let mut keyed = HashMap::new();

         // A later entry with the same key replaces an earlier one, as `new Map` does.
         for entry in entries {
            keyed.insert(get_sequence_key(&entry.from), entry.clone());
         }

         variants.insert(variant.clone(), VariantIndex { entries: keyed, longest });
      }

      SynonymIndex { variants }
   }

   /// Expand one variant's query tokens: scanning left to right, the longest token
   /// sequence with an entry contributes its first `max_expansions` alternatives that add
   /// a token not sent, and the scan resumes after it. Alternatives are never expanded
   /// again, and tokens the query already sends are not repeated
   /// (docs/synonyms.md#query-time-expansion). Returns the alternative tokens, first
   /// occurrence first.
   pub fn expand(&self, variant: &str, tokens: &[String], max_expansions: usize) -> Vec<SynonymTerm> {
      let Some(index) = self.variants.get(variant) else {
         return Vec::new();
      };

      let sent: HashSet<&str> = tokens.iter().map(String::as_str).collect();
      let mut result: IndexMap<String, SynonymTerm> = IndexMap::new();
      let mut start = 0;

      while start < tokens.len() {
         let Some(entry) = find_longest(index, tokens, start) else {
            start += 1;
            continue;
         };

         // Alternatives the query already sends add nothing, so they do not use the cap.
         let fresh = entry.to.iter().filter(|sequence| sequence.iter().any(|token| !sent.contains(token.as_str())));

         for sequence in fresh.take(max_expansions) {
            for token in sequence {
               if sent.contains(token.as_str()) || result.contains_key(token) {
                  continue;
               }

               let term = SynonymTerm { token: token.clone(), sequence: sequence.clone(), origin: entry.from.clone() };

               result.insert(token.clone(), term);
            }
         }

         start += entry.from.len();
      }

      result.into_values().collect()
   }
}

fn find_longest<'a>(index: &'a VariantIndex, tokens: &[String], start: usize) -> Option<&'a SynonymEntry> {
   let longest = index.longest.min(tokens.len() - start);

   (1..=longest).rev().find_map(|length| index.entries.get(&get_sequence_key(&tokens[start..start + length])))
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::synonyms::synonym_set::parse_synonym_set;

   fn strings(values: &[&str]) -> Vec<String> {
      values.iter().map(|value| value.to_string()).collect()
   }

   #[test]
   fn expands_longest_sequences_once() {
      let set = parse_synonym_set(
         br#"{"formatVersion":1,"variants":{"loose":[
                {"from":["new","york"],"to":[["nyc"],["big","apple"]]},
                {"from":["york"],"to":[["yorkshire"]]},
                {"from":["tv"],"to":[["tv"],["television"],["telly"]]}
            ]}}"#,
      )
      .unwrap();
      let index = SynonymIndex::new(&set);
      let terms = index.expand("loose", &strings(&["new", "york", "tv", "apple"]), 1);

      assert_eq!(terms.iter().map(|term| term.token.as_str()).collect::<Vec<_>>(), vec!["nyc", "television"]);
      assert_eq!(terms[0].origin, strings(&["new", "york"]));

      let all = index.expand("loose", &strings(&["new", "york"]), 16);

      assert_eq!(all.iter().map(|term| term.token.as_str()).collect::<Vec<_>>(), vec!["nyc", "big", "apple"]);
      assert!(index.expand("other", &strings(&["tv"]), 16).is_empty());
   }
}
