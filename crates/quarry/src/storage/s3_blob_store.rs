//! A `BlobStore` over one Amazon S3 bucket (docs/storage.md). Creates use conditional
//! writes (`If-None-Match: *`) and carry the object's CRC64NVME checksum, which S3
//! verifies and stores; S3's own write times are the storage times.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Output;
use aws_sdk_s3::types::ChecksumMode;
use bytes::Bytes;

use aws_sdk_s3::primitives::ByteStream;

use crate::errors::{QuarryError, Result};
use crate::formats::crc64nvme::crc64nvme_base64;
use crate::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListEntry, ListOptions, ListResult, PutResult, DEFAULT_LIST_LIMIT};
use crate::storage::keys::{assert_valid_key, get_start_after_prefix, page_listing};

const LISTING_REUSE: Duration = Duration::from_secs(60);
const MAX_CONFLICT_RETRIES: u32 = 8;
const CONFLICT_RETRY_MILLIS: u64 = 50;

/// Whether an S3 error has one of the given codes or the given HTTP status.
fn is_s3_error<E, R>(err: &SdkError<E, R>, codes: &[&str], status: u16) -> bool
where
   E: ProvideErrorMetadata,
   R: HasStatus,
{
   let code = err.code().unwrap_or("");
   let http_status = err.raw_response().map(HasStatus::status_code);

   codes.contains(&code) || http_status == Some(status)
}

fn is_not_found<E: ProvideErrorMetadata, R: HasStatus>(err: &SdkError<E, R>) -> bool {
   is_s3_error(err, &["NoSuchKey", "NotFound"], 404)
}

/// The raw response's HTTP status, for `is_s3_error`.
pub trait HasStatus {
   fn status_code(&self) -> u16;
}

impl HasStatus for aws_sdk_s3::config::http::HttpResponse {
   fn status_code(&self) -> u16 {
      self.status().as_u16()
   }
}

fn to_error<E: std::error::Error + 'static, R: std::fmt::Debug>(err: SdkError<E, R>) -> QuarryError {
   QuarryError::Other(aws_sdk_s3::error::DisplayErrorContext(err).to_string())
}

/// Whether a bucket is an S3 Express One Zone directory bucket, whose listings are not
/// ordered and do not support `StartAfter`.
fn is_directory_bucket(bucket: &str) -> bool {
   bucket.ends_with("--x-s3")
}

fn to_list_items(output: &ListObjectsV2Output) -> Vec<ListEntry> {
   output
      .contents()
      .iter()
      .map(|object| ListEntry {
         key: object.key().unwrap_or("").to_string(),
         last_modified: object.last_modified().and_then(|time| time.to_millis().ok()).unwrap_or(0),
      })
      .collect()
}

struct CachedListing {
   prefix: String,
   items: Vec<ListEntry>,
   expires_at: Instant,
}

/// A BlobStore over one Amazon S3 bucket (docs/storage.md).
pub struct S3BlobStore {
   client: aws_sdk_s3::Client,
   bucket: String,
   listing: Mutex<Option<CachedListing>>,
}

impl S3BlobStore {
   /// `client` is one the host configures: region, credentials, and connection pool.
   pub fn new(client: aws_sdk_s3::Client, bucket: String) -> S3BlobStore {
      S3BlobStore { client, bucket, listing: Mutex::new(None) }
   }

   pub fn bucket(&self) -> &str {
      &self.bucket
   }

   /// Puts with `If-None-Match: *`. S3 answers a create racing another conditional write
   /// of the same key with 409 ConditionalRequestConflict, which says nothing about the
   /// outcome, so the create is retried until it succeeds or finds the key taken.
   async fn put_conditionally(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      let mut attempt = 0;

      loop {
         let request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(ByteStream::from(body.clone()))
            .if_none_match("*")
            .checksum_crc64_nvme(crc64nvme);

         let err = match request.send().await {
            Ok(_) => return Ok(PutResult::Created),
            Err(err) => err,
         };

         if is_s3_error(&err, &["PreconditionFailed"], 412) {
            return Ok(PutResult::Exists);
         }

         if !is_s3_error(&err, &["ConditionalRequestConflict"], 409) || attempt >= MAX_CONFLICT_RETRIES {
            return Err(to_error(err));
         }

         attempt += 1;
         tokio::time::sleep(Duration::from_millis(CONFLICT_RETRY_MILLIS * u64::from(attempt))).await;
      }
   }

