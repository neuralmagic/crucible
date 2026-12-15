//! S3-compatible object storage over system OpenSSL. Callers decide key layout and metadata;
//! this crate only moves bytes and manages multipart uploads.

use anyhow::{Context, Result};
use aws_sdk_s3::config::{RequestChecksumCalculation, ResponseChecksumValidation};
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::pin::Pin;
use std::str::FromStr;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

pub const PART_BYTES: usize = 8 * 1024 * 1024;
pub const CHECK_RETRY: Duration = Duration::from_secs(15);

/// Why a bucket URI was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BucketUriError {
    #[error("bucket URI must be an s3:// URI like s3://bucket/prefix, got `{uri}`")]
    NotS3 { uri: String },
    #[error("bucket URI names no bucket: `{uri}`")]
    NoBucket { uri: String },
}

/// `s3://bucket[/prefix]`: the bucket objects live in and the key prefix under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketUri {
    bucket: String,
    prefix: String,
}

impl BucketUri {
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn key(&self, suffix: &str) -> String {
        let suffix = suffix.trim_start_matches('/');
        match self.prefix.as_str() {
            "" => suffix.to_string(),
            prefix if suffix.is_empty() => prefix.to_string(),
            prefix => format!("{prefix}/{suffix}"),
        }
    }
}

impl FromStr for BucketUri {
    type Err = BucketUriError;

    fn from_str(uri: &str) -> Result<Self, Self::Err> {
        let rest = uri
            .strip_prefix("s3://")
            .ok_or_else(|| BucketUriError::NotS3 {
                uri: uri.to_string(),
            })?;
        let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
        if bucket.is_empty() {
            return Err(BucketUriError::NoBucket {
                uri: uri.to_string(),
            });
        }
        Ok(BucketUri {
            bucket: bucket.to_string(),
            prefix: prefix.trim_matches('/').to_string(),
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[error("object storage is unavailable: {0}")]
pub struct StorageUnavailable(pub String);

#[derive(Debug, thiserror::Error)]
pub enum ObjectError {
    #[error("bucket {bucket} is not reachable: {detail}")]
    Unreachable { bucket: String, detail: String },
    #[error("object {key} not found: {detail}")]
    NotFound { key: String, detail: String },
    #[error("{op} {target}: {detail}")]
    Operation {
        op: &'static str,
        target: String,
        detail: String,
    },
}

fn op_err(
    op: &'static str,
    target: impl Into<String>,
    err: impl std::error::Error + 'static,
) -> anyhow::Error {
    ObjectError::Operation {
        op,
        target: target.into(),
        detail: DisplayErrorContext(err).to_string(),
    }
    .into()
}

#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("payload exceeds the cap of {limit} bytes")]
    TooLarge { limit: u64 },
    #[error("reading the payload stream: {0}")]
    Source(String),
    #[error(transparent)]
    Store(#[from] anyhow::Error),
}

/// What [`ObjectStore::upload`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uploaded {
    pub digest: String,
    pub bytes: u64,
}

/// One uploaded part of a multipart upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub number: i32,
    pub etag: Option<String>,
}

/// An object [`ObjectStore::list_sized`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub key: String,
    pub bytes: u64,
}

/// An in-progress multipart upload in the bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InProgressUpload {
    pub key: String,
    pub upload_id: String,
}

/// Stream of bytes from [`ObjectStore::get_stream`].
pub struct ObjectStream {
    key: String,
    inner: ByteStream,
}

impl Stream for ObjectStream {
    type Item = Result<Bytes, StorageUnavailable>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => Poll::Ready(Some(Ok(bytes))),
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(StorageUnavailable(format!(
                "reading object {}: {e}",
                self.key
            ))))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Fixed-size splitter with an inline SHA-256 hasher.
pub struct Chunker {
    chunk_bytes: usize,
    buf: Vec<u8>,
    hasher: Sha256,
    total: u64,
}

impl Chunker {
    pub fn new(chunk_bytes: usize) -> Self {
        Chunker {
            chunk_bytes,
            buf: Vec::new(),
            hasher: Sha256::new(),
            total: 0,
        }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.hasher.update(data);
        self.total = self
            .total
            .saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
        self.buf.extend_from_slice(data);
        let mut full = Vec::new();
        while self.buf.len() >= self.chunk_bytes {
            let tail = self.buf.split_off(self.chunk_bytes);
            full.push(std::mem::replace(&mut self.buf, tail));
        }
        full
    }

