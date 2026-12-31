//! The names of the newest epochs: every writer keeps them, and no fault of a name fails a
//! commit, or hides an epoch for longer than the backup time (docs/builder.md#epoch-names).

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::json;

use quarry::build::builder::{BuildOutcome, BuildRecord, BuilderHost, FunctionHost};
use quarry::build::epoch_names::{create_name, delete_name, get_name_key, parse_name_key, NameFailures, NAMES_PREFIX};
use quarry::build::log::{get_newest_epoch, write_log_entry, CommitResult, Deadline, NewEntry};
use quarry::clock::Clock;
use quarry::engine::{Engine, EngineOptions};
use quarry::errors::{QuarryError, Result};
use quarry::gc::collect::CollectionRecord;
use quarry::ids::ksuid::SystemRandom;
use quarry::mirror::{mirror_index, MirrorOptions, MirrorOutcome, MirrorRecord};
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

/// What a store does with some of the requests for names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
   /// As without the permission.
   Refuse,

   /// As when storage does not answer for an hour.
   Hang,
}

/// A store as one process sees it: requests for names can have a fault, and the process can
/// die after some number of requests that change something.
struct Faulty {
   inner: Arc<dyn BlobStore>,
   faults: Mutex<Vec<(StoreOperation, Fault)>>,
   writes_left: AtomicI64,
}

impl Faulty {
   fn new(inner: Arc<dyn BlobStore>) -> Arc<Faulty> {
      Arc::new(Faulty { inner, faults: Mutex::default(), writes_left: AtomicI64::new(i64::MAX) })
   }

   fn with(inner: Arc<dyn BlobStore>, faults: &[(StoreOperation, Fault)]) -> Arc<Faulty> {
      let store = Faulty::new(inner);

      store.set(faults);
      store
   }

   fn dying_after(inner: Arc<dyn BlobStore>, writes: i64) -> Arc<Faulty> {
      let store = Faulty::new(inner);

      store.writes_left.store(writes, Ordering::SeqCst);
      store
   }

   fn set(&self, faults: &[(StoreOperation, Fault)]) {
      *self.faults.lock().unwrap() = faults.to_vec();
   }

   fn is_dead(&self) -> bool {
      self.writes_left.load(Ordering::SeqCst) <= 0
   }

   async fn check(&self, operation: StoreOperation, key: &str) -> Result<()> {
      if self.is_dead() {
         return Err(QuarryError::Other("the process died".to_string()));
      }

      if matches!(operation, StoreOperation::PutIfAbsent | StoreOperation::Delete) {
         self.writes_left.fetch_sub(1, Ordering::SeqCst);
      }

      let fault = self.faults.lock().unwrap().iter().find(|(faulty, _)| *faulty == operation && key.starts_with(NAMES_PREFIX)).copied();

      match fault {
         Some((_, Fault::Refuse)) => Err(QuarryError::Other("access denied".to_string())),
         Some((_, Fault::Hang)) => {
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            Err(QuarryError::Other("no answer".to_string()))
         }
         None => Ok(()),
      }
   }
}

#[async_trait]
impl BlobStore for Faulty {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      self.check(StoreOperation::Get, key).await?;
      self.inner.get(key, range).await
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      self.check(StoreOperation::Head, key).await?;
      self.inner.head(key).await
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      self.check(StoreOperation::List, prefix).await?;
      self.inner.list(prefix, options).await
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      self.check(StoreOperation::PutIfAbsent, key).await?;
      self.inner.put_if_absent(key, body, crc64nvme).await
   }

   async fn delete(&self, key: &str) -> Result<()> {
      self.check(StoreOperation::Delete, key).await?;
      self.inner.delete(key).await
   }
}

/// One index, `test`, in a source and in a mirror of it.
struct Harness {
   clock: Arc<FixedClock>,
   source: Arc<MemoryBlobStore>,
   target: Arc<MemoryBlobStore>,
}

fn list_names(store: &MemoryBlobStore) -> Vec<u64> {
   let mut names: Vec<u64> = store.list_keys().iter().filter_map(|key| parse_name_key(key)).map(|(_, epoch)| epoch).collect();

   names.sort_unstable();
   names
}

impl Harness {
   fn new() -> Harness {
      let clock = Arc::new(FixedClock::new(START));
      let make_store = || Arc::new(MemoryBlobStore::with_storage_time(clock.clone()));

      Harness { source: make_store(), target: make_store(), clock }
   }

