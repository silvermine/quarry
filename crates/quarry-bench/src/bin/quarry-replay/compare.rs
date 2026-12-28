//! Compares the stored responses of two sides, and prints what differs and what each cost.

use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;

use serde_json::Value;

use crate::costs::{get_percentile, print_costs};
use crate::differences::{compare_responses, Differences, Kind};
use crate::run_file::{read_run, Line, Run};

/// How much of one kind of difference is no failure: in at most `share` of the requests,
/// not counting differences of at most `size`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Allowance {
   kind: Kind,
   share: f64,
   size: f64,
}

impl FromStr for Allowance {
   type Err = String;

   fn from_str(text: &str) -> Result<Allowance, String> {
      let fail = || format!("not an allowance, kind=share or kind=share:size: {text}");
      let (kind, numbers) = text.split_once('=').ok_or_else(fail)?;
      let (share, size) = numbers.split_once(':').unwrap_or((numbers, "-1"));

      Ok(Allowance { kind: kind.parse()?, share: share.parse().map_err(|_| fail())?, size: size.parse().map_err(|_| fail())? })
   }
}

pub struct CompareArgs {
   pub before: Vec<PathBuf>,
   pub after: Vec<PathBuf>,
   pub allowances: Vec<Allowance>,

   /// How many of the worst cases of each kind to print.
   pub show: usize,
}

struct Pair {
   request: usize,
   index: String,
   differences: Differences,

   /// Both sides gave an error: no answer was compared.
   is_error_on_both: bool,
}

/// Each request's first stored response on a side, or its first error, so that an error in a
/// later pass or run shows in `status`.
fn list_answers(runs: &[Run]) -> HashMap<usize, &Line> {
   let mut answers = HashMap::new();

   for line in runs.iter().flat_map(|run| &run.lines).filter(|line| line.body.is_some()) {
      let held = answers.entry(line.request).or_insert(line);

      if held.status == 200 && line.status != 200 {
         *held = line;
      }
   }

   answers
}

/// The requests whose answers on one side are not all the same, between its passes or its
/// runs.
fn count_unstable(runs: &[Run]) -> usize {
   let mut texts: HashMap<usize, String> = HashMap::new();
   let mut unstable = std::collections::HashSet::new();

   for line in runs.iter().flat_map(|run| &run.lines) {
      let Some(body) = &line.body else {
         continue;
      };
      let text = body.to_string();

      if texts.entry(line.request).or_insert_with(|| text.clone()) != &text {
         unstable.insert(line.request);
      }
   }

   unstable.len()
}

/// The requests that the two sides answered from different epochs of the index. Their answers
/// can differ because the documents do, which says nothing of the builds. An error has no
/// epoch, so only pairs of status 200 count.
fn count_other_epochs(before: &[Run], after: &[Run]) -> usize {
   let get_epoch = |line: &Line| line.body.as_ref().filter(|_| line.status == 200).map(|body| body["epoch"].clone());
   let after = list_answers(after);

   list_answers(before)
      .iter()
      .filter(|(request, before)| {
         after
            .get(request)
            .is_some_and(|after| matches!((get_epoch(before), get_epoch(after)), (Some(before), Some(after)) if before != after))
      })
      .count()
}

fn list_pairs(before: &[Run], after: &[Run]) -> Result<Vec<Pair>, String> {
   let (before, after) = (list_answers(before), list_answers(after));
   let mut requests: Vec<usize> = before.keys().filter(|request| after.contains_key(request)).copied().collect();
   let left_out = before.len() + after.len() - (2 * requests.len());

   if left_out > 0 {
      println!("{left_out} requests are only on one side, and are not compared");
   }
   if requests.is_empty() {
      return Err("the two sides have no request in common".to_string());
   }

   requests.sort_unstable();

   requests
      .into_iter()
      .map(|request| {
         let (before, after) = (before[&request], after[&request]);

         if before.index != after.index {
            return Err(format!("request {request} is for {} and for {}: the request files differ", before.index, after.index));
         }

         let body = |line: &Line| line.body.clone().unwrap_or(Value::Null);
         let differences = compare_responses((before.status, &body(before)), (after.status, &body(after)));

         let is_error_on_both = before.status != 200 && after.status != 200;

         Ok(Pair { request, index: before.index.clone(), differences, is_error_on_both })
      })
      .collect()
}

