//! Pinned-host-key SFTP storage with bounded, persistent SSH/SFTP connections.

use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use russh::client;
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, decode_secret_key};
use russh_sftp::client::{SftpSession, error::Error as SftpError};
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::s3::{validate_key, validate_prefix};
use super::{
    BackendCapabilities, BackendKind, BoxAsyncRead, BoxByteStream, BoxMetaStream, HealthReport,
    ObjectMeta, PutResult, StorageBackend,
};
use crate::error::{StorageError, StorageResult};

pub enum SftpAuth {
    Key {
        private_key_pem: String,
        passphrase: Option<String>,
    },
    Agent,
    Password(String),
    None,
}

pub struct SftpParams {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub root: String,
    pub host_key_sha256: String,
    pub auth: SftpAuth,
    pub pool_size: usize,
}

struct HostHandler {
    expected: Option<String>,
    presented: Arc<StdMutex<Option<(String, String)>>>,
}

impl From<russh::Error> for StorageError {
    fn from(error: russh::Error) -> Self {
        match &error {
            russh::Error::ConnectionTimeout
            | russh::Error::KeepaliveTimeout
            | russh::Error::InactivityTimeout
            | russh::Error::Elapsed(_) => StorageError::Offline(error.to_string()),
            russh::Error::IO(io)
                if matches!(
                    io.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::NotConnected
                        | std::io::ErrorKind::HostUnreachable
                        | std::io::ErrorKind::NetworkUnreachable
                ) =>
            {
                StorageError::Offline(error.to_string())
            }
            russh::Error::NotAuthenticated
            | russh::Error::UnsupportedAuthMethod
            | russh::Error::NoAuthMethod => StorageError::AuthFailed(error.to_string()),
            _ => StorageError::Transient(error.to_string()),
        }
    }
}

impl client::Handler for HostHandler {
    type Error = StorageError;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> StorageResult<bool> {
        let key = key.public_key();
        let actual = key.fingerprint(HashAlg::Sha256).to_string();
        *self.presented.lock().expect("host key lock poisoned") =
            Some((actual.clone(), key.algorithm().to_string()));
        if let Some(expected) = &self.expected
            && expected != &actual
        {
            return Err(StorageError::HostKeyMismatch {
                expected: expected.clone(),
                actual,
            });
        }
        Ok(true)
    }

    async fn auth_banner(
        &mut self,
        banner: &str,
        _session: &mut client::Session,
    ) -> StorageResult<()> {
        eprintln!("info: {banner}");
        Ok(())
    }
}

fn ssh_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        ..Default::default()
    })
}

async fn connect_ssh(
    host: &str,
    port: u16,
    expected: Option<String>,
    presented: Arc<StdMutex<Option<(String, String)>>>,
) -> StorageResult<client::Handle<HostHandler>> {
    tokio::time::timeout(
        Duration::from_secs(30),
        client::connect(
            ssh_config(),
            (host, port),
            HostHandler {
                expected,
                presented,
            },
        ),
    )
    .await
    .map_err(|_| StorageError::Offline("SSH connection timed out".into()))?
    .map_err(|error| match error {
        StorageError::HostKeyMismatch { .. } => error,
        _ => StorageError::Offline(error.to_string()),
    })
}

/// Fetch a host key for explicit user pinning; this never authenticates.
pub async fn probe_host_key(host: &str, port: u16) -> StorageResult<(String, String)> {
    let presented = Arc::new(StdMutex::new(None));
    let ssh = connect_ssh(host, port, None, Arc::clone(&presented)).await?;
    ssh.disconnect(
        russh::Disconnect::ByApplication,
        "host key probe complete",
        "",
    )
    .await
    .map_err(StorageError::from)?;
    presented
        .lock()
        .expect("host key lock poisoned")
        .take()
        .ok_or_else(|| StorageError::Transient("server did not present a host key".into()))
}

