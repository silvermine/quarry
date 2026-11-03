//! A `BlobStore` over a local directory, for local mode and tests. Every object is a file
//! at `{root}/{key}`, with a `{key}.crc` sidecar holding its checksum.

use std::io::{ErrorKind, SeekFrom};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::errors::{QuarryError, Result};
use crate::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListEntry, ListOptions, ListResult, DEFAULT_LIST_LIMIT};
use crate::storage::keys::{assert_valid_key, page_listing};

const TEMP_PREFIX: &str = ".tmp-";
const SIDECAR_SUFFIX: &str = ".crc";

/// `ENOTDIR` on both Linux and macOS.
const ENOTDIR: i32 = 20;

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

/// A `BlobStore` over a local directory, for local mode and tests. Every object is a file
/// at `{root}/{key}`; a `{key}.crc` sidecar beside it holds its checksum.
pub struct FsBlobStore {
   root: PathBuf,
}

impl FsBlobStore {
   pub fn new(root: impl Into<PathBuf>) -> FsBlobStore {
      let root = root.into();
      let root = std::path::absolute(&root).unwrap_or(root);

      FsBlobStore { root }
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

   /// Read the checksum sidecar. A writer that crashed between linking the body and its
   /// sidecar leaves none, which a reader reports as corrupt data.
   async fn read_checksum(file_path: &Path) -> Result<String> {
      let mut sidecar = file_path.as_os_str().to_owned();

      sidecar.push(SIDECAR_SUFFIX);

      match tokio::fs::read_to_string(&sidecar).await {
         Ok(text) => Ok(text.trim().to_string()),
         Err(err) if err.kind() == ErrorKind::NotFound => {
            Err(QuarryError::CorruptData(format!("no checksum sidecar for {}", file_path.display())))
         }
         Err(err) => Err(QuarryError::other(err)),
      }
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
         crc64nvme: FsBlobStore::read_checksum(&file_path).await?,
         last_modified: get_mtime_millis(&metadata),
      }))
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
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
}
