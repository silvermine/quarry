//! The query host: answers one search (`{request, mode}`) or one get by ID
//! (`{get: {index, ids, epoch, claims}, mode}`) per invocation, and reports the wall and
//! processor time it took inside the function. `mode` picks what the call reuses:
//!
//! * `cold` uses a new engine, new S3 clients, and a new serving store, so nothing is
//!   cached and no connection is open;
//! * `coldcache` uses a new engine over this environment's S3 client and serving store,
//!   so nothing is cached but connections (and the serving tier's S3 Express session)
//!   are open;
//! * `warm` reuses this environment's engine.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use lambda_runtime::Diagnostic;
use quarry::engine::{Engine, EngineOptions};
use quarry::query::request::{Claim, SearchRequest};
use quarry::storage::blob_store::BlobStore;
use quarry::storage::express_store::ExpressStore;
use quarry::storage::s3_blob_store::S3BlobStore;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::{cpu_millis, failure, loaded_at, make_s3_client, millis_since, Settings};

static INVOCATIONS: AtomicUsize = AtomicUsize::new(0);

#[derive(Deserialize)]
struct QueryEvent {
   request: Option<Value>,
   get: Option<GetEvent>,
   mode: Option<String>,
}

#[derive(Deserialize)]
struct GetEvent {
   index: String,
   ids: Vec<String>,
   epoch: Option<u64>,
   claims: Option<Vec<Claim>>,
}

/// An S3 client and the serving store over it, which a long-lived host keeps across
/// engines.
#[derive(Clone)]
struct Tiers {
   client: aws_sdk_s3::Client,
   serving: Arc<dyn BlobStore>,
}

pub struct QueryHost {
   settings: Settings,
   shared: Mutex<Option<Tiers>>,
   warm: Mutex<Option<Arc<Engine>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
   mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl QueryHost {
   pub fn new(settings: Settings) -> QueryHost {
      QueryHost { settings, shared: Mutex::new(None), warm: Mutex::new(None) }
   }

   async fn make_tiers(&self) -> Tiers {
      let client = make_s3_client().await;
      let region = client.config().region().map(|region| region.to_string()).unwrap_or_else(|| "us-east-1".to_string());
      let serving: Arc<dyn BlobStore> =
         Arc::new(ExpressStore::new(client.clone(), self.settings.serving_bucket.clone(), region, self.settings.max_sockets));

      Tiers { client, serving }
   }

   async fn get_shared(&self) -> Tiers {
      if let Some(tiers) = lock(&self.shared).clone() {
         return tiers;
      }

      let tiers = self.make_tiers().await;

      *lock(&self.shared) = Some(tiers.clone());
      tiers
   }

   fn make_engine(&self, tiers: &Tiers) -> Engine {
      let durable: Arc<dyn BlobStore> = Arc::new(S3BlobStore::new(tiers.client.clone(), self.settings.durable_bucket.clone()));

      // A cold query lists the commit log on the durable tier before it touches the
      // serving tier, so open the serving tier's connection and S3 Express session
      // meanwhile.
      if self.settings.warm_serving {
         let serving = tiers.serving.clone();

         tokio::spawn(async move {
            let _ = serving.head("warm").await;
         });
      }

      Engine::new(EngineOptions { cache_bytes: self.settings.cache_bytes, ..EngineOptions::new(durable, tiers.serving.clone()) })
   }

   async fn get_engine(&self, mode: &str) -> Arc<Engine> {
      if mode == "warm" {
         if let Some(engine) = lock(&self.warm).clone() {
            return engine;
         }

         let engine = Arc::new(self.make_engine(&self.get_shared().await));

         *lock(&self.warm) = Some(engine.clone());
         return engine;
      }

      let tiers = if mode == "coldcache" { self.get_shared().await } else { self.make_tiers().await };

      Arc::new(self.make_engine(&tiers))
   }

   pub async fn handle(&self, payload: Value) -> Result<Value, Diagnostic> {
      let is_new_environment = INVOCATIONS.fetch_add(1, Ordering::SeqCst) == 0;
      let started = Instant::now();
      let cpu_started = cpu_millis();
      let since_load_ms = started.duration_since(loaded_at()).as_secs_f64() * 1000.0;
      let event: QueryEvent = serde_json::from_value(payload).map_err(|err| failure(format!("not a query event: {err}")))?;
      let mode = event.mode.unwrap_or_else(|| "cold".to_string());
      let engine = self.get_engine(&mode).await;
      let mut out = match (event.request, event.get) {
         (_, Some(get)) => run_get(&engine, get).await?,
         (Some(request), None) => run_search(&engine, request).await?,
         (None, None) => return Err(failure("a query event needs a request or a get")),
      };

      // A cold engine's connections close as it and its stores drop here.
      drop(engine);

      let timing = [
         ("ms", json!(millis_since(started))),
         ("cpuMs", json!(cpu_millis() - cpu_started)),
         ("isNewEnvironment", json!(is_new_environment)),
         ("sinceLoadMs", json!(since_load_ms)),
      ];
      let mut answer: Map<String, Value> = timing.into_iter().map(|(key, value)| (key.to_string(), value)).collect();

      answer.append(&mut out);
      Ok(Value::Object(answer))
   }
}

async fn run_search(engine: &Engine, request: Value) -> Result<Map<String, Value>, Diagnostic> {
   let request: SearchRequest = serde_json::from_value(request).map_err(|err| failure(format!("not a search request: {err}")))?;
   let response = engine.search(request).await.map_err(failure)?;
   let hits: Vec<Value> = response.hits.iter().map(|hit| json!({ "id": hit.id, "score": hit.score })).collect();
   let full = serde_json::to_value(&response).map_err(failure)?;
   let mut out = Map::new();

   for key in ["epoch", "reads", "candidates"] {
      out.insert(key.to_string(), full.get(key).cloned().unwrap_or(Value::Null));
   }
   out.insert("hits".to_string(), Value::Array(hits));
   Ok(out)
}

async fn run_get(engine: &Engine, get: GetEvent) -> Result<Map<String, Value>, Diagnostic> {
   let response = engine.get(&get.index, &get.ids, get.epoch, get.claims).await.map_err(failure)?;

   match serde_json::to_value(&response).map_err(failure)? {
      Value::Object(fields) => Ok(fields),
      other => Ok(Map::from_iter([("result".to_string(), other)])),
   }
}
