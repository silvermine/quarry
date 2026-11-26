//! Reading an epoch's documents back for a merge (docs/builder.md#merging) and for a
//! replace's survivors: each live document comes back from its segment's source rows,
//! with its vector rows copied as stored, so the segment writer a rebuild uses writes it
//! again with every impact and statistic and the vector partitions computed from
//! scratch. `rebuild_job::run_merge` runs the merge itself, as stages of tasks.

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::build::builder::{EpochSnapshot, JobContext};
use crate::build::delta::{DeltaContent, ParentEpoch};
use crate::build::segment_writer::{EncodedVectorRow, SegmentChild, SegmentDocument, SourceRef, Tokens};
use crate::build::shared_dictionary_writer::build_shared_dictionary;
use crate::errors::{QuarryError, Result};
use crate::formats::document_store::decode_row_group;
use crate::formats::permissions::Audience;
use crate::formats::vectors::NO_CHILD;
use crate::ids::ksuid::generate_ksuid;

/// One vector field's encoded rows, by (ordinal, child index).
type FieldVectorRows = IndexMap<(u32, u32), EncodedVectorRow>;

fn corrupt(message: impl Into<String>) -> QuarryError {
   QuarryError::CorruptData(message.into())
}

fn parse_tokens(value: Option<&Value>) -> Result<IndexMap<String, Tokens>> {
   match value {
      None => Ok(IndexMap::new()),
      Some(value) => serde_json::from_value(value.clone()).map_err(|err| corrupt(format!("source row text is invalid: {err}"))),
   }
}

fn parse_field<T: serde::de::DeserializeOwned + Default>(row: &Map<String, Value>, key: &str) -> Result<T> {
   match row.get(key) {
      None => Ok(T::default()),
      Some(value) => serde_json::from_value(value.clone()).map_err(|err| corrupt(format!("source row {key} is invalid: {err}"))),
   }
}

/// Turn a source row back into the document it was written from, without vectors.
pub fn parse_source_row(row: &Map<String, Value>) -> Result<SegmentDocument> {
   let id = row.get("id").and_then(Value::as_str).ok_or_else(|| corrupt("source row has no id"))?.to_string();
   let version = row
      .get("version")
      .and_then(Value::as_str)
      .and_then(|version| version.parse::<u64>().ok())
      .ok_or_else(|| corrupt(format!("source row {id} has no valid version")))?;
   let children = match row.get("children") {
      Some(Value::Array(children)) => children
         .iter()
         .map(|child| {
            let key = child.get("key").and_then(Value::as_str).ok_or_else(|| corrupt("source child has no key"))?.to_string();
            let anchor = child.get("anchor").and_then(Value::as_str).map(str::to_string);

            Ok(SegmentChild { key, anchor, text: parse_tokens(child.get("text"))?, ..SegmentChild::default() })
         })
         .collect::<Result<Vec<_>>>()?,
      _ => Vec::new(),
   };
   let audiences: Vec<Audience> = parse_field(row, "audiences")?;

   Ok(SegmentDocument {
      id,
      version,
      text: parse_tokens(row.get("text"))?,
      keywords: parse_field(row, "keywords")?,
      values: parse_field(row, "values")?,
      children,
      stored: parse_field(row, "stored")?,
      audiences,
      entries: parse_field(row, "entries")?,
      ..SegmentDocument::default()
   })
}

/// Get a parent segment's source row groups from its entry as stored.
pub fn get_segment_source(snapshot: &EpochSnapshot, segment_id: &str) -> Result<SourceRef> {
   let Some(raw) = snapshot.get_raw_segment(segment_id).and_then(|entry| entry.get("source")) else {
      return Err(corrupt(format!("segment {segment_id} has no source rows")));
   };

   serde_json::from_value(raw.clone()).map_err(|err| corrupt(format!("segment {segment_id} has invalid source rows: {err}")))
}

