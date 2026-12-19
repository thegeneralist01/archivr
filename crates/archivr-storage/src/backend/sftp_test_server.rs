//! In-process SSH/SFTP server backed by an isolated temporary directory.

use std::collections::HashMap;
use std::fs::{File as LocalFile, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::PathBuf;

use futures::TryStreamExt;
use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File, Handle, Name, Packet, SftpHandle, SftpString, Status, Version,
};
use tempfile::TempDir;

use super::*;

struct TestServer {
    root: TempDir,
    port: u16,
    fingerprint: String,
    remote_root: Option<String>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestServer {
    async fn start(windows: bool, accepted_key: Option<PublicKey>) -> Self {
        Self::start_with_root(windows, accepted_key, None).await
    }
    async fn start_with_root(
        windows: bool,
        accepted_key: Option<PublicKey>,
        remote_root: Option<String>,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let key =
            PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519).unwrap();
        let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = Arc::new(russh::server::Config {
            keys: vec![key],
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let mut server = Server {
            root: root.path().to_owned(),
            remote_root: remote_root.clone(),
            windows,
            accepted_key,
        };
        let task = tokio::spawn(async move {
            server.run_on_socket(config, &listener).await.unwrap();
        });
        Self {
            root,
            port,
            fingerprint,
            remote_root,
            task,
        }
    }
    fn params(&self, auth: SftpAuth) -> SftpParams {
        SftpParams {
            host: "127.0.0.1".into(),
            port: self.port,
            username: "archivr".into(),
            root: self
                .remote_root
                .clone()
                .unwrap_or_else(|| self.root.path().to_str().unwrap().into()),
            host_key_sha256: self.fingerprint.clone(),
            auth,
            pool_size: 2,
        }
    }
}

#[derive(Clone)]
struct Server {
    root: PathBuf,
    remote_root: Option<String>,
    windows: bool,
    accepted_key: Option<PublicKey>,
}
impl russh::server::Server for Server {
    type Handler = Ssh;
    fn new_client(&mut self, _: Option<SocketAddr>) -> Ssh {
        Ssh {
            config: self.clone(),
            channels: HashMap::new(),
        }
    }
}
struct Ssh {
    config: Server,
    channels: HashMap<ChannelId, Channel<Msg>>,
}
impl russh::server::Handler for Ssh {
    type Error = anyhow::Error;
    async fn auth_none(&mut self, _: &str) -> Result<Auth, Self::Error> {
        Ok(if self.config.accepted_key.is_none() {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }
    async fn auth_publickey(
        &mut self,
        _: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(
            if self.config.accepted_key.as_ref() == Some(key.public_key) {
                Auth::Accept
            } else {
                Auth::reject()
            },
        )
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }
    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp" {
            let channel = self.channels.remove(&id).unwrap();
            session.channel_success(id)?;
            let handler = Sftp {
                root: self.config.root.clone(),
                remote_root: self.config.remote_root.clone(),
                windows: self.config.windows,
                files: HashMap::new(),
                directories: HashMap::new(),
                next_handle: 0,
            };
            tokio::spawn(async move {
                russh_sftp::server::run(channel.into_stream(), handler).await;
            });
        } else {
            session.channel_failure(id)?;
        }
        Ok(())
    }
}

struct Sftp {
    root: PathBuf,
    remote_root: Option<String>,
    windows: bool,
    files: HashMap<SftpHandle, LocalFile>,
    directories: HashMap<SftpHandle, Option<Vec<File>>>,
    next_handle: u64,
}
fn status(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}
fn io(error: std::io::Error) -> StatusCode {
    match error.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}
fn attributes(metadata: std::fs::Metadata) -> FileAttributes {
    let mut attrs = FileAttributes {
        size: Some(metadata.len()),
        ..Default::default()
    };
    if metadata.is_dir() {
        attrs.set_dir(true);
    } else if metadata.is_file() {
        attrs.set_regular(true);
    } else if metadata.is_symlink() {
        attrs.set_symlink(true);
    }
    attrs
}
impl Sftp {
    fn path(&self, path: SftpString) -> Result<PathBuf, StatusCode> {
        if let Some(root) = &self.remote_root {
            let relative = path
                .strip_prefix(root)
                .ok_or(StatusCode::PermissionDenied)?;
            if relative.split('/').any(|part| part == ".." || part == ".") {
                return Err(StatusCode::PermissionDenied);
            }
            return Ok(self.root.join(relative));
        }
        let path = PathBuf::from(
            String::from_utf8(path.as_bytes().to_vec()).map_err(|_| StatusCode::Failure)?,
        );
        // Allow metadata on ancestors for mkdir -p, but nothing outside the root can be written.
        if !path.starts_with(&self.root) && !self.root.starts_with(&path) {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(path)
    }
    fn handle(&mut self) -> SftpHandle {
        self.next_handle += 1;
        self.next_handle.to_string().into()
    }
}
impl russh_sftp::server::Handler for Sftp {
    type Error = StatusCode;
    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }
    async fn init(&mut self, _: u32, _: HashMap<String, String>) -> Result<Version, StatusCode> {
        let mut version = Version::new();
        if !self.windows {
            version
                .extensions
                .insert("posix-rename@openssh.com".into(), "1".into());
        }
        Ok(version)
    }
    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        flags: OpenFlags,
        _: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        let path = self.path(filename)?;
        if !path.starts_with(&self.root) {
            return Err(StatusCode::PermissionDenied);
        }
        let file = OpenOptions::from(flags).open(path).map_err(io)?;
        let handle = self.handle();
        self.files.insert(handle.clone(), file);
        Ok(Handle { id, handle })
    }
    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, StatusCode> {
        self.files.remove(&handle);
        self.directories.remove(&handle);
        Ok(status(id))
    }
    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, StatusCode> {
        let file = self.files.get_mut(&handle).ok_or(StatusCode::Failure)?;
        file.seek(SeekFrom::Start(offset)).map_err(io)?;
        let mut data = vec![0; len as usize];
        let read = file.read(&mut data).map_err(io)?;
        if read == 0 {
            return Err(StatusCode::Eof);
        }
        data.truncate(read);
        Ok(Data { id, data })
    }
    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        let file = self.files.get_mut(&handle).ok_or(StatusCode::Failure)?;
        file.seek(SeekFrom::Start(offset)).map_err(io)?;
        file.write_all(&data).map_err(io)?;
        Ok(status(id))
    }
    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, StatusCode> {
        Ok(Attrs {
            id,
            attrs: attributes(std::fs::metadata(self.path(path)?).map_err(io)?),
        })
    }
    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, StatusCode> {
        Ok(Attrs {
            id,
            attrs: attributes(std::fs::symlink_metadata(self.path(path)?).map_err(io)?),
        })
    }
    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, StatusCode> {
        Ok(Attrs {
            id,
            attrs: attributes(
                self.files
                    .get(&handle)
                    .ok_or(StatusCode::Failure)?
                    .metadata()
                    .map_err(io)?,
            ),
        })
    }
    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _: FileAttributes,
    ) -> Result<Status, StatusCode> {
        let path = self.path(path)?;
        if !path.starts_with(&self.root) {
            return Err(StatusCode::Failure);
        }
        std::fs::create_dir(path).map_err(io)?;
        Ok(status(id))
    }
    async fn remove(&mut self, id: u32, path: SftpString) -> Result<Status, StatusCode> {
        std::fs::remove_file(self.path(path)?).map_err(io)?;
        Ok(status(id))
    }
    async fn rename(
        &mut self,
        id: u32,
        old: SftpString,
        new: SftpString,
    ) -> Result<Status, StatusCode> {
        let (old, new) = (self.path(old)?, self.path(new)?);
        if self.windows && new.exists() {
            return Err(StatusCode::Failure);
        }
        std::fs::rename(old, new).map_err(io)?;
        Ok(status(id))
    }
    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, StatusCode> {
        let files = std::fs::read_dir(self.path(path)?)
            .map_err(io)?
            .map(|entry| {
                let entry = entry.map_err(io)?;
                Ok(File::new(
                    entry.file_name().to_str().ok_or(StatusCode::Failure)?,
                    attributes(std::fs::symlink_metadata(entry.path()).map_err(io)?),
                ))
            })
            .collect::<Result<Vec<_>, StatusCode>>()?;
        let handle = self.handle();
        self.directories.insert(handle.clone(), Some(files));
        Ok(Handle { id, handle })
    }
    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, StatusCode> {
        let files = self
            .directories
            .get_mut(&handle)
            .ok_or(StatusCode::Failure)?
            .take()
            .ok_or(StatusCode::Eof)?;
        Ok(Name { id, files })
    }
    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, StatusCode> {
        if self.windows || request != "posix-rename@openssh.com" {
            return Err(StatusCode::OpUnsupported);
        }
        fn string(input: &mut &[u8]) -> Result<SftpString, StatusCode> {
            if input.len() < 4 {
                return Err(StatusCode::BadMessage);
            }
            let length = u32::from_be_bytes(input[..4].try_into().unwrap()) as usize;
            *input = &input[4..];
            if input.len() < length {
                return Err(StatusCode::BadMessage);
            }
            let output =
                String::from_utf8(input[..length].to_vec()).map_err(|_| StatusCode::BadMessage)?;
            *input = &input[length..];
            Ok(output)
        }
        let mut input = data.as_slice();
        let old = self.path(string(&mut input)?)?;
        let new = self.path(string(&mut input)?)?;
        std::fs::rename(old, new).map_err(io)?;
        Ok(status(id).into())
    }
}

