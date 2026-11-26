//! Document permissions (docs/formats/permissions.md): the string table, the permission
//! index and its audience groups with their document bitmaps, and the query side that
//! compiles a searcher's claims and evaluates them against the index.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use indexmap::IndexMap;

use crate::errors::{QuarryError, Result};
use crate::formats::byte_reader::ByteReader;
use crate::formats::byte_writer::ByteWriter;
use crate::formats::header::{read_header, write_header, Magic, HEADER_SIZE};
use crate::formats::roaring::{encode_roaring, for_each_roaring};
use crate::schema::canonical_json::JsJson;

pub const NO_VALUE: u32 = 0xffff_ffff;
pub const MAX_ATTRIBUTES: usize = 16;

const MAX_AUDIENCES: usize = 65535;
const MAX_ANY_OF_VALUES: usize = 65535;
const MISSING: i64 = -1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize)]
pub enum AttributeKind {
   #[serde(rename = "exact")]
   Exact,
   #[serde(rename = "anyOf")]
   AnyOf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultVisibility {
   Public,
   None,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct AttributeSpec {
   pub name: String,
   pub id: u32,
   pub kind: AttributeKind,
}

/// A searcher-side permission label, derived by the caller from verified credentials.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Claim {
   #[serde(rename = "type")]
   pub claim_type: String,
   pub value: String,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub attributes: Option<BTreeMap<String, String>>,
}

/// One claim's attribute values as string IDs, indexed by attribute ID; `MISSING` (-1)
/// where the claim lacks the attribute or its value is not in the segment's table.
pub type ClaimAttributes = [i64; MAX_ATTRIBUTES];

/// A searcher's claims, translated through one segment's string table and indexed for
/// per-candidate evaluation, keyed by (type, value) string IDs.
#[derive(Debug, Clone, Default)]
pub struct CompiledClaims {
   pub by_type_and_value: HashMap<(u32, u32), Vec<ClaimAttributes>>,
   pub by_type: HashMap<u32, Vec<ClaimAttributes>>,
}

/// A byte range in the groups file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BitmapRange {
   pub offset: u32,
   pub length: u32,
}

/// The unlabeled bitmap, if visible, and the groups to read, in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedGroups {
   pub unlabeled: Option<BitmapRange>,
   pub groups: Vec<BitmapRange>,
}

fn build_string_ids(strings: &[String]) -> HashMap<&str, u32> {
   // Like `new Map(entries)`, a repeated string keeps its last index.
   strings.iter().enumerate().map(|(index, value)| (value.as_str(), index as u32)).collect()
}

/// Compile claims against a segment's string table (docs/formats/permissions.md). A
/// string missing from the table cannot equal any stored string, so it fails only the
/// audiences that require it. Undeclared attributes are ignored.
pub fn compile_claims(claims: &[Claim], attributes: &[AttributeSpec], strings: &[String]) -> CompiledClaims {
   let by_name: HashMap<&str, &AttributeSpec> = attributes.iter().map(|spec| (spec.name.as_str(), spec)).collect();
   let string_ids = build_string_ids(strings);
   let mut compiled = CompiledClaims::default();

   for claim in claims {
      let Some(&type_id) = string_ids.get(claim.claim_type.as_str()) else {
         continue;
      };

      let mut claim_attributes: ClaimAttributes = [MISSING; MAX_ATTRIBUTES];

      for (name, value) in claim.attributes.iter().flatten() {
         let slot = by_name.get(name.as_str()).and_then(|spec| claim_attributes.get_mut(spec.id as usize));

         if let Some(slot) = slot {
            *slot = string_ids.get(value.as_str()).map_or(MISSING, |&id| i64::from(id));
         }
      }

      compiled.by_type.entry(type_id).or_default().push(claim_attributes);

      if let Some(&value_id) = string_ids.get(claim.value.as_str()) {
         compiled.by_type_and_value.entry((type_id, value_id)).or_default().push(claim_attributes);
      }
   }

   compiled
}

/// An audience attribute's value: one string for `exact`, any number for `anyOf`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum AudienceAttribute {
   One(String),
   Many(Vec<String>),
}

impl AudienceAttribute {
   fn as_slice(&self) -> &[String] {
      match self {
         AudienceAttribute::One(value) => std::slice::from_ref(value),
         AudienceAttribute::Many(values) => values,
      }
   }
}

