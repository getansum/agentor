use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

use agentor_workspace::{SnapshotDifference, SnapshotPath, SnapshotTransition};
use thiserror::Error;

use crate::text::text_line;
use crate::{ConfirmedEdit, MutationError, Workspace};

/// Причина отказа в публикации одного изменения из снимка.
#[derive(Debug, Error)]
pub enum SnapshotPublicationError {
    #[error("snapshot publication only supports Modify transitions")]
    UnsupportedTransition,
    #[error("snapshot publication cancelled")]
    Cancelled,
    #[error("snapshot Modify must change the file contents")]
    Unchanged,
    #[error("snapshot version exceeds the limit of {max_bytes} bytes")]
    TooLarge { max_bytes: usize },
    #[error("snapshot version is not UTF-8 text without NUL: {0}")]
    InvalidText(#[source] io::Error),
    #[error(transparent)]
    Mutation(#[from] MutationError),
}

/// Отказ при проверке или последовательной публикации строгого плана.
#[derive(Debug, Error)]
pub enum SnapshotPlanPublicationError {
    /// Во входном плане повторяется один и тот же путь. Запись не начиналась.
    #[error("duplicate snapshot path {path:?}")]
    DuplicatePath { path: SnapshotPath },
    /// Два пути на предварительной проверке указывают на одну цель.
    /// Запись не начиналась.
    #[error("snapshot paths {first:?} and {second:?} refer to the same target")]
    AliasedTarget {
        first: SnapshotPath,
        second: SnapshotPath,
    },
    /// Одна из версий или переход не поддерживается. Запись не начиналась.
    #[error("invalid snapshot change at {path:?}: {reason}")]
    InvalidChange {
        path: SnapshotPath,
        #[source]
        reason: SnapshotPublicationError,
    },
    /// Публикация остановилась на `path`; `confirmed` содержит только предыдущие
    /// подтверждённые правки в порядке плана, с точными версиями до и после.
    #[error("snapshot publication stopped at {path:?}: {reason}")]
    Publication {
        confirmed: Vec<ConfirmedEdit>,
        path: SnapshotPath,
        #[source]
        reason: SnapshotPublicationError,
    },
}

/// Отказ при проверке плана без обращения к файловой системе.
#[derive(Debug, Error)]
pub enum SnapshotPublicationPreflightError {
    #[error("duplicate snapshot path {path:?}")]
    DuplicatePath { path: SnapshotPath },
    #[error("snapshot publication cannot create {path:?}")]
    Create { path: SnapshotPath },
    #[error("snapshot publication cannot delete {path:?}")]
    Delete { path: SnapshotPath },
    #[error("invalid snapshot modification at {path:?}: {reason}")]
    InvalidModify {
        path: SnapshotPath,
        #[source]
        reason: SnapshotPublicationError,
    },
}

/// Проверяет весь план в порядке записей. Успех не подтверждает наличие,
/// актуальность или отсутствие алиасов целей в рабочем дереве.
pub fn preflight_snapshot_publication(
    plan: &[SnapshotDifference<'_>],
    max_bytes: usize,
) -> Result<(), SnapshotPublicationPreflightError> {
    use SnapshotPublicationPreflightError::{Create, Delete, DuplicatePath, InvalidModify};

    let mut paths = HashSet::new();
    for difference in plan {
        let path = difference.path;
        if !paths.insert(path) {
            return Err(DuplicatePath { path: path.clone() });
        }
        match difference.transition {
            SnapshotTransition::Create { .. } => return Err(Create { path: path.clone() }),
            SnapshotTransition::Delete { .. } => return Err(Delete { path: path.clone() }),
            transition @ SnapshotTransition::Modify { .. } => {
                validate_modify(transition, max_bytes).map_err(|reason| InvalidModify {
                    path: path.clone(),
                    reason,
                })?;
            }
        }
    }
    Ok(())
}

impl From<SnapshotPublicationPreflightError> for SnapshotPlanPublicationError {
    fn from(error: SnapshotPublicationPreflightError) -> Self {
        match error {
            SnapshotPublicationPreflightError::DuplicatePath { path } => {
                Self::DuplicatePath { path }
            }
            SnapshotPublicationPreflightError::Create { path }
            | SnapshotPublicationPreflightError::Delete { path } => Self::InvalidChange {
                path,
                reason: SnapshotPublicationError::UnsupportedTransition,
            },
            SnapshotPublicationPreflightError::InvalidModify { path, reason } => {
                Self::InvalidChange { path, reason }
            }
        }
    }
}

impl Workspace {
    /// Публикует план из [`agentor_workspace::SnapshotPlan::preflight_strict_transfer`]
    /// в переданном порядке. Пустой план возвращает пустой результат.
    ///
    /// До первой записи проверяет весь список без файлового ввода-вывода: принимает
    /// только `Modify` с разными версиями в UTF-8 без NUL, отклоняет повтор одного
    /// [`SnapshotPath`] и проверяет `max_bytes` для каждой версии. Пути сравниваются
    /// по написанию. `max_bytes` также ограничивает чтение каждого актуального файла.
    ///
    /// Затем до первой записи проверяет коллизии среди доступных обычных файлов.
    /// На Windows сравниваются канонические пути (в том числе для коротких имён,
    /// если файловая система разрешает их в один путь). На Unix сравниваются
    /// устройство и inode: это также отклоняет разные жёсткие ссылки на один файл.
    /// На Windows разные канонические имена жёстких ссылок считаются отдельными
    /// целями: замена одного имени не переписывает содержимое другого.
    /// Отсутствующие и недоступные для этой проверки цели обрабатываются на своём
    /// шаге публикации. Проверка коллизий не фиксирует состояние дерева: изменения
    /// путей во время или после неё могут создать коллизию, которую она не увидит.
    ///
    /// Каждый переход публикуется через [`Workspace::publish_snapshot_modify`];
    /// фактический путь и содержимое проверяются для каждого файла отдельно. При
    /// отказе публикация останавливается, а правки из подтверждённого префикса
    /// остаются записанными. Последующие переходы не выполняются. Операция не является
    /// транзакцией и не выполняет откат. Результат содержит точные версии для журнала
    /// вызывающего кода; он не подтверждает, что файлы с тех пор не изменились.
    ///
    /// Перед повторной попыткой заново снимите текущее состояние целевого дерева и
    /// выполните строгий preflight с исходными базовым и предложенным снимками.
    /// Preflight исключит уже достигнутые состояния и выявит конфликты. Повторная
    /// передача прежнего плана может получить отказ на уже опубликованном переходе.
    pub fn publish_snapshot_plan(
        &self,
        plan: &[SnapshotDifference<'_>],
        max_bytes: usize,
    ) -> Result<Vec<ConfirmedEdit>, SnapshotPlanPublicationError> {
        self.publish_snapshot_plan_while(plan, max_bytes, || true)
    }

    /// Checks whether publication may proceed before each file replacement.
    pub fn publish_snapshot_plan_while(
        &self,
        plan: &[SnapshotDifference<'_>],
        max_bytes: usize,
        mut proceed: impl FnMut() -> bool,
    ) -> Result<Vec<ConfirmedEdit>, SnapshotPlanPublicationError> {
        agentor_diagnostics::info!(event = "snapshot_publication_started", root = %self.root().display(), files = plan.len(), limit_bytes = max_bytes);
        preflight_snapshot_publication(plan, max_bytes).inspect_err(
            |error| agentor_diagnostics::warn!(event = "snapshot_preflight_failed", error = %error),
        )?;

        self.check_snapshot_target_aliases(plan)?;

        let mut confirmed = Vec::with_capacity(plan.len());
        for &difference in plan {
            let result = if proceed() {
                self.publish_snapshot_modify(difference, max_bytes)
            } else {
                Err(SnapshotPublicationError::Cancelled)
            };
            match result {
                Ok(edit) => confirmed.push(edit),
                Err(reason) => {
                    agentor_diagnostics::warn!(event = "snapshot_publication_failed", path = %difference.path.as_path().display(), published = confirmed.len(), error = %reason);
                    return Err(SnapshotPlanPublicationError::Publication {
                        confirmed,
                        path: difference.path.clone(),
                        reason,
                    });
                }
            }
        }
        agentor_diagnostics::info!(
            event = "snapshot_publication_finished",
            published = confirmed.len()
        );
        Ok(confirmed)
    }

    /// Rejects two snapshot paths that currently name the same file.
    pub fn check_snapshot_target_aliases(
        &self,
        plan: &[SnapshotDifference<'_>],
    ) -> Result<(), SnapshotPlanPublicationError> {
        let mut targets = HashMap::new();
        for difference in plan {
            let Some(identity) = inspect_target(self.root(), difference.path.as_path())
                .ok()
                .and_then(CheckedTarget::file_identity)
            else {
                continue;
            };
            if let Some(first) = targets.insert(identity, difference.path) {
                return Err(SnapshotPlanPublicationError::AliasedTarget {
                    first: first.clone(),
                    second: difference.path.clone(),
                });
            }
        }
        Ok(())
    }
}

pub(crate) fn validate_modify(
    transition: SnapshotTransition<'_>,
    max_bytes: usize,
) -> Result<(&[u8], &str), SnapshotPublicationError> {
    let SnapshotTransition::Modify { before, after } = transition else {
        return Err(SnapshotPublicationError::UnsupportedTransition);
    };
    if before.len() > max_bytes || after.len() > max_bytes {
        return Err(SnapshotPublicationError::TooLarge { max_bytes });
    }
    text_line(before).map_err(SnapshotPublicationError::InvalidText)?;
    let after = text_line(after).map_err(SnapshotPublicationError::InvalidText)?;
    if before == after.as_bytes() {
        return Err(SnapshotPublicationError::Unchanged);
    }
    Ok((before, after))
}

// `path` получен из SnapshotPath; корень канонизирован при создании Workspace.
pub(crate) fn check_target(root: &Path, path: &Path) -> io::Result<()> {
    inspect_target(root, path).map(drop)
}

struct CheckedTarget {
    metadata: Metadata,
    #[cfg(not(unix))]
    canonical: PathBuf,
}

#[cfg(unix)]
type TargetIdentity = (u64, u64);
#[cfg(not(unix))]
type TargetIdentity = PathBuf;

impl CheckedTarget {
    fn file_identity(self) -> Option<TargetIdentity> {
        if !self.metadata.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some((self.metadata.dev(), self.metadata.ino()))
        }
        #[cfg(not(unix))]
        Some(self.canonical)
    }
}

fn inspect_target(root: &Path, path: &Path) -> io::Result<CheckedTarget> {
    let target = root.join(path);
    reject_git_metadata(&target)?;
    let mut prefix = PathBuf::new();
    if let Some(parent) = target.parent() {
        for component in parent.components() {
            prefix.push(component);
            if !matches!(component, Component::Prefix(_)) {
                checked_metadata(&prefix)?;
            }
        }
    }
    let metadata = checked_metadata(&target)?;
    #[cfg(not(unix))]
    let canonical = target.canonicalize()?;
    // Короткое имя Windows может указывать на .git даже без ссылок.
    #[cfg(windows)]
    reject_git_metadata(&canonical)?;
    Ok(CheckedTarget {
        metadata,
        #[cfg(not(unix))]
        canonical,
    })
}

fn checked_metadata(path: &Path) -> io::Result<Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "snapshot path contains a symbolic link or reparse point",
        ));
    }
    Ok(metadata)
}

fn reject_git_metadata(path: &Path) -> io::Result<()> {
    if path
        .components()
        .any(|component| component.as_os_str().eq_ignore_ascii_case(".git"))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot publish to .git metadata",
        ));
    }
    Ok(())
}

pub(crate) fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}
