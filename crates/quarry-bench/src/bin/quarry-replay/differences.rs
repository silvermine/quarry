//! What differs between two responses to one request, by kind, and by how much.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::str::FromStr;

use serde_json::{Map, Value};

/// The parts of a hit that a kind of its own compares. The kinds of order compare `id`, and
/// `rank` is compared at each place where both responses have the same hit.
const HIT_FIELDS: [&str; 15] = [
   "rank",
   "id",
   "score",
   "lexical",
   "vector",
   "wordLists",
   "meaning",
   "chunkCount",
   "matchedChunks",
   "chunks",
   "stored",
   "highlights",
   "matchDetails",
   "collapsed",
   "matchedEntries",
];

const CHUNK_FIELDS: [&str; 7] = ["key", "score", "words", "meaning", "wholePhrase", "highlights", "matchInfo"];
const RESPONSE_FIELDS: [&str; 7] = ["hits", "candidates", "belowFloor", "facets", "rewrites", "matchDetails", "highlightWords"];

/// A kind of difference. The size of each says how large a difference of that kind is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
   /// One of the two responses is an error, or both are, even the same error: no answer was
   /// compared. The size is always 1.
   Status,

   /// The first hit is another document. The size of each kind of order (the first 1, 3, or
   /// 10 places, or the whole page) is the share of its places that hold a document that was
   /// not there before; 0 is a new order of the same documents.
   Top1,
   Top3,
   Top10,
   Page,

   /// The final scores of the hits that both have: the largest relative difference.
   Score,

   /// The scores and ranks of those hits in the retrieval lists: the largest relative
   /// difference.
   Lists,

   /// `candidates`, `belowFloor`, and `rewrites`: the relative difference of the count.
   Totals,

   /// The facets: the share of their entries that differ.
   Facets,

   /// `collapsed`: the largest relative difference of a group's count.
   Groups,

   /// The chunks that a hit shows: the share of the hits that both have.
   Chunks,

   /// The scores and counts of the chunks that both show: the largest relative difference.
   /// A change of `wholePhrase` has a size of 1.
   ChunkScores,

   /// The highlighted positions and spans: the largest share, in one field of one hit or
   /// chunk, of those that only one of the two has. Also `highlightWords`: the largest
   /// relative difference of a value.
   Highlights,

   /// The match details of the hits and chunks that both have, and of the response: the
   /// share of the hits.
   MatchDetails,

   /// The stored fields and matched entries: the share of the hits.
   Stored,

   /// Anything else.
   Other,
}

impl Kind {
   pub const ALL: [Kind; 16] = [
      Kind::Status,
      Kind::Top1,
      Kind::Top3,
      Kind::Top10,
      Kind::Page,
      Kind::Score,
      Kind::Lists,
      Kind::Totals,
      Kind::Facets,
      Kind::Groups,
      Kind::Chunks,
      Kind::ChunkScores,
      Kind::Highlights,
      Kind::MatchDetails,
      Kind::Stored,
      Kind::Other,
   ];

   pub fn name(self) -> &'static str {
      match self {
         Kind::Status => "status",
         Kind::Top1 => "top1",
         Kind::Top3 => "top3",
         Kind::Top10 => "top10",
         Kind::Page => "page",
         Kind::Score => "score",
         Kind::Lists => "lists",
         Kind::Totals => "totals",
         Kind::Facets => "facets",
         Kind::Groups => "groups",
         Kind::Chunks => "chunks",
         Kind::ChunkScores => "chunkScores",
         Kind::Highlights => "highlights",
         Kind::MatchDetails => "matchDetails",
         Kind::Stored => "stored",
         Kind::Other => "other",
      }
   }
}

impl fmt::Display for Kind {
   fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.pad(self.name())
   }
}

impl FromStr for Kind {
   type Err = String;

   fn from_str(name: &str) -> Result<Kind, String> {
      Kind::ALL.into_iter().find(|kind| kind.name() == name).ok_or_else(|| format!("unknown kind of difference: {name}"))
   }
}

/// One difference: its size, how many hits have it, and the worst case in words.
#[derive(Debug, Clone, PartialEq)]
pub struct Difference {
   pub size: f64,
   pub hits: usize,
   pub detail: String,
}