/// A document-side permission label, as producers write it. Parsed audiences always
/// carry `attributes`, even when empty, and serialize that way.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Audience {
   #[serde(rename = "type")]
   pub audience_type: String,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub value: Option<String>,
   #[serde(default)]
   pub attributes: IndexMap<String, AudienceAttribute>,
}

/// One access entry of a document: audiences, and the values of the schema's entry fields,
/// that are tested together (docs/formats/permissions.md#access-entries).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct AccessEntry {
   #[serde(default)]
   pub audiences: Vec<Audience>,
   #[serde(default)]
   pub fields: IndexMap<String, Vec<String>>,
}

impl JsJson for AccessEntry {
   fn write_js_json(&self, out: &mut String) {
      out.push_str("{\"audiences\":");
      self.audiences.write_js_json(out);
      out.push_str(",\"fields\":");
      self.fields.write_js_json(out);
      out.push('}');
   }
}

impl JsJson for AudienceAttribute {
   fn write_js_json(&self, out: &mut String) {
      match self {
         AudienceAttribute::One(value) => value.write_js_json(out),
         AudienceAttribute::Many(values) => values.write_js_json(out),
      }
   }
}

impl JsJson for Audience {
   fn write_js_json(&self, out: &mut String) {
      out.push_str("{\"type\":");
      self.audience_type.write_js_json(out);

      if let Some(value) = &self.value {
         out.push_str(",\"value\":");
         value.write_js_json(out);
      }

      out.push_str(",\"attributes\":");
      self.attributes.write_js_json(out);
      out.push('}');
   }
}

/// Collect every string a segment's audiences use, in UTF-8 byte order, as the segment's
/// string table (`aud/strings.json`).
pub fn build_string_table<A: AsRef<[Audience]>>(audiences_per_document: &[A]) -> Vec<String> {
   let mut strings: BTreeSet<&str> = BTreeSet::new();

   for audience in audiences_per_document.iter().flat_map(|audiences| audiences.as_ref()) {
      strings.insert(&audience.audience_type);

      if let Some(value) = &audience.value {
         strings.insert(value);
      }

      for item in audience.attributes.values().flat_map(AudienceAttribute::as_slice) {
         strings.insert(item);
      }
   }

   strings.into_iter().map(str::to_string).collect()
}

/// The string table's object bytes: its JSON array.
pub fn encode_string_table(strings: &[String]) -> Vec<u8> {
   strings.to_js_json().into_bytes()
}

/// A segment's permission index (docs/formats/permissions.md): a small directory of
/// audience groups, one per (type, value), and the groups themselves, each its distinct
/// audiences followed by the bitmaps of the documents that carry them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPermissionIndex {
   pub index: Vec<u8>,
   pub groups: Vec<u8>,
}

struct PatternDraft {
   audience_type: u32,
   value: u32,
   record: Vec<u8>,
   documents: Vec<u32>,
}

struct AudienceEncoder<'a> {
   by_name: HashMap<&'a str, &'a AttributeSpec>,
   string_ids: HashMap<&'a str, u32>,
}

