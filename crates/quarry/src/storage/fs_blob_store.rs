//! A `BlobStore` over a local directory, for local mode and tests. Every object is a file
//! at `{root}/{key}`, with a `{key}.crc` sidecar holding its checksum. Create-if-absent
//! writes a temporary file, flushes it, and hard-links it to the final name: `link(2)`
//! fails with `EEXIST` when the name is taken, so exactly one writer wins and readers
//! never see a partial file.
//!
//! Requires a local POSIX file system. Network file systems and container bind mounts do
//! not reliably provide atomic, exclusive `link` (docs/storage.md).

use std::io::{ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::errors::{QuarryError, Result};
use crate::formats::crc64nvme::crc64nvme_base64;
use crate::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListEntry, ListOptions, ListResult, PutResult, DEFAULT_LIST_LIMIT};
use crate::storage::keys::{assert_valid_key, assert_valid_prefix, page_listing};

const TEMP_PREFIX: &str = ".tmp-";
const SIDECAR_SUFFIX: &str = ".crc";

/// `ENOTDIR` on both Linux and macOS.
const ENOTDIR: i32 = 20;

/// Platforms that refuse `fsync` on a directory: `EPERM`, `EISDIR`, and `EINVAL`, the same
/// numbers on Linux and macOS.
const DIRECTORY_SYNC_REFUSALS: [i32; 3] = [1, 21, 22];

fn is_missing(err: &std::io::Error) -> bool {
   err.kind() == ErrorKind::NotFound || err.raw_os_error() == Some(ENOTDIR)
}

fn is_internal_name(name: &str) -> bool {
   name.starts_with(TEMP_PREFIX) || name.ends_with(SIDECAR_SUFFIX)
}

fn get_mtime_millis(metadata: &std::fs::Metadata) -> i64 {
   let modified = metadata.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());

   // Whole milliseconds, rounded down, as object stores report them.
   modified.map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
   let mut joined = path.as_os_str().to_owned();

   joined.push(suffix);
   PathBuf::from(joined)
}

fn get_temp_name() -> String {
   let mut random = [0u8; 8];

   getrandom::fill(&mut random).expect("the operating system's random source failed");
   format!("{TEMP_PREFIX}{}", hex::encode(random))
}

pub struct FsBlobStore {
   root: PathBuf,
   is_synced: bool,
}

impl FsBlobStore {
   /// A store that flushes files and directories to disk on every create.
   pub fn new(root: impl Into<PathBuf>) -> FsBlobStore {
      FsBlobStore::with_sync(root, true)
   }

   /// `sync` false skips the flushes; tests may turn it off for speed, never production.
   pub fn with_sync(root: impl Into<PathBuf>, sync: bool) -> FsBlobStore {
      let root = root.into();
      let root = std::path::absolute(&root).unwrap_or(root);

      FsBlobStore { root, is_synced: sync }
   }

   pub fn root(&self) -> &Path {
      &self.root
   }

   fn path_for(&self, key: &str) -> Result<PathBuf> {
      assert_valid_key(key)?;

      let last_segment = key.rsplit('/').next().unwrap_or(key);

      if is_internal_name(last_segment) {
         return Err(QuarryError::CorruptData(format!("key uses a name reserved by the file-system store: {key}")));
      }

      Ok(key.split('/').fold(self.root.clone(), |path, segment| path.join(segment)))
   }

   fn translate(err: std::io::Error, key: &str) -> QuarryError {
      if is_missing(&err) {
         return QuarryError::NotFound(key.to_string());
      }

      QuarryError::other(format!("{key}: {err}"))
   }

   async fn read_range(file_path: &Path, key: &str, range: ByteRange) -> Result<Bytes> {
      let mut file = tokio::fs::File::open(file_path).await.map_err(|err| FsBlobStore::translate(err, key))?;
      let mut buffer = vec![0u8; range.length as usize];
      let mut filled = 0;

      file.seek(SeekFrom::Start(range.offset)).await.map_err(QuarryError::other)?;

      while filled < buffer.len() {
         let read = file.read(&mut buffer[filled..]).await.map_err(QuarryError::other)?;

         if read == 0 {
            return Err(QuarryError::CorruptData(format!("range {}+{} passes the end of {key}", range.offset, range.length)));
         }

         filled += read;
      }

      Ok(Bytes::from(buffer))
   }

