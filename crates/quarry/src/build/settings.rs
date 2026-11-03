//! Index settings (docs/builder.md#settings): the defaults, the allowed ranges, and
//! validation of a settings change as a whole.

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::errors::{QuarryError, Result};

const SECONDS_PER_DAY: f64 = 86400.0;
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// Every index setting (docs/builder.md#settings).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IndexSettings {
   pub refresh_seconds: f64,
   pub lag_seconds: f64,
   pub skew_tolerance_seconds: f64,
   pub rollback_seconds: f64,
   pub max_delta_seconds: f64,
   pub max_merge_seconds: f64,
   pub orphan_seconds: f64,
   pub max_transaction_seconds: f64,
   pub change_retention_days: f64,
   pub max_ops_per_epoch: f64,
   pub max_bytes_per_epoch: f64,
   pub merge_delta_count: f64,
   pub merge_delta_bytes_ratio: f64,
   pub merge_tombstone_ratio: f64,
   pub merge_failure_limit: f64,
}

pub const DEFAULT_SETTINGS: IndexSettings = IndexSettings {
   refresh_seconds: 60.0,
   lag_seconds: 300.0,
   skew_tolerance_seconds: 60.0,
   rollback_seconds: 3600.0,
   max_delta_seconds: 600.0,
   max_merge_seconds: 3600.0,
   orphan_seconds: 7200.0,
   max_transaction_seconds: 86400.0,
   change_retention_days: 7.0,
   max_ops_per_epoch: 50000.0,
   max_bytes_per_epoch: 268435456.0,
   merge_delta_count: 8.0,
   merge_delta_bytes_ratio: 0.25,
   merge_tombstone_ratio: 0.2,
   merge_failure_limit: 3.0,
};

/// One setting's stored name, allowed range, and whether it takes fractions.
struct SettingSpec {
   name: &'static str,
   min: f64,
   max: f64,
   is_ratio: bool,
}

const fn spec(name: &'static str, min: f64, max: f64, is_ratio: bool) -> SettingSpec {
   SettingSpec { name, min, max, is_ratio }
}

/// Every setting in the order a manifest stores them.
const SPECS: [SettingSpec; 15] = [
   spec("refreshSeconds", 1.0, 900.0, false),
   spec("lagSeconds", 120.0, 3600.0, false),
   spec("skewToleranceSeconds", 0.0, 300.0, false),
   spec("rollbackSeconds", 0.0, 604800.0, false),
   spec("maxDeltaSeconds", 60.0, 840.0, false),
   spec("maxMergeSeconds", 60.0, 21600.0, false),
   spec("orphanSeconds", 0.0, MAX_SAFE_INTEGER, false),
   spec("maxTransactionSeconds", 600.0, 604800.0, false),
   spec("changeRetentionDays", 1.0, MAX_SAFE_INTEGER, false),
   spec("maxOpsPerEpoch", 1000.0, 1000000.0, false),
   spec("maxBytesPerEpoch", 16777216.0, 4294967296.0, false),
   spec("mergeDeltaCount", 2.0, 64.0, false),
   spec("mergeDeltaBytesRatio", 0.05, 2.0, true),
   spec("mergeTombstoneRatio", 0.05, 0.9, true),
   spec("mergeFailureLimit", 1.0, 10.0, false),
];

impl IndexSettings {
   /// The setting with a stored (camelCase) name, or `None` for an unknown name.
   pub fn get(&self, name: &str) -> Option<f64> {
      let mut copy = *self;

      copy.slot(name).map(|slot| *slot)
   }

   fn slot(&mut self, name: &str) -> Option<&mut f64> {
      let slot = match name {
         "refreshSeconds" => &mut self.refresh_seconds,
         "lagSeconds" => &mut self.lag_seconds,
         "skewToleranceSeconds" => &mut self.skew_tolerance_seconds,
         "rollbackSeconds" => &mut self.rollback_seconds,
         "maxDeltaSeconds" => &mut self.max_delta_seconds,
         "maxMergeSeconds" => &mut self.max_merge_seconds,
         "orphanSeconds" => &mut self.orphan_seconds,
         "maxTransactionSeconds" => &mut self.max_transaction_seconds,
         "changeRetentionDays" => &mut self.change_retention_days,
         "maxOpsPerEpoch" => &mut self.max_ops_per_epoch,
         "maxBytesPerEpoch" => &mut self.max_bytes_per_epoch,
         "mergeDeltaCount" => &mut self.merge_delta_count,
         "mergeDeltaBytesRatio" => &mut self.merge_delta_bytes_ratio,
         "mergeTombstoneRatio" => &mut self.merge_tombstone_ratio,
         "mergeFailureLimit" => &mut self.merge_failure_limit,
         _ => return None,
      };

      Some(slot)
   }
}

fn list_constraint_failures(settings: &IndexSettings) -> Vec<&'static str> {
   let mut failures = Vec::new();
   let build_limit = settings.max_delta_seconds.max(settings.max_merge_seconds);
   let retained = settings.rollback_seconds.max(settings.max_transaction_seconds) + settings.lag_seconds;

   if settings.lag_seconds < settings.skew_tolerance_seconds + 60.0 {
      failures.push("lagSeconds must be at least skewToleranceSeconds + 60");
   }

   if settings.rollback_seconds < settings.refresh_seconds + 960.0 {
      failures.push("rollbackSeconds must be at least refreshSeconds + 960");
   }

   if settings.orphan_seconds < 2.0 * build_limit {
      failures.push("orphanSeconds must be at least twice the larger build limit");
   }

   if settings.change_retention_days * SECONDS_PER_DAY < retained {
      failures.push("changeRetentionDays must cover the larger of rollbackSeconds and maxTransactionSeconds, plus lagSeconds");
   }

   failures
}