impl<'a> AudienceEncoder<'a> {
   fn new(attributes: &'a [AttributeSpec], strings: &'a [String]) -> AudienceEncoder<'a> {
      AudienceEncoder { by_name: attributes.iter().map(|spec| (spec.name.as_str(), spec)).collect(), string_ids: build_string_ids(strings) }
   }

   fn get_string_id(&self, value: &str) -> Result<u32> {
      self
         .string_ids
         .get(value)
         .copied()
         .ok_or_else(|| QuarryError::InvalidRequest(format!("string missing from the permission string table: {}", value)))
   }

   fn write_attribute(&self, record: &mut ByteWriter, spec: &AttributeSpec, value: &AudienceAttribute) -> Result<()> {
      if spec.kind == AttributeKind::Exact {
         let AudienceAttribute::One(value) = value else {
            return Err(QuarryError::InvalidRequest(format!("attribute {} is exact and takes one string", spec.name)));
         };

         record.write_u32(self.get_string_id(value)?);
         return Ok(());
      }

      let mut ids = value.as_slice().iter().map(|item| self.get_string_id(item)).collect::<Result<Vec<u32>>>()?;

      ids.sort_unstable();
      ids.dedup();

      if ids.len() > MAX_ANY_OF_VALUES {
         return Err(QuarryError::InvalidRequest("an anyOf attribute may have at most 65,535 values".to_string()));
      }

      record.write_u16(ids.len() as u16);

      for id in ids {
         record.write_u32(id);
      }

      Ok(())
   }

   fn encode(&self, audience: &Audience) -> Result<Vec<u8>> {
      let mut present = audience
         .attributes
         .iter()
         .map(|(name, value)| {
            self
               .by_name
               .get(name.as_str())
               .map(|spec| (*spec, value))
               .ok_or_else(|| QuarryError::InvalidRequest(format!("audience uses an undeclared attribute: {}", name)))
         })
         .collect::<Result<Vec<_>>>()?;
      let mut record = ByteWriter::new();

      present.sort_by_key(|(spec, _value)| spec.id);
      record.write_u32(self.get_string_id(&audience.audience_type)?);
      record.write_u32(audience.value.as_deref().map_or(Ok(NO_VALUE), |value| self.get_string_id(value))?);
      record.write_u16(present.iter().fold(0u32, |mask, (spec, _value)| mask | (1 << spec.id)) as u16);

      for (spec, value) in present {
         self.write_attribute(&mut record, spec, value)?;
      }

      Ok(record.into_bytes())
   }
}

/// Build a segment's permission index (`BSPX`) and groups (`BSPG`) from each document's
/// audiences, in ordinal order, and the string table from `build_string_table`: every
/// distinct audience once, grouped by type and value, with the roaring bitmap of the
/// documents that carry it, plus the bitmap of documents with no audiences. A query then
/// reads only the groups its claims could match, never a record per document.
pub fn encode_permission_index<A: AsRef<[Audience]>>(
   audiences_per_document: &[A],
   attributes: &[AttributeSpec],
   strings: &[String],
) -> Result<EncodedPermissionIndex> {
   let encoder = AudienceEncoder::new(attributes, strings);
   let mut drafts: HashMap<Vec<u8>, PatternDraft> = HashMap::new();
   let mut unlabeled: Vec<u32> = Vec::new();

   for (ordinal, audiences) in audiences_per_document.iter().enumerate() {
      let audiences = audiences.as_ref();
      let ordinal = ordinal as u32;

      if audiences.len() > MAX_AUDIENCES {
         return Err(QuarryError::InvalidRequest("a document or an access entry may have at most 65,535 audiences".to_string()));
      }

      if audiences.is_empty() {
         unlabeled.push(ordinal);
      }

      for audience in audiences {
         let record = encoder.encode(audience)?;
         let draft = drafts.entry(record).or_insert_with_key(|record| PatternDraft {
            audience_type: u32::from_le_bytes([record[0], record[1], record[2], record[3]]),
            value: u32::from_le_bytes([record[4], record[5], record[6], record[7]]),
            record: record.clone(),
            documents: Vec::new(),
         });

         if draft.documents.last() != Some(&ordinal) {
            draft.documents.push(ordinal);
         }
      }
   }

   // Records are distinct, so this order is total and the map's order cannot leak out.
   let mut patterns: Vec<PatternDraft> = drafts.into_values().collect();

   patterns.sort_by(|a, b| (a.audience_type, a.value, &a.record).cmp(&(b.audience_type, b.value, &b.record)));

   let mut groups = ByteWriter::new();
   let mut directory: Vec<(u32, u32, BitmapRange)> = Vec::new();

   write_header(&mut groups, Magic::PermissionGroups, 0, 0);

   let unlabeled_bitmap = encode_roaring(unlabeled);
   let unlabeled_range = BitmapRange { offset: groups.len() as u32, length: unlabeled_bitmap.len() as u32 };

   groups.write_bytes(&unlabeled_bitmap);

   for chunk in patterns.chunk_by(|a, b| a.audience_type == b.audience_type && a.value == b.value) {
      directory.push((chunk[0].audience_type, chunk[0].value, write_group(&mut groups, chunk)));
   }

   let mut index = ByteWriter::with_capacity(HEADER_SIZE + 8 + (16 * directory.len()));

   write_header(&mut index, Magic::PermissionIndex, directory.len() as u32, 0);
   index.write_u32(unlabeled_range.offset);
   index.write_u32(unlabeled_range.length);

   for (audience_type, value, range) in &directory {
      index.write_u32(*audience_type);
      index.write_u32(*value);
      index.write_u32(range.offset);
      index.write_u32(range.length);
   }

   Ok(EncodedPermissionIndex { index: index.into_bytes(), groups: groups.into_bytes() })
}