/// The differences of one pair of responses, by kind.
#[derive(Debug, Default)]
pub struct Differences {
   pub found: HashMap<Kind, Difference>,

   /// How many hits both responses have.
   pub shared_hits: usize,
}

impl Differences {
   /// Add a difference: the largest size keeps its words, and the hits add up.
   fn add(&mut self, kind: Kind, size: f64, hits: usize, detail: impl FnOnce() -> String) {
      let Some(found) = self.found.get_mut(&kind) else {
         self.found.insert(kind, Difference { size, hits, detail: detail() });
         return;
      };

      found.hits += hits;

      if size > found.size {
         found.size = size;
         found.detail = detail();
      }
   }

   /// Turn the count of hits with a difference into its size, as a share of the shared hits.
   fn size_by_hits(&mut self, kind: Kind) {
      let shared = self.shared_hits.max(1) as f64;

      if let Some(found) = self.found.get_mut(&kind) {
         found.size = found.hits as f64 / shared;
      }
   }
}

fn list<'a>(value: &'a Value, name: &str) -> &'a [Value] {
   value[name].as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn get_text<'a>(value: &'a Value, name: &str) -> &'a str {
   value[name].as_str().unwrap_or_default()
}

/// How far apart two numbers are, as a share of the larger one.
fn get_relative(before: f64, after: f64) -> f64 {
   if before == after {
      return 0.0;
   }

   (before - after).abs() / before.abs().max(after.abs())
}

/// The largest relative difference between the numbers at the same places of two values,
/// or 1 when they do not have the same shape, or differ in something that is no number.
fn get_largest_relative(before: &Value, after: &Value) -> f64 {
   match (before, after) {
      (Value::Number(before), Value::Number(after)) => {
         get_relative(before.as_f64().unwrap_or(f64::NAN), after.as_f64().unwrap_or(f64::NAN))
      }
      (Value::Array(before), Value::Array(after)) if before.len() == after.len() => {
         before.iter().zip(after).map(|(before, after)| get_largest_relative(before, after)).fold(0.0, f64::max)
      }
      (Value::Object(before), Value::Object(after)) if before.len() == after.len() => {
         let compare = |(name, before): (&String, &Value)| after.get(name).map_or(1.0, |after| get_largest_relative(before, after));

         before.iter().map(compare).fold(0.0, f64::max)
      }
      _ if before == after => 0.0,
      _ => 1.0,
   }
}

/// A copy of an object without some of its fields.
fn leave_out(value: &Value, names: &[&str]) -> Map<String, Value> {
   let fields = value.as_object().into_iter().flatten();

   fields.filter(|(name, _)| !names.contains(&name.as_str())).map(|(name, value)| (name.clone(), value.clone())).collect()
}

fn compare_order(before: &[Value], after: &[Value], differences: &mut Differences) {
   let ids = |hits: &[Value]| -> Vec<String> { hits.iter().map(|hit| get_text(hit, "id").to_string()).collect() };
   let (before, after) = (ids(before), ids(after));

   for (kind, places) in [(Kind::Top1, 1), (Kind::Top3, 3), (Kind::Top10, 10), (Kind::Page, usize::MAX)] {
      let before = &before[..places.min(before.len())];
      let after = &after[..places.min(after.len())];

      if before == after {
         continue;
      }

      let new = after.iter().filter(|id| !before.contains(id)).count();
      let lost = before.iter().filter(|id| !after.contains(id)).count();
      let moved = before.iter().zip(after).filter(|(before, after)| before != after).count();
      let first = before.iter().zip(after).take_while(|(before, after)| before == after).count();
      let size = new.max(lost) as f64 / before.len().max(after.len()) as f64;

      differences.add(kind, size, moved.max(new).max(lost), || {
         let name = |ids: &[String]| ids.get(first).cloned().unwrap_or_else(|| "nothing".to_string());

         format!("{new} new, {lost} lost, first at place {}: {} was {}", first + 1, name(after), name(before))
      });
   }
}

