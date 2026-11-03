//! A clock whose time a test sets and advances explicitly.

use std::sync::atomic::{AtomicI64, Ordering};

use crate::clock::Clock;

#[derive(Debug, Default)]
pub struct FixedClock {
   now: AtomicI64,
}

impl FixedClock {
   pub fn new(start_millis: i64) -> FixedClock {
      FixedClock { now: AtomicI64::new(start_millis) }
   }

   pub fn set(&self, time_millis: i64) {
      self.now.store(time_millis, Ordering::SeqCst);
   }

   pub fn advance(&self, millis: i64) {
      self.now.fetch_add(millis, Ordering::SeqCst);
   }
}

impl Clock for FixedClock {
   fn now(&self) -> i64 {
      self.now.load(Ordering::SeqCst)
   }
}