    pub fn finish(self) -> (Option<Vec<u8>>, String, u64) {
        let mut digest = String::with_capacity("sha256:".len() + 64);
        digest.push_str("sha256:");
        for b in self.hasher.finalize() {
            let _ = write!(digest, "{b:02x}");
        }
        let tail = (!self.buf.is_empty()).then_some(self.buf);
        (tail, digest, self.total)
    }
}

/// A bucket client plus where in it objects live. Cheap to clone.
#[derive(Clone, Debug)]
pub struct ObjectStore {
    client: aws_sdk_s3::Client,
    location: BucketUri,
}

impl ObjectStore {
    pub async fn from_env(location: BucketUri) -> Self {
        let conf = crucible_crypto::aws::sdk_config().await;
        ObjectStore::from_sdk_config(&conf, location)
    }

    pub fn from_sdk_config(conf: &aws_config::SdkConfig, location: BucketUri) -> Self {
        let s3 = aws_sdk_s3::config::Builder::from(conf)
            .force_path_style(conf.endpoint_url().is_some())
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .build();
        ObjectStore {
            client: aws_sdk_s3::Client::from_conf(s3),
            location,
        }
    }

    pub fn location(&self) -> &BucketUri {
        &self.location
    }

    pub fn key(&self, suffix: &str) -> String {
        self.location.key(suffix)
    }

    pub async fn check(&self) -> Result<()> {
        self.client
            .head_bucket()
            .bucket(&self.location.bucket)
            .send()
            .await
            .map_err(|e| ObjectError::Unreachable {
                bucket: self.location.bucket.clone(),
                detail: DisplayErrorContext(e).to_string(),
            })?;
        Ok(())
    }

    pub async fn check_until_reachable(self, retry: Duration) {
        while let Err(e) = self.check().await {
            tracing::error!(
                bucket = self.location.bucket(),
                error = format!("{e:#}"),
                "bucket check failed, retrying"
            );
            tokio::time::sleep(retry).await;
        }
        tracing::info!(bucket = self.location.bucket(), "bucket reachable");
    }

    pub async fn create_bucket(&self) -> Result<()> {
        self.client
            .create_bucket()
            .bucket(&self.location.bucket)
            .send()
            .await
            .map_err(|e| op_err("CreateBucket", &self.location.bucket, e))?;
        Ok(())
    }

    pub async fn ensure_bucket(&self) -> Result<()> {
        if let Err(create) = self.create_bucket().await {
            self.check()
                .await
                .with_context(|| format!("creating bucket failed ({create:#})"))?;
        }
        Ok(())
    }

    pub async fn put(&self, key: &str, data: Vec<u8>) -> Result<()> {
        self.client
            .put_object()
            .bucket(&self.location.bucket)
            .key(key)
            .body(ByteStream::from(data))
            .send()
            .await
            .map_err(|e| op_err("PutObject", key, e))?;
        Ok(())
    }

    /// Writes `key` only if no object holds it yet (`If-None-Match: *`). Answers whether it was
    /// written: false means another writer got there first, and its object is left alone.
    pub async fn put_if_absent(&self, key: &str, data: Vec<u8>) -> Result<bool> {
        let sent = self
            .client
            .put_object()
            .bucket(&self.location.bucket)
            .key(key)
            .if_none_match("*")
            .body(ByteStream::from(data))
            .send()
            .await;
        match sent {
            Ok(_) => Ok(true),
            Err(e) if e.raw_response().is_some_and(|r| r.status().as_u16() == 412) => Ok(false),
            Err(e) => Err(op_err("PutObject", key, e)),
        }
    }

    pub async fn upload<S, B, E>(
        &self,
        key: &str,
        max_bytes: u64,
        stream: S,
    ) -> Result<Uploaded, UploadError>
    where
        S: Stream<Item = Result<B, E>> + Unpin,
        B: AsRef<[u8]>,
        E: std::fmt::Display,
    {
        let mut upload = StreamUpload {
            store: self,
            key,
            upload_id: None,
            parts: Vec::new(),
        };
        let result = upload.run(max_bytes, stream).await;
        if result.is_err() {
            upload.abort().await;
        }
        result
    }

