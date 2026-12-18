//! The task host: runs one stored rebuild or merge task (a counting stage's parts or
//! segment, or one segment's write) for the build coordinator, which invokes one of these
//! per task. The event is the task as the builder stored it.

use std::sync::Arc;
use std::time::Instant;

use lambda_runtime::Diagnostic;
use quarry::build::rebuild_job::RebuildTask;
use quarry::engine::{Engine, EngineOptions};
use quarry::storage::s3_blob_store::S3BlobStore;
use quarry::storage::s3_client::make_s3_client;
use serde_json::{json, Value};

use crate::{failure, log_and_fail, log_failure, millis_since, Settings};

pub struct TaskHost {
   engine: Engine,
}

impl TaskHost {
   pub async fn new(settings: Settings) -> TaskHost {
      let client = make_s3_client(None).await;
      let durable = Arc::new(S3BlobStore::new(client.clone(), settings.durable_bucket));
      let serving = Arc::new(S3BlobStore::new(client, settings.serving_bucket));

      let options = EngineOptions {
         max_segment_units: settings.max_segment_units,
         max_segment_bytes: settings.max_segment_bytes,
         has_one_tier: settings.has_one_bucket,
         ..EngineOptions::new(durable, serving)
      };

      TaskHost { engine: Engine::new(options) }
   }

   pub async fn handle(&self, payload: Value) -> Result<Value, Diagnostic> {
      let started = Instant::now();
      let task: RebuildTask = serde_json::from_value(payload).map_err(|err| {
         log_failure("task", None, &err);
         failure(format!("not a rebuild task: {err}"))
      })?;
      let index = task.index_id.clone();

      self.engine.run_rebuild_task(task).await.map_err(log_and_fail("task", Some(&index)))?;
      Ok(json!({ "ms": millis_since(started) }))
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::testing::{take_lines, BrokenStore};

   #[tokio::test]
   async fn logs_why_a_task_failed() {
      let host = TaskHost { engine: Engine::new(EngineOptions::with_one_tier(Arc::new(BrokenStore))) };
      let task = json!({ "indexId": "news", "commit": "2Ia7Lk", "parentEpoch": 0, "stage": "scan", "index": 0 });

      host.handle(task).await.unwrap_err();
      host.handle(json!({})).await.unwrap_err();

      let lines = take_lines();

      assert_eq!(lines.len(), 2, "{lines:?}");
      assert_eq!(lines[0], json!({ "failed": "task", "indexId": "news", "error": "no store" }));
      assert_eq!((&lines[1]["failed"], lines[1].get("indexId")), (&json!("task"), None));
   }
}
