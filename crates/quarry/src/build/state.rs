//! The builder's state object (`state/{ksuid}.json`) and the window rules over commit
//! records: the watermark, `recent`, `futureDated`, and `settingsThrough`
//! (docs/builder.md#the-watermark, docs/formats/manifest.md#the-state-object).

use serde::{Deserialize, Serialize};

use crate::build::settings::IndexSettings;
use crate::errors::{QuarryError, Result};
use crate::ids::ksuid::{get_ksuid_timestamp_seconds, get_maximum_ksuid};

/// The builder's bookkeeping about commit records, named by a manifest's `state` key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateObject {
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub watermark: Option<String>,
   pub recent: Vec<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub future_dated: Option<Vec<String>>,
   pub last_rebuild: String,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub rebuild_floor: Option<String>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub settings_through: Option<String>,
}

impl StateObject {
   /// Replaces at or below this commit ID are never applied; defaults to `lastRebuild`.
   pub fn get_rebuild_floor(&self) -> &str {
      self.rebuild_floor.as_deref().unwrap_or(&self.last_rebuild)
   }

   /// Whether a commit record is remembered as handled or future-dated, so it is not
   /// pending however far back the window reaches.
   pub fn is_remembered(&self, name: &str) -> bool {
      let is_in = |names: &Vec<String>| names.binary_search_by(|probe| probe.as_str().cmp(name)).is_ok();

      is_in(&self.recent) || self.future_dated.as_ref().is_some_and(is_in)
   }

   /// Whether a commit record's settings may apply: its name sorts after
   /// `settingsThrough` (docs/builder.md#settings-order).
   pub fn is_settings_ordered(&self, name: &str) -> bool {
      self.settings_through.as_deref().is_none_or(|through| name > through)
   }
}

pub fn parse_state(bytes: &[u8]) -> Result<StateObject> {
   let mut state: StateObject =
      serde_json::from_slice(bytes).map_err(|err| QuarryError::CorruptData(format!("invalid state object: {err}")))?;

   // Lookups binary-search these lists, so a hand-edited object must not break them.
   state.recent.sort();
   state.future_dated.iter_mut().for_each(|names| names.sort());
   Ok(state)
}

pub fn serialize_state(state: &StateObject) -> Vec<u8> {
   serde_json::to_vec(state).expect("a state object always serializes")
}

/// Get the timestamp of a commit record's name, in seconds, or `None` when the name is
/// not a KSUID.
pub fn get_name_seconds(name: &str) -> Option<i64> {
   get_ksuid_timestamp_seconds(name).ok()
}

/// Get the window start W(m) = ts(watermark) − lagSeconds − skewToleranceSeconds, in
/// seconds, under the manifest's own effective settings; `None` before any watermark,
/// when every commit record is in-window (docs/builder.md#the-window).
pub fn get_window_start(state: &StateObject, settings: &IndexSettings) -> Option<f64> {
   let watermark = get_name_seconds(state.watermark.as_deref()?)?;

   Some(watermark as f64 - settings.lag_seconds - settings.skew_tolerance_seconds)
}

/// Whether a commit record is in-window: ts(c) ≥ W(m).
pub fn is_in_window(name: &str, window_start: Option<f64>) -> bool {
   match (window_start, get_name_seconds(name)) {
      (None, _) => true,
      (Some(start), Some(seconds)) => seconds as f64 >= start,
      (Some(_), None) => false,
   }
}

/// Whether a commit record is future-dated: its name's timestamp is more than
/// `skewToleranceSeconds` ahead of its own storage last-modified time. Storage time, not
/// the builder's clock, so every builder reaches the same answer.
pub fn is_future_dated(name: &str, last_modified_millis: i64, settings: &IndexSettings) -> bool {
   let limit = (last_modified_millis as f64 / 1000.0) + settings.skew_tolerance_seconds;

   get_name_seconds(name).is_some_and(|seconds| seconds as f64 > limit)
}

/// The listing start for pending commit records: after the greatest KSUID of the second
/// before the window start, or from the beginning before any watermark.
pub fn get_listing_start_after(window_start: Option<f64>) -> Option<String> {
   window_start.map(|start| get_maximum_ksuid(start.floor() as i64 - 1).into_string())
}

/// What one epoch did with commit records, from which its new state object follows.
#[derive(Debug, Clone, Default)]
pub struct HandledCommits {
   /// Commit records applied, rejected for any reason but future dating, or found stale.
   pub handled: Vec<String>,