async fn read_bytes(backend: &SftpBackend, key: &str, range: Range<u64>) -> Vec<u8> {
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
async fn pinned_host_key_probe_and_mismatch() {
    let server = TestServer::start(false, None).await;
    assert_eq!(
        probe_host_key("127.0.0.1", server.port).await.unwrap(),
        (server.fingerprint.clone(), "ssh-ed25519".into())
    );
    let mut params = server.params(SftpAuth::None);
    params.host_key_sha256 = "SHA256:incorrect".into();
    assert!(
        matches!(SftpBackend::connect("bad", params).await, Err(StorageError::HostKeyMismatch { expected, actual }) if expected == "SHA256:incorrect" && actual == server.fingerprint)
    );
    SftpBackend::connect("good", server.params(SftpAuth::None))
        .await
        .unwrap()
        .health_check()
        .await
        .unwrap();
}

#[test]
fn encrypted_key_decoding_does_not_block_async_work() {
    let key = PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519).unwrap();
    let pem = key
        .encrypt(&mut russh::keys::key::safe_rng(), "passphrase")
        .unwrap()
        .to_openssh(Default::default())
        .unwrap()
        .to_string();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    // Occupy the only blocking worker so decoding cannot complete before the
    // sibling async future runs. No timing assumptions or sleeps are needed.
    let blocker = runtime.spawn_blocking(move || {
        started_tx.send(()).unwrap();
        let _ = release_rx.recv();
    });
    runtime.block_on(async move {
        started_rx.await.unwrap();
        let released = AtomicBool::new(false);
        futures::join!(
            async {
                let auth = prepare_auth(SftpAuth::Key {
                    private_key_pem: pem,
                    passphrase: Some("passphrase".into()),
                })
                .await
                .unwrap();
                assert!(
                    released.load(Ordering::Relaxed),
                    "key decoding blocked the runtime thread"
                );
                let PreparedAuth::Key(decoded) = auth else {
                    panic!("expected decoded key")
                };
                assert_eq!(decoded.public_key(), key.public_key());
            },
            async {
                released.store(true, Ordering::Relaxed);
                release_tx.send(()).unwrap();
            }
        );
        blocker.await.unwrap();
    });
}

