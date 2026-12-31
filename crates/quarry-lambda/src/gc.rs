//! The gc host: runs garbage collection, with the serving-tier sweep, for the index its
//! event names, or for every index. It returns the collection record of one index, or a
//! summary of a run over every index (docs/run-modes.md#the-gc-host).
//!
//! The event is `{index}`, or anything else, such as a scheduled event, which collects
//! every index with a folder under `indexes/`. A run deletes nothing for an index that
//! has no log entry there, so the `changes/` folders name no index this listing misses.
//!
//! A run over every index yields and continues as [`walk`](crate::walk) describes.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use lambda_runtime::{Diagnostic, LambdaEvent};
use quarry::build::log::{list_index_ids, INDEXES_PREFIX};
use quarry::engine::{Engine, EngineOptions, GcOptions};
use quarry::errors::Result;
use quarry::storage::blob_store::BlobStore;
use quarry::storage::s3_blob_store::S3BlobStore;
use quarry::storage::s3_client::make_s3_client;
use serde_json::Value;

use crate::walk::{finish, parse_request, run_every, Cursor, Outcome, Request, Step};
use crate::{failure, log_and_fail, log_failure, log_name_failures, Settings};

/// The least time left at which the host still starts another index. A collection run
/// cannot be stopped partway by its host, and one that the function's timeout stops
/// keeps what it deleted but reports nothing.
const START_RESERVE: Duration = Duration::from_secs(5 * 60);
const REMOTE_MODE: &str = "remote";

pub struct GcHost {
   durable: Arc<dyn BlobStore>,
   engine: Engine,
}

impl GcHost {
   pub async fn new(settings: Settings) -> GcHost {
      let client = make_s3_client(None).await;

      GcHost::over(
         Arc::new(S3BlobStore::new(client.clone(), settings.durable_bucket)),
         Arc::new(S3BlobStore::new(client, settings.serving_bucket)),
         settings.has_one_bucket,
      )
   }

   fn over(durable: Arc<dyn BlobStore>, serving: Arc<dyn BlobStore>, has_one_tier: bool) -> GcHost {
      let options = EngineOptions { has_one_tier, ..EngineOptions::new(durable.clone(), serving) };

      GcHost { durable, engine: Engine::new(options) }
   }

   /// One full collection run of one index, serving-tier sweep included.
   async fn collect(&self, index: &str) -> Result<Value> {
      let options = GcOptions { mode: REMOTE_MODE.to_string(), ..GcOptions::default() };
      let record = self.engine.gc_with(index, options).await?;

      log_name_failures("gc", index, &record.name_failures);

      Ok(serde_json::to_value(&record).unwrap_or_default())
   }

   /// Collects every index after the cursor's until the time left falls below the reserve.
   async fn collect_every(&self, cursor: Cursor, remaining: impl Fn() -> Duration) -> Result<(Vec<Value>, Outcome)> {
      let indexes = list_index_ids(&*self.durable, INDEXES_PREFIX).await?;
      let work = |index: String| async move { self.collect(&index).await.map(Step::Done) };

      Ok(run_every("gc", indexes, cursor, || remaining() < START_RESERVE, work).await)
   }

   pub async fn handle(&self, event: LambdaEvent<Value>) -> std::result::Result<Value, Diagnostic> {
      let deadline = event.context.deadline();
      let cursor = match parse_request(&event.payload) {
         Request::Every(cursor) => cursor,
         Request::One(index) => {
            let record = self.collect(&index).await.map_err(|err| {
               log_failure("gc", Some(&index), &err);
               failure(format!("garbage collection of {index} failed: {err}"))
            })?;

            println!("{record}");
            return Ok(record);
         }
      };
      let remaining = || deadline.duration_since(SystemTime::now()).unwrap_or(Duration::ZERO);
      let (records, outcome) = self.collect_every(cursor, remaining).await.map_err(log_and_fail("gc", None))?;

      println!("{}", serde_json::to_string(&records).unwrap_or_default());

      finish(&records, outcome, "garbage collection", "bytesFreed")
   }
}

#[cfg(test)]
mod tests {
   use std::time::UNIX_EPOCH;

   use lambda_runtime::Context;
   use quarry::build::epoch_names::delete_name;
   use quarry::producer::producer::Producer;
   use quarry::schema::index_schema::parse_index_schema;
   use quarry::storage::create_with_confirmation::create_with_confirmation;
   use quarry::testing::fixed_clock::FixedClock;
   use quarry::testing::memory_blob_store::MemoryBlobStore;
   use serde_json::json;