// SFTP can close independently of SSH (the SSH keepalive alone cannot detect it).
struct ChannelStream<S> {
    stream: S,
    broken: Arc<AtomicBool>,
}
impl<S: AsyncRead + Unpin> AsyncRead for ChannelStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.stream).poll_read(cx, buffer);
        if matches!(result, Poll::Ready(Err(_)))
            || matches!(result, Poll::Ready(Ok(()))) && before == buffer.filled().len()
        {
            self.broken.store(true, Ordering::Relaxed);
        }
        result
    }
}
impl<S: AsyncWrite + Unpin> AsyncWrite for ChannelStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, bytes);
        if matches!(result, Poll::Ready(Err(_))) {
            self.broken.store(true, Ordering::Relaxed);
        }
        result
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        if matches!(result, Poll::Ready(Err(_))) {
            self.broken.store(true, Ordering::Relaxed);
        }
        result
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.broken.store(true, Ordering::Relaxed);
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
struct Connection {
    ssh: client::Handle<HostHandler>,
    sftp: SftpSession,
    broken: Arc<AtomicBool>,
}

struct Lease(OwnedMutexGuard<Option<Connection>>);
impl Lease {
    fn session(&self) -> &SftpSession {
        &self.0.as_ref().expect("connected lease").sftp
    }
    async fn check_path(
        &mut self,
        root: &str,
        host: &str,
        key: &str,
        create_parents: bool,
    ) -> StorageResult<()> {
        let result = check_path(self.session(), root, host, key, create_parents).await;
        if matches!(
            &result,
            Err(StorageError::Transient(_) | StorageError::Offline(_))
        ) {
            *self.0 = None;
        }
        result
    }
    fn result<T>(&mut self, result: Result<T, SftpError>) -> StorageResult<T> {
        result.map_err(|e| {
            let error = map_sftp(e);
            if matches!(error, StorageError::Transient(_) | StorageError::Offline(_)) {
                *self.0 = None;
            }
            error
        })
    }
    fn io_error(&mut self, error: std::io::Error) -> StorageError {
        let mapped = error
            .get_ref()
            .and_then(|e| e.downcast_ref::<SftpError>())
            .map(|e| map_sftp(e.clone()))
            .unwrap_or_else(|| StorageError::Transient(error.to_string()));
        if matches!(
            mapped,
            StorageError::Transient(_) | StorageError::Offline(_)
        ) {
            *self.0 = None;
        }
        mapped
    }
}

enum PreparedAuth {
    Key(Arc<russh::keys::PrivateKey>),
    Agent,
    Password(String),
    None,
}

async fn prepare_auth(auth: SftpAuth) -> StorageResult<PreparedAuth> {
    match auth {
        SftpAuth::Key {
            private_key_pem,
            passphrase,
        } => {
            let key = tokio::task::spawn_blocking(move || {
                decode_secret_key(&private_key_pem, passphrase.as_deref()).map_err(auth_error)
            })
            .await
            .map_err(|error| StorageError::Transient(error.to_string()))??;
            Ok(PreparedAuth::Key(Arc::new(key)))
        }
        SftpAuth::Agent => Ok(PreparedAuth::Agent),
        SftpAuth::Password(password) => Ok(PreparedAuth::Password(password)),
        SftpAuth::None => Ok(PreparedAuth::None),
    }
}

pub struct SftpBackend {
    id: String,
    params: SftpParams,
    auth: PreparedAuth,
    pool: Vec<Arc<Mutex<Option<Connection>>>>,
    next: AtomicUsize,
}

impl SftpBackend {
    pub async fn connect(id: impl Into<String>, mut params: SftpParams) -> StorageResult<Self> {
        if !(1..=8).contains(&params.pool_size) {
            return Err(StorageError::Misconfigured(
                "SFTP pool_size must be in 1..=8".into(),
            ));
        }
        if params.root.is_empty()
            || params.root.contains('\\')
            || params.root.split('/').any(|p| p == "." || p == "..")
        {
            return Err(StorageError::Misconfigured("invalid SFTP root".into()));
        }
        let auth = prepare_auth(std::mem::replace(&mut params.auth, SftpAuth::None)).await?;
        let backend = Self {
            id: id.into(),
            auth,
            pool: (0..params.pool_size)
                .map(|_| Arc::new(Mutex::new(None)))
                .collect(),
            params,
            next: AtomicUsize::new(0),
        };
        for slot in &backend.pool {
            *slot.lock().await = Some(backend.new_connection().await?);
        }
        Ok(backend)
    }

