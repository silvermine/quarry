//! Sends the requests of a file to a server, and stores what it answers.
//!
//! With a rate, each request has a time at which it is due, whether or not the server keeps
//! up, and the request's response time counts from that due time. Without a rate, each
//! connection sends its next request when it has the answer to its last.
//!
//! A request that gets no answer, in time or at all, is stored as a line of status 0.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::run_file::{describe_missing, write_run, Line, Reads, Run, Summary};

pub struct ReplayArgs {
   pub url: String,
   pub requests: PathBuf,
   pub out: PathBuf,
   pub label: String,
   pub concurrency: usize,
   pub passes: usize,

   /// How many of the requests to send first without storing their answers.
   pub warm_up: usize,

   /// Use only this many requests of the file.
   pub first: Option<usize>,

   /// Draw this many requests by the weights of their indexes, instead of each one in order.
   pub count: Option<usize>,
   pub weights: Option<PathBuf>,
   pub rate: Option<f64>,
   pub seed: u64,

   /// How long to wait for each answer.
   pub timeout: Duration,
}

impl Default for ReplayArgs {
   fn default() -> ReplayArgs {
      ReplayArgs {
         url: String::new(),
         requests: PathBuf::new(),
         out: PathBuf::new(),
         label: String::new(),
         concurrency: 1,
         passes: 1,
         warm_up: 0,
         first: None,
         count: None,
         weights: None,
         rate: None,
         seed: 1,
         timeout: Duration::from_secs(30),
      }
   }
}

impl ReplayArgs {
   pub fn check(&self) -> Result<(), String> {
      if self.url.is_empty() || self.requests.as_os_str().is_empty() || self.out.as_os_str().is_empty() {
         return Err("run needs --url, --requests, and --out".to_string());
      }
      if self.concurrency == 0 || self.passes == 0 {
         return Err("--concurrency and --passes must be at least 1".to_string());
      }
      if self.count.is_some() != self.weights.is_some() {
         return Err("--count and --weights go together".to_string());
      }
      if self.timeout.is_zero() {
         return Err("--timeout-ms must be at least 1".to_string());
      }
      if self.rate.is_some_and(|rate| !rate.is_finite() || rate <= 0.0) {
         return Err("--rate must be above 0".to_string());
      }

      Ok(())
   }
}

#[derive(Deserialize)]
struct RequestLine {
   index: String,
   request: Value,
}

struct Prepared {
   index: String,
   body: Bytes,
}

/// A small generator of repeatable numbers (SplitMix64), so that two runs with one seed
/// send the same requests at the same times.
struct Numbers(u64);

impl Numbers {
   fn next(&mut self) -> u64 {
      self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);

      let mut mixed = self.0;

      mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
      mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
      mixed ^ (mixed >> 31)
   }

   /// A number from 0 to below 1.
   fn next_share(&mut self) -> f64 {
      (self.next() >> 11) as f64 / (1u64 << 53) as f64
   }
}

/// One request to send: its place in the file, and its pass.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Planned {
   request: usize,
   pass: usize,
   due: Duration,
}

fn read_text(path: &Path) -> Result<String, String> {
   std::fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))
}

fn read_requests(args: &ReplayArgs) -> Result<Vec<Prepared>, String> {
   let text = read_text(&args.requests)?;

   text
      .lines()
      .filter(|line| !line.is_empty())
      .take(args.first.unwrap_or(usize::MAX))
      .map(|line| {
         let line: RequestLine = serde_json::from_str(line).map_err(|err| format!("a request line is not valid: {err}"))?;
         let body = serde_json::to_vec(&line.request).map_err(|err| err.to_string())?;

         Ok(Prepared { index: line.index, body: Bytes::from(body) })
      })
      .collect()
}

fn parse_weights(text: &str) -> Result<Vec<(String, f64)>, String> {
   text
      .lines()
      .filter(|line| !line.trim().is_empty())
      .map(|line| {
         let mut parts = line.split_whitespace();
         let parsed = parts.next().zip(parts.next().and_then(|weight| weight.parse::<f64>().ok()));

         parsed
            .filter(|(_, weight)| weight.is_finite() && *weight >= 0.0)
            .map(|(index, weight)| (index.to_string(), weight))
            .ok_or_else(|| format!("not a weight: {line}"))
      })
      .collect()
}

