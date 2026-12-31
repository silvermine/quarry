//! The mirror host: copies the newest epoch of an index to a bucket in another region
//! (docs/mirror.md#the-lambda-host). One function serves one target.
//!
//! The event is an S3 event notification of the source bucket, whose log entries name the
//! indexes; `{index}`; or anything else, such as a scheduled event, which mirrors every
//! index. A run over every index yields and continues as [`walk`](crate::walk) describes.
//! With `epochNames` in the event, it skips each index whose epoch names say that the target
//! has the newest epoch (docs/mirror.md#the-names-sweep).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lambda_runtime::{Diagnostic, Error, LambdaEvent};
use quarry::build::epoch_names::list_names;
use quarry::build::log::{get_epoch_from_log_key, get_key_index, list_index_ids, INDEXES_PREFIX};
use quarry::clock::{Clock, SystemClock};
use quarry::errors::{QuarryError, Result};
use quarry::ids::ksuid::SystemRandom;
use quarry::metrics::embedded::add_metrics;
use quarry::mirror::{mirror_index, MirrorOptions, MirrorOutcome, MirrorRecord};
use quarry::storage::blob_store::BlobStore;
use quarry::storage::s3_blob_store::S3BlobStore;
use quarry::storage::s3_client::make_s3_client;
use serde_json::{json, Map, Value};

use crate::walk::{finish, list_notified_indexes, parse_request, run_every, Cursor, Outcome, Request, Step, YIELD_ERROR};
use crate::{diagnostic, env_or, failure, get_metrics_namespace, log_and_fail, log_failure, log_name_failures, write_line};

/// The time kept back for the copies in flight to end, and for the log entry.
const STOP_RESERVE: Duration = Duration::from_secs(60);

/// The least time left at which the host still starts another index.
const START_RESERVE: Duration = Duration::from_secs(90);

pub struct MirrorHost {
   source: Arc<dyn BlobStore>,
   target: Arc<dyn BlobStore>,
   target_name: String,
   streams: usize,
   namespace: String,
}

/// The index that an object's key is a log entry of.
fn get_log_index(key: &str) -> Option<String> {
   get_epoch_from_log_key(key).and_then(|_| get_key_index(key)).map(str::to_string)
}

/// The epoch names of both buckets, by index.
struct BothNames {
   source: HashMap<String, Vec<u64>>,
   target: HashMap<String, Vec<u64>>,
}

impl BothNames {
   /// Whether the names say that the target has the newest epoch: it has one name, the
   /// highest of the source. A second name can be that of a copy that stopped.
   fn is_same(&self, index: &str) -> bool {
      let highest = self.source.get(index).and_then(|epochs| epochs.last());

      match self.target.get(index).map(Vec::as_slice) {
         Some([only]) => Some(only) == highest,
         _ => false,
      }
   }
}

async fn list_names_of(store: &dyn BlobStore, side: &str) -> Result<HashMap<String, Vec<u64>>> {
   list_names(store).await.map_err(|err| QuarryError::Other(format!("cannot list the epoch names of the {side}: {err}")))
}

fn to_millis(time: SystemTime) -> i64 {
   time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as i64)
}

impl MirrorHost {
   pub async fn from_env() -> std::result::Result<MirrorHost, Error> {
      let (source, target) = (std::env::var("SOURCE_BUCKET")?, std::env::var("TARGET_BUCKET")?);
      let region = std::env::var("TARGET_REGION").ok().filter(|region| !region.is_empty());

      Ok(MirrorHost {
         source: Arc::new(S3BlobStore::new(make_s3_client(None).await, source)),
         target: Arc::new(S3BlobStore::new(make_s3_client(region).await, target.clone())),
         target_name: target,
         streams: env_or("MIRROR_STREAMS", 16),
         namespace: get_metrics_namespace(),
      })
   }

   /// A record with its metrics, in the CloudWatch embedded metric format.
   fn to_log_line(&self, record: &MirrorRecord, timestamp: i64) -> Value {
      let mut metrics = vec![
         ("mirrorEpochsBehind", "Count", json!(record.source_epoch.saturating_sub(record.target_epoch_after))),
         ("mirrorBytesCopied", "Bytes", json!(record.bytes_copied)),
         ("mirrorFailures", "Count", json!(u8::from(record.outcome == MirrorOutcome::Failed))),
      ];

      metrics.extend(record.lag_seconds.map(|lag| ("mirrorLagSeconds", "Seconds", json!(lag))));

      let Ok(Value::Object(mut line)) = serde_json::to_value(record) else {
         return Value::Null;
      };

      line.insert("targetBucket".to_string(), json!(self.target_name));
      add_metrics(&mut line, &self.namespace, timestamp, &["targetBucket"], metrics);
      Value::Object(line)
   }

