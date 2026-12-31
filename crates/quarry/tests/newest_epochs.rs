//! The engine takes the newest epoch of each index from the epoch names, and lists the log
//! only as a backup (docs/query.md#epoch-names).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::{join_all, BoxFuture};
use serde_json::{json, Value};

use quarry::build::epoch_names::{create_name, delete_name, NAMES_PREFIX};
use quarry::build::log::{write_log_entry, CommitResult, NewEntry};
use quarry::engine::{Engine, EngineOptions, EpochCounts};
use quarry::errors::{QuarryError, Result};
use quarry::ids::ksuid::SystemRandom;
use quarry::producer::producer::Producer;
use quarry::schema::index_schema::parse_index_schema;
use quarry::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListOptions, ListResult, PutResult};
use quarry::storage::create_with_confirmation::create_with_confirmation;
use quarry::testing::counting_blob_store::{CountingBlobStore, StoreOperation};
use quarry::testing::fixed_clock::FixedClock;
use quarry::testing::memory_blob_store::MemoryBlobStore;

const START: i64 = 1_790_000_000_000;
const SECOND: i64 = 1_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const LIST_INTERVAL: i64 = 15 * SECOND;

/// Storage as a server sees it: a test can make it refuse some of the requests, and can run
/// something after the first page of the next listing of the names.
struct Reader {
   inner: CountingBlobStore,
   refuses_names: AtomicBool,
   refuses_logs: AtomicBool,
   refuses_heads: AtomicBool,
   after_page: Mutex<Option<BoxFuture<'static, ()>>>,
}

#[async_trait]
impl BlobStore for Reader {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      self.inner.get(key, range).await
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      match self.refuses_heads.load(Ordering::SeqCst) {
         true => Err(QuarryError::Other("access denied".to_string())),
         false => self.inner.head(key).await,
      }
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      let refuses = if prefix.starts_with(NAMES_PREFIX) { &self.refuses_names } else { &self.refuses_logs };

      if refuses.load(Ordering::SeqCst) {
         return Err(QuarryError::Other("access denied".to_string()));
      }

      let page = self.inner.list(prefix, options).await;
      let next = self.after_page.lock().unwrap().take_if(|_| prefix == NAMES_PREFIX);

      if let Some(next) = next {
         next.await;
      }

      page
   }

   async fn put_if_absent(&self, key: &str, _: Bytes, _: &str) -> Result<PutResult> {
      panic!("a server writes nothing: {key}");
   }

   async fn delete(&self, key: &str) -> Result<()> {
      panic!("a server deletes nothing: {key}");
   }
}

/// Who commits an epoch: a writer that keeps the names, or one that does not know them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Writer {
   New,
   Old,
}

struct Harness {
   clock: Arc<FixedClock>,
   store: Arc<MemoryBlobStore>,
   reader: Arc<Reader>,
   engine: Engine,

   /// The manifest of an epoch, from which the harness makes the others.
   manifest: Value,
}

impl Harness {
   async fn new(interval: Option<i64>) -> Harness {
      Harness::with(interval, |_| {}).await
   }

   async fn with(interval: Option<i64>, adjust: impl FnOnce(&mut EngineOptions)) -> Harness {
      let clock = Arc::new(FixedClock::new(START));
      let store = Arc::new(MemoryBlobStore::with_storage_time(clock.clone()));
      let reader = Arc::new(Reader {
         inner: CountingBlobStore::new(store.clone()),
         refuses_names: AtomicBool::new(false),
         refuses_logs: AtomicBool::new(false),
         refuses_heads: AtomicBool::new(false),
         after_page: Mutex::default(),
      });
      let mut options =
         EngineOptions { clock: Some(clock.clone()), epoch_list_interval_millis: interval, ..EngineOptions::with_one_tier(reader.clone()) };

      adjust(&mut options);

      let engine = Engine::new(options);

      Harness { manifest: make_manifest(store.clone(), clock.clone()).await, clock, store, reader, engine }
   }

   fn make_entry(&self, epoch: u64, settings: Value) -> Bytes {
      let mut manifest = self.manifest.clone();

      manifest["epoch"] = json!(epoch);
      manifest["parentEpoch"] = if epoch > 1 { json!(epoch - 1) } else { Value::Null };
      manifest["settings"] = settings;

      Bytes::from(manifest.to_string())
   }