/// What highlights mark, one entry for each position, by field variant.
fn list_marks(highlights: &Value) -> HashMap<String, BTreeSet<String>> {
   let mut marks: HashMap<String, BTreeSet<String>> = HashMap::new();

   for highlight in highlights.as_array().into_iter().flatten() {
      let held = marks.entry(format!("{}.{}", get_text(highlight, "field"), get_text(highlight, "variant"))).or_default();

      for (at, position) in list(highlight, "positions").iter().enumerate() {
         held.insert(format!("{position} {} {} {}", highlight["words"][at], highlight["forms"][at], highlight["spans"][at]));
      }
   }

   marks
}

fn compare_highlights(place: &str, before: &Value, after: &Value, differences: &mut Differences) -> bool {
   if before == after {
      return false;
   }

   let (before, after) = (list_marks(before), list_marks(after));
   let empty = BTreeSet::new();
   let fields: BTreeSet<&String> = before.keys().chain(after.keys()).collect();

   for field in fields {
      let (before, after) = (before.get(field).unwrap_or(&empty), after.get(field).unwrap_or(&empty));
      let either = before.union(after).count();
      let only_one = before.symmetric_difference(after).count();

      if only_one > 0 {
         differences.add(Kind::Highlights, only_one as f64 / either as f64, 0, || {
            format!("{place}, {field}: {} marks were {}, {only_one} not in both", after.len(), before.len())
         });
      }
   }

   // Marks that are equal in another order or shape still count, with a size of 0.
   differences.add(Kind::Highlights, 0.0, 0, || format!("{place}: the same marks in another form"));
   true
}

/// Compare the chunks of a hit that both responses have. Returns whether the highlights of a
/// chunk that both show differ, and the first such chunk whose match info differs, in words.
fn compare_chunks(place: &str, before: &Value, after: &Value, differences: &mut Differences) -> (bool, Option<String>) {
   let keys = |hit: &Value| -> Vec<String> { list(hit, "chunks").iter().map(|chunk| get_text(chunk, "key").to_string()).collect() };
   let (before_keys, after_keys) = (keys(before), keys(after));
   let mut has_other_marks = false;
   let mut other_info: Option<String> = None;
   let mut score_size: Option<(f64, String)> = None;
   let mut note = |size: f64, detail: String| {
      if size > 0.0 && score_size.as_ref().is_none_or(|(largest, _)| size > *largest) {
         score_size = Some((size, detail));
      }
   };

   if before_keys != after_keys {
      differences.add(Kind::Chunks, 0.0, 1, || format!("{place}: {after_keys:?} was {before_keys:?}"));
   }

   for name in ["chunkCount", "matchedChunks"] {
      note(get_largest_relative(&before[name], &after[name]), format!("{place}, {name}: {} was {}", after[name], before[name]));
   }

   for chunk in list(before, "chunks") {
      let key = get_text(chunk, "key");
      let Some(other) = list(after, "chunks").iter().find(|other| get_text(other, "key") == key) else {
         continue;
      };

      for name in ["score", "words", "meaning", "wholePhrase"] {
         note(
            get_largest_relative(&chunk[name], &other[name]),
            format!("{place}, chunk {key}, {name}: {} was {}", other[name], chunk[name]),
         );
      }

      has_other_marks |= compare_highlights(&format!("{place}, chunk {key}"), &chunk["highlights"], &other["highlights"], differences);

      if other_info.is_none() && chunk["matchInfo"] != other["matchInfo"] {
         other_info = Some(format!("{place}, chunk {key}: {} was {}", shorten(&other["matchInfo"]), shorten(&chunk["matchInfo"])));
      }

      if leave_out(chunk, &CHUNK_FIELDS) != leave_out(other, &CHUNK_FIELDS) {
         differences.add(Kind::Other, 1.0, 1, || format!("{place}, chunk {key}: another field"));
      }
   }

   if let Some((size, detail)) = score_size {
      differences.add(Kind::ChunkScores, size, 1, || detail);
   }

   (has_other_marks, other_info)
}

