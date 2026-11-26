//! A `BlobStore` for an S3 Express One Zone serving bucket that signs its own GETs with
//! the bucket's session. The SDK's per-request pipeline costs more processor time than
//! the read itself on a single-core host, so GETs go straight to HTTP with a cached
//! signing key. `head`, `list`, and every write are rare and go through `S3BlobStore`.
//!
//! The host must install a rustls crypto provider before the first read (for example
//! `rustls::crypto::ring::default_provider().install_default()`): a library cannot know
//! which provider the rest of the process uses.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use hmac::{Hmac, Mac};
use http_body_util::{BodyExt, Empty};
use hyper::Request;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use sha2::{Digest, Sha256};
use time::macros::format_description;
use time::OffsetDateTime;
use tokio::sync::{Mutex, Semaphore};

use crate::errors::{QuarryError, Result};
use crate::storage::blob_store::{BlobMetadata, BlobStore, ByteRange, ListOptions, ListResult, PutResult};
use crate::storage::keys::assert_valid_key;
use crate::storage::s3_blob_store::S3BlobStore;

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const SIGNED_HEADERS: &str = "host;x-amz-content-sha256;x-amz-date;x-amz-s3session-token";

/// Refresh a session this long before it expires, so no read signs with one about to end.
const SESSION_REFRESH: Duration = Duration::from_secs(60);

struct Session {
   access_key_id: String,
   secret_key: String,
   token: String,
   expires_at: SystemTime,
}

struct SigningKey {
   day: String,
   secret: String,
   key: Vec<u8>,
}

type HttpClient = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

fn hmac_sha256(key: &[u8], value: &str) -> Vec<u8> {
   let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes a key of any size");

   mac.update(value.as_bytes());
   mac.finalize().into_bytes().to_vec()
}

/// Percent-encode a key segment the way SigV4 canonical URIs expect.
fn uri_encode(segment: &str) -> String {
   let mut encoded = String::with_capacity(segment.len());

   for byte in segment.bytes() {
      let is_unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');

      if is_unreserved {
         encoded.push(byte as char);
      } else {
         encoded.push_str(&format!("%{byte:02X}"));
      }
   }

   encoded
}

pub struct ExpressStore {
   http: HttpClient,
   s3: aws_sdk_s3::Client,
   bucket: String,
   host: String,
   region: String,
   session: Mutex<Option<Arc<Session>>>,
   signing_key: std::sync::Mutex<Option<SigningKey>>,
   permits: Semaphore,
   metadata: S3BlobStore,
}

impl ExpressStore {
   /// `bucket` is a directory bucket name (`{base}--{zone}--x-s3`) in `region`; at most
   /// `max_sockets` GETs are in flight at once.
   pub fn new(s3: aws_sdk_s3::Client, bucket: String, region: String, max_sockets: usize) -> ExpressStore {
      let zone = bucket.split("--").nth(1).unwrap_or_default().to_string();
      let host = format!("{bucket}.s3express-{zone}.{region}.amazonaws.com");

      let connector = hyper_rustls::HttpsConnectorBuilder::new().with_webpki_roots().https_only().enable_http1().build();

      ExpressStore {
         http: Client::builder(TokioExecutor::new()).build(connector),
         metadata: S3BlobStore::new(s3.clone(), bucket.clone()),
         s3,
         bucket,
         host,
         region,
         session: Mutex::new(None),
         signing_key: std::sync::Mutex::new(None),
         permits: Semaphore::new(max_sockets.max(1)),
      }
   }

   async fn get_session(&self) -> Result<Arc<Session>> {
      // Held across the refresh, so concurrent reads wait for one CreateSession.
      let mut current = self.session.lock().await;

      if let Some(session) = current.as_ref() {
         let remaining = session.expires_at.duration_since(SystemTime::now()).unwrap_or_default();

         if remaining > SESSION_REFRESH {
            return Ok(session.clone());
         }
      }

      let output = self
         .s3
         .create_session()
         .bucket(&self.bucket)
         .send()
         .await
         .map_err(|err| QuarryError::Other(aws_sdk_s3::error::DisplayErrorContext(err).to_string()))?;
      let credentials = output.credentials().ok_or_else(|| QuarryError::Other("CreateSession returned no credentials".to_string()))?;

      let session = Arc::new(Session {
         access_key_id: credentials.access_key_id().to_string(),
         secret_key: credentials.secret_access_key().to_string(),
         token: credentials.session_token().to_string(),
         expires_at: SystemTime::try_from(*credentials.expiration()).map_err(QuarryError::other)?,
      });

      *current = Some(session.clone());
      Ok(session)
   }

