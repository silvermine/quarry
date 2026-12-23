//! The file of one run: a line for the run, and a line for each response.

use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A field that a response leaves out reads 0, and does not lose the others.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Reads {
   pub requests: u64,
   pub bytes: u64,
   pub local_requests: u64,
   pub local_bytes: u64,
}

/// One response, with what it cost.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Line {
   /// The request's place in the request file.
   pub request: usize,
   pub pass: usize,
   pub index: String,

   /// 0 when no answer came, and then the body holds the error.
   pub status: u16,

   /// From the time that the request was due to the end of its response.
   pub ms: f64,

   /// What the server's `Server-Timing` header says.
   pub cpu_ms: f64,
   pub queue_ms: f64,
   pub reads: Reads,

   /// The measures that an answer of status 200 did not give: `cpu` or `reads`. They read 0.
   #[serde(default, skip_serializing_if = "Vec::is_empty")]
   pub missing: Vec<String>,

   /// The response without its `reads`. A later pass has it only when it is not equal to
   /// that of the first pass.
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub body: Option<Value>,
}

/// What the run was, and what it cost the server as a whole.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
   pub label: String,
   pub concurrency: usize,
   pub rate: Option<f64>,
   pub elapsed_ms: f64,

   /// The processor time of the whole server process during the run, on all its threads.
   pub process_cpu_ms: Option<f64>,
   pub disk_read_bytes: Option<u64>,
   pub anonymous_bytes: Option<u64>,
   pub page_cache_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct Run {
   pub summary: Summary,
   pub lines: Vec<Line>,
}

/// A warning for each measure that some answers of status 200 did not give.
pub fn describe_missing(lines: &[Line]) -> Vec<String> {
   let answered = lines.iter().filter(|line| line.status == 200).count();

   ["cpu", "reads"]
      .into_iter()
      .filter_map(|name| {
         let count = lines.iter().filter(|line| line.missing.iter().any(|missing| missing == name)).count();

         (count > 0).then(|| format!("WARNING: {count} of {answered} answers had no {name} measure, which reads 0"))
      })
      .collect()
}

pub fn write_run(path: &Path, run: &Run) -> Result<(), String> {
   let to_text = |value: serde_json::Result<String>| value.map_err(|err| err.to_string());
   let mut text = to_text(serde_json::to_string(&run.summary))? + "\n";

   for line in &run.lines {
      text += &(to_text(serde_json::to_string(line))? + "\n");
   }

   std::fs::write(path, text).map_err(|err| format!("cannot write {}: {err}", path.display()))
}

pub fn read_run(path: &Path) -> Result<Run, String> {
   let fail = |err: &dyn std::fmt::Display| format!("cannot read {}: {err}", path.display());
   let file = std::fs::File::open(path).map_err(|err| fail(&err))?;
   let mut lines = BufReader::new(file).lines();
   let first = lines.next().ok_or_else(|| fail(&"it is empty"))?.map_err(|err| fail(&err))?;
   let summary = serde_json::from_str(&first).map_err(|err| fail(&err))?;
   let lines = lines
      .map(|line| serde_json::from_str(&line.map_err(|err| fail(&err))?).map_err(|err| fail(&err)))
      .collect::<Result<Vec<Line>, String>>()?;

   Ok(Run { summary, lines })
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_missing_measure_is_named() {
      let line =
         |status: u16, missing: &[&str]| Line { status, missing: missing.iter().map(|name| name.to_string()).collect(), ..Line::default() };
      let lines = [line(200, &["cpu"]), line(200, &["cpu", "reads"]), line(200, &[]), line(0, &[])];

      assert_eq!(
         describe_missing(&lines),
         ["WARNING: 2 of 3 answers had no cpu measure, which reads 0", "WARNING: 1 of 3 answers had no reads measure, which reads 0"]
      );
      assert!(describe_missing(&[line(200, &[])]).is_empty());
   }

   #[test]
   fn a_missing_field_of_reads_does_not_lose_the_others() {
      let reads: Reads = serde_json::from_str(r#"{ "requests": 3, "bytes": 412, "localRequests": 1 }"#).unwrap();

      assert_eq!(reads, Reads { requests: 3, bytes: 412, local_requests: 1, local_bytes: 0 });
   }
}
