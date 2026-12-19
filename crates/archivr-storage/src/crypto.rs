//! ARCHENC1 authenticated, independently readable chunks (design section 4).

use crate::{
    StorageError, StorageResult,
    backend::{BoxAsyncRead, BoxByteStream},
};
use aws_lc_rs::{
    aead, digest, hkdf, hmac,
    rand::{SecureRandom, SystemRandom},
};
use bytes::Bytes;
use futures::StreamExt;
use std::{
    io,
    num::NonZeroUsize,
    ops::{Range, RangeInclusive},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio_util::io::StreamReader;
use zeroize::Zeroize;

pub const HEADER_LEN: usize = 64;
pub const DEFAULT_CHUNK_SIZE: u32 = 65_536;
const TAG_LEN: u64 = 16;

/// Secret material is never formatted and is erased on drop.
pub struct MasterKey([u8; 32]);
impl Drop for MasterKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}
impl MasterKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
    pub fn generate() -> StorageResult<Self> {
        let mut bytes = [0; 32];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| StorageError::KeyUnavailable("system randomness unavailable".into()))?;
        Ok(Self(bytes))
    }
    pub fn recovery_key(&self) -> String {
        let mut payload = [0; 33];
        payload[0] = 1;
        payload[1..].copy_from_slice(&self.0);
        let encoded = bech32::encode::<bech32::Bech32m>(
            bech32::Hrp::parse("archivrkey").expect("fixed HRP"),
            &payload,
        )
        .expect("fixed size recovery key");
        payload.zeroize();
        encoded
    }
    pub fn from_recovery_key(text: &str) -> StorageResult<Self> {
        let decoded = bech32::primitives::decode::CheckedHrpstring::new::<bech32::Bech32m>(text)
            .map_err(|_| unavailable())?;
        if decoded.hrp() != bech32::Hrp::parse("archivrkey").expect("fixed HRP") {
            return Err(unavailable());
        }
        let mut payload: Vec<u8> = decoded.byte_iter().collect();
        let result = if payload.len() == 33 && payload[0] == 1 {
            let mut bytes = [0; 32];
            bytes.copy_from_slice(&payload[1..]);
            Ok(Self(bytes))
        } else {
            Err(unavailable())
        };
        payload.zeroize();
        result
    }
    pub fn from_hex(text: &str) -> StorageResult<Self> {
        let mut bytes = [0; 32];
        hex::decode_to_slice(text, &mut bytes).map_err(|_| unavailable())?;
        Ok(Self(bytes))
    }
    pub fn derive(&self) -> StorageResult<KeyHierarchy> {
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, b"archivr-storage-v1").extract(&self.0);
        Ok(KeyHierarchy {
            key_id: expand(&prk, b"archivr-v1-key-id")?,
            object_key_mac: ObjectKeyMac(hmac::Key::new(
                hmac::HMAC_SHA256,
                &expand::<32>(&prk, b"archivr-v1-object-key-hmac")?,
            )),
            enc_base: expand(&prk, b"archivr-v1-enc-base")?,
        })
    }
    pub fn key_id(&self) -> StorageResult<String> {
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, b"archivr-storage-v1").extract(&self.0);
        Ok(hex::encode(expand::<8>(&prk, b"archivr-v1-key-id")?))
    }
}
fn unavailable() -> StorageError {
    StorageError::KeyUnavailable("invalid master key encoding or recovery checksum".into())
}
struct KeyLen(usize);
impl hkdf::KeyType for KeyLen {
    fn len(&self) -> usize {
        self.0
    }
}
fn expand<const N: usize>(prk: &hkdf::Prk, info: &[u8]) -> StorageResult<[u8; N]> {
    let mut out = [0; N];
    prk.expand(&[info], KeyLen(N))
        .map_err(|_| unavailable())?
        .fill(&mut out)
        .map_err(|_| unavailable())?;
    Ok(out)
}
pub struct ObjectKeyMac(hmac::Key);
pub struct KeyHierarchy {
    pub key_id: [u8; 8],
    pub object_key_mac: ObjectKeyMac,
    enc_base: [u8; 32],
}
impl Drop for KeyHierarchy {
    fn drop(&mut self) {
        self.enc_base.zeroize();
    }
}
impl KeyHierarchy {
    pub fn key_id_hex(&self) -> String {
        hex::encode(self.key_id)
    }
    fn object_key(&self, header: &Header) -> StorageResult<aead::LessSafeKey> {
        header.validate()?;
        if header.key_id != self.key_id {
            return Err(StorageError::KeyMismatch);
        }
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &header.salt).extract(&self.enc_base);
        let mut key = [0; 32];
        prk.expand(
            &[b"archivr-v1-obj-key", &[header.object_type as u8]],
            KeyLen(32),
        )
        .map_err(|_| unavailable())?
        .fill(&mut key)
        .map_err(|_| unavailable())?;
        let unbound = aead::UnboundKey::new(&aead::AES_256_GCM, &key).map_err(|_| unavailable());
        key.zeroize();
        Ok(aead::LessSafeKey::new(unbound?))
    }
}