/// Write one group: a `u32` audience count, each audience's record with its bitmap's
/// offset and length relative to the group's start, then the bitmaps.
fn write_group(groups: &mut ByteWriter, patterns: &[PatternDraft]) -> BitmapRange {
   let bitmaps: Vec<Vec<u8>> = patterns.iter().map(|pattern| encode_roaring(pattern.documents.iter().copied())).collect();
   let records_length = 4 + patterns.iter().map(|pattern| pattern.record.len() + 8).sum::<usize>();
   let start = groups.len();
   let mut bitmap_offset = records_length;

   groups.write_u32(patterns.len() as u32);

   for (pattern, bitmap) in patterns.iter().zip(&bitmaps) {
      groups.write_bytes(&pattern.record);
      groups.write_u32(bitmap_offset as u32);
      groups.write_u32(bitmap.len() as u32);
      bitmap_offset += bitmap.len();
   }

   for bitmap in &bitmaps {
      groups.write_bytes(bitmap);
   }

   BitmapRange { offset: start as u32, length: (groups.len() - start) as u32 }
}

/// One stored audience; `attributes` holds, indexed by attribute ID, a string ID for
/// `exact` or sorted string IDs for `anyOf`.
struct StoredAudience {
   audience_type: u32,
   value: u32,
   mask: u16,
   attributes: [Option<StoredAttribute>; MAX_ATTRIBUTES],
}

enum StoredAttribute {
   Exact(u32),
   AnyOf(Vec<u32>),
}

/// A parsed permission index directory with the stock `subset-match` predicate.
#[derive(Debug, Clone)]
pub struct PermissionIndex {
   groups: HashMap<(u32, u32), BitmapRange>,
   unlabeled: BitmapRange,
   attribute_kinds: [Option<AttributeKind>; MAX_ATTRIBUTES],
}

impl PermissionIndex {
   pub fn new(bytes: &[u8], attributes: &[AttributeSpec]) -> Result<PermissionIndex> {
      let header = read_header(bytes, Magic::PermissionIndex)?;
      let count = header.record_count as usize;
      let mut reader = ByteReader::at(bytes, HEADER_SIZE);

      if bytes.len() != HEADER_SIZE + 8 + (16 * count) {
         return Err(QuarryError::CorruptData("permission index length does not match its groups".to_string()));
      }

      let mut attribute_kinds = [None; MAX_ATTRIBUTES];

      for spec in attributes {
         if let Some(slot) = attribute_kinds.get_mut(spec.id as usize) {
            *slot = Some(spec.kind);
         }
      }

      let unlabeled = BitmapRange { offset: reader.read_u32()?, length: reader.read_u32()? };
      let mut groups = HashMap::with_capacity(count);

      for _ in 0..count {
         let group_type = reader.read_u32()?;
         let value = reader.read_u32()?;
         let range = BitmapRange { offset: reader.read_u32()?, length: reader.read_u32()? };

         groups.insert((group_type, value), range);
      }

      Ok(PermissionIndex { groups, unlabeled, attribute_kinds })
   }

   /// List the groups a searcher's claims could match: for each claim, its type with its
   /// value and its type with no value; and the unlabeled documents when the schema's
   /// default visibility is public.
   pub fn list_groups(&self, claims: &CompiledClaims, default_visibility: DefaultVisibility) -> ListedGroups {
      let keys: HashSet<(u32, u32)> =
         claims.by_type_and_value.keys().copied().chain(claims.by_type.keys().map(|&group_type| (group_type, NO_VALUE))).collect();

      let mut groups: Vec<BitmapRange> = keys.iter().filter_map(|key| self.groups.get(key).copied()).collect();

      // Distinct directory entries have distinct offsets, so the set's iteration order
      // cannot change the sorted result.
      groups.sort_by_key(|range| range.offset);

      let unlabeled = if default_visibility == DefaultVisibility::Public { Some(self.unlabeled) } else { None };

      ListedGroups { unlabeled, groups }
   }

