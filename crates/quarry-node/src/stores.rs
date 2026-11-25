//! Opens what one `Quarry` shares for its lifetime: the two storage tiers, as the other
//! hosts open them (docs/run-modes.md), and the engine and producer over them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use aws_sdk_s3::config::ResponseChecksumValidation;
use quarry::engine::{Engine, EngineOptions, GcOptions};
use quarry::producer::producer::Producer;
use quarry::storage::blob_store::BlobStore;
use quarry::storage::disk_cache::{DiskCache, DiskCacheOptions, DEFAULT_MAX_OBJECT_BYTES};
use quarry::storage::express_store::ExpressStore;
use quarry::storage::fs_blob_store::FsBlobStore;
use quarry::storage::s3_blob_store::S3BlobStore;
use serde::Deserialize;

use crate::outcome::{invalid_arg, Failure};

const MIB: u64 = 1024 * 1024;
const DEFAULT_MAX_SOCKETS: usize = 64;

/// `QuarryOptions` in `index.d.ts`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Options {
   durable_bucket: Option<String>,
   serving_bucket: Option<String>,
   data_directory: Option<PathBuf>,
   cache_mb: Option<u64>,
   disk_cache_directory: Option<PathBuf>,
   disk_cache_mb: Option<u64>,
   max_sockets: Option<usize>,
   compress_parts: Option<bool>,
}

struct Tiers {
   durable: Arc<dyn BlobStore>,
   serving: Arc<dyn BlobStore>,

   /// What a collection run cleans up and names itself: `GcOptions`' `local_roots` and `mode`.
   local_roots: Vec<PathBuf>,
   mode: &'static str,
}

pub struct Opened {
   pub engine: Engine,
   pub producer: Producer,
   local_roots: Vec<PathBuf>,
   mode: &'static str,
}

impl Opened {
   /// A full collection run's options, serving-tier sweep included.
   pub fn gc_options(&self) -> GcOptions {
      GcOptions { local_roots: self.local_roots.clone(), mode: self.mode.to_string(), ..GcOptions::default() }
   }
}

fn open_local(data: &Path) -> Tiers {
   let root = std::path::absolute(data).unwrap_or_else(|_| data.to_path_buf());
   let durable_root = root.join("durable");
   let serving_root = root.join("serving");

   Tiers {
      durable: Arc::new(FsBlobStore::new(&durable_root)),
      serving: Arc::new(FsBlobStore::new(&serving_root)),
      local_roots: vec![durable_root, serving_root],
      mode: "local",
   }
}

/// Makes an S3 client. Every engine object carries its own integrity checks, so
/// checksumming every read response only costs processor time.
async fn make_s3_client() -> aws_sdk_s3::Client {
   let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
   let s3_config =
      aws_sdk_s3::config::Builder::from(&config).response_checksum_validation(ResponseChecksumValidation::WhenRequired).build();

   aws_sdk_s3::Client::from_conf(s3_config)
}

async fn open_remote(durable_bucket: &str, serving_bucket: Option<&str>, max_sockets: usize) -> Tiers {
   // The serving tier's adapter needs a TLS provider; one the process already installed
   // serves as well.
   let _ = rustls::crypto::ring::default_provider().install_default();

   let client = make_s3_client().await;
   let region = client.config().region().map(|region| region.to_string()).unwrap_or_else(|| "us-east-1".to_string());
   let durable: Arc<dyn BlobStore> = Arc::new(S3BlobStore::new(client.clone(), durable_bucket.to_string()));
   let serving: Arc<dyn BlobStore> = match serving_bucket {
      Some(bucket) => Arc::new(ExpressStore::new(client, bucket.to_string(), region, max_sockets)),
      None => durable.clone(),
   };

   Tiers { durable, serving, local_roots: Vec::new(), mode: "remote" }
}

async fn open_tiers(options: &Options) -> Result<Tiers, Failure> {
   let max_sockets = options.max_sockets.unwrap_or(DEFAULT_MAX_SOCKETS);

   match (&options.data_directory, &options.durable_bucket, &options.serving_bucket) {
      (Some(data), None, None) => Ok(open_local(data)),
      (None, Some(durable), serving) => Ok(open_remote(durable, serving.as_deref(), max_sockets).await),
      (None, None, _) => Err(invalid_arg("open needs a durableBucket or a dataDirectory")),
      (Some(_), _, _) => Err(invalid_arg("open takes a dataDirectory or buckets, not both")),
   }
}

/// The serving tier behind a disk cache, when the options give one a folder and a size.
fn with_disk_cache(serving: Arc<dyn BlobStore>, options: &Options) -> Result<Arc<dyn BlobStore>, Failure> {
   match (&options.disk_cache_directory, options.disk_cache_mb) {
      (None, None) => Ok(serving),
      (Some(directory), Some(mb)) => {
         let cache_options = DiskCacheOptions {
            directory: directory.clone(),
            max_bytes: mb.saturating_mul(MIB),
            max_object_bytes: DEFAULT_MAX_OBJECT_BYTES,
         };

         Ok(Arc::new(DiskCache::new(serving, cache_options)?))
      }
      _ => Err(invalid_arg("diskCacheDirectory and diskCacheMb must be given together")),
   }
}

pub async fn open(options: Options) -> Result<Opened, Failure> {
   let tiers = open_tiers(&options).await?;
   let serving = with_disk_cache(tiers.serving, &options)?;
   let producer = Producer::new(tiers.durable.clone()).with_compressed_parts(options.compress_parts.unwrap_or(false));
   let engine = Engine::new(EngineOptions {
      cache_bytes: options.cache_mb.map(|mb| mb.saturating_mul(MIB)),
      ..EngineOptions::new(tiers.durable, serving)
   });

   Ok(Opened { engine, producer, local_roots: tiers.local_roots, mode: tiers.mode })
}