   /// A harness whose source has epochs 1 and 2, and whose target has epoch 2.
   async fn with_two_epochs() -> Harness {
      let harness = Harness::new();

      for _ in 0..2 {
         harness.write().await;
         assert_eq!(harness.build(harness.source.clone()).await.unwrap()[0].outcome, BuildOutcome::Committed);
      }
      harness.mirror(harness.target.clone()).await.unwrap();
      harness
   }

   fn producer(&self, store: Arc<dyn BlobStore>) -> Producer {
      Producer::with_sources(store, self.clock.clone(), Arc::new(SystemRandom))
   }

   fn engine(&self, store: Arc<dyn BlobStore>, host: Option<Arc<dyn BuilderHost>>) -> Engine {
      Engine::new(EngineOptions { clock: Some(self.clock.clone()), host, ..EngineOptions::with_one_tier(store) })
   }

   /// Commit a transaction, which is a replace when there is no index, or the index is
   /// deleted.
   async fn write(&self) {
      let producer = self.producer(self.source.clone());
      let schema = parse_index_schema(json!({
         "fields": { "title": { "kind": "text", "unit": "document", "variants": { "exact": { "weight": 1.0, "exact": true } } } },
      }))
      .unwrap();

      self.clock.advance(2 * SECOND);

      let mut transaction = match producer.begin("test").await {
         Ok(transaction) => transaction,
         Err(_) => {
            let mut transaction = producer.begin_replace("test", Some(schema), None).await.unwrap();

            // So that a server must see each epoch at its next look.
            transaction.set_settings(&[("refreshSeconds".to_string(), 1.0)].into_iter().collect()).unwrap();
            transaction
         }
      };

      transaction.upsert_value(&json!({ "id": "d", "fields": { "title": { "exact": [ "harbor" ] } } }), None).unwrap();
      transaction.commit().await.unwrap();
   }

   /// Build what is pending through a store, as a host that makes only deltas after epoch 1.
   async fn build(&self, store: Arc<dyn BlobStore>) -> Result<Vec<BuildRecord>> {
      let is_new = get_newest_epoch(self.source.as_ref(), "test").await?.is_none();
      let host = (!is_new).then(|| -> Arc<dyn BuilderHost> { Arc::new(FunctionHost::default()) });

      self.engine(store, host).build("test").await
   }

   async fn mirror(&self, target: Arc<dyn BlobStore>) -> Result<MirrorRecord> {
      let options = MirrorOptions {
         source: self.source.as_ref(),
         target: target.as_ref(),
         clock: self.clock.as_ref(),
         random: &SystemRandom,
         streams: 1,
         deadline_millis: None,
      };

      mirror_index("test", &options).await
   }

   async fn collect(&self, store: Arc<dyn BlobStore>) -> CollectionRecord {
      self.engine(store, None).gc("test").await.unwrap()
   }

   /// Commit one epoch through a store, by the writer of this number, and tell what failed of
   /// its name when the writer reports it.
   async fn commit(&self, writer: Writer, wrap: impl Fn(Arc<dyn BlobStore>) -> Arc<dyn BlobStore>) -> Result<Option<NameFailures>> {
      match writer {
         Writer::Builder => {
            self.write().await;

            let records = self.build(wrap(self.source.clone())).await?;

            assert_eq!(records[0].outcome, BuildOutcome::Committed, "{:?}", records[0].reason);
            Ok(Some(records[0].name_failures.clone()))
         }
         Writer::Rollback => {
            let record = self.engine(wrap(self.source.clone()), None).rollback("test", 1).await?;

            assert_eq!(record.outcome, BuildOutcome::Committed, "{:?}", record.reason);
            Ok(Some(record.name_failures))
         }
         Writer::Delete => {
            self.producer(wrap(self.source.clone())).delete_index("test").await?.expect("an epoch");
            Ok(None)
         }
         Writer::Mirror => {
            self.write().await;
            self.build(self.source.clone()).await?;

            let record = self.mirror(wrap(self.target.clone())).await?;

            assert_eq!(record.outcome, MirrorOutcome::Copied, "{:?}", record.reason);
            Ok(Some(record.name_failures))
         }
      }
   }

   fn get_store(&self, writer: Writer) -> &Arc<MemoryBlobStore> {
      match writer {
         Writer::Mirror => &self.target,
         _ => &self.source,
      }
   }
}