/// Draw requests: an index by its weight, then one of its requests, each as likely. An
/// index with a weight and no request is left out.
fn draw_requests(requests: &[Prepared], weights: &[(String, f64)], count: usize, numbers: &mut Numbers) -> Result<Vec<usize>, String> {
   let mut by_index: HashMap<&str, Vec<usize>> = HashMap::new();

   for (position, request) in requests.iter().enumerate() {
      by_index.entry(request.index.as_str()).or_default().push(position);
   }

   let known: Vec<(&Vec<usize>, f64)> =
      weights.iter().filter_map(|(index, weight)| by_index.get(index.as_str()).map(|held| (held, *weight))).collect();
   let total: f64 = known.iter().map(|(_, weight)| weight).sum();

   if total <= 0.0 {
      return Err("no request is for an index with a weight".to_string());
   }

   Ok((0..count)
      .map(|_| {
         let mut left = numbers.next_share() * total;
         let held = known.iter().find(|(_, weight)| {
            left -= weight;
            left < 0.0
         });
         let (held, _) = held.unwrap_or(&known[known.len() - 1]);

         held[(numbers.next_share() * held.len() as f64) as usize]
      })
      .collect())
}

/// The requests in the order to send them. With a rate, they are due at random times of
/// that mean rate, as requests of independent callers are.
fn plan_requests(args: &ReplayArgs, requests: &[Prepared], weights: &[(String, f64)]) -> Result<Vec<Planned>, String> {
   let mut numbers = Numbers(args.seed);
   let order: Vec<usize> = match args.count {
      Some(count) => draw_requests(requests, weights, count, &mut numbers)?,
      None => (0..requests.len()).collect(),
   };
   let mut due = 0.0;

   Ok((0..args.passes)
      .flat_map(|pass| order.iter().map(move |&request| (pass, request)))
      .map(|(pass, request)| {
         let planned = Planned { request, pass, due: Duration::from_secs_f64(due) };

         due += args.rate.map_or(0.0, |rate| -(1.0 - numbers.next_share()).ln() / rate);
         planned
      })
      .collect())
}

/// The number of a `Server-Timing` metric.
fn find_timing(header: &str, name: &str) -> Option<f64> {
   let find = |part: &str| part.trim().strip_prefix(name)?.strip_prefix(";dur=")?.parse().ok();

   header.split(',').find_map(find)
}

/// One answer, as the server sent it.
struct Answer {
   status: u16,
   timing: String,
   body: Value,
}

/// Fill a line from an answer: the measures, and the body without its `reads`.
fn fill_line(line: Line, answer: Answer) -> Line {
   let Answer { status, timing, mut body } = answer;
   let reads = body.as_object_mut().and_then(|fields| fields.shift_remove("reads"));
   let reads = reads.and_then(|reads| serde_json::from_value::<Reads>(reads).ok());
   let cpu_ms = find_timing(&timing, "cpu");
   let missing = [("cpu", cpu_ms.is_none()), ("reads", reads.is_none())];

   Line {
      status,
      cpu_ms: cpu_ms.unwrap_or(0.0),
      queue_ms: find_timing(&timing, "queue").unwrap_or(0.0),
      reads: reads.unwrap_or_default(),
      missing: missing.into_iter().filter(|(_, is_missing)| status == 200 && *is_missing).map(|(name, _)| name.to_string()).collect(),
      body: Some(body),
      ..line
   }
}

struct Sender {
   client: Client<HttpConnector, Full<Bytes>>,
   url: String,
   timeout: Duration,
}

impl Sender {
   fn new(url: &str, timeout: Duration) -> Sender {
      Sender { client: Client::builder(TokioExecutor::new()).build_http(), url: url.to_string(), timeout }
   }