   async fn commit(&self, index_id: &str, epoch: u64, writer: Writer, settings: Value) {
      let manifest = self.make_entry(epoch, settings);

      match writer {
         Writer::New => {
            let entry = NewEntry { index_id, epoch, previous: (epoch > 1).then(|| epoch - 1), manifest };

            assert!(matches!(write_log_entry(self.store.as_ref(), entry, None).await.unwrap(), CommitResult::Committed(_)));
         }
         Writer::Old => {
            let key = format!("indexes/{index_id}/log/{epoch:012}.json");

            create_with_confirmation(self.store.as_ref(), &key, manifest).await.unwrap();
         }
      }
   }

   async fn list_names(&self) {
      let _ = self.engine.list_epoch_names().await;
   }

   /// The epoch that a search of the index uses. As a search does, it reads the manifest.
   async fn look(&self, index_id: &str) -> Result<u64> {
      let epoch = self.engine.find_newest_epoch(index_id).await?;

      self.engine.list_epoch_objects(index_id, epoch).await?;
      Ok(epoch)
   }

   /// The epoch that answers a search, which can be the one on local disk.
   async fn search(&self, index_id: &str) -> Result<u64> {
      let request = serde_json::from_value(json!({ "index": index_id, "tokens": { "exact": [ "harbor" ] } })).unwrap();

      self.engine.search(request).await.map(|response| response.epoch)
   }

   /// Let time pass as in a server: list the names at each interval, and look at the index
   /// each 5 seconds. Returns how long the server took to see the epoch, if it saw the epoch.
   async fn wait_for(&self, index_id: &str, epoch: u64, limit: i64) -> Option<i64> {
      let started = self.now();

      while self.now() - started <= limit {
         if (self.now() - START) % LIST_INTERVAL == 0 {
            self.list_names().await;
         }
         if self.look(index_id).await.is_ok_and(|found| found == epoch) {
            return Some(self.now() - started);
         }
         self.clock.advance(5 * SECOND);
      }

      None
   }

   fn now(&self) -> i64 {
      quarry::clock::Clock::now(self.clock.as_ref())
   }

   fn count_lists(&self, prefix: &str) -> usize {
      self.reader.inner.calls().iter().filter(|call| call.operation == StoreOperation::List && call.key.starts_with(prefix)).count()
   }
}

/// Build an empty index in a store, and return its manifest. The epochs of every test index
/// name the objects of this one.
async fn make_manifest(store: Arc<MemoryBlobStore>, clock: Arc<FixedClock>) -> Value {
   let schema = parse_index_schema(json!({
      "fields": { "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0, "exact": true } } } },
   }))
   .unwrap();
   let transaction = Producer::with_sources(store.clone(), clock.clone(), Arc::new(SystemRandom))
      .begin_replace("test", Some(schema), Some(1))
      .await
      .unwrap();

   transaction.commit().await.unwrap();
   Engine::new(EngineOptions { clock: Some(clock), ..EngineOptions::with_one_tier(store.clone()) }).build("test").await.unwrap();

   serde_json::from_slice(&store.get("indexes/test/log/000000000001.json", None).await.unwrap()).unwrap()
}

#[tokio::test]
async fn finds_epochs_through_the_names_and_not_the_log() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   harness.commit("a", 1, Writer::New, json!({})).await;
   assert_eq!(harness.wait_for("a", 1, 0).await, Some(0));
   assert_eq!(harness.count_lists("indexes/"), 1, "each log is listed one time at the start");

   for epoch in 2..20 {
      harness.commit("a", epoch, Writer::New, json!({})).await;

      let delay = harness.wait_for("a", epoch, HOUR).await.unwrap();

      assert!(delay <= MINUTE + LIST_INTERVAL, "epoch {epoch} after {delay} ms");
   }
   assert_eq!(harness.count_lists("indexes/"), 1);
   assert_eq!(harness.engine.take_epoch_counts(), EpochCounts { log_lists: 1, ..EpochCounts::default() });
   assert_eq!(harness.engine.take_epoch_counts(), EpochCounts::default(), "the counts start again");
}

