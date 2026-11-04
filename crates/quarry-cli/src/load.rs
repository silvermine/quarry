//! `quarry load` and `quarry write`: commit the upserts in JSON Lines files through the
//! producer API, as one replace (`load`, to load a test corpus) or as one transaction
//! with optional filter deletes (`write`, to apply changes). Each line is one upsert in
//! the part format (docs/producers.md#operations), with its own version; the producer
//! validates each one as it is added.

use std::io::BufRead;
use std::path::{Path, PathBuf};

use quarry::producer::format::{Document, Filter};
use quarry::producer::producer::{Producer, Transaction};
use quarry::schema::index_schema::{parse_index_schema, IndexSchema};
use serde_json::{json, Value};

use crate::stores::Stores;

/// How many sealed parts may upload at once. Several in flight keep the link busy; the
/// bound keeps a large load's memory to that many parts.
const PARTS_IN_FLIGHT: usize = 8;

/// Reads a schema file: the schema itself, or an object whose `schema` holds it, such as
/// a rebuild batch's completion record.
fn read_schema(path: &Path) -> Result<Value, String> {
   let bytes = std::fs::read(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
   let value: Value = serde_json::from_slice(&bytes).map_err(|err| format!("{} is not JSON: {err}", path.display()))?;

   match value.get("schema") {
      Some(schema) if value.get("fields").is_none() => Ok(schema.clone()),
      _ => Ok(value),
   }
}

/// Reads one line as a document and its version.
fn decode_upsert(line: &str, schema: &IndexSchema) -> Result<(Document, Option<u64>), String> {
   let operation: Value = serde_json::from_str(line).map_err(|err| format!("not JSON: {err}"))?;
   let Value::Object(mut object) = operation else {
      return Err("not a JSON object".to_string());
   };

   match object.shift_remove("op") {
      Some(Value::String(op)) if op == "upsert" => {}
      None => {}
      Some(other) => return Err(format!("only upserts can be loaded, not {other}")),
   }

   let version = match object.shift_remove("version") {
      None | Some(Value::Null) => None,
      Some(version) => Some(version.as_u64().ok_or_else(|| format!("version {version} is not a whole number"))?),
   };
   let document = Document::from_json(&Value::Object(object), schema).map_err(|err| err.to_string())?;

   Ok((document, version))
}

/// Parses a filter delete given as `field=value[,value...]`.
pub fn parse_filter(text: &str) -> Result<Filter, String> {
   let (field, values) = text.split_once('=').ok_or_else(|| format!("filter {text} is not field=value[,value...]"))?;

   Ok(Filter::any_of(field, values.split(',').filter(|value| !value.is_empty())))
}

pub async fn load(
   stores: &Stores,
   index: &str,
   files: &[PathBuf],
   schema_path: &Path,
   replace_version: Option<u64>,
   compress_parts: bool,
) -> Result<Value, String> {
   let schema = parse_index_schema(read_schema(schema_path)?).map_err(|err| format!("invalid schema: {err}"))?;
   let producer = Producer::new(stores.durable.clone()).with_compressed_parts(compress_parts);
   let mut transaction = producer.begin_replace(index, Some(schema), replace_version).await.map_err(|err| err.to_string())?;
   let upserts = add_upserts(&mut transaction, files).await?;
   let commit = transaction.commit().await.map_err(|err| err.to_string())?;

   Ok(json!({ "index": index, "commit": commit.to_string(), "upserts": upserts }))
}

/// Commits the files' upserts as one transaction against the live schema, after deleting
/// every document that matches all of `filters`, if any are given.
pub async fn write(
   stores: &Stores,
   index: &str,
   files: &[PathBuf],
   filters: &[Filter],
   delete_version: Option<u64>,
   compress_parts: bool,
) -> Result<Value, String> {
   let producer = Producer::new(stores.durable.clone()).with_compressed_parts(compress_parts);
   let mut transaction = producer.begin(index).await.map_err(|err| err.to_string())?;

   if !filters.is_empty() {
      transaction.delete_where(filters, delete_version).map_err(|err| err.to_string())?;
   }

   let upserts = add_upserts(&mut transaction, files).await?;
   let commit = transaction.commit().await.map_err(|err| err.to_string())?;

   Ok(json!({ "index": index, "commit": commit.to_string(), "upserts": upserts, "filterDeletes": filters.len() }))
}

async fn add_upserts(transaction: &mut Transaction, files: &[PathBuf]) -> Result<u64, String> {
   let mut upserts: u64 = 0;

   for file in files {
      let reader = std::fs::File::open(file).map_err(|err| format!("cannot open {}: {err}", file.display()))?;

      for (number, line) in std::io::BufReader::new(reader).lines().enumerate() {
         let line = line.map_err(|err| format!("cannot read {}: {err}", file.display()))?;

         if line.trim().is_empty() {
            continue;
         }

         let at = |err: String| format!("{} line {}: {err}", file.display(), number + 1);
         let (document, version) = decode_upsert(&line, transaction.schema()).map_err(at)?;

         transaction.upsert(&document, version).map_err(|err| at(err.to_string()))?;
         upserts += 1;

         transaction.wait_for_parts(PARTS_IN_FLIGHT).await.map_err(|err| err.to_string())?;
      }
   }

   Ok(upserts)
}

#[cfg(test)]
mod tests {
   use super::*;
   use base64::Engine as _;
   use quarry::producer::format::FieldValue;

   fn schema() -> IndexSchema {
      parse_index_schema(json!({
         "fields": {
            "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1, "positions": true } } },
            "content": { "kind": "text", "unit": "child", "variants": { "exact": { "weight": 1, "positions": true } } },
            "site": { "kind": "keyword", "fast": true, "indexed": true },
         },
         "stored": [ "title" ],
      }))
      .unwrap()
   }

   #[test]
   fn reads_a_part_line_as_a_document() {
      let vector = base64::engine::general_purpose::STANDARD.encode([1.5f32.to_le_bytes(), (-2f32).to_le_bytes()].concat());
      let line = json!({
         "id": "a", "op": "upsert", "version": 7,
         "fields": { "title": { "exact": [ "hello", "world" ] }, "site": [ "one" ] },
         "vectors": { "v": vector },
         "children": [ { "key": "p1", "fields": { "content": { "exact": [ "x" ] } } } ],
         "stored": { "title": "Hello world" },
         "audiences": [ { "type": "public" } ],
      })
      .to_string();
      let (document, version) = decode_upsert(&line, &schema()).unwrap();

      assert_eq!(version, Some(7));
      assert_eq!(document.id, "a");
      assert_eq!(document.fields["site"], FieldValue::Keywords(vec!["one".to_string()]));
      assert!(matches!(&document.fields["title"], FieldValue::Tokens(tokens) if tokens["exact"] == ["hello", "world"]));
      assert_eq!(document.vectors["v"], [1.5, -2.0]);
      assert_eq!(document.children[0].key, "p1");
      assert_eq!(document.stored["title"], "Hello world");
      assert_eq!(document.audiences.len(), 1);
   }

   #[test]
   fn refuses_deletes() {
      assert!(decode_upsert(r#"{"id":"a","op":"delete","version":7}"#, &schema()).is_err());
   }

   #[test]
   fn reads_a_schema_inside_a_completion_record() {
      let dir = std::env::temp_dir().join(format!("quarry-load-test-{}", std::process::id()));
      let path = dir.join("complete.json");

      std::fs::create_dir_all(&dir).unwrap();
      std::fs::write(&path, r#"{"parts":1,"schema":{"fields":{}}}"#).unwrap();
      assert_eq!(read_schema(&path).unwrap(), json!({ "fields": {} }));
      std::fs::write(&path, r#"{"fields":{},"stored":[]}"#).unwrap();
      assert_eq!(read_schema(&path).unwrap(), json!({ "fields": {}, "stored": [] }));
      std::fs::remove_dir_all(&dir).unwrap();
   }
}
