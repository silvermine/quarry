//! What two sides cost: each request's median over its passes, the totals of the server,
//! and how much of a difference is noise.

use std::collections::BTreeMap;

use crate::run_file::{describe_missing, Line, Run};

/// The value at a share of the sorted values, by the nearest rank.
pub fn get_percentile(values: &[f64], share: f64) -> f64 {
   if values.is_empty() {
      return f64::NAN;
   }

   let mut sorted = values.to_vec();

   sorted.sort_by(f64::total_cmp);
   sorted[((share * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len()) - 1]
}

fn get_mean(values: &[f64]) -> f64 {
   values.iter().sum::<f64>() / values.len() as f64
}

/// The lines that have an answer. A line of status 0 measures only the wait, so it stays out
/// of the measures.
fn list_answered(run: &Run) -> impl Iterator<Item = &Line> {
   run.lines.iter().filter(|line| line.status != 0)
}

/// A measure of one response.
struct Measure {
   name: &'static str,
   get: fn(&Line) -> f64,
}

const MEASURES: [Measure; 6] = [
   Measure { name: "wall ms", get: |line| line.ms },
   Measure { name: "cpu ms", get: |line| line.cpu_ms },
   Measure { name: "local reads", get: |line| line.reads.local_requests as f64 },
   Measure { name: "local MB", get: |line| line.reads.local_bytes as f64 / 1e6 },
   Measure { name: "store reads", get: |line| line.reads.requests as f64 },
   Measure { name: "store MB", get: |line| line.reads.bytes as f64 / 1e6 },
];

/// Each request's median of a measure, over the passes of all the runs of a side.
fn list_medians(runs: &[Run], get: fn(&Line) -> f64) -> BTreeMap<usize, f64> {
   let mut by_request: BTreeMap<usize, Vec<f64>> = BTreeMap::new();

   for line in runs.iter().flat_map(list_answered) {
      by_request.entry(line.request).or_default().push(get(line));
   }

   by_request.into_iter().map(|(request, values)| (request, get_percentile(&values, 0.5))).collect()
}

/// The mean of a measure in each pass of each run.
fn list_pass_means(runs: &[Run], get: fn(&Line) -> f64) -> Vec<f64> {
   let mut means = Vec::new();

   for run in runs {
      let mut by_pass: BTreeMap<usize, Vec<f64>> = BTreeMap::new();

      for line in list_answered(run) {
         by_pass.entry(line.pass).or_default().push(get(line));
      }
      means.extend(by_pass.values().map(|values| get_mean(values)));
   }

   means
}

/// How far apart the means are, or nothing for a single one, which says nothing of noise.
fn describe_spread(values: &[f64]) -> String {
   if values.is_empty() {
      return "n/a".to_string();
   }
   if values.len() < 2 {
      return "one pass".to_string();
   }

   let highest = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
   let lowest = values.iter().copied().fold(f64::INFINITY, f64::min);

   format!("{:.1}% over {} passes", (highest - lowest) / get_mean(values) * 100.0, values.len())
}

/// A value of the table, or `n/a` for a side with no values.
fn describe_value(value: f64) -> String {
   if value.is_nan() {
      return "n/a".to_string();
   }

   format!("{value:.2}")
}

fn describe_change(before: f64, after: f64) -> String {
   if before.is_nan() || after.is_nan() {
      return "n/a".to_string();
   }
   if before == after {
      return "0.0%".to_string();
   }
   if before == 0.0 {
      return "new".to_string();
   }

   format!("{:+.1}%", ((after / before) - 1.0) * 100.0)
}

fn print_measures(before: &[Run], after: &[Run]) {
   println!("{:<12} {:>6} {:>12} {:>12} {:>9}   spread of the passes' means", "measure", "", "before", "after", "change");

   for measure in MEASURES {
      let all = |runs: &[Run]| -> Vec<f64> { runs.iter().flat_map(list_answered).map(measure.get).collect() };
      let (all_before, all_after) = (all(before), all(after));

      let has_values = !all_before.is_empty() && !all_after.is_empty();

      // A row of only zeros stays, so that a measure that no response gave cannot hide.
      if has_values && all_before.iter().chain(&all_after).all(|&value| value == 0.0) {
         println!("{:<12} {:>6} 0 in every response on both sides", measure.name, "");
         continue;
      }

      let spread = |runs: &[Run]| describe_spread(&list_pass_means(runs, measure.get));
      let (mean_before, mean_after) = (get_mean(&all_before), get_mean(&all_after));

      println!(
         "{:<12} {:>6} {:>12} {:>12} {:>9}   {} and {}",
         measure.name,
         "mean",
         describe_value(mean_before),
         describe_value(mean_after),
         describe_change(mean_before, mean_after),
         spread(before),
         spread(after)
      );

      for (name, share) in [("p50", 0.5), ("p95", 0.95), ("p99", 0.99)] {
         let (before, after) = (get_percentile(&all_before, share), get_percentile(&all_after, share));

         println!(
            "{:<12} {name:>6} {:>12} {:>12} {:>9}",
            "",
            describe_value(before),
            describe_value(after),
            describe_change(before, after)
         );
      }
   }
}

/// How the processor time of each request changed, with each request the same weight. A few
/// long requests can make most of a mean. The percentiles of the shares show when they do.
fn print_paired_cpu(before: &[Run], after: &[Run]) {
   let get_cpu = |line: &Line| line.cpu_ms;
   let after_medians = list_medians(after, get_cpu);
   let ratios: Vec<f64> = list_medians(before, get_cpu)
      .iter()
      .filter_map(|(request, before)| after_medians.get(request).map(|after| after / before))
      .filter(|ratio| ratio.is_finite())
      .collect();

   if ratios.is_empty() {
      return;
   }

   println!(
      "cpu of each request, after as a share of before: p10 {:.3}, p50 {:.3}, p90 {:.3} ({} requests)",
      get_percentile(&ratios, 0.1),
      get_percentile(&ratios, 0.5),
      get_percentile(&ratios, 0.9),
      ratios.len()
   );
}

fn print_runs(name: &str, runs: &[Run]) {
   for run in runs {
      let summary = &run.summary;
      let count = run.lines.len() as f64;
      let unanswered = run.lines.len() - list_answered(run).count();
      let gibibytes = |bytes: Option<u64>| bytes.map_or("-".to_string(), |bytes| format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64));
      let share = |total: Option<f64>| total.map_or("-".to_string(), |total| format!("{:.1}", total / count));

      println!(
         "{name} {:<16} {count} responses, {unanswered} with no answer (left out of the measures), {:.1}/s, concurrency {}, server cpu ms per response {}, disk MB per response {}, anonymous {}, page cache {}",
         summary.label,
         count / (summary.elapsed_ms / 1000.0),
         summary.rate.map_or(summary.concurrency.to_string(), |rate| format!("open at {rate}/s")),
         share(summary.process_cpu_ms),
         share(summary.disk_read_bytes.map(|bytes| bytes as f64 / 1e6)),
         gibibytes(summary.anonymous_bytes),
         gibibytes(summary.page_cache_bytes),
      );

      for warning in describe_missing(&run.lines) {
         println!("{name} {:<16} {warning}", summary.label);
      }
   }
}

