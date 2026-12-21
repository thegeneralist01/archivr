use anyhow::Result;
use sha3::{Digest, Sha3_256};
use std::{io::Read, path::Path};

/// Computes the SHA3-256 hex digest of `data` directly on raw bytes.
pub fn hash_bytes(data: &[u8]) -> String {
    let mut hasher = Sha3_256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Streams raw bytes through SHA3-256 with bounded memory.
pub fn hash_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut buffer = [0u8; 64 * 1024];
    let mut hasher = Sha3_256::new();
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Hash of `String::from_utf8_lossy(bytes)` — the algorithm used before
/// [`hash_file`] started hashing raw bytes. Only needed to recognize old
/// content-addressed blob digests during store transfer.
pub fn hash_bytes_legacy_lossy(data: &[u8]) -> String {
    hash_bytes(String::from_utf8_lossy(data).as_bytes())
}

/// Streaming equivalent of [`hash_bytes_legacy_lossy`] with bounded memory.
pub fn hash_file_legacy_lossy(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut buffer = [0u8; 64 * 1024];
    let mut hasher = Sha3_256::new();
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        pending.extend_from_slice(&buffer[..read]);
        let mut input = pending.as_slice();
        loop {
            match std::str::from_utf8(input) {
                Ok(valid) => {
                    hasher.update(valid.as_bytes());
                    pending.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    hasher.update(&input[..valid]);
                    match error.error_len() {
                        Some(invalid_len) => {
                            hasher.update("\u{FFFD}".as_bytes());
                            input = &input[valid + invalid_len..];
                        }
                        None => {
                            pending = input[valid..].to_vec();
                            break;
                        }
                    }
                }
            }
        }
    }
    if !pending.is_empty() {
        hasher.update("\u{FFFD}".as_bytes());
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Hashes an arbitrary string (used for legacy callers; prefer `hash_bytes`).
pub fn hash(s: String) -> String {
    hash_bytes(s.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_bytes_and_hash_file_agree_on_same_data() {
        let data: Vec<u8> = (0..3 * 1024 * 1024 + 17).map(|i| (i % 251) as u8).collect();
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), &data).unwrap();
        assert_eq!(hash_bytes(&data), hash_file(tmp.path()).unwrap());
    }

    #[test]
    fn hash_bytes_is_stable() {
        let h = hash_bytes(b"archivr");
        assert_eq!(h.len(), 64);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn hash_bytes_differs_from_hash_of_lossy_utf8_for_binary_data() {
        let binary = b"\xff\xfe\xfd";
        let direct = hash_bytes(binary);
        let lossy = String::from_utf8_lossy(binary).to_string();
        let via_old_path = {
            use sha3::{Digest, Sha3_256};
            let mut h = Sha3_256::new();
            h.update(lossy.as_bytes());
            hex::encode(h.finalize())
        };
        assert_ne!(direct, via_old_path);
    }

    #[test]
    fn legacy_lossy_hash_matches_full_buffer_for_binary_and_chunk_boundaries() {
        let mut data = vec![0u8; 64 * 1024 - 2];
        data.extend_from_slice(b"ok\xff\xfe\xe2\x82");
        data.extend_from_slice(&vec![0x80u8; 64 * 1024 + 7]);
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), &data).unwrap();
        assert_eq!(
            hash_file_legacy_lossy(tmp.path()).unwrap(),
            hash_bytes_legacy_lossy(&data)
        );
        assert_ne!(
            hash_file_legacy_lossy(tmp.path()).unwrap(),
            hash_file(tmp.path()).unwrap()
        );
    }
}