/// The pairs with a kind of difference, the largest first.
fn list_with_kind(pairs: &[Pair], kind: Kind) -> Vec<&Pair> {
   let size = |pair: &Pair| pair.differences.found[&kind].size;
   let mut found: Vec<&Pair> = pairs.iter().filter(|pair| pair.differences.found.contains_key(&kind)).collect();

   found.sort_by(|a, b| size(b).total_cmp(&size(a)).then(a.request.cmp(&b.request)));
   found
}

/// Print each kind of difference, and return whether every kind is within its allowance.
fn print_kinds(pairs: &[Pair], allowances: &[Allowance]) -> bool {
   let shared_hits: usize = pairs.iter().map(|pair| pair.differences.shared_hits).sum();
   let mut is_within = true;

   println!(
      "{:<13} {:>9} {:>7} {:>8} {:>10} {:>10} {:>10}   allowed",
      "difference", "requests", "share", "hits", "size p50", "p95", "largest"
   );

   for kind in Kind::ALL {
      let found = list_with_kind(pairs, kind);
      let sizes: Vec<f64> = found.iter().map(|pair| pair.differences.found[&kind].size).collect();
      let hits: usize = found.iter().map(|pair| pair.differences.found[&kind].hits).sum();
      let allowance = allowances.iter().rev().find(|allowance| allowance.kind == kind);
      let counted = sizes.iter().filter(|&&size| size > allowance.map_or(-1.0, |allowance| allowance.size)).count();
      let share = counted as f64 / pairs.len() as f64;
      let is_kind_within = share <= allowance.map_or(0.0, |allowance| allowance.share);
      let allowed = match allowance {
         Some(allowance) if allowance.size >= 0.0 => format!("{:.2}% above {:e}", allowance.share * 100.0, allowance.size),
         Some(allowance) => format!("{:.2}%", allowance.share * 100.0),
         None => "none".to_string(),
      };

      is_within &= is_kind_within;

      if found.is_empty() {
         println!("{kind:<13} {:>9} {:>7} {:>8} {:>10} {:>10} {:>10}   {allowed}", 0, "0.00%", 0, "-", "-", "-");
         continue;
      }

      println!(
         "{kind:<13} {:>9} {:>6.2}% {hits:>8} {:>10.2e} {:>10.2e} {:>10.2e}   {allowed}{}",
         found.len(),
         found.len() as f64 / pairs.len() as f64 * 100.0,
         get_percentile(&sizes, 0.5),
         get_percentile(&sizes, 0.95),
         sizes[0],
         if is_kind_within { "" } else { "  EXCEEDED" }
      );
   }

   println!("hits that both sides have: {shared_hits}");
   is_within
}

fn print_worst(pairs: &[Pair], show: usize) {
   for kind in Kind::ALL {
      let found = list_with_kind(pairs, kind);

      if found.is_empty() || show == 0 {
         continue;
      }

      println!("\nworst cases of {kind}:");

      for pair in found.iter().take(show) {
         let difference = &pair.differences.found[&kind];

         println!("   request {} ({}), size {:.3e}: {}", pair.request, pair.index, difference.size, difference.detail);
      }
   }
}

/// Compare two sides. Returns whether every kind of difference is within its allowance.
pub fn compare(args: &CompareArgs) -> Result<bool, String> {
   let read = |paths: &[PathBuf]| paths.iter().map(|path| read_run(path)).collect::<Result<Vec<Run>, String>>();
   let (before, after) = (read(&args.before)?, read(&args.after)?);

   print_costs(&before, &after);

   let pairs = list_pairs(&before, &after)?;
   let equal = pairs.iter().filter(|pair| pair.differences.found.is_empty()).count();

   println!("\n{equal} of {} requests have byte-for-byte equal responses, without their reads", pairs.len());
   println!("requests that are errors on both sides: {}", pairs.iter().filter(|pair| pair.is_error_on_both).count());
   println!("requests whose answer is not stable on one side: before {}, after {}\n", count_unstable(&before), count_unstable(&after));

   let other_epochs = count_other_epochs(&before, &after);

   if other_epochs > 0 {
      println!("WARNING: {other_epochs} requests had answers from different epochs of the index, so more than the build differs\n");
   }

   let is_within = print_kinds(&pairs, &args.allowances);

   print_worst(&pairs, args.show);
   println!(
      "\n{}",
      if is_within { "PASS: every kind of difference is within what is allowed" } else { "FAIL: more differs than is allowed" }
   );
   Ok(is_within)
}

