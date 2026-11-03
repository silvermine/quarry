//! `quarry build --watch`: the local change sources (docs/run-modes.md#change-sources)
//! and the loop that builds every index they wake. Wake-ups are hints, since the builder
//! always lists the window behind its watermark, so a missed one only delays a build
//! until the next sweep.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use notify::{EventKind, RecursiveMode, Watcher};
use quarry::build::log::list_all;
use quarry::engine::Engine;
use quarry::storage::blob_store::BlobStore;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;

use crate::print_json;
use crate::stores::{Stores, Tiers};

const DEBOUNCE: Duration = Duration::from_millis(200);
const CHANGES_PREFIX: &str = "changes/";
const COMMITS_DIR: &str = "commits";

pub struct WatchOptions {
   pub sweep: Duration,
   pub poll: Duration,
}

/// Runs until the process is stopped.
pub async fn watch_and_build(engine: Arc<Engine>, stores: &Stores, options: WatchOptions) -> Result<(), String> {
   let (wakes, raw) = unbounded_channel::<String>();
   let (debounced_tx, mut debounced) = unbounded_channel::<String>();

   // Dropping the watcher would stop it, so it is held until the end.
   let _watcher = match &stores.tiers {
      Tiers::Local { durable_root, .. } => {
         let changes = durable_root.join("changes");

         eprintln!("quarry watching {}", changes.display());
         Some(start_fs_watcher(changes, wakes.clone())?)
      }
      Tiers::Remote => {
         eprintln!("quarry polling for commit records every {} seconds", options.poll.as_secs_f64());
         tokio::spawn(poll(stores.durable.clone(), options.poll, wakes.clone()));
         None
      }
   };

   tokio::spawn(sweep(stores.durable.clone(), options.sweep, wakes));
   tokio::spawn(debounce(raw, debounced_tx));

   let builds = Arc::new(Builds::default());

   // A build future is not `Send`, so builds run as local tasks on this thread; their
   // storage calls still overlap.
   let local = tokio::task::LocalSet::new();

   local
      .run_until(async move {
         while let Some(index_id) = debounced.recv().await {
            builds.wake(&engine, index_id);
         }
      })
      .await;
   Ok(())
}

/// The builds running now. A wake-up during an index's build runs it once more after,
/// so a commit record written mid-build is not left to the sweep.
#[derive(Default)]
struct Builds {
   rerun_by_index: Mutex<HashMap<String, bool>>,
}

impl Builds {
   fn wake(self: &Arc<Self>, engine: &Arc<Engine>, index_id: String) {
      {
         let mut running = self.rerun_by_index.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

         if let Some(rerun) = running.get_mut(&index_id) {
            *rerun = true;
            return;
         }

         running.insert(index_id.clone(), false);
      }

      let builds = self.clone();
      let engine = engine.clone();

      tokio::task::spawn_local(async move {
         loop {
            run_build(&engine, &index_id).await;

            let mut running = builds.rerun_by_index.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

            if running.get(&index_id) != Some(&true) {
               running.remove(&index_id);
               return;
            }

            running.insert(index_id.clone(), false);
         }
      });
   }
}

async fn run_build(engine: &Engine, index_id: &str) {
   match engine.build(index_id).await {
      Ok(records) => {
         for record in records {
            let value = serde_json::to_value(&record).unwrap_or_default();

            if value.get("outcome").and_then(|outcome| outcome.as_str()) != Some("nothingPending") {
               print_json(&value);
            }
         }
      }
      Err(err) => eprintln!("build of {index_id} failed: {err}"),
   }
}

/// Coalesces a burst of wake-ups for one index into one, `DEBOUNCE` after the last.
async fn debounce(mut raw: UnboundedReceiver<String>, out: UnboundedSender<String>) {
   let mut deadlines: HashMap<String, Instant> = HashMap::new();

   loop {
      let next = deadlines.values().min().copied();
      let received = match next {
         Some(deadline) => tokio::select! {
            received = raw.recv() => received.map(Some),
            _ = tokio::time::sleep_until(deadline) => Some(None),
         },
         None => raw.recv().await.map(Some),
      };

      match received {
         None => return,
         Some(Some(index_id)) => {
            deadlines.insert(index_id, Instant::now() + DEBOUNCE);
         }
         Some(None) => {
            let now = Instant::now();
            let due: Vec<String> = deadlines.iter().filter(|(_, at)| **at <= now).map(|(id, _)| id.clone()).collect();

            for index_id in due {
               deadlines.remove(&index_id);

               if out.send(index_id).is_err() {
                  return;
               }
            }
         }
      }
   }
}

