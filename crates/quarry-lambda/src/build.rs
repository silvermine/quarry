//! The build coordinator: builds each index its event names until nothing is due, and
//! returns the build records. A parallel rebuild's or merge's stored tasks each run in
//! their own invocation of the task function, up to `MAX_TASKS_IN_FLIGHT` at once; the
//! builder then commits here.
//!
//! A rebuild or merge can outlast one invocation, so the coordinator yields, failing with
//! the error type `QuarryYield`, before work it might not finish in the time left. The
//! workflow that runs it then runs it again with a full invocation: stored task outputs
//! carry over, and the builder claims the epoch only once every task is done.
//!
//! With a queue, no workflow is needed: the host sends what is left to the queue itself.
//!
//! The event is `{index}`; an operator's `{rollback: {index, epoch}}`; an S3 event
//! notification for commit records (each `changes/{indexId}/commits/…` key wakes its
//! index); or anything else, such as a scheduled sweep, which wakes every index with a
//! change folder.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::StreamExt;
use lambda_runtime::{Diagnostic, LambdaEvent};
use quarry::build::builder::{BuildRecord, BuilderHost};
use quarry::build::log::list_index_ids;
use quarry::build::rebuild_job::RebuildMode;
use quarry::engine::{Engine, EngineOptions};
use quarry::errors::Result;
use quarry::storage::blob_store::BlobStore;
use quarry::storage::s3_blob_store::S3BlobStore;
use quarry::storage::s3_client::make_s3_client;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::build_queue::{list_bodies, plan_next, plan_yield, BuildQueue, BuildRequest, Message, SqsQueue};
use crate::invocation::{Invocation, LambdaInvoker, TaskInvoker};
use crate::walk::{list_notified_indexes, YIELD_ERROR};
use crate::{diagnostic, failure, log_and_fail, log_failure, log_name_failures, Settings};

const CHANGES_PREFIX: &str = "changes/";

/// What S3 sends to a queue once, when its notifications are set up.
const S3_TEST_EVENT: &str = "s3:TestEvent";

/// The indexes that a sweep looks at in one go.
const SWEEP_CONCURRENCY: usize = 32;

/// An operator's rollback, `{rollback: {index, epoch}}`, which runs as a build call.
#[derive(Deserialize)]
struct RollbackEvent {
   index: String,
   epoch: u64,
}

pub struct BuildHost {
   durable: Arc<dyn BlobStore>,
   serving: Arc<dyn BlobStore>,
   invoker: Option<Arc<dyn TaskInvoker>>,
   queue: Option<Arc<dyn BuildQueue>>,
   max_tasks: usize,
   max_segment_units: Option<u64>,
   max_segment_bytes: Option<u64>,
   combine_deltas: bool,
   max_combined_bytes: Option<u64>,
   bundle_columns: bool,
   has_one_bucket: bool,
}

/// The index a commit record's key belongs to: the second path segment, when the third
/// is `commits`.
fn get_commit_index(key: &str) -> Option<String> {
   let mut segments = key.split('/');

   match (segments.next(), segments.next(), segments.next()) {
      (Some("changes"), Some(index), Some("commits")) if !index.is_empty() => Some(index.to_string()),
      _ => None,
   }
}

/// Log the metric of a record, and give the record for the log and the caller.
fn report(record: &BuildRecord) -> Value {
   log_name_failures("build", &record.index_id, &record.name_failures);
   serde_json::to_value(record).unwrap_or_default()
}

impl BuildHost {
   pub async fn new(settings: Settings) -> BuildHost {
      let client = make_s3_client(None).await;
      let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;

      let client_of_lambda = aws_sdk_lambda::Client::new(&config);
      let invoker =
         settings.task_function.map(|function| -> Arc<dyn TaskInvoker> { Arc::new(LambdaInvoker { client: client_of_lambda, function }) });

      let queue = settings
         .build_queue_url
         .map(|url| -> Arc<dyn BuildQueue> { Arc::new(SqsQueue { client: aws_sdk_sqs::Client::new(&config), url }) });

      BuildHost {
         durable: Arc::new(S3BlobStore::new(client.clone(), settings.durable_bucket)),
         serving: Arc::new(S3BlobStore::new(client, settings.serving_bucket)),
         invoker,
         queue,
         max_tasks: settings.max_tasks_in_flight,
         max_segment_units: settings.max_segment_units,
         max_segment_bytes: settings.max_segment_bytes,
         combine_deltas: settings.combine_deltas,
         max_combined_bytes: settings.max_combined_bytes,
         bundle_columns: settings.bundle_columns,
         has_one_bucket: settings.has_one_bucket,
      }
   }