pub fn blob_object_key(
    prefix: &str,
    sha3_hex: &str,
    mac: Option<&ObjectKeyMac>,
) -> StorageResult<String> {
    let mut raw = [0; 32];
    hex::decode_to_slice(sha3_hex, &mut raw)
        .map_err(|_| StorageError::Misconfigured("blob hash must contain 64 hex digits".into()))?;
    let hash = match mac {
        Some(mac) => hex::encode(hmac::sign(&mac.0, &raw)),
        None => hex::encode(raw),
    };
    Ok(with_prefix(
        prefix,
        &format!("blobs/{}/{}/{}", &hash[..2], &hash[2..4], hash),
    ))
}
fn with_prefix(prefix: &str, suffix: &str) -> String {
    if prefix.is_empty() {
        suffix.into()
    } else {
        format!("{prefix}/{suffix}")
    }
}
/// Timestamp plus eight random UUID hex digits, as used by snapshot objects and latest.json.
pub fn new_snapshot_id(created_at: chrono::DateTime<chrono::Utc>) -> String {
    let uuid = uuid::Uuid::new_v4();
    let mut buffer = [0; 32];
    let encoded = uuid.simple().encode_lower(&mut buffer);
    format!("{}-{}", created_at.format("%Y%m%dT%H%M%SZ"), &encoded[..8])
}
pub struct SnapshotKeys {
    pub db: String,
    pub meta: String,
    pub latest: String,
}
pub fn snapshot_object_keys(
    prefix: &str,
    snapshot_id: &str,
    encrypted: bool,
) -> StorageResult<SnapshotKeys> {
    if snapshot_id.is_empty()
        || snapshot_id.contains(['/', '\\'])
        || snapshot_id == "."
        || snapshot_id == ".."
    {
        return Err(StorageError::Misconfigured("invalid snapshot id".into()));
    }
    let suffix = if encrypted { ".enc" } else { "" };
    Ok(SnapshotKeys {
        db: with_prefix(prefix, &format!("snapshots/{snapshot_id}.db{suffix}")),
        meta: with_prefix(
            prefix,
            &format!("snapshots/{snapshot_id}.meta.json{suffix}"),
        ),
        latest: with_prefix(prefix, "snapshots/latest.json"),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ObjectType {
    Blob = 1,
    SnapshotDb = 2,
    SnapshotMeta = 3,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub chunk_size: u32,
    pub key_id: [u8; 8],
    pub salt: [u8; 16],
    pub plaintext_len: u64,
    pub object_type: ObjectType,
}
fn corrupt() -> StorageError {
    StorageError::CorruptData("invalid or unauthenticated ARCHENC1 data".into())
}
fn validate_chunk_size(size: u32) -> StorageResult<()> {
    if (4096..=1_048_576).contains(&size) {
        Ok(())
    } else {
        Err(corrupt())
    }
}
impl Header {
    pub fn new(
        keys: &KeyHierarchy,
        plaintext_len: u64,
        chunk_size: u32,
        object_type: ObjectType,
    ) -> StorageResult<Self> {
        validate_chunk_size(chunk_size)?;
        let mut salt = [0; 16];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| unavailable())?;
        let header = Self {
            chunk_size,
            key_id: keys.key_id,
            salt,
            plaintext_len,
            object_type,
        };
        header.validate()?;
        Ok(header)
    }
    fn validate(&self) -> StorageResult<()> {
        ciphertext_len(self.plaintext_len, self.chunk_size).map(|_| ())
    }
    pub fn to_bytes(&self) -> [u8; 64] {
        let mut out = [0; 64];
        out[..8].copy_from_slice(b"ARCHENC1");
        out[8..12].copy_from_slice(&self.chunk_size.to_be_bytes());
        out[12..20].copy_from_slice(&self.key_id);
        out[20..36].copy_from_slice(&self.salt);
        out[36..44].copy_from_slice(&self.plaintext_len.to_be_bytes());
        out[44] = self.object_type as u8;
        out
    }
    pub fn parse(bytes: &[u8]) -> StorageResult<Self> {
        if bytes.len() != 64 || &bytes[..8] != b"ARCHENC1" || bytes[45..].iter().any(|&b| b != 0) {
            return Err(corrupt());
        }
        let header = Self {
            chunk_size: u32::from_be_bytes(bytes[8..12].try_into().expect("fixed slice")),
            key_id: bytes[12..20].try_into().expect("fixed slice"),
            salt: bytes[20..36].try_into().expect("fixed slice"),
            plaintext_len: u64::from_be_bytes(bytes[36..44].try_into().expect("fixed slice")),
            object_type: match bytes[44] {
                1 => ObjectType::Blob,
                2 => ObjectType::SnapshotDb,
                3 => ObjectType::SnapshotMeta,
                _ => return Err(corrupt()),
            },
        };
        header.validate()?;
        Ok(header)
    }
    pub fn num_chunks(&self) -> u64 {
        if self.plaintext_len == 0 {
            1
        } else {
            (self.plaintext_len - 1) / self.chunk_size as u64 + 1
        }
    }
    fn chunk_len(&self, index: u64) -> usize {
        self.plaintext_len
            .saturating_sub(index * self.chunk_size as u64)
            .min(self.chunk_size as u64) as usize
    }
}
pub fn ciphertext_len(plaintext_len: u64, chunk_size: u32) -> StorageResult<u64> {
    validate_chunk_size(chunk_size)?;
    let count = if plaintext_len == 0 {
        1
    } else {
        (plaintext_len - 1) / chunk_size as u64 + 1
    };
    count
        .checked_mul(TAG_LEN)
        .and_then(|n| n.checked_add(plaintext_len))
        .and_then(|n| n.checked_add(64))
        .ok_or_else(corrupt)
}
pub fn ciphertext_range(header: &Header, range: RangeInclusive<u64>) -> StorageResult<Range<u64>> {
    header.validate()?;
    let (start, end) = (*range.start(), *range.end());
    if start > end || end >= header.plaintext_len {
        return Err(StorageError::Misconfigured(
            "plaintext range is out of bounds".into(),
        ));
    }
    let stride = header.chunk_size as u64 + TAG_LEN;
    let first = start / header.chunk_size as u64;
    let last = end / header.chunk_size as u64;
    Ok(64 + first * stride..64 + last * stride + header.chunk_len(last) as u64 + TAG_LEN)
}
fn nonce_aad(header: &Header, index: u64) -> (aead::Nonce, [u8; 73]) {
    let final_chunk = u8::from(index == header.num_chunks() - 1);
    let mut nonce = [0; 12];
    nonce[..8].copy_from_slice(&index.to_be_bytes());
    nonce[8] = final_chunk;
    let mut aad = [0; 73];
    aad[..64].copy_from_slice(&header.to_bytes());
    aad[64..72].copy_from_slice(&index.to_be_bytes());
    aad[72] = final_chunk;
    (aead::Nonce::assume_unique_for_key(nonce), aad)
}

/// Bounded-memory encryption reader. Wrap in `HashingReader` to record stored SHA-256.
pub struct EncryptReader {
    inner: BoxAsyncRead,
}
impl EncryptReader {
    pub fn new(
        mut inner: BoxAsyncRead,
        keys: &KeyHierarchy,
        header: Header,
    ) -> StorageResult<Self> {
        let key = keys.object_key(&header)?;
        let stream = async_stream::try_stream! {
            yield Bytes::copy_from_slice(&header.to_bytes());
            for index in 0..header.num_chunks() {
                let mut chunk = vec![0; header.chunk_len(index)]; inner.read_exact(&mut chunk).await?;
                if index == header.num_chunks() - 1 {
                    let mut extra = [0]; if inner.read(&mut extra).await? != 0 { Err(io::Error::new(io::ErrorKind::InvalidData, "plaintext exceeds declared length"))?; }
                }
                let (nonce, aad) = nonce_aad(&header, index);
                key.seal_in_place_append_tag(nonce, aead::Aad::from(aad), &mut chunk).map_err(|_| io::Error::other("ARCHENC1 encryption failed"))?;
                yield Bytes::from(chunk);
            }
        };
        let stream: Pin<Box<dyn futures::Stream<Item = io::Result<Bytes>> + Send>> =
            Box::pin(stream);
        Ok(Self {
            inner: Box::pin(StreamReader::new(stream)),
        })
    }
}
impl AsyncRead for EncryptReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.inner.as_mut().poll_read(cx, buf)
    }
}
#[derive(Clone, Default)]
pub struct StoredSha256(Arc<Mutex<Option<[u8; 32]>>>);
impl StoredSha256 {
    pub fn get(&self) -> Option<[u8; 32]> {
        *self.0.lock().expect("digest mutex poisoned")
    }
}
pub struct HashingReader<R> {
    inner: R,
    context: Option<digest::Context>,
    result: StoredSha256,
}
impl<R> HashingReader<R> {
    pub fn new(inner: R) -> (Self, StoredSha256) {
        let result = StoredSha256::default();
        (
            Self {
                inner,
                context: Some(digest::Context::new(&digest::SHA256)),
                result: result.clone(),
            },
            result,
        )
    }
}
impl<R: AsyncRead + Unpin> AsyncRead for HashingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let capacity = buf.remaining();
        match Pin::new(&mut self.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if let Some(context) = self.context.as_mut() {
                    context.update(&buf.filled()[before..]);
                }
                if capacity > 0
                    && before == buf.filled().len()
                    && let Some(context) = self.context.take()
                {
                    *self.result.0.lock().expect("digest mutex poisoned") =
                        Some(context.finish().as_ref().try_into().expect("SHA256 length"));
                }
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

/// Input contains exactly `ciphertext_range(header, range)`, not the header itself.
/// Empty objects use `0..0` and still authenticate their one empty chunk.
pub fn decrypt_range_stream(
    input: BoxByteStream,
    keys: &KeyHierarchy,
    header: Header,
    range: Range<u64>,
) -> StorageResult<BoxByteStream> {
    header.validate()?;
    if range.start > range.end
        || range.end > header.plaintext_len
        || (range.is_empty() && header.plaintext_len != 0)
    {
        return Err(StorageError::Misconfigured(
            "plaintext range is out of bounds".into(),
        ));
    }
    let key = keys.object_key(&header)?;
    let stream = async_stream::try_stream! {
        let mut reader = StreamReader::new(input.map(|r| r.map_err(io::Error::other)));
        let first = range.start / header.chunk_size as u64;
        let last = if range.end == 0 { 0 } else { (range.end - 1) / header.chunk_size as u64 };
        for index in first..=last {
            let mut chunk = vec![0; header.chunk_len(index) + TAG_LEN as usize];
            reader.read_exact(&mut chunk).await.map_err(decryption_read_error)?;
            let (nonce, aad) = nonce_aad(&header, index);
            let plaintext = key.open_in_place(nonce, aead::Aad::from(aad), &mut chunk).map_err(|_| corrupt())?;
            let offset = index * header.chunk_size as u64;
            let start = range.start.saturating_sub(offset) as usize;
            let end = (range.end - offset).min(plaintext.len() as u64) as usize;
            let plaintext_len = plaintext.len();
            chunk.truncate(plaintext_len);
            if end > start { yield Bytes::from(chunk).slice(start..end); }
        }
        let mut extra = [0]; if reader.read(&mut extra).await.map_err(decryption_read_error)? != 0 { Err(corrupt())?; }
    };
    Ok(Box::pin(stream))
}
fn decryption_read_error(error: io::Error) -> StorageError {
    match error
        .into_inner()
        .and_then(|inner| inner.downcast::<StorageError>().ok())
    {
        Some(error) => *error,
        None => corrupt(),
    }
}
pub async fn encrypt_bytes(
    plaintext: &[u8],
    keys: &KeyHierarchy,
    object_type: ObjectType,
    chunk_size: u32,
) -> StorageResult<Vec<u8>> {
    let header = Header::new(keys, plaintext.len() as u64, chunk_size, object_type)?;
    let key = keys.object_key(&header)?;
    let capacity = usize::try_from(ciphertext_len(header.plaintext_len, chunk_size)?)
        .map_err(|_| corrupt())?;
    let mut out = Vec::with_capacity(capacity);
    out.extend_from_slice(&header.to_bytes());
    for index in 0..header.num_chunks() {
        let start = index as usize * chunk_size as usize;
        let end = start + header.chunk_len(index);
        let offset = out.len();
        out.extend_from_slice(&plaintext[start..end]);
        let (nonce, aad) = nonce_aad(&header, index);
        let tag = key
            .seal_in_place_separate_tag(nonce, aead::Aad::from(aad), &mut out[offset..])
            .map_err(|_| corrupt())?;
        out.extend_from_slice(tag.as_ref());
    }
    Ok(out)
}
pub async fn decrypt_bytes(ciphertext: &[u8], keys: &KeyHierarchy) -> StorageResult<Vec<u8>> {
    let header = Header::parse(ciphertext.get(..64).ok_or_else(corrupt)?)?;
    if ciphertext.len() as u64 != ciphertext_len(header.plaintext_len, header.chunk_size)? {
        return Err(corrupt());
    }
    let key = keys.object_key(&header)?;
    let mut out = Vec::with_capacity(plaintext_capacity(&header)?);
    let mut offset = HEADER_LEN;
    for index in 0..header.num_chunks() {
        let stored_len = header.chunk_len(index) + TAG_LEN as usize;
        let start = out.len();
        out.extend_from_slice(&ciphertext[offset..offset + stored_len]);
        let (nonce, aad) = nonce_aad(&header, index);
        let len = key
            .open_in_place(nonce, aead::Aad::from(aad), &mut out[start..])
            .map_err(|_| corrupt())?
            .len();
        out.truncate(start + len);
        offset += stored_len;
    }
    Ok(out)
}
fn plaintext_capacity(header: &Header) -> StorageResult<usize> {
    usize::try_from(header.plaintext_len).map_err(|_| corrupt())
}

pub struct HeaderCache {
    inner: Mutex<lru::LruCache<(String, String), Header>>,
}
impl Default for HeaderCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(lru::LruCache::new(
                NonZeroUsize::new(4096).expect("nonzero capacity"),
            )),
        }
    }
}
impl HeaderCache {
    pub fn get(&self, backend_id: &str, object_key: &str) -> Option<Header> {
        self.inner
            .lock()
            .expect("header cache mutex poisoned")
            .get(&(backend_id.into(), object_key.into()))
            .cloned()
    }
    pub fn insert(&self, backend_id: &str, object_key: &str, header: Header) {
        self.inner
            .lock()
            .expect("header cache mutex poisoned")
            .put((backend_id.into(), object_key.into()), header);
    }
    pub fn remove(&self, backend_id: &str, object_key: &str) {
        self.inner
            .lock()
            .expect("header cache mutex poisoned")
            .pop(&(backend_id.into(), object_key.into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn keys() -> KeyHierarchy {
        MasterKey::from_bytes([7; 32]).derive().unwrap()
    }
    #[test]
    fn recovery_and_names() {
        let master = MasterKey::from_bytes([7; 32]);
        let encoded = master.recovery_key();
        assert_eq!(
            MasterKey::from_recovery_key(&encoded)
                .unwrap()
                .key_id()
                .unwrap(),
            master.key_id().unwrap()
        );
        let mut typo = encoded.into_bytes();
        let i = typo.len() - 1;
        typo[i] = if typo[i] == b'q' { b'p' } else { b'q' };
        assert!(MasterKey::from_recovery_key(std::str::from_utf8(&typo).unwrap()).is_err());
        let hash = "ab".repeat(32);
        let keys = keys();
        let plain = blob_object_key("a", &hash, None).unwrap();
        let encrypted = blob_object_key("a", &hash, Some(&keys.object_key_mac)).unwrap();
        assert_ne!(plain, encrypted);
        assert_eq!(
            encrypted,
            blob_object_key("a", &hash, Some(&keys.object_key_mac)).unwrap()
        );
    }
    #[test]
    fn snapshot_names_and_invalid_headers() {
        let created_at = chrono::DateTime::parse_from_rfc3339("2026-12-19T13:14:15Z")
            .unwrap()
            .to_utc();
        let id = new_snapshot_id(created_at);
        assert!(id.starts_with("20261219T131415Z-"));
        assert_eq!(id.len(), 25);
        let names = snapshot_object_keys("archive", &id, true).unwrap();
        assert_eq!(names.db, format!("archive/snapshots/{id}.db.enc"));
        assert_eq!(names.meta, format!("archive/snapshots/{id}.meta.json.enc"));
        assert_eq!(names.latest, "archive/snapshots/latest.json");
        for size in [0, 4095, 1_048_577] {
            assert!(ciphertext_len(0, size).is_err());
        }
        assert!(ciphertext_len(u64::MAX, 4096).is_err());
        let header = Header::new(&keys(), 100, 4096, ObjectType::Blob).unwrap();
        assert!(ciphertext_range(&header, 100..=100).is_err());
        assert_eq!(Header::parse(&header.to_bytes()).unwrap(), header);
    }
    #[tokio::test]
    async fn chunk_lengths_and_ranges() {
        let keys = keys();
        for size in [0, 4096, 4097, 4096 * 8 + 173, 65536, 65537] {
            let plain: Vec<_> = (0..size).map(|i| (i * 37 % 251) as u8).collect();
            let cipher = encrypt_bytes(&plain, &keys, ObjectType::Blob, 4096)
                .await
                .unwrap();
            assert_eq!(
                cipher.len() as u64,
                ciphertext_len(size as u64, 4096).unwrap()
            );
            if size == 0 {
                assert_eq!(cipher.len(), 80);
            }
            assert_eq!(decrypt_bytes(&cipher, &keys).await.unwrap(), plain);
            let header = Header::parse(&cipher[..64]).unwrap();
            let encryptor = EncryptReader::new(
                Box::pin(io::Cursor::new(plain.clone())),
                &keys,
                header.clone(),
            )
            .unwrap();
            let (mut encryptor, stored_hash) = HashingReader::new(encryptor);
            let mut streamed = Vec::new();
            encryptor.read_to_end(&mut streamed).await.unwrap();
            assert_eq!(streamed, cipher);
            assert_eq!(
                stored_hash.get().unwrap().as_slice(),
                digest::digest(&digest::SHA256, &cipher).as_ref()
            );
            let mut decrypted = decrypt_range_stream(
                Box::pin(futures::stream::iter([Ok(Bytes::copy_from_slice(
                    &cipher[64..],
                ))])),
                &keys,
                header,
                0..size as u64,
            )
            .unwrap();
            let mut full = Vec::new();
            while let Some(bytes) = decrypted.next().await {
                full.extend_from_slice(&bytes.unwrap());
            }
            assert_eq!(full, plain);
            if size == 0 {
                continue;
            }
            let header = Header::parse(&cipher[..64]).unwrap();
            let mut seed = 19u64;
            for _ in 0..128 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let a = seed % size as u64;
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let b = seed % size as u64;
                let start = a.min(b);
                let end = a.max(b);
                let ct = ciphertext_range(&header, start..=end).unwrap();
                // Deliberately split AEAD records across incoming stream frames.
                let frames: Vec<_> = cipher[ct.start as usize..ct.end as usize]
                    .chunks(113)
                    .map(|b| Ok(Bytes::copy_from_slice(b)))
                    .collect();
                let mut stream = decrypt_range_stream(
                    Box::pin(futures::stream::iter(frames)),
                    &keys,
                    header.clone(),
                    start..end + 1,
                )
                .unwrap();
                let mut result = Vec::new();
                while let Some(b) = stream.next().await {
                    result.extend_from_slice(&b.unwrap());
                }
                assert_eq!(result, plain[start as usize..=end as usize]);
            }
        }
    }
    #[tokio::test]
    async fn streaming_errors_stop_and_keep_backend_classification() {
        let keys = keys();
        let plain = vec![3; 9000];
        let cipher = encrypt_bytes(&plain, &keys, ObjectType::Blob, 4096)
            .await
            .unwrap();
        let header = Header::parse(&cipher[..64]).unwrap();
        let mut damaged = cipher[64..].to_vec();
        damaged[0] ^= 1;
        let mut stream = decrypt_range_stream(
            Box::pin(futures::stream::iter([Ok(Bytes::from(damaged))])),
            &keys,
            header.clone(),
            0..9000,
        )
        .unwrap();
        assert!(matches!(
            stream.next().await.unwrap(),
            Err(StorageError::CorruptData(_))
        ));
        assert!(stream.next().await.is_none());
        let mut stream = decrypt_range_stream(
            Box::pin(futures::stream::iter([Err(StorageError::Offline(
                "unplugged".into(),
            ))])),
            &keys,
            header,
            0..9000,
        )
        .unwrap();
        assert!(matches!(
            stream.next().await.unwrap(),
            Err(StorageError::Offline(_))
        ));
        for actual_len in [8999, 9001] {
            let header = Header::new(&keys, 9000, 4096, ObjectType::Blob).unwrap();
            let mut reader = EncryptReader::new(
                Box::pin(io::Cursor::new(vec![3; actual_len])),
                &keys,
                header,
            )
            .unwrap();
            assert!(reader.read_to_end(&mut Vec::new()).await.is_err());
        }
    }

    #[test]
    fn header_cache_evicts_least_recently_used_object() {
        let keys = keys();
        let header = Header::new(&keys, 0, 4096, ObjectType::Blob).unwrap();
        let cache = HeaderCache::default();
        for index in 0..4096 {
            cache.insert("a", &index.to_string(), header.clone());
        }
        assert!(cache.get("a", "0").is_some());
        cache.insert("b", "0", header);
        assert!(cache.get("a", "1").is_none());
        assert!(cache.get("a", "0").is_some());
        assert!(cache.get("b", "0").is_some());
        cache.remove("a", "0");
        assert!(cache.get("a", "0").is_none());
    }
    #[tokio::test]
    async fn corruption_wrong_key_and_hashing() {
        let keys = keys();
        let cipher = encrypt_bytes(&vec![4; 5000], &keys, ObjectType::Blob, 4096)
            .await
            .unwrap();
        for offset in [0, 8, 20, 36, 44, 45, 64, cipher.len() - 1] {
            let mut damaged = cipher.clone();
            damaged[offset] ^= 1;
            assert!(
                matches!(
                    decrypt_bytes(&damaged, &keys).await,
                    Err(StorageError::CorruptData(_))
                ),
                "offset {offset}"
            );
        }
        assert!(matches!(
            decrypt_bytes(&cipher, &MasterKey::from_bytes([8; 32]).derive().unwrap()).await,
            Err(StorageError::KeyMismatch)
        ));
        let (mut reader, hash) = HashingReader::new(io::Cursor::new(cipher.clone()));
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(
            hash.get().unwrap().as_slice(),
            digest::digest(&digest::SHA256, &cipher).as_ref()
        );
    }
}
