//! Only the local reader and writer of content touch the private key.
use ring::{aead, hmac};
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

pub(super) const KEY_FILE: &str = "content.key";

pub(super) struct Key {
    cipher: aead::LessSafeKey,
    index: hmac::Key,
}

impl Key {
    // Writers hold the SQLite write lock during key creation.
    pub(super) fn load(dir: &Path, create: bool) -> io::Result<Self> {
        let path = dir.join(KEY_FILE);
        let mut bytes = [0; 64];
        match path.symlink_metadata() {
            Ok(meta) => {
                if !meta.is_file() || meta.len() != bytes.len() as u64 {
                    return Err(io::Error::other("invalid diagnostic key file"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o077 != 0 {
                        return Err(io::Error::other("diagnostic key is not private"));
                    }
                }
                fs::File::open(path)?.read_exact(&mut bytes)?;
            }
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                getrandom::fill(&mut bytes)
                    .map_err(|_| io::Error::other("key generation failed"))?;
                let mut options = fs::OpenOptions::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.write(true).create_new(true).open(path)?;
                file.write_all(&bytes)?;
                file.sync_all()?;
            }
            Err(e) => return Err(e),
        }
        let cipher = aead::UnboundKey::new(&aead::AES_256_GCM, &bytes[..32])
            .map_err(|_| io::Error::other("invalid diagnostic key"))?;
        Ok(Self {
            cipher: aead::LessSafeKey::new(cipher),
            index: hmac::Key::new(hmac::HMAC_SHA256, &bytes[32..]),
        })
    }

    // No public hashes for guessing low-entropy content or linking runs.
    pub(super) fn id(&self, run: i64, content: &[u8]) -> hmac::Tag {
        let mut ctx = hmac::Context::with_key(&self.index);
        ctx.update(&run.to_be_bytes());
        ctx.update(content);
        ctx.sign()
    }

    pub(super) fn seal(&self, id: &[u8], content: &[u8]) -> io::Result<Vec<u8>> {
        let mut nonce = [0; aead::NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|_| io::Error::other("nonce generation failed"))?;
        let mut data = content.to_vec();
        self.cipher
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(id),
                &mut data,
            )
            .map_err(|_| io::Error::other("diagnostic encryption failed"))?;
        data.extend_from_slice(&nonce);
        Ok(data)
    }

    pub(super) fn open(&self, id: &[u8], mut data: Vec<u8>) -> io::Result<Vec<u8>> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid encrypted diagnostic content",
            )
        };
        let end = data
            .len()
            .checked_sub(aead::NONCE_LEN)
            .ok_or_else(invalid)?;
        let nonce = aead::Nonce::try_assume_unique_for_key(&data[end..]).map_err(|_| invalid())?;
        let len = self
            .cipher
            .open_in_place(nonce, aead::Aad::from(id), &mut data[..end])
            .map_err(|_| invalid())?
            .len();
        data.truncate(len);
        Ok(data)
    }
}