#[tokio::test]
async fn encrypted_ed25519_private_key_authentication() {
    let key = PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519).unwrap();
    let server = TestServer::start(false, Some(key.public_key().clone())).await;
    let encrypted = key
        .encrypt(&mut russh::keys::key::safe_rng(), "passphrase")
        .unwrap()
        .to_openssh(Default::default())
        .unwrap()
        .to_string();
    let backend = SftpBackend::connect(
        "key",
        server.params(SftpAuth::Key {
            private_key_pem: encrypted.clone(),
            passphrase: Some("passphrase".into()),
        }),
    )
    .await
    .unwrap();
    backend.health_check().await.unwrap();
    // Pool reconnects reuse the decoded private key after the encrypted PEM and
    // passphrase have been consumed by connect's blocking decoder.
    for slot in &backend.pool {
        let guard = slot.lock().await;
        let connection = guard.as_ref().unwrap();
        connection.sftp.close().await.unwrap();
        assert!(
            connection
                .sftp
                .metadata(server.root.path().to_str().unwrap())
                .await
                .is_err()
        );
    }
    backend.health_check().await.unwrap();
    assert!(matches!(
        SftpBackend::connect(
            "bad-key",
            server.params(SftpAuth::Key {
                private_key_pem: encrypted,
                passphrase: Some("wrong".into())
            })
        )
        .await,
        Err(StorageError::AuthFailed(_))
    ));
    assert!(matches!(
        SftpBackend::connect("none", server.params(SftpAuth::None)).await,
        Err(StorageError::AuthFailed(_))
    ));
}

