//! Runs the query path over a local index on the requests in golden files, checks that
//! every query returns exactly the golden hits (ids and scores, in order), and compares
//! wall and processor time with the timings the golden run recorded.
//!
//! Usage: `quarry-bench-local --golden <dir> --data <dir> [--index <name>]
//! [--kind lexical|hybrid]... [--mode warm|coldcache|repeat]... [--threads <n>]
//! [--blocking-threads <n>] [--show <n>]`
//!
//! Modes match the golden run's: `warm` reuses one engine after 20 warm-up queries,
//! `coldcache` makes a new engine per query over the same store objects, and `repeat`
//! runs each query twice on the warm engine and times the second run, which reads
//! (almost) nothing, so it approximates compute alone.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use quarry::engine::{Engine, EngineOptions};
use quarry::query::request::SearchRequest;
use quarry::storage::blob_store::BlobStore;
use quarry::storage::fs_blob_store::FsBlobStore;
use serde::Deserialize;
use serde_json::Value;

const WARM_UP_QUERIES: usize = 20;

#[derive(Deserialize)]
struct GoldenHit {
   id: String,
   score: f64,
}

#[derive(Deserialize)]
struct Reads {
   requests: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Timing {
   ms: f64,
   cpu_ms: f64,
   reads: Reads,
}

#[derive(Deserialize)]
struct GoldenLine {
   i: usize,
   request: Value,
   hits: Vec<GoldenHit>,
   modes: HashMap<String, Timing>,
}

struct Measured {
   ms: f64,
   cpu_ms: f64,
   requests: u64,
}

struct Args {
   golden: PathBuf,
   data: PathBuf,
   index: String,
   kinds: Vec<String>,
   modes: Vec<String>,
   threads: usize,
   blocking_threads: usize,
   show: usize,
}

fn parse_args() -> Args {
   let mut args = Args {
      golden: PathBuf::from("golden"),
      data: PathBuf::from("data"),
      index: "sample".to_string(),
      kinds: Vec::new(),
      modes: Vec::new(),
      threads: 1,
      blocking_threads: 4,
      show: 10,
   };
   let mut values = std::env::args().skip(1);

   while let Some(flag) = values.next() {
      let value = values.next().unwrap_or_else(|| panic!("{flag} needs a value"));

      match flag.as_str() {
         "--golden" => args.golden = PathBuf::from(value),
         "--data" => args.data = PathBuf::from(value),
         "--index" => args.index = value,
         "--kind" => args.kinds.push(value),
         "--mode" => args.modes.push(value),
         "--threads" => args.threads = value.parse().expect("--threads takes a number"),
         "--blocking-threads" => args.blocking_threads = value.parse().expect("--blocking-threads takes a number"),
         "--show" => args.show = value.parse().expect("--show takes a number"),
         _ => panic!("unknown flag {flag}"),
      }
   }

   if args.kinds.is_empty() {
      args.kinds = vec!["lexical".to_string(), "hybrid".to_string()];
   }
   if args.modes.is_empty() {
      args.modes = vec!["warm".to_string(), "coldcache".to_string(), "repeat".to_string()];
   }
   args
}

/// Processor time this process has used, across every thread, in milliseconds, the way
/// the golden run's timings count it (user plus system time).
fn cpu_millis() -> f64 {
   let mut usage: libc::rusage = unsafe { std::mem::zeroed() };

   unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };

   let seconds = (usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) as f64;
   let micros = (usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) as f64;

   seconds * 1000.0 + micros / 1000.0
}

/// The same percentile the golden run's timings report.
fn pct(values: &[f64], q: f64) -> f64 {
   let mut sorted = values.to_vec();

   sorted.sort_by(|a, b| a.total_cmp(b));
   sorted[((q * sorted.len() as f64).floor() as usize).min(sorted.len() - 1)]
}

fn read_golden(path: &PathBuf) -> Vec<GoldenLine> {
   let text = std::fs::read_to_string(path).unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));

   text.lines().filter(|line| !line.is_empty()).map(|line| serde_json::from_str(line).expect("a golden line")).collect()
}

fn to_request(value: &Value) -> SearchRequest {
   serde_json::from_value(value.clone()).expect("a golden request deserializes")
}

/// Describes how the hits differ from the golden ones, or `None` when they are the same.
fn describe_mismatch(golden: &[GoldenHit], hits: &[(String, f64)]) -> Option<String> {
   let is_same = golden.len() == hits.len() && golden.iter().zip(hits).all(|(want, got)| want.id == got.0 && want.score == got.1);

   if is_same {
      return None;
   }

   let mut lines = vec![format!("  golden {} hits, rust {} hits", golden.len(), hits.len())];

   for rank in 0..golden.len().max(hits.len()) {
      let want = golden.get(rank);
      let got = hits.get(rank);
      let is_row_same = matches!((want, got), (Some(w), Some(g)) if w.id == g.0 && w.score == g.1);
      let marker = if is_row_same { " " } else { "*" };
      let want_text = want.map_or("-".to_string(), |w| format!("{} {:?}", w.id, w.score));
      let got_text = got.map_or("-".to_string(), |g| format!("{} {:?}", g.0, g.1));
      let delta = match (want, got) {
         (Some(w), Some(g)) if w.id == g.0 && w.score != g.1 => {
            format!("  delta {:e}", g.1 - w.score)
         }
         _ => String::new(),
      };

      lines.push(format!("  {marker}{rank:>2} {want_text:<44} | {got_text}{delta}"));
   }
   Some(lines.join("\n"))
}

struct Bench {
   durable: Arc<dyn BlobStore>,
   serving: Arc<dyn BlobStore>,
}