#[tokio::test]
async fn never_uses_an_epoch_that_has_a_name_and_no_log_entry() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   harness.commit("a", 1, Writer::New, json!({ "refreshSeconds": 15 })).await;
   harness.wait_for("a", 1, 0).await.unwrap();
   create_name(harness.store.as_ref(), "a", 2).await.unwrap();
   create_name(harness.store.as_ref(), "a", 3).await.unwrap();

   let gets = |harness: &Harness| harness.reader.inner.calls().iter().filter(|call| call.key.contains("/log/00000000000")).count();
   let before = gets(&harness);

   for _ in 0..600 {
      if harness.now() % LIST_INTERVAL == START % LIST_INTERVAL {
         harness.list_names().await;
      }
      for _ in 0..5 {
         assert_eq!(harness.look("a").await.unwrap(), 1);
      }
      harness.clock.advance(SECOND);
   }

   // Two names, one time for each listing of the names in 600 seconds.
   assert!(gets(&harness) - before <= 2 * 40, "{} reads of log entries that are not there", gets(&harness) - before);

   // Also when the next listing of the names is late, and the last look is too old to use.
   let before = gets(&harness);

   for _ in 0..5 {
      assert_eq!(harness.look("a").await.unwrap(), 1);
   }
   assert_eq!(gets(&harness), before);

   // The entry of epoch 2 comes. The name of epoch 3 does not hide it.
   harness.commit("a", 2, Writer::Old, json!({ "refreshSeconds": 15 })).await;
   assert!(harness.wait_for("a", 2, HOUR).await.unwrap() <= 2 * LIST_INTERVAL);
}

#[tokio::test]
async fn a_server_that_is_off_ignores_the_names() {
   let harness = Harness::new(None).await;

   harness.commit("a", 1, Writer::New, json!({})).await;
   create_name(harness.store.as_ref(), "a", 9).await.unwrap();
   harness.list_names().await;
   assert_eq!(harness.look("a").await.unwrap(), 1);

   for minute in 1..=10 {
      harness.clock.advance(MINUTE);
      assert_eq!(harness.look("a").await.unwrap(), 1);
      assert_eq!(harness.count_lists("indexes/"), 1 + minute, "one listing of the log in each refreshSeconds");
   }
}

/// Every order in which writers and servers can be updated.
#[tokio::test]
async fn an_epoch_of_an_old_writer_is_late_only_one_time() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;
   let usual = MINUTE + LIST_INTERVAL;

   // An index that never had a name: as without the names.
   for epoch in 1..=3 {
      harness.commit("a", epoch, Writer::Old, json!({})).await;
      assert!(harness.wait_for("a", epoch, HOUR).await.unwrap() <= usual, "epoch {epoch}");
   }

   // The writer is updated: from its first name, the names tell.
   harness.commit("a", 4, Writer::New, json!({})).await;
   assert!(harness.wait_for("a", 4, HOUR).await.unwrap() <= usual);
   harness.commit("a", 5, Writer::New, json!({})).await;
   assert!(harness.wait_for("a", 5, HOUR).await.unwrap() <= usual);
   harness.engine.take_epoch_counts();

   // The writer goes back: its first epoch waits for the backup, and the next ones do not.
   harness.commit("a", 6, Writer::Old, json!({})).await;

   let late = harness.wait_for("a", 6, 2 * HOUR).await.unwrap();

   assert!(late > usual && late <= HOUR + LIST_INTERVAL, "{late}");
   harness.commit("a", 7, Writer::Old, json!({})).await;
   assert!(harness.wait_for("a", 7, HOUR).await.unwrap() <= usual);
   assert_eq!(harness.engine.take_epoch_counts().found_by_backup, 1);

   // The names catch up, and the log is not listed any more.
   harness.commit("a", 8, Writer::New, json!({})).await;
   assert!(harness.wait_for("a", 8, HOUR).await.unwrap() <= usual);
   harness.engine.take_epoch_counts();
   harness.commit("a", 9, Writer::New, json!({})).await;
   assert!(harness.wait_for("a", 9, HOUR).await.unwrap() <= usual);
   assert_eq!(harness.engine.take_epoch_counts().log_lists, 0);
}

