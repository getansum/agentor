use std::{borrow::Borrow, collections::VecDeque};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{StepId, StepSpec, Workflow};

/// Результат, переданный вызывающим кодом. Тип результата или артефактов выбирает вызывающий код.
/// Serde использует внешние теги `succeeded` и `failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepOutcome<T> {
    /// Шаг успешно завершён, зависимые шаги могут использовать результат.
    Succeeded(T),
    /// Шаг завершился ошибкой. Доступный частичный результат остаётся в состоянии запуска.
    Failed {
        /// Причина ошибки.
        reason: String,
        /// Доступный результат, если шаг успел его подготовить.
        partial: Option<T>,
    },
}

/// Текущее состояние шага одного запуска.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepStatus<T> {
    /// Ожидает успешного завершения одной или нескольких зависимостей.
    Pending,
    /// Все зависимости выполнены, шаг можно начать.
    Ready,
    /// Вызывающий код начал шаг и ещё не передал его результат.
    Running,
    /// Результат записан.
    Finished(StepOutcome<T>),
    /// Прямая или транзитивная зависимость завершилась ошибкой.
    Blocked {
        /// ID первого шага, чья зарегистрированная ошибка заблокировала этот шаг.
        failed_step: StepId,
    },
}

/// Ошибка выбора готового шага или перехода состояния. При ошибке запуск не меняется.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RunError {
    /// Граф не содержит указанный шаг.
    #[error("unknown step: {0}")]
    UnknownStep(StepId),
    /// Выбрать или начать можно только готовый шаг.
    #[error("step is not ready: {0}")]
    NotReady(StepId),
    /// Результат можно записать только для начатого шага.
    #[error("step is not running: {0}")]
    NotRunning(StepId),
}

/// Ошибка чтения успешных результатов зависимостей.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DependencyResultsError {
    /// Граф не содержит запрошенный шаг.
    #[error("unknown step: {0}")]
    UnknownStep(StepId),
    /// Первая в порядке `depends_on` зависимость без успешного результата.
    #[error("step {step} has no successful result for dependency {dependency}")]
    Unavailable {
        /// Запрошенный шаг.
        step: StepId,
        /// Прямая зависимость без успешного результата.
        dependency: StepId,
    },
}

/// Заимствованные данные выбранного готового шага.
#[derive(Debug)]
pub struct ReadyStep<'run, T> {
    /// Определение шага в графе.
    pub step: &'run StepSpec,
    /// ID и успешные результаты прямых зависимостей в порядке `depends_on`.
    pub dependency_results: Vec<(&'run StepId, &'run T)>,
}

/// Ранее записанный ручной переход одного запуска.
/// Serde использует внешние теги `start` и `finish`.
/// Допустимость переходов проверяет [`OwnedWorkflowRun::replay`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTransition<T> {
    /// Вызывающий код начал шаг.
    Start {
        /// ID шага.
        step: StepId,
    },
    /// Вызывающий код записал результат начатого шага.
    Finish {
        /// ID шага.
        step: StepId,
        /// Записанный результат.
        outcome: StepOutcome<T>,
    },
}

/// Первый переход, отклонённый при восстановлении запуска.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid run transition at index {index}: {source}")]
pub struct RunReplayError {
    /// Позиция перехода во входной последовательности, начиная с нуля.
    pub index: usize,
    /// Ошибка исходного перехода состояния.
    #[source]
    pub source: RunError,
}

/// Запуск с заимствованным проверенным графом.
pub type WorkflowRun<'workflow, T> = Run<&'workflow Workflow, T>;

/// Запуск, который владеет проверенным графом.
pub type OwnedWorkflowRun<T> = Run<Workflow, T>;

/// Состояние одного запуска графа и его результаты.
///
/// У каждого запуска собственное состояние. Переходы требуют исключительного
/// доступа; порядок записи результатов определяет, какая ошибка первой блокирует шаг.
#[derive(Clone, Debug)]
pub struct Run<G, T> {
    workflow: G,
    statuses: Vec<StepStatus<T>>,
    // Счётчики обновляются только для шагов в Pending.
    remaining_dependencies: Vec<usize>,
}

