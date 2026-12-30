//! Builds a segment's word list (docs/formats/word-list.md): for each listed variant, every
//! word some counted document holds, in any text field or chunk, with the number of
//! counted documents that hold it, overall and per facet value. A document counts only when
//! the schema's word-list claims can see it, so a suggestion never names a word that only
//! documents hidden from those claims hold.

use std::collections::{BTreeMap, HashSet};

use crate::build::segment_writer::SegmentDocument;
use crate::errors::Result;
use crate::formats::permissions::{compile_claims, compute_visibility, AttributeSpec, Claim, DefaultVisibility, PermissionIndex};
use crate::formats::word_list::{add_facet_count, FacetKeyTable, VariantWords, WordCounts, WordList};
use crate::schema::index_schema::IndexSchema;

/// The permission objects a segment wrote, which decide which documents count.
pub struct AudienceObjects<'a> {
   pub index: &'a [u8],
   pub groups: &'a [u8],
   pub strings: &'a [String],
   pub attributes: &'a [AttributeSpec],
   pub default_visibility: DefaultVisibility,
}

/// Which units `claims` can see, one flag per unit, by the rules a query uses. A unit is
/// an access entry when the schema declares entry fields, and a document otherwise.
pub fn list_visible(audiences: &AudienceObjects<'_>, claims: &[Claim], unit_count: usize) -> Result<Vec<bool>> {
   let index = PermissionIndex::new(audiences.index, audiences.attributes)?;
   let compiled = compile_claims(claims, audiences.attributes, audiences.strings);
   let visible = compute_visibility(&index, audiences.groups, &compiled, audiences.default_visibility, unit_count as u32)?;

   Ok((0..unit_count).map(|unit| visible[unit >> 3] & (1 << (unit & 7)) != 0).collect())
}

/// What a segment's word list counts: the units the schema's claims can see, and each
/// document's first entry when the units are access entries.
pub struct WordListScope {
   pub units: Vec<bool>,
   pub entry_base: Option<Vec<u32>>,
}

impl WordListScope {
   /// A document's units: its entries, or the document itself.
   fn list_units(&self, ordinal: usize) -> std::ops::Range<usize> {
      match &self.entry_base {
         Some(base) => base[ordinal] as usize..base[ordinal + 1] as usize,
         None => ordinal..ordinal + 1,
      }
   }

   fn is_counted(&self, ordinal: usize) -> bool {
      self.list_units(ordinal).any(|unit| self.units[unit])
   }

   /// Whether the claims can see a document's entry, given by its place in the document.
   fn is_entry_counted(&self, ordinal: usize, entry: usize) -> bool {
      self.list_units(ordinal).nth(entry).is_some_and(|unit| self.units[unit])
   }
}

/// Build the word list of a segment's documents, counting those `visible` marks (every one
/// when the schema has no permission field), or `None` when the schema lists no words.
pub fn build_word_list(documents: &[SegmentDocument], schema: &IndexSchema, visible: Option<&WordListScope>) -> Option<WordList> {
   let settings = schema.word_list.as_ref()?;
   let mut table = FacetKeyTable::default();
   let mut variants: Vec<BTreeMap<String, WordCounts>> = vec![BTreeMap::new(); settings.variants.len()];
   let is_counted = |ordinal: usize| visible.is_none_or(|visible| visible.is_counted(ordinal));

   for (ordinal, document) in documents.iter().enumerate().filter(|(ordinal, _)| is_counted(*ordinal)) {
      let mut facets: Vec<u32> = Vec::new();
      let mut held: HashSet<&str> = HashSet::new();

      for field in &settings.facets {
         let entries = document
            .entries
            .iter()
            .enumerate()
            .filter(|(entry, _)| visible.is_none_or(|visible| visible.is_entry_counted(ordinal, *entry)));
         let held_by_entries = entries.filter_map(|(_, entry)| entry.fields.get(field)).flatten();

         for value in document.keywords.get(field).into_iter().flatten().chain(held_by_entries) {
            facets.push(table.intern((field.clone(), value.clone())));
         }
      }
      facets.sort_unstable();
      facets.dedup();

      for (variant, words) in settings.variants.iter().zip(variants.iter_mut()) {
         let texts = std::iter::once(&document.text).chain(document.chunks.iter().map(|chunk| &chunk.text));

         held.clear();
         held.extend(
            texts
               .flat_map(|text| text.values())
               .filter_map(|tokens| tokens.get(variant))
               .flatten()
               .flat_map(|position| position.tokens())
               .map(String::as_str),
         );

         for &word in &held {
            if !words.contains_key(word) {
               words.insert(word.to_string(), WordCounts::default());
            }

            let counts = words.get_mut(word).expect("the word was just added");

            counts.documents += 1;
            for &id in &facets {
               add_facet_count(&mut counts.facets, id, 1);
            }
         }
      }
   }

   let variants = settings.variants.iter().zip(variants).map(|(name, words)| {
      let (words, counts) = words.into_iter().unzip();

      (name.clone(), VariantWords { words, counts })
   });

   Some(WordList { facet_keys: table.keys, variants: variants.collect() })
}