    pub async fn get_stream(&self, key: &str) -> Result<ObjectStream> {
        let out = self
            .client
            .get_object()
            .bucket(&self.location.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| {
                let missing = e.as_service_error().is_some_and(|e| e.is_no_such_key());
                let detail = DisplayErrorContext(e).to_string();
                match missing {
                    true => anyhow::Error::new(ObjectError::NotFound {
                        key: key.to_string(),
                        detail,
                    }),
                    false => {
                        anyhow::Error::new(StorageUnavailable(format!("GetObject {key}: {detail}")))
                    }
                }
            })?;
        Ok(ObjectStream {
            key: key.to_string(),
            inner: out.body,
        })
    }

    pub async fn get(&self, key: &str) -> Result<Vec<u8>> {
        let mut stream = self.get_stream(key).await?;
        let mut data = Vec::new();
        while let Some(chunk) = stream.next().await {
            data.extend_from_slice(&chunk?);
        }
        Ok(data)
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        self.client
            .delete_object()
            .bucket(&self.location.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| op_err("DeleteObject", key, e))?;
        Ok(())
    }

    pub async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        Ok(self
            .list_sized(prefix)
            .await?
            .into_iter()
            .map(|o| o.key)
            .collect())
    }

    /// Every object under `prefix`, with its size.
    pub async fn list_sized(&self, prefix: &str) -> Result<Vec<Listed>> {
        let mut objects = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut req = self
                .client
                .list_objects_v2()
                .bucket(&self.location.bucket)
                .prefix(prefix);
            if let Some(t) = token.take() {
                req = req.continuation_token(t);
            }
            let out = req
                .send()
                .await
                .map_err(|e| op_err("ListObjectsV2", prefix, e))?;
            for obj in out.contents() {
                if let Some(key) = obj.key() {
                    objects.push(Listed {
                        key: key.to_string(),
                        bytes: obj.size().and_then(|n| u64::try_from(n).ok()).unwrap_or(0),
                    });
                }
            }
            if out.is_truncated() == Some(true) {
                token = out.next_continuation_token().map(str::to_string);
                if token.is_none() {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(objects)
    }

    pub async fn delete_prefix(&self, prefix: &str) -> Result<()> {
        for key in self.list(prefix).await? {
            self.delete(&key).await?;
        }
        Ok(())
    }

    pub async fn list_multipart_uploads(&self, prefix: &str) -> Result<Vec<InProgressUpload>> {
        let out = self
            .client
            .list_multipart_uploads()
            .bucket(&self.location.bucket)
            .prefix(prefix)
            .send()
            .await
            .map_err(|e| op_err("ListMultipartUploads", prefix, e))?;
        Ok(out
            .uploads()
            .iter()
            .filter_map(|u| {
                Some(InProgressUpload {
                    key: u.key()?.to_string(),
                    upload_id: u.upload_id()?.to_string(),
                })
            })
            .collect())
    }

    pub async fn create_multipart(&self, key: &str) -> Result<String> {
        let created = self
            .client
            .create_multipart_upload()
            .bucket(&self.location.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| op_err("CreateMultipartUpload", key, e))?;
        created
            .upload_id
            .with_context(|| format!("CreateMultipartUpload {key} returned no upload id"))
    }

    pub async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: i32,
        data: Vec<u8>,
    ) -> Result<Part> {
        let out = self
            .client
            .upload_part()
            .bucket(&self.location.bucket)
            .key(key)
            .upload_id(upload_id)
            .part_number(part_number)
            .body(ByteStream::from(data))
            .send()
            .await
            .map_err(|e| op_err("UploadPart", format!("{key} #{part_number}"), e))?;
        Ok(Part {
            number: part_number,
            etag: out.e_tag,
        })
    }

    pub async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[Part],
    ) -> Result<()> {
        let completed: Vec<CompletedPart> = parts
            .iter()
            .map(|p| {
                CompletedPart::builder()
                    .part_number(p.number)
                    .set_e_tag(p.etag.clone())
                    .build()
            })
            .collect();
        self.client
            .complete_multipart_upload()
            .bucket(&self.location.bucket)
            .key(key)
            .upload_id(upload_id)
            .multipart_upload(
                CompletedMultipartUpload::builder()
                    .set_parts(Some(completed))
                    .build(),
            )
            .send()
            .await
            .map_err(|e| op_err("CompleteMultipartUpload", key, e))?;
        Ok(())
    }

    pub async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<()> {
        self.client
            .abort_multipart_upload()
            .bucket(&self.location.bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
            .await
            .map_err(|e| op_err("AbortMultipartUpload", key, e))?;
        Ok(())
    }
}