   /// Pick a group's bitmaps whose audiences some claim satisfies, as slices of the
   /// group's roaring bytes.
   pub fn list_matching_bitmaps<'g>(&self, group: &'g [u8], claims: &CompiledClaims) -> Result<Vec<&'g [u8]>> {
      let mut reader = ByteReader::new(group);
      let count = reader.read_u32()?;
      let mut matches = Vec::new();

      for _ in 0..count {
         let audience = self.read_audience(&mut reader)?;
         let offset = reader.read_u32()? as usize;
         let length = reader.read_u32()? as usize;

         let candidates = if audience.value == NO_VALUE {
            claims.by_type.get(&audience.audience_type)
         } else {
            claims.by_type_and_value.get(&(audience.audience_type, audience.value))
         };

         let is_match = candidates.is_some_and(|list| list.iter().any(|claim_attributes| satisfies(&audience, claim_attributes)));

         if is_match {
            // `subarray` clamps out-of-range ends rather than throwing.
            let start = offset.min(group.len());
            let end = offset.saturating_add(length).min(group.len());

            matches.push(&group[start..end]);
         }
      }

      Ok(matches)
   }

   fn get_attribute_kind(&self, id: usize) -> Result<AttributeKind> {
      self.attribute_kinds[id].ok_or_else(|| QuarryError::CorruptData(format!("permission index uses undeclared attribute ID {}", id)))
   }

   fn read_audience(&self, reader: &mut ByteReader<'_>) -> Result<StoredAudience> {
      let audience_type = reader.read_u32()?;
      let value = reader.read_u32()?;
      let mask = reader.read_u16()?;
      let mut attributes: [Option<StoredAttribute>; MAX_ATTRIBUTES] = Default::default();

      for (id, slot) in attributes.iter_mut().enumerate() {
         if (mask & (1 << id)) == 0 {
            continue;
         }

         *slot = Some(match self.get_attribute_kind(id)? {
            AttributeKind::Exact => StoredAttribute::Exact(reader.read_u32()?),
            AttributeKind::AnyOf => {
               let n = reader.read_u16()?;
               let mut ids = Vec::with_capacity(n as usize);

               for _ in 0..n {
                  ids.push(reader.read_u32()?);
               }
               StoredAttribute::AnyOf(ids)
            }
         });
      }

      Ok(StoredAudience { audience_type, value, mask, attributes })
   }
}

fn satisfies(audience: &StoredAudience, claim_attributes: &ClaimAttributes) -> bool {
   for (id, (&held, required)) in claim_attributes.iter().zip(audience.attributes.iter()).enumerate() {
      if (audience.mask & (1 << id)) == 0 {
         continue;
      }

      let is_held = match required {
         Some(StoredAttribute::Exact(required)) => i64::from(*required) == held,
         Some(StoredAttribute::AnyOf(required)) => required.iter().any(|&id| i64::from(id) == held),
         None => false,
      };

      if held < 0 || !is_held {
         return false;
      }
   }

   true
}

/// Union stored bitmaps into one visibility bitset, one bit per document.
pub fn union_visible_bitmaps(bitmaps: &[&[u8]], document_count: u32) -> Result<Vec<u8>> {
   let mut visible = vec![0u8; (document_count as usize).div_ceil(8)];

   for bytes in bitmaps {
      for_each_roaring(bytes, |ordinal| {
         // An ordinal past the document count sets no bit.
         if let Some(byte) = visible.get_mut((ordinal >> 3) as usize) {
            *byte |= 1 << (ordinal & 7);
         }
      })?;
   }

   Ok(visible)
}

/// Compute a segment's visibility bitset from a whole groups file in memory, as a query
/// does from ranged reads: for tests, tools, and anything holding the groups already.
pub fn compute_visibility(
   index: &PermissionIndex,
   groups: &[u8],
   claims: &CompiledClaims,
   default_visibility: DefaultVisibility,
   document_count: u32,
) -> Result<Vec<u8>> {
   let listed = index.list_groups(claims, default_visibility);

   let slice = |range: &BitmapRange| -> &[u8] {
      let start = (range.offset as usize).min(groups.len());
      let end = (range.offset as usize + range.length as usize).min(groups.len());

      &groups[start..end]
   };

   let mut bitmaps: Vec<&[u8]> = Vec::new();

   if let Some(unlabeled) = &listed.unlabeled {
      bitmaps.push(slice(unlabeled));
   }

   for range in &listed.groups {
      bitmaps.extend(index.list_matching_bitmaps(slice(range), claims)?);
   }

   union_visible_bitmaps(&bitmaps, document_count)
}