/// Everything that writes a log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Writer {
   Builder,
   Rollback,
   Delete,
   Mirror,
}

const WRITERS: [Writer; 4] = [Writer::Builder, Writer::Rollback, Writer::Delete, Writer::Mirror];

#[tokio::test]
async fn every_writer_names_the_epoch_before_its_log_entry_and_then_drops_the_older_name() {
   for writer in WRITERS {
      let harness = Harness::with_two_epochs().await;
      let calls: Mutex<Option<Arc<CountingBlobStore>>> = Mutex::default();
      let wrap = |inner| -> Arc<dyn BlobStore> {
         let counting = Arc::new(CountingBlobStore::new(inner));

         *calls.lock().unwrap() = Some(counting.clone());
         counting
      };

      assert_eq!(list_names(harness.get_store(writer)), [2], "{writer:?}");
      assert_eq!(harness.commit(writer, wrap).await.unwrap().unwrap_or_default(), NameFailures::default());
      assert_eq!(list_names(harness.get_store(writer)), [3], "{writer:?}");

      let calls = calls.into_inner().unwrap().unwrap().calls();
      let steps: Vec<(StoreOperation, &str)> = calls
         .iter()
         .filter(|call| matches!(call.operation, StoreOperation::PutIfAbsent | StoreOperation::Delete))
         .filter(|call| call.key.starts_with(NAMES_PREFIX) || call.key.contains("/log/"))
         .map(|call| (call.operation, call.key.as_str()))
         .collect();

      assert_eq!(
         steps,
         [
            (StoreOperation::PutIfAbsent, "epochs/test/000000000003"),
            (StoreOperation::PutIfAbsent, "indexes/test/log/000000000003.json"),
            (StoreOperation::Delete, "epochs/test/000000000002"),
         ],
         "{writer:?}"
      );
   }
}

#[tokio::test(start_paused = true)]
async fn a_name_that_fails_never_fails_a_commit_and_is_reported() {
   for writer in WRITERS {
      for fault in [Fault::Refuse, Fault::Hang] {
         for (creates, deletes, names) in [(1, 0, vec![]), (0, 1, vec![2, 3]), (1, 1, vec![2])] {
            let harness = Harness::with_two_epochs().await;
            let operations = [(creates, StoreOperation::PutIfAbsent), (deletes, StoreOperation::Delete)];
            let faults: Vec<_> = operations.iter().filter(|(count, _)| *count == 1).map(|(_, operation)| (*operation, fault)).collect();
            let failures = harness.commit(writer, |inner| Faulty::with(inner, &faults)).await.unwrap();
            let context = format!("{writer:?}, {faults:?}");

            assert_eq!(get_newest_epoch(harness.get_store(writer).as_ref(), "test").await.unwrap(), Some(3), "{context}");
            assert_eq!(list_names(harness.get_store(writer)), names, "{context}");

            if let Some(failures) = failures {
               assert_eq!((failures.creates, failures.deletes, failures.error.is_some()), (creates, deletes, true), "{context}");
            }
         }
      }
   }
}

/// A clock that follows the paused time of a test, as a real one follows real time.
struct PausedClock(tokio::time::Instant);

impl Clock for PausedClock {
   fn now(&self) -> i64 {
      self.0.elapsed().as_millis() as i64
   }
}

#[tokio::test(start_paused = true)]
async fn a_name_that_gets_no_answer_never_costs_the_commit_its_deadline() {
   let store =
      Faulty::with(Arc::new(MemoryBlobStore::new()), &[(StoreOperation::PutIfAbsent, Fault::Hang), (StoreOperation::Delete, Fault::Hang)]);
   let make_entry = |epoch: u64| NewEntry { index_id: "i", epoch, previous: Some(epoch - 1), manifest: Bytes::from_static(b"{}") };

   for (epoch, millis_left) in [(1, 0), (2, 1), (3, 1_999), (4, 2_000), (5, 2_001), (6, 60_000)] {
      let clock = PausedClock(tokio::time::Instant::now());
      let result = write_log_entry(store.as_ref(), make_entry(epoch), Some(Deadline { clock: &clock, at: millis_left })).await.unwrap();
      let CommitResult::Committed(failures) = result else {
         panic!("{result:?} at {millis_left} ms before the deadline");
      };

      assert_eq!((failures.creates, failures.deletes), (1, 1));
      assert!(clock.now() <= 4_100, "a commit waits at most two times for names: {} ms", clock.now());
   }

   let clock = PausedClock(tokio::time::Instant::now());
   let result = write_log_entry(store.as_ref(), make_entry(7), Some(Deadline { clock: &clock, at: -1 })).await.unwrap();

   assert_eq!((result, get_newest_epoch(store.as_ref(), "i").await.unwrap()), (CommitResult::OutOfTime, Some(6)));
}

