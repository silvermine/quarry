//! The server's configuration, from environment variables only (docs/server.md#configuration).

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use quarry::cache::warm_objects::WarmObjects;
use quarry::servers::assert_valid_list;
use quarry::servers::status::MAX_STATUS_INTERVAL_SECONDS;
use quarry::storage::keys::assert_valid_index_id;

const MIB: u64 = 1024 * 1024;

/// Garbage collection keeps the objects of a replaced epoch for at least this long.
const MAX_SWITCH_DELAY_S: u64 = 900;

/// The largest `refreshSeconds` of an index. With a longer interval, no index would use the
/// epoch names.
const MAX_EPOCH_LIST_INTERVAL_S: usize = 900;

/// Where the index is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
   Bucket(String),

   /// A folder that the file-system adapter reads, for tests and local runs.
   Directory(PathBuf),
}

#[derive(Debug, Clone)]
pub struct Config {
   pub source: Source,
   pub listen_addr: SocketAddr,
   pub threads: usize,
   pub max_in_flight: usize,
   pub max_queued: usize,
   pub max_queue: Duration,
   pub default_deadline: Duration,
   pub max_body_bytes: usize,
   pub max_sockets: usize,
   pub cache_bytes: u64,
   pub manifest_cache_bytes: u64,
   pub local_directory: PathBuf,
   pub replica_bytes: u64,
   pub disk_cache_bytes: u64,
   pub replica_streams: usize,
   pub replica_min_queries: f64,
   pub replica_reads_in_flight: usize,
   pub hot_indexes: usize,
   pub max_open_copies: usize,
   pub warm_indexes: Vec<String>,

   /// With how many of the first indexes of the start list the server is ready, or `None`
   /// for all of them.
   pub ready_indexes: Option<usize>,

   /// The list in the store that tells which indexes to hold, and how often to look at it.
   pub warm_list: Option<String>,
   pub warm_list_interval: Duration,

   /// How often the server writes its status at least, or `None` to write none.
   pub status_interval: Option<Duration>,
   pub warm_objects: WarmObjects,
   pub max_switch_delay: Duration,

   /// How often the server lists the epoch names, or `None` when it lists only logs.
   pub epoch_list_interval: Option<Duration>,
   pub ready_warm_timeout: Duration,
   pub drain_delay: Duration,
   pub shutdown_grace: Duration,
   pub metrics_interval: Duration,
   pub metrics_namespace: String,
   pub log_requests: bool,
}

/// Reads variables, and fails on one that is set to a value it cannot use: a server that
/// starts with a default in place of a mistyped limit is found out only under load.
struct Reader<F>(F);

impl<F: Fn(&str) -> Option<String>> Reader<F> {
   fn get(&self, name: &str) -> Option<String> {
      (self.0)(name).map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
   }

   fn parse<T: FromStr>(&self, name: &str, fallback: T) -> Result<T, String> {
      match self.get(name) {
         Some(value) => value.parse().map_err(|_| format!("{name} has a value that is not valid: {value}")),
         None => Ok(fallback),
      }
   }

   fn at_least_one(&self, name: &str, fallback: usize) -> Result<usize, String> {
      match self.parse(name, fallback)? {
         0 => Err(format!("{name} must be at least 1")),
         value => Ok(value),
      }
   }

   fn seconds(&self, name: &str, fallback: u64) -> Result<Duration, String> {
      self.parse(name, fallback).map(Duration::from_secs)
   }

   fn millis(&self, name: &str, fallback: u64) -> Result<Duration, String> {
      self.parse(name, fallback).map(Duration::from_millis)
   }

   fn mebibytes(&self, name: &str, fallback: Option<u64>) -> Result<u64, String> {
      let value = match fallback {
         Some(fallback) => self.parse(name, fallback)?,
         None => self.get(name).ok_or_else(|| format!("{name} is required"))?.parse().map_err(|_| format!("{name} is not a number"))?,
      };

      value.checked_mul(MIB).ok_or_else(|| format!("{name} is too large"))
   }
}

impl Config {
   pub fn from_env() -> Result<Config, String> {
      Config::from_lookup(|name| std::env::var(name).ok())
   }

   pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
      let env = Reader(lookup);
      let source = match (env.get("QUARRY_BUCKET"), env.get("QUARRY_DIRECTORY")) {
         (Some(bucket), None) => Source::Bucket(bucket),
         (None, Some(directory)) => Source::Directory(directory.into()),
         _ => return Err("set QUARRY_BUCKET or QUARRY_DIRECTORY, and not both".to_string()),
      };
      let threads = env.at_least_one("THREADS", std::thread::available_parallelism().map_or(1, usize::from))?;
      let warm_objects = match env.get("WARM_OBJECTS").as_deref() {
         None | Some("all") => WarmObjects::All,
         Some("vectors") => WarmObjects::Vectors,
         Some(other) => return Err(format!("WARM_OBJECTS must be all or vectors, not {other}")),
      };

      let mut named = HashSet::new();
      let warm_indexes: Vec<String> = env
         .get("WARM_INDEXES")
         .unwrap_or_default()
         .split(',')
         .map(str::trim)
         .filter(|index| !index.is_empty() && named.insert(index.to_string()))
         .map(str::to_string)
         .collect();

      for index in &warm_indexes {
         assert_valid_index_id(index).map_err(|err| format!("WARM_INDEXES: {err}"))?;
      }

      // Without a value, the server waits for all. So 0 is a mistake: for a server that
      // waits for no copy, there is READY_WARM_TIMEOUT_S.
      let ready_indexes = env.get("READY_INDEXES").map(|_| env.at_least_one("READY_INDEXES", 1)).transpose()?;
      let warm_list = env.get("WARM_LIST");

      if let Some(list) = &warm_list {
         assert_valid_list(list).map_err(|err| format!("WARM_LIST: {err}"))?;
      }

      let status_interval = match env.parse("WRITE_STATUS", false)? {
         true if warm_list.is_none() => return Err("WRITE_STATUS needs a WARM_LIST".to_string()),
         true => Some(env.at_least_one("STATUS_INTERVAL_S", MAX_STATUS_INTERVAL_SECONDS as usize)? as u64),
         false => None,
      };

      if status_interval.is_some_and(|seconds| seconds > MAX_STATUS_INTERVAL_SECONDS) {
         return Err(format!("STATUS_INTERVAL_S must be at most {MAX_STATUS_INTERVAL_SECONDS}"));
      }

      let status_interval = status_interval.map(Duration::from_secs);
      let max_switch_delay = env.seconds("MAX_SWITCH_DELAY_S", 300)?;

      if max_switch_delay.as_secs() > MAX_SWITCH_DELAY_S {
         return Err(format!("MAX_SWITCH_DELAY_S must be at most {MAX_SWITCH_DELAY_S}"));
      }

      let epoch_list_interval = env.get("EPOCH_LIST_INTERVAL_S").map(|_| env.at_least_one("EPOCH_LIST_INTERVAL_S", 1)).transpose()?;

      if epoch_list_interval.is_some_and(|seconds| seconds > MAX_EPOCH_LIST_INTERVAL_S) {
         return Err(format!("EPOCH_LIST_INTERVAL_S must be at most {MAX_EPOCH_LIST_INTERVAL_S}"));
      }

