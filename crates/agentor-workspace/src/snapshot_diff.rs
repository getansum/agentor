use std::cmp::Ordering;

use thiserror::Error;

use crate::{SnapshotChange, SnapshotEntry, SnapshotPath, SnapshotPlan};

/// Изменение файла между двумя снимками.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotDifference<'a> {
    pub path: &'a SnapshotPath,
    pub transition: SnapshotTransition<'a>,
}

impl<'a> SnapshotDifference<'a> {
    pub(crate) fn between(before: &'a SnapshotEntry, after: &'a SnapshotEntry) -> Option<Self> {
        let transition = match (&before.change, &after.change) {
            (SnapshotChange::Delete, SnapshotChange::Contents(after)) => {
                SnapshotTransition::Create { after }
            }
            (SnapshotChange::Contents(before), SnapshotChange::Delete) => {
                SnapshotTransition::Delete { before }
            }
            (SnapshotChange::Contents(before), SnapshotChange::Contents(after))
                if before != after =>
            {
                SnapshotTransition::Modify { before, after }
            }
            (SnapshotChange::Contents(_), SnapshotChange::Contents(_))
            | (SnapshotChange::Delete, SnapshotChange::Delete) => return None,
        };
        Some(Self {
            path: &before.path,
            transition,
        })
    }
}

/// Переход между состояниями файла с точными байтами каждого существующего состояния.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotTransition<'a> {
    Create { after: &'a [u8] },
    Modify { before: &'a [u8], after: &'a [u8] },
    Delete { before: &'a [u8] },
}

/// Первый по порядку путь, явно указанный только в одном из снимков.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SnapshotDiffError {
    #[error("snapshot path {path:?} is missing from the before plan")]
    MissingBefore { path: SnapshotPath },
    #[error("snapshot path {path:?} is missing from the after plan")]
    MissingAfter { path: SnapshotPath },
}

impl SnapshotPlan {
    /// Сравнивает этот снимок (до) с `after` (после) в памяти, без ввода-вывода.
    /// Оба плана должны явно перечислять одни и те же пути, включая записи
    /// [`SnapshotChange::Delete`] для отсутствующих файлов. При расхождении
    /// наборов путей возвращает ошибку без частичного результата.
    ///
    /// Пропускает неизменившиеся состояния. Результат отсортирован по пути
    /// и заимствует пути и байты из планов без копирования их содержимого.
    pub fn compare<'a>(
        &'a self,
        after: &'a Self,
    ) -> Result<Vec<SnapshotDifference<'a>>, SnapshotDiffError> {
        Ok(self
            .matching_entries(after)?
            .filter_map(|(before, after)| SnapshotDifference::between(before, after))
            .collect())
    }

    pub(crate) fn matching_entries<'a>(
        &'a self,
        after: &'a Self,
    ) -> Result<impl Iterator<Item = (&'a SnapshotEntry, &'a SnapshotEntry)>, SnapshotDiffError>
    {
        let before_entries = self.entries();
        let after_entries = after.entries();
        let entries = before_entries.iter().zip(after_entries);
        for (before, after) in entries.clone() {
            match before.path.cmp(&after.path) {
                Ordering::Less => {
                    return Err(SnapshotDiffError::MissingAfter {
                        path: before.path.clone(),
                    });
                }
                Ordering::Greater => {
                    return Err(SnapshotDiffError::MissingBefore {
                        path: after.path.clone(),
                    });
                }
                Ordering::Equal => {}
            }
        }

        if let Some(before) = before_entries.get(after_entries.len()) {
            return Err(SnapshotDiffError::MissingAfter {
                path: before.path.clone(),
            });
        }
        if let Some(after) = after_entries.get(before_entries.len()) {
            return Err(SnapshotDiffError::MissingBefore {
                path: after.path.clone(),
            });
        }
        Ok(entries)
    }
}