struct StreamUpload<'a> {
    store: &'a ObjectStore,
    key: &'a str,
    upload_id: Option<String>,
    parts: Vec<Part>,
}

impl StreamUpload<'_> {
    async fn run<S, B, E>(&mut self, max_bytes: u64, mut stream: S) -> Result<Uploaded, UploadError>
    where
        S: Stream<Item = Result<B, E>> + Unpin,
        B: AsRef<[u8]>,
        E: std::fmt::Display,
    {
        let mut chunker = Chunker::new(PART_BYTES);
        while let Some(piece) = stream.next().await {
            let piece = piece.map_err(|e| UploadError::Source(e.to_string()))?;
            let piece = piece.as_ref();
            let piece_len = u64::try_from(piece.len()).unwrap_or(u64::MAX);
            if chunker.total().saturating_add(piece_len) > max_bytes {
                return Err(UploadError::TooLarge { limit: max_bytes });
            }
            for part in chunker.push(piece) {
                self.put_part(part).await?;
            }
        }
        let (tail, digest, bytes) = chunker.finish();
        if self.upload_id.is_none() {
            self.store.put(self.key, tail.unwrap_or_default()).await?;
        } else {
            if let Some(tail) = tail {
                self.put_part(tail).await?;
            }
            if let Some(upload_id) = self.upload_id.take() {
                self.store
                    .complete_multipart(self.key, &upload_id, &self.parts)
                    .await?;
            }
        }
        Ok(Uploaded { digest, bytes })
    }

    async fn put_part(&mut self, data: Vec<u8>) -> Result<()> {
        let upload_id = match &self.upload_id {
            Some(id) => id.as_str(),
            None => {
                let id = self.store.create_multipart(self.key).await?;
                self.upload_id.insert(id).as_str()
            }
        };
        let part_number =
            i32::try_from(self.parts.len() + 1).context("multipart part count exceeds i32")?;
        let part = self
            .store
            .upload_part(self.key, upload_id, part_number, data)
            .await?;
        self.parts.push(part);
        Ok(())
    }

    async fn abort(&mut self) {
        let Some(upload_id) = self.upload_id.take() else {
            return;
        };
        if let Err(e) = self.store.abort_multipart(self.key, &upload_id).await {
            tracing::warn!(
                key = self.key,
                error = format!("{e:#}"),
                "aborting a failed multipart upload"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{BucketUri, BucketUriError, Chunker};

    #[test]
    fn a_bucket_uri_splits_bucket_and_trimmed_prefix() {
        let uri: BucketUri = "s3://evidence/crucible/prod/".parse().expect("parse");
        assert_eq!(uri.bucket(), "evidence");
        assert_eq!(uri.prefix(), "crucible/prod");
        assert_eq!(uri.key("artifacts/1"), "crucible/prod/artifacts/1");
        assert_eq!(uri.key("/artifacts/1"), "crucible/prod/artifacts/1");
        let bare: BucketUri = "s3://evidence".parse().expect("parse");
        assert_eq!(bare.prefix(), "");
        assert_eq!(bare.key("artifacts/1"), "artifacts/1");
    }

    #[test]
    fn a_bucket_uri_refuses_other_schemes_and_a_missing_bucket() {
        assert_eq!(
            "https://evidence".parse::<BucketUri>(),
            Err(BucketUriError::NotS3 {
                uri: "https://evidence".to_string()
            })
        );
        assert_eq!(
            "s3:///prefix".parse::<BucketUri>(),
            Err(BucketUriError::NoBucket {
                uri: "s3:///prefix".to_string()
            })
        );
    }

    #[test]
    fn chunker_splits_fixed_chunks_and_hashes_all_bytes() {
        let mut chunker = Chunker::new(4);
        assert_eq!(chunker.push(b"ab"), Vec::<Vec<u8>>::new());
        assert_eq!(
            chunker.push(b"cdefghij"),
            vec![b"abcd".to_vec(), b"efgh".to_vec()]
        );
        let (tail, digest, total) = chunker.finish();
        assert_eq!(tail, Some(b"ij".to_vec()));
        assert_eq!(total, 10);
        assert!(digest.starts_with("sha256:"));
        assert_eq!(digest.len(), "sha256:".len() + 64);
    }
}