   /// The log line of a run that ended in an error, which has no record. Without it, an alarm
   /// on the metrics would not see a mirror that cannot reach one of its buckets.
   fn to_error_line(&self, index: Option<&str>, err: &QuarryError, timestamp: i64) -> Value {
      let fields = [("type", "mirror"), ("outcome", "error"), ("targetBucket", &self.target_name)];
      let mut line: Map<String, Value> = fields.into_iter().map(|(name, value)| (name.to_string(), json!(value))).collect();

      line.extend(index.map(|index| ("index".to_string(), json!(index))));
      line.insert("reason".to_string(), json!(err.to_string()));
      add_metrics(&mut line, &self.namespace, timestamp, &["targetBucket"], vec![("mirrorFailures", "Count", json!(1))]);
      Value::Object(line)
   }

   /// The log line of one invocation of a sweep. A names sweep logs no record of an index that
   /// it skips, so this line has the data point that says that the skipped indexes are not
   /// behind.
   fn to_sweep_line(&self, indexes: usize, skipped: Option<usize>, outcome: &Outcome, timestamp: i64) -> Value {
      let is_finished = json!(u8::from(!matches!(outcome, Outcome::Yielded(_))));
      let mut line = Map::from_iter([
         ("type".to_string(), json!("mirrorSweep")),
         ("targetBucket".to_string(), json!(self.target_name)),
         ("indexes".to_string(), json!(indexes)),
      ]);

      line.extend(skipped.map(|skipped| ("skipped".to_string(), json!(skipped))));

      let metrics = match skipped {
         Some(_) => vec![
            ("mirrorNamesSweeps", "Count", is_finished),
            ("mirrorEpochsBehind", "Count", json!(0)),
            ("mirrorFailures", "Count", json!(0)),
         ],
         None => vec![("mirrorFullSweeps", "Count", is_finished)],
      };

      add_metrics(&mut line, &self.namespace, timestamp, &["targetBucket"], metrics);
      Value::Object(line)
   }

   /// The indexes that a run after the cursor must look at, and how many it skips, when it
   /// is a names sweep.
   async fn list_indexes(&self, cursor: &Cursor) -> Result<(Vec<String>, Option<usize>)> {
      if !cursor.epoch_names {
         return Ok((list_index_ids(&*self.source, INDEXES_PREFIX).await?, None));
      }

      let (source, target) = futures::try_join!(list_names_of(&*self.source, "source"), list_names_of(&*self.target, "target"))?;
      let names = BothNames { source, target };
      let mut indexes = list_index_ids(&*self.source, INDEXES_PREFIX).await?;

      indexes.retain(|index| cursor.after.as_ref().is_none_or(|after| index > after));

      let (same, others): (Vec<String>, Vec<String>) = indexes.into_iter().partition(|index| names.is_same(index));

      Ok((others, Some(same.len())))
   }

   /// Mirrors one index until `deadline`, and logs the record.
   async fn mirror(&self, index: &str, deadline: SystemTime) -> Result<Step> {
      let options = MirrorOptions {
         source: &*self.source,
         target: &*self.target,
         clock: &SystemClock,
         random: &SystemRandom,
         streams: self.streams,
         deadline_millis: Some(to_millis(deadline - STOP_RESERVE)),
      };
      let record = match mirror_index(index, &options).await {
         Ok(record) => record,
         Err(err) => {
            println!("{}", self.to_error_line(Some(index), &err, SystemClock.now()));
            return Err(err);
         }
      };

      println!("{}", self.to_log_line(&record, SystemClock.now()));
      log_name_failures("mirror", index, &record.name_failures);

      let value = serde_json::to_value(&record).unwrap_or_default();

      match record.outcome {
         MirrorOutcome::UpToDate | MirrorOutcome::Copied => Ok(Step::Done(value)),
         MirrorOutcome::InProgress => Ok(Step::OutOfTime(value)),
         MirrorOutcome::Retry => Ok(Step::Later(value)),
         MirrorOutcome::Failed => Err(QuarryError::Other(record.reason.unwrap_or_else(|| "the mirror failed".to_string()))),
      }
   }