    async fn new_connection(&self) -> StorageResult<Connection> {
        let mut ssh = connect_ssh(
            &self.params.host,
            self.params.port,
            Some(self.params.host_key_sha256.clone()),
            Arc::new(StdMutex::new(None)),
        )
        .await?;
        let user = &self.params.username;
        let authenticated = tokio::time::timeout(Duration::from_secs(30), async {
            let result = match &self.auth {
                PreparedAuth::None => ssh
                    .authenticate_none(user)
                    .await
                    .map_err(StorageError::from)?,
                PreparedAuth::Password(password) => ssh
                    .authenticate_password(user, password)
                    .await
                    .map_err(StorageError::from)?,
                PreparedAuth::Key(key) => {
                    let hash = ssh
                        .best_supported_rsa_hash()
                        .await
                        .map_err(StorageError::from)?
                        .flatten();
                    ssh.authenticate_publickey(
                        user,
                        PrivateKeyWithHashAlg::new(Arc::clone(key), hash),
                    )
                    .await
                    .map_err(StorageError::from)?
                }
                PreparedAuth::Agent => return authenticate_agent(&mut ssh, user).await,
            };
            Ok(result.success())
        })
        .await
        .map_err(|_| StorageError::Offline("SSH authentication timed out".into()))??;
        if !authenticated {
            return Err(StorageError::AuthFailed(
                "SSH authentication rejected".into(),
            ));
        }
        let broken = Arc::new(AtomicBool::new(false));
        let sftp = tokio::time::timeout(Duration::from_secs(30), async {
            let channel = ssh
                .channel_open_session()
                .await
                .map_err(StorageError::from)?;
            channel
                .request_subsystem(true, "sftp")
                .await
                .map_err(StorageError::from)?;
            SftpSession::new(ChannelStream {
                stream: channel.into_stream(),
                broken: Arc::clone(&broken),
            })
            .await
            .map_err(map_sftp)
        })
        .await
        .map_err(|_| StorageError::Offline("SFTP channel timed out".into()))??;
        sftp.set_timeout(30);
        Ok(Connection { ssh, sftp, broken })
    }

    async fn acquire(&self) -> StorageResult<Lease> {
        let start = self.next.fetch_add(1, Ordering::Relaxed) % self.pool.len();
        // Prefer an idle channel instead of queuing behind a long-running range stream.
        let mut guard = None;
        for offset in 0..self.pool.len() {
            if let Ok(available) =
                Arc::clone(&self.pool[(start + offset) % self.pool.len()]).try_lock_owned()
            {
                guard = Some(available);
                break;
            }
        }
        let mut guard = match guard {
            Some(guard) => guard,
            None => Arc::clone(&self.pool[start]).lock_owned().await,
        };
        if guard.as_ref().is_none_or(|connection| {
            connection.ssh.is_closed() || connection.broken.load(Ordering::Relaxed)
        }) {
            *guard = Some(self.new_connection().await?);
        }
        Ok(Lease(guard))
    }

    fn path(&self, key: &str) -> String {
        join_remote(&self.params.root, key)
    }
}

fn auth_error(error: impl std::fmt::Display) -> StorageError {
    StorageError::AuthFailed(error.to_string())
}

#[cfg(any(unix, windows))]
async fn authenticate_agent(
    ssh: &mut client::Handle<HostHandler>,
    user: &str,
) -> StorageResult<bool> {
    use russh::keys::agent::client::AgentClient;
    #[cfg(unix)]
    let agent = AgentClient::connect_env().await.map_err(auth_error)?;
    #[cfg(windows)]
    let agent = match AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
        Ok(agent) => return authenticate_with_agent(ssh, user, agent).await,
        Err(_) => AgentClient::connect_pageant().await.map_err(auth_error)?,
    };
    authenticate_with_agent(ssh, user, agent).await
}