#[tokio::test]
async fn the_backup_is_never_later_than_garbage_collection_allows() {
   for (max_merge_seconds, refresh_seconds) in [(60, 60), (60, 900), (600, 60), (3600, 60), (3600, 900), (21600, 60)] {
      let harness = Harness::new(Some(LIST_INTERVAL)).await;
      let settings = json!({ "maxMergeSeconds": max_merge_seconds, "refreshSeconds": refresh_seconds, "rollbackSeconds": 3600 });
      let backup = i64::min(3600, max_merge_seconds) * SECOND;
      let limit = backup.max(refresh_seconds * SECOND);
      let context = format!("maxMergeSeconds {max_merge_seconds}, refreshSeconds {refresh_seconds}");

      harness.commit("a", 1, Writer::New, settings.clone()).await;
      harness.wait_for("a", 1, 0).await.unwrap();

      // Epoch 2 has no name, and the name of epoch 1 is still there.
      harness.commit("a", 2, Writer::Old, settings.clone()).await;

      let delay = harness.wait_for("a", 2, 7 * HOUR).await.unwrap();

      assert!(delay <= limit + 5 * SECOND, "{context}: {delay} ms");

      // Also when the server can list no log: the names never make a server use an epoch for
      // longer than the grace period of garbage collection.
      create_name(harness.store.as_ref(), "a", 2).await.unwrap();
      harness.clock.advance(HOUR);
      harness.list_names().await;
      harness.look("a").await.unwrap();
      harness.commit("a", 3, Writer::Old, settings).await;
      harness.reader.refuses_logs.store(true, Ordering::SeqCst);

      let committed_at = harness.now();
      let grace = (max_merge_seconds + refresh_seconds + 960) * SECOND;

      while harness.now() - committed_at <= grace + HOUR {
         if (harness.now() - START) % LIST_INTERVAL == 0 {
            harness.list_names().await;
         }

         let used = harness.look("a").await;
         let passed = harness.now() - committed_at;

         assert!(used.is_err() || passed < grace - MINUTE + 5 * SECOND, "{context}: epoch 2 is used after {passed} ms");
         assert!(used.is_ok() || passed >= limit, "{context}: no epoch after {passed} ms");
         harness.clock.advance(5 * SECOND);
      }
   }
}

#[tokio::test]
async fn names_do_not_add_to_the_time_that_an_epoch_is_used_without_the_log() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   harness.commit("a", 1, Writer::New, json!({ "maxMergeSeconds": 600 })).await;
   harness.wait_for("a", 1, 0).await.unwrap();

   // The names confirm the epoch just before the backup is due.
   harness.clock.advance(10 * MINUTE - SECOND);
   harness.list_names().await;
   assert_eq!(harness.look("a").await.unwrap(), 1);
   harness.reader.refuses_logs.store(true, Ordering::SeqCst);

   while harness.look("a").await.is_ok() {
      harness.clock.advance(SECOND);
   }
   assert_eq!(harness.now() - START, (10 + 15) * MINUTE, "the backup time, and the limit for a failed look");
}

#[tokio::test]
async fn uses_the_highest_name_that_has_a_log_entry() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   harness.commit("a", 1, Writer::New, json!({})).await;
   harness.wait_for("a", 1, 0).await.unwrap();
   harness.commit("a", 2, Writer::New, json!({})).await;
   harness.commit("a", 3, Writer::New, json!({})).await;

   // The delete of name 2 failed, and the writer of epoch 4 died before its log entry.
   create_name(harness.store.as_ref(), "a", 2).await.unwrap();
   create_name(harness.store.as_ref(), "a", 4).await.unwrap();
   harness.clock.advance(MINUTE);
   harness.list_names().await;
   assert_eq!(harness.look("a").await.unwrap(), 3);
   assert_eq!(harness.count_lists("indexes/"), 1);
}

#[tokio::test]
async fn a_search_recovers_when_the_log_entry_of_its_epoch_is_deleted() {
   // No manifest stays in memory, as in a server that has more indexes than room.
   let harness = Harness::with(Some(LIST_INTERVAL), |options| options.manifest_cache_bytes = Some(0)).await;

   harness.commit("a", 1, Writer::New, json!({ "rollbackSeconds": 1020 })).await;
   harness.list_names().await;
   assert_eq!(harness.search("a").await.unwrap(), 1);
   harness.commit("a", 2, Writer::Old, json!({ "rollbackSeconds": 1020 })).await;
   harness.clock.advance(1020 * SECOND);
   harness.list_names().await;
   assert_eq!(harness.search("a").await.unwrap(), 1, "the backup is not due");

   // Garbage collection deletes a log entry before the objects of its epoch.
   harness.store.delete("indexes/a/log/000000000001.json").await.unwrap();
   assert_eq!(harness.search("a").await.unwrap(), 2);
   harness.list_names().await;
   assert_eq!(harness.search("a").await.unwrap(), 2);
}