impl Bench {
   fn new_engine(&self) -> Engine {
      Engine::new(EngineOptions::new(self.durable.clone(), self.serving.clone()))
   }

   async fn timed(&self, engine: &Engine, request: &Value) -> (Result<Vec<(String, f64)>, String>, Measured) {
      let request = to_request(request);
      let cpu_started = cpu_millis();
      let started = Instant::now();
      let result = engine.search(request).await;
      let ms = started.elapsed().as_secs_f64() * 1000.0;
      let cpu_ms = cpu_millis() - cpu_started;

      match result {
         Ok(response) => {
            let requests = response.reads.requests;
            let hits = response.hits.iter().map(|hit| (hit.id.clone(), hit.score)).collect();

            (Ok(hits), Measured { ms, cpu_ms, requests })
         }
         Err(error) => (Err(error.to_string()), Measured { ms, cpu_ms, requests: 0 }),
      }
   }

   async fn run(&self, args: &Args, kind: &str) {
      let path = args.golden.join(format!("{}-{kind}.jsonl", args.index));
      let lines = read_golden(&path);
      let warm = self.new_engine();

      // The golden run warms up on the first queries, all with the first vector.
      for line in lines.iter().take(WARM_UP_QUERIES) {
         let mut request = line.request.clone();

         if let Some(vector) = lines[0].request.get("vector") {
            request["vector"] = vector.clone();
         }
         if let Err(error) = warm.search(to_request(&request)).await {
            eprintln!("warm-up query {} failed: {error}", line.i);
         }
      }

      for mode in &args.modes {
         let mut measured = Vec::with_capacity(lines.len());
         let mut mismatches = 0;

         for line in &lines {
            let fresh = (mode == "coldcache").then(|| self.new_engine());
            let engine = fresh.as_ref().unwrap_or(&warm);

            if mode == "repeat" {
               let _ = engine.search(to_request(&line.request)).await;
            }

            let (result, measure) = self.timed(engine, &line.request).await;
            let problem = match &result {
               Ok(hits) => describe_mismatch(&line.hits, hits),
               Err(error) => Some(format!("  error: {error}")),
            };

            if let Some(detail) = problem {
               mismatches += 1;
               if mismatches <= args.show {
                  println!(
                     "MISMATCH {kind} {mode} query {} tokens {}\n{detail}",
                     line.i,
                     line.request.get("tokens").map(Value::to_string).unwrap_or_default()
                  );
               }
            }
            measured.push(measure);
         }

         report(args, kind, mode, &lines, &measured, mismatches);
      }
   }
}

fn report(args: &Args, kind: &str, mode: &str, lines: &[GoldenLine], measured: &[Measured], mismatches: usize) {
   let ms: Vec<f64> = measured.iter().map(|m| m.ms).collect();
   let cpu: Vec<f64> = measured.iter().map(|m| m.cpu_ms).collect();
   let requests: Vec<f64> = measured.iter().map(|m| m.requests as f64).collect();
   let golden: Vec<&Timing> = lines.iter().filter_map(|line| line.modes.get(mode)).collect();

   println!(
      "rust {} {kind:<7} {mode:<9} ms p50 {:.2} p99 {:.2} | cpu p50 {:.2} p99 {:.2} | requests p50 {} | mismatches {mismatches}/{}",
      args.index,
      pct(&ms, 0.5),
      pct(&ms, 0.99),
      pct(&cpu, 0.5),
      pct(&cpu, 0.99),
      pct(&requests, 0.5),
      lines.len()
   );

   if golden.len() != lines.len() {
      return;
   }

   let golden_ms: Vec<f64> = golden.iter().map(|timing| timing.ms).collect();
   let golden_cpu: Vec<f64> = golden.iter().map(|timing| timing.cpu_ms).collect();
   let golden_requests: Vec<f64> = golden.iter().map(|timing| timing.reads.requests as f64).collect();
   let golden_total: f64 = golden_cpu.iter().sum();
   let rust_total: f64 = cpu.iter().sum();

   println!(
      "  golden {kind:<7} {mode:<9} ms p50 {:.2} p99 {:.2} | cpu p50 {:.2} p99 {:.2} | requests p50 {} | \
         cpu golden/rust p50 {:.2}x p99 {:.2}x total {:.2}x | ms golden/rust p50 {:.2}x",
      pct(&golden_ms, 0.5),
      pct(&golden_ms, 0.99),
      pct(&golden_cpu, 0.5),
      pct(&golden_cpu, 0.99),
      pct(&golden_requests, 0.5),
      pct(&golden_cpu, 0.5) / pct(&cpu, 0.5),
      pct(&golden_cpu, 0.99) / pct(&cpu, 0.99),
      golden_total / rust_total,
      pct(&golden_ms, 0.5) / pct(&ms, 0.5)
   );
}

fn main() {
   let args = parse_args();

   // One thread matches the golden run's single event loop. File reads run on the
   // blocking pool, which otherwise grows to hundreds of threads under a hybrid query's
   // concurrent reads and spends far more processor time than the reads; the golden
   // run's file pool has 4 threads.
   let mut builder = if args.threads == 1 {
      tokio::runtime::Builder::new_current_thread()
   } else {
      let mut multi = tokio::runtime::Builder::new_multi_thread();

      multi.worker_threads(args.threads);
      multi
   };
   let runtime = builder.max_blocking_threads(args.blocking_threads).enable_all().build().expect("a tokio runtime");

   runtime.block_on(async {
      let bench = Bench {
         durable: Arc::new(FsBlobStore::new(args.data.join("durable"))),
         serving: Arc::new(FsBlobStore::new(args.data.join("serving"))),
      };

      for kind in &args.kinds {
         bench.run(&args, kind).await;
      }
   });
}
