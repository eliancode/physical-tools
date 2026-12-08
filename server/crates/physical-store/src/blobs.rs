//! The local-disk [`BlobStore`].
//!
//! Layout: `<root>/ab/cdef...` where `abcdef...` is the 64-character lowercase hex SHA-256 of the content (the first
//! two characters name the directory). Writes go to a temp file in `<root>/.tmp/`, are synced, then renamed into
//! place, so a reader never sees a partial blob. Equal content is stored once.
//!
//! The name and media type passed to `put` are hints, not identity, so they are **not** stored: `put` returns them
//! in the `BlobRef` and whoever holds the reference (the event that mentions the blob) keeps them. `get` only needs
//! the hash.

use crate::{BlobStore, Result, StoreError};
use async_trait::async_trait;
use bytes::Bytes;
use physical_types::BlobRef;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

const TMP_DIR: &str = ".tmp";

fn io_err(what: &str, path: &Path, e: std::io::Error) -> StoreError {
    StoreError::Other(format!("{what} {}: {e}", path.display()))
}

fn join_err(e: tokio::task::JoinError) -> StoreError {
    StoreError::Other(format!("blob task failed: {e}"))
}

/// Blobs as files under one directory.
#[derive(Clone, Debug)]
pub struct LocalBlobStore {
    root: PathBuf,
}

impl LocalBlobStore {
    /// Open (creating if needed) a blob directory. Blocking.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        let tmp = root.join(TMP_DIR);
        std::fs::create_dir_all(&tmp).map_err(|e| io_err("create", &tmp, e))?;
        Ok(Self { root })
    }

    /// The path a blob with this hash lives at, or `None` if `sha256` is not 64 lowercase hex characters (which
    /// also keeps path tricks out).
    fn path_for(&self, sha256: &str) -> Option<PathBuf> {
        let valid = sha256.len() == 64
            && sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        valid.then(|| self.root.join(&sha256[..2]).join(&sha256[2..]))
    }

    fn require_path(&self, sha256: &str) -> Result<PathBuf> {
        self.path_for(sha256)
            .ok_or_else(|| StoreError::NotFound(format!("blob {sha256} (not a sha256 hex digest)")))
    }
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