/// Every index with a change folder, from a delimited listing of `changes/`.
async fn list_index_ids(durable: &dyn BlobStore) -> quarry::errors::Result<Vec<String>> {
   let listing = list_all(durable, CHANGES_PREFIX, None, Some("/")).await?;
   let ids = listing.prefixes.iter().filter_map(|prefix| prefix.strip_prefix(CHANGES_PREFIX)?.strip_suffix('/'));

   Ok(ids.filter(|id| !id.is_empty() && !id.starts_with('.')).map(str::to_string).collect())
}

/// The scheduled sweep: wakes every index now and then every `period`.
async fn sweep(durable: Arc<dyn BlobStore>, period: Duration, wakes: UnboundedSender<String>) {
   let mut timer = tokio::time::interval(period);

   loop {
      timer.tick().await;

      match list_index_ids(&*durable).await {
         Ok(ids) => {
            for index_id in ids {
               let _ = wakes.send(index_id);
            }
         }
         Err(err) => eprintln!("change sweep failed: {err}"),
      }
   }
}

/// The poller for remote storage: wakes each index with commit records newer than the
/// newest one it has seen. The first poll wakes every index that has any, which the
/// sweep does at startup anyway.
async fn poll(durable: Arc<dyn BlobStore>, period: Duration, wakes: UnboundedSender<String>) {
   let mut newest_by_index: HashMap<String, String> = HashMap::new();
   let mut timer = tokio::time::interval(period);

   loop {
      timer.tick().await;

      let ids = match list_index_ids(&*durable).await {
         Ok(ids) => ids,
         Err(err) => {
            eprintln!("commit poll failed: {err}");
            continue;
         }
      };

      for index_id in ids {
         let prefix = format!("{CHANGES_PREFIX}{index_id}/{COMMITS_DIR}/");
         let after = newest_by_index.get(&index_id).map(String::as_str);

         match list_all(&*durable, &prefix, after, None).await {
            Ok(listing) => {
               if let Some(last) = listing.entries.last() {
                  newest_by_index.insert(index_id.clone(), last.key.clone());
                  let _ = wakes.send(index_id);
               }
            }
            Err(err) => eprintln!("commit poll of {index_id} failed: {err}"),
         }
      }
   }
}

fn is_commit_record_name(name: &str) -> bool {
   name.ends_with(".json") && !name.starts_with('.')
}

fn is_visible_name(name: &str) -> bool {
   !name.is_empty() && !name.starts_with('.')
}

/// The path's components below the changes directory, when they are all plain names.
fn relative_names(changes: &Path, path: &Path) -> Option<Vec<String>> {
   let relative = path.strip_prefix(changes).ok()?;

   relative
      .components()
      .map(|component| match component {
         Component::Normal(name) => name.to_str().map(str::to_string),
         _ => None,
      })
      .collect()
}

/// What one changed path means for the watcher.
#[derive(Debug, PartialEq, Eq)]
enum PathRole {
   IndexDir(String),
   CommitsDir(String),
   CommitRecord(String),
   Other,
}

fn classify(changes: &Path, path: &Path) -> PathRole {
   let Some(names) = relative_names(changes, path) else {
      return PathRole::Other;
   };

   match names.as_slice() {
      [index] if is_visible_name(index) => PathRole::IndexDir(index.clone()),
      [index, dir] if is_visible_name(index) && dir == COMMITS_DIR => PathRole::CommitsDir(index.clone()),
      [index, dir, name] if is_visible_name(index) && dir == COMMITS_DIR && is_commit_record_name(name) => {
         PathRole::CommitRecord(index.clone())
      }
      _ => PathRole::Other,
   }
}

type SharedWatcher = Arc<Mutex<notify::RecommendedWatcher>>;

fn start_fs_watcher(changes: PathBuf, wakes: UnboundedSender<String>) -> Result<SharedWatcher, String> {
   std::fs::create_dir_all(&changes).map_err(|err| format!("cannot create {}: {err}", changes.display()))?;

   let (events_tx, events) = unbounded_channel::<notify::Result<notify::Event>>();
   let mut watcher = notify::recommended_watcher(move |event| {
      let _ = events_tx.send(event);
   })
   .map_err(|err| format!("cannot watch {}: {err}", changes.display()))?;
   let tree = WatchedTree { changes, wakes };

   tree.watch_initial(&mut watcher)?;

   let watcher = Arc::new(Mutex::new(watcher));

   tokio::spawn(tree.handle_events(events, watcher.clone()));
   Ok(watcher)
}

struct WatchedTree {
   changes: PathBuf,
   wakes: UnboundedSender<String>,
}