#[tokio::test]
async fn a_commit_near_its_deadline_creates_the_name_after_the_log_entry() {
   let store = Arc::new(MemoryBlobStore::new());
   let clock = FixedClock::new(START);

   create_name(store.as_ref(), "test", 1).await.unwrap();

   let entry = NewEntry { index_id: "test", epoch: 2, previous: Some(1), manifest: Bytes::from_static(b"{}") };
   let result = write_log_entry(store.as_ref(), entry, Some(Deadline { clock: &clock, at: START + SECOND })).await.unwrap();

   assert_eq!((result, list_names(&store)), (CommitResult::Committed(NameFailures::default()), vec![2]));
}

#[tokio::test]
async fn a_writer_that_dies_after_any_request_leaves_a_name_for_the_newest_epoch() {
   for writer in WRITERS {
      let mut deaths = 0;
      let mut left_over = 0;

      for writes in 1.. {
         let harness = Harness::with_two_epochs().await;
         let dying: Mutex<Option<Arc<Faulty>>> = Mutex::default();
         let wrap = |inner| -> Arc<dyn BlobStore> {
            let store = Faulty::dying_after(inner, writes);

            *dying.lock().unwrap() = Some(store.clone());
            store
         };

         // A death after the log entry can fail the writer, or show only in its report.
         let _ = harness.commit(writer, wrap).await;

         let store = harness.get_store(writer);
         let newest = get_newest_epoch(store.as_ref(), "test").await.unwrap().unwrap();
         let names = list_names(store);

         assert!(names.last() >= Some(&newest), "{writer:?} died after {writes} writes: epoch {newest}, names {names:?}");
         left_over += usize::from(names.len() > 1);

         if !dying.into_inner().unwrap().unwrap().is_dead() {
            break;
         }
         deaths += 1;

         // Whoever comes next goes on, and finds the name of an epoch that nobody finished.
         harness.clock.advance(3 * 60 * MINUTE);
         harness.commit(writer, |inner| inner).await.unwrap();
         assert!(list_names(store).last() == get_newest_epoch(store.as_ref(), "test").await.unwrap().as_ref(), "{writer:?} after {writes}");
      }
      assert!(deaths >= 3 && left_over >= 2, "{writer:?} died at each of its writes: {deaths}, {left_over}");
   }
}

#[tokio::test]
async fn a_writer_that_loses_the_epoch_deletes_no_name() {
   let harness = Harness::with_two_epochs().await;
   let calls = Arc::new(CountingBlobStore::new(harness.source.clone()));

   // Another writer commits epoch 3 while this one builds it.
   struct Beaten {
      inner: Arc<CountingBlobStore>,
      harness_store: Arc<MemoryBlobStore>,
   }

   #[async_trait]
   impl BlobStore for Beaten {
      async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
         self.inner.get(key, range).await
      }

      async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
         self.inner.head(key).await
      }

      async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
         self.inner.list(prefix, options).await
      }

      async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
         if key.contains("/log/") {
            let other = Bytes::from_static(b"another epoch 3");

            create_with_confirmation(self.harness_store.as_ref(), key, other).await?;
         }
         self.inner.put_if_absent(key, body, crc64nvme).await
      }

      async fn delete(&self, key: &str) -> Result<()> {
         self.inner.delete(key).await
      }
   }

   harness.write().await;

   let store = Arc::new(Beaten { inner: calls.clone(), harness_store: harness.source.clone() });
   let records = harness.build(store).await.unwrap();

   assert_eq!((records[0].outcome, records[0].conflicts.commits_lost), (BuildOutcome::CommitLost, 1));
   assert!(!calls.calls().iter().any(|call| call.operation == StoreOperation::Delete && call.key.starts_with(NAMES_PREFIX)));
   assert_eq!(list_names(&harness.source), [2, 3]);
}

