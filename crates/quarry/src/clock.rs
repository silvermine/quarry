//! The engine's injectable source of the current time.

use std::time::{SystemTime, UNIX_EPOCH};

/// The engine's source of the current time. Injected so tests can control time exactly;
/// storage times never come from here (docs/storage.md).
pub trait Clock: Send + Sync {
   /// Milliseconds since the Unix epoch.
   fn now(&self) -> i64;

   /// The same as `now`, under the name the writing modules use.
   fn now_millis(&self) -> i64 {
      self.now()
   }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
   fn now(&self) -> i64 {
      SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_millis() as i64).unwrap_or(0)
   }
}

pub static SYSTEM_CLOCK: SystemClock = SystemClock;