   async fn read_or_repair_checksum(&self, file_path: &Path) -> Result<String> {
      let sidecar = with_suffix(file_path, SIDECAR_SUFFIX);

      match tokio::fs::read_to_string(&sidecar).await {
         Ok(text) => return Ok(text.trim().to_string()),
         Err(err) if err.kind() == ErrorKind::NotFound => {}
         Err(err) => return Err(QuarryError::other(err)),
      }

      // A writer crashed between linking the body and its sidecar.
      let body = tokio::fs::read(file_path).await.map_err(QuarryError::other)?;
      let checksum = crc64nvme_base64(&body);

      self.link_new(&sidecar, checksum.as_bytes()).await?;

      Ok(checksum)
   }

   /// Writes `body` to a fresh temporary file beside `final_path` and links it into
   /// place. Returns false when `final_path` already exists.
   async fn link_new(&self, final_path: &Path, body: &[u8]) -> Result<bool> {
      let dir = final_path.parent().unwrap_or(&self.root);
      let temp_path = dir.join(get_temp_name());
      let written = self.write_temp(&temp_path, body).await;

      let linked = match written {
         Ok(()) => tokio::fs::hard_link(&temp_path, final_path).await,
         Err(err) => Err(err),
      };

      let removed = tokio::fs::remove_file(&temp_path).await;

      match linked {
         Ok(()) => {}
         Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(false),
         Err(err) => return Err(QuarryError::other(format!("{}: {err}", final_path.display()))),
      }

      removed.map_err(QuarryError::other)?;
      self.sync_directory(dir).await?;

      Ok(true)
   }

   async fn write_temp(&self, temp_path: &Path, body: &[u8]) -> std::io::Result<()> {
      use tokio::io::AsyncWriteExt;

      let mut file = tokio::fs::OpenOptions::new().write(true).create_new(true).open(temp_path).await?;

      file.write_all(body).await?;

      if self.is_synced {
         // On macOS, `sync_all` issues F_FULLFSYNC, which flushes the drive's cache.
         file.sync_all().await?;
      }

      Ok(())
   }

   async fn sync_directory(&self, dir: &Path) -> Result<()> {
      if !self.is_synced {
         return Ok(());
      }

      let file = tokio::fs::File::open(dir).await.map_err(QuarryError::other)?;

      match file.sync_all().await {
         Ok(()) => Ok(()),
         // The link itself is still atomic where a platform refuses a directory fsync.
         Err(err) if err.raw_os_error().is_some_and(|code| DIRECTORY_SYNC_REFUSALS.contains(&code)) => Ok(()),
         Err(err) => Err(QuarryError::other(err)),
      }
   }

   /// Creates `dir` and any missing ancestors, returning the topmost directory created.
   async fn make_directories(dir: &Path) -> Result<Option<PathBuf>> {
      let mut first_created = None;
      let mut probe = Some(dir);

      while let Some(candidate) = probe {
         if tokio::fs::try_exists(candidate).await.map_err(QuarryError::other)? {
            break;
         }

         first_created = Some(candidate.to_path_buf());
         probe = candidate.parent();
      }

      if first_created.is_some() {
         tokio::fs::create_dir_all(dir).await.map_err(QuarryError::other)?;
      }

      Ok(first_created)
   }

   /// Flushes every directory this write created, and the parent of the topmost one, so a
   /// power loss cannot keep a committed log entry while losing the directories of the
   /// objects it references.
   async fn sync_new_directories(&self, deepest: &Path, first_created: &Path) -> Result<()> {
      let mut dir = deepest;

      while dir.starts_with(first_created) {
         self.sync_directory(dir).await?;

         let Some(parent) = dir.parent() else {
            return Ok(());
         };

         dir = parent;
      }

      self.sync_directory(dir).await
   }

