//! Local key files are protected by profile permissions, not by an OS password.
//! Legacy records still use their system key until the first authenticated read.
use super::{OAuthError, Result, Vault, unavailable};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::PathBuf,
};

impl Vault {
    fn key_path(&self) -> PathBuf {
        self.path.with_extension(format!(
            "{}.key",
            blake3::hash(self.service.as_bytes()).to_hex()
        ))
    }

    pub(super) fn local_key(&self) -> Result<Option<Vec<u8>>> {
        let path = self.key_path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(OAuthError::Storage),
        };
        if !meta.is_file() || meta.len() != 32 {
            return Err(OAuthError::Storage);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
                return Err(OAuthError::Storage);
            }
        }
        fs::read(path).map(Some).map_err(unavailable)
    }

    // Publish only a complete key. A concurrent reader can migrate the same key first.
    pub(super) fn persist_key(&self, key: &[u8]) -> Result<()> {
        let dir = self.path.parent().ok_or(OAuthError::Storage)?;
        let meta = fs::symlink_metadata(dir).map_err(unavailable)?;
        if !meta.is_dir() {
            return Err(OAuthError::Storage);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o022 != 0 {
                return Err(OAuthError::Storage);
            }
        }
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(unavailable)?;
        temp.write_all(key).map_err(unavailable)?;
        temp.as_file().sync_all().map_err(unavailable)?;
        match temp.persist_noclobber(self.key_path()) {
            Ok(_) => Ok(()),
            Err(e)
                if e.error.kind() == ErrorKind::AlreadyExists
                    && self.local_key()?.as_deref() == Some(key) =>
            {
                Ok(())
            }
            Err(_) => Err(OAuthError::Storage),
        }
    }

    pub(super) fn remove_local_key(&self) -> Result<()> {
        match fs::remove_file(self.key_path()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err(OAuthError::Storage),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrate_only_after_authentication_and_reopen_without_keyring() -> Result<()> {
        let home = tempfile::tempdir().map_err(unavailable)?;
        let mut vault = Vault::new("agentor.models.v1", "test", "fixture")?;
        vault.path = home.path().join("oauth/record");
        let _lock = vault.lock().await?;
        vault.write("fixture").await?;
        let saved = vault.local_key()?.unwrap();
        vault.remove_local_key()?;
        assert!(vault.read_with::<String>(|| Ok(vec![0; 32])).is_err());
        assert!(vault.local_key()?.is_none());
        assert_eq!(vault.read_with::<String>(|| Ok(saved))?, "fixture");
        assert_eq!(
            vault.read_with::<String>(|| panic!("unexpected keyring access"))?,
            "fixture"
        );
        let mut mcp = vault.clone();
        mcp.service = "agentor.mcp.v1";
        assert!(mcp.local_key()?.is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = vault.key_path();
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(vault.read::<String>().await.is_err());
        }
        Ok(())
    }
}
