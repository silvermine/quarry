//! The index schema (docs/schema.md): parsing with its defaults, and the helpers queries
//! use.

use std::collections::HashSet;
use std::sync::OnceLock;

use indexmap::IndexMap;
use serde::Deserialize;

use crate::errors::{QuarryError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum Unit {
   #[default]
   Document,
   Child,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Variant {
   pub weight: f64,
   #[serde(default)]
   pub positions: bool,

   /// Marks tokens that keep the searcher's own spelling, for exact matching.
   #[serde(default)]
   pub exact: bool,

   /// Makes this a pair variant derived by the builder from the named source variant.
   #[serde(default)]
   pub pairs_of: Option<String>,

   /// For a pair variant: a word is common when more than this share of units hold it.
   #[serde(default = "default_common_share")]
   pub common_share: f64,

   /// For a pair variant: the most common words a segment keeps.
   #[serde(default = "default_max_common_words")]
   pub max_common_words: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextField {
   #[serde(default)]
   pub unit: Unit,
   pub variants: IndexMap<String, Variant>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeywordField {
   #[serde(default)]
   pub fast: bool,
   #[serde(default)]
   pub indexed: bool,
}

/// A `date` or `number` field.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ValueField {
   #[serde(default)]
   pub fast: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Partitioning {
   #[serde(default = "default_min_rows")]
   pub min_rows: u32,
   #[serde(default = "default_max_partitions")]
   pub max_partitions: u32,
   #[serde(default = "default_kmeans_passes")]
   pub kmeans_passes: u32,
}

impl Default for Partitioning {
   fn default() -> Partitioning {
      Partitioning { min_rows: default_min_rows(), max_partitions: default_max_partitions(), kmeans_passes: default_kmeans_passes() }
   }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VectorField {
   #[serde(default = "default_child")]
   pub unit: Unit,
   pub dims: u32,

   /// Defaults to `dims` (filled in by `parse_index_schema`).
   #[serde(default)]
   pub rescore_dims: u32,
   #[serde(default)]
   pub partitioning: Partitioning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttributeKind {
   Exact,
   AnyOf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Attribute {
   pub id: u32,
   pub kind: AttributeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Visibility {
   Public,
   None,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionField {
   #[serde(default = "default_predicate")]
   pub predicate: String,
   pub default_visibility: Visibility,
   #[serde(default)]
   pub attributes: IndexMap<String, Attribute>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FieldDefinition {
   Text(TextField),
   Keyword(KeywordField),
   Date(ValueField),
   Number(ValueField),
   Vector(VectorField),
   Permission(PermissionField),
}

impl FieldDefinition {
   /// The field's `kind`, as the schema spells it.
   pub fn kind(&self) -> &'static str {
      match self {
         FieldDefinition::Text(_) => "text",
         FieldDefinition::Keyword(_) => "keyword",
         FieldDefinition::Date(_) => "date",
         FieldDefinition::Number(_) => "number",
         FieldDefinition::Vector(_) => "vector",
         FieldDefinition::Permission(_) => "permission",
      }
   }

   /// Whether this is a keyword, date, or number field with fast values.
   pub fn is_fast(&self) -> bool {
      match self {
         FieldDefinition::Keyword(field) => field.fast,
         FieldDefinition::Date(field) | FieldDefinition::Number(field) => field.fast,
         _ => false,
      }
   }

   pub fn as_text(&self) -> Option<&TextField> {
      match self {
         FieldDefinition::Text(field) => Some(field),
         _ => None,
      }
   }

   pub fn as_vector(&self) -> Option<&VectorField> {
      match self {
         FieldDefinition::Vector(field) => Some(field),
         _ => None,
      }
   }

   pub fn as_permission(&self) -> Option<&PermissionField> {
      match self {
         FieldDefinition::Permission(field) => Some(field),
         _ => None,
      }
   }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PhraseMode {
   Adjacent,
   #[default]
   Proximity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum MatchMode {
   #[default]
   Loose,
   ExactFirst,
   Exact,
}

impl MatchMode {
   pub fn as_str(&self) -> &'static str {
      match self {
         MatchMode::Loose => "loose",
         MatchMode::ExactFirst => "exactFirst",
         MatchMode::Exact => "exact",
      }
   }
}

/// Whether common words a query's pair terms cover are scored on their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum CommonWords {
   Score,
   #[default]
   Pairs,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryDefaults {
   #[serde(default = "default_k")]
   pub k: usize,
   #[serde(default = "default_rescore_window")]
   pub rescore_window: usize,
   #[serde(default = "default_rrf_k")]
   pub rrf_k: f64,
   #[serde(default = "default_vector_scan_target")]
   pub vector_scan_target: usize,
   #[serde(default = "default_phrase_weight")]
   pub phrase_weight: f64,
   #[serde(default)]
   pub phrase_mode: PhraseMode,
   #[serde(default, rename = "match")]
   pub match_mode: MatchMode,
   #[serde(default = "default_synonym_weight")]
   pub synonym_weight: f64,
   #[serde(default)]
   pub common_words: CommonWords,
   #[serde(default = "default_common_words_share")]
   pub common_words_share: f64,
   #[serde(default = "default_max_expansions")]
   pub max_expansions: usize,
}

impl Default for QueryDefaults {
   fn default() -> QueryDefaults {
      QueryDefaults {
         k: default_k(),
         rescore_window: default_rescore_window(),
         rrf_k: default_rrf_k(),
         vector_scan_target: default_vector_scan_target(),
         phrase_weight: default_phrase_weight(),
         phrase_mode: PhraseMode::default(),
         match_mode: MatchMode::default(),
         synonym_weight: default_synonym_weight(),
         common_words: CommonWords::default(),
         common_words_share: default_common_words_share(),
         max_expansions: default_max_expansions(),
      }
   }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Bm25 {
   #[serde(default = "default_k1")]
   pub k1: f64,
   #[serde(default = "default_b")]
   pub b: f64,
}

impl Default for Bm25 {
   fn default() -> Bm25 {
      Bm25 { k1: default_k1(), b: default_b() }
   }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BreadthBonus {
   #[serde(default)]
   pub per_extra_child: f64,
   #[serde(default)]
   pub cap: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Collapse {
   #[serde(default = "default_collapse_key")]
   pub key: String,
   #[serde(default = "default_aggregate")]
   pub aggregate: String,
   #[serde(default)]
   pub breadth_bonus: BreadthBonus,
}

impl Default for Collapse {
   fn default() -> Collapse {
      Collapse { key: default_collapse_key(), aggregate: default_aggregate(), breadth_bonus: BreadthBonus::default() }
   }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SortOrder {
   Asc,
   Desc,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TieBreak {
   pub field: String,
   pub order: SortOrder,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppliesTo {
   pub field: String,
   pub any_of: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Recency {
   pub field: String,
   pub half_life_days: f64,
   pub floor: f64,
   #[serde(default)]
   pub applies_to: Option<AppliesTo>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Adjustments {
   #[serde(default)]
   pub recency: Option<Recency>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IndexSchema {
   pub fields: IndexMap<String, FieldDefinition>,
   #[serde(default)]
   pub stored: Vec<String>,
   #[serde(default)]
   pub bm25: Bm25,
   #[serde(default)]
   pub collapse: Collapse,
   #[serde(default)]
   pub tie_break: Vec<TieBreak>,
   #[serde(default)]
   pub adjustments: Adjustments,
   #[serde(default)]
   pub query_defaults: QueryDefaults,

   #[serde(skip)]
   exact_variants: OnceLock<HashSet<String>>,
}

/// Parse an index schema from JSON (docs/schema.md), filling in defaults.
pub fn parse_index_schema(input: serde_json::Value) -> Result<IndexSchema> {
   let mut schema: IndexSchema =
      serde_json::from_value(input).map_err(|err| QuarryError::InvalidRequest(format!("invalid index schema: {err}")))?;

   finish_index_schema(&mut schema);
   Ok(schema)
}

/// Fill in the defaults serde cannot express on its own, for a schema deserialized as
/// part of a larger document.
pub fn finish_index_schema(schema: &mut IndexSchema) {
   for field in schema.fields.values_mut() {
      if let FieldDefinition::Vector(vector) = field {
         if vector.rescore_dims == 0 {
            vector.rescore_dims = vector.dims;
         }
      }
   }
}

/// List a text field's pair variants with their source variants, sorted by pair variant.
pub fn list_pair_variants(field: &TextField) -> Vec<(String, String)> {
   let mut names: Vec<&String> = field.variants.keys().collect();

   names.sort();
   names
      .into_iter()
      .filter_map(|variant| field.variants[variant].pairs_of.as_ref().map(|source| (variant.clone(), source.clone())))
      .collect()
}

/// List the variant names declared `exact`. Pair variants of exact variants match the
/// searcher's spelling too, but are derived, so they never carry request tokens.
pub fn list_exact_variants(schema: &IndexSchema) -> &HashSet<String> {
   schema.exact_variants.get_or_init(|| {
      schema
         .fields
         .values()
         .filter_map(FieldDefinition::as_text)
         .flat_map(|field| field.variants.iter())
         .filter(|(_, config)| config.exact)
         .map(|(name, _)| name.clone())
         .collect()
   })
}

/// List a schema's text field variants as `{field}.{variant}` names, in UTF-8 byte order
/// of field name, then variant name: the order scores are summed in.
pub fn list_text_field_variants(schema: &IndexSchema) -> Vec<String> {
   let mut field_names: Vec<&String> = schema.fields.keys().collect();
   let mut names = Vec::new();

   field_names.sort();

   for field_name in field_names {
      let Some(field) = schema.fields[field_name].as_text() else {
         continue;
      };
      let mut variants: Vec<&String> = field.variants.keys().collect();

      variants.sort();
      variants.into_iter().for_each(|variant| names.push(format!("{field_name}.{variant}")));
   }

   names
}

fn default_common_share() -> f64 {
   0.05
}

fn default_max_common_words() -> u32 {
   256
}

fn default_min_rows() -> u32 {
   50000
}

fn default_max_partitions() -> u32 {
   768
}

fn default_kmeans_passes() -> u32 {
   2
}

fn default_child() -> Unit {
   Unit::Child
}

fn default_predicate() -> String {
   "subset-match".to_string()
}

fn default_k() -> usize {
   10
}

fn default_rescore_window() -> usize {
   100
}

fn default_rrf_k() -> f64 {
   60.0
}

fn default_vector_scan_target() -> usize {
   48000
}

fn default_phrase_weight() -> f64 {
   0.032
}

fn default_synonym_weight() -> f64 {
   0.5
}

fn default_common_words_share() -> f64 {
   0.2
}

fn default_max_expansions() -> usize {
   16
}

fn default_k1() -> f64 {
   1.2
}

fn default_b() -> f64 {
   0.5
}

fn default_collapse_key() -> String {
   "document".to_string()
}

fn default_aggregate() -> String {
   "max".to_string()
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn fills_defaults_and_lists_variants() {
      let schema = parse_index_schema(serde_json::json!({
            "fields": {
                "title": { "kind": "text", "variants": { "loose": { "weight": 2 }, "exact": { "weight": 4, "exact": true } } },
                "body": { "kind": "text", "unit": "child", "variants": { "pair": { "weight": 1, "pairsOf": "exact" }, "exact": { "weight": 1, "exact": true } } },
                "vec": { "kind": "vector", "dims": 64 },
                "when": { "kind": "date", "fast": true },
            },
        }))
        .unwrap();

      assert_eq!(list_text_field_variants(&schema), vec!["body.exact", "body.pair", "title.exact", "title.loose"]);
      assert_eq!(list_exact_variants(&schema).len(), 1);
      assert_eq!(schema.fields["vec"].as_vector().unwrap().rescore_dims, 64);
      assert_eq!(schema.fields["vec"].as_vector().unwrap().unit, Unit::Child);
      assert!(schema.fields["when"].is_fast());
      assert_eq!(schema.query_defaults.k, 10);
      assert_eq!(schema.bm25.k1, 1.2);
      assert_eq!(list_pair_variants(schema.fields["body"].as_text().unwrap()), vec![("pair".to_string(), "exact".to_string())]);
   }

   #[test]
   fn rejects_unknown_properties() {
      assert!(parse_index_schema(serde_json::json!({ "fields": {}, "extra": 1 })).is_err());
      assert!(parse_index_schema(serde_json::json!({ "fields": { "a": { "kind": "keyword", "nope": true } } })).is_err());
   }
}
