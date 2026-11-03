//! Index settings (docs/builder.md#settings): the defaults, and the effective settings
//! of a manifest that stores only the ones it changes.

use indexmap::IndexMap;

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
   change_retention_days: 7.0,
   max_ops_per_epoch: 50000.0,
   max_bytes_per_epoch: 268435456.0,
   merge_delta_count: 8.0,
   merge_delta_bytes_ratio: 0.25,
   merge_tombstone_ratio: 0.2,
   merge_failure_limit: 3.0,
};

/// Get the effective settings from a manifest's `settings`, which holds only the values
/// that differ from the defaults. Unknown names are ignored.
pub fn get_effective_settings(stored: Option<&IndexMap<String, f64>>) -> IndexSettings {
   let mut settings = DEFAULT_SETTINGS;

   for (name, value) in stored.into_iter().flatten() {
      let slot = match name.as_str() {
         "refreshSeconds" => &mut settings.refresh_seconds,
         "lagSeconds" => &mut settings.lag_seconds,
         "skewToleranceSeconds" => &mut settings.skew_tolerance_seconds,
         "rollbackSeconds" => &mut settings.rollback_seconds,
         "maxDeltaSeconds" => &mut settings.max_delta_seconds,
         "maxMergeSeconds" => &mut settings.max_merge_seconds,
         "orphanSeconds" => &mut settings.orphan_seconds,
         "changeRetentionDays" => &mut settings.change_retention_days,
         "maxOpsPerEpoch" => &mut settings.max_ops_per_epoch,
         "maxBytesPerEpoch" => &mut settings.max_bytes_per_epoch,
         "mergeDeltaCount" => &mut settings.merge_delta_count,
         "mergeDeltaBytesRatio" => &mut settings.merge_delta_bytes_ratio,
         "mergeTombstoneRatio" => &mut settings.merge_tombstone_ratio,
         "mergeFailureLimit" => &mut settings.merge_failure_limit,
         _ => continue,
      };

      *slot = *value;
   }

   settings
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn overrides_only_stored_values() {
      let mut stored = IndexMap::new();

      stored.insert("refreshSeconds".to_string(), 2.0);

      assert_eq!(get_effective_settings(None), DEFAULT_SETTINGS);
      assert_eq!(get_effective_settings(Some(&stored)).refresh_seconds, 2.0);
      assert_eq!(get_effective_settings(Some(&stored)).lag_seconds, 300.0);
   }
}