#[cfg(test)]
mod tests {
   use super::*;

   fn header(magic: &[u8], count: u32) -> Vec<u8> {
      let mut bytes = magic.to_vec();

      bytes.extend_from_slice(&1u16.to_le_bytes());
      bytes.extend_from_slice(&0u16.to_le_bytes());
      bytes.extend_from_slice(&count.to_le_bytes());
      bytes.extend_from_slice(&0u32.to_le_bytes());
      bytes
   }

   fn roaring(values: &[u16]) -> Vec<u8> {
      let mut bytes = Vec::new();

      bytes.extend_from_slice(&12346u32.to_le_bytes());
      bytes.extend_from_slice(&1u32.to_le_bytes());
      bytes.extend_from_slice(&0u16.to_le_bytes());
      bytes.extend_from_slice(&((values.len() - 1) as u16).to_le_bytes());
      bytes.extend_from_slice(&16u32.to_le_bytes());
      values.iter().for_each(|value| bytes.extend_from_slice(&value.to_le_bytes()));
      bytes
   }

   fn u32s(bytes: &mut Vec<u8>, values: &[u32]) {
      values.iter().for_each(|value| bytes.extend_from_slice(&value.to_le_bytes()));
   }

   // Strings: 0 "admin", 1 "club", 2 "en", 3 "lang", 4 "role", 5 "us".
   fn fixture() -> (PermissionIndex, Vec<u8>, Vec<String>, Vec<AttributeSpec>) {
      let strings: Vec<String> = ["admin", "club", "en", "lang", "role", "us"].iter().map(|s| s.to_string()).collect();
      let attributes = vec![AttributeSpec { name: "lang".to_string(), id: 0, kind: AttributeKind::AnyOf }];
      let mut groups = header(b"BSPG", 0);
      let unlabeled = roaring(&[0]);
      let unlabeled_range = (groups.len() as u32, unlabeled.len() as u32);

      groups.extend_from_slice(&unlabeled);

      // Group (club, us): one audience requiring lang en, carried by documents 1, 2.
      let group_start = groups.len();
      let bitmap = roaring(&[1, 2]);
      let record_length = 4 + 4 + 2 + 2 + 4;
      let mut group = Vec::new();

      u32s(&mut group, &[1, 1, 5]);
      group.extend_from_slice(&1u16.to_le_bytes());
      group.extend_from_slice(&1u16.to_le_bytes());
      u32s(&mut group, &[2, (4 + record_length + 8) as u32, bitmap.len() as u32]);
      group.extend_from_slice(&bitmap);
      groups.extend_from_slice(&group);

      // Group (role, no value): no attributes, carried by document 3.
      let role_start = groups.len();
      let role_bitmap = roaring(&[3]);
      let mut role = Vec::new();

      u32s(&mut role, &[1, 4, NO_VALUE]);
      role.extend_from_slice(&0u16.to_le_bytes());
      u32s(&mut role, &[4 + 10 + 8, role_bitmap.len() as u32]);
      role.extend_from_slice(&role_bitmap);
      groups.extend_from_slice(&role);

      let mut index = header(b"BSPX", 2);

      u32s(&mut index, &[unlabeled_range.0, unlabeled_range.1]);
      u32s(&mut index, &[1, 5, group_start as u32, group.len() as u32]);
      u32s(&mut index, &[4, NO_VALUE, role_start as u32, role.len() as u32]);

      (PermissionIndex::new(&index, &attributes).unwrap(), groups, strings, attributes)
   }

   fn claim(claim_type: &str, value: &str, lang: Option<&str>) -> Claim {
      Claim {
         claim_type: claim_type.to_string(),
         value: value.to_string(),
         attributes: lang.map(|lang| BTreeMap::from([("lang".to_string(), lang.to_string())])),
      }
   }