#[async_trait]
impl BlobStore for LocalBlobStore {
    async fn put(
        &self,
        data: Bytes,
        name: Option<String>,
        media_type: Option<String>,
    ) -> Result<BlobRef> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let sha256 = sha256_hex(&data);
            let path = store.require_path(&sha256)?;
            // Already stored intact: dedupe. A file that differs from the content (damage) is rewritten.
            let present = std::fs::read(&path).is_ok_and(|existing| existing == data.as_ref());
            if !present {
                store.write_atomic(&path, &data)?;
            }
            Ok(BlobRef {
                sha256,
                size: data.len() as u64,
                name,
                media_type,
            })
        })
        .await
        .map_err(join_err)?
    }

    async fn get(&self, sha256: &str) -> Result<Bytes> {
        let path = self.require_path(sha256)?;
        let want = sha256.to_string();
        tokio::task::spawn_blocking(move || {
            let data = match std::fs::read(&path) {
                Ok(d) => d,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(StoreError::NotFound(format!("blob {want}")));
                }
                Err(e) => return Err(io_err("read", &path, e)),
            };
            let got = sha256_hex(&data);
            if got != want {
                return Err(StoreError::Other(format!(
                    "blob {want} is corrupted on disk (content hashes to {got})"
                )));
            }
            Ok(Bytes::from(data))
        })
        .await
        .map_err(join_err)?
    }

    async fn exists(&self, sha256: &str) -> Result<bool> {
        let Some(path) = self.path_for(sha256) else {
            return Ok(false);
        };
        tokio::task::spawn_blocking(move || match std::fs::metadata(&path) {
            Ok(m) => Ok(m.is_file()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(io_err("stat", &path, e)),
        })
        .await
        .map_err(join_err)?
    }

    /// The file's path. The hash is not re-verified here (use `get` for that); the file is only checked to exist.
    async fn local_path(&self, sha256: &str) -> Result<PathBuf> {
        let path = self.require_path(sha256)?;
        let want = sha256.to_string();
        tokio::task::spawn_blocking(move || match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => Ok(path),
            Ok(_) => Err(StoreError::Other(format!("blob {want} is not a file"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(StoreError::NotFound(format!("blob {want}")))
            }
            Err(e) => Err(io_err("stat", &path, e)),
        })
        .await
        .map_err(join_err)?
    }
}

impl LocalBlobStore {
    /// Write `data` to `dest` through a synced temp file and a rename.
    fn write_atomic(&self, dest: &Path, data: &[u8]) -> Result<()> {
        let tmp_dir = self.root.join(TMP_DIR);
        // Recreate on demand in case someone cleaned the directory while the server ran.
        std::fs::create_dir_all(&tmp_dir).map_err(|e| io_err("create", &tmp_dir, e))?;
        let shard = dest.parent().unwrap_or(&self.root);
        std::fs::create_dir_all(shard).map_err(|e| io_err("create", shard, e))?;

        let mut tmp = tempfile::NamedTempFile::new_in(&tmp_dir)
            .map_err(|e| io_err("create temp file in", &tmp_dir, e))?;
        tmp.write_all(data)
            .and_then(|()| tmp.as_file().sync_all())
            .map_err(|e| io_err("write", tmp.path(), e))?;
        tmp.persist(dest)
            .map_err(|e| io_err("rename into", dest, e.error))?;
        // Make the rename durable. Best effort: not every filesystem allows syncing a directory.
        if let Ok(dir) = std::fs::File::open(shard) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, LocalBlobStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalBlobStore::open(dir.path().join("blobs")).unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn round_trip_fills_the_blob_ref() {
        let (_d, store) = store();
        let r = store
            .put(
                Bytes::from_static(b"G28\nG1 X10\n"),
                Some("part.gcode".into()),
                Some("text/x.gcode".into()),
            )
            .await
            .unwrap();
        assert_eq!(r.sha256, sha256_hex(b"G28\nG1 X10\n"));
        assert_eq!(r.size, 11);
        assert_eq!(r.name.as_deref(), Some("part.gcode"));
        assert_eq!(r.media_type.as_deref(), Some("text/x.gcode"));
        assert!(store.exists(&r.sha256).await.unwrap());
        assert_eq!(
            store.get(&r.sha256).await.unwrap(),
            Bytes::from_static(b"G28\nG1 X10\n")
        );
    }

    #[tokio::test]
    async fn empty_blob_round_trips() {
        let (_d, store) = store();
        let r = store.put(Bytes::new(), None, None).await.unwrap();
        assert_eq!(r.size, 0);
        assert!(store.get(&r.sha256).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn identical_content_is_stored_once() {
        let (_d, store) = store();
        let a = store
            .put(Bytes::from_static(b"same"), Some("a.txt".into()), None)
            .await
            .unwrap();
        let b = store
            .put(Bytes::from_static(b"same"), Some("b.txt".into()), None)
            .await
            .unwrap();
        assert_eq!(a.sha256, b.sha256);
        assert_ne!(a.name, b.name);

        let path = store.local_path(&a.sha256).await.unwrap();
        let shard = path.parent().unwrap();
        assert_eq!(std::fs::read_dir(shard).unwrap().count(), 1);
        // Nothing left behind in the temp dir.
        assert_eq!(
            std::fs::read_dir(store.root.join(TMP_DIR)).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn layout_is_sharded_by_the_first_two_hex_chars() {
        let (_d, store) = store();
        let r = store
            .put(Bytes::from_static(b"layout"), None, None)
            .await
            .unwrap();
        let path = store.local_path(&r.sha256).await.unwrap();
        assert_eq!(path, store.root.join(&r.sha256[..2]).join(&r.sha256[2..]));
        assert_eq!(std::fs::read(&path).unwrap(), b"layout");
    }

    #[tokio::test]
    async fn corrupted_blob_is_detected_on_get() {
        let (_d, store) = store();
        let r = store
            .put(Bytes::from_static(b"precious"), None, None)
            .await
            .unwrap();
        let path = store.local_path(&r.sha256).await.unwrap();
        std::fs::write(&path, b"tampered!").unwrap();
        let err = store.get(&r.sha256).await.unwrap_err();
        assert!(
            matches!(err, StoreError::Other(ref m) if m.contains("corrupted")),
            "{err}"
        );

        // Putting the real content again repairs it.
        store
            .put(Bytes::from_static(b"precious"), None, None)
            .await
            .unwrap();
        assert_eq!(
            store.get(&r.sha256).await.unwrap(),
            Bytes::from_static(b"precious")
        );
    }

    #[tokio::test]
    async fn missing_and_malformed_hashes() {
        let (_d, store) = store();
        let missing = "0".repeat(64);
        assert!(!store.exists(&missing).await.unwrap());
        assert!(matches!(
            store.get(&missing).await,
            Err(StoreError::NotFound(_))
        ));
        assert!(matches!(
            store.local_path(&missing).await,
            Err(StoreError::NotFound(_))
        ));
        for bad in [
            "",
            "abc",
            "../../etc/passwd",
            &"A".repeat(64),
            &"g".repeat(64),
        ] {
            assert!(!store.exists(bad).await.unwrap(), "{bad}");
            assert!(matches!(store.get(bad).await, Err(StoreError::NotFound(_))));
            assert!(matches!(
                store.local_path(bad).await,
                Err(StoreError::NotFound(_))
            ));
        }
    }

    #[tokio::test]
    async fn concurrent_puts_of_the_same_content_are_safe() {
        let (_d, store) = store();
        let data = Bytes::from(vec![7u8; 256 * 1024]);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            let data = data.clone();
            handles.push(tokio::spawn(async move {
                store.put(data, None, None).await.unwrap()
            }));
        }
        let mut sha = None;
        for h in handles {
            let r = h.await.unwrap();
            assert_eq!(*sha.get_or_insert(r.sha256.clone()), r.sha256);
        }
        assert_eq!(store.get(&sha.unwrap()).await.unwrap(), data);
    }

    #[tokio::test]
    async fn reopening_finds_existing_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("blobs");
        let r = LocalBlobStore::open(&root)
            .unwrap()
            .put(Bytes::from_static(b"persist"), None, None)
            .await
            .unwrap();
        let again = LocalBlobStore::open(&root).unwrap();
        assert_eq!(
            again.get(&r.sha256).await.unwrap(),
            Bytes::from_static(b"persist")
        );
    }
}