#[tokio::test]
async fn a_collection_creates_a_missing_name_and_deletes_only_older_ones() {
   // A builder can be about to commit epoch 3. Its name does not replace that of epoch 2.
   for (before, after, is_created, deleted) in [
      (vec![2], vec![2], false, 0),
      (vec![], vec![2], true, 0),
      (vec![1], vec![2], true, 1),
      (vec![1, 2], vec![2], false, 1),
      (vec![1, 2, 3], vec![2, 3], false, 1),
      (vec![1, 3], vec![2, 3], true, 1),
      (vec![3], vec![2, 3], true, 0),
   ] {
      let harness = Harness::with_two_epochs().await;
      let store = harness.source.as_ref();

      delete_name(store, "test", 2).await.unwrap();
      for epoch in &before {
         create_name(store, "test", *epoch).await.unwrap();
      }

      // The names of another index, whose ID starts the same, are not this one's.
      create_name(store, "test-2", 1).await.unwrap();

      let record = harness.collect(harness.source.clone()).await;

      assert!(store.head(&get_name_key("test-2", 1)).await.unwrap().is_some());
      delete_name(store, "test-2", 1).await.unwrap();
      assert_eq!(list_names(store), after, "from {before:?}");
      assert_eq!((record.is_name_created, record.deleted.epoch_names), (is_created, deleted), "from {before:?}");
      assert_eq!(record.name_failures, NameFailures::default());
   }
}

#[tokio::test(start_paused = true)]
async fn a_name_that_fails_never_stops_a_collection() {
   for fault in [Fault::Refuse, Fault::Hang] {
      for (operation, creates, deletes) in [(StoreOperation::PutIfAbsent, 1, 0), (StoreOperation::Delete, 0, 1)] {
         let harness = Harness::with_two_epochs().await;

         delete_name(harness.source.as_ref(), "test", 2).await.unwrap();
         create_name(harness.source.as_ref(), "test", 1).await.unwrap();
         harness.clock.advance(3 * 60 * MINUTE);

         let record = harness.collect(Faulty::with(harness.source.clone(), &[(operation, fault)])).await;
         let failures = record.name_failures;

         assert_eq!((failures.creates, failures.deletes, failures.error.is_some()), (creates, deletes, true), "{operation:?} {fault:?}");
         assert_eq!(record.epoch, 2, "the rest of the run is done");
      }
   }

   let harness = Harness::with_two_epochs().await;
   let record = harness.collect(Faulty::with(harness.source.clone(), &[(StoreOperation::List, Fault::Refuse)])).await;

   assert_eq!((record.epoch, record.name_failures.creates, record.name_failures.error.is_some()), (2, 1, true));
}

/// A store that lets another process run before each request.
struct Stepped(Arc<dyn BlobStore>);

/// End this turn of the process: its next one goes on from here. Tokio's `yield_now` wakes a
/// task only when the runtime gets its turn, and the model never gives it one.
async fn step() {
   let mut is_next_turn = false;

   std::future::poll_fn(|context| {
      if is_next_turn {
         return Poll::Ready(());
      }

      is_next_turn = true;
      context.waker().wake_by_ref();
      Poll::Pending
   })
   .await;
}

#[async_trait]
impl BlobStore for Stepped {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      step().await;
      self.0.get(key, range).await
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      step().await;
      self.0.head(key).await
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      step().await;
      self.0.list(prefix, options).await
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      step().await;

      match key.starts_with(NAMES_PREFIX) {
         true => self.0.put_if_absent(key, body, crc64nvme).await,
         false => {
            let result = self.0.put_if_absent(key, body, crc64nvme).await;

            // A process can also die between a request and its answer.
            step().await;
            result
         }
      }
   }

   async fn delete(&self, key: &str) -> Result<()> {
      step().await;
      self.0.delete(key).await
   }
}

/// Random numbers that a seed repeats.
struct Dice(u64);

impl Dice {
   fn roll(&mut self, sides: usize) -> usize {
      self.0 ^= self.0 << 13;
      self.0 ^= self.0 >> 7;
      self.0 ^= self.0 << 17;
      (self.0 % sides as u64) as usize
   }
}

/// A server that watches one of the two stores.
struct Watcher {
   store: Arc<MemoryBlobStore>,
   engine: Engine,
}