      Ok(Config {
         source,
         listen_addr: env.parse("LISTEN_ADDR", SocketAddr::from(([0, 0, 0, 0], 8080)))?,
         threads,
         max_in_flight: env.at_least_one("MAX_IN_FLIGHT", threads * 2)?,
         max_queued: env.parse("MAX_QUEUED", threads * 4)?,
         max_queue: env.millis("MAX_QUEUE_MS", 200)?,
         default_deadline: env.millis("DEFAULT_DEADLINE_MS", 10_000)?,
         max_body_bytes: env.at_least_one("MAX_BODY_BYTES", MIB as usize)?,
         max_sockets: env.at_least_one("MAX_SOCKETS", 64)?,
         cache_bytes: env.mebibytes("CACHE_MB", Some(1024))?,
         manifest_cache_bytes: env.mebibytes("MANIFEST_CACHE_MB", Some(64))?,
         local_directory: env.get("LOCAL_DIRECTORY").unwrap_or_else(|| "/var/lib/quarry".to_string()).into(),
         replica_bytes: env.mebibytes("REPLICA_MB", None)?,
         disk_cache_bytes: env.mebibytes("DISK_CACHE_MB", Some(1024))?,
         replica_streams: env.at_least_one("REPLICA_STREAMS", 32)?,
         replica_min_queries: env.parse("REPLICA_MIN_QUERIES", 4.0)?,
         replica_reads_in_flight: env.parse("REPLICA_READS_IN_FLIGHT", 0)?,
         hot_indexes: env.parse("HOT_INDEXES", 20)?,
         max_open_copies: env.at_least_one("MAX_OPEN_COPIES", 16_384)?,
         warm_indexes,
         ready_indexes,
         warm_list,
         warm_list_interval: Duration::from_secs(env.at_least_one("WARM_LIST_INTERVAL_S", 60)? as u64),
         status_interval,
         warm_objects,
         max_switch_delay,
         epoch_list_interval: epoch_list_interval.map(|seconds| Duration::from_secs(seconds as u64)),
         ready_warm_timeout: env.seconds("READY_WARM_TIMEOUT_S", 900)?,
         drain_delay: env.seconds("DRAIN_DELAY_S", 10)?,
         shutdown_grace: env.seconds("SHUTDOWN_GRACE_S", 30)?,
         metrics_interval: Duration::from_secs(env.at_least_one("METRICS_INTERVAL_S", 60)? as u64),
         metrics_namespace: env.get("METRICS_NAMESPACE").unwrap_or_else(|| "Quarry".to_string()),
         log_requests: env.parse("LOG_REQUESTS", false)?,
      })
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn read(variables: &[(&str, &str)]) -> Result<Config, String> {
      Config::from_lookup(|name| variables.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string()))
   }

   #[test]
   fn reads_defaults_and_derived_limits() {
      let config = read(&[("QUARRY_BUCKET", "indexes"), ("REPLICA_MB", "10"), ("THREADS", "3"), ("WARM_INDEXES", "a, b,,a")]).unwrap();

      assert_eq!(config.source, Source::Bucket("indexes".to_string()));
      assert_eq!((config.max_in_flight, config.max_queued), (6, 12));
      assert_eq!(config.replica_bytes, 10 * MIB);
      assert_eq!(config.replica_streams, 32);
      assert_eq!(config.warm_indexes, ["a", "b"]);
      assert_eq!(config.ready_indexes, None);
      assert_eq!(config.max_switch_delay, Duration::from_secs(300));
      assert_eq!(config.epoch_list_interval, None);
      assert_eq!(config.ready_warm_timeout, Duration::from_secs(900));
   }

   #[test]
   fn reads_with_how_many_indexes_the_server_is_ready() {
      let config = read(&[("QUARRY_BUCKET", "indexes"), ("REPLICA_MB", "10"), ("READY_INDEXES", "3")]).unwrap();

      assert_eq!(config.ready_indexes, Some(3));
   }

   #[test]
   fn refuses_missing_and_mistyped_values() {
      let required = [("QUARRY_BUCKET", "indexes"), ("REPLICA_MB", "10")];
      let with = |extra: (&'static str, &'static str)| read(&[&required[..], &[extra]].concat()).unwrap_err();

      assert!(read(&[("QUARRY_BUCKET", "indexes")]).unwrap_err().contains("REPLICA_MB"));
      assert!(read(&[("REPLICA_MB", "10")]).unwrap_err().contains("QUARRY_BUCKET"));
      assert!(with(("QUARRY_DIRECTORY", "data")).contains("not both"));
      assert!(with(("CACHE_MB", "1g")).contains("CACHE_MB"));
      assert!(with(("WARM_LIST", "a/b")).contains("WARM_LIST"));
      assert!(with(("WARM_INDEXES", "a,b/c")).contains("WARM_INDEXES"));
      assert!(with(("WRITE_STATUS", "true")).contains("WARM_LIST"));
      assert!(with(("READY_INDEXES", "0")).contains("READY_INDEXES"));
      assert!(with(("READY_INDEXES", "all")).contains("READY_INDEXES"));
      assert!(with(("MAX_IN_FLIGHT", "0")).contains("MAX_IN_FLIGHT"));
      assert!(with(("WARM_OBJECTS", "some")).contains("WARM_OBJECTS"));
      assert!(with(("LOG_REQUESTS", "yes")).contains("LOG_REQUESTS"));
      assert!(with(("MAX_SWITCH_DELAY_S", "901")).contains("MAX_SWITCH_DELAY_S"));
      assert!(with(("EPOCH_LIST_INTERVAL_S", "0")).contains("EPOCH_LIST_INTERVAL_S"));
      assert!(with(("EPOCH_LIST_INTERVAL_S", "901")).contains("EPOCH_LIST_INTERVAL_S"));
   }
}