#[cfg(test)]
mod tests {
   use super::*;

   use serde_json::json;

   fn run(ids: &[&str]) -> Run {
      let line = |(request, id): (usize, &&str)| Line {
         request,
         status: 200,
         body: Some(json!({ "hits": [ { "id": id, "rank": 1, "score": 1.0 } ], "candidates": 1 })),
         ..Line::default()
      };

      Run { lines: ids.iter().enumerate().map(line).collect(), ..Run::default() }
   }

   #[test]
   fn an_allowance_is_a_share_of_the_requests_above_a_size() {
      let pairs = list_pairs(&[run(&["a", "b", "c", "d"])], &[run(&["a", "b", "c", "z"])]).unwrap();
      let allow = |texts: &[&str]| -> Vec<Allowance> { texts.iter().map(|text| text.parse().unwrap()).collect() };

      assert!(!print_kinds(&pairs, &[]));
      assert!(!print_kinds(&pairs, &allow(&["top1=0.2", "top3=1", "top10=1", "page=1"])));
      assert!(print_kinds(&pairs, &allow(&["top1=0.25", "top3=1", "top10=1", "page=0:1"])));
      assert!("top2=1".parse::<Allowance>().is_err());
      assert!("top1".parse::<Allowance>().is_err());
   }

   #[test]
   fn the_same_error_on_both_sides_fails_unless_status_is_allowed() {
      let mut before = run(&["a", "b"]);
      let mut after = run(&["a", "b"]);

      for line in [&mut before.lines[1], &mut after.lines[1]] {
         line.status = 404;
         line.body = Some(json!({ "error": { "kind": "notFound" } }));
      }

      let pairs = list_pairs(&[before], &[after]).unwrap();

      assert_eq!(pairs.iter().map(|pair| pair.is_error_on_both).collect::<Vec<bool>>(), [false, true]);
      assert!(!print_kinds(&pairs, &[]));
      assert!(print_kinds(&pairs, &["status=0.5".parse().unwrap()]));
   }

   #[test]
   fn an_error_in_a_later_pass_is_a_difference_of_status() {
      let mut after = run(&["a", "b"]);

      after.lines.push(Line {
         request: 1,
         pass: 1,
         status: 0,
         body: Some(json!({ "error": "no answer within 50 ms" })),
         ..Line::default()
      });

      let pairs = list_pairs(&[run(&["a", "b"])], &[after]).unwrap();

      assert!(pairs[1].differences.found.contains_key(&Kind::Status));
      assert!(!print_kinds(&pairs, &[]));
   }

   #[test]
   fn counts_answers_from_other_epochs() {
      let mut after = run(&["a", "b"]);

      after.lines[1].body.as_mut().unwrap()["epoch"] = json!(7);

      assert_eq!(count_other_epochs(&[run(&["a", "b"])], &[run(&["a", "b"])]), 0);
      assert_eq!(count_other_epochs(&[run(&["a", "b"])], &[after.clone()]), 1);

      after.lines[1].status = 0;
      after.lines[1].body = Some(json!({ "error": "no answer within 50 ms" }));

      assert_eq!(count_other_epochs(&[run(&["a", "b"])], &[after]), 0);
   }

   #[test]
   fn a_side_whose_runs_answer_differently_is_not_stable() {
      assert_eq!(count_unstable(&[run(&["a", "b"]), run(&["a", "b"])]), 0);
      assert_eq!(count_unstable(&[run(&["a", "b"]), run(&["a", "c"])]), 1);
   }
}