#[cfg(test)]
mod tests {
   use indexmap::IndexMap;
   use serde_json::json;

   use super::*;
   use crate::build::segment_writer::{write_segment, SegmentChunk, SegmentWriteOptions};
   use crate::formats::permissions::Audience;
   use crate::formats::token_position::TokenPosition;
   use crate::formats::word_list::decode_word_list;
   use crate::manifest::segment_entry::SegmentKind;
   use crate::schema::index_schema::parse_index_schema;

   fn get_schema() -> IndexSchema {
      parse_index_schema(json!({
         "fields": {
            "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0, "positions": true } } },
            "content": { "kind": "text", "unit": "chunk", "variants": { "exact": { "weight": 1.0 } } },
            "site": { "kind": "keyword", "fast": true, "indexed": true },
            "audiences": { "kind": "permission", "defaultVisibility": "public" },
         },
         "wordList": { "variants": [ "exact" ], "claims": [ { "type": "role", "value": "anyone" } ], "facets": [ "site" ] },
      }))
      .unwrap()
   }

   fn tokens(words: &str) -> IndexMap<String, Vec<TokenPosition>> {
      IndexMap::from([("exact".to_string(), words.split(' ').map(|word| TokenPosition::One(word.to_string())).collect())])
   }

   fn document(id: &str, title: &str, chunks: &[&str], site: &str, role: &str) -> SegmentDocument {
      SegmentDocument {
         id: id.to_string(),
         version: 1,
         text: IndexMap::from([("title".to_string(), tokens(title))]),
         keywords: IndexMap::from([("site".to_string(), vec![site.to_string()])]),
         chunks: chunks
            .iter()
            .enumerate()
            .map(|(index, chunk)| SegmentChunk {
               key: format!("c{index}"),
               text: IndexMap::from([("content".to_string(), tokens(chunk))]),
               ..Default::default()
            })
            .collect(),
         audiences: vec![Audience { audience_type: "role".to_string(), value: Some(role.to_string()), attributes: IndexMap::new() }],
         ..Default::default()
      }
   }

   async fn list_words(documents: &[SegmentDocument]) -> Vec<(String, u32, Vec<(String, u32)>)> {
      let schema = get_schema();
      let options = SegmentWriteOptions {
         schema: &schema,
         segment_id: "s",
         kind: SegmentKind::Base,
         ord_base: 0,
         term_key_salt: 0,
         corpus: None,
         is_corpus_total: false,
         is_collision_fatal: false,
         pair_words: None,
         bundle_columns: false,
      };
      let written = write_segment(documents, &options).await.unwrap();
      let list = decode_word_list(&written.files[written.entry.words.as_deref().unwrap()]).unwrap();
      let (_, variant) = &list.variants[0];

      variant
         .words
         .iter()
         .zip(&variant.counts)
         .map(|(word, counts)| {
            let facets = counts.facets.iter().map(|&(key, documents)| (list.facet_keys[key as usize].1.clone(), documents)).collect();

            (word.clone(), counts.documents, facets)
         })
         .collect()
   }

   #[tokio::test]
   async fn a_word_counts_each_visible_document_once_with_its_facet_values() {
      let words = list_words(&[
         document("a", "boat bay", &["the bay rested", "boat"], "www", "anyone"),
         document("b", "bay", &[], "docs", "anyone"),
         document("c", "hidden bay", &["secret"], "www", "staff"),
      ])
      .await;

      assert_eq!(
         words,
         vec![
            ("bay".to_string(), 2, vec![("www".to_string(), 1), ("docs".to_string(), 1)]),
            ("boat".to_string(), 1, vec![("www".to_string(), 1)]),
            ("rested".to_string(), 1, vec![("www".to_string(), 1)]),
            ("the".to_string(), 1, vec![("www".to_string(), 1)]),
         ]
      );
   }
}