async fn exercise_lifecycle(windows: bool) {
    let server = TestServer::start(windows, None).await;
    let backend = SftpBackend::connect("test", server.params(SftpAuth::None))
        .await
        .unwrap();
    let data: Vec<u8> = (0..131_079).map(|i| (i % 251) as u8).collect();
    let key = "archive/blobs/value";
    backend
        .put_stream(
            key,
            Box::pin(std::io::Cursor::new(data.clone())),
            data.len() as u64,
        )
        .await
        .unwrap();
    for range in [0..1, 65535..65537, 131078..131079, 0..131079, 7..7] {
        assert_eq!(
            read_bytes(&backend, key, range.clone()).await,
            data[range.start as usize..range.end as usize]
        );
    }
    assert_eq!(
        backend.head(key).await.unwrap().unwrap().size,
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
    assert_eq!(listed[0].key, key);
    assert!(
        backend
            .list("missing/")
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .is_empty()
    );
    let rewritten = vec![b'x'; data.len()];
    backend
        .put_stream(
            key,
            Box::pin(std::io::Cursor::new(rewritten.clone())),
            rewritten.len() as u64,
        )
        .await
        .unwrap();
    assert_eq!(
        read_bytes(&backend, key, 0..rewritten.len() as u64).await,
        rewritten,
        "an equal-length replacement must publish the new content"
    );
    backend
        .put_stream(key, Box::pin(std::io::Cursor::new(b"replacement")), 11)
        .await
        .unwrap();
    assert_eq!(read_bytes(&backend, key, 0..11).await, b"replacement");
    for expected in [2, 20] {
        assert!(matches!(
            backend
                .put_stream(key, Box::pin(std::io::Cursor::new(b"bad")), expected)
                .await,
            Err(StorageError::CorruptData(_))
        ));
        assert_eq!(read_bytes(&backend, key, 0..11).await, b"replacement");
    }
    assert_eq!(
        std::fs::read_dir(server.root.path().join("archive/blobs"))
            .unwrap()
            .count(),
        1,
        "failed uploads leave no temporary files"
    );
    backend.delete(key).await.unwrap();
    backend.delete(key).await.unwrap();
    assert!(backend.head(key).await.unwrap().is_none());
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
    // SFTP channels can close while SSH itself remains alive. The pool must
    // detect that and reconnect, not keep handing out the dead SFTP session.
    for slot in &backend.pool {
        let guard = slot.lock().await;
        let connection = guard.as_ref().unwrap();
        connection.sftp.close().await.unwrap();
        assert!(
            connection
                .sftp
                .metadata(server.root.path().to_str().unwrap())
                .await
                .is_err()
        );
    }
    backend.health_check().await.unwrap();
}

#[tokio::test]
async fn missing_root_is_reported_without_recreating_it() {
    let server = TestServer::start(false, None).await;
    let root = server.root.path().join("remote-disk");
    let mut params = server.params(SftpAuth::None);
    params.root = root.to_str().unwrap().to_owned();
    let expected = format!("sftp root {} does not exist on 127.0.0.1", root.display());
    let backend = SftpBackend::connect("disk", params).await.unwrap();
    for detached in [false, true] {
        assert!(matches!(
            backend.health_check().await,
            Err(StorageError::Misconfigured(message)) if message == expected
        ));
        assert!(matches!(
            backend.put_stream(
                "nested/blob",
                Box::pin(std::io::Cursor::new(b"new")),
                3,
            ).await,
            Err(StorageError::Misconfigured(message)) if message == expected
        ));
        assert!(
            !root.exists(),
            "a missing storage root must never be recreated"
        );
        if !detached {
            // Provisioning the root is explicit, but ordinary object parent
            // directories below it are still created automatically.
            std::fs::create_dir(&root).unwrap();
            backend
                .put_stream("nested/blob", Box::pin(std::io::Cursor::new(b"old")), 3)
                .await
                .unwrap();
            backend.health_check().await.unwrap();
            std::fs::rename(&root, server.root.path().join("detached-disk")).unwrap();
        }
    }
    assert_eq!(
        std::fs::read(server.root.path().join("detached-disk/nested/blob")).unwrap(),
        b"old"
    );
}

#[tokio::test]
async fn filesystem_roots_preserve_root_when_joining_and_listing() {
    for root in ["/", "D:/"] {
        let server = TestServer::start_with_root(false, None, Some(root.into())).await;
        let backend = SftpBackend::connect("root", server.params(SftpAuth::None))
            .await
            .unwrap();
        for key in ["top", "nested/item"] {
            backend
                .put_stream(key, Box::pin(std::io::Cursor::new(b"root")), 4)
                .await
                .unwrap();
            assert_eq!(backend.head(key).await.unwrap().unwrap().size, 4);
            assert_eq!(read_bytes(&backend, key, 0..4).await, b"root");
        }
        let mut keys = backend
            .list("")
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .into_iter()
            .map(|value| value.key)
            .collect::<Vec<_>>();
        keys.sort();
        assert_eq!(keys, ["nested/item", "top"]);
        backend.delete("top").await.unwrap();
        assert!(backend.head("top").await.unwrap().is_none());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_cannot_redirect_reads_writes_lists_or_deletes_outside_root() {
    use std::os::unix::fs::symlink;
    let server = TestServer::start(false, None).await;
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("existing"), b"secret").unwrap();
    symlink(outside.path(), server.root.path().join("escape")).unwrap();
    symlink(
        outside.path().join("existing"),
        server.root.path().join("leaf"),
    )
    .unwrap();
    let backend = SftpBackend::connect("contained", server.params(SftpAuth::None))
        .await
        .unwrap();
    for key in ["escape/existing", "leaf"] {
        assert!(matches!(
            backend.head(key).await,
            Err(StorageError::Misconfigured(_))
        ));
        assert!(matches!(
            backend.get_range(key, 0..6).await,
            Err(StorageError::Misconfigured(_))
        ));
        assert!(matches!(
            backend
                .put_stream(key, Box::pin(std::io::Cursor::new(b"overwrite")), 9)
                .await,
            Err(StorageError::Misconfigured(_))
        ));
        assert!(matches!(
            backend.delete(key).await,
            Err(StorageError::Misconfigured(_))
        ));
    }
    assert!(matches!(
        backend
            .put_stream("escape/new/item", Box::pin(std::io::Cursor::new(b"new")), 3)
            .await,
        Err(StorageError::Misconfigured(_))
    ));
    assert!(matches!(
        backend
            .list("escape/")
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await,
        Err(StorageError::Misconfigured(_))
    ));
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
    assert_eq!(
        std::fs::read(outside.path().join("existing")).unwrap(),
        b"secret"
    );
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn none_auth_put_ranges_head_list_delete_and_reconnect() {
    exercise_lifecycle(false).await;
}

#[tokio::test]
async fn windows_rename_fallback_replaces_existing_object() {
    exercise_lifecycle(true).await;
}