   /// Mirrors the indexes that an event names. Each is tried; the first that must run again
   /// makes the invocation yield, and the platform repeats the event.
   async fn mirror_named(&self, indexes: Vec<String>, deadline: SystemTime) -> std::result::Result<Value, Diagnostic> {
      let mut records = Vec::new();
      let mut errors = Vec::new();
      let mut unfinished = None;

      for index in indexes {
         match self.mirror(&index, deadline).await {
            Ok(Step::Done(record)) => records.push(record),
            Ok(Step::OutOfTime(_) | Step::Later(_)) => unfinished = unfinished.or(Some(index)),
            Err(err) => {
               log_failure("mirror", Some(&index), &err);
               errors.push(format!("mirror of {index} failed: {err}"));
            }
         }
      }

      if !errors.is_empty() {
         return Err(failure(errors.join("; ")));
      }

      match unfinished {
         Some(index) => Err(diagnostic(YIELD_ERROR, json!({ "index": index }))),
         None => Ok(Value::Array(records)),
      }
   }

   async fn mirror_every(&self, request: Request, deadline: SystemTime) -> std::result::Result<Value, Diagnostic> {
      let cursor = match request {
         Request::One(index) => return self.mirror_named(vec![index], deadline).await,
         Request::Every(cursor) => cursor,
      };
      let is_short = || deadline.duration_since(SystemTime::now()).unwrap_or_default() < START_RESERVE;
      let (indexes, skipped) = self.list_indexes(&cursor).await.map_err(|err| {
         write_line(self.to_error_line(None, &err, SystemClock.now()));
         log_and_fail("mirror", None)(err)
      })?;
      let work = |index: String| async move { self.mirror(&index, deadline).await };
      let (records, outcome) = run_every("mirror", indexes, cursor, is_short, work).await;

      write_line(self.to_sweep_line(records.len(), skipped, &outcome, SystemClock.now()));

      let mut summary = finish(&records, outcome, "the mirror", "bytesCopied")?;

      if let Some(skipped) = skipped {
         summary["skipped"] = json!(skipped);
      }

      Ok(summary)
   }

   pub async fn handle(&self, event: LambdaEvent<Value>) -> std::result::Result<Value, Diagnostic> {
      let deadline = event.context.deadline();

      match list_notified_indexes(&event.payload, get_log_index) {
         Some(indexes) => self.mirror_named(indexes.into_iter().collect(), deadline).await,
         None => self.mirror_every(parse_request(&event.payload), deadline).await,
      }
   }
}

#[cfg(test)]
mod tests {
   use std::sync::Mutex;

   use async_trait::async_trait;
   use bytes::Bytes;
   use lambda_runtime::Context;
   use quarry::build::epoch_names::{create_name, delete_name, NAMES_PREFIX};
   use quarry::build::log::{get_newest_epoch, write_log_entry, NewEntry};
   use quarry::engine::{Engine, EngineOptions};
   use quarry::producer::producer::Producer;
   use quarry::schema::index_schema::parse_index_schema;
   use quarry::storage::blob_store::{BlobMetadata, ByteRange, ListOptions, ListResult, PutResult};
   use quarry::storage::create_with_confirmation::create_with_confirmation;
   use quarry::testing::counting_blob_store::{CountingBlobStore, StoreOperation};
   use quarry::testing::memory_blob_store::MemoryBlobStore;

   use super::*;
   use crate::testing::{assert_name_failure, take_lines, BrokenStore, NamelessStore};

   /// Commits one epoch.
   async fn commit(source: &Arc<dyn BlobStore>, index: &str) {
      let schema = parse_index_schema(json!({ "fields": { "tag": { "kind": "keyword" } } })).unwrap();
      let mut transaction = Producer::new(source.clone()).begin_replace(index, Some(schema), Some(1)).await.unwrap();

      transaction.upsert_value(&json!({ "id": "a", "fields": { "tag": [ "x" ] } }), Some(1)).unwrap();
      transaction.commit().await.unwrap();
      Engine::new(EngineOptions::with_one_tier(source.clone())).build(index).await.unwrap();
   }

   /// A host whose source has one epoch of each index.
   async fn make_host(indexes: &[&str]) -> MirrorHost {
      let source: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());