#[cfg(any(unix, windows))]
async fn authenticate_with_agent<S>(
    ssh: &mut client::Handle<HostHandler>,
    user: &str,
    mut agent: russh::keys::agent::client::AgentClient<S>,
) -> StorageResult<bool>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin,
{
    let identities = agent.request_identities().await.map_err(auth_error)?;
    let hash = ssh
        .best_supported_rsa_hash()
        .await
        .map_err(StorageError::from)?
        .flatten();
    for identity in identities {
        if ssh
            .authenticate_publickey_with(user, identity.public_key().into_owned(), hash, &mut agent)
            .await
            .map_err(auth_error)?
            .success()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(any(unix, windows)))]
async fn authenticate_agent(
    _ssh: &mut client::Handle<HostHandler>,
    _user: &str,
) -> StorageResult<bool> {
    Err(StorageError::Misconfigured(
        "SSH agent unsupported on this platform".into(),
    ))
}

fn map_sftp(error: SftpError) -> StorageError {
    match &error {
        SftpError::Status(status) if status.status_code == StatusCode::NoSuchFile => {
            StorageError::NotFound
        }
        SftpError::Status(status) if status.status_code == StatusCode::PermissionDenied => {
            StorageError::AuthFailed(error.to_string())
        }
        SftpError::Timeout => StorageError::Offline(error.to_string()),
        _ => StorageError::Transient(error.to_string()),
    }
}

fn meta(key: String, attrs: FileAttributes) -> ObjectMeta {
    ObjectMeta {
        key,
        size: attrs.len(),
        last_modified: attrs
            .mtime
            .and_then(|time| chrono::DateTime::from_timestamp(i64::from(time), 0)),
        e_tag: None,
    }
}

fn join_remote(root: &str, key: &str) -> String {
    if key.is_empty() {
        root.to_owned()
    } else if root.ends_with('/') {
        format!("{root}{key}")
    } else {
        format!("{root}/{key}")
    }
}

/// Refuse symlinks in every component below the configured root, including the
/// leaf. SFTP v3 has no openat/O_NOFOLLOW equivalent: the remote directory must
/// not be concurrently modified by an untrusted writer between checks and I/O.
async fn check_path(
    session: &SftpSession,
    root: &str,
    host: &str,
    key: &str,
    create_parents: bool,
) -> StorageResult<()> {
    let root_attrs = match session.symlink_metadata(root).await {
        Ok(attrs) => attrs,
        Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
            // The root may be an unmounted disk. Only create parents below an
            // existing root; never silently recreate the configured mountpoint.
            return Err(StorageError::Misconfigured(format!(
                "sftp root {root} does not exist on {host}"
            )));
        }
        Err(error) => return Err(map_sftp(error)),
    };
    if !root_attrs.is_dir() {
        return Err(StorageError::Misconfigured(
            "SFTP root must be a directory, not a symlink".into(),
        ));
    }
    if key.is_empty() {
        return Ok(());
    }
    let mut path = root.to_owned();
    let mut components = key.split('/').peekable();
    while let Some(component) = components.next() {
        path = join_remote(&path, component);
        let last = components.peek().is_none();
        let attrs = match session.symlink_metadata(path.clone()).await {
            Ok(attrs) => attrs,
            Err(SftpError::Status(status)) if status.status_code == StatusCode::NoSuchFile => {
                if last {
                    return Ok(());
                }
                if !create_parents {
                    return Err(StorageError::NotFound);
                }
                let creation = session.create_dir(path.clone()).await;
                // Another pooled upload may have created this parent meanwhile.
                match session.symlink_metadata(path.clone()).await {
                    Ok(attrs) => attrs,
                    Err(error) => return Err(map_sftp(creation.err().unwrap_or(error))),
                }
            }
            Err(error) => return Err(map_sftp(error)),
        };
        if attrs.is_symlink() {
            return Err(StorageError::Misconfigured(
                "SFTP object paths must not contain symlinks".into(),
            ));
        }
        if !last && !attrs.is_dir() {
            return Err(StorageError::Misconfigured(
                "SFTP object parent is not a directory".into(),
            ));
        }
    }
    Ok(())
}