   async fn get_answer(&self, request: &Prepared) -> Result<Answer, String> {
      let uri = format!("{}/v1/indexes/{}/search", self.url, request.index);
      let message = Request::post(uri)
         .header("content-type", "application/json")
         .body(Full::new(request.body.clone()))
         .map_err(|err| err.to_string())?;
      let response = self.client.request(message).await.map_err(|err| format!("a request failed: {err}"))?;
      let status = response.status().as_u16();
      let timing = response.headers().get("server-timing").and_then(|value| value.to_str().ok()).unwrap_or_default().to_string();
      let body = response.into_body().collect().await.map_err(|err| format!("a response failed: {err}"))?.to_bytes();
      let body = serde_json::from_slice(&body).map_err(|err| format!("a response of status {status} is not JSON: {err}"))?;

      Ok(Answer { status, timing, body })
   }

   /// Send one request. A request that gets no answer gives a line of status 0, with the
   /// error as its body.
   async fn send(&self, request: &Prepared, planned: Planned, started: Instant) -> Line {
      let answer = tokio::time::timeout(self.timeout, self.get_answer(request)).await;
      let answer = answer.unwrap_or_else(|_| Err(format!("no answer within {} ms", self.timeout.as_millis())));
      let line = Line {
         request: planned.request,
         pass: planned.pass,
         index: request.index.clone(),
         ms: started.elapsed().as_secs_f64() * 1000.0,
         ..Line::default()
      };

      match answer {
         Ok(answer) => fill_line(line, answer),
         Err(message) => Line { status: 0, body: Some(json!({ "error": message })), ..line },
      }
   }

   /// What the server says of its own process.
   async fn get_process(&self) -> Result<Value, String> {
      let uri = format!("{}/v1/stats", self.url).parse().map_err(|_| "--url is not valid".to_string())?;
      let read = async {
         let response = self.client.get(uri).await.map_err(|err| format!("cannot reach the server: {err}"))?;
         let body = response.into_body().collect().await.map_err(|err| err.to_string())?.to_bytes();
         let stats: Value = serde_json::from_slice(&body).map_err(|err| err.to_string())?;

         Ok(stats["process"].clone())
      };

      tokio::time::timeout(self.timeout, read).await.unwrap_or_else(|_| Err(format!("no stats within {} ms", self.timeout.as_millis())))
   }
}

/// Send every planned request, `concurrency` at once, or each when it is due.
async fn send_all(sender: &Arc<Sender>, requests: &Arc<Vec<Prepared>>, plan: Vec<Planned>, args: &ReplayArgs) -> Result<Vec<Line>, String> {
   let has_rate = args.rate.is_some();
   let workers = if has_rate { plan.len() } else { args.concurrency };
   let plan = Arc::new(plan);
   let next = Arc::new(AtomicUsize::new(0));
   let started = Instant::now();
   let tasks: Vec<_> = (0..workers)
      .map(|_| {
         let (sender, requests, plan, next) = (sender.clone(), requests.clone(), plan.clone(), next.clone());

         tokio::spawn(async move {
            let mut lines = Vec::new();

            while let Some(&planned) = plan.get(next.fetch_add(1, Ordering::Relaxed)) {
               let due = started + planned.due;

               if has_rate {
                  tokio::time::sleep_until(due.into()).await;
               }

               let from = if has_rate { due } else { Instant::now() };

               lines.push(sender.send(&requests[planned.request], planned, from).await);

               // Each request with a rate has a task of its own, so none waits for another.
               if has_rate {
                  break;
               }
            }

            Ok::<_, String>(lines)
         })
      })
      .collect();
   let mut lines = Vec::with_capacity(plan.len());

   for task in tasks {
      lines.extend(task.await.map_err(|err| err.to_string())??);
   }

   lines.sort_by_key(|line| (line.pass, line.request));
   Ok(lines)
}