   fn get_signing_key(&self, day: &str, secret: &str) -> Vec<u8> {
      let mut cached = self.signing_key.lock().unwrap_or_else(|poisoned| poisoned.into_inner());

      if let Some(existing) = cached.as_ref().filter(|existing| existing.day == day && existing.secret == secret) {
         return existing.key.clone();
      }

      let key = [self.region.as_str(), "s3express", "aws4_request"]
         .iter()
         .fold(hmac_sha256(format!("AWS4{secret}").as_bytes(), day), |key, part| hmac_sha256(&key, part));

      *cached = Some(SigningKey { day: day.to_string(), secret: secret.to_string(), key: key.clone() });
      key
   }

   fn build_request(&self, session: &Session, key: &str, range: Option<ByteRange>) -> Result<Request<Empty<Bytes>>> {
      let amz_date =
         OffsetDateTime::now_utc().format(format_description!("[year][month][day]T[hour][minute][second]Z")).map_err(QuarryError::other)?;
      let day = &amz_date[..8];
      let path = format!("/{}", key.split('/').map(uri_encode).collect::<Vec<_>>().join("/"));
      let scope = format!("{day}/{}/s3express/aws4_request", self.region);

      let canonical = format!(
         "GET\n{path}\n\nhost:{}\nx-amz-content-sha256:{EMPTY_SHA256}\nx-amz-date:{amz_date}\n\
             x-amz-s3session-token:{}\n\n{SIGNED_HEADERS}\n{EMPTY_SHA256}",
         self.host, session.token,
      );
      let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex::encode(Sha256::digest(canonical.as_bytes())));
      let signature = hex::encode(hmac_sha256(&self.get_signing_key(day, &session.secret_key), &string_to_sign));
      let authorization =
         format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={SIGNED_HEADERS}, Signature={signature}", session.access_key_id,);

      let mut request = Request::get(format!("https://{}{path}", self.host))
         .header("x-amz-content-sha256", EMPTY_SHA256)
         .header("x-amz-date", &amz_date)
         .header("x-amz-s3session-token", &session.token)
         .header("authorization", authorization);

      if let Some(range) = range {
         request = request.header("range", format!("bytes={}-{}", range.offset, range.offset + range.length - 1));
      }

      request.body(Empty::new()).map_err(QuarryError::other)
   }
}

#[async_trait]
impl BlobStore for ExpressStore {
   async fn get(&self, key: &str, range: Option<ByteRange>) -> Result<Bytes> {
      assert_valid_key(key)?;

      let _permit = self.permits.acquire().await.map_err(QuarryError::other)?;
      let session = self.get_session().await?;
      let request = self.build_request(&session, key, range)?;
      let response = self.http.request(request).await.map_err(QuarryError::other)?;
      let status = response.status().as_u16();
      let body = response.into_body().collect().await.map_err(QuarryError::other)?.to_bytes();

      if status == 404 {
         return Err(QuarryError::NotFound(key.to_string()));
      }

      if status != 200 && status != 206 {
         // The body can repeat the signed request, with the session token in it, so only
         // its error code goes into the error.
         let code = get_error_code(&String::from_utf8_lossy(&body));

         return Err(QuarryError::Other(format!("S3 Express GET {key} failed with {status} {code}")));
      }

      if let Some(range) = range.filter(|range| body.len() as u64 != range.length) {
         return Err(QuarryError::CorruptData(format!("range {}+{} passes the end of {key}", range.offset, range.length)));
      }

      Ok(body)
   }

   async fn head(&self, key: &str) -> Result<Option<BlobMetadata>> {
      self.metadata.head(key).await
   }

   async fn list(&self, prefix: &str, options: ListOptions) -> Result<ListResult> {
      self.metadata.list(prefix, options).await
   }

   async fn put_if_absent(&self, key: &str, body: Bytes, crc64nvme: &str) -> Result<PutResult> {
      self.metadata.put_if_absent(key, body, crc64nvme).await
   }

   async fn delete(&self, key: &str) -> Result<()> {
      self.metadata.delete(key).await
   }
}

/// The `Code` of an S3 error body, when it is a plain code, or `unknown`.
fn get_error_code(body: &str) -> String {
   let code = body.split_once("<Code>").and_then(|(_, rest)| rest.split_once("</Code>")).map_or("", |(code, _)| code);

   match !code.is_empty() && code.len() <= 64 && code.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
      true => code.to_string(),
      false => "unknown".to_string(),
   }
}

#[cfg(test)]
mod tests {
   use super::get_error_code;

   #[test]
   fn keeps_only_a_plain_error_code() {
      let body = "<Error><Code>SignatureDoesNotMatch</Code><CanonicalRequest>x-amz-s3session-token:secret</CanonicalRequest></Error>";

      assert_eq!(get_error_code(body), "SignatureDoesNotMatch");
      assert_eq!(get_error_code("<Error><Code>a b</Code></Error>"), "unknown");
      assert_eq!(get_error_code("no xml here"), "unknown");
   }
}
