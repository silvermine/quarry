//! Opens what one `Quarry` shares for its lifetime: the two storage tiers, as the other
//! hosts open them (docs/run-modes.md), and the engine and producer over them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use aws_sdk_s3::config::ResponseChecksumValidation;
use quarry::cache::index_heat::IndexHeat;
use quarry::engine::{Engine, EngineOptions, GcOptions};
use quarry::manifest::segment_entry::ObjectRole;
use quarry::producer::producer::Producer;
use quarry::storage::blob_store::BlobStore;
use quarry::storage::disk_cache::{DiskCache, DiskCacheOptions, DEFAULT_MAX_OBJECT_BYTES};
use quarry::storage::express_store::ExpressStore;
use quarry::storage::fs_blob_store::FsBlobStore;
use quarry::storage::replica_store::{ReplicaOptions, ReplicaStore};
use quarry::storage::s3_blob_store::S3BlobStore;
use serde::Deserialize;

use crate::outcome::{invalid_arg, Failure};

const MIB: u64 = 1024 * 1024;
const DEFAULT_MAX_SOCKETS: usize = 64;
const DEFAULT_REPLICA_STREAMS: usize = 4;

/// With `hotIndexes`, the decayed query count an index needs before the replica copies
/// its objects, as the Lambda query host's `REPLICA_MIN_QUERIES`.
const DEFAULT_REPLICA_MIN_QUERIES: f64 = 4.0;

/// Bytes per ranged read while copying a matrix, as the Lambda query host uses.
const REPLICA_CHUNK_BYTES: u64 = 8 * 1024 * 1024;

/// The vector objects to copy, the signatures and row maps that every probe scans first.
fn list_replica_suffixes() -> Vec<String> {
   ["/binary.bin", "/rowmap.bin", "/i8.bin"].iter().map(|suffix| suffix.to_string()).collect()
}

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
   replica_directory: Option<PathBuf>,
   replica_mb: Option<u64>,
   replica_streams: Option<usize>,
   replica_min_queries: Option<f64>,
   hot_indexes: Option<usize>,
   warm_indexes: Option<Vec<String>>,
   warm_objects: Option<WarmObjects>,
   max_sockets: Option<usize>,
   read_only_serving: Option<bool>,
   compress_parts: Option<bool>,
}

/// Which objects of a warm index to copy: `WarmObjects` in `index.d.ts`.
#[derive(Deserialize, Clone, Copy, Default, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub enum WarmObjects {
   /// Every object a query may read.
   #[default]
   All,

   /// The small objects that every query reads, and the vector objects, which are the
   /// only reads that the memory cache never keeps.
   Vectors,

   /// Nothing: the index is warm no more, and the copies that `warm` pinned are removed.
   None,
}

impl WarmObjects {
   pub fn list_roles(self) -> Option<&'static [ObjectRole]> {
      match self {
         WarmObjects::All => None,
         WarmObjects::Vectors => Some(&[ObjectRole::Small, ObjectRole::VectorSignatures, ObjectRole::VectorRows]),
         WarmObjects::None => Some(&[]),
      }
   }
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

   /// The local replica of the serving tier's vector objects, when the options give one.
   pub replica: Option<Arc<ReplicaStore>>,

   /// The indexes to copy to the replica as the process starts, and which of their objects.
   pub warm_indexes: Vec<String>,
   pub warm_objects: WarmObjects,

   /// Each warm index, with the objects that `warm` copied of it and the epoch that a
   /// search last read of it since, to tell when a new epoch has objects to copy.
   warmed: Mutex<HashMap<String, (WarmObjects, Option<u64>)>>,
   local_roots: Vec<PathBuf>,
   mode: &'static str,
}

impl Opened {
   /// Queues copies of the objects of these indexes to the local replica, and pins them
   /// (docs/query.md#warming-a-new-worker). The copies of objects that an earlier call
   /// pinned for one of these indexes, and that its newest epoch no longer has, are
   /// removed. Returns the count of objects; 0 without a replica.
   pub async fn warm(&self, indexes: &[String], objects: WarmObjects) -> usize {
      let Some(replica) = self.replica.clone() else {
         return 0;
      };
      let prefixes: Vec<String> = indexes.iter().map(|index| format!("indexes/{index}/")).collect();

      // An index that is warm no more may be gone, so it is not listed.
      if objects == WarmObjects::None {
         indexes.iter().for_each(|index| {
            self.lock_warmed().remove(index);
         });
         replica.reseed(&prefixes, []);
         return 0;
      }

      let _seeding = crate::after::Seeding::begin();
      let (listed, failures) = self.engine.list_warm_objects(indexes, objects.list_roles()).await;

      for failure in failures {
         eprintln!("{failure}");
      }

      let count = listed.len();

      {
         let mut warmed = self.lock_warmed();

         for index in indexes {
            let epoch = warmed.get(index).and_then(|(_, epoch)| *epoch);

            warmed.insert(index.clone(), (objects, epoch));
         }
      }

      replica.reseed(&prefixes, listed);
      count
   }