/// Drop each body that is equal to the first one of its request, so that a run of many
/// passes stays small, and count the requests whose answer changed between passes.
fn drop_repeated_bodies(lines: &mut [Line]) -> usize {
   // The text, because two objects are equal whatever the order of their fields.
   let mut first: HashMap<usize, String> = HashMap::new();
   let mut changed = HashSet::new();

   for line in lines {
      let text = line.body.as_ref().map(Value::to_string).unwrap_or_default();

      match first.get(&line.request) {
         Some(body) if *body == text => line.body = None,
         Some(_) => {
            changed.insert(line.request);
         }
         None => {
            first.insert(line.request, text);
         }
      }
   }

   changed.len()
}

/// What the run was, and what the server's totals say it cost. The costs are `None` when
/// the totals after the run are missing.
fn summarize(args: &ReplayArgs, elapsed_ms: f64, before: &Value, after: Option<&Value>) -> Summary {
   let get_added = |name: &str| Some(after?[name].as_f64()? - before[name].as_f64()?);

   Summary {
      label: args.label.clone(),
      concurrency: args.concurrency,
      rate: args.rate,
      elapsed_ms,
      process_cpu_ms: get_added("cpuMs"),
      disk_read_bytes: get_added("diskReadBytes").map(|bytes| bytes as u64),
      anonymous_bytes: after.and_then(|after| after["anonymousBytes"].as_u64()),
      page_cache_bytes: after.and_then(|after| after["pageCacheBytes"].as_u64()),
   }
}

pub async fn replay(args: &ReplayArgs) -> Result<(), String> {
   let requests = Arc::new(read_requests(args)?);
   let weights = args.weights.as_deref().map(read_text).transpose()?.map(|text| parse_weights(&text)).transpose()?.unwrap_or_default();
   let plan = plan_requests(args, &requests, &weights)?;
   let sender = Arc::new(Sender::new(&args.url, args.timeout));

   if args.warm_up > 0 {
      let warm_up = plan.iter().cycle().take(args.warm_up).map(|planned| Planned { due: Duration::ZERO, ..*planned }).collect();
      let without_rate = ReplayArgs { rate: None, concurrency: args.concurrency, timeout: args.timeout, ..ReplayArgs::default() };

      send_all(&sender, &requests, warm_up, &without_rate).await?;
   }

   let before = sender.get_process().await?;
   let started = Instant::now();
   let mut lines = send_all(&sender, &requests, plan, args).await?;
   let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
   // The run is stored even when the server no longer answers, without its totals.
   let after = sender.get_process().await.inspect_err(|err| println!("WARNING: no server totals after the run: {err}")).ok();
   let changed = drop_repeated_bodies(&mut lines);
   let failed = lines.iter().filter(|line| line.status != 200).count();
   let unanswered = lines.iter().filter(|line| line.status == 0).count();
   let summary = summarize(args, elapsed_ms, &before, after.as_ref());

   println!(
      "{} responses in {:.1} s, {failed} not 200 ({unanswered} with no answer), {changed} requests whose answer changed between passes",
      lines.len(),
      elapsed_ms / 1000.0
   );
   for warning in describe_missing(&lines) {
      println!("{warning}");
   }
   write_run(&args.out, &Run { summary, lines })
}

#[cfg(test)]
mod tests {
   use super::*;

   fn prepare(indexes: &[&str]) -> Vec<Prepared> {
      indexes.iter().map(|index| Prepared { index: index.to_string(), body: Bytes::new() }).collect()
   }

   #[test]
   fn draws_requests_in_the_proportions_of_the_weights() {
      let requests = prepare(&["a", "a", "b", "c"]);
      let weights = parse_weights("a 3\nb 1\n\nmissing 100\n").unwrap();
      let drawn = draw_requests(&requests, &weights, 4000, &mut Numbers(7)).unwrap();
      let count = |wanted: usize| drawn.iter().filter(|&&request| request == wanted).count();

      assert!((2850..3150).contains(&(count(0) + count(1))));
      assert!((1350..1650).contains(&count(0)));
      assert_eq!(count(3), 0);
      assert_eq!(drawn, draw_requests(&requests, &weights, 4000, &mut Numbers(7)).unwrap());
      assert!(draw_requests(&requests, &parse_weights("missing 1").unwrap(), 1, &mut Numbers(7)).is_err());
   }

