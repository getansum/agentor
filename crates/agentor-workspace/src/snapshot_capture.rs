use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

use crate::{SnapshotChange, SnapshotPath, SnapshotPlanError, WorkspaceRoot};

pub(crate) struct SnapshotReader<'a> {
    root: &'a WorkspaceRoot,
    max_bytes: usize,
    remaining_bytes: usize,
}

impl<'a> SnapshotReader<'a> {
    pub(crate) fn new(
        root: &'a WorkspaceRoot,
        max_bytes: usize,
    ) -> Result<Self, SnapshotCaptureError> {
        let mut prefix = PathBuf::new();
        for component in root.as_path().components() {
            prefix.push(component);
            if matches!(component, Component::Prefix(_)) {
                continue;
            }
            let metadata =
                fs::symlink_metadata(&prefix).map_err(|source| inspect(&prefix, source))?;
            reject_link(&prefix, &metadata)?;
            require_directory(&prefix, &metadata)?;
        }
        Ok(Self {
            root,
            max_bytes,
            remaining_bytes: max_bytes,
        })
    }

    pub(crate) fn read_change(
        &mut self,
        path: &SnapshotPath,
    ) -> Result<SnapshotChange, SnapshotCaptureError> {
        let mut target = self.root.as_path().to_owned();
        let mut components = path.as_str().split('/').peekable();
        while let Some(component) = components.next() {
            target.push(component);
            let metadata = match fs::symlink_metadata(&target) {
                Ok(metadata) => metadata,
                Err(source) if source.kind() == io::ErrorKind::NotFound => {
                    return Ok(SnapshotChange::Delete);
                }
                Err(source) => return Err(inspect(&target, source)),
            };
            reject_link(&target, &metadata)?;
            if components.peek().is_some() {
                require_directory(&target, &metadata)?;
            } else {
                require_regular(&target, &metadata)?;
            }
            #[cfg(windows)]
            check_resolved_path(self.root, &target)?;
        }

        let read_error = |source| SnapshotCaptureError::Read {
            path: target.clone(),
            source,
        };
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(&target).map_err(read_error)?;
        let metadata = file.metadata().map_err(read_error)?;
        reject_link(&target, &metadata)?;
        require_regular(&target, &metadata)?;

        // Один дополнительный байт отличает полный файл на границе от обрезанного.
        let mut bytes = Vec::new();
        file.take((self.remaining_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(read_error)?;
        if bytes.len() > self.remaining_bytes {
            return Err(SnapshotCaptureError::TooLarge {
                path: path.clone(),
                max_bytes: self.max_bytes,
            });
        }
        self.remaining_bytes -= bytes.len();
        Ok(SnapshotChange::Contents(bytes))
    }
}

fn inspect(path: &Path, source: io::Error) -> SnapshotCaptureError {
    SnapshotCaptureError::Inspect {
        path: path.to_owned(),
        source,
    }
}

fn reject_link(path: &Path, metadata: &Metadata) -> Result<(), SnapshotCaptureError> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(SnapshotCaptureError::Link {
                path: path.to_owned(),
            });
        }
    }
    if metadata.file_type().is_symlink() {
        return Err(SnapshotCaptureError::Link {
            path: path.to_owned(),
        });
    }
    Ok(())
}

fn require_directory(path: &Path, metadata: &Metadata) -> Result<(), SnapshotCaptureError> {
    if !metadata.is_dir() {
        return Err(SnapshotCaptureError::NotDirectory {
            path: path.to_owned(),
        });
    }
    Ok(())
}

fn require_regular(path: &Path, metadata: &Metadata) -> Result<(), SnapshotCaptureError> {
    if !metadata.is_file() {
        return Err(SnapshotCaptureError::NotRegularFile {
            path: path.to_owned(),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn check_resolved_path(root: &WorkspaceRoot, path: &Path) -> Result<(), SnapshotCaptureError> {
    // Windows может разрешить короткое имя как .git. Проверяем фактическое
    // имя только после проверки типа ссылки. Ошибка разрешения не означает Delete.
    let resolved = path
        .canonicalize()
        .map_err(|source| inspect(path, source))?;
    let relative =
        resolved
            .strip_prefix(root.as_path())
            .map_err(|_| SnapshotCaptureError::OutsideRoot {
                path: path.to_owned(),
            })?;
    if relative
        .components()
        .any(|component| component.as_os_str().eq_ignore_ascii_case(".git"))
    {
        return Err(SnapshotCaptureError::GitMetadata {
            path: path.to_owned(),
        });
    }
    Ok(())
}

#[derive(Debug, Error)]
pub enum SnapshotCaptureError {
    #[error(transparent)]
    Plan(#[from] SnapshotPlanError),
    #[error("cannot inspect snapshot path {path:?}: {source}")]
    Inspect {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot read snapshot file {path:?}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("snapshot path {path:?} is a symbolic link or reparse point")]
    Link { path: PathBuf },
    #[error("expected a directory at snapshot path {path:?}")]
    NotDirectory { path: PathBuf },
    #[error("expected a regular file at snapshot path {path:?}")]
    NotRegularFile { path: PathBuf },
    #[error("snapshot path {path:?} resolves outside the workspace root")]
    OutsideRoot { path: PathBuf },
    #[error("snapshot path {path:?} resolves into .git metadata")]
    GitMetadata { path: PathBuf },
    #[error("snapshot exceeds the total limit of {max_bytes} bytes while reading {path:?}")]
    TooLarge {
        path: SnapshotPath,
        max_bytes: usize,
    },
}
