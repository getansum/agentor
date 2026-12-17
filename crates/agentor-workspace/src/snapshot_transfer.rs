use thiserror::Error;

use crate::{SnapshotDiffError, SnapshotDifference, SnapshotPath, SnapshotPlan};

/// Причина отказа в построении полного плана строгого переноса.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StrictTransferError {
    /// В [`SnapshotDiffError`] `before` означает базовый снимок, `after` — предложенный.
    #[error("base and proposed snapshots have different paths: {0}")]
    ProposedPaths(#[source] SnapshotDiffError),
    /// В [`SnapshotDiffError`] `before` означает базовый снимок, `after` — текущий целевой.
    #[error("base and current snapshots have different paths: {0}")]
    CurrentPaths(#[source] SnapshotDiffError),
    /// Первый проверяемый путь, текущее состояние которого отличается от обоих снимков.
    #[error("strict transfer conflicts with the current state of {path:?}")]
    Conflict { path: SnapshotPath },
}

impl SnapshotPlan {
    /// Строит в памяти план строгого переноса изменений от базового снимка `self`
    /// к `proposed` на состояние целевого дерева `current`.
    ///
    /// Все три снимка должны явно перечислять одни и те же пути, включая
    /// отсутствующие файлы ([`crate::SnapshotChange::Delete`]). Сначала проверяет
    /// пути `proposed`, затем `current`; в каждом случае ошибка содержит первый
    /// несовпадающий путь в лексикографическом порядке.
    ///
    /// Пропускает пути, которые не изменились между `self` и `proposed`, а также
    /// пути, уже совпадающие с `proposed` в `current`. Для остальных путей возвращает
    /// переход, если состояние `current` совпадает с `self`. Иначе возвращает
    /// первый конфликт в лексикографическом порядке без частичного плана.
    /// Состояния сравниваются по наличию файла и точным байтам его содержимого.
    ///
    /// Результат содержит только переходы к применению в порядке путей. Пути
    /// и байты заимствуются из базового и предложенного снимков без копирования.
    /// Метод не меняет снимки или целевое дерево и не проверяет, осталось ли
    /// дерево в состоянии `current` к моменту применения плана.
    pub fn preflight_strict_transfer<'a>(
        &'a self,
        proposed: &'a Self,
        current: &Self,
    ) -> Result<Vec<SnapshotDifference<'a>>, StrictTransferError> {
        self.preflight_transfer(proposed, current, false)
    }

    /// Планирует воспроизведение исходного дерева `source` в новом изолированном
    /// дереве `checkout`. `self` — базовый снимок коммита, `source` — фактические
    /// рабочие версии из исходного дерева (в том числе для частично добавленных
    /// в индекс файлов), `checkout` — фактическое состояние после checkout.
    ///
    /// Все три снимка явно перечисляют одинаковые пути, в том числе отсутствующие
    /// файлы. Проверки наборов путей, порядок результата и заимствование данных
    /// такие же, как у [`Self::preflight_strict_transfer`]: ошибки `ProposedPaths`
    /// относятся к `source`, а `CurrentPaths` — к `checkout`.
    ///
    /// Каждый путь в `checkout` должен по наличию и точным байтам совпадать с
    /// `self` или `source`. Первый в лексикографическом порядке путь с третьим
    /// состоянием возвращается в `Conflict`, даже если для него нет исходных
    /// правок. Частичный план не возвращается. При успехе применение переходов к
    /// предоставленным состояниям `checkout` даёт состояния `source` на всём списке
    /// путей. Метод работает только со снимками в памяти и не проверяет возможность
    /// записи или актуальность этих состояний к моменту применения.
    pub fn preflight_startup_transfer<'a>(
        &'a self,
        source: &'a Self,
        checkout: &Self,
    ) -> Result<Vec<SnapshotDifference<'a>>, StrictTransferError> {
        self.preflight_transfer(source, checkout, true)
    }

    fn preflight_transfer<'a>(
        &'a self,
        proposed: &'a Self,
        current: &Self,
        require_unchanged_match: bool,
    ) -> Result<Vec<SnapshotDifference<'a>>, StrictTransferError> {
        let proposed_entries = self
            .matching_entries(proposed)
            .map_err(StrictTransferError::ProposedPaths)?;
        let current_entries = self
            .matching_entries(current)
            .map_err(StrictTransferError::CurrentPaths)?;
        let mut plan = Vec::new();
        for ((base, proposed), (_, current)) in proposed_entries.zip(current_entries) {
            let difference = SnapshotDifference::between(base, proposed);
            if difference.is_none() && !require_unchanged_match {
                continue;
            }
            if current.change == base.change {
                plan.extend(difference);
            } else if difference.is_none() || current.change != proposed.change {
                return Err(StrictTransferError::Conflict {
                    path: base.path.clone(),
                });
            }
        }
        Ok(plan)
    }
}