/// Applies a settings change to the current effective settings, validating the whole
/// result (docs/builder.md#settings-change-validation). `allow_lag_shrink` is true only
/// for a replace, which may shorten the window.
pub fn apply_settings_change(current: &IndexSettings, change: &Map<String, Value>, allow_lag_shrink: bool) -> Result<IndexSettings> {
   let mut next = *current;

   for (name, value) in change {
      let Some(spec) = SPECS.iter().find(|spec| spec.name == name) else {
         return Err(QuarryError::InvalidRequest(format!("unknown setting: {name}")));
      };

      let number = value.as_f64().filter(|number| number.is_finite());
      let is_valid = number.is_some_and(|number| (spec.is_ratio || number.fract() == 0.0) && number >= spec.min && number <= spec.max);

      match (number, is_valid) {
         (Some(number), true) => *next.slot(name).expect("every spec names a setting") = number,
         _ => return Err(QuarryError::InvalidRequest(format!("setting {name} is out of range"))),
      }
   }

   if !allow_lag_shrink && next.lag_seconds < current.lag_seconds {
      return Err(QuarryError::InvalidRequest("lagSeconds may only grow through a transaction; shrinking it takes a replace".to_string()));
   }

   let failures = list_constraint_failures(&next);

   if !failures.is_empty() {
      return Err(QuarryError::InvalidRequest(failures.join("; ")));
   }

   Ok(next)
}

/// Get the effective settings from a manifest's `settings`, which holds only the values
/// that differ from the defaults. Unknown names are ignored.
pub fn get_effective_settings(stored: Option<&IndexMap<String, f64>>) -> IndexSettings {
   let mut settings = DEFAULT_SETTINGS;

   for (name, value) in stored.into_iter().flatten() {
      if let Some(slot) = settings.slot(name) {
         *slot = *value;
      }
   }

   settings
}

/// The settings a manifest stores: only those that differ from the defaults, in table
/// order, or `None` when every setting has its default.
pub fn get_stored_settings(settings: &IndexSettings) -> Option<IndexMap<String, f64>> {
   let stored: IndexMap<String, f64> = SPECS
      .iter()
      .filter_map(|spec| {
         let value = settings.get(spec.name).expect("every spec names a setting");

         (value != DEFAULT_SETTINGS.get(spec.name).expect("every spec names a setting")).then(|| (spec.name.to_string(), value))
      })
      .collect();

   (!stored.is_empty()).then_some(stored)
}

#[cfg(test)]
mod tests {
   use super::*;
   use serde_json::json;

   fn change(value: Value) -> Map<String, Value> {
      value.as_object().unwrap().clone()
   }

   #[test]
   fn overrides_only_stored_values() {
      let mut stored = IndexMap::new();

      stored.insert("refreshSeconds".to_string(), 2.0);

      assert_eq!(get_effective_settings(None), DEFAULT_SETTINGS);
      assert_eq!(get_effective_settings(Some(&stored)).refresh_seconds, 2.0);
      assert_eq!(get_effective_settings(Some(&stored)).lag_seconds, 300.0);
      assert_eq!(get_stored_settings(&get_effective_settings(Some(&stored))), Some(stored));
      assert_eq!(get_stored_settings(&DEFAULT_SETTINGS), None);
   }

   #[test]
   fn validates_changes_as_a_whole() {
      let applied =
         apply_settings_change(&DEFAULT_SETTINGS, &change(json!({ "lagSeconds": 600, "mergeTombstoneRatio": 0.3 })), false).unwrap();

      assert_eq!((applied.lag_seconds, applied.merge_tombstone_ratio), (600.0, 0.3));

      let reject = |value: Value, allow: bool| apply_settings_change(&DEFAULT_SETTINGS, &change(value), allow).unwrap_err().to_string();

      assert!(reject(json!({ "nope": 1 }), false).contains("unknown setting: nope"));
      assert!(reject(json!({ "refreshSeconds": 1.5 }), false).contains("out of range"));
      assert!(reject(json!({ "refreshSeconds": "60" }), false).contains("out of range"));
      assert!(reject(json!({ "maxTransactionSeconds": 599 }), false).contains("out of range"));
      assert!(reject(json!({ "lagSeconds": 200 }), false).contains("may only grow"));
      assert!(apply_settings_change(&DEFAULT_SETTINGS, &change(json!({ "lagSeconds": 200 })), true).is_ok());
      assert!(reject(json!({ "changeRetentionDays": 1 }), false).contains("changeRetentionDays must cover"));
      assert!(reject(json!({ "maxTransactionSeconds": 604800 }), false).contains("changeRetentionDays must cover"));
      assert!(apply_settings_change(
         &DEFAULT_SETTINGS,
         &change(json!({ "maxTransactionSeconds": 604800, "changeRetentionDays": 8 })),
         false
      )
      .is_ok());
      assert!(reject(json!({ "skewToleranceSeconds": 300 }), false).contains("lagSeconds must be at least"));
   }
}