   /// Commit records rejected as future-dated.
   pub future_dated: Vec<String>,

   /// The greatest commit record whose settings this epoch applied, if any.
   pub settings_through: Option<String>,
}

/// Get the state object of an epoch that applies transactions on top of `parent`: the
/// watermark is the greatest of the parent's and every handled record; `recent` and
/// `futureDated` keep exactly the names in-window for the new manifest, under its own
/// effective settings (docs/builder.md#the-rules).
pub fn advance_state(parent: &StateObject, commits: &HandledCommits, settings: &IndexSettings) -> StateObject {
   let watermark = commits.handled.iter().chain(parent.watermark.iter()).max().cloned();
   let settings_through = parent.settings_through.iter().chain(commits.settings_through.iter()).max().cloned();
   let mut next = StateObject { watermark, settings_through, ..parent.clone() };
   let start = get_window_start(&next, settings);
   let keep = |names: Vec<&String>| -> Vec<String> {
      let mut kept: Vec<String> = names.into_iter().filter(|name| is_in_window(name, start)).cloned().collect();

      kept.sort();
      kept.dedup();
      kept
   };

   next.recent = keep(parent.recent.iter().chain(&commits.handled).collect());
   next.future_dated = Some(keep(parent.future_dated.iter().flatten().chain(&commits.future_dated).collect()));
   next
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::build::settings::DEFAULT_SETTINGS;
   use crate::ids::ksuid::{generate_ksuid_at, RandomSource};

   struct Zeros;

   impl RandomSource for Zeros {
      fn fill(&self, buf: &mut [u8]) {
         buf.fill(0);
      }
   }

   fn name_at(seconds: i64) -> String {
      generate_ksuid_at(seconds * 1000, &Zeros).unwrap().into_string()
   }

   #[test]
   fn the_window_reaches_lag_plus_skew_behind_the_watermark() {
      let state = StateObject { watermark: Some(name_at(1_800_000_000)), ..StateObject::default() };
      let start = get_window_start(&state, &DEFAULT_SETTINGS);

      assert_eq!(start, Some(1_800_000_000.0 - 360.0));
      assert!(is_in_window(&name_at(1_800_000_000 - 360), start));
      assert!(!is_in_window(&name_at(1_800_000_000 - 361), start));
      assert!(is_in_window(&name_at(1_500_000_000), None));
      assert_eq!(get_listing_start_after(start), Some(get_maximum_ksuid(1_800_000_000 - 361).into_string()));
   }

   #[test]
   fn future_dating_uses_storage_time() {
      let name = name_at(1_793_460_100);

      assert!(!is_future_dated(&name, 1_793_460_040_000, &DEFAULT_SETTINGS));
      assert!(is_future_dated(&name, 1_793_460_039_000, &DEFAULT_SETTINGS));
   }

   #[test]
   fn advancing_keeps_only_in_window_names() {
      let old = name_at(1_793_460_000);
      let new = name_at(1_793_461_000);
      let fast = name_at(1_793_462_000);
      let parent = StateObject { watermark: Some(old.clone()), recent: vec![old.clone()], ..StateObject::default() };
      let commits = HandledCommits { handled: vec![new.clone()], future_dated: vec![fast.clone()], settings_through: Some(new.clone()) };
      let next = advance_state(&parent, &commits, &DEFAULT_SETTINGS);

      assert_eq!(next.watermark.as_deref(), Some(new.as_str()));
      assert_eq!(next.recent, vec![new.clone()]);
      assert_eq!(next.future_dated, Some(vec![fast.clone()]));
      assert_eq!(next.settings_through.as_deref(), Some(new.as_str()));
      assert!(next.is_remembered(&fast));
      assert!(!next.is_remembered(&old));
      assert!(!next.is_settings_ordered(&new));
   }

   #[test]
   fn round_trips_and_defaults_the_rebuild_floor() {
      let state = StateObject { recent: vec![], last_rebuild: "a".to_string(), ..StateObject::default() };
      let parsed = parse_state(&serialize_state(&state)).unwrap();

      assert_eq!(parsed, state);
      assert_eq!(parsed.get_rebuild_floor(), "a");
      assert_eq!(String::from_utf8(serialize_state(&state)).unwrap(), r#"{"recent":[],"lastRebuild":"a"}"#);
   }
}