   use super::*;
   use crate::testing::{assert_name_failure, take_lines, BrokenStore, NamelessStore};

   const AMPLE: Duration = Duration::from_secs(900);
   const DAY_MILLIS: i64 = 24 * 60 * 60 * 1000;

   /// A host over in-memory tiers that hold a claim for each of `indexes`, and for each
   /// of `broken` a log entry that is not a manifest, which fails that index's run.
   async fn make_host(indexes: &[&str], broken: &[&str]) -> GcHost {
      let durable: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
      let claims = indexes.iter().map(|index| format!("indexes/{index}/claims/000000000001-a.json"));
      let entries = broken.iter().map(|index| format!("indexes/{index}/log/000000000001.json"));

      for key in claims.chain(entries) {
         create_with_confirmation(&*durable, &key, b"not a manifest".to_vec().into()).await.unwrap();
      }

      GcHost::over(durable, Arc::new(MemoryBlobStore::new()), false)
   }

   /// What the host returns for a scheduled event, with ample time.
   async fn collect_with_ample_time(host: &GcHost) -> Value {
      let mut context = Context::default();

      context.deadline = (SystemTime::now() + AMPLE).duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
      host.handle(LambdaEvent::new(Value::Null, context)).await.unwrap()
   }

   /// The bytes that the tiers hold.
   async fn count_stored_bytes(tiers: &[&MemoryBlobStore]) -> usize {
      let mut total = 0;

      for tier in tiers {
         for key in tier.list_keys() {
            total += tier.get(&key, None).await.unwrap().len();
         }
      }

      total
   }

   fn list_collected(records: &[Value]) -> Vec<&str> {
      records.iter().filter_map(|record| record.get("indexId")?.as_str()).collect()
   }

   #[tokio::test]
   async fn collects_every_index_when_time_allows() {
      let host = make_host(&["notes", "articles"], &[]).await;
      let (records, outcome) = host.collect_every(Cursor::default(), || AMPLE).await.unwrap();

      assert_eq!(list_collected(&records), ["articles", "notes"]);
      assert_eq!(records[0]["mode"], "remote");
      assert!(matches!(outcome, Outcome::Done));
   }

   #[tokio::test]
   async fn yields_after_one_index_when_time_is_short_and_resumes_after_it() {
      let host = make_host(&["articles", "books", "notes"], &[]).await;
      let (records, outcome) = host.collect_every(Cursor::default(), || Duration::ZERO).await.unwrap();
      let Outcome::Yielded(cursor) = outcome else {
         panic!("expected a yield, not {outcome:?}");
      };

      assert_eq!(list_collected(&records), ["articles"]);
      assert_eq!(cursor, Cursor { after: Some("articles".to_string()), ..Cursor::default() });

      let (records, outcome) = host.collect_every(cursor, || AMPLE).await.unwrap();

      assert_eq!(list_collected(&records), ["books", "notes"]);
      assert!(matches!(outcome, Outcome::Done));
   }