   #[test]
   fn requests_with_a_rate_are_due_at_that_mean_rate() {
      let args = ReplayArgs { rate: Some(50.0), passes: 1000, ..ReplayArgs::default() };
      let plan = plan_requests(&args, &prepare(&["a", "b"]), &[]).unwrap();
      let last = plan[plan.len() - 1].due.as_secs_f64();

      assert_eq!(plan.len(), 2000);
      assert_eq!(plan[0].due, Duration::ZERO);
      assert!((36.0..44.0).contains(&last), "{last}");
   }

   #[test]
   fn reads_the_server_timing_header() {
      let header = "total;dur=12.5, cpu;dur=10.25, queue;dur=0.004";

      assert_eq!((find_timing(header, "cpu"), find_timing(header, "queue"), find_timing(header, "none")), (Some(10.25), Some(0.004), None));
   }

   #[test]
   fn an_answer_without_a_measure_names_it() {
      let answer = |status: u16, timing: &str| Answer { status, timing: timing.to_string(), body: json!({ "hits": [] }) };
      let line = fill_line(Line::default(), answer(200, "total;dur=2"));

      assert_eq!((line.cpu_ms, line.missing), (0.0, vec!["cpu".to_string(), "reads".to_string()]));
      assert!(fill_line(Line::default(), answer(404, "")).missing.is_empty());
   }

   /// A server that takes connections and never answers.
   fn listen_silently() -> (std::net::TcpListener, String) {
      let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
      let url = format!("http://{}", listener.local_addr().unwrap());

      (listener, url)
   }

   #[tokio::test]
   async fn a_request_with_no_answer_is_a_line_of_status_0() {
      let request = Prepared { index: "a".to_string(), body: Bytes::from_static(b"{}") };
      let planned = Planned { request: 4, pass: 1, due: Duration::ZERO };
      let (listener, url) = listen_silently();
      let silent = Sender::new(&url, Duration::from_millis(50)).send(&request, planned, Instant::now()).await;

      drop(listener);

      let refused = Sender::new(&url, Duration::from_secs(5)).send(&request, planned, Instant::now()).await;

      assert_eq!((silent.status, silent.request, silent.pass), (0, 4, 1));
      assert_eq!(silent.body, Some(json!({ "error": "no answer within 50 ms" })));
      assert_eq!(refused.status, 0);
      assert!(refused.body.unwrap()["error"].as_str().unwrap().starts_with("a request failed"));
   }

   #[tokio::test]
   async fn stats_with_no_answer_give_a_summary_without_totals() {
      let (_listener, url) = listen_silently();
      let failed = Sender::new(&url, Duration::from_millis(50)).get_process().await;
      let before = json!({ "cpuMs": 10, "diskReadBytes": 100, "anonymousBytes": 7 });
      let after = json!({ "cpuMs": 25, "diskReadBytes": 400, "anonymousBytes": 9 });
      let args = ReplayArgs::default();
      let without = summarize(&args, 5.0, &before, failed.as_ref().ok());
      let with = summarize(&args, 5.0, &before, Some(&after));

      assert_eq!(failed, Err("no stats within 50 ms".to_string()));
      assert_eq!((without.elapsed_ms, without.process_cpu_ms, without.disk_read_bytes, without.anonymous_bytes), (5.0, None, None, None));
      assert_eq!(
         (with.process_cpu_ms, with.disk_read_bytes, with.anonymous_bytes, with.page_cache_bytes),
         (Some(15.0), Some(300), Some(9), None)
      );
   }

   #[test]
   fn keeps_the_body_of_a_later_pass_only_when_it_changed() {
      let line = |pass: usize, body: i64| Line { pass, body: Some(Value::from(body)), ..Line::default() };
      let mut lines = [line(0, 1), line(1, 1), line(2, 3)];

      assert_eq!(drop_repeated_bodies(&mut lines), 1);
      assert_eq!(lines.map(|line| line.body), [Some(Value::from(1)), None, Some(Value::from(3))]);
   }
}
