use std::borrow::Cow;
use std::io;

use agentor_workspace::{
    SnapshotDiffError, SnapshotDifference, SnapshotPath, SnapshotPlan, SnapshotTransition,
};
use thiserror::Error;

use crate::text::text_line;
use crate::{MergeConflict, MergeSnapshots, merge_text};

/// Одна ожидающая модификация, рассчитанная для точных байтов текущего снимка.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotAutoMergeEdit<'a> {
    path: &'a SnapshotPath,
    current: &'a [u8],
    target: Cow<'a, str>,
}

impl SnapshotAutoMergeEdit<'_> {
    /// Представляет результат как `Modify` для [`crate::Workspace::publish_snapshot_plan`].
    /// `before` — текущее состояние, `after` — целевое; байты не копируются.
    pub fn as_difference(&self) -> SnapshotDifference<'_> {
        SnapshotDifference {
            path: self.path,
            transition: SnapshotTransition::Modify {
                before: self.current,
                after: self.target.as_bytes(),
            },
        }
    }
}

/// Причина отказа в расчёте полного плана автоматического переноса.
#[derive(Debug, Error)]
pub enum SnapshotAutoMergeError {
    /// Вложенная ошибка сравнивает базовый (`before`) и предложенный (`after`) снимки.
    #[error("base and proposed snapshots have different paths: {0}")]
    ProposedPaths(#[source] SnapshotDiffError),
    /// Вложенная ошибка сравнивает базовый (`before`) и текущий (`after`) снимки.
    #[error("base and current snapshots have different paths: {0}")]
    CurrentPaths(#[source] SnapshotDiffError),
    /// Изменение требует создания или удаления файла либо файл отсутствует в текущем снимке.
    #[error("snapshot auto-merge requires an existing file in all three snapshots at {path:?}")]
    UnsupportedTransition { path: SnapshotPath },
    #[error("snapshot auto-merge requires UTF-8 text without NUL at {path:?}: {source}")]
    InvalidText {
        path: SnapshotPath,
        #[source]
        source: io::Error,
    },
    #[error("snapshot auto-merge conflicts at {path:?}: {source}")]
    Conflict {
        path: SnapshotPath,
        #[source]
        source: MergeConflict,
    },
}

/// Рассчитывает перенос изменений `base → proposed` на состояние `current` в памяти.
/// Все снимки должны явно перечислять одинаковые пути, включая отсутствующие файлы.
/// Пути без предложенных изменений пропускаются независимо от их текущего состояния.
/// Для остальных путей все три версии должны быть UTF-8 без NUL. При расхождении
/// используется [`merge_text`]. Если результат совпадает с `current`, правка не нужна.
///
/// Результат содержит только `Modify` в порядке путей. При ошибке частичный план
/// не возвращается. Функция не проверяет фактическое состояние дерева и не выполняет
/// ввод-вывод; его соответствие `current` должна проверить строгая публикация.
pub fn preflight_auto_merge_transfer<'a>(
    base: &'a SnapshotPlan,
    proposed: &'a SnapshotPlan,
    current: &'a SnapshotPlan,
) -> Result<Vec<SnapshotAutoMergeEdit<'a>>, SnapshotAutoMergeError> {
    let proposed_changes = base
        .compare(proposed)
        .map_err(SnapshotAutoMergeError::ProposedPaths)?;
    let current_changes = base
        .compare(current)
        .map_err(SnapshotAutoMergeError::CurrentPaths)?;
    let mut plan = Vec::new();
    for SnapshotDifference { path, transition } in proposed_changes {
        let unsupported = || SnapshotAutoMergeError::UnsupportedTransition { path: path.clone() };
        let SnapshotTransition::Modify { before, after } = transition else {
            return Err(unsupported());
        };
        let current = match current_changes.binary_search_by_key(&path, |change| change.path) {
            Ok(index) => match current_changes[index].transition {
                SnapshotTransition::Modify { after, .. } => after,
                _ => return Err(unsupported()),
            },
            Err(_) => before,
        };
        let text = |bytes| {
            text_line(bytes).map_err(|source| SnapshotAutoMergeError::InvalidText {
                path: path.clone(),
                source,
            })
        };
        let target = merge_text(MergeSnapshots {
            base: text(before)?,
            current: text(current)?,
            proposed: text(after)?,
        })
        .map_err(|source| SnapshotAutoMergeError::Conflict {
            path: path.clone(),
            source,
        })?;
        if target.as_bytes() != current {
            plan.push(SnapshotAutoMergeEdit {
                path,
                current,
                target,
            });
        }
    }
    Ok(plan)
}