fn compare_hit(before: &Value, after: &Value, differences: &mut Differences) {
   let id = get_text(before, "id");
   let place = format!("hit {} ({id})", before["rank"]);

   if before["score"] != after["score"] {
      differences.add(Kind::Score, get_largest_relative(&before["score"], &after["score"]), 1, || {
         format!("{place}: {} was {}", after["score"], before["score"])
      });
   }

   let lists = ["lexical", "vector", "wordLists", "meaning"];
   let has_other_list = lists.iter().any(|name| before[name] != after[name]);

   for name in lists.iter().filter(|name| before[**name] != after[**name]) {
      let size = get_largest_relative(&before[*name], &after[*name]);

      differences.add(Kind::Lists, size, 0, || format!("{place}, {name}: {} was {}", after[*name], before[*name]));
   }
   if has_other_list {
      differences.add(Kind::Lists, 0.0, 1, String::new);
   }

   if before["collapsed"] != after["collapsed"] {
      differences.add(Kind::Groups, get_largest_relative(&before["collapsed"], &after["collapsed"]), 1, || {
         format!("{place}: {} was {}", after["collapsed"], before["collapsed"])
      });
   }

   let has_other_marks = compare_highlights(&place, &before["highlights"], &after["highlights"], differences);
   let (has_other_chunk_marks, other_info) = compare_chunks(&place, before, after, differences);

   if has_other_marks || has_other_chunk_marks {
      differences.add(Kind::Highlights, 0.0, 1, String::new);
   }

   if before["matchDetails"] != after["matchDetails"] {
      differences.add(Kind::MatchDetails, 0.0, 1, || {
         format!("{place}: {} was {}", shorten(&after["matchDetails"]), shorten(&before["matchDetails"]))
      });
   } else if let Some(detail) = other_info {
      differences.add(Kind::MatchDetails, 0.0, 1, || detail);
   }

   if before["stored"] != after["stored"] || before["matchedEntries"] != after["matchedEntries"] {
      differences.add(Kind::Stored, 0.0, 1, || place.clone());
   }

   if leave_out(before, &HIT_FIELDS) != leave_out(after, &HIT_FIELDS) {
      differences.add(Kind::Other, 1.0, 1, || format!("{place}: another field"));
   }
}

fn shorten(value: &Value) -> String {
   const LONGEST: usize = 200;

   let text = value.to_string();

   match text.char_indices().nth(LONGEST) {
      Some((end, _)) => format!("{}…", &text[..end]),
      None => text,
   }
}

fn compare_facets(before: &Value, after: &Value, differences: &mut Differences) {
   if before == after {
      return;
   }

   let entries = |facets: &Value| -> BTreeSet<String> {
      let list_entries = |facet: &Value| -> Vec<String> {
         let field = get_text(facet, "field").to_string();
         let counts = list(facet, "values").iter().chain(list(facet, "ranges")).map(Value::to_string);
         let ends = ["min", "max", "missing"].map(|name| format!("{name} {}", facet[name]));

         counts.chain(ends).map(|entry| format!("{field}: {entry}")).collect()
      };

      facets.as_array().into_iter().flatten().flat_map(list_entries).collect()
   };
   let (before, after) = (entries(before), entries(after));
   let either = before.union(&after).count().max(1);
   let only_one: Vec<&String> = before.symmetric_difference(&after).collect();

   differences.add(Kind::Facets, only_one.len() as f64 / either as f64, 0, || {
      only_one.first().map_or("the same entries in another order".to_string(), |entry| format!("only in one: {entry}"))
   });
}

/// Compare the ranks at each place where both responses have the same hit. A new order shows
/// in the kinds of order instead.
fn compare_ranks(before: &[Value], after: &[Value], differences: &mut Differences) {
   let same_hit = |(before, after): &(&Value, &Value)| get_text(before, "id") == get_text(after, "id");

   for (before, after) in before.iter().zip(after).filter(same_hit).filter(|(before, after)| before["rank"] != after["rank"]) {
      differences.add(Kind::Other, 1.0, 1, || format!("hit {}: rank {} was {}", get_text(before, "id"), after["rank"], before["rank"]));
   }
}