   /// Deletes temporary files a crashed writer left behind, and sidecars whose body is
   /// missing, when they were last modified more than `older_than_millis` before
   /// `now_millis`. Returns the number of files removed.
   pub async fn remove_stale_internal_files(&self, older_than_millis: i64, now_millis: i64) -> Result<u64> {
      let mut removed = 0;
      let mut pending = vec![self.root.clone()];

      while let Some(dir) = pending.pop() {
         let mut reader = match tokio::fs::read_dir(&dir).await {
            Ok(reader) => reader,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(QuarryError::other(err)),
         };

         while let Some(dirent) = reader.next_entry().await.map_err(QuarryError::other)? {
            let full = dirent.path();
            let metadata = tokio::fs::symlink_metadata(&full).await.map_err(QuarryError::other)?;

            if metadata.is_dir() {
               pending.push(full);
               continue;
            }

            let name = dirent.file_name().to_string_lossy().into_owned();
            let is_old = (now_millis - get_mtime_millis(&metadata)) > older_than_millis;
            let is_sidecar = name.ends_with(SIDECAR_SUFFIX);

            if !is_old || !(name.starts_with(TEMP_PREFIX) || is_sidecar) {
               continue;
            }

            let body_path = full.to_string_lossy().strip_suffix(SIDECAR_SUFFIX).map(PathBuf::from);
            let has_body = match body_path.filter(|_| is_sidecar) {
               Some(body_path) => tokio::fs::try_exists(&body_path).await.unwrap_or(false),
               None => false,
            };

            if !has_body {
               tokio::fs::remove_file(&full).await.map_err(QuarryError::other)?;
               removed += 1;
            }
         }
      }

      Ok(removed)
   }

   async fn collect(&self, relative_dir: &str, prefix: &str, items: &mut Vec<ListEntry>) -> Result<()> {
      let mut pending = vec![relative_dir.to_string()];

      while let Some(relative) = pending.pop() {
         let dir = relative.split('/').filter(|part| !part.is_empty()).fold(self.root.clone(), |path, part| path.join(part));

         let mut reader = match tokio::fs::read_dir(&dir).await {
            Ok(reader) => reader,
            Err(err) if is_missing(&err) => continue,
            Err(err) => return Err(QuarryError::other(err)),
         };

         while let Some(dirent) = reader.next_entry().await.map_err(QuarryError::other)? {
            let name = dirent.file_name().to_string_lossy().into_owned();
            let key = if relative.is_empty() { name.clone() } else { format!("{relative}/{name}") };
            let file_type = dirent.file_type().await.map_err(QuarryError::other)?;

            if file_type.is_dir() {
               let could_match = key.starts_with(prefix) || prefix.starts_with(&format!("{key}/"));

               if could_match {
                  pending.push(key);
               }
               continue;
            }

            if is_internal_name(&name) || !key.starts_with(prefix) {
               continue;
            }

            let metadata = tokio::fs::metadata(dirent.path()).await.map_err(QuarryError::other)?;

            items.push(ListEntry { key, last_modified: get_mtime_millis(&metadata) });
         }
      }

      Ok(())
   }
}