   fn visible(claims: &[Claim], visibility: DefaultVisibility) -> Vec<u8> {
      let (index, groups, strings, attributes) = fixture();
      let compiled = compile_claims(claims, &attributes, &strings);

      compute_visibility(&index, &groups, &compiled, visibility, 4).unwrap()
   }

   #[test]
   fn evaluates_subset_match() {
      assert_eq!(visible(&[], DefaultVisibility::Public), vec![0b0001]);
      assert_eq!(visible(&[], DefaultVisibility::None), vec![0]);
      assert_eq!(visible(&[claim("club", "us", Some("en"))], DefaultVisibility::None), vec![0b0110]);
      assert_eq!(visible(&[claim("club", "us", Some("fr"))], DefaultVisibility::None), vec![0]);
      assert_eq!(visible(&[claim("club", "us", None)], DefaultVisibility::None), vec![0]);
      assert_eq!(visible(&[claim("role", "anything", None)], DefaultVisibility::None), vec![0b1000]);
      assert_eq!(visible(&[claim("nope", "us", None)], DefaultVisibility::Public), vec![0b0001]);
   }

   #[test]
   fn rejects_bad_index_length() {
      let mut bytes = header(b"BSPX", 1);

      u32s(&mut bytes, &[0, 0]);
      assert!(PermissionIndex::new(&bytes, &[]).is_err());
   }

   fn audience(text: &str) -> Audience {
      serde_json::from_str(text).unwrap()
   }

   #[test]
   fn writes_an_index_the_reader_evaluates() {
      let attributes = vec![
         AttributeSpec { name: "lang".to_string(), id: 0, kind: AttributeKind::AnyOf },
         AttributeSpec { name: "site".to_string(), id: 3, kind: AttributeKind::Exact },
      ];
      let staff = audience(r#"{"type":"role","value":"staff","attributes":{"site":"north","lang":["fr","en","fr"]}}"#);
      let anyone = audience(r#"{"type":"role","attributes":{}}"#);
      let per_document = vec![vec![], vec![staff.clone()], vec![staff.clone(), staff], vec![anyone]];
      let strings = build_string_table(&per_document);

      assert_eq!(strings, ["en", "fr", "north", "role", "staff"]);
      assert_eq!(encode_string_table(&strings), br#"["en","fr","north","role","staff"]"#.to_vec());

      let encoded = encode_permission_index(&per_document, &attributes, &strings).unwrap();
      let index = PermissionIndex::new(&encoded.index, &attributes).unwrap();
      let visible = |claims: &[Claim], visibility| {
         let compiled = compile_claims(claims, &attributes, &strings);

         compute_visibility(&index, &encoded.groups, &compiled, visibility, 4).unwrap()[0]
      };
      let claim = |value: &str, lang: &str, site: &str| Claim {
         claim_type: "role".to_string(),
         value: value.to_string(),
         attributes: Some(BTreeMap::from([("lang".to_string(), lang.to_string()), ("site".to_string(), site.to_string())])),
      };

      assert_eq!(read_header(&encoded.index, Magic::PermissionIndex).unwrap().record_count, 2);
      assert_eq!(visible(&[], DefaultVisibility::Public), 0b0001);
      assert_eq!(visible(&[], DefaultVisibility::None), 0);
      assert_eq!(visible(&[claim("staff", "en", "north")], DefaultVisibility::None), 0b1110);
      assert_eq!(visible(&[claim("staff", "de", "north")], DefaultVisibility::None), 0b1000);
      assert_eq!(visible(&[claim("staff", "fr", "south")], DefaultVisibility::None), 0b1000);
   }

   #[test]
   fn rejects_audiences_the_schema_cannot_encode() {
      let attributes = vec![AttributeSpec { name: "site".to_string(), id: 0, kind: AttributeKind::Exact }];
      let strings: Vec<String> = ["a", "b", "t"].iter().map(|s| s.to_string()).collect();
      let encode = |text: &str| encode_permission_index(&[vec![audience(text)]], &attributes, &strings);

      assert!(encode(r#"{"type":"t","attributes":{"site":"a"}}"#).is_ok());
      assert!(encode(r#"{"type":"t","attributes":{"site":["a"]}}"#).is_err());
      assert!(encode(r#"{"type":"t","attributes":{"other":"a"}}"#).is_err());
      assert!(encode(r#"{"type":"missing","attributes":{}}"#).is_err());
   }
}
