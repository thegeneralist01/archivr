//! Streaming S3-compatible object storage, with resolved credentials supplied by the caller.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use object_store::aws::{AmazonS3Builder, Checksum};
use object_store::buffered::BufWriter;
use object_store::path::Path;
use object_store::{
    Certificate, ClientOptions, GetOptions, ObjectStore, ObjectStoreExt, PutMode, PutOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    BackendCapabilities, BackendKind, BoxAsyncRead, BoxByteStream, BoxMetaStream, HealthReport,
    ObjectMeta, PutResult, StorageBackend,
};
use crate::error::{StorageError, StorageResult};

pub struct S3Params {
    pub bucket: String,
    pub region: String,
    pub endpoint: Option<String>,
    pub path_style: bool,
    pub allow_http: bool,
    pub custom_ca_pem: Option<Vec<u8>>,
    pub access_key_id: String,
    pub secret_access_key: String,
}

pub struct S3Backend {
    id: String,
    store: Arc<dyn ObjectStore>,
    conditional_put: AtomicU8,
    server_side_sha256: bool,
}

impl S3Backend {
    pub fn connect(id: impl Into<String>, params: S3Params) -> StorageResult<Self> {
        let mut client = ClientOptions::new().with_allow_http(params.allow_http);
        if let Some(pem) = params.custom_ca_pem {
            let certificate = Certificate::from_pem(&pem)
                .map_err(|e| StorageError::Misconfigured(e.to_string()))?;
            client = client.with_root_certificate(certificate);
        }
        let mut builder = AmazonS3Builder::new()
            .with_bucket_name(params.bucket)
            .with_region(params.region)
            .with_access_key_id(params.access_key_id)
            .with_secret_access_key(params.secret_access_key)
            .with_virtual_hosted_style_request(!params.path_style)
            .with_allow_http(params.allow_http)
            .with_client_options(client)
            .with_checksum_algorithm(Checksum::SHA256);
        if let Some(endpoint) = params.endpoint {
            builder = builder.with_endpoint(endpoint);
        }
        let store = builder
            .build()
            .map_err(|e| StorageError::Misconfigured(e.to_string()))?;
        let mut backend = Self::from_object_store(id, Arc::new(store));
        backend.server_side_sha256 = true;
        Ok(backend)
    }

    pub fn from_object_store(id: impl Into<String>, store: Arc<dyn ObjectStore>) -> Self {
        Self {
            id: id.into(),
            store,
            conditional_put: AtomicU8::new(0),
            server_side_sha256: false,
        }
    }
}

pub(super) fn validate_key(key: &str) -> StorageResult<()> {
    if key.contains('\\')
        || key
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(StorageError::Misconfigured(
            "invalid relative object key".into(),
        ));
    }
    Ok(())
}

pub(super) fn validate_prefix(prefix: &str) -> StorageResult<()> {
    if !prefix.is_empty() {
        validate_key(prefix.strip_suffix('/').unwrap_or(prefix))?;
    }
    Ok(())
}

fn object_path(key: &str) -> StorageResult<Path> {
    validate_key(key)?;
    Path::parse(key).map_err(|error| StorageError::Misconfigured(error.to_string()))
}

fn map_error(error: object_store::Error) -> StorageError {
    match error {
        object_store::Error::NotFound { .. } => StorageError::NotFound,
        object_store::Error::PermissionDenied { .. }
        | object_store::Error::Unauthenticated { .. } => {
            StorageError::AuthFailed(error.to_string())
        }
        object_store::Error::Generic { .. } => {
            let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
            while let Some(cause) = source {
                if let Some(io) = cause.downcast_ref::<std::io::Error>()
                    && matches!(
                        io.kind(),
                        std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::NotConnected
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::HostUnreachable
                            | std::io::ErrorKind::NetworkUnreachable
                    )
                {
                    return StorageError::Offline(error.to_string());
                }
                let message = cause.to_string().to_ascii_lowercase();
                if message.contains("connect error")
                    || message.contains("connection refused")
                    || message.contains("timed out")
                    || message.contains("timeout")
                    || message.contains("dns error")
                {
                    return StorageError::Offline(error.to_string());
                }
                source = cause.source();
            }
            StorageError::Transient(error.to_string())
        }
        _ => StorageError::Transient(error.to_string()),
    }
}

