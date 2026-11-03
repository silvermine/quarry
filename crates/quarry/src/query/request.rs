//! Search requests (docs/query.md#request): serde checks their structure (types, unknown
//! properties), and `normalize_request` checks their values, then fills in defaults.

use std::collections::HashSet;

use base64::Engine as _;
use indexmap::IndexMap;
use serde::Deserialize;

use crate::errors::{QuarryError, Result};
pub use crate::formats::permissions::Claim;
use crate::schema::index_schema::{list_exact_variants, FieldDefinition, IndexSchema};
pub use crate::schema::index_schema::{CommonWords, MatchMode, PhraseMode};

const MAX_RESULTS: usize = 1000;
const DEFAULT_MIN_DEPTH: usize = 100;

/// A filter bound: a number, or for date fields an ISO 8601 date or time.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum FilterBound {
   Number(f64),
   Text(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FilterInput {
   pub field: String,
   #[serde(default)]
   pub any_of: Option<Vec<String>>,
   #[serde(default)]
   pub gt: Option<FilterBound>,
   #[serde(default)]
   pub gte: Option<FilterBound>,
   #[serde(default)]
   pub lt: Option<FilterBound>,
   #[serde(default)]
   pub lte: Option<FilterBound>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PhraseInput {
   #[serde(default)]
   pub enabled: Option<bool>,
   #[serde(default)]
   pub window: Option<f64>,
   #[serde(default)]
   pub weight: Option<f64>,
   #[serde(default)]
   pub mode: Option<PhraseMode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FusionInput {
   #[serde(default)]
   pub rrf_k: Option<f64>,
   #[serde(default)]
   pub lexical_weight: Option<f64>,
   #[serde(default)]
   pub vector_weight: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SynonymsInput {
   #[serde(default)]
   pub enabled: Option<bool>,
   #[serde(default)]
   pub weight: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VectorInput {
   pub field: String,

   /// The query vector as base64 of little-endian float32 values.
   pub f32: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
   pub id: String,
   pub rank: usize,
}

/// A search request as JSON (docs/query.md#request). Integer properties are `f64` where
/// a fractional value is rejected with a message rather than a parse failure.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SearchRequest {
   pub index: String,
   #[serde(default)]
   pub epoch: Option<f64>,
   #[serde(default)]
   pub tokens: Option<IndexMap<String, Vec<String>>>,
   #[serde(default)]
   pub fields: Option<Vec<String>>,
   #[serde(default)]
   pub boosts: Option<IndexMap<String, f64>>,
   #[serde(default)]
   pub vector: Option<VectorInput>,
   #[serde(default)]
   pub filters: Option<Vec<FilterInput>>,
   #[serde(default)]
   pub claims: Option<Vec<Claim>>,
   #[serde(default)]
   pub phrase: Option<PhraseInput>,
   #[serde(default, rename = "match")]
   pub match_mode: Option<MatchMode>,
   #[serde(default)]
   pub common_words: Option<CommonWords>,
   #[serde(default)]
   pub common_words_share: Option<f64>,
   #[serde(default)]
   pub synonyms: Option<SynonymsInput>,
   #[serde(default)]
   pub fusion: Option<FusionInput>,
   #[serde(default)]
   pub vector_scan_target: Option<f64>,
   #[serde(default)]
   pub pins: Option<Vec<Pin>>,
   #[serde(default)]
   pub k: Option<f64>,
   #[serde(default)]
   pub from: Option<f64>,
   #[serde(default)]
   pub depth: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
   AnyOf { field: String, values: Vec<String> },
   Range { field: String, gt: Option<f64>, gte: Option<f64>, lt: Option<f64>, lte: Option<f64> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueryVector {
   pub field: String,
   pub values: Vec<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhraseOptions {
   pub enabled: bool,
   pub window: usize,
   pub weight: f64,
   pub mode: PhraseMode,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SynonymOptions {
   pub enabled: bool,
   pub weight: f64,
   pub max_expansions: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FusionOptions {
   pub rrf_k: f64,
   pub lexical_weight: f64,
   pub vector_weight: f64,
}

/// A validated request with every default filled in.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedRequest {
   pub index: String,
   pub epoch: Option<u64>,
   pub tokens: IndexMap<String, Vec<String>>,
   pub fields: Vec<String>,
   pub boosts: IndexMap<String, f64>,
   pub vector: Option<QueryVector>,
   pub filters: Vec<Filter>,
   pub claims: Vec<Claim>,
   pub phrase: PhraseOptions,

   /// The request's `match`.
   pub match_mode: MatchMode,

   /// Whether common words a query's pair terms cover are scored on their own.
   pub common_words: CommonWords,

   /// In `pairs` mode, a covered word is left to its pairs above this share of units.
   pub common_words_share: f64,

   /// The tokens of the request's exact variants (docs/ranking.md#exact-matching).
   pub exact_tokens: IndexMap<String, Vec<String>>,
   pub synonyms: SynonymOptions,
   pub fusion: FusionOptions,
   pub vector_scan_target: usize,
   pub pins: Vec<Pin>,
   pub k: usize,
   pub from: usize,
   pub depth: usize,
}

fn invalid(message: impl Into<String>) -> QuarryError {
   QuarryError::InvalidRequest(message.into())
}

fn is_index_id(index: &str) -> bool {
   let is_charset = index.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');

   (1..=64).contains(&index.len()) && is_charset
}

/// Check a number zod declares an integer within bounds, and convert it.
fn to_int(name: &str, value: f64, min: f64, max: f64) -> Result<usize> {
   if value.fract() != 0.0 || !value.is_finite() || value < min || value > max {
      return Err(invalid(format!("invalid search request: {name} must be an integer from {min} to {max}")));
   }

   Ok(value as usize)
}

fn optional_int(name: &str, value: Option<f64>, min: f64, max: f64) -> Result<Option<usize>> {
   value.map(|number| to_int(name, number, min, max)).transpose()
}

fn check_range(name: &str, value: Option<f64>, min: f64, max: f64) -> Result<()> {
   let is_valid = value.is_none_or(|number| number >= min && number <= max);

   if !is_valid {
      return Err(invalid(format!("invalid search request: {name} is out of range")));
   }

   Ok(())
}

/// The rules zod checks beyond structure: the index pattern, integer and range bounds.
fn assert_request_values(request: &SearchRequest) -> Result<()> {
   if !is_index_id(&request.index) {
      return Err(invalid("invalid search request: index must match ^[a-z0-9-]{1,64}$"));
   }

   let unbounded = f64::MAX;

   optional_int("epoch", request.epoch, 1.0, unbounded)?;
   optional_int("vectorScanTarget", request.vector_scan_target, 0.0, unbounded)?;
   optional_int("k", request.k, 1.0, unbounded)?;
   optional_int("from", request.from, 0.0, unbounded)?;
   optional_int("depth", request.depth, 1.0, MAX_RESULTS as f64)?;
   check_range("commonWordsShare", request.common_words_share, 0.0, 1.0)?;

   let phrase = request.phrase.clone().unwrap_or_default();
   let fusion = request.fusion.clone().unwrap_or_default();
   let synonyms = request.synonyms.clone().unwrap_or_default();

   optional_int("phrase.window", phrase.window, 1.0, MAX_RESULTS as f64)?;
   check_range("phrase.weight", phrase.weight, 0.0, unbounded)?;
   check_range("fusion.rrfK", fusion.rrf_k, 0.0, unbounded)?;
   check_range("fusion.lexicalWeight", fusion.lexical_weight, 0.0, unbounded)?;
   check_range("fusion.vectorWeight", fusion.vector_weight, 0.0, unbounded)?;
   check_range("synonyms.weight", synonyms.weight, 0.0, 1.0)?;

   let has_bad_boost = request.boosts.iter().flatten().any(|(_, boost)| *boost <= 0.0);
   let has_bad_pin = request.pins.iter().flatten().any(|pin| pin.id.is_empty() || pin.rank < 1 || pin.rank > MAX_RESULTS);

   if has_bad_boost || has_bad_pin {
      return Err(invalid("invalid search request: boosts must be positive, and pins need an id and a rank from 1 to 1000"));
   }

   Ok(())
}

fn decode_vector(base64: &str, dims: u32) -> Result<Vec<f32>> {
   let dims = dims as usize;
   let bytes = decode_base64(base64);

   if bytes.len() != dims * 4 {
      return Err(invalid(format!("query vector must be {dims} float32 values")));
   }

   let values: Vec<f32> = bytes.chunks_exact(4).map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])).collect();

   if values.iter().any(|value| !value.is_finite()) {
      return Err(invalid("query vector has a non-finite component"));
   }

   Ok(values)
}

/// Decode base64 leniently: either alphabet, padding optional, and characters outside the
/// alphabet skipped rather than rejected.
fn decode_base64(text: &str) -> Vec<u8> {
   let cleaned: String = text
      .chars()
      .take_while(|character| *character != '=')
      .filter_map(|character| match character {
         'A'..='Z' | 'a'..='z' | '0'..='9' | '+' | '/' => Some(character),
         '-' => Some('+'),
         '_' => Some('/'),
         _ => None,
      })
      .collect();

   let engine = base64::engine::GeneralPurpose::new(
      &base64::alphabet::STANDARD,
      base64::engine::GeneralPurposeConfig::new()
         .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone)
         .with_decode_allow_trailing_bits(true),
   );

   // A lone trailing character carries no whole byte, so it is dropped.
   let usable = if cleaned.len() % 4 == 1 { &cleaned[..cleaned.len() - 1] } else { &cleaned[..] };

   engine.decode(usable).unwrap_or_default()
}

/// Parse a date bound as `Date.parse` does for the forms filters use: a `YYYY-MM-DD`
/// date (as UTC midnight) or an ISO 8601 date-time with a zone.
fn parse_date_millis(value: &str) -> Option<f64> {
   use time::format_description::well_known::Rfc3339;

   let text = if value.len() == 10 { format!("{value}T00:00:00Z") } else { value.to_string() };
   let parsed = time::OffsetDateTime::parse(&text, &Rfc3339).ok()?;

   Some((parsed.unix_timestamp_nanos() / 1_000_000) as f64)
}

fn to_bound(value: &Option<FilterBound>, is_date: bool) -> Result<Option<f64>> {
   let Some(value) = value else {
      return Ok(None);
   };

   match (value, is_date) {
      (FilterBound::Number(number), _) => Ok(Some(*number)),
      (FilterBound::Text(_), false) => Err(invalid("number filters take numbers")),
      (FilterBound::Text(text), true) => {
         parse_date_millis(text).map(Some).ok_or_else(|| invalid(format!("invalid date in filter: {text}")))
      }
   }
}

fn normalize_filter(filter: &FilterInput, schema: &IndexSchema) -> Result<Filter> {
   let field = schema.fields.get(&filter.field);
   let is_fast = field.is_some_and(FieldDefinition::is_fast);

   let Some(field) = field.filter(|_| is_fast) else {
      return Err(invalid(format!("filter field must be a fast keyword, date, or number field: {}", filter.field)));
   };

   if let FieldDefinition::Keyword(_) = field {
      let Some(values) = &filter.any_of else {
         return Err(invalid(format!("keyword filters take anyOf: {}", filter.field)));
      };

      return Ok(Filter::AnyOf { field: filter.field.clone(), values: values.clone() });
   }

   let is_date = matches!(field, FieldDefinition::Date(_));

   Ok(Filter::Range {
      field: filter.field.clone(),
      gt: to_bound(&filter.gt, is_date)?,
      gte: to_bound(&filter.gte, is_date)?,
      lt: to_bound(&filter.lt, is_date)?,
      lte: to_bound(&filter.lte, is_date)?,
   })
}

fn assert_fields_and_boosts(request: &SearchRequest, fields: &[String], schema: &IndexSchema) -> Result<()> {
   for name in fields {
      if schema.fields.get(name).and_then(FieldDefinition::as_text).is_none() {
         return Err(invalid(format!("not a text field: {name}")));
      }
   }

   for field_variant in request.boosts.iter().flat_map(|boosts| boosts.keys()) {
      let mut parts = field_variant.split('.');
      let name = parts.next().unwrap_or("");
      let variant = parts.next().unwrap_or("");
      let text = schema.fields.get(name).and_then(FieldDefinition::as_text);

      if !text.is_some_and(|field| field.variants.contains_key(variant)) {
         return Err(invalid(format!("boost names an unknown field variant: {field_variant}")));
      }
   }

   let pins = request.pins.as_deref().unwrap_or(&[]);
   let ids: HashSet<&str> = pins.iter().map(|pin| pin.id.as_str()).collect();

   if ids.len() != pins.len() {
      return Err(invalid("a request names each pinned document at most once"));
   }

   Ok(())
}

fn resolve_vector(request: &SearchRequest, schema: &IndexSchema) -> Result<Option<QueryVector>> {
   let Some(vector) = &request.vector else {
      return Ok(None);
   };

   let Some(field) = schema.fields.get(&vector.field).and_then(FieldDefinition::as_vector) else {
      return Err(invalid(format!("not a vector field: {}", vector.field)));
   };

   Ok(Some(QueryVector { field: vector.field.clone(), values: decode_vector(&vector.f32, field.dims)? }))
}

fn resolve_paging(request: &SearchRequest, schema: &IndexSchema) -> Result<(usize, usize, usize)> {
   let k = request.k.map_or(schema.query_defaults.k, |value| value as usize);
   let from = request.from.map_or(0, |value| value as usize);
   let reach = from.saturating_add(k);
   let depth = request.depth.map_or(DEFAULT_MIN_DEPTH.max(reach), |value| value as usize);

   if reach > MAX_RESULTS || depth < reach {
      return Err(invalid("from + k may not exceed 1,000, and depth must be at least from + k"));
   }

   Ok((k, from, depth))
}

fn list_exact_tokens(tokens: &IndexMap<String, Vec<String>>, schema: &IndexSchema) -> IndexMap<String, Vec<String>> {
   let exact = list_exact_variants(schema);

   tokens
      .iter()
      .filter(|(variant, list)| exact.contains(*variant) && !list.is_empty())
      .map(|(variant, list)| (variant.clone(), list.clone()))
      .collect()
}

/// Derive the exact-only request: the same request, with only the exact variants' tokens
/// and no vector, which cannot express the searcher's own spelling.
pub fn to_exact_request(request: &NormalizedRequest) -> NormalizedRequest {
   // The exact test needs every typed token's own postings, common words included.
   NormalizedRequest { tokens: request.exact_tokens.clone(), vector: None, common_words: CommonWords::Score, ..request.clone() }
}

fn resolve_phrase(request: &SearchRequest, schema: &IndexSchema) -> PhraseOptions {
   let defaults = &schema.query_defaults;
   let phrase = request.phrase.clone().unwrap_or_default();

   PhraseOptions {
      enabled: phrase.enabled.unwrap_or(true),
      window: phrase.window.map_or(defaults.rescore_window, |window| window as usize),
      weight: phrase.weight.unwrap_or(defaults.phrase_weight),
      mode: phrase.mode.unwrap_or(defaults.phrase_mode),
   }
}

fn resolve_fusion(request: &SearchRequest, schema: &IndexSchema) -> FusionOptions {
   let fusion = request.fusion.clone().unwrap_or_default();

   FusionOptions {
      rrf_k: fusion.rrf_k.unwrap_or(schema.query_defaults.rrf_k),
      lexical_weight: fusion.lexical_weight.unwrap_or(1.0),
      vector_weight: fusion.vector_weight.unwrap_or(1.0),
   }
}

fn resolve_synonyms(request: &SearchRequest, schema: &IndexSchema, match_mode: MatchMode) -> SynonymOptions {
   let synonyms = request.synonyms.clone().unwrap_or_default();
   let weight = synonyms.weight.unwrap_or(schema.query_defaults.synonym_weight);

   // Exact mode searches only what the searcher typed, and a zero weight adds nothing.
   SynonymOptions {
      enabled: synonyms.enabled.unwrap_or(true) && match_mode != MatchMode::Exact && weight > 0.0,
      weight,
      max_expansions: schema.query_defaults.max_expansions,
   }
}

fn resolve_match(request: &SearchRequest, schema: &IndexSchema, exact_tokens: &IndexMap<String, Vec<String>>) -> Result<MatchMode> {
   let match_mode = request.match_mode.unwrap_or(schema.query_defaults.match_mode);

   if match_mode != MatchMode::Loose && exact_tokens.is_empty() {
      return Err(invalid(format!("match {} needs tokens for an exact variant", match_mode.as_str())));
   }

   Ok(match_mode)
}

/// Validate a search request against an index schema and fill in defaults
/// (docs/query.md#request). Invalid values are rejected, never clamped.
pub fn normalize_request(request: &SearchRequest, schema: &IndexSchema) -> Result<NormalizedRequest> {
   assert_request_values(request)?;

   let mut text_fields: Vec<String> =
      schema.fields.iter().filter(|(_, field)| field.as_text().is_some()).map(|(name, _)| name.clone()).collect();

   text_fields.sort();

   let fields = request.fields.clone().unwrap_or(text_fields);
   let (k, from, depth) = resolve_paging(request, schema)?;

   if request.tokens.is_none() && request.vector.is_none() {
      return Err(invalid("a request needs tokens, a vector, or both"));
   }

   assert_fields_and_boosts(request, &fields, schema)?;

   let tokens = request.tokens.clone().unwrap_or_default();
   let exact_tokens = list_exact_tokens(&tokens, schema);
   let match_mode = resolve_match(request, schema, &exact_tokens)?;
   let vector = resolve_vector(request, schema)?;
   let filters = request.filters.iter().flatten().map(|filter| normalize_filter(filter, schema)).collect::<Result<Vec<_>>>()?;
   let defaults = &schema.query_defaults;

   let normalized = NormalizedRequest {
      index: request.index.clone(),
      epoch: request.epoch.map(|epoch| epoch as u64),
      tokens,
      exact_tokens,
      fields,
      boosts: request.boosts.clone().unwrap_or_default(),
      vector,
      filters,
      claims: request.claims.clone().unwrap_or_default(),
      phrase: resolve_phrase(request, schema),
      match_mode,
      common_words: request.common_words.unwrap_or(defaults.common_words),
      common_words_share: request.common_words_share.unwrap_or(defaults.common_words_share),
      synonyms: resolve_synonyms(request, schema, match_mode),
      fusion: resolve_fusion(request, schema),
      vector_scan_target: request.vector_scan_target.map_or(defaults.vector_scan_target, |value| value as usize),
      pins: request.pins.clone().unwrap_or_default(),
      k,
      from,
      depth,
   };

   // Exact mode searches only the searcher's own spelling, so it ignores a vector rather
   // than rejecting a request that carries one.
   if match_mode == MatchMode::Exact {
      return Ok(to_exact_request(&normalized));
   }

   Ok(normalized)
}
