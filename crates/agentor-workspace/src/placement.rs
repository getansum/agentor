use thiserror::Error;

use crate::{WorkspaceId, WorkspaceRoot};

/// Стратегия размещения агентов в рабочем пространстве.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceStrategy {
    /// Все агенты работают в исходном каталоге.
    Shared,
    /// Каждый агент работает в отдельном worktree.
    Isolated,
    /// Каждый агент получает общее или отдельное размещение по выбору вызывающего кода.
    Hybrid,
}

/// Фактическое размещение одного агента.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspacePlacement {
    /// Агент работает в исходном каталоге.
    Shared,
    /// Агент работает в отдельном worktree. Его предоставляет вызывающий код.
    Isolated { root: WorkspaceRoot },
}

/// Логическое рабочее пространство и его исходный каталог.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    id: WorkspaceId,
    root: WorkspaceRoot,
}

impl Workspace {
    pub fn new(id: WorkspaceId, root: WorkspaceRoot) -> Self {
        Self { id, root }
    }

    pub fn id(&self) -> &WorkspaceId {
        &self.id
    }

    pub fn root(&self) -> &WorkspaceRoot {
        &self.root
    }

    /// Возвращает рабочий корень агента после проверки стратегии и размещения.
    /// Проверяет только переданные значения; принадлежность отдельного дерева
    /// к репозиторию подтверждает код, который предоставил worktree.
    pub fn working_root<'a>(
        &'a self,
        strategy: WorkspaceStrategy,
        placement: &'a WorkspacePlacement,
    ) -> Result<&'a WorkspaceRoot, WorkspacePlacementError> {
        match (strategy, placement) {
            (WorkspaceStrategy::Shared | WorkspaceStrategy::Hybrid, WorkspacePlacement::Shared) => {
                Ok(&self.root)
            }
            (
                WorkspaceStrategy::Isolated | WorkspaceStrategy::Hybrid,
                WorkspacePlacement::Isolated { root },
            ) => {
                if root == &self.root {
                    return Err(WorkspacePlacementError::SameRoot { root: root.clone() });
                }
                Ok(root)
            }
            _ => Err(WorkspacePlacementError::StrategyMismatch {
                strategy,
                placement: placement.clone(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorkspacePlacementError {
    /// Стратегия не допускает выбранного размещения.
    #[error("workspace strategy {strategy:?} does not allow placement {placement:?}")]
    StrategyMismatch {
        strategy: WorkspaceStrategy,
        placement: WorkspacePlacement,
    },
    /// Канонический корень отдельного размещения совпадает с исходным корнем.
    #[error("isolated workspace root equals the source root: {root:?}")]
    SameRoot { root: WorkspaceRoot },
}