   #[tokio::test]
   async fn the_epoch_names_of_an_event_change_nothing_but_the_event_of_a_yield() {
      let host = make_host(&["articles", "notes"], &[]).await;
      let mut event = LambdaEvent::new(json!({ "epochNames": true }), Context::default());
      let yielded = host.handle(event.clone()).await.unwrap_err();

      assert_eq!(yielded.error_message, r#"{"after":"articles","epochNames":true}"#);

      event.context.deadline = (SystemTime::now() + AMPLE).duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
      assert_eq!(host.handle(event).await.unwrap(), json!({ "indexes": 2, "bytesFreed": 0 }));
   }

   #[tokio::test]
   async fn a_failed_index_does_not_stop_the_others() {
      let host = make_host(&["articles", "notes"], &["books"]).await;
      let (records, outcome) = host.collect_every(Cursor::default(), || AMPLE).await.unwrap();
      let Outcome::Failed(failed) = outcome else {
         panic!("expected a failure, not {outcome:?}");
      };

      assert_eq!(list_collected(&records), ["articles", "books", "notes"]);
      assert!(records[1]["error"].is_string());
      assert_eq!(failed, ["books"]);
      assert_eq!(take_lines(), [json!({ "failed": "gc", "indexId": "books", "error": records[1]["error"] })]);
   }

   #[tokio::test]
   async fn a_run_over_every_index_returns_a_result_that_does_not_grow_with_the_indexes() {
      let run = |count: usize| async move {
         let names: Vec<String> = (0..count).map(|at| format!("index-{at:03}")).collect();

         collect_with_ample_time(&make_host(&names.iter().map(String::as_str).collect::<Vec<_>>(), &[]).await).await
      };

      assert_eq!(run(2).await, json!({ "indexes": 2, "bytesFreed": 0 }));
      assert_eq!(run(40).await, json!({ "indexes": 40, "bytesFreed": 0 }));
   }

   #[tokio::test]
   async fn a_summary_adds_up_the_bytes_that_the_runs_freed() {
      let clock = Arc::new(FixedClock::new(1_800_000_000_000));
      let durable = Arc::new(MemoryBlobStore::with_storage_time(clock.clone()));
      let serving = Arc::new(MemoryBlobStore::with_storage_time(clock.clone()));
      let options = EngineOptions { clock: Some(clock.clone()), ..EngineOptions::new(durable.clone(), serving.clone()) };
      let engine = Engine::new(options);
      let schema = parse_index_schema(json!({ "fields": { "tag": { "kind": "keyword" } } })).unwrap();

      for index in ["articles", "notes"] {
         let mut transaction = Producer::new(durable.clone()).begin_replace(index, Some(schema.clone()), Some(1)).await.unwrap();
         let claim = format!("indexes/{index}/claims/000000000001-a.json");

         transaction.upsert_value(&json!({ "id": "a", "fields": { "tag": [ "x" ] } }), Some(1)).unwrap();
         transaction.commit().await.unwrap();
         engine.build(index).await.unwrap();
         create_with_confirmation(&*durable, &claim, b"a claim".to_vec().into()).await.unwrap();
      }

      // A claim older than a day is deleted.
      clock.advance(2 * DAY_MILLIS);

      let before = count_stored_bytes(&[&durable, &serving]).await;
      let summary = collect_with_ample_time(&GcHost { durable: durable.clone(), engine }).await;
      let freed = before - count_stored_bytes(&[&durable, &serving]).await;

      assert!(freed >= 2 * "a claim".len(), "{summary}");
      assert_eq!(summary, json!({ "indexes": 2, "bytesFreed": freed }));
   }

   #[tokio::test]
   async fn logs_why_a_collection_failed() {
      let one = LambdaEvent::new(json!({ "index": "books" }), Context::default());
      let failed = make_host(&[], &["books"]).await.handle(one).await.unwrap_err();
      let error = failed.error_message.strip_prefix("garbage collection of books failed: ").unwrap();

      assert_eq!(take_lines(), [json!({ "failed": "gc", "indexId": "books", "error": error })]);

      let broken = GcHost::over(Arc::new(BrokenStore), Arc::new(BrokenStore), false);

      broken.handle(LambdaEvent::new(Value::Null, Context::default())).await.unwrap_err();
      assert_eq!(take_lines(), [json!({ "failed": "gc", "error": "no store" })]);
   }

   #[tokio::test]
   async fn a_yield_carries_earlier_failures_to_the_last_run() {
      let host = make_host(&["notes"], &["articles"]).await;
      let (_, outcome) = host.collect_every(Cursor::default(), || Duration::ZERO).await.unwrap();
      let Outcome::Yielded(cursor) = outcome else {
         panic!("expected a yield, not {outcome:?}");
      };

      assert_eq!(cursor, Cursor { after: Some("articles".to_string()), failed: vec!["articles".to_string()], ..Cursor::default() });

      let (records, outcome) = host.collect_every(cursor, || AMPLE).await.unwrap();

      assert_eq!(list_collected(&records), ["notes"]);
      assert!(matches!(outcome, Outcome::Failed(failed) if failed == ["articles"]));
   }

   #[tokio::test]
   async fn a_name_that_fails_is_a_metric_and_no_failure() {
      let store: Arc<dyn BlobStore> = Arc::new(MemoryBlobStore::new());
      let schema = parse_index_schema(json!({ "fields": { "tag": { "kind": "keyword" } } })).unwrap();

      Producer::new(store.clone()).begin_replace("articles", Some(schema), Some(1)).await.unwrap().commit().await.unwrap();
      Engine::new(EngineOptions::with_one_tier(store.clone())).build("articles").await.unwrap();
      delete_name(&*store, "articles", 1).await.unwrap();

      let host = GcHost::over(Arc::new(NamelessStore(store.clone())), store, true);

      host.collect("articles").await.unwrap();
      assert_name_failure("gc", "articles");
   }
}
