//! Word lists (`BSWL`): each text variant's words, in byte order, with the number of
//! documents that hold each, so a query can find the words that start with a prefix or lie
//! a few edits from a misspelling (docs/formats/word-list.md). Term keys are hashes, so
//! the dictionaries can't answer either question.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use crate::errors::{QuarryError, Result};
use crate::formats::byte_reader::ByteReader;
use crate::formats::byte_writer::ByteWriter;
use crate::formats::header::{read_header, write_header, Magic};

/// One word of a variant: how many counted documents hold it, overall and for each facet
/// value they carry, as (facet key, documents) in key order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WordCounts {
   pub documents: u32,
   pub facets: Vec<(u32, u32)>,
}

/// One variant's words across every text field that has the variant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VariantWords {
   /// Distinct words in byte order.
   pub words: Vec<String>,
   pub counts: Vec<WordCounts>,
}

/// A segment's or an epoch's word lists: the facet keys every count refers to, as (field,
/// value), and each variant's words.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WordList {
   pub facet_keys: Vec<(String, String)>,
   pub variants: Vec<(String, VariantWords)>,
}

fn corrupt(message: &str) -> QuarryError {
   QuarryError::CorruptData(format!("word list: {message}"))
}

fn write_string(writer: &mut ByteWriter, value: &str) {
   writer.write_varint(value.len() as u32);
   writer.write_bytes(value.as_bytes());
}

fn read_string(reader: &mut ByteReader<'_>) -> Result<String> {
   let length = reader.read_varint()? as usize;

   String::from_utf8(reader.read_bytes(length)?.to_vec()).map_err(|_| corrupt("a string is not UTF-8"))
}

fn get_shared_prefix(a: &str, b: &str) -> usize {
   let shared = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();

   // Cut at a character boundary, so each suffix is valid UTF-8 on its own.
   (0..=shared).rev().find(|&length| b.is_char_boundary(length)).unwrap_or(0)
}

/// Encode a word list. Each variant's words are front-coded against the word before.
pub fn encode_word_list(list: &WordList) -> Vec<u8> {
   let mut writer = ByteWriter::new();

   write_header(&mut writer, Magic::WordList, list.variants.len() as u32, 0);
   writer.write_varint(list.facet_keys.len() as u32);
   for (field, value) in &list.facet_keys {
      write_string(&mut writer, field);
      write_string(&mut writer, value);
   }

   for (name, variant) in &list.variants {
      let mut previous = "";

      write_string(&mut writer, name);
      writer.write_varint(variant.words.len() as u32);
      for (word, counts) in variant.words.iter().zip(&variant.counts) {
         let shared = get_shared_prefix(previous, word);

         writer.write_varint(shared as u32);
         write_string(&mut writer, &word[shared..]);
         writer.write_varint(counts.documents);
         writer.write_varint(counts.facets.len() as u32);
         for &(key, documents) in &counts.facets {
            writer.write_varint(key);
            writer.write_varint(documents);
         }
         previous = word;
      }
   }

   writer.into_bytes()
}

/// Decode a word list written by `encode_word_list`.
pub fn decode_word_list(bytes: &[u8]) -> Result<WordList> {
   let header = read_header(bytes, Magic::WordList)?;
   let mut reader = ByteReader::at(bytes, crate::formats::header::HEADER_SIZE);
   let key_count = reader.read_varint()? as usize;
   let mut list = WordList::default();

   for _ in 0..key_count {
      let field = read_string(&mut reader)?;

      list.facet_keys.push((field, read_string(&mut reader)?));
   }

   for _ in 0..header.record_count {
      let name = read_string(&mut reader)?;
      let word_count = reader.read_varint()? as usize;
      // A word takes at least 4 bytes and a facet count at least 2, so a count the bytes
      // cannot hold reserves no memory and fails at the first missing record.
      let word_capacity = word_count.min(reader.remaining() / 4);
      let mut variant = VariantWords { words: Vec::with_capacity(word_capacity), counts: Vec::with_capacity(word_capacity) };

      for _ in 0..word_count {
         let shared = reader.read_varint()? as usize;
         let previous = variant.words.last().map_or("", String::as_str);

         if shared > previous.len() || !previous.is_char_boundary(shared) {
            return Err(corrupt("a shared prefix is past the previous word"));
         }

         let word = format!("{}{}", &previous[..shared], read_string(&mut reader)?);
         let documents = reader.read_varint()?;
         let facet_count = reader.read_varint()? as usize;
         let mut facets = Vec::with_capacity(facet_count.min(reader.remaining() / 2));

         for _ in 0..facet_count {
            let key = reader.read_varint()?;

            if key as usize >= key_count {
               return Err(corrupt("a facet key is out of range"));
            }
            facets.push((key, reader.read_varint()?));
         }
         if previous >= word.as_str() && !variant.words.is_empty() {
            return Err(corrupt("words are out of order"));
         }
         variant.words.push(word);
         variant.counts.push(WordCounts { documents, facets });
      }
      list.variants.push((name, variant));
   }

   Ok(list)
}

/// Add documents to one facet key's count, keeping the counts in key order.
pub(crate) fn add_facet_count(facets: &mut Vec<(u32, u32)>, key: u32, documents: u32) {
   match facets.binary_search_by_key(&key, |&(existing, _)| existing) {
      Ok(at) => facets[at].1 += documents,
      Err(at) => facets.insert(at, (key, documents)),
   }
}

/// Facet keys numbered in the order they are first seen.
#[derive(Default)]
pub(crate) struct FacetKeyTable {
   ids: HashMap<(String, String), u32>,
   pub keys: Vec<(String, String)>,
}

