//! Work after each response on AWS Lambda (docs/lambda.md#work-after-each-response). The
//! extension belongs to the process, not to one `Quarry`: Lambda takes its registration
//! only while the function starts, which is before a program can wait for `open`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use quarry::storage::replica_store::ReplicaStore;
use quarry_after_response::{is_on_lambda, start_blocking, Responses};

static RESPONSES: OnceLock<Responses> = OnceLock::new();

/// The local replicas of this process, whose copies are the work after a response.
static REPLICAS: Mutex<Vec<Weak<ReplicaStore>>> = Mutex::new(Vec::new());

/// Listings of warm indexes that run now, each of which queues copies when it ends.
static SEEDINGS: AtomicUsize = AtomicUsize::new(0);

fn lock_replicas() -> std::sync::MutexGuard<'static, Vec<Weak<ReplicaStore>>> {
   REPLICAS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Counts a replica's copies as work after a response.
pub fn watch(replica: &Arc<ReplicaStore>) {
   lock_replicas().push(Arc::downgrade(replica));
}

/// Counts a listing of warm indexes as work after a response until the guard is dropped.
pub struct Seeding;

impl Seeding {
   pub fn begin() -> Seeding {
      SEEDINGS.fetch_add(1, Ordering::SeqCst);
      Seeding
   }
}

impl Drop for Seeding {
   fn drop(&mut self) {
      SEEDINGS.fetch_sub(1, Ordering::SeqCst);
   }
}

fn is_busy() -> bool {
   SEEDINGS.load(Ordering::SeqCst) > 0
      || lock_replicas().iter().any(|replica| replica.upgrade().is_some_and(|replica| replica.is_copying()))
}

/// Registers the extension once. `Ok(false)` outside Lambda, where there is nothing to
/// register with.
pub fn start(budget: Duration) -> Result<bool, String> {
   if !is_on_lambda() {
      return Ok(false);
   }

   if RESPONSES.get().is_some() {
      return Ok(true);
   }

   let responses = start_blocking(budget, is_busy).map_err(|err| err.to_string())?;
   let _ = RESPONSES.set(responses);

   Ok(true)
}

/// Tells the extension that the handler's response has gone.
pub fn record_response() {
   if let Some(responses) = RESPONSES.get() {
      responses.record();
   }
}

pub fn is_started() -> bool {
   RESPONSES.get().is_some()
}