   async fn list_indexes(&self, payload: &Value) -> Result<Vec<String>> {
      if let Some(index) = payload.get("index").and_then(Value::as_str) {
         return Ok(vec![index.to_string()]);
      }

      if let Some(indexes) = list_notified_indexes(payload, get_commit_index) {
         return Ok(indexes.into_iter().collect());
      }

      list_index_ids(&*self.durable, CHANGES_PREFIX).await
   }

   fn make_engine(&self, host: Arc<dyn BuilderHost>) -> Engine {
      Engine::new(EngineOptions {
         host: Some(host),
         rebuild_mode: Some(RebuildMode::Parallel),
         max_segment_units: self.max_segment_units,
         max_segment_bytes: self.max_segment_bytes,
         combine_deltas: self.combine_deltas,
         max_combined_bytes: self.max_combined_bytes,
         bundle_columns: self.bundle_columns,
         has_one_tier: self.has_one_bucket,
         ..EngineOptions::new(self.durable.clone(), self.serving.clone())
      })
   }

   pub async fn handle(&self, event: LambdaEvent<Value>) -> std::result::Result<Value, Diagnostic> {
      let time = event.context.deadline().duration_since(SystemTime::now()).unwrap_or_default();

      self.handle_for(event.payload, time).await
   }

   /// Handle an event in an invocation that has this time left.
   async fn handle_for(&self, payload: Value, time: Duration) -> std::result::Result<Value, Diagnostic> {
      let invocation = Invocation::new(self.invoker.clone(), self.max_tasks, Instant::now() + time);

      if let Some(rollback) = payload.get("rollback") {
         let request: RollbackEvent = serde_json::from_value(rollback.clone()).map_err(|err| {
            log_failure("rollback", None, &err);
            failure(format!("not a rollback request: {err}"))
         })?;
         let index = Some(request.index.as_str());
         let engine = self.make_engine(Arc::new(invocation));
         let record = engine.rollback(&request.index, request.epoch).await.map_err(log_and_fail("rollback", index))?;

         return Ok(report(&record));
      }

      let bodies = list_bodies(&payload);

      match &self.queue {
         Some(queue) => self.handle_with_queue(queue.as_ref(), bodies.unwrap_or_else(|| vec![payload]), invocation.without_waits()).await,
         None if bodies.is_some() => Err(log_and_fail("build", None)("the event is from a queue, and BUILD_QUEUE_URL is not set")),
         None => self.build_all(&payload, invocation).await,
      }
   }

   /// Build what each message asks for, and send what is left for later. An error fails the
   /// invocation, so that the queue gives the message again: to do a build twice is harmless.
   async fn handle_with_queue(
      &self,
      queue: &dyn BuildQueue,
      bodies: Vec<Value>,
      invocation: Invocation,
   ) -> std::result::Result<Value, Diagnostic> {
      let invocation = Arc::new(invocation);
      let engine = self.make_engine(invocation.clone());
      let mut requests = Vec::new();

      for body in bodies {
         if let Ok(request) = serde_json::from_value::<BuildRequest>(body.clone()) {
            requests.push(request);
         } else if let Some(indexes) = list_notified_indexes(&body, get_commit_index) {
            requests.extend(indexes.into_iter().map(|index| BuildRequest { index, round: 0 }));
         } else if body.get("Event").and_then(Value::as_str) != Some(S3_TEST_EVENT) {
            return self.send_sweep(queue, &engine).await;
         }
      }

      let mut records = Vec::new();
      let ended = self.build_requests(queue, &engine, &invocation, requests, &mut records).await;
      let records = Value::Array(records);

      // Also when it failed, because the epochs are committed.
      println!("{records}");
      ended.map(|()| records)
   }