      for index in indexes {
         commit(&source, index).await;
      }

      MirrorHost {
         source,
         target: Arc::new(MemoryBlobStore::new()),
         target_name: "target".to_string(),
         streams: 4,
         namespace: "Test".to_string(),
      }
   }

   fn in_seconds(seconds: u64) -> SystemTime {
      SystemTime::now() + Duration::from_secs(seconds)
   }

   #[test]
   fn finds_the_indexes_of_log_entries() {
      let event = json!({ "Records": [
         { "s3": { "object": { "key": "indexes/articles/log/000000000002.json" } } },
         { "s3": { "object": { "key": "indexes/articles/state/2Ia7Lk.json" } } },
         { "s3": { "object": { "key": "changes/notes/commits/2Ia7Lk.json" } } },
      ] });

      assert_eq!(list_notified_indexes(&event, get_log_index).unwrap().into_iter().collect::<Vec<_>>(), ["articles"]);
   }

   #[tokio::test]
   async fn mirrors_every_index_and_then_finds_nothing_to_do() {
      let host = make_host(&["articles", "notes"]).await;

      let copied = host.mirror_every(Request::Every(Cursor::default()), in_seconds(900)).await.unwrap();
      let again = host.mirror_every(Request::Every(Cursor::default()), in_seconds(900)).await.unwrap();

      assert_eq!(copied["indexes"], 2);
      assert!(copied["bytesCopied"].as_u64().unwrap() > 0, "{copied}");
      assert_eq!(again, json!({ "indexes": 2, "bytesCopied": 0 }));
   }

   #[tokio::test]
   async fn yields_the_event_that_continues_when_the_time_runs_out() {
      let host = make_host(&["articles", "notes"]).await;

      // Less than the reserve is left, so the first index stops before its first copy.
      let every = host.mirror_every(Request::Every(Cursor::default()), in_seconds(10)).await.unwrap_err();

      assert_eq!((every.error_type.as_str(), every.error_message.as_str()), (YIELD_ERROR, "{}"));

      let one = host.mirror_named(vec!["notes".to_string()], in_seconds(10)).await.unwrap_err();

      assert_eq!((one.error_type.as_str(), one.error_message.as_str()), (YIELD_ERROR, r#"{"index":"notes"}"#));
   }

   #[tokio::test]
   async fn logs_one_failure_line_for_an_index_that_fails() {
      let host = MirrorHost { target: Arc::new(BrokenStore), ..make_host(&["articles"]).await };
      let line = json!({ "failed": "mirror", "indexId": "articles", "error": "no store" });

      for request in [Request::One("articles".to_string()), Request::Every(Cursor::default())] {
         host.mirror_every(request, in_seconds(900)).await.unwrap_err();

         let failures: Vec<Value> = take_lines().into_iter().filter(|line| line["type"] != "mirrorSweep").collect();

         assert_eq!(failures, std::slice::from_ref(&line));
      }
   }

   #[tokio::test]
   async fn a_name_that_fails_is_a_metric_and_no_failure() {
      let target = Arc::new(NamelessStore(Arc::new(MemoryBlobStore::new())));
      let host = MirrorHost { target, ..make_host(&["articles"]).await };

      host.mirror_named(vec!["articles".to_string()], in_seconds(900)).await.unwrap();
      assert_name_failure("mirror", "articles");
   }

   #[tokio::test]
   async fn logs_why_the_indexes_cannot_be_listed() {
      let host = MirrorHost { source: Arc::new(BrokenStore), ..make_host(&[]).await };

      host.mirror_every(Request::Every(Cursor::default()), in_seconds(900)).await.unwrap_err();

      let lines = take_lines();

      assert_eq!((lines.len(), &lines[0]["mirrorFailures"], &lines[0]["reason"]), (2, &json!(1), &json!("no store")));
      assert_eq!(lines[1], json!({ "failed": "mirror", "error": "no store" }));
   }

   #[tokio::test]
   async fn logs_metrics_that_the_record_has() {
      let host = make_host(&["articles"]).await;
      let options = MirrorOptions {
         source: &*host.source,
         target: &*host.target,
         clock: &SystemClock,
         random: &SystemRandom,
         streams: 1,
         deadline_millis: None,
      };
      let line = host.to_log_line(&mirror_index("articles", &options).await.unwrap(), 7);
      let directive = &line["_aws"]["CloudWatchMetrics"][0];
      let names: Vec<&str> = directive["Metrics"].as_array().unwrap().iter().map(|metric| metric["Name"].as_str().unwrap()).collect();

      assert_eq!(names, ["mirrorEpochsBehind", "mirrorBytesCopied", "mirrorFailures", "mirrorLagSeconds"]);
      assert!(names.iter().all(|name| line[name].is_number()));
      let error = host.to_error_line(Some("articles"), &QuarryError::Other("no access".to_string()), 7);

      assert_eq!((&error["mirrorFailures"], &error["targetBucket"], &error["outcome"]), (&json!(1), &json!("target"), &json!("error")));
      assert_eq!((&line["targetBucket"], &line["mirrorEpochsBehind"], &line["type"]), (&json!("target"), &json!(0), &json!("mirror")));
   }

   /// What an invocation with this event and this time returns.
   async fn invoke(host: &MirrorHost, event: Value, seconds: u64) -> std::result::Result<Value, Diagnostic> {
      let mut context = Context::default();

      context.deadline = to_millis(in_seconds(seconds)) as u64;
      host.handle(LambdaEvent::new(event, context)).await
   }

   async fn sweep_names(host: &MirrorHost) -> Value {
      invoke(host, json!({ "epochNames": true }), 900).await.unwrap()
   }

   async fn sweep_all(host: &MirrorHost) -> Value {
      invoke(host, json!({}), 900).await.unwrap()
   }

   /// The newest epochs of an index in the source and in the target.
   async fn get_epochs(host: &MirrorHost, index: &str) -> (Option<u64>, Option<u64>) {
      (get_newest_epoch(&*host.source, index).await.unwrap(), get_newest_epoch(&*host.target, index).await.unwrap())
   }

   /// The metrics of the one line about a sweep that the host logged since the last call.
   fn take_sweep_metrics() -> Value {
      let lines: Vec<Value> = take_lines().into_iter().filter(|line| line["type"] == "mirrorSweep").collect();
      let [line] = lines.as_slice() else {
         panic!("not one line: {lines:?}");
      };
      let directive = &line["_aws"]["CloudWatchMetrics"][0];

      assert_eq!((&directive["Dimensions"], &line["targetBucket"]), (&json!([["targetBucket"]]), &json!("target")));

      let names = directive["Metrics"].as_array().unwrap().iter().map(|metric| metric["Name"].as_str().unwrap());

      names.map(|name| (name.to_string(), line[name].clone())).collect()
   }

   #[test]
   fn takes_an_index_for_the_same_only_when_the_target_has_the_highest_name_alone() {
      let to_map = |epochs: &[u64]| match epochs {
         [] => HashMap::new(),
         _ => HashMap::from([("a".to_string(), epochs.to_vec())]),
      };

      for (source, target, is_same) in [
         (vec![5], vec![5], true),
         (vec![4, 5], vec![5], true),
         (vec![5], vec![4], false),
         (vec![5], vec![6], false),
         (vec![5], vec![4, 5], false),
         (vec![5], vec![5, 6], false),
         (vec![4, 5], vec![4], false),
         (vec![5], vec![], false),
         (vec![], vec![5], false),
         (vec![], vec![], false),
      ] {
         let names = BothNames { source: to_map(&source), target: to_map(&target) };

         assert_eq!(names.is_same("a"), is_same, "source {source:?}, target {target:?}");
      }
   }

   #[tokio::test]
   async fn a_names_sweep_looks_only_at_the_indexes_that_can_need_it() {
      let host = make_host(&["articles", "books", "notes"]).await;

      assert_eq!(sweep_names(&host).await["indexes"], 3, "the target has no name yet");
      assert_eq!(sweep_names(&host).await, json!({ "indexes": 0, "skipped": 3, "bytesCopied": 0 }));

      commit(&host.source, "books").await;

      let summary = sweep_names(&host).await;

      assert_eq!((&summary["indexes"], &summary["skipped"]), (&json!(1), &json!(2)));
      assert!(summary["bytesCopied"].as_u64().unwrap() > 0);
      assert_eq!(get_epochs(&host, "books").await, (Some(2), Some(2)));
   }

   #[tokio::test]
   async fn only_an_event_that_asks_for_the_names_reads_them() {
      let mut host = make_host(&["articles"]).await;

      sweep_all(&host).await;

      let calls = Arc::new(CountingBlobStore::new(host.source.clone()));

      host.source = calls.clone();
      for event in [json!({}), json!({ "epochNames": false }), json!({ "source": "aws.events" })] {
         assert_eq!(invoke(&host, event, 900).await.unwrap(), json!({ "indexes": 1, "bytesCopied": 0 }));
      }

      let one = invoke(&host, json!({ "index": "articles", "epochNames": true }), 900).await.unwrap();
      let key = "indexes/articles/log/000000000001.json";
      let notified = invoke(&host, json!({ "Records": [ { "s3": { "object": { "key": key } } } ] }), 900).await.unwrap();

      for records in [one, notified] {
         assert_eq!((&records[0]["index"], &records[0]["outcome"]), (&json!("articles"), &json!("upToDate")));
      }
      assert!(!calls.calls().iter().any(|call| call.key.starts_with(NAMES_PREFIX)));
   }

   /// The source has the name of epoch 1 and the log entry of epoch 2, as when the name of
   /// epoch 2 failed, or a writer that does not know the names committed it.
   #[tokio::test]
   async fn a_names_sweep_misses_an_epoch_without_a_name_and_a_full_sweep_finds_it() {
      let host = make_host(&["articles"]).await;

      sweep_all(&host).await;
      commit(&host.source, "articles").await;
      delete_name(&*host.source, "articles", 2).await.unwrap();
      create_name(&*host.source, "articles", 1).await.unwrap();

      assert_eq!(sweep_names(&host).await["skipped"], 1);
      assert_eq!(get_epochs(&host, "articles").await, (Some(2), Some(1)));
      assert_eq!(sweep_all(&host).await["indexes"], 1);
      assert_eq!(get_epochs(&host, "articles").await, (Some(2), Some(2)));
   }

   /// As when the first copy of an index stopped between the name and the log entry.
   #[tokio::test]
   async fn a_names_sweep_misses_a_target_name_without_an_epoch_and_a_full_sweep_repairs_it() {
      let host = make_host(&["articles"]).await;

      create_name(&*host.target, "articles", 1).await.unwrap();

      assert_eq!(sweep_names(&host).await["skipped"], 1);
      assert_eq!(get_epochs(&host, "articles").await, (Some(1), None));
      sweep_all(&host).await;
      assert_eq!(get_epochs(&host, "articles").await, (Some(1), Some(1)));
   }

   /// A copy of a later epoch that stopped there leaves two names, so it needs no full sweep.
   #[tokio::test]
   async fn a_names_sweep_finishes_a_later_copy_that_stopped_after_the_name() {
      let host = make_host(&["articles"]).await;

      sweep_all(&host).await;
      commit(&host.source, "articles").await;
      create_name(&*host.target, "articles", 2).await.unwrap();

      assert_eq!(sweep_names(&host).await["indexes"], 1);
      assert_eq!(get_epochs(&host, "articles").await, (Some(2), Some(2)));
      assert_eq!(sweep_names(&host).await["skipped"], 1);
   }

   /// The epoch before has no name, as from a mirror of version 0.12.0.
   #[tokio::test]
   async fn garbage_collection_in_the_target_shows_a_later_copy_that_stopped() {
      let host = make_host(&["articles"]).await;

      sweep_all(&host).await;
      commit(&host.source, "articles").await;
      delete_name(&*host.target, "articles", 1).await.unwrap();
      create_name(&*host.target, "articles", 2).await.unwrap();
      assert_eq!(sweep_names(&host).await["skipped"], 1);

      Engine::new(EngineOptions::with_one_tier(host.target.clone())).gc("articles").await.unwrap();
      assert_eq!(sweep_names(&host).await["indexes"], 1);
      assert_eq!(get_epochs(&host, "articles").await, (Some(2), Some(2)));
   }

   /// As when a builder is about to commit, or stopped before its log entry.
   #[tokio::test]
   async fn a_source_name_without_an_epoch_only_makes_the_sweep_look() {
      let host = make_host(&["articles"]).await;

      sweep_all(&host).await;
      create_name(&*host.source, "articles", 2).await.unwrap();

      for _ in 0..2 {
         assert_eq!(sweep_names(&host).await, json!({ "indexes": 1, "skipped": 0, "bytesCopied": 0 }));
      }
      assert_eq!(get_epochs(&host, "articles").await, (Some(1), Some(1)));
   }

   /// A store whose next listing of the names starts with a page from before a change.
   struct EarlierPage {
      inner: Arc<dyn BlobStore>,
      page: Mutex<Option<ListResult>>,
   }

   impl EarlierPage {
      /// `is_last` tells whether the page is the complete listing.
      async fn take(inner: &Arc<dyn BlobStore>, is_last: bool) -> EarlierPage {
         let mut page = inner.list(NAMES_PREFIX, ListOptions::default()).await.unwrap();

         page.truncated = !is_last;
         page.next_start_after = page.entries.last().map(|entry| entry.key.clone());
         EarlierPage { inner: inner.clone(), page: Mutex::new(Some(page)) }
      }
   }

   #[async_trait]
   impl BlobStore for EarlierPage {
      async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
         self.inner.get(key, range).await
      }

      async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
         self.inner.head(key).await
      }

      async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
         let earlier = if prefix == NAMES_PREFIX { self.page.lock().unwrap().take() } else { None };

         match earlier {
            Some(page) => Ok(page),
            None => self.inner.list(prefix, options).await,
         }
      }

      async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
         self.inner.put_if_absent(key, body, crc64nvme).await
      }

      async fn delete(&self, key: &str) -> Result<()> {
         self.inner.delete(key).await
      }
   }

   #[tokio::test]
   async fn a_commit_while_the_names_are_listed_waits_at_most_for_the_next_sweep() {
      // A listing that ended before the commit does not have it. One with a later page does.
      for (is_last, newest) in [(true, 1), (false, 2)] {
         let mut host = make_host(&["articles"]).await;

         sweep_all(&host).await;

         let earlier = EarlierPage::take(&host.source, is_last).await;

         commit(&host.source, "articles").await;
         host.source = Arc::new(earlier);
         sweep_names(&host).await;
         assert_eq!(get_epochs(&host, "articles").await, (Some(2), Some(newest)));
         sweep_names(&host).await;
         assert_eq!(get_epochs(&host, "articles").await, (Some(2), Some(2)));
      }
   }

   #[tokio::test]
   async fn a_copy_by_another_run_while_the_names_are_listed_only_makes_the_sweep_look() {
      for is_last in [true, false] {
         let mut host = make_host(&["articles"]).await;

         sweep_all(&host).await;
         commit(&host.source, "articles").await;

         let earlier = EarlierPage::take(&host.target, is_last).await;

         invoke(&host, json!({ "index": "articles" }), 900).await.unwrap();
         host.target = Arc::new(earlier);
         assert_eq!(sweep_names(&host).await, json!({ "indexes": 1, "skipped": 0, "bytesCopied": 0 }));
         assert_eq!(sweep_names(&host).await["skipped"], 1);
      }
   }

   /// Version 0.12.0 writes the same objects, without the names.
   #[tokio::test]
   async fn a_names_sweep_looks_at_every_index_of_a_writer_without_names() {
      for (is_source_old, is_target_old) in [(true, false), (false, true), (true, true)] {
         let host = make_host(&["articles", "books"]).await;

         sweep_all(&host).await;
         commit(&host.source, "books").await;
         for (index, epoch) in [("articles", 1), ("books", 2)] {
            if is_source_old {
               delete_name(&*host.source, index, epoch).await.unwrap();
            }
            if is_target_old {
               delete_name(&*host.target, index, 1).await.unwrap();
            }
         }

         let summary = sweep_names(&host).await;

         assert_eq!((&summary["indexes"], &summary["skipped"]), (&json!(2), &json!(0)));
         assert_eq!(get_epochs(&host, "books").await, (Some(2), Some(2)));
      }
   }

   #[tokio::test]
   async fn a_names_sweep_that_cannot_list_the_names_fails() {
      for side in ["source", "target"] {
         let mut host = make_host(&["articles"]).await;
         let store = if side == "source" { &mut host.source } else { &mut host.target };

         *store = Arc::new(BrokenStore);

         let error = format!("cannot list the epoch names of the {side}: no store");
         let failed = invoke(&host, json!({ "epochNames": true }), 900).await.unwrap_err();

         assert_eq!((failed.error_type.as_str(), &failed.error_message), ("QuarryError", &error));

         let lines = take_lines();

         assert_eq!(lines.len(), 2, "no line of a sweep: {lines:?}");
         assert_eq!((&lines[0]["mirrorFailures"], &lines[0]["outcome"], &lines[0]["reason"]), (&json!(1), &json!("error"), &json!(error)));
         assert_eq!(lines[1], json!({ "failed": "mirror", "error": error }));
      }
   }

   #[tokio::test]
   async fn a_names_sweep_that_yields_continues_as_one() {
      let host = make_host(&["articles", "books", "notes"]).await;

      invoke(&host, json!({ "index": "articles" }), 900).await.unwrap();
      invoke(&host, json!({ "index": "notes" }), 900).await.unwrap();

      // Too short for a copy, and not for an index that the sweep skips.
      let event = json!({ "failed": [ "aardvarks" ], "epochNames": true });
      let yielded = invoke(&host, event, 10).await.unwrap_err();

      assert_eq!(yielded.error_type, YIELD_ERROR);
      assert_eq!(yielded.error_message, r#"{"failed":["aardvarks"],"epochNames":true}"#);
      assert_eq!(take_sweep_metrics()["mirrorNamesSweeps"], 0);

      let failed = invoke(&host, serde_json::from_str(&yielded.error_message).unwrap(), 900).await.unwrap_err();

      assert_eq!(failed.error_message, "the mirror failed for: aardvarks");
      assert_eq!(take_sweep_metrics()["mirrorNamesSweeps"], 1);
      assert_eq!(get_epochs(&host, "books").await, (Some(1), Some(1)));

      let rest = invoke(&host, json!({ "after": "books", "epochNames": true }), 900).await.unwrap();

      assert_eq!(rest, json!({ "indexes": 0, "skipped": 1, "bytesCopied": 0 }), "only the indexes after the event's");
   }

   #[tokio::test]
   async fn a_names_sweep_tries_an_index_that_fails_each_time() {
      let host = make_host(&["articles", "books"]).await;

      // Not the manifest of the source, so a person must look.
      create_with_confirmation(&*host.target, "indexes/books/log/000000000002.json", Bytes::from_static(b"{}")).await.unwrap();
      create_name(&*host.target, "books", 2).await.unwrap();

      for _ in 0..3 {
         let failed = invoke(&host, json!({ "epochNames": true }), 900).await.unwrap_err();

         assert_eq!(failed.error_message, "the mirror failed for: books");
      }
      assert_eq!(get_epochs(&host, "articles").await, (Some(1), Some(1)));
   }

   #[tokio::test]
   async fn each_sweep_has_a_data_point_also_when_it_is_quiet() {
      let host = make_host(&["articles"]).await;

      sweep_all(&host).await;
      assert_eq!(take_sweep_metrics(), json!({ "mirrorFullSweeps": 1 }));
      assert_eq!(sweep_names(&host).await["skipped"], 1);
      assert_eq!(take_sweep_metrics(), json!({ "mirrorNamesSweeps": 1, "mirrorEpochsBehind": 0, "mirrorFailures": 0 }));

      commit(&host.source, "articles").await;
      invoke(&host, json!({}), 10).await.unwrap_err();
      assert_eq!(take_sweep_metrics(), json!({ "mirrorFullSweeps": 0 }));
   }

   #[tokio::test]
   async fn a_quiet_names_sweep_of_many_indexes_lists_little() {
      const INDEXES: usize = 500;

      let mut host = make_host(&[]).await;

      for index in (0..INDEXES).map(|number| format!("index-{number}")) {
         for store in [&host.source, &host.target] {
            let entry = NewEntry { index_id: &index, epoch: 1, previous: None, manifest: Bytes::from_static(b"{}") };

            write_log_entry(&**store, entry, None).await.unwrap();
         }
      }

      let stores = [&host.source, &host.target].map(|store| Arc::new(CountingBlobStore::new(store.clone())));

      host.source = stores[0].clone();
      host.target = stores[1].clone();

      assert_eq!(sweep_names(&host).await["skipped"], INDEXES);

      let calls: Vec<_> = stores.iter().flat_map(|store| store.calls()).map(|call| (call.operation, call.key)).collect();

      assert_eq!(calls, [NAMES_PREFIX, INDEXES_PREFIX, NAMES_PREFIX].map(|prefix| (StoreOperation::List, prefix.to_string())));
      stores.iter().for_each(|store| store.reset());
      assert_eq!(sweep_all(&host).await["indexes"], INDEXES);
      assert_eq!(stores.iter().map(|store| store.calls().len()).sum::<usize>(), 2 * INDEXES + 1);
   }
}
