//! Operator approval is stored outside the checkout. It authenticates profile
//! definitions, not process permissions or the semantics of their commands.
use super::{
    Dir, DirExt, FollowSymlinks, OpenOptions, OpenOptionsFollowExt, Path, Result, WorkspaceRoot,
    ambient_authority, read_contract,
};
use std::io;

/// Show the exact contract and a digest for explicit operator confirmation.
pub fn inspect_check_contract(root: &WorkspaceRoot) -> Result<(String, String)> {
    let (text, _) = read_contract(root)?;
    Ok((blake3::hash(text.as_bytes()).to_hex().to_string(), text))
}

/// Approve only the bytes explicitly confirmed by the operator. Does not
/// modify workspace trust or grant permission to launch any process.
pub fn approve_check_contract(root: &WorkspaceRoot, home: &Path, confirmed: &str) -> Result<()> {
    let (digest, _) = inspect_check_contract(root)?;
    if confirmed != digest {
        return Err(
            "project check contract digest does not match; run agentor checks inspect again".into(),
        );
    }
    let dir = approval_dir(root, Some(home), true)?.ok_or("approval directory unavailable")?;
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    match dir.open_with(&digest, &options) {
        Ok(marker) => marker.sync_all()?,
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists && marker_present(&dir, &digest)? => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(super) fn require_approval(
    root: &WorkspaceRoot,
    home: Option<&Path>,
    digest: &str,
) -> Result<()> {
    // This can come from a legacy or corrupted journal, not just from hashing.
    if let Ok(hash) = blake3::Hash::from_hex(digest)
        && hash.to_hex().as_str() == digest
        && let Some(dir) = approval_dir(root, home, false)?
        && marker_present(&dir, digest)?
    {
        return Ok(());
    }
    Err("project check contract is not approved; operator must run agentor checks inspect and agentor checks approve --confirm DIGEST".into())
}

pub(crate) fn has_approval(root: &WorkspaceRoot, home: Option<&Path>) -> Result<bool> {
    // The workspace directory is the durable opt-in marker: deleting the
    // workspace contract or invalidating its digest must not restore fallback.
    Ok(approval_dir(root, home, false)?.is_some())
}

fn marker_present(dir: &Dir, digest: &str) -> io::Result<bool> {
    match dir.symlink_metadata(digest) {
        Ok(metadata) => Ok(metadata.is_file() && metadata.len() == 0),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn approval_dir(root: &WorkspaceRoot, home: Option<&Path>, create: bool) -> Result<Option<Dir>> {
    let Some(home) = home.filter(|path| path.is_absolute()) else {
        return if create {
            Err("operator home directory unavailable".into())
        } else {
            Ok(None)
        };
    };
    let home = match home.canonicalize() {
        Ok(home) => home,
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let key = workspace_key(root);
    let components = [".agentor", "check-contracts", &key];
    let state = components
        .iter()
        .fold(home.clone(), |path, component| path.join(component));
    if state.starts_with(root.as_path()) {
        return if create {
            Err("operator check approval directory must be outside the project workspace".into())
        } else {
            Ok(None)
        };
    }
    let mut dir = Dir::open_ambient_dir(home, ambient_authority())?;
    for component in components {
        if create {
            match dir.create_dir(component) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error.into()),
            }
        }
        dir = match dir.open_dir_nofollow(component) {
            Ok(dir) => dir,
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
    }
    Ok(Some(dir))
}

fn workspace_key(root: &WorkspaceRoot) -> String {
    let path = root.as_path().as_os_str();
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_bytes().to_vec()
    };
    #[cfg(windows)]
    let bytes: Vec<u8> = {
        use std::os::windows::ffi::OsStrExt;
        path.encode_wide().flat_map(u16::to_le_bytes).collect()
    };
    blake3::hash(&bytes).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn approval_binds_exact_bytes_and_canonical_workspace() -> Result<()> {
        let home = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let root = WorkspaceRoot::new(project.path())?;
        let other = WorkspaceRoot::new(other.path())?;
        let text = r#"{"verify":{"script":"cargo test","criteria":[0]}}"#;
        for workspace in [&root, &other] {
            fs::create_dir(workspace.as_path().join(".agentor"))?;
            fs::write(workspace.as_path().join(super::super::CONFIG), text)?;
        }
        let (digest, inspected) = inspect_check_contract(&root)?;
        assert_eq!(inspected, text);
        assert!(require_approval(&root, Some(home.path()), &digest).is_err());
        assert!(approve_check_contract(&root, home.path(), "wrong").is_err());
        assert!(!has_approval(&root, Some(home.path()))?);
        assert!(approve_check_contract(&root, root.as_path(), &digest).is_err());
        approve_check_contract(&root, home.path(), &digest)?;
        approve_check_contract(&root, home.path(), &digest)?;
        require_approval(&root, Some(home.path()), &digest)?;
        assert!(require_approval(&other, Some(home.path()), &digest).is_err());
        fs::write(
            root.as_path().join(super::super::CONFIG),
            format!("{text}\n"),
        )?;
        let (changed, _) = inspect_check_contract(&root)?;
        assert_ne!(changed, digest);
        assert!(approve_check_contract(&root, home.path(), &digest).is_err());
        assert!(require_approval(&root, Some(home.path()), &changed).is_err());
        assert!(has_approval(&root, Some(home.path()))?);
        Ok(())
    }
}