/// Copy, then switch, while the names hide epoch 2. Epoch 1 is on local disk.
#[tokio::test]
async fn a_search_leaves_the_local_epoch_when_its_log_entry_is_deleted() {
   for finds_newest_first in [false, true] {
      let harness = Harness::with(Some(LIST_INTERVAL), |options| options.manifest_cache_bytes = Some(0)).await;
      let settings = json!({ "maxMergeSeconds": 3600, "rollbackSeconds": 1020 });

      harness.commit("a", 1, Writer::New, settings.clone()).await;
      harness.list_names().await;
      assert_eq!(harness.search("a").await.unwrap(), 1);
      harness.engine.set_local_epoch("a", Some(1));
      harness.commit("a", 2, Writer::Old, settings).await;

      if finds_newest_first {
         // The names confirm epoch 1 until the backup is due, so epoch 2 was due only now.
         harness.clock.advance(HOUR - MINUTE);
         harness.list_names().await;
         assert_eq!(harness.search("a").await.unwrap(), 1);
         harness.clock.advance(MINUTE);
         assert_eq!(harness.engine.find_newest_epoch("a").await.unwrap(), 2);
         assert_eq!(harness.search("a").await.unwrap(), 1, "epoch 2 is not on local disk yet");
      } else {
         harness.clock.advance(1020 * SECOND);
         harness.list_names().await;
         assert_eq!(harness.search("a").await.unwrap(), 1, "the backup is not due");
      }

      // The host has not copied epoch 2, and garbage collection deletes the entry of epoch 1.
      harness.store.delete("indexes/a/log/000000000001.json").await.unwrap();
      assert_eq!(harness.search("a").await.unwrap(), 2, "finds the newest first: {finds_newest_first}");
      harness.engine.set_local_epoch("a", Some(2));
      assert_eq!(harness.search("a").await.unwrap(), 2);

      // The next epoch waits for its copy again.
      harness.commit("a", 3, Writer::New, json!({})).await;
      harness.clock.advance(MINUTE);
      harness.list_names().await;
      assert_eq!(harness.search("a").await.unwrap(), 2);
      assert_eq!(harness.engine.find_newest_epoch("a").await.unwrap(), 3);
      harness.engine.set_local_epoch("a", Some(3));
      assert_eq!(harness.search("a").await.unwrap(), 3);
   }
}

/// The time to find a hidden epoch and the time to wait for its copy add up.
#[tokio::test]
async fn searches_leave_the_local_epoch_before_garbage_collection_deletes_it() {
   const SWITCH_DELAY: i64 = 15 * MINUTE;

   for (max_merge_seconds, refresh_seconds) in [(60, 60), (60, 900), (600, 60), (3600, 60), (3600, 900), (21600, 60)] {
      let harness = Harness::with(Some(LIST_INTERVAL), |options| options.max_switch_delay_millis = SWITCH_DELAY).await;
      let settings = json!({ "maxMergeSeconds": max_merge_seconds, "refreshSeconds": refresh_seconds, "rollbackSeconds": 3600 });
      let limit = i64::max(i64::min(3600, max_merge_seconds), refresh_seconds) * SECOND;
      let grace = (max_merge_seconds + refresh_seconds + 960) * SECOND;

      harness.commit("a", 1, Writer::New, settings.clone()).await;
      harness.list_names().await;
      assert_eq!(harness.search("a").await.unwrap(), 1);
      harness.engine.set_local_epoch("a", Some(1));
      harness.commit("a", 2, Writer::Old, settings).await;

      // The host never copies epoch 2.
      while harness.search("a").await.unwrap() == 1 {
         harness.clock.advance(5 * SECOND);
         if (harness.now() - START) % LIST_INTERVAL == 0 {
            harness.list_names().await;
         }
         assert!(harness.now() - START < grace, "maxMergeSeconds {max_merge_seconds}, refreshSeconds {refresh_seconds}");
      }

      let passed = harness.now() - START;

      assert_eq!(passed, limit + SWITCH_DELAY, "maxMergeSeconds {max_merge_seconds}, refreshSeconds {refresh_seconds}");
   }
}