/// Read a segment's live documents back from its source rows, by ascending ordinal, with
/// their vectors as stored rows, so a merge rewrites them exactly. Each comes with its
/// segment-local ordinal.
pub async fn read_live_documents(
   parent: &ParentEpoch,
   snapshot: &EpochSnapshot,
   segment_index: usize,
) -> Result<Vec<(u32, SegmentDocument)>> {
   let reader = &parent.readers[segment_index];
   let entry = &reader.entry;
   let tombstoned = &parent.tombstones[segment_index];
   let source = get_segment_source(snapshot, &entry.id)?;
   let mut vector_rows: Vec<(String, FieldVectorRows)> = Vec::with_capacity(entry.vectors.len());
   let mut documents = Vec::with_capacity(entry.doc_count as usize);

   for (field, record) in &entry.vectors {
      let owners = reader.get_row_map(record).await?;
      let signatures = reader.get_matrix_rows(&record.binary).await?;
      let int8 = reader.get_matrix_rows(&record.i8).await?;
      let width = (record.dims / 8) as usize;
      let i8_width = record.i8_dims as usize;
      let mut rows = IndexMap::with_capacity(owners.len());

      for (row, owner) in owners.iter().enumerate() {
         let signature = signatures.get(row * width..(row + 1) * width).ok_or_else(|| corrupt("signature matrix is truncated"))?;
         let components = int8.get(row * i8_width..(row + 1) * i8_width).ok_or_else(|| corrupt("rescore matrix is truncated"))?;

         rows.insert(
            (owner.document_ordinal, owner.child_index),
            EncodedVectorRow { signature: signature.to_vec(), int8: components.iter().map(|&byte| byte as i8).collect() },
         );
      }

      vector_rows.push((field.clone(), rows));
   }

   let prefix = format!("indexes/{}/segments/{}/", parent.index_id, entry.id);

   for group in &source.row_groups {
      let bytes = parent.durable().get(&format!("{prefix}{}", group.key), None).await?;

      for (index, row) in decode_row_group(&bytes)?.iter().enumerate() {
         let ordinal = group.from_ord + index as u32;

         if tombstoned.contains(&ordinal) {
            continue;
         }

         let mut document = parse_source_row(row)?;

         for (field, rows) in &vector_rows {
            if let Some(found) = rows.get(&(ordinal, NO_CHILD)) {
               document.vector_rows.insert(field.clone(), found.clone());
            }

            for (child_index, child) in document.children.iter_mut().enumerate() {
               if let Some(found) = rows.get(&(ordinal, child_index as u32)) {
                  child.vector_rows.insert(field.clone(), found.clone());
               }
            }
         }

         documents.push((ordinal, document));
      }
   }

   Ok(documents)
}

/// Add a shared dictionary over a rebuild's or merge's new base segments, which are all
/// already stored, to the epoch's files and mirror, and return its reference.
pub async fn add_shared_dictionary(ctx: &JobContext<'_>, content: &mut DeltaContent) -> Result<Option<Value>> {
   if content.segments.is_empty() {
      return Ok(None);
   }

   let dictionary_id = generate_ksuid(ctx.clock.as_ref(), ctx.random.as_ref())?;
   let output =
      build_shared_dictionary(ctx.serving.clone(), ctx.durable.clone(), &content.files, ctx.index_id, &dictionary_id, &content.segments)
         .await?;
   let reference = &output.reference;
   let json = serde_json::json!({ "index": reference.index, "blocks": reference.blocks, "segments": reference.segments });

   for (key, bytes) in output.files {
      content.mirror.push(key.clone());
      content.files.insert(key, bytes);
   }

   Ok(Some(json))
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::build::segment_writer::SourceRowView;
   use crate::schema::canonical_json::JsJson;

   #[test]
   fn reads_source_rows_back_as_documents() {
      let row: Map<String, Value> = serde_json::from_value(serde_json::json!({
         "id": "a",
         "version": "9007199254740991",
         "text": { "title": { "exact": [ "x", "y" ] } },
         "keywords": { "type": [ "t" ] },
         "values": { "date": 1.5 },
         "children": [ { "key": "p1", "anchor": "#p1", "text": { "content": { "exact": [ "z" ] } } }, { "key": "p2", "text": {} } ],
         "stored": { "title": "T" },
         "audiences": [ { "type": "role", "value": "r" } ],
      }))
      .unwrap();
      let document = parse_source_row(&row).unwrap();

      assert_eq!(document.version, 9_007_199_254_740_991);
      assert_eq!(document.text["title"]["exact"], vec!["x", "y"]);
      assert_eq!(document.values["date"], 1.5);
      assert_eq!(document.children[0].anchor.as_deref(), Some("#p1"));
      assert_eq!(document.children[1].anchor, None);
      assert_eq!(document.audiences[0].audience_type, "role");
      assert!(parse_source_row(&Map::new()).is_err());
   }

   #[test]
   fn source_rows_keep_access_entries() {
      let mut document = SegmentDocument { id: "a".to_string(), version: 1, ..SegmentDocument::default() };
      let read_back = |document: &SegmentDocument| {
         let json = SourceRowView(document).to_js_json();
         let row: Map<String, Value> = serde_json::from_str(&json).unwrap();

         (json.contains("\"entries\""), parse_source_row(&row).unwrap().entries)
      };

      assert_eq!(read_back(&document), (false, Vec::new()));

      document.entries = serde_json::from_value(serde_json::json!([
         { "audiences": [ { "type": "role", "value": "r" } ], "fields": { "shelf": [ "main" ] } },
         { "audiences": [], "fields": {} },
      ]))
      .unwrap();

      assert_eq!(read_back(&document), (true, document.entries.clone()));
   }
}

