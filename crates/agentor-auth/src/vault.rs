//! Shared credential store. Only pre-migration records require the OS keyring.
mod local;
use std::{fs, io::Write, path::PathBuf};

use StorageError as OAuthError;
use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Serialize, de::DeserializeOwned};

#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("Cannot access local credentials. Check profile permissions or sign in again.")]
    Storage,
    #[error("Another process is updating these credentials")]
    Busy,
}

#[derive(Clone)]
pub struct Vault {
    service: &'static str,
    path: PathBuf,
    id: String,
}

type Result<T> = std::result::Result<T, OAuthError>;
fn unavailable<T>(_: T) -> OAuthError {
    OAuthError::Storage
}

impl Vault {
    pub fn new(service: &'static str, server: &str, url: &str) -> Result<Self> {
        let id = blake3::hash(format!("{server}\0{url}").as_bytes())
            .to_hex()
            .to_string();
        let path = std::env::home_dir()
            .ok_or(OAuthError::Storage)?
            .join(".config/agentor/oauth")
            .join(&id);
        Ok(Self { path, id, service })
    }

    pub fn exists(&self) -> Result<bool> {
        self.path.try_exists().map_err(unavailable)
    }

    pub async fn lock(&self) -> Result<fs::File> {
        let path = self.path.with_extension("lock");
        tokio::task::spawn_blocking(move || {
            fs::create_dir_all(path.parent().ok_or(OAuthError::Storage)?).map_err(unavailable)?;
            let file = fs::File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)
                .map_err(unavailable)?;
            file.try_lock().map_err(|_| OAuthError::Busy)?;
            Ok(file)
        })
        .await
        .map_err(unavailable)?
    }

    fn legacy_key(&self) -> Result<Vec<u8>> {
        keyring::Entry::new(self.service, &self.id)
            .and_then(|entry| entry.get_secret())
            .map_err(unavailable)
    }

    fn write_key(&self) -> Result<LessSafeKey> {
        if let Some(key) = self.local_key()? {
            return Self::aes(&key);
        }
        let mut key = [0; 32];
        SystemRandom::new().fill(&mut key).map_err(unavailable)?;
        self.persist_key(&key)?;
        Self::aes(&key)
    }

    fn aes(bytes: &[u8]) -> Result<LessSafeKey> {
        Ok(LessSafeKey::new(
            UnboundKey::new(&AES_256_GCM, bytes).map_err(unavailable)?,
        ))
    }

    pub async fn read<T: DeserializeOwned + Send + 'static>(&self) -> Result<T> {
        let vault = self.clone();
        tokio::task::spawn_blocking(move || vault.read_with(|| vault.legacy_key()))
            .await
            .map_err(unavailable)?
    }

    fn read_with<T: DeserializeOwned>(
        &self,
        legacy: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<T> {
        let mut data = fs::read(&self.path).map_err(unavailable)?;
        let (nonce, body) = data.split_at_mut_checked(12).ok_or(OAuthError::Storage)?;
        let local = self.local_key()?;
        let migrate = local.is_none();
        let bytes = match local {
            Some(key) => key,
            None => legacy()?,
        };
        let plaintext = Self::aes(&bytes)?
            .open_in_place(
                Nonce::try_assume_unique_for_key(nonce).map_err(unavailable)?,
                Aad::from(self.id.as_bytes()),
                body,
            )
            .map_err(unavailable)?;
        let record = serde_json::from_slice(plaintext).map_err(unavailable)?;
        if migrate {
            self.persist_key(&bytes)?;
        }
        Ok(record)
    }

    pub async fn write(&self, record: impl Serialize + Send + 'static) -> Result<()> {
        let vault = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut nonce = [0; 12];
            SystemRandom::new().fill(&mut nonce).map_err(unavailable)?;
            let mut body = serde_json::to_vec(&record).map_err(unavailable)?;
            vault
                .write_key()?
                .seal_in_place_append_tag(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(vault.id.as_bytes()),
                    &mut body,
                )
                .map_err(unavailable)?;
            let mut file =
                tempfile::NamedTempFile::new_in(vault.path.parent().ok_or(OAuthError::Storage)?)
                    .map_err(unavailable)?;
            file.write_all(&nonce).map_err(unavailable)?;
            file.write_all(&body).map_err(unavailable)?;
            file.as_file().sync_all().map_err(unavailable)?;
            file.persist(&vault.path).map_err(unavailable)?;
            Ok(())
        })
        .await
        .map_err(unavailable)?
    }

    pub async fn logout(self) -> Result<()> {
        let lock = self.lock().await?;
        self.remove_locked(lock).await
    }
    pub(crate) async fn remove_locked(self, lock: fs::File) -> Result<()> {
        tokio::task::spawn_blocking(move || {
            let _lock = lock;
            if self.exists()? {
                fs::remove_file(&self.path).map_err(unavailable)?;
            }
            self.remove_local_key()
        })
        .await
        .map_err(unavailable)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn encrypted_record_round_trip_and_logout()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut vault = Vault::new("agentor.test.v1", "fixture", &dir.path().to_string_lossy())?;
        vault.path = dir.path().join("login");
        let record = "test-data".repeat(1024);
        vault.write(record).await?;
        let result = vault.read::<String>().await;
        let mut data = fs::read(&vault.path)?;
        let plaintext = data.windows(9).any(|w| w == b"test-data");
        data[12] ^= 1;
        fs::write(&vault.path, data)?;
        let tampered = vault.read::<String>().await;
        vault.clone().logout().await?;
        assert!(!vault.exists()? && !plaintext && tampered.is_err());
        assert!(vault.local_key()?.is_none());
        assert_eq!(result?, "test-data".repeat(1024));
        Ok(())
    }
}