pub fn print_costs(before: &[Run], after: &[Run]) {
   print_runs("before", before);
   print_runs("after ", after);
   println!();
   print_measures(before, after);
   print_paired_cpu(before, after);
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_side_with_no_values_reads_n_a() {
      let empty: [f64; 0] = [];

      assert_eq!(describe_value(get_mean(&empty)), "n/a");
      assert_eq!(describe_value(get_percentile(&empty, 0.5)), "n/a");
      assert_eq!(describe_change(get_mean(&empty), 2.0), "n/a");
      assert_eq!(describe_spread(&empty), "n/a");
      assert_eq!((describe_value(1.5), describe_change(2.0, 3.0)), ("1.50".to_string(), "+50.0%".to_string()));
   }

   #[test]
   fn percentiles_take_the_nearest_rank() {
      let values: Vec<f64> = (1..=100).rev().map(f64::from).collect();

      assert_eq!([0.5, 0.95, 0.99, 1.0].map(|share| get_percentile(&values, share)), [50.0, 95.0, 99.0, 100.0]);
      assert_eq!(get_percentile(&[7.0], 0.5), 7.0);
      assert!(get_percentile(&[], 0.5).is_nan());
   }

   #[test]
   fn a_request_counts_by_the_median_of_its_answered_passes() {
      let line = |request, pass, cpu_ms| Line { request, pass, cpu_ms, status: 200, ..Line::default() };
      let unanswered = Line { request: 1, pass: 1, ms: 30000.0, ..Line::default() };
      let runs = [Run { lines: vec![line(0, 0, 9.0), line(0, 1, 2.0), line(0, 2, 3.0), line(1, 0, 5.0), unanswered], ..Run::default() }];

      assert_eq!(list_medians(&runs, |line| line.cpu_ms), BTreeMap::from([(0, 3.0), (1, 5.0)]));
      assert_eq!(list_medians(&runs, |line| line.ms), BTreeMap::from([(0, 0.0), (1, 0.0)]));
   }
}
