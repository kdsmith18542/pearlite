use anyhow::{ensure, Result};
use std::path::{Path, PathBuf};
use utxo::Hash;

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

    pub fn put(&self, data: &[u8]) -> Result<Hash> {
        let hash = *blake3::hash(data).as_bytes();
        let path = self.blob_path(&hash);
        if !path.exists() {
            std::fs::write(&path, data)?;
        }
        Ok(hash)
    }

    pub fn get(&self, hash: &Hash) -> Result<Option<Vec<u8>>> {
        let path = self.blob_path(hash);
        if !path.exists() {
            return Ok(None);
        }
        let data = std::fs::read(&path)?;
        ensure!(
            *blake3::hash(&data).as_bytes() == *hash,
            "blob integrity check failed"
        );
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
}