/// Compare two responses to one request.
pub fn compare_responses(before: (u16, &Value), after: (u16, &Value)) -> Differences {
   let mut differences = Differences::default();
   let ((before_status, before), (after_status, after)) = (before, after);

   if before_status != 200 || after_status != 200 {
      differences.add(Kind::Status, 1.0, 0, || format!("{after_status} {} was {before_status} {}", shorten(after), shorten(before)));
      return differences;
   }

   let (before_hits, after_hits) = (list(before, "hits"), list(after, "hits"));
   let by_id: HashMap<&str, &Value> = after_hits.iter().map(|hit| (get_text(hit, "id"), hit)).collect();

   compare_order(before_hits, after_hits, &mut differences);
   compare_ranks(before_hits, after_hits, &mut differences);

   for hit in before_hits {
      if let Some(other) = by_id.get(get_text(hit, "id")) {
         differences.shared_hits += 1;
         compare_hit(hit, other, &mut differences);
      }
   }

   for kind in [Kind::Chunks, Kind::MatchDetails, Kind::Stored] {
      differences.size_by_hits(kind);
   }

   for name in ["candidates", "belowFloor", "rewrites"].into_iter().filter(|name| before[name] != after[name]) {
      let size = get_largest_relative(&before[name], &after[name]);

      differences.add(Kind::Totals, size, 0, || format!("{name}: {} was {}", shorten(&after[name]), shorten(&before[name])));
   }

   compare_facets(&before["facets"], &after["facets"], &mut differences);

   let parts = [("matchDetails", Kind::MatchDetails), ("highlightWords", Kind::Highlights)];

   for (name, kind) in parts.into_iter().filter(|(name, _)| before[name] != after[name]) {
      differences.add(kind, get_largest_relative(&before[name], &after[name]), 0, || {
         format!("the response's {name}: {} was {}", shorten(&after[name]), shorten(&before[name]))
      });
   }

   if leave_out(before, &RESPONSE_FIELDS) != leave_out(after, &RESPONSE_FIELDS) {
      differences.add(Kind::Other, 1.0, 0, || "another field of the response".to_string());
   }

   // Nothing that two texts differ in is left out, such as the order of the fields.
   let (before_text, after_text) = (before.to_string(), after.to_string());

   if differences.found.is_empty() && before_text != after_text {
      differences.add(Kind::Other, 0.0, 0, || "the same values in another order or form".to_string());
   }

   differences
}

#[cfg(test)]
mod tests {
   use super::*;

   use serde_json::json;

   fn hit(rank: usize, id: &str) -> Value {
      json!({
         "rank": rank,
         "id": id,
         "score": 0.5,
         "lexical": { "rank": rank, "score": 4.0 },
         "chunkCount": 3,
         "matchedChunks": 2,
         "chunks": [ {
            "key": "c1",
            "score": 0.5,
            "words": 0.25,
            "meaning": 0.75,
            "wholePhrase": false,
            "highlights": [ { "field": "body", "variant": "exact", "positions": [ 3, 9 ], "words": [ 0, 1 ], "spans": [ [ 4, 9 ], [ 20, 26 ] ] } ],
         } ],
         "stored": { "title": "A harbor" },
         "matchDetails": { "fields": [ { "field": "title", "coverage": 0.5 } ] },
      })
   }

   fn response() -> Value {
      let ids = ["a", "b", "c", "d", "e"];
      let hits: Vec<Value> = ids.iter().enumerate().map(|(index, id)| hit(index + 1, id)).collect();

      json!({
         "index": "articles",
         "epoch": 4,
         "hits": hits,
         "candidates": 200,
         "facets": [ { "field": "type", "values": [ { "value": "book", "count": 4 } ], "missing": 0 } ],
      })
   }

   /// The kinds and sizes that a change of the response gives.
   fn find(change: impl FnOnce(&mut Value)) -> Vec<(Kind, f64)> {
      let before = response();
      let mut after = before.clone();

      change(&mut after);

      let differences = compare_responses((200, &before), (200, &after));
      let mut found: Vec<(Kind, f64)> = differences.found.iter().map(|(kind, difference)| (*kind, difference.size)).collect();

      found.sort_by_key(|(kind, _)| *kind);
      found
   }

   #[test]
   fn equal_responses_have_no_difference() {
      assert_eq!(find(|_| {}), []);
   }

   #[test]
   fn a_new_order_and_new_documents_differ_from_the_place_where_they_are() {
      let swapped = find(|after| after["hits"].as_array_mut().unwrap().swap(1, 2));

      assert_eq!(swapped, [(Kind::Top3, 0.0), (Kind::Top10, 0.0), (Kind::Page, 0.0)]);

      let replaced = find(|after| after["hits"][0]["id"] = json!("z"));

      assert_eq!(replaced, [(Kind::Top1, 1.0), (Kind::Top3, 1.0 / 3.0), (Kind::Top10, 0.2), (Kind::Page, 0.2)]);
   }