   /// List every key under a prefix of a directory bucket. A listing that continues
   /// (`start_after` set) reuses the one it continues, so paging through N keys lists
   /// them once instead of once per page.
   async fn list_everything(&self, prefix: &str, start_after: Option<&str>) -> Result<Vec<ListEntry>> {
      {
         let reusable = self.listing.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
         let is_continuing =
            start_after.is_some() && reusable.as_ref().is_some_and(|cached| cached.prefix == prefix && Instant::now() < cached.expires_at);

         if let Some(cached) = reusable.as_ref().filter(|_| is_continuing) {
            return Ok(cached.items.clone());
         }
      }

      let mut items = Vec::new();
      let mut token: Option<String> = None;

      loop {
         let output = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .set_continuation_token(token.take())
            .send()
            .await
            .map_err(to_error)?;

         items.extend(to_list_items(&output));

         match output.next_continuation_token().filter(|_| output.is_truncated().unwrap_or(false)) {
            Some(next) => token = Some(next.to_string()),
            None => break,
         }
      }

      let cached = CachedListing { prefix: prefix.to_string(), items: items.clone(), expires_at: Instant::now() + LISTING_REUSE };

      *self.listing.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(cached);
      Ok(items)
   }

   fn to_result(output: &ListObjectsV2Output, delimiter: Option<&str>) -> ListResult {
      let entries = to_list_items(output);
      let prefixes: Vec<String> = output.common_prefixes().iter().map(|common| common.prefix().unwrap_or("").to_string()).collect();

      if !output.is_truncated().unwrap_or(false) {
         return ListResult { entries, prefixes, truncated: false, next_start_after: None };
      }

      let last_entry = entries.last().map_or("", |entry| entry.key.as_str());
      let last_prefix = prefixes.last().map_or("", String::as_str);

      // A page that ends on a rolled-up prefix continues past every key under it.
      let next_start_after = match delimiter.filter(|value| !value.is_empty()) {
         Some(value) if last_prefix > last_entry => get_start_after_prefix(last_prefix, value),
         _ => last_entry.to_string(),
      };

      ListResult { entries, prefixes, truncated: true, next_start_after: Some(next_start_after) }
   }
}

#[async_trait]
impl BlobStore for S3BlobStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      assert_valid_key(key)?;

      let range_header = range.map(|range| format!("bytes={}-{}", range.offset, range.offset + range.length - 1));
      let request = self.client.get_object().bucket(&self.bucket).key(key).set_range(range_header);

      let output = match request.send().await {
         Ok(output) => output,
         Err(err) if is_not_found(&err) => return Err(QuarryError::NotFound(key.to_string())),
         Err(err) => return Err(to_error(err)),
      };

      let body = output.body.collect().await.map_err(QuarryError::other)?.into_bytes();

      if let Some(range) = range.filter(|range| body.len() as u64 != range.length) {
         return Err(QuarryError::CorruptData(format!("range {}+{} passes the end of {key}", range.offset, range.length)));
      }

      Ok(body)
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      assert_valid_key(key)?;

      let request = self.client.head_object().bucket(&self.bucket).key(key).checksum_mode(ChecksumMode::Enabled);

      match request.send().await {
         Ok(output) => Ok(Some(BlobMetadata {
            size: output.content_length().unwrap_or(0).max(0) as u64,
            crc64nvme: output.checksum_crc64_nvme().unwrap_or("").to_string(),
            last_modified: output.last_modified().and_then(|time| time.to_millis().ok()).unwrap_or(0),
         })),
         Err(err) if is_not_found(&err) => Ok(None),
         Err(err) => Err(to_error(err)),
      }
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      let limit = options.limit.unwrap_or(DEFAULT_LIST_LIMIT);
      let start_after = options.start_after.as_deref();
      let delimiter = options.delimiter.as_deref();

      if is_directory_bucket(&self.bucket) {
         let items = self.list_everything(prefix, start_after).await?;

         return Ok(page_listing(&items, prefix, start_after, delimiter, limit));
      }

      let output = self
         .client
         .list_objects_v2()
         .bucket(&self.bucket)
         .prefix(prefix)
         .set_start_after(options.start_after.clone())
         .set_delimiter(options.delimiter.clone())
         .max_keys(limit as i32)
         .send()
         .await
         .map_err(to_error)?;

      Ok(S3BlobStore::to_result(&output, delimiter))
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      assert_valid_key(key)?;

      if crc64nvme_base64(&body) != crc64nvme {
         return Err(QuarryError::CorruptData(format!("checksum does not match the body for {key}")));
      }

      self.put_conditionally(key, body, crc64nvme).await
   }

   async fn delete(&self, key: &str) -> Result<()> {
      assert_valid_key(key)?;
      self.client.delete_object().bucket(&self.bucket).key(key).send().await.map_err(to_error)?;

      Ok(())
   }
}