#[async_trait]
impl BlobStore for FsBlobStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      let file_path = self.path_for(key)?;

      match range {
         Some(range) => FsBlobStore::read_range(&file_path, key, range).await,
         None => tokio::fs::read(&file_path).await.map(Bytes::from).map_err(|err| FsBlobStore::translate(err, key)),
      }
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      let file_path = self.path_for(key)?;

      let metadata = match tokio::fs::metadata(&file_path).await {
         Ok(metadata) => metadata,
         Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
         Err(err) => return Err(QuarryError::other(err)),
      };

      Ok(Some(BlobMetadata {
         size: metadata.len(),
         crc64nvme: self.read_or_repair_checksum(&file_path).await?,
         last_modified: get_mtime_millis(&metadata),
      }))
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      assert_valid_prefix(prefix)?;

      let base_dir = prefix.rfind('/').map_or("", |slash| &prefix[..slash]);
      let mut items = Vec::new();

      self.collect(base_dir, prefix, &mut items).await?;

      Ok(page_listing(
         &items,
         prefix,
         options.start_after.as_deref(),
         options.delimiter.as_deref(),
         options.limit.unwrap_or(DEFAULT_LIST_LIMIT),
      ))
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      let file_path = self.path_for(key)?;

      if crc64nvme_base64(&body) != crc64nvme {
         return Err(QuarryError::CorruptData(format!("checksum does not match the body for {key}")));
      }

      let dir = file_path.parent().unwrap_or(&self.root);
      let first_created = FsBlobStore::make_directories(dir).await?;

      if !self.link_new(&file_path, &body).await? {
         return Ok(PutResult::Exists);
      }

      // The sidecar is recorded only after the link succeeds, so a losing writer can
      // never leave its checksum beside the winner's body.
      self.link_new(&with_suffix(&file_path, SIDECAR_SUFFIX), crc64nvme.as_bytes()).await?;

      if let Some(first_created) = first_created {
         self.sync_new_directories(dir, &first_created).await?;
      }

      Ok(PutResult::Created)
   }

   async fn delete(&self, key: &str) -> Result<()> {
      let file_path = self.path_for(key)?;
      let sidecar = with_suffix(&file_path, SIDECAR_SUFFIX);
      let (body, checksum) = tokio::join!(tokio::fs::remove_file(&file_path), tokio::fs::remove_file(&sidecar));

      for removed in [body, checksum] {
         match removed {
            Err(err) if err.kind() != ErrorKind::NotFound => return Err(QuarryError::other(format!("{key}: {err}"))),
            _ => {}
         }
      }

      Ok(())
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use std::sync::Arc;

   fn get_scratch_dir() -> PathBuf {
      std::env::temp_dir().join(format!("quarry-fs-test-{}", get_temp_name()))
   }

   #[tokio::test]
   async fn refuses_a_listing_outside_its_root() {
      let root = get_scratch_dir().join("store");
      let store = FsBlobStore::new(&root);

      assert!(store.list("indexes/../../", ListOptions::default()).await.is_err());
      assert!(store.list("../", ListOptions::default()).await.is_err());
      assert!(store.list("indexes/a/", ListOptions::default()).await.is_ok());
   }

   #[tokio::test]
   async fn creates_exactly_once_with_sidecar() {
      let root = get_scratch_dir();
      let store = Arc::new(FsBlobStore::new(&root));
      let body = Bytes::from_static(b"payload");
      let checksum = crc64nvme_base64(&body);

      let attempts = (0..8).map(|_| {
         let (store, body, checksum) = (store.clone(), body.clone(), checksum.clone());

         tokio::spawn(async move { store.put_if_absent("x/y/z.bin", body, &checksum).await.unwrap() })
      });

      let results = futures::future::join_all(attempts).await;
      let created = results.iter().filter(|result| *result.as_ref().unwrap() == PutResult::Created).count();

      assert_eq!(created, 1);
      assert_eq!(std::fs::read(root.join("x/y/z.bin")).unwrap(), b"payload");
      assert_eq!(std::fs::read_to_string(root.join("x/y/z.bin.crc")).unwrap(), checksum);

      let names: Vec<String> =
         std::fs::read_dir(root.join("x/y")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();

      assert_eq!(names.len(), 2, "no temporary files remain: {names:?}");
      assert!(store.put_if_absent("x/y/w", body.clone(), "AAAAAAAAAAA=").await.is_err());
      assert!(store.put_if_absent("x/y/w.crc", body.clone(), &checksum).await.is_err());

      std::fs::remove_file(root.join("x/y/z.bin.crc")).unwrap();
      assert_eq!(store.head("x/y/z.bin").await.unwrap().unwrap().crc64nvme, checksum);
      assert!(root.join("x/y/z.bin.crc").exists());

      store.delete("x/y/z.bin").await.unwrap();
      store.delete("x/y/z.bin").await.unwrap();
      assert!(store.head("x/y/z.bin").await.unwrap().is_none());
      assert!(!root.join("x/y/z.bin.crc").exists());

      std::fs::write(root.join("x/.tmp-abc"), b"").unwrap();
      std::fs::write(root.join("x/orphan.crc"), b"").unwrap();
      assert_eq!(store.remove_stale_internal_files(-1, i64::MAX / 2).await.unwrap(), 2);

      std::fs::remove_dir_all(&root).unwrap();
   }
}