impl<'workflow, T> Run<&'workflow Workflow, T> {
    /// Создаёт запуск, в котором готовы шаги без зависимостей.
    pub fn new(workflow: &'workflow Workflow) -> Self {
        Self::with_graph(workflow)
    }

    /// Перечисляет готовые шаги в порядке их объявления в определении.
    pub fn ready_steps(&self) -> impl Iterator<Item = &'workflow StepSpec> + '_ {
        ready_steps(self.workflow, &self.statuses)
    }
}

impl<T> Run<Workflow, T> {
    /// Принимает граф во владение и создаёт запуск, в котором готовы шаги без зависимостей.
    pub fn from_workflow(workflow: Workflow) -> Self {
        Self::with_graph(workflow)
    }

    /// Восстанавливает запуск из проверенного графа и ручных переходов в порядке записи.
    ///
    /// Принимает граф и записанные результаты во владение. Начатый без результата
    /// шаг остаётся в `Running`. При первом недопустимом переходе возвращает его
    /// индекс и причину; частичный запуск не возвращается.
    pub fn replay(
        workflow: Workflow,
        transitions: impl IntoIterator<Item = RunTransition<T>>,
    ) -> Result<Self, RunReplayError> {
        let mut run = Self::from_workflow(workflow);
        for (index, transition) in transitions.into_iter().enumerate() {
            let result = match transition {
                RunTransition::Start { step } => run.start(&step),
                RunTransition::Finish { step, outcome } => run.finish(&step, outcome),
            };
            result.map_err(|source| RunReplayError { index, source })?;
        }
        Ok(run)
    }

    /// Перечисляет готовые шаги в порядке их объявления в определении.
    pub fn ready_steps(&self) -> impl Iterator<Item = &StepSpec> {
        ready_steps(&self.workflow, &self.statuses)
    }
}

impl<G: Borrow<Workflow>, T> Run<G, T> {
    fn with_graph(workflow: G) -> Self {
        let remaining_dependencies = workflow.borrow().dependency_counts().to_vec();
        let statuses = remaining_dependencies
            .iter()
            .map(|&count| {
                if count == 0 {
                    StepStatus::Ready
                } else {
                    StepStatus::Pending
                }
            })
            .collect();
        Self {
            workflow,
            statuses,
            remaining_dependencies,
        }
    }

    /// Возвращает проверенный граф этого запуска.
    pub fn workflow(&self) -> &Workflow {
        self.workflow.borrow()
    }

    /// Возвращает состояние и, если записан, результат указанного шага.
    pub fn status(&self, id: &StepId) -> Option<&StepStatus<T>> {
        self.workflow().index(id).map(|index| &self.statuses[index])
    }