#[tokio::test]
async fn a_failed_listing_of_the_names_falls_back_to_the_logs() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   harness.commit("a", 1, Writer::New, json!({})).await;
   harness.wait_for("a", 1, 0).await.unwrap();
   harness.reader.refuses_names.store(true, Ordering::SeqCst);

   for epoch in 2..=4 {
      harness.commit("a", epoch, Writer::New, json!({})).await;
      assert!(harness.wait_for("a", epoch, HOUR).await.unwrap() <= MINUTE + LIST_INTERVAL, "epoch {epoch}");
   }

   let counts = harness.engine.take_epoch_counts();

   assert!(counts.failed_name_lists >= 8 && counts.log_lists >= 3, "{counts:?}");
   assert_eq!(counts.found_by_backup, 0);

   // With no log either, the server uses the last epoch for as long as without the names.
   harness.reader.refuses_logs.store(true, Ordering::SeqCst);

   let started = harness.now();

   while harness.look("a").await.is_ok() {
      harness.clock.advance(5 * SECOND);
   }
   assert_eq!(harness.now() - started, 16 * MINUTE);

   harness.reader.refuses_logs.store(false, Ordering::SeqCst);
   assert_eq!(harness.look("a").await.unwrap(), 4);
}

#[tokio::test]
async fn counts_only_epochs_without_a_name_as_found_by_the_backup() {
   for (writer, count) in [(Writer::New, 0), (Writer::Old, 1)] {
      let harness = Harness::new(Some(LIST_INTERVAL)).await;

      harness.commit("a", 1, Writer::New, json!({})).await;
      harness.wait_for("a", 1, 0).await.unwrap();
      harness.clock.advance(HOUR - SECOND);
      harness.list_names().await;

      // The backup is due before the next listing of the names.
      harness.commit("a", 2, writer, json!({})).await;
      harness.clock.advance(SECOND);
      assert_eq!(harness.look("a").await.unwrap(), 2);

      // The next epoch replaces a name before a listing can show it.
      harness.commit("a", 3, Writer::New, json!({})).await;
      harness.list_names().await;
      assert_eq!(harness.engine.take_epoch_counts().found_by_backup, count, "{writer:?}");
   }
}

#[tokio::test]
async fn counts_an_epoch_whose_name_cannot_be_read() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   harness.commit("a", 1, Writer::New, json!({})).await;
   harness.wait_for("a", 1, 0).await.unwrap();
   harness.reader.refuses_heads.store(true, Ordering::SeqCst);
   harness.commit("a", 2, Writer::Old, json!({})).await;
   harness.wait_for("a", 2, 2 * HOUR).await.unwrap();
   assert_eq!(harness.engine.take_epoch_counts().found_by_backup, 1);
}

/// As when an index was built again, and the names of the old one stayed.
#[tokio::test]
async fn a_name_far_above_the_newest_epoch_hides_no_missing_name() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   create_name(harness.store.as_ref(), "a", 9).await.unwrap();
   harness.commit("a", 1, Writer::New, json!({})).await;
   harness.wait_for("a", 1, 0).await.unwrap();

   for epoch in [2, 3] {
      harness.commit("a", epoch, Writer::Old, json!({})).await;

      let late = harness.wait_for("a", epoch, 2 * HOUR).await.unwrap();

      assert!(late > 2 * MINUTE && late <= HOUR + LIST_INTERVAL, "epoch {epoch} after {late} ms");
      assert_eq!(harness.engine.take_epoch_counts().found_by_backup, 1, "epoch {epoch}");
   }

   // An epoch that has a name is on time, and is not counted.
   harness.commit("a", 4, Writer::New, json!({})).await;
   assert!(harness.wait_for("a", 4, HOUR).await.unwrap() <= MINUTE + LIST_INTERVAL);
   assert_eq!(harness.engine.take_epoch_counts().found_by_backup, 0);
}

#[tokio::test]
async fn a_commit_between_two_pages_of_a_listing_hides_no_index() {
   // On the first page, last on it, first on the second page, and at the end.
   const INDEXES: [&str; 4] = ["a", "n-1", "n-2", "z"];

   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   for number in 0..998 {
      create_name(harness.store.as_ref(), &format!("m-{number:04}"), 1).await.unwrap();
   }
   for index in INDEXES {
      harness.commit(index, 1, Writer::New, json!({})).await;
   }
   harness.list_names().await;
   assert_eq!(harness.count_lists(NAMES_PREFIX), 2, "two pages");
   for index in INDEXES {
      assert_eq!(harness.look(index).await.unwrap(), 1);
   }

   let (store, manifest) = (harness.store.clone(), harness.make_entry(2, json!({})));

   *harness.reader.after_page.lock().unwrap() = Some(Box::pin(async move {
      for index_id in INDEXES {
         let entry = NewEntry { index_id, epoch: 2, previous: Some(1), manifest: manifest.clone() };

         write_log_entry(store.as_ref(), entry, None).await.unwrap();
      }
   }));

   // The listing saw the name of "a" before the commits, and those of the others after them.
   for expected in [[1, 2, 2, 2], [2, 2, 2, 2]] {
      harness.clock.advance(MINUTE);
      harness.list_names().await;
      for (index, epoch) in INDEXES.into_iter().zip(expected) {
         assert_eq!(harness.look(index).await.unwrap(), epoch, "{index}");
      }
   }

   let counts = harness.engine.take_epoch_counts();

   assert_eq!(counts, EpochCounts { log_lists: 4, ..EpochCounts::default() }, "the log tells only at the start");
}