impl Watcher {
   fn new(harness: &Harness, store: &Arc<MemoryBlobStore>) -> Watcher {
      let engine = Engine::new(EngineOptions {
         clock: Some(harness.clock.clone()),
         epoch_list_interval_millis: Some(SECOND),
         ..EngineOptions::with_one_tier(store.clone())
      });

      Watcher { store: store.clone(), engine }
   }

   /// Look for the newest epoch. Returns the newest one in the log, and the one found.
   async fn look(&self, harness: &Harness) -> (u64, u64) {
      let newest = get_newest_epoch(self.store.as_ref(), "test").await.unwrap().unwrap();

      harness.clock.advance(SECOND);
      self.engine.list_epoch_names().await.unwrap();

      let found = self.engine.find_newest_epoch("test").await.unwrap();

      // This reads the manifest, as a search does. It fails when the epoch deletes the index.
      let _ = self.engine.list_epoch_objects("test", found).await;
      (newest, found)
   }
}

/// Look directly after a writer died, and again when the backup is due. Returns whether the
/// names hid the newest epoch until then. The watcher must count it in that case only.
async fn is_found_by_backup(watcher: &Watcher, harness: &Harness, context: &str) -> bool {
   let (newest, found) = watcher.look(harness).await;

   harness.clock.advance(60 * MINUTE);

   let (_, found_later) = watcher.look(harness).await;
   let is_hidden = found < newest;

   assert_eq!(found_later, newest, "{context}");
   assert_eq!(watcher.engine.take_epoch_counts().found_by_backup, u64::from(is_hidden), "{context}");
   is_hidden
}

#[tokio::test]
async fn the_backup_finds_and_counts_the_epoch_of_a_writer_that_died_without_its_name() {
   for writer in WRITERS {
      let mut hidden = 0;

      for writes in 1.. {
         let harness = Harness::with_two_epochs().await;
         let store = harness.get_store(writer);
         let watcher = Watcher::new(&harness, store);
         let dying: Mutex<Option<Arc<Faulty>>> = Mutex::default();
         let wrap = |inner| -> Arc<dyn BlobStore> {
            let store = Faulty::dying_after(inner, writes);

            store.set(&[(StoreOperation::PutIfAbsent, Fault::Refuse)]);
            *dying.lock().unwrap() = Some(store.clone());
            store
         };

         assert_eq!(watcher.look(&harness).await, (2, 2));

         let _ = harness.commit(writer, wrap).await;

         hidden += usize::from(is_found_by_backup(&watcher, &harness, &format!("{writer:?} died after {writes} writes")).await);

         if !dying.into_inner().unwrap().unwrap().is_dead() {
            break;
         }
      }
      assert!(hidden > 0, "{writer:?} never died between its log entry and the delete of the older name");
   }
}

#[tokio::test]
async fn the_backup_finds_and_counts_the_epoch_of_a_writer_that_died_near_its_deadline() {
   let harness = Harness::with_two_epochs().await;
   let watcher = Watcher::new(&harness, &harness.source);
   let manifest = harness.source.get("indexes/test/log/000000000002.json", None).await.unwrap();
   let entry = NewEntry { index_id: "test", epoch: 3, previous: Some(2), manifest };

   assert_eq!(watcher.look(&harness).await, (2, 2));

   // There is no time for the first create, so the only write before the death is the entry.
   let deadline = Deadline { clock: harness.clock.as_ref(), at: harness.clock.now() + SECOND };
   let result = write_log_entry(Faulty::dying_after(harness.source.clone(), 1).as_ref(), entry, Some(deadline)).await;

   assert!(matches!(result, Ok(CommitResult::Committed(_))), "{result:?}");
   assert_eq!(list_names(&harness.source), [2]);
   assert!(is_found_by_backup(&watcher, &harness, "near the deadline").await);
}

type Process<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

/// Start a random process that writes or cleans. Its result does not matter: it can lose, find
/// nothing to do, or be refused.
fn start_process<'a>(harness: &'a Harness, dice: &mut Dice, faults: &'a [(StoreOperation, Fault)]) -> Process<'a> {
   let wrap = |store: &Arc<MemoryBlobStore>| -> Arc<dyn BlobStore> { Arc::new(Stepped(Faulty::with(store.clone(), faults))) };
   let (source, target) = (wrap(&harness.source), wrap(&harness.target));

   match dice.roll(8) {
      0..=2 => Box::pin(async move { drop(harness.build(source).await) }),
      3 => Box::pin(async move { drop(harness.engine(source, None).rollback("test", 2).await) }),
      4 => Box::pin(async move { drop(harness.producer(source).delete_index("test").await) }),
      5 => Box::pin(async move { drop(harness.engine(source, None).gc("test").await) }),
      6 => Box::pin(async move { drop(harness.engine(target, None).gc("test").await) }),
      _ => Box::pin(async move { drop(harness.mirror(target).await) }),
   }
}