    /// Выбирает готовый шаг по точному ID без изменения состояния запуска.
    ///
    /// Возвращает определение шага и успешные результаты его прямых зависимостей.
    /// Если ID неизвестен, возвращает [`RunError::UnknownStep`]; для любого состояния,
    /// кроме [`StepStatus::Ready`], возвращает [`RunError::NotReady`].
    pub fn ready_step(&self, id: &StepId) -> Result<ReadyStep<'_, T>, RunError> {
        let index = self.ready_index(id)?;
        let step = &self.workflow().spec().steps[index];
        // ID уже проверен; готовность подразумевает успех всех зависимостей.
        let dependency_results = self
            .dependency_results(id)
            .map_err(|_| RunError::NotReady(id.clone()))?;
        Ok(ReadyStep {
            step,
            dependency_results,
        })
    }

    /// По точному ID шага возвращает заимствованные ID и успешные результаты его
    /// прямых зависимостей в порядке `depends_on`. Для шага без зависимостей
    /// возвращает пустой список. Состояние запрошенного шага не влияет на чтение.
    ///
    /// Если хотя бы одна зависимость не завершена успешно, возвращает ошибку
    /// для первой такой зависимости без частичного списка. Частичные результаты
    /// неуспешных шагов не выдаются. Состояние запуска не меняется.
    pub fn dependency_results(
        &self,
        id: &StepId,
    ) -> Result<Vec<(&StepId, &T)>, DependencyResultsError> {
        let step = self
            .workflow()
            .step(id)
            .ok_or_else(|| DependencyResultsError::UnknownStep(id.clone()))?;

        step.depends_on
            .iter()
            .map(|dependency| match self.status(dependency) {
                Some(StepStatus::Finished(StepOutcome::Succeeded(result))) => {
                    Ok((dependency, result))
                }
                _ => Err(DependencyResultsError::Unavailable {
                    step: step.id.clone(),
                    dependency: dependency.clone(),
                }),
            })
            .collect()
    }

    /// Проверяет, что все шаги завершены или заблокированы. Пустой запуск уже завершён.
    pub fn is_finished(&self) -> bool {
        self.statuses
            .iter()
            .all(|status| matches!(status, StepStatus::Finished(_) | StepStatus::Blocked { .. }))
    }

    /// Переводит готовый шаг в состояние `Running`.
    pub fn start(&mut self, id: &StepId) -> Result<(), RunError> {
        let index = self.ready_index(id)?;
        self.statuses[index] = StepStatus::Running;
        Ok(())
    }

    /// Записывает итог начатого шага и обновляет зависимые шаги.
    ///
    /// Ошибка блокирует всех потомков и не меняет независимые ветви. Повторный
    /// вызов для уже завершённого шага отклоняется, сохраняя его первоначальный результат.
    pub fn finish(&mut self, id: &StepId, outcome: StepOutcome<T>) -> Result<(), RunError> {
        let index = self.index(id)?;
        if !matches!(self.statuses[index], StepStatus::Running) {
            return Err(RunError::NotRunning(id.clone()));
        }
        let succeeded = matches!(outcome, StepOutcome::Succeeded(_));
        self.statuses[index] = StepStatus::Finished(outcome);
        if succeeded {
            self.unlock_dependents(index);
        } else {
            self.block_descendants(index, id);
        }
        Ok(())
    }

    fn index(&self, id: &StepId) -> Result<usize, RunError> {
        self.workflow()
            .index(id)
            .ok_or_else(|| RunError::UnknownStep(id.clone()))
    }

    fn ready_index(&self, id: &StepId) -> Result<usize, RunError> {
        let index = self.index(id)?;
        if !matches!(self.statuses[index], StepStatus::Ready) {
            return Err(RunError::NotReady(id.clone()));
        }
        Ok(index)
    }

    fn unlock_dependents(&mut self, index: usize) {
        for &dependent in self.workflow.borrow().dependents(index) {
            if matches!(self.statuses[dependent], StepStatus::Pending) {
                let remaining = &mut self.remaining_dependencies[dependent];
                *remaining -= 1;
                if *remaining == 0 {
                    self.statuses[dependent] = StepStatus::Ready;
                }
            }
        }
    }

    fn block_descendants(&mut self, index: usize, failed_step: &StepId) {
        let mut blocked = VecDeque::from([index]);
        while let Some(index) = blocked.pop_front() {
            for &dependent in self.workflow.borrow().dependents(index) {
                if matches!(self.statuses[dependent], StepStatus::Pending) {
                    self.statuses[dependent] = StepStatus::Blocked {
                        failed_step: failed_step.clone(),
                    };
                    blocked.push_back(dependent);
                }
            }
        }
    }
}

fn ready_steps<'workflow, 'run, T>(
    workflow: &'workflow Workflow,
    statuses: &'run [StepStatus<T>],
) -> impl Iterator<Item = &'workflow StepSpec> + 'run
where
    'workflow: 'run,
{
    workflow
        .spec()
        .steps
        .iter()
        .zip(statuses)
        .filter(|(_, status)| matches!(status, StepStatus::Ready))
        .map(|(step, _)| step)
}