   #[test]
   fn each_part_of_a_hit_has_a_kind() {
      assert_eq!(find(|after| after["hits"][3]["score"] = json!(0.375)), [(Kind::Score, 0.25)]);
      assert_eq!(find(|after| after["hits"][3]["lexical"]["score"] = json!(3.0)), [(Kind::Lists, 0.25)]);
      assert_eq!(find(|after| after["hits"][3]["collapsed"] = json!(3)), [(Kind::Groups, 1.0)]);
      assert_eq!(find(|after| after["hits"][3]["chunks"][0]["key"] = json!("c2")), [(Kind::Chunks, 0.2)]);
      assert_eq!(find(|after| after["hits"][3]["chunks"][0]["words"] = json!(0.5)), [(Kind::ChunkScores, 0.5)]);
      assert_eq!(find(|after| after["hits"][3]["chunks"][0]["wholePhrase"] = json!(true)), [(Kind::ChunkScores, 1.0)]);
      assert_eq!(find(|after| after["hits"][3]["matchDetails"] = json!(null)), [(Kind::MatchDetails, 0.2)]);
      assert_eq!(find(|after| after["hits"][3]["stored"]["title"] = json!("A ferry")), [(Kind::Stored, 0.2)]);
      assert_eq!(find(|after| after["hits"][3]["added"] = json!(1)), [(Kind::Other, 1.0)]);
      assert_eq!(find(|after| after["hits"][3]["chunks"][0]["anchor"] = json!("p4")), [(Kind::Other, 1.0)]);
      assert_eq!(find(|after| after["hits"][3]["rank"] = json!(9)), [(Kind::Other, 1.0)]);
   }

   #[test]
   fn a_difference_of_match_info_names_its_chunk() {
      let before = response();
      let mut after = before.clone();

      after["hits"][3]["chunks"][0]["matchInfo"] = json!([ { "field": "body" } ]);

      let differences = compare_responses((200, &before), (200, &after));

      assert_eq!(differences.found[&Kind::MatchDetails].detail, r#"hit 4 (d), chunk c1: [{"field":"body"}] was null"#);
   }

   #[test]
   fn a_highlight_differs_by_the_marks_that_only_one_has() {
      let moved = find(|after| after["hits"][0]["chunks"][0]["highlights"][0]["spans"][1] = json!([20, 27]));

      assert_eq!(moved, [(Kind::Highlights, 2.0 / 3.0)]);

      let gone = find(|after| after["hits"][0]["chunks"][0]["highlights"] = json!([]));

      assert_eq!(gone, [(Kind::Highlights, 1.0)]);
   }

   #[test]
   fn each_part_of_a_response_has_a_kind() {
      assert_eq!(find(|after| after["candidates"] = json!(150)), [(Kind::Totals, 0.25)]);
      assert_eq!(find(|after| after["facets"][0]["values"][0]["count"] = json!(5)), [(Kind::Facets, 0.4)]);
      assert_eq!(find(|after| after["highlightWords"] = json!({})), [(Kind::Highlights, 1.0)]);
      assert_eq!(find(|after| after["epoch"] = json!(5)), [(Kind::Other, 1.0)]);
   }

   #[test]
   fn the_order_of_fields_is_a_difference_of_size_0() {
      let reordered = find(|after| {
         let epoch = after.as_object_mut().unwrap().shift_remove("epoch").unwrap();

         after["epoch"] = epoch;
      });

      assert_eq!(reordered, [(Kind::Other, 0.0)]);
   }

   #[test]
   fn an_error_on_either_side_is_a_difference_even_when_both_are_the_same() {
      let error = json!({ "error": { "kind": "deadline" } });
      let other = json!({ "error": { "kind": "invalid" } });
      let compare = |before: (u16, &Value), after: (u16, &Value)| compare_responses(before, after).found.contains_key(&Kind::Status);

      assert!(compare((200, &response()), (504, &error)));
      assert!(compare((400, &other), (400, &error)));
      assert!(compare((504, &error), (504, &error)));
   }
}