   async fn build_requests(
      &self,
      queue: &dyn BuildQueue,
      engine: &Engine,
      invocation: &Invocation,
      requests: Vec<BuildRequest>,
      records: &mut Vec<Value>,
   ) -> std::result::Result<(), Diagnostic> {
      let mut requests = requests.into_iter();

      while let Some(request) = requests.next() {
         let index = Some(request.index.as_str());
         let mut built = Vec::new();
         let ended = engine.build_into(&request.index, &mut built).await;

         records.extend(built.iter().map(report));

         let next = match ended {
            Ok(()) => plan_next(&request, &built).map_err(log_and_fail("build", index))?,
            Err(err) if invocation.has_yielded() => {
               println!("{}", json!({ "yielded": request.index, "round": request.round, "reason": err.to_string() }));
               Some(plan_yield(&request, invocation.has_progress()).map_err(log_and_fail("build", index))?)
            }
            Err(err) => {
               log_failure("build", index, &err);
               return Err(failure(format!("build of {} failed: {err}", request.index)));
            }
         };

         // A yield ends the invocation, also when the build ended by itself because its job
         // went stale as the host yielded.
         if invocation.has_yielded() {
            let rest = requests.map(|request| Message { request, delay_seconds: 0 });

            return queue.send(next.into_iter().chain(rest).collect()).await.map_err(log_and_fail("build", index));
         }

         if let Some(next) = next {
            queue.send(vec![next]).await.map_err(log_and_fail("build", index))?;
         }
      }

      Ok(())
   }

   /// Send a message for each index that has work, or that cannot be looked at, so that its
   /// own message shows why.
   async fn send_sweep(&self, queue: &dyn BuildQueue, engine: &Engine) -> std::result::Result<Value, Diagnostic> {
      let indexes = list_index_ids(&*self.durable, CHANGES_PREFIX).await.map_err(log_and_fail("sweep", None))?;
      let messages: Vec<Message> = futures::stream::iter(indexes)
         .map(|index| async move {
            let has_work = engine.has_build_work(&index).await.unwrap_or(true);

            has_work.then_some(Message { request: BuildRequest { index, round: 0 }, delay_seconds: 0 })
         })
         .buffered(SWEEP_CONCURRENCY)
         .filter_map(|message| async move { message })
         .collect()
         .await;
      let sent = json!({ "sent": messages.len() });

      queue.send(messages).await.map_err(log_and_fail("sweep", None))?;
      println!("{sent}");
      Ok(sent)
   }