/// The single-process merge the stored-task merge replaced, kept as the reference its
/// output must match byte for byte: three streaming passes over the parent's segments
/// (statistics, pair statistics, then base segments cut at `maxSegmentUnits` units).
#[cfg(test)]
pub(crate) mod one_pass {
   use super::*;
   use crate::build::builder::BaseContent;
   use crate::build::corpus_counter::CorpusCounter;
   use crate::build::delta::store_segment_files;
   use crate::build::segment_writer::{write_segment, PairWords, SegmentWriteOptions};
   use crate::manifest::segment_entry::SegmentKind;

   struct SliceWriter<'a> {
      ctx: &'a JobContext<'a>,
      counter: &'a CorpusCounter,
      pair_words: &'a PairWords,
      salt: u32,
      slice: Vec<SegmentDocument>,
      units: usize,
      ord_base: u32,
      content: DeltaContent,
   }

   impl SliceWriter<'_> {
      async fn push(&mut self, document: SegmentDocument) -> Result<()> {
         self.units += 1 + document.children.len();
         self.slice.push(document);

         if self.units >= self.ctx.max_segment_units {
            self.flush().await?;
         }

         Ok(())
      }

      async fn flush(&mut self) -> Result<()> {
         let segment_id = generate_ksuid(self.ctx.clock.as_ref(), self.ctx.random.as_ref())?;
         let parent = self.ctx.parent.unwrap();
         let options = SegmentWriteOptions {
            schema: &parent.manifest.schema,
            segment_id: segment_id.as_str(),
            kind: SegmentKind::Base,
            ord_base: self.ord_base,
            term_key_salt: self.salt,
            corpus: Some(self.counter.to_statistics()),
            is_corpus_total: true,
            is_collision_fatal: false,
            pair_words: Some(self.pair_words),
         };
         let result = write_segment(&self.slice, &options).await?;

         store_segment_files(self.ctx.durable.as_ref(), self.ctx.serving.as_ref(), self.ctx.index_id, &result).await?;
         self.content.add_stored_segment(result.entry, result.source, result.term_key_collisions);
         self.ord_base += self.slice.len() as u32;
         self.slice.clear();
         self.units = 0;
         Ok(())
      }
   }

   pub(crate) async fn build_merge(ctx: &JobContext<'_>) -> Result<BaseContent> {
      let (parent, snapshot) = ctx.parent.zip(ctx.snapshot).unwrap();
      let mut counter = CorpusCounter::new(&parent.manifest.schema);

      for segment_index in 0..parent.readers.len() {
         for (_, document) in read_live_documents(parent, snapshot, segment_index).await? {
            counter.add_sources(&document);
         }
      }

      let pair_words = counter.get_pair_words();

      if !pair_words.is_empty() {
         for segment_index in 0..parent.readers.len() {
            for (_, document) in read_live_documents(parent, snapshot, segment_index).await? {
               counter.add_pairs(&document, &pair_words);
            }
         }
      }

      let mut writer = SliceWriter {
         ctx,
         counter: &counter,
         pair_words: &pair_words,
         salt: parent.manifest.term_key_salt,
         slice: Vec::new(),
         units: 0,
         ord_base: 0,
         content: DeltaContent::default(),
      };

      for segment_index in 0..parent.readers.len() {
         for (_, document) in read_live_documents(parent, snapshot, segment_index).await? {
            writer.push(document).await?;
         }
      }

      if !writer.slice.is_empty() || writer.content.segments.is_empty() {
         writer.flush().await?;
      }

      let mut content = writer.content;

      content.deletes = parent.manifest.deletes.clone();

      let shared_dictionary = add_shared_dictionary(ctx, &mut content).await?;

      Ok(BaseContent { content, shared_dictionary, ..BaseContent::default() })
   }
}