fn map_io(error: std::io::Error) -> StorageError {
    let message = error.to_string();
    // BufWriter preserves object_store's typed error inside the I/O error.
    if let Some(inner) = error.into_inner() {
        match inner.downcast::<object_store::Error>() {
            Ok(error) => map_error(*error),
            Err(error) => StorageError::Transient(error.to_string()),
        }
    } else {
        StorageError::Transient(message)
    }
}

fn meta(meta: object_store::ObjectMeta) -> ObjectMeta {
    ObjectMeta {
        key: meta.location.to_string(),
        size: meta.size,
        last_modified: Some(meta.last_modified),
        e_tag: meta.e_tag,
    }
}

#[async_trait]
impl StorageBackend for S3Backend {
    fn id(&self) -> &str {
        &self.id
    }
    fn kind(&self) -> BackendKind {
        BackendKind::S3
    }
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            conditional_put: match self.conditional_put.load(Ordering::Relaxed) {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            },
            server_side_sha256: self.server_side_sha256,
        }
    }
    async fn health_check(&self) -> StorageResult<HealthReport> {
        let start = Instant::now();
        self.store.list(None).try_next().await.map_err(map_error)?;
        let probe = object_path(&format!(".archivr-probe-{}", uuid::Uuid::new_v4()))?;
        match self.store.head(&probe).await {
            Ok(_) | Err(object_store::Error::NotFound { .. }) => {}
            Err(e) => return Err(map_error(e)),
        }
        let supported = match self
            .store
            .put_opts(
                &probe,
                Vec::new().into(),
                PutOptions {
                    mode: PutMode::Create,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(_) => {
                self.store.delete(&probe).await.map_err(map_error)?;
                true
            }
            Err(object_store::Error::AlreadyExists { .. }) => true,
            Err(_) => false,
        };
        self.conditional_put
            .store(if supported { 2 } else { 1 }, Ordering::Relaxed);
        Ok(HealthReport {
            latency_ms: start.elapsed().as_millis() as u64,
            detail: "bucket reachable".into(),
            capabilities: self.capabilities(),
        })
    }
    async fn head(&self, key: &str) -> StorageResult<Option<ObjectMeta>> {
        let path = object_path(key)?;
        match self.store.head(&path).await {
            Ok(value) => Ok(Some(meta(value))),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(map_error(e)),
        }
    }
    async fn put_stream(
        &self,
        key: &str,
        mut body: BoxAsyncRead,
        expected_len: u64,
    ) -> StorageResult<PutResult> {
        let path = object_path(key)?;
        let mut writer = BufWriter::new(Arc::clone(&self.store), path);
        let upload = async {
            let copied = tokio::io::copy(&mut body.as_mut().take(expected_len), &mut writer)
                .await
                .map_err(map_io)?;
            let mut extra = [0];
            if copied != expected_len || body.read(&mut extra).await.map_err(map_io)? != 0 {
                return Err(StorageError::CorruptData(
                    "upload body length does not match expected_len".into(),
                ));
            }
            writer.shutdown().await.map_err(map_io)?;
            Ok(PutResult {
                stored_size: copied,
                e_tag: None,
            })
        }
        .await;
        if upload.is_err() {
            let _ = writer.abort().await;
        }
        upload
    }
    async fn get_range(&self, key: &str, range: Range<u64>) -> StorageResult<BoxByteStream> {
        let path = object_path(key)?;
        if range.start > range.end {
            return Err(StorageError::Misconfigured("reversed byte range".into()));
        }
        if range.is_empty() {
            return Ok(Box::pin(futures::stream::empty()));
        }
        let result = self
            .store
            .get_opts(&path, GetOptions::new().with_range(Some(range)))
            .await
            .map_err(map_error)?;
        Ok(Box::pin(result.into_stream().map_err(map_error)))
    }
    async fn delete(&self, key: &str) -> StorageResult<()> {
        let path = object_path(key)?;
        match self.store.delete(&path).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(map_error(e)),
        }
    }
    async fn list(&self, prefix: &str) -> StorageResult<BoxMetaStream> {
        validate_prefix(prefix)?;
        // ObjectStore prefixes are path-segment based; the public contract is lexical.
        Path::parse(prefix.strip_suffix('/').unwrap_or(prefix))
            .map_err(|error| StorageError::Misconfigured(error.to_string()))?;
        let parent = prefix
            .rsplit_once('/')
            .map(|(parent, _)| object_path(parent))
            .transpose()?;
        let prefix = prefix.to_owned();
        Ok(Box::pin(self.store.list(parent.as_ref()).filter_map(
            move |result| {
                let value = match result {
                    Ok(value) if value.location.as_ref().starts_with(&prefix) => {
                        Some(Ok(meta(value)))
                    }
                    Ok(_) => None,
                    Err(e) => Some(Err(map_error(e))),
                };
                std::future::ready(value)
            },
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::memory::InMemory;
    use std::io::Cursor;

    async fn bytes(backend: &S3Backend, key: &str, range: Range<u64>) -> Vec<u8> {
        backend
            .get_range(key, range)
            .await
            .unwrap()
            .try_fold(Vec::new(), |mut output, chunk| async move {
                output.extend_from_slice(&chunk);
                Ok(output)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn multipart_roundtrip_ranges_and_object_lifecycle() {
        let backend = S3Backend::from_object_store("memory", Arc::new(InMemory::new()));
        let data: Vec<u8> = (0..10 * 1024 * 1024 + 19)
            .map(|i| (i % 251) as u8)
            .collect();
        backend
            .put_stream(
                "archive/blobs/value",
                Box::pin(Cursor::new(data.clone())),
                data.len() as u64,
            )
            .await
            .unwrap();
        for range in [
            0..1,
            65535..65537,
            data.len() as u64 - 1..data.len() as u64,
            0..data.len() as u64,
            7..7,
        ] {
            assert_eq!(
                bytes(&backend, "archive/blobs/value", range.clone()).await,
                data[range.start as usize..range.end as usize]
            );
        }
        assert_eq!(
            backend
                .head("archive/blobs/value")
                .await
                .unwrap()
                .unwrap()
                .size,
            data.len() as u64
        );
        assert!(backend.head("missing").await.unwrap().is_none());
        let listed = backend
            .list("archive/blobs/val")
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(listed[0].key, "archive/blobs/value");
        assert!(
            backend
                .health_check()
                .await
                .unwrap()
                .capabilities
                .conditional_put
                .unwrap()
        );
        backend.delete("archive/blobs/value").await.unwrap();
        backend.delete("archive/blobs/value").await.unwrap();
        assert!(backend.head("archive/blobs/value").await.unwrap().is_none());
        assert!(
            backend
                .list("")
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn special_characters_preserve_literal_keys_and_prefixes() {
        let store = Arc::new(InMemory::new());
        let backend = S3Backend::from_object_store("memory", store.clone());
        let key = "archive#100%/blobs/report #50%.txt";
        backend
            .put_stream(key, Box::pin(Cursor::new(b"literal")), 7)
            .await
            .unwrap();
        let path = Path::parse(key).unwrap();
        assert_eq!(store.head(&path).await.unwrap().size, 7);
        assert_eq!(backend.head(key).await.unwrap().unwrap().key, key);
        assert_eq!(bytes(&backend, key, 1..6).await, b"itera");
        for prefix in ["", "archive#100%/", "archive#100%/blobs/report #50%"] {
            let values = backend
                .list(prefix)
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            assert_eq!(
                values
                    .iter()
                    .map(|value| value.key.as_str())
                    .collect::<Vec<_>>(),
                vec![key]
            );
        }
        backend.delete(key).await.unwrap();
        assert!(matches!(
            store.head(&path).await,
            Err(object_store::Error::NotFound { .. })
        ));
    }

    #[tokio::test]
    async fn invalid_lengths_never_publish() {
        let backend = S3Backend::from_object_store("memory", Arc::new(InMemory::new()));
        for (body, expected) in [
            (vec![1, 2], 3),
            (vec![1, 2], 1),
            (vec![0; 10 * 1024 * 1024 + 1], 11 * 1024 * 1024),
        ] {
            assert!(matches!(
                backend
                    .put_stream("blob", Box::pin(Cursor::new(body)), expected)
                    .await,
                Err(StorageError::CorruptData(_))
            ));
            assert!(backend.head("blob").await.unwrap().is_none());
        }
        for key in ["/absolute", "a//b", "../b", "a/./b", "a\\b", ""] {
            assert!(
                backend
                    .put_stream(key, Box::pin(Cursor::new(Vec::new())), 0)
                    .await
                    .is_err()
            );
        }
    }
}
