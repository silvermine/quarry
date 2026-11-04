//! One `bootstrap` binary for the three function hosts, selected by `QUARRY_HOST`:
//!
//! * `query` (the default) answers searches and gets by ID ([`query`]);
//! * `build` is the build coordinator, which builds the indexes its event names and fans
//!   a parallel rebuild's stored tasks out to the task function ([`build`]);
//! * `task` runs one stored rebuild task ([`task`]).
//!
//! Every host reads `DURABLE_BUCKET`, `SERVING_BUCKET`, `THREADS`, `MAX_SOCKETS`, and
//! `CACHE_MB`; the query host also reads `REPLICA_MB` and `REPLICA_STREAMS`, and the build
//! host `TASK_FUNCTION`.

mod build;
mod query;
mod task;

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use aws_sdk_s3::config::ResponseChecksumValidation;
use lambda_runtime::{service_fn, Diagnostic, Error, LambdaEvent};
use serde_json::Value;

static LOADED_AT: OnceLock<Instant> = OnceLock::new();

/// What every host reads from its environment.
pub struct Settings {
   pub durable_bucket: String,
   pub serving_bucket: String,
   pub max_sockets: usize,
   pub cache_bytes: Option<u64>,
   pub warm_serving: bool,
   pub task_function: Option<String>,
   pub replica_bytes: Option<u64>,
   pub replica_streams: usize,
}

pub fn env_or<T: std::str::FromStr>(name: &str, fallback: T) -> T {
   std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(fallback)
}

/// Processor time this process has used, across every thread, in milliseconds.
pub fn cpu_millis() -> f64 {
   let mut usage: libc::rusage = unsafe { std::mem::zeroed() };

   unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };

   let seconds = (usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) as f64;
   let micros = (usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) as f64;

   seconds * 1000.0 + micros / 1000.0
}

pub fn millis_since(at: Instant) -> f64 {
   at.elapsed().as_secs_f64() * 1000.0
}

pub fn loaded_at() -> Instant {
   *LOADED_AT.get_or_init(Instant::now)
}

/// Makes an S3 client with its own configuration and connections. Every engine object
/// carries its own integrity checks, so checksumming every read response only costs
/// processor time.
pub async fn make_s3_client() -> aws_sdk_s3::Client {
   let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
   let s3_config =
      aws_sdk_s3::config::Builder::from(&config).response_checksum_validation(ResponseChecksumValidation::WhenRequired).build();

   aws_sdk_s3::Client::from_conf(s3_config)
}

/// A failure the runtime reports under its own error type, so a workflow can tell a
/// yield from a failure.
pub fn diagnostic(error_type: &str, message: impl std::fmt::Display) -> Diagnostic {
   Diagnostic { error_type: error_type.to_string(), error_message: message.to_string() }
}

/// The failure every host reports for an error it does not name itself.
pub fn failure(message: impl std::fmt::Display) -> Diagnostic {
   diagnostic("QuarryError", message)
}

#[derive(Clone, Copy)]
enum HostKind {
   Query,
   Build,
   Task,
}

fn read_host_kind() -> Result<HostKind, Error> {
   match std::env::var("QUARRY_HOST").as_deref() {
      Err(_) | Ok("query") => Ok(HostKind::Query),
      Ok("build") => Ok(HostKind::Build),
      Ok("task") => Ok(HostKind::Task),
      Ok(other) => Err(format!("QUARRY_HOST must be query, build, or task, not {other}").into()),
   }
}

fn read_settings() -> Result<Settings, Error> {
   let cache_mb: Option<u64> = std::env::var("CACHE_MB").ok().and_then(|value| value.parse().ok());

   Ok(Settings {
      durable_bucket: std::env::var("DURABLE_BUCKET")?,
      serving_bucket: std::env::var("SERVING_BUCKET")?,
      max_sockets: env_or("MAX_SOCKETS", 64),
      cache_bytes: cache_mb.map(|mb| mb * 1024 * 1024),
      warm_serving: std::env::var("WARM_SERVING").map_or(true, |value| value != "false"),
      task_function: std::env::var("TASK_FUNCTION").ok().filter(|name| !name.is_empty()),
      replica_bytes: std::env::var("REPLICA_MB").ok().and_then(|value| value.parse::<u64>().ok()).map(|mb| mb * 1024 * 1024),
      replica_streams: env_or("REPLICA_STREAMS", 1),
   })
}

async fn serve(kind: HostKind, settings: Settings) -> Result<(), Error> {
   match kind {
      HostKind::Query => {
         let host = Arc::new(query::QueryHost::new(settings));

         lambda_runtime::run(service_fn(move |event: LambdaEvent<Value>| {
            let host = host.clone();

            async move { host.handle(event.payload).await }
         }))
         .await
      }
      HostKind::Build => {
         let host = Arc::new(build::BuildHost::new(settings).await);

         lambda_runtime::run(service_fn(move |event: LambdaEvent<Value>| {
            let host = host.clone();

            async move { host.handle(event).await }
         }))
         .await
      }
      HostKind::Task => {
         let host = Arc::new(task::TaskHost::new(settings).await);

         lambda_runtime::run(service_fn(move |event: LambdaEvent<Value>| {
            let host = host.clone();

            async move { host.handle(event.payload).await }
         }))
         .await
      }
   }
}

fn main() -> Result<(), Error> {
   loaded_at();

   let kind = read_host_kind()?;
   let settings = read_settings()?;
   let threads: usize = env_or("THREADS", 1);

   rustls::crypto::ring::default_provider().install_default().map_err(|_| "a TLS provider is already installed")?;

   // One thread matches a single event loop; more show what all of the function's cores
   // would buy.
   let runtime = if threads == 1 {
      tokio::runtime::Builder::new_current_thread().enable_all().build()?
   } else {
      tokio::runtime::Builder::new_multi_thread().worker_threads(threads).enable_all().build()?
   };

   runtime.block_on(serve(kind, settings))
}