async fn replace(
    session: &SftpSession,
    temporary: &str,
    destination: &str,
) -> Result<(), SftpError> {
    match session.posix_rename(temporary, destination).await {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(SftpError::Status(status)) if status.status_code == StatusCode::OpUnsupported => {}
        Err(error) => return Err(error),
    }
    match session.rename(temporary, destination).await {
        Ok(()) => Ok(()),
        Err(error) => {
            // SFTP v3 has no portable "destination exists" status; inspect it only
            // after a failed rename, and never unlink on auth/transport failures.
            if !matches!(&error, SftpError::Status(status) if status.status_code == StatusCode::Failure)
            {
                return Err(error);
            }
            match session.symlink_metadata(destination).await {
                Ok(attrs) if attrs.is_regular() => {
                    // SFTP v3 cannot atomically overwrite on these servers:
                    // readers may briefly see NotFound between unlink and rename.
                    session.remove_file(destination).await?;
                    session.rename(temporary, destination).await
                }
                _ => Err(error),
            }
        }
    }
}

#[async_trait]
impl StorageBackend for SftpBackend {
    fn id(&self) -> &str {
        &self.id
    }
    fn kind(&self) -> BackendKind {
        BackendKind::Sftp
    }
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::default()
    }
    async fn health_check(&self) -> StorageResult<HealthReport> {
        let start = Instant::now();
        let mut lease = self.acquire().await?;
        lease
            .check_path(&self.params.root, &self.params.host, "", false)
            .await?;
        Ok(HealthReport {
            latency_ms: start.elapsed().as_millis() as u64,
            detail: "SFTP root reachable".into(),
            capabilities: self.capabilities(),
        })
    }
    async fn head(&self, key: &str) -> StorageResult<Option<ObjectMeta>> {
        validate_key(key)?;
        let mut lease = self.acquire().await?;
        match lease
            .check_path(&self.params.root, &self.params.host, key, false)
            .await
        {
            Ok(()) => {}
            Err(StorageError::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        }
        let result = lease.session().metadata(self.path(key)).await;
        match lease.result(result) {
            Ok(attrs) if attrs.is_regular() => Ok(Some(meta(key.to_owned(), attrs))),
            Ok(_) | Err(StorageError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }
    async fn put_stream(
        &self,
        key: &str,
        mut body: BoxAsyncRead,
        expected_len: u64,
    ) -> StorageResult<PutResult> {
        validate_key(key)?;
        let destination = self.path(key);
        let parent_key = key.rsplit_once('/').map_or("", |(parent, _)| parent);
        let parent = self.path(parent_key);
        let temporary = join_remote(&parent, &format!(".tmp-{}", uuid::Uuid::new_v4()));
        let mut lease = self.acquire().await?;
        let mut parent_checked = false;
        let result = async {
            lease
                .check_path(&self.params.root, &self.params.host, key, true)
                .await?;
            parent_checked = true;
            let mut file = lease
                .session()
                .open_with_flags(
                    temporary.clone(),
                    OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                )
                .await
                .map_err(map_sftp)?;
            let copied = tokio::io::copy(&mut body.as_mut().take(expected_len), &mut file)
                .await
                .map_err(|e| lease.io_error(e))?;
            let mut extra = [0];
            if copied != expected_len
                || body
                    .read(&mut extra)
                    .await
                    .map_err(|e| StorageError::Transient(e.to_string()))?
                    != 0
            {
                return Err(StorageError::CorruptData(
                    "upload body length does not match expected_len".into(),
                ));
            }
            file.flush().await.map_err(|e| lease.io_error(e))?;
            file.sync_all().await.map_err(map_sftp)?;
            file.close().await.map_err(|e| lease.io_error(e))?;
            replace(lease.session(), &temporary, &destination)
                .await
                .map_err(map_sftp)?;
            Ok(PutResult {
                stored_size: copied,
                e_tag: None,
            })
        }
        .await;
        if result.is_err() && parent_checked {
            // A dropped channel may require a new connection to remove the staging file.
            if lease.0.is_none() {
                *lease.0 = self.new_connection().await.ok();
            }
            if let Some(connection) = lease.0.as_ref()
                && check_path(
                    &connection.sftp,
                    &self.params.root,
                    &self.params.host,
                    parent_key,
                    false,
                )
                .await
                .is_ok()
            {
                let _ = connection.sftp.remove_file(temporary).await;
            }
            if matches!(
                result,
                Err(StorageError::Transient(_) | StorageError::Offline(_))
            ) {
                *lease.0 = None;
            }
        }
        result
    }
    async fn get_range(&self, key: &str, range: Range<u64>) -> StorageResult<BoxByteStream> {
        validate_key(key)?;
        if range.start > range.end {
            return Err(StorageError::Misconfigured("reversed byte range".into()));
        }
        let mut lease = self.acquire().await?;
        lease
            .check_path(&self.params.root, &self.params.host, key, false)
            .await?;
        let result = lease.session().open(self.path(key)).await;
        let mut file = lease.result(result)?;
        file.seek(std::io::SeekFrom::Start(range.start))
            .await
            .map_err(|e| lease.io_error(e))?;
        Ok(Box::pin(futures::stream::try_unfold(
            (lease, file, range.end - range.start),
            |(mut lease, mut file, remaining)| async move {
                if remaining == 0 {
                    return Ok(None);
                }
                let mut buffer = vec![0; remaining.min(64 * 1024) as usize];
                let read = file
                    .read(&mut buffer)
                    .await
                    .map_err(|e| lease.io_error(e))?;
                if read == 0 {
                    return Err(StorageError::CorruptData(
                        "remote object shorter than byte range".into(),
                    ));
                }
                buffer.truncate(read);
                Ok(Some((
                    Bytes::from(buffer),
                    (lease, file, remaining - read as u64),
                )))
            },
        )))
    }
    async fn delete(&self, key: &str) -> StorageResult<()> {
        validate_key(key)?;
        let mut lease = self.acquire().await?;
        match lease
            .check_path(&self.params.root, &self.params.host, key, false)
            .await
        {
            Ok(()) => {}
            Err(StorageError::NotFound) => return Ok(()),
            Err(error) => return Err(error),
        }
        let result = lease.session().remove_file(self.path(key)).await;
        match lease.result(result) {
            Ok(()) | Err(StorageError::NotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }
    async fn list(&self, prefix: &str) -> StorageResult<BoxMetaStream> {
        validate_prefix(prefix)?;
        let parent = prefix.rsplit_once('/').map_or("", |(parent, _)| parent);
        let lease = self.acquire().await?;
        let root = self.params.root.clone();
        let host = self.params.host.clone();
        let prefix = prefix.to_owned();
        // Walk directories lazily; retain only pending directories and one directory listing.
        Ok(Box::pin(futures::stream::try_unfold(
            (
                lease,
                vec![parent.to_owned()],
                Vec::new(),
                root,
                host,
                prefix,
            ),
            |(mut lease, mut pending, mut ready, root, host, prefix)| async move {
                loop {
                    if let Some(value) = ready.pop() {
                        return Ok(Some((value, (lease, pending, ready, root, host, prefix))));
                    }
                    let Some(directory) = pending.pop() else {
                        return Ok(None);
                    };
                    match lease.check_path(&root, &host, &directory, false).await {
                        Ok(()) => {}
                        Err(StorageError::NotFound) => continue,
                        Err(error) => return Err(error),
                    }
                    let path = join_remote(&root, &directory);
                    let result = lease.session().read_dir(path).await;
                    let entries = match lease.result(result) {
                        Ok(entries) => entries,
                        Err(StorageError::NotFound) => continue,
                        Err(error) => return Err(error),
                    };
                    for entry in entries {
                        let name = String::from_utf8(entry.file_name().as_bytes().to_vec())
                            .map_err(|_| {
                                StorageError::CorruptData("non-UTF8 SFTP object key".into())
                            })?;
                        validate_key(&name)?;
                        let key = if directory.is_empty() {
                            name
                        } else {
                            format!("{directory}/{name}")
                        };
                        let attrs = entry.metadata();
                        if attrs.is_dir() {
                            if key.starts_with(&prefix) || prefix.starts_with(&format!("{key}/")) {
                                pending.push(key);
                            }
                        } else if attrs.is_regular() && key.starts_with(&prefix) {
                            ready.push(meta(key, attrs));
                        }
                    }
                }
            },
        )))
    }
}

#[cfg(test)]
#[path = "sftp_test_server.rs"]
mod tests;
