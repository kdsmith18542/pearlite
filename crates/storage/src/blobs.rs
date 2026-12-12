use anyhow::Result;
use std::path::{Path, PathBuf};
use utxo::Hash;

/// Largest blob the store accepts. `putblob` and `getblob` carry a blob as one
/// hex string, so a 2 MiB blob is already a 4 MiB JSON reply; larger data needs a
/// ranged transfer rather than a single request.
pub const MAX_BLOB_BYTES: usize = 2 * 1024 * 1024;

/// Content-addressed disk blob store for large model weights and job inputs, keyed by BLAKE3 hash.
#[derive(Clone)]
pub struct BlobStore {
    dir: PathBuf,
}

impl BlobStore {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    /// Store `data` and return its hash. The write is atomic: a temp file in the
    /// same directory is written, fsynced and renamed, so a crash can never leave
    /// a torn blob under the final name (a torn blob would be unreadable forever,
    /// because `get` refuses data whose hash does not match).
    pub fn put(&self, data: &[u8]) -> Result<Hash> {
        anyhow::ensure!(
            data.len() <= MAX_BLOB_BYTES,
            "blob is {} bytes, over the {MAX_BLOB_BYTES} byte limit",
            data.len()
        );
        let hash = *blake3::hash(data).as_bytes();
        let path = self.blob_path(&hash);
        match std::fs::symlink_metadata(&path) {
            // A symlink (or anything that is not a regular file) under a blob
            // name would redirect reads and writes outside the blob directory.
            Ok(meta) if !meta.file_type().is_file() => {
                anyhow::bail!(
                    "blob {} exists but is not a regular file; refusing to use it",
                    hex::encode(hash)
                );
            }
            Ok(_) => return Ok(hash),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let tmp = self
            .dir
            .join(format!(".{}.{}.tmp", hex::encode(hash), std::process::id()));
        {
            use std::io::Write as _;
            // `create_new` never follows a symlink planted at the temp name. If
            // one is there, remove the link itself (not its target) and retry.
            let mut file = match Self::create_temp(&tmp) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::fs::remove_file(&tmp)?;
                    Self::create_temp(&tmp)?
                }
                Err(err) => return Err(err.into()),
            };
            if let Err(err) = (|| -> std::io::Result<()> {
                file.write_all(data)?;
                file.sync_all()
            })() {
                let _ = std::fs::remove_file(&tmp);
                return Err(err.into());
            }
        }
        if let Err(err) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.into());
        }
        // Best effort: make the directory entry durable too.
        if let Ok(dir) = std::fs::File::open(&self.dir) {
            let _ = dir.sync_all();
        }
        Ok(hash)
    }

    fn create_temp(path: &Path) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }

    pub fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        let path = self.blob_path(hash);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        if !meta.file_type().is_file() {
            eprintln!(
                "blob {} is not a regular file; ignoring it",
                hex::encode(hash)
            );
            return Ok(None);
        }
        let data = std::fs::read(&path)?;
        if *blake3::hash(&data).as_bytes() != *hash {
            // A blob that no longer matches its name is unusable; treat it as
            // missing so a caller can store it again instead of failing forever.
            eprintln!("blob {} failed its integrity check", hex::encode(hash));
            return Ok(None);
        }
        Ok(Some(data))
    }

    /// Delete a blob if present.
    pub fn remove(&self, hash: &Hash) -> Result<()> {
        match std::fs::remove_file(self.blob_path(hash)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    fn blob_path(&self, hash: &Hash) -> PathBuf {
        self.dir.join(format!("{}.bin", hex::encode(hash)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> (PathBuf, BlobStore) {
        let dir = std::env::temp_dir().join(format!("pearlite_blobs_{}_{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = BlobStore::open(&dir).unwrap();
        (dir, store)
    }

    #[test]
    fn test_blob_store_put_and_get() {
        let dir = std::env::temp_dir().join(format!("pearlite_blobs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = BlobStore::open(&dir).unwrap();
        let payload = b"quantized_int8_model_weights_v1";
        let hash = store.put(payload).unwrap();
        assert_eq!(store.get(&hash).unwrap().unwrap(), payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_blob_store_rejects_oversize_blobs() {
        let (dir, store) = temp_store("oversize");
        assert!(store.put(&vec![0u8; MAX_BLOB_BYTES + 1]).is_err());
        // Exactly at the limit is still accepted, so the cap cannot reject a
        // blob that `getblob` is willing to serve.
        let at_limit = store.put(&vec![7u8; MAX_BLOB_BYTES]).unwrap();
        assert_eq!(store.get(&at_limit).unwrap().unwrap().len(), MAX_BLOB_BYTES);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A local process with write access to the blob directory must not be able
    /// to redirect blob I/O outside it by planting symlinks.
    #[cfg(unix)]
    #[test]
    fn test_blob_store_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;
        let (dir, store) = temp_store("symlink");
        let payload = b"model weights";
        let hash = *blake3::hash(payload).as_bytes();
        let decoy = dir.join("decoy.bin");
        std::fs::write(&decoy, b"do not touch").unwrap();
        let blob_path = dir.join(format!("{}.bin", hex::encode(hash)));

        // A symlink under the blob name is neither read through nor used as a
        // destination.
        symlink(&decoy, &blob_path).unwrap();
        assert_eq!(store.get(&hash).unwrap(), None);
        assert!(store.put(payload).is_err());
        assert_eq!(std::fs::read(&decoy).unwrap(), b"do not touch");
        std::fs::remove_file(&blob_path).unwrap();

        // A symlink planted at the temp name is not written through either.
        let tmp = dir.join(format!(".{}.{}.tmp", hex::encode(hash), std::process::id()));
        symlink(&decoy, &tmp).unwrap();
        assert_eq!(store.put(payload).unwrap(), hash);
        assert_eq!(std::fs::read(&decoy).unwrap(), b"do not touch");
        assert_eq!(store.get(&hash).unwrap().unwrap(), payload);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
