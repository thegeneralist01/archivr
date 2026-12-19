use anyhow::Result;
use rusqlite::Connection;
use std::path::{Path, PathBuf};

/// Consumes a staged file through unified ingestion and returns its immutable canonical path.
pub fn archive_staged_file(conn: &Connection, file: &Path, store_path: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(
        crate::ingest::ingest_file(conn, store_path, file, None)?.raw_relpath,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_file_is_consumed_and_canonical_extension_is_reused() {
        let temp = tempfile::tempdir().unwrap();
        let paths = crate::archive::initialize_archive(
            &temp.path().join("archive"),
            &temp.path().join("store"),
            "test",
            false,
        )
        .unwrap();
        let conn = crate::database::open_or_initialize(&paths.archive_path).unwrap();
        let a = paths.spool_path.join("a.jpg");
        let b = paths.spool_path.join("b.jpeg");
        std::fs::write(&a, b"image").unwrap();
        std::fs::write(&b, b"image").unwrap();
        let first = archive_staged_file(&conn, &a, &paths.store_path).unwrap();
        let second = archive_staged_file(&conn, &b, &paths.store_path).unwrap();
        assert_eq!(first, second);
        assert!(paths.store_path.join(first).is_file());
        assert!(!a.exists());
        assert!(!b.exists());
    }
}