   fn lock_warmed(&self) -> std::sync::MutexGuard<'_, HashMap<String, (WarmObjects, Option<u64>)>> {
      self.warmed.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
   }

   /// Records the newest epoch that a search read of an index. Returns the objects to
   /// warm again when the index is warm and the epoch is newer than each one that a
   /// search read before: a new epoch has new objects, and a merge leaves the old ones
   /// unused. The first search after `warm` also warms again, because a build can publish
   /// an epoch between the two. A search of an older epoch, which a request can pin,
   /// changes nothing.
   pub fn take_new_epoch(&self, index: &str, epoch: u64) -> Option<WarmObjects> {
      let mut warmed = self.lock_warmed();
      let (objects, newest) = warmed.get_mut(index)?;

      if newest.is_some_and(|newest| epoch <= newest) {
         return None;
      }

      *newest = Some(epoch);
      Some(*objects)
   }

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

async fn open_remote(durable_bucket: &str, serving_bucket: Option<&str>, max_sockets: usize, is_read_only: bool) -> Tiers {
   // The serving tier's adapter needs a TLS provider; one the process already installed
   // serves as well.
   let _ = rustls::crypto::ring::default_provider().install_default();

   let client = make_s3_client().await;
   let region = client.config().region().map(|region| region.to_string()).unwrap_or_else(|| "us-east-1".to_string());
   let durable: Arc<dyn BlobStore> = Arc::new(S3BlobStore::new(client.clone(), durable_bucket.to_string()));
   let serving: Arc<dyn BlobStore> = match serving_bucket {
      Some(bucket) => Arc::new(ExpressStore::new(client, bucket.to_string(), region, max_sockets).with_read_only_sessions(is_read_only)),
      None => durable.clone(),
   };

   Tiers { durable, serving, local_roots: Vec::new(), mode: "remote" }
}

async fn open_tiers(options: &Options) -> Result<Tiers, Failure> {
   let max_sockets = options.max_sockets.unwrap_or(DEFAULT_MAX_SOCKETS);
   let is_read_only = options.read_only_serving.unwrap_or(false);

   if is_read_only && options.serving_bucket.is_none() {
      return Err(invalid_arg("readOnlyServing needs a servingBucket"));
   }

   match (&options.data_directory, &options.durable_bucket, &options.serving_bucket) {
      (Some(data), None, None) => Ok(open_local(data)),
      (None, Some(durable), serving) => Ok(open_remote(durable, serving.as_deref(), max_sockets, is_read_only).await),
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

/// A local replica over the serving tier, when the options give one a folder and a size.
/// Vector reads are never cached in memory, so without it every vector query reads its
/// matrices from storage (docs/query.md#the-local-replica).
fn make_replica(
   serving: Arc<dyn BlobStore>,
   options: &Options,
   heat: Option<Arc<IndexHeat>>,
) -> Result<Option<Arc<ReplicaStore>>, Failure> {
   match (&options.replica_directory, options.replica_mb) {
      (None, None) => Ok(None),
      (Some(directory), Some(mb)) => {
         let replica_options = ReplicaOptions {
            directory: directory.clone(),
            max_bytes: mb.saturating_mul(MIB),
            chunk_bytes: REPLICA_CHUNK_BYTES,
            streams: options.replica_streams.unwrap_or(DEFAULT_REPLICA_STREAMS).max(1),
            suffixes: list_replica_suffixes(),
            heat,
            min_queries: options.replica_min_queries.unwrap_or(DEFAULT_REPLICA_MIN_QUERIES),
         };

         let replica = Arc::new(ReplicaStore::new(serving, replica_options)?);

         crate::after::watch(&replica);
         Ok(Some(replica))
      }
      _ => Err(invalid_arg("replicaDirectory and replicaMb must be given together")),
   }
}

pub async fn open(options: Options) -> Result<Opened, Failure> {
   let tiers = open_tiers(&options).await?;
   let serving = with_disk_cache(tiers.serving, &options)?;
   let heat = options.hot_indexes.map(|count| Arc::new(IndexHeat::new(count)));
   let replica = make_replica(serving.clone(), &options, heat.clone())?;
   let serving = replica.clone().map_or(serving, |replica| replica as Arc<dyn BlobStore>);
   let producer = Producer::new(tiers.durable.clone()).with_compressed_parts(options.compress_parts.unwrap_or(false));
   let engine = Engine::new(EngineOptions {
      cache_bytes: options.cache_mb.map(|mb| mb.saturating_mul(MIB)),
      index_heat: heat,
      ..EngineOptions::new(tiers.durable, serving)
   });

   Ok(Opened {
      engine,
      producer,
      replica,
      warm_indexes: options.warm_indexes.unwrap_or_default(),
      warm_objects: options.warm_objects.unwrap_or_default(),
      warmed: Mutex::new(HashMap::new()),
      local_roots: tiers.local_roots,
      mode: tiers.mode,
   })
}
