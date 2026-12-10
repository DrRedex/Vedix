//! Local filesystem BLAKE3 Content-Addressed Store (CAS) with strict immutability.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use harness_core::Blake3Hash;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use crate::error::{StoreError, StoreResult};

/// Metadata record persisted in `cas_blobs` for an immutable content-addressed file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasBlobRecord {
    pub blake3_hash: Blake3Hash,
    pub size_bytes: u64,
    pub rel_path: String,
    pub mime_type: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Output of writing bytes or a file into [`CasStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCasObject {
    pub blake3_hash: Blake3Hash,
    pub size_bytes: u64,
    pub rel_path: String,
    pub abs_path: PathBuf,
}

/// Async, thread-safe BLAKE3 Content-Addressed Store.
///
/// Blobs are sharded under `<root>/<h[0..2]>/<h[2..4]>/<64-char-blake3-hex>`, written via
/// staging temp files under `<root>/.tmp/`, marked read-only (`0o444` on Unix), and linked
/// into place without ever overwriting existing blobs.
#[derive(Debug, Clone)]
pub struct CasStore {
    root_dir: PathBuf,
    tmp_dir: PathBuf,
}

impl CasStore {
    /// Initializes the CAS directory hierarchy (`root_dir` and `root_dir/.tmp`).
    pub async fn init(root_dir: impl Into<PathBuf>) -> StoreResult<Self> {
        let root_dir = root_dir.into();
        let tmp_dir = root_dir.join(".tmp");
        tokio::fs::create_dir_all(&tmp_dir).await?;
        Ok(Self { root_dir, tmp_dir })
    }

    /// Root filesystem directory of the CAS.
    #[must_use]
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Canonical 2-level sharded relative path (`ab/cd/<64-hex>`) for `hash`.
    #[must_use]
    pub fn blob_rel_path(hash: &Blake3Hash) -> String {
        format!("{}/{}/{}", hash.shard_l1(), hash.shard_l2(), hash.as_str())
    }

    /// Full filesystem path for `hash` inside this CAS.
    #[must_use]
    pub fn blob_abs_path(&self, hash: &Blake3Hash) -> PathBuf {
        self.root_dir
            .join(hash.shard_l1())
            .join(hash.shard_l2())
            .join(hash.as_str())
    }

    /// Returns `true` if the blob file exists on disk.
    pub async fn exists(&self, hash: &Blake3Hash) -> bool {
        tokio::fs::try_exists(self.blob_abs_path(hash))
            .await
            .unwrap_or(false)
    }

    /// Computes the BLAKE3 digest of `bytes` and stores the immutable blob if not already present.
    pub async fn put_bytes(&self, bytes: &[u8]) -> StoreResult<StoredCasObject> {
        let digest = blake3::hash(bytes);
        let hash = Blake3Hash::from_bytes(*digest.as_bytes());
        let size_bytes = bytes.len() as u64;
        let rel_path = Self::blob_rel_path(&hash);
        let final_path = self.blob_abs_path(&hash);

        if tokio::fs::try_exists(&final_path).await? {
            return Ok(StoredCasObject {
                blake3_hash: hash,
                size_bytes,
                rel_path,
                abs_path: final_path,
            });
        }

        let tmp_path = self.tmp_dir.join(format!("stage-{}", Uuid::now_v7()));
        {
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .await?;
            file.write_all(bytes).await?;
            file.sync_all().await?;
        }

        self.commit_staged_file(&tmp_path, &final_path).await?;

        Ok(StoredCasObject {
            blake3_hash: hash,
            size_bytes,
            rel_path,
            abs_path: final_path,
        })
    }

    /// Streams `source_path` in 64 KiB chunks into a staging file while computing BLAKE3,
    /// then atomically links the immutable blob into the CAS without duplicating existing blobs.
    pub async fn put_file(&self, source_path: impl AsRef<Path>) -> StoreResult<StoredCasObject> {
        let mut src = tokio::fs::File::open(source_path.as_ref()).await?;
        let tmp_path = self.tmp_dir.join(format!("stage-{}", Uuid::now_v7()));
        let mut dst = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .await?;

        let mut hasher = blake3::Hasher::new();
        let mut size_bytes = 0u64;
        let mut buf = vec![0u8; 64 * 1024];

        loop {
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            dst.write_all(&buf[..n]).await?;
            size_bytes += n as u64;
        }
        dst.sync_all().await?;
        drop(dst);

        let digest = hasher.finalize();
        let hash = Blake3Hash::from_bytes(*digest.as_bytes());
        let rel_path = Self::blob_rel_path(&hash);
        let final_path = self.blob_abs_path(&hash);

        if tokio::fs::try_exists(&final_path).await? {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Ok(StoredCasObject {
                blake3_hash: hash,
                size_bytes,
                rel_path,
                abs_path: final_path,
            });
        }

        self.commit_staged_file(&tmp_path, &final_path).await?;

        Ok(StoredCasObject {
            blake3_hash: hash,
            size_bytes,
            rel_path,
            abs_path: final_path,
        })
    }

    /// Reads the blob for `hash` and verifies its BLAKE3 content digest on read.
    pub async fn get_bytes(&self, hash: &Blake3Hash) -> StoreResult<Vec<u8>> {
        let path = self.blob_abs_path(hash);
        let bytes = match tokio::fs::read(&path).await {
            Ok(data) => data,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(StoreError::NotFound {
                    entity: "cas_blob",
                    id: hash.to_string(),
                });
            }
            Err(err) => return Err(StoreError::Io(err)),
        };

        let computed = Blake3Hash::from_bytes(*blake3::hash(&bytes).as_bytes());
        if &computed != hash {
            return Err(StoreError::CasIntegrityMismatch {
                expected: hash.clone(),
                actual: computed,
            });
        }

        Ok(bytes)
    }

    async fn commit_staged_file(&self, tmp_path: &Path, final_path: &Path) -> StoreResult<()> {
        if let Some(parent) = final_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Seal permissions as read-only before publishing into CAS shard directory.
        Self::set_readonly(tmp_path).await?;

        // `hard_link` is atomic and fails with `AlreadyExists` rather than clobbering an existing
        // CAS inode if two tasks concurrently store identical content.
        match tokio::fs::hard_link(tmp_path, final_path).await {
            Ok(()) => {
                let _ = tokio::fs::remove_file(tmp_path).await;
                Ok(())
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                let _ = tokio::fs::remove_file(tmp_path).await;
                Ok(())
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(tmp_path).await;
                Err(StoreError::Io(err))
            }
        }
    }

    async fn set_readonly(path: &Path) -> StoreResult<()> {
        let metadata = tokio::fs::metadata(path).await?;
        let mut perms = metadata.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o444);
        }
        #[cfg(not(unix))]
        {
            perms.set_readonly(true);
        }
        tokio::fs::set_permissions(path, perms).await?;
        Ok(())
    }
}