   async fn build_all(&self, payload: &Value, invocation: Invocation) -> std::result::Result<Value, Diagnostic> {
      let invocation = Arc::new(invocation);
      let engine = self.make_engine(invocation.clone());
      let indexes = self.list_indexes(payload).await.map_err(log_and_fail("sweep", None))?;
      let mut records = Vec::new();
      let mut errors = Vec::new();

      // An index that fails does not stop the others, or one index with a lasting fault
      // would keep every index after it from building in each sweep. The invocation still
      // fails at the end, so the event is retried and the failure is reported.
      for index in indexes {
         let mut built = Vec::new();
         let ended = engine.build_into(&index, &mut built).await;

         records.extend(built.iter().map(report));

         match ended {
            Ok(()) if invocation.has_yielded() => {
               println!("{}", Value::Array(records));
               return Err(diagnostic(YIELD_ERROR, format!("the host yielded during the build of {index}")));
            }
            Ok(()) => {}
            Err(err) if invocation.has_yielded() => {
               println!("{}", Value::Array(records));
               return Err(diagnostic(YIELD_ERROR, err));
            }
            Err(err) => {
               log_failure("build", Some(&index), &err);
               errors.push(format!("build of {index} failed: {err}"));
            }
         }
      }

      let records = Value::Array(records);

      println!("{records}");

      if !errors.is_empty() {
         return Err(failure(errors.join("; ")));
      }

      Ok(records)
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn wakes_only_the_indexes_of_commit_records() {
      let event = json!({ "Records": [
         { "s3": { "object": { "key": "changes/articles/commits/2Ia7Lk.json" } } },
         { "s3": { "object": { "key": "changes/articles/commits/2Ia7Lm.json" } } },
         { "s3": { "object": { "key": "changes/my%20index/commits/2Ia7Lk.json" } } },
         { "s3": { "object": { "key": "changes/notes/parts/2Ia7Lk/00001.jsonl" } } },
         { "s3": { "object": { "key": "indexes/notes/log/000000000001.json" } } },
      ] });
      let indexes: Vec<String> = list_notified_indexes(&event, get_commit_index).unwrap().into_iter().collect();

      assert_eq!(indexes, ["articles", "my index"]);
      assert!(list_notified_indexes(&json!({ "index": "articles" }), get_commit_index).is_none());
   }

   mod queue {
      use std::collections::VecDeque;
      use std::sync::Mutex;

      use async_trait::async_trait;
      use quarry::build::builder::read_newest_epoch;
      use quarry::build::rebuild_job::RebuildTask;
      use quarry::errors::QuarryError;
      use quarry::producer::producer::{IndexState, Producer};
      use quarry::schema::index_schema::parse_index_schema;
      use quarry::storage::create_with_confirmation::create_with_confirmation;
      use quarry::testing::counting_blob_store::CountingBlobStore;
      use quarry::testing::memory_blob_store::MemoryBlobStore;

      use super::*;
      use crate::invocation::Invoked;
      use crate::testing::{assert_name_failure, take_lines, BrokenStore, ForgetfulStore, NamelessStore};

      const MINUTE: Duration = Duration::from_secs(60);

      #[derive(Default)]
      struct FakeQueue {
         messages: Mutex<VecDeque<Message>>,
      }

      impl FakeQueue {
         fn take(&self) -> Vec<Message> {
            self.messages.lock().unwrap().drain(..).collect()
         }
      }

      #[async_trait]
      impl BuildQueue for FakeQueue {
         async fn send(&self, messages: Vec<Message>) -> Result<()> {
            self.messages.lock().unwrap().extend(messages);
            Ok(())
         }
      }

      /// Runs each task as the task function does, or has no free worker. A task of the
      /// `racing` index finds a different builder's commit of the epoch of the task's job,
      /// and then no free worker.
      struct FakeWorkers {
         store: Arc<MemoryBlobStore>,
         is_busy: std::sync::atomic::AtomicBool,
         racing: Mutex<Option<String>>,
      }

      #[async_trait]
      impl TaskInvoker for FakeWorkers {
         async fn invoke(&self, payload: Vec<u8>) -> Invoked {
            if self.is_busy.load(std::sync::atomic::Ordering::SeqCst) {
               return Invoked::Throttled;
            }

            let task: RebuildTask = serde_json::from_slice(&payload).unwrap();

            if self.racing.lock().unwrap().as_deref() == Some(task.index_id.as_str()) {
               let key = format!("indexes/{}/log/{:012}.json", task.index_id, task.parent_epoch + 1);

               create_with_confirmation(&*self.store, &key, b"{}".to_vec().into()).await.unwrap();
               return Invoked::Throttled;
            }

            let options = EngineOptions { max_segment_units: Some(5), ..EngineOptions::with_one_tier(self.store.clone()) };
            let run = tokio::task::spawn_blocking(move || {
               let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();

               runtime.block_on(Engine::new(options).run_rebuild_task(task))
            });

            run.await.unwrap().unwrap();
            Invoked::Done
         }
      }

      struct Harness {
         store: Arc<MemoryBlobStore>,
         workers: Arc<FakeWorkers>,
         queue: Arc<FakeQueue>,
         host: BuildHost,
      }

      impl Harness {
         fn new() -> Harness {
            let store = Arc::new(MemoryBlobStore::new());
            let workers = Arc::new(FakeWorkers { store: store.clone(), is_busy: Default::default(), racing: Default::default() });
            let queue = Arc::new(FakeQueue::default());
            let host = BuildHost {
               durable: store.clone(),
               serving: store.clone(),
               invoker: Some(workers.clone()),
               queue: Some(queue.clone()),
               max_tasks: 4,
               max_segment_units: Some(5),
               max_segment_bytes: None,
               combine_deltas: false,
               max_combined_bytes: None,
               bundle_columns: false,
               has_one_bucket: true,
            };

            Harness { store, workers, queue, host }
         }

         async fn load(&self, index: &str, documents: usize) {
            let schema = parse_index_schema(json!({
               "fields": {
                  "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0 } } },
                  "tag": { "kind": "keyword", "fast": true },
               },
            }))
            .unwrap();
            let mut replace = Producer::new(self.store.clone()).begin_replace(index, Some(schema), None).await.unwrap();

            for id in 0..documents {
               replace.upsert_value(&json!({ "id": format!("d{id}"), "fields": { "title": { "exact": [ "harbor" ] } } }), None).unwrap();
            }
            replace.commit().await.unwrap();
         }

         /// Build the index, then give it a transaction whose epoch another builder claims.
         async fn load_claimed(&self, index: &str) {
            self.load(index, 1).await;
            self.handle(json!({ "index": index }), 15 * MINUTE).await;

            let mut change = Producer::new(self.store.clone()).begin(index).await.unwrap();

            change.upsert_value(&json!({ "id": "new", "fields": { "title": { "exact": [ "ferry" ] } } }), None).unwrap();
            change.commit().await.unwrap();

            let key = format!("indexes/{index}/claims/000000000002-000.json");
            let claim = br#"{ "builder": "other", "nonce": "00", "kind": "delta" }"#;

            create_with_confirmation(&*self.store, &key, claim.to_vec().into()).await.unwrap();
         }

         async fn get_state(&self, index: &str) -> IndexState {
            Producer::new(self.store.clone()).index_status(index, None).await.unwrap().state
         }

         /// Handle one message, as Lambda gives it to the function.
         async fn handle(&self, body: Value, time: Duration) -> Vec<Message> {
            let event = json!({ "Records": [ { "eventSource": "aws:sqs", "body": body.to_string() } ] });

            self.host.handle_for(event, time).await.unwrap();
            self.queue.take()
         }
      }

      #[tokio::test]
      async fn a_long_rebuild_ends_with_no_workflow() {
         let harness = Harness::new();

         harness.load("news", 22).await;

         // An S3 notification starts it. In each invocation, the time covers one stage, and
         // never what follows it.
         let commit =
            json!({ "Records": [ { "eventSource": "aws:s3", "s3": { "object": { "key": "changes/news/commits/2Ia7Lk.json" } } } ] });
         let mut messages = harness.handle(commit, MINUTE).await;
         let mut rounds = 1;

         while let Some(message) = messages.pop() {
            assert!(messages.is_empty());
            assert_eq!(message, Message { request: BuildRequest { index: "news".to_string(), round: rounds }, delay_seconds: 0 });
            messages = harness.handle(serde_json::to_value(&message.request).unwrap(), MINUTE).await;
            rounds += 1;
         }

         // The scan, the statistics, the write of 5 slices, the commit, and a look for more.
         assert_eq!(rounds, 5);
         assert_eq!(harness.get_state("news").await, IndexState::Live);
      }

      #[tokio::test]
      async fn a_name_that_fails_is_a_metric_and_no_failure() {
         let mut harness = Harness::new();

         harness.host.durable = Arc::new(NamelessStore(harness.store.clone()));
         harness.host.queue = None;

         for event in [json!({ "index": "news" }), json!({ "index": "news" }), json!({ "rollback": { "index": "news", "epoch": 1 } })] {
            harness.load("news", 2).await;
            harness.host.handle_for(event, 15 * MINUTE).await.unwrap();
            assert_name_failure("build", "news");
         }
         assert_eq!(read_newest_epoch(&*harness.store, "news").await.unwrap().map(|newest| newest.epoch), Some(3));
      }

      #[tokio::test]
      async fn a_build_that_yields_gives_the_records_of_the_epochs_that_it_committed() {
         let harness = Harness::new();
         let mut body = json!({ "index": "news" });
         let mut committed = Vec::new();

         harness.load("news", 22).await;

         loop {
            let event = json!({ "Records": [ { "eventSource": "aws:sqs", "body": body.to_string() } ] });
            let records = harness.host.handle_for(event, MINUTE).await.unwrap();

            committed.extend(records.as_array().unwrap().iter().filter(|record| record["outcome"] == "committed").cloned());

            let Some(next) = harness.queue.take().pop() else {
               break;
            };

            body = serde_json::to_value(&next.request).unwrap();
         }

         assert_eq!(committed.len(), 1, "{committed:?}");
         assert_eq!(committed[0]["epoch"], 1);
      }

      #[tokio::test]
      async fn bundles_columns_only_when_the_option_is_on() {
         for is_bundling in [false, true] {
            let mut harness = Harness::new();

            harness.host.bundle_columns = is_bundling;
            harness.load("news", 1).await;
            harness.handle(json!({ "index": "news" }), 15 * MINUTE).await;

            let mut change = Producer::new(harness.store.clone()).begin("news").await.unwrap();

            // Prevents the merge, which a base this small starts after any delta.
            change.set_settings(&[("mergeDeltaBytesRatio".to_string(), 2.0)].into_iter().collect()).unwrap();
            change.upsert_value(&json!({ "id": "x", "fields": { "title": { "exact": [ "ferry" ] } } }), None).unwrap();
            change.commit().await.unwrap();
            harness.host.handle_for(json!({ "index": "news" }), 15 * MINUTE).await.unwrap();

            let snapshot = read_newest_epoch(harness.store.as_ref(), "news").await.unwrap().unwrap();
            let delta = snapshot.manifest.segments.last().unwrap();

            assert!(!delta.fast.is_empty());
            assert_eq!(delta.objects.keys().any(|key| key.starts_with("fast/")), !is_bundling);
         }
      }

      #[tokio::test]
      async fn combines_deltas_only_when_the_option_is_on() {
         for is_combining in [false, true] {
            let mut harness = Harness::new();

            harness.host.combine_deltas = is_combining;
            harness.load("news", 1).await;
            harness.handle(json!({ "index": "news" }), 15 * MINUTE).await;

            let mut combined = Vec::new();

            for id in ["x", "y"] {
               let mut change = Producer::new(harness.store.clone()).begin("news").await.unwrap();

               // Prevents the merge, which a base this small starts after any delta.
               change.set_settings(&[("mergeDeltaBytesRatio".to_string(), 2.0)].into_iter().collect()).unwrap();
               change.upsert_value(&json!({ "id": id, "fields": { "title": { "exact": [ "ferry" ] } } }), None).unwrap();
               change.commit().await.unwrap();

               let records = harness.host.handle_for(json!({ "index": "news" }), 15 * MINUTE).await.unwrap();

               combined.push(records[0]["combined"]["segments"].clone());
            }

            assert_eq!(combined, [Value::Null, if is_combining { json!(1) } else { Value::Null }]);
         }
      }

      #[tokio::test(start_paused = true)]
      async fn with_every_worker_busy_the_build_comes_back_later_and_counts_no_round() {
         let harness = Harness::new();

         harness.load("news", 1).await;
         harness.workers.is_busy.store(true, std::sync::atomic::Ordering::SeqCst);

         let sent = harness.handle(json!({ "index": "news", "round": 7 }), 15 * MINUTE).await;

         assert_eq!(sent, [Message { request: BuildRequest { index: "news".to_string(), round: 7 }, delay_seconds: 60 }]);
      }

      /// A job that goes stale as the host yields: the yield still ends the invocation.
      #[tokio::test(start_paused = true)]
      async fn a_yield_whose_job_went_stale_sends_the_batch_again_and_builds_no_more() {
         let harness = Harness::new();
         let message = |index: &str| Message { request: BuildRequest { index: index.to_string(), round: 0 }, delay_seconds: 0 };
         let bodies = [json!({ "index": "news" }), json!({ "index": "other" })];
         let event = json!({ "Records": bodies.map(|body| json!({ "eventSource": "aws:sqs", "body": body.to_string() })) });

         harness.load("news", 22).await;
         harness.load("other", 1).await;
         *harness.workers.racing.lock().unwrap() = Some("news".to_string());

         let records = harness.host.handle_for(event, 15 * MINUTE).await.unwrap();

         assert_eq!(records.as_array().unwrap().iter().map(|record| &record["outcome"]).collect::<Vec<_>>(), [&json!("commitLost")]);
         assert_eq!(harness.queue.take(), [message("news"), message("other")]);
      }

      #[tokio::test(start_paused = true)]
      async fn a_sweep_ends_as_a_yield_when_the_job_of_the_yield_went_stale() {
         let harness = Harness::new();

         harness.load("news", 22).await;
         harness.load("other", 1).await;
         *harness.workers.racing.lock().unwrap() = Some("news".to_string());

         let without = BuildHost { queue: None, ..harness.host };
         let error = without.handle_for(json!({}), 15 * MINUTE).await.unwrap_err();

         assert_eq!(error.error_type, YIELD_ERROR);
         assert!(harness.store.head("indexes/other/log/000000000001.json").await.unwrap().is_none());
      }

      #[tokio::test]
      async fn comes_back_when_the_lease_of_another_builder_ends() {
         let harness = Harness::new();

         harness.load_claimed("news").await;

         // The lease of a delta is 600 and 300 seconds, which is also the longest delay.
         let sent = harness.handle(json!({ "index": "news" }), 15 * MINUTE).await;

         assert_eq!(sent.len(), 1);
         assert!((880..=900).contains(&sent[0].delay_seconds), "{sent:?}");
      }

      #[tokio::test]
      async fn a_sweep_sends_a_message_for_each_index_with_work_and_builds_none() {
         let harness = Harness::new();

         harness.load("done", 1).await;
         harness.handle(json!({ "index": "done" }), 15 * MINUTE).await;
         harness.load("books", 1).await;
         harness.load("news", 1).await;

         let sweep = harness.host.handle_for(json!({ "detail-type": "Scheduled Event" }), 15 * MINUTE).await.unwrap();

         assert_eq!(sweep, json!({ "sent": 2 }));
         assert_eq!(harness.queue.take().into_iter().map(|message| message.request.index).collect::<Vec<_>>(), ["books", "news"]);
         assert_eq!(harness.get_state("news").await, IndexState::Missing);
      }

      #[tokio::test]
      async fn a_notification_of_anything_but_a_commit_costs_nothing() {
         let harness = Harness::new();

         harness.load("news", 1).await;

         let counting = Arc::new(CountingBlobStore::new(harness.store.clone()));
         let host = BuildHost { durable: counting.clone(), serving: counting.clone(), ..harness.host };

         // The writers of a shared transaction, and a set of synonyms, write such objects.
         for key in [
            "changes/news/parts/2Ia7Lk/transaction.json",
            "changes/news/parts/2Ia7Lk/2Ia7Lm.json",
            "changes/news/synonyms/4f0a.json",
            "indexes/news/log/000000000001.json",
         ] {
            let body = json!({ "Records": [ { "eventSource": "aws:s3", "s3": { "object": { "key": key } } } ] });
            let event = json!({ "Records": [ { "eventSource": "aws:sqs", "body": body.to_string() } ] });

            assert_eq!(host.handle_for(event, MINUTE).await.unwrap(), json!([]), "{key}");
         }

         assert_eq!(counting.calls().len(), 0, "no request to storage");
         assert_eq!(harness.queue.take(), []);
      }

      struct BrokenQueue;

      #[async_trait]
      impl BuildQueue for BrokenQueue {
         async fn send(&self, _: Vec<Message>) -> Result<()> {
            Err(QuarryError::Other("no queue".to_string()))
         }
      }

      #[tokio::test]
      async fn a_failed_build_logs_its_index_and_its_error() {
         let harness = Harness::new();
         let direct = json!({ "index": "a/b" });
         let queued = json!({ "Records": [ { "eventSource": "aws:sqs", "body": direct.to_string() } ] });
         let from_queue = harness.host.handle_for(queued, MINUTE).await.unwrap_err();
         let without = BuildHost { queue: None, ..harness.host };
         let from_event = without.handle_for(direct, MINUTE).await.unwrap_err();

         let lines = [from_queue, from_event].map(|failed| {
            let error = failed.error_message.strip_prefix("build of a/b failed: ").unwrap();

            json!({ "failed": "build", "indexId": "a/b", "error": error })
         });

         assert_eq!(take_lines(), lines);
      }

      #[tokio::test]
      async fn a_build_whose_record_says_failed_is_logged() {
         let harness = Harness::new();

         harness.load("news", 1).await;

         let host = BuildHost { serving: Arc::new(ForgetfulStore), has_one_bucket: false, ..harness.host };
         let event = json!({ "Records": [ { "eventSource": "aws:sqs", "body": json!({ "index": "news" }).to_string() } ] });
         let failed = host.handle_for(event, 15 * MINUTE).await.unwrap_err();

         assert!(failed.error_message.contains("does not match the durable original"), "{}", failed.error_message);
         assert_eq!(take_lines(), [json!({ "failed": "build", "indexId": "news", "error": failed.error_message })]);
      }

      #[tokio::test]
      async fn a_build_with_too_many_rounds_is_logged() {
         let harness = Harness::new();

         harness.load("news", 22).await;

         let body = json!({ "index": "news", "round": 99 });
         let event = json!({ "Records": [ { "eventSource": "aws:sqs", "body": body.to_string() } ] });

         harness.host.handle_for(event, MINUTE).await.unwrap_err();
         assert_eq!(
            take_lines(),
            [json!({ "failed": "build", "indexId": "news", "error": "the build of news is not done after 100 rounds" })]
         );
      }

      #[tokio::test]
      async fn a_next_round_that_cannot_be_sent_is_logged() {
         let harness = Harness::new();

         harness.load_claimed("news").await;

         let host = BuildHost { queue: Some(Arc::new(BrokenQueue)), ..harness.host };
         let event = json!({ "Records": [ { "eventSource": "aws:sqs", "body": json!({ "index": "news" }).to_string() } ] });

         host.handle_for(event, 15 * MINUTE).await.unwrap_err();
         assert_eq!(take_lines(), [json!({ "failed": "build", "indexId": "news", "error": "no queue" })]);
      }

      #[tokio::test]
      async fn every_other_fault_of_the_build_host_is_logged_too() {
         let harness = Harness::new();

         harness.load("news", 22).await;

         let queued = |body: Value| json!({ "Records": [ { "eventSource": "aws:sqs", "body": body.to_string() } ] });
         let host = BuildHost { queue: Some(Arc::new(BrokenQueue)), ..harness.host };

         // The build yields, and cannot send what is left.
         host.handle_for(queued(json!({ "index": "news" })), MINUTE).await.unwrap_err();
         assert_eq!(take_lines(), [json!({ "failed": "build", "indexId": "news", "error": "no queue" })]);

         host.handle_for(json!({ "detail-type": "Scheduled Event" }), MINUTE).await.unwrap_err();
         assert_eq!(take_lines(), [json!({ "failed": "sweep", "error": "no queue" })]);

         host.handle_for(json!({ "rollback": { "index": "a/b", "epoch": 1 } }), MINUTE).await.unwrap_err();
         host.handle_for(json!({ "rollback": {} }), MINUTE).await.unwrap_err();

         let lines = take_lines();

         assert_eq!(lines.len(), 2, "{lines:?}");
         assert_eq!((&lines[0]["failed"], &lines[0]["indexId"]), (&json!("rollback"), &json!("a/b")));
         assert_eq!((&lines[1]["failed"], lines[1].get("indexId")), (&json!("rollback"), None));

         let without = BuildHost { queue: None, durable: Arc::new(BrokenStore), ..host };

         without.handle_for(queued(json!({ "index": "news" })), MINUTE).await.unwrap_err();
         without.handle_for(json!({}), MINUTE).await.unwrap_err();
         assert_eq!(
            take_lines(),
            [
               json!({ "failed": "build", "error": "the event is from a queue, and BUILD_QUEUE_URL is not set" }),
               json!({ "failed": "sweep", "error": "no store" }),
            ]
         );
      }

      #[tokio::test]
      async fn a_fault_fails_the_invocation_so_that_the_queue_tries_again() {
         let harness = Harness::new();
         let event = |body: Value| json!({ "Records": [ { "eventSource": "aws:sqs", "body": body.to_string() } ] });

         assert!(harness.host.handle_for(event(json!({ "index": "a/b" })), MINUTE).await.is_err(), "not an index ID");
         assert_eq!(harness.handle(json!({ "Service": "Amazon S3", "Event": "s3:TestEvent" }), MINUTE).await, []);

         let without = BuildHost { queue: None, ..harness.host };

         assert!(without.handle_for(event(json!({ "index": "news" })), MINUTE).await.is_err());
      }
   }
}