/// Run three rounds of processes that race, and look after each request. In each turn, a
/// process dies with this chance, in percent. Returns how many epochs the processes
/// committed, how many looks were behind, and how many listings of a log the watchers needed.
async fn run_model(seed: u64, death_chance: usize, faults: &[(StoreOperation, Fault)]) -> (u64, u64, u64) {
   let harness = Harness::with_two_epochs().await;
   let watchers = [Watcher::new(&harness, &harness.source), Watcher::new(&harness, &harness.target)];
   let mut dice = Dice(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
   let mut behind = 0;

   for _ in 0..3 {
      harness.write().await;

      let mut processes: Vec<Process> = (0..2 + dice.roll(3)).map(|_| start_process(&harness, &mut dice, faults)).collect();

      while !processes.is_empty() {
         let number = dice.roll(processes.len());
         let is_done = futures::poll!(processes[number].as_mut()).is_ready();

         if is_done || dice.roll(100) < death_chance {
            drop(processes.swap_remove(number));
         }

         for watcher in &watchers {
            let names = list_names(&watcher.store);
            let (newest, found) = watcher.look(&harness).await;

            behind += u64::from(found < newest);
            assert!(found <= newest, "seed {seed}: epoch {found} is used, and the newest is {newest}");
            assert!(!faults.is_empty() || names.last() >= Some(&newest), "seed {seed}: epoch {newest}, names {names:?}");
         }
      }

      // An index whose new name failed has no name, and so uses its log.
      if death_chance == 0 && !faults.iter().any(|(operation, _)| *operation == StoreOperation::Delete) {
         for watcher in &watchers {
            let (newest, found) = watcher.look(&harness).await;

            assert_eq!(found, newest, "seed {seed}: after the round");
         }
      }

      // The claim of a builder that died ends.
      harness.clock.advance(3 * 60 * MINUTE);
   }

   let lists = watchers.iter().map(|watcher| watcher.engine.take_epoch_counts().log_lists).sum();

   for watcher in &watchers {
      harness.collect(watcher.store.clone()).await;

      let (newest, found) = watcher.look(&harness).await;
      let names = list_names(&watcher.store);

      assert_eq!(found, newest, "seed {seed}: one collection repairs the names");
      assert!(names[0] >= newest, "seed {seed}: epoch {newest}, names {names:?}");
   }

   (get_newest_epoch(harness.source.as_ref(), "test").await.unwrap().unwrap() - 2, behind, lists)
}

async fn run_models(seeds: std::ops::Range<u64>, death_chance: usize, faults: &[(StoreOperation, Fault)]) -> (u64, u64, u64) {
   let mut totals = (0, 0, 0);

   for seed in seeds.clone() {
      let (epochs, behind, lists) = run_model(seed, death_chance, faults).await;

      totals = (totals.0 + epochs, totals.1 + behind, totals.2 + lists);
   }

   println!("seeds {seeds:?}: {} epochs, {} looks behind, {} listings of a log", totals.0, totals.1, totals.2);
   totals
}

#[tokio::test]
async fn no_order_of_requests_and_no_crash_hides_an_epoch() {
   let (epochs, behind, _) = run_models(1..150, 1, &[]).await;

   assert!(epochs > 200, "{epochs} epochs");
   assert_eq!(behind, 0);
}

#[tokio::test]
async fn a_collection_repairs_what_failed_creates_of_names_left() {
   let faults = [(StoreOperation::PutIfAbsent, Fault::Refuse)];

   run_models(1000..1030, 0, &faults).await;
   run_models(1030..1060, 1, &faults).await;

   let faults = [(StoreOperation::PutIfAbsent, Fault::Refuse), (StoreOperation::Delete, Fault::Refuse)];
   let (_, behind, _) = run_models(2000..2030, 1, &faults).await;

   assert!(behind > 0, "old names hide epochs until the collection");
}