impl WatchedTree {
   /// macOS watches the whole tree through FSEvents. Elsewhere, inotify watches one
   /// directory at a time, so only `changes/`, each index folder, and each `commits/`
   /// folder are watched, never a parts folder.
   fn watch_initial(&self, watcher: &mut impl Watcher) -> Result<(), String> {
      if cfg!(target_os = "macos") {
         return watcher.watch(&self.changes, RecursiveMode::Recursive).map_err(|err| format!("cannot watch changes: {err}"));
      }

      watcher.watch(&self.changes, RecursiveMode::NonRecursive).map_err(|err| format!("cannot watch changes: {err}"))?;

      for index_dir in list_dirs(&self.changes) {
         self.watch_index_dir(watcher, &index_dir);
      }

      Ok(())
   }

   fn watch_index_dir(&self, watcher: &mut impl Watcher, index_dir: &Path) {
      if watcher.watch(index_dir, RecursiveMode::NonRecursive).is_err() {
         return;
      }

      let commits = index_dir.join(COMMITS_DIR);

      if commits.is_dir() {
         self.watch_commits_dir(watcher, &commits);
      }
   }

   /// Watches a commits folder, then lists it, which catches any commit record written
   /// before the watch existed.
   fn watch_commits_dir(&self, watcher: &mut impl Watcher, commits: &Path) {
      let _ = watcher.watch(commits, RecursiveMode::NonRecursive);

      let has_records = std::fs::read_dir(commits)
         .map(|entries| entries.flatten().any(|entry| entry.file_name().to_str().is_some_and(is_commit_record_name)))
         .unwrap_or(false);

      if let (true, PathRole::CommitsDir(index_id)) = (has_records, classify(&self.changes, commits)) {
         let _ = self.wakes.send(index_id);
      }
   }

   async fn handle_events(self, mut events: UnboundedReceiver<notify::Result<notify::Event>>, watcher: SharedWatcher) {
      // FSEvents already watches the whole tree.
      let adds_watches = !cfg!(target_os = "macos");

      while let Some(event) = events.recv().await {
         let event = match event {
            Ok(event) => event,
            Err(err) => {
               eprintln!("file-system watch failed: {err}");
               continue;
            }
         };
         let is_create = matches!(event.kind, EventKind::Create(_));

         for path in &event.paths {
            match classify(&self.changes, path) {
               PathRole::CommitRecord(index_id) => {
                  let _ = self.wakes.send(index_id);
               }
               PathRole::IndexDir(_) if is_create && adds_watches => {
                  self.watch_index_dir(&mut *watcher.lock().unwrap_or_else(|poisoned| poisoned.into_inner()), path);
               }
               PathRole::CommitsDir(_) if is_create && adds_watches => {
                  self.watch_commits_dir(&mut *watcher.lock().unwrap_or_else(|poisoned| poisoned.into_inner()), path);
               }
               _ => {}
            }
         }
      }
   }
}

fn list_dirs(dir: &Path) -> Vec<PathBuf> {
   let Ok(entries) = std::fs::read_dir(dir) else {
      return Vec::new();
   };

   entries
      .flatten()
      .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
      .filter(|entry| entry.file_name().to_str().is_some_and(is_visible_name))
      .map(|entry| entry.path())
      .collect()
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn classifies_only_commit_records_as_wake_ups() {
      let changes = Path::new("/data/durable/changes");

      assert_eq!(classify(changes, &changes.join("articles")), PathRole::IndexDir("articles".to_string()));
      assert_eq!(classify(changes, &changes.join("articles/commits")), PathRole::CommitsDir("articles".to_string()));
      assert_eq!(classify(changes, &changes.join("articles/commits/2Ia7Lk.json")), PathRole::CommitRecord("articles".to_string()));
      assert_eq!(classify(changes, &changes.join("articles/commits/.tmp-1")), PathRole::Other);
      assert_eq!(classify(changes, &changes.join("articles/commits/2Ia7Lk.json.crc")), PathRole::Other);
      assert_eq!(classify(changes, &changes.join("articles/parts/2Ia7Lk/00001.jsonl")), PathRole::Other);
      assert_eq!(classify(changes, &changes.join(".tmp-2")), PathRole::Other);
      assert_eq!(classify(changes, Path::new("/elsewhere/x.json")), PathRole::Other);
   }

   #[tokio::test]
   async fn debounces_a_burst_into_one_wake_up() {
      let (raw_tx, raw) = unbounded_channel();
      let (out_tx, mut out) = unbounded_channel();

      tokio::spawn(debounce(raw, out_tx));

      for _ in 0..5 {
         raw_tx.send("a".to_string()).unwrap();
      }
      raw_tx.send("b".to_string()).unwrap();

      let mut woken = vec![out.recv().await.unwrap(), out.recv().await.unwrap()];

      woken.sort();
      assert_eq!(woken, ["a", "b"]);
      assert!(tokio::time::timeout(DEBOUNCE * 2, out.recv()).await.is_err());
   }
}
