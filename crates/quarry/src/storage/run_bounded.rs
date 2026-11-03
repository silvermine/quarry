//! Bounded concurrency for object-store requests. Each request carries its own latency,
//! so writing or reading many small objects one at a time spends most of its time waiting.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use futures::stream::{self, StreamExt, TryStreamExt};

use crate::errors::Result;

/// Object writes in flight at once while a builder writes an epoch.
pub const WRITE_CONCURRENCY: usize = 16;

/// Runs a task for each item with at most `limit` running at once, starting items in
/// order, and stops starting new tasks once one returns false. Tasks already running when
/// one stops still finish. Returns false when a task stopped the run. The first error
/// fails the run and drops the tasks still in flight.
pub async fn run_bounded<'a, T, F, Fut>(items: &'a [T], limit: usize, task: F) -> Result<bool>
where
   T: Sync,
   F: Fn(&'a T) -> Fut,
   Fut: Future<Output = Result<bool>>,
{
   let next = AtomicUsize::new(0);
   let stopped = AtomicBool::new(false);

   let worker = || async {
      while !stopped.load(Ordering::SeqCst) {
         let Some(item) = items.get(next.fetch_add(1, Ordering::SeqCst)) else {
            break;
         };

         if !task(item).await? {
            stopped.store(true, Ordering::SeqCst);
         }
      }

      Result::Ok(())
   };

   futures::future::try_join_all((0..limit.min(items.len())).map(|_| worker())).await?;

   Ok(!stopped.load(Ordering::SeqCst))
}

/// Maps items through an async function with at most `limit` calls in flight, keeping
/// the results in item order.
pub async fn map_bounded<'a, T, R, F, Fut>(items: &'a [T], limit: usize, map: F) -> Result<Vec<R>>
where
   F: Fn(&'a T) -> Fut,
   Fut: Future<Output = Result<R>>,
{
   stream::iter(items).map(map).buffered(limit.max(1)).try_collect().await
}

/// Reads objects with at most `limit` reads in flight, returning them in key order.
pub async fn read_bounded<'a, K, F, Fut>(keys: &'a [K], limit: usize, read: F) -> Result<Vec<bytes::Bytes>>
where
   F: Fn(&'a K) -> Fut,
   Fut: Future<Output = Result<bytes::Bytes>>,
{
   map_bounded(keys, limit, read).await
}

#[cfg(test)]
mod tests {
   use super::*;
   use std::sync::atomic::AtomicUsize;

   #[tokio::test]
   async fn bounds_and_stops() {
      let items: Vec<usize> = (0..50).collect();
      let running = AtomicUsize::new(0);
      let peak = AtomicUsize::new(0);
      let started = AtomicUsize::new(0);

      let finished = run_bounded(&items, 4, |&item| {
         let (running, peak, started) = (&running, &peak, &started);

         async move {
            started.fetch_add(1, Ordering::SeqCst);
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;

            peak.fetch_max(now, Ordering::SeqCst);
            tokio::task::yield_now().await;
            running.fetch_sub(1, Ordering::SeqCst);
            Ok(item != 10)
         }
      })
      .await
      .unwrap();

      assert!(!finished);
      assert!(peak.load(Ordering::SeqCst) <= 4);
      assert!(started.load(Ordering::SeqCst) < 50);

      let all = run_bounded(&items, 4, |_| async { Ok(true) }).await.unwrap();

      assert!(all);
      assert!(run_bounded(&[] as &[usize], 4, |_| async { Ok(false) }).await.unwrap());

      let doubled = map_bounded(&items, 3, |&item| async move { Ok(item * 2) }).await.unwrap();

      assert_eq!(doubled, items.iter().map(|item| item * 2).collect::<Vec<_>>());
   }
}