impl FacetKeyTable {
   pub fn intern(&mut self, key: (String, String)) -> u32 {
      if let Some(&id) = self.ids.get(&key) {
         return id;
      }

      let id = self.keys.len() as u32;

      self.keys.push(key.clone());
      self.ids.insert(key, id);
      id
   }
}

/// Merge segments' word lists into one, adding the counts of a word several hold. A
/// document counts once per segment that holds it, so counts are exact while no live
/// document has an older version in another segment.
pub fn merge_word_lists(lists: &[&WordList]) -> WordList {
   let mut merged = WordList::default();
   let mut table = FacetKeyTable::default();
   let key_maps: Vec<Vec<u32>> = lists.iter().map(|list| list.facet_keys.iter().map(|key| table.intern(key.clone())).collect()).collect();
   let mut names: Vec<&str> = lists.iter().flat_map(|list| list.variants.iter().map(|(name, _)| name.as_str())).collect();

   names.sort_unstable();
   names.dedup();

   for name in names {
      let sources: Vec<Option<&VariantWords>> =
         lists.iter().map(|list| list.variants.iter().find(|(other, _)| other == name).map(|(_, words)| words)).collect();
      let mut heap: BinaryHeap<Reverse<(&str, usize, usize)>> = sources
         .iter()
         .enumerate()
         .filter_map(|(source, words)| words.and_then(|words| words.words.first()).map(|word| Reverse((word.as_str(), source, 0))))
         .collect();
      let mut variant = VariantWords::default();

      while let Some(Reverse((word, source, index))) = heap.pop() {
         let words = sources[source].expect("a heap entry's list has the variant");
         let counts = &words.counts[index];

         if variant.words.last().map(String::as_str) != Some(word) {
            variant.words.push(word.to_string());
            variant.counts.push(WordCounts::default());
         }

         let last = variant.counts.last_mut().expect("a word has counts");

         last.documents += counts.documents;
         for &(key, documents) in &counts.facets {
            add_facet_count(&mut last.facets, key_maps[source][key as usize], documents);
         }

         if let Some(next) = words.words.get(index + 1) {
            heap.push(Reverse((next.as_str(), source, index + 1)));
         }
      }
      merged.variants.push((name.to_string(), variant));
   }

   merged.facet_keys = table.keys;
   merged
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn refuses_counts_the_bytes_cannot_hold() {
      let make = |fill: &dyn Fn(&mut ByteWriter)| {
         let mut writer = ByteWriter::new();

         write_header(&mut writer, Magic::WordList, 1, 0);
         writer.write_varint(0).write_varint(1).write_bytes(b"v");
         fill(&mut writer);
         writer.into_bytes()
      };

      // A variant that says it has 2^32 - 1 words, and a word that says it has as many facets.
      assert!(decode_word_list(&make(&|writer| {
         writer.write_varint(u32::MAX);
      }))
      .is_err());
      assert!(decode_word_list(&make(&|writer| {
         writer.write_varint(1).write_varint(0).write_varint(1).write_bytes(b"a").write_varint(1).write_varint(u32::MAX);
      }))
      .is_err());
   }

   fn counts(documents: u32, facets: &[(u32, u32)]) -> WordCounts {
      WordCounts { documents, facets: facets.to_vec() }
   }

   fn list(keys: &[(&str, &str)], words: &[(&str, WordCounts)]) -> WordList {
      WordList {
         facet_keys: keys.iter().map(|(field, value)| (field.to_string(), value.to_string())).collect(),
         variants: vec![(
            "exact".to_string(),
            VariantWords {
               words: words.iter().map(|(word, _)| word.to_string()).collect(),
               counts: words.iter().map(|(_, counts)| counts.clone()).collect(),
            },
         )],
      }
   }

   #[test]
   fn a_word_list_round_trips_with_shared_prefixes_and_facets() {
      let original = list(
         &[("site", "www"), ("site", "docs")],
         &[("gardener", counts(9, &[(0, 7), (1, 2)])), ("gardener's", counts(3, &[(0, 3)])), ("über", counts(1, &[]))],
      );

      assert_eq!(decode_word_list(&encode_word_list(&original)).unwrap(), original);
   }

   #[test]
   fn a_shared_prefix_never_splits_a_character() {
      let original = list(&[], &[("éa", counts(1, &[])), ("éb", counts(1, &[])), ("ëa", counts(1, &[]))]);

      assert_eq!(decode_word_list(&encode_word_list(&original)).unwrap(), original);
   }

   #[test]
   fn merging_adds_the_counts_of_shared_words_and_remaps_facet_keys() {
      let a = list(&[("site", "www")], &[("apple", counts(2, &[(0, 2)])), ("cherry", counts(1, &[(0, 1)]))]);
      let b = list(&[("site", "docs"), ("site", "www")], &[("apple", counts(3, &[(0, 1), (1, 2)])), ("banana", counts(4, &[(0, 4)]))]);
      let merged = merge_word_lists(&[&a, &b]);

      assert_eq!(merged.facet_keys, vec![("site".to_string(), "www".to_string()), ("site".to_string(), "docs".to_string())]);
      assert_eq!(merged.variants[0].1.words, vec!["apple", "banana", "cherry"]);
      assert_eq!(merged.variants[0].1.counts, vec![counts(5, &[(0, 4), (1, 1)]), counts(4, &[(1, 4)]), counts(1, &[(0, 1)])]);
   }

   #[test]
   fn a_truncated_word_list_is_corrupt() {
      let bytes = encode_word_list(&list(&[], &[("apple", counts(2, &[]))]));

      assert!(decode_word_list(&bytes[..bytes.len() - 1]).is_err());
   }
}