#[tokio::test]
async fn a_server_that_was_cut_off_sees_everything_in_one_round() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;
   let indexes: Vec<String> = (0..50).map(|number| format!("index-{number}")).collect();

   for index in &indexes {
      harness.commit(index, 1, Writer::New, json!({})).await;
      harness.wait_for(index, 1, 0).await.unwrap();
   }

   for epoch in 2..=40 {
      for index in &indexes {
         harness.commit(index, epoch, Writer::New, json!({})).await;
      }
   }
   harness.clock.advance(3 * HOUR);
   harness.list_names().await;

   for index in &indexes {
      assert_eq!(harness.look(index).await.unwrap(), 40, "{index}");
   }
}

#[tokio::test]
async fn an_index_with_a_shorter_refresh_than_the_interval_uses_its_log() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   harness.commit("a", 1, Writer::New, json!({ "refreshSeconds": 5 })).await;
   harness.wait_for("a", 1, 0).await.unwrap();

   // At each distance from a listing of the names.
   for epoch in 2..=7 {
      harness.commit("a", epoch, Writer::New, json!({ "refreshSeconds": 5 })).await;
      assert_eq!(harness.wait_for("a", epoch, HOUR).await, Some(5 * SECOND), "epoch {epoch}");
   }
}

#[tokio::test]
async fn an_index_whose_names_are_gone_uses_its_log() {
   let harness = Harness::new(Some(LIST_INTERVAL)).await;

   harness.commit("a", 1, Writer::New, json!({})).await;
   harness.wait_for("a", 1, 0).await.unwrap();

   // As when the create of name 2 failed, and the delete of name 1 did not.
   harness.commit("a", 2, Writer::Old, json!({})).await;
   delete_name(harness.store.as_ref(), "a", 1).await.unwrap();
   assert!(harness.wait_for("a", 2, HOUR).await.unwrap() <= MINUTE + LIST_INTERVAL);
}

#[tokio::test]
async fn lists_little_in_a_day_with_many_indexes() {
   const INDEXES: usize = 500;
   const DAY_ROUNDS: usize = 24 * 60 * 4;

   let harness = Harness::new(Some(LIST_INTERVAL)).await;
   let indexes: Vec<String> = (0..INDEXES).map(|number| format!("index-{number}")).collect();
   let mut epochs = vec![1; INDEXES];

   for index in &indexes {
      harness.commit(index, 1, Writer::New, json!({})).await;
   }

   for round in 0..DAY_ROUNDS {
      harness.list_names().await;

      // The server looks at every index in each minute, a part of them in each round, as when
      // callers search all of them all the time. No server can look more often than that.
      let due = (round % 4..INDEXES).step_by(4);
      let looks = join_all(due.clone().map(|number| harness.engine.find_newest_epoch(&indexes[number]))).await;

      for (number, found) in due.zip(looks) {
         assert_eq!(found.unwrap(), epochs[number], "{} in round {round}", indexes[number]);
      }

      // One index gets an epoch in each round.
      let number = round % INDEXES;

      epochs[number] += 1;
      harness.commit(&indexes[number], epochs[number], Writer::New, json!({})).await;
      harness.clock.advance(LIST_INTERVAL);
   }

   let counts = harness.engine.take_epoch_counts();
   let (names, logs) = (harness.count_lists("epochs/"), harness.count_lists("indexes/"));

   println!("{} list requests: {names} of names, {logs} of logs", names + logs);
   assert_eq!((logs as u64, counts.found_by_backup, counts.failed_name_lists), (counts.log_lists, 0, 0));
   assert!(names == DAY_ROUNDS && names + logs <= 18_000, "{names} of names, {logs} of logs");
}
