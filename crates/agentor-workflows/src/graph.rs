use std::collections::{BTreeMap, VecDeque};

use thiserror::Error;

use crate::{StepId, StepSpec, WorkflowSpec};

/// Проверенный неизменяемый граф шагов.
#[derive(Debug, Clone)]
pub struct Workflow {
    spec: WorkflowSpec,
    indices: BTreeMap<StepId, usize>,
    dependency_counts: Vec<usize>,
    dependents: Vec<Vec<usize>>,
    topological_order: Vec<usize>,
}

/// Ошибка разбора или проверки определения.
#[derive(Debug, Error)]
pub enum WorkflowError {
    /// Текст не соответствует схеме TOML, включая формат ID.
    #[error("invalid workflow TOML: {0}")]
    Toml(#[from] toml::de::Error),
    /// Один ID объявлен в нескольких шагах.
    #[error("duplicate step ID: {0}")]
    DuplicateStep(StepId),
    /// Зависимость не найдена в объявленных шагах.
    #[error("step {step} depends on unknown step {dependency}")]
    UnknownDependency {
        /// Шаг, в котором указана зависимость.
        step: StepId,
        /// Отсутствующий ID.
        dependency: StepId,
    },
    /// Один и тот же ID указан в зависимостях шага несколько раз.
    #[error("step {step} lists dependency {dependency} more than once")]
    DuplicateDependency {
        /// Шаг, в котором указана зависимость.
        step: StepId,
        /// Повторяющийся ID.
        dependency: StepId,
    },
    /// Найден цикл, включая зависимость шага от самого себя.
    #[error("dependency cycle prevents ordering steps: {unresolved:?}")]
    Cycle {
        /// Участники циклов и зависящие от них шаги в порядке объявления.
        unresolved: Vec<StepId>,
    },
}

impl Workflow {
    /// Разбирает и проверяет TOML из памяти.
    pub fn from_toml(source: &str) -> Result<Self, WorkflowError> {
        Self::new(toml::from_str(source)?)
    }

    /// Проверяет связи между шагами. Допускает пустой граф.
    pub fn new(spec: WorkflowSpec) -> Result<Self, WorkflowError> {
        let mut indices = BTreeMap::new();
        for (index, step) in spec.steps.iter().enumerate() {
            if indices.insert(step.id.clone(), index).is_some() {
                return Err(WorkflowError::DuplicateStep(step.id.clone()));
            }
        }

        let step_count = spec.steps.len();
        let mut dependency_counts = Vec::with_capacity(step_count);
        let mut dependents = vec![Vec::new(); step_count];
        // Для каждой зависимости запоминаем последний шаг, который её указал.
        let mut last_seen_in = vec![step_count; step_count];
        for (index, step) in spec.steps.iter().enumerate() {
            dependency_counts.push(step.depends_on.len());
            for dependency in &step.depends_on {
                let dependency_index = indices.get(dependency).copied().ok_or_else(|| {
                    WorkflowError::UnknownDependency {
                        step: step.id.clone(),
                        dependency: dependency.clone(),
                    }
                })?;
                if last_seen_in[dependency_index] == index {
                    return Err(WorkflowError::DuplicateDependency {
                        step: step.id.clone(),
                        dependency: dependency.clone(),
                    });
                }
                last_seen_in[dependency_index] = index;
                dependents[dependency_index].push(index);
            }
        }

        let topological_order = topological_order(&spec.steps, &dependency_counts, &dependents)?;
        Ok(Self {
            spec,
            indices,
            dependency_counts,
            dependents,
            topological_order,
        })
    }

    /// Возвращает исходное проверенное определение, включая порядок шагов.
    pub fn spec(&self) -> &WorkflowSpec {
        &self.spec
    }

    /// Перечисляет ID шагов так, что каждая зависимость предшествует своему шагу.
    /// Начальные шаги и шаги, ставшие готовыми при обработке одной зависимости,
    /// добавляются в конец очереди в порядке объявления. Пустой граф не выдаёт ID.
    pub fn topological_order(&self) -> impl ExactSizeIterator<Item = &StepId> {
        self.topological_order
            .iter()
            .map(|&index| &self.spec.steps[index].id)
    }

    /// Находит объявление шага по ID.
    pub fn step(&self, id: &StepId) -> Option<&StepSpec> {
        self.index(id).map(|index| &self.spec.steps[index])
    }

    pub(crate) fn index(&self, id: &StepId) -> Option<usize> {
        self.indices.get(id).copied()
    }

    pub(crate) fn dependency_counts(&self) -> &[usize] {
        &self.dependency_counts
    }

    pub(crate) fn dependents(&self, index: usize) -> &[usize] {
        &self.dependents[index]
    }
}

fn topological_order(
    steps: &[StepSpec],
    dependency_counts: &[usize],
    dependents: &[Vec<usize>],
) -> Result<Vec<usize>, WorkflowError> {
    let mut remaining = dependency_counts.to_vec();
    let mut ready: VecDeque<_> = remaining
        .iter()
        .enumerate()
        .filter_map(|(index, count)| (*count == 0).then_some(index))
        .collect();
    let mut order = Vec::with_capacity(steps.len());
    while let Some(index) = ready.pop_front() {
        order.push(index);
        for &dependent in &dependents[index] {
            remaining[dependent] -= 1;
            if remaining[dependent] == 0 {
                ready.push_back(dependent);
            }
        }
    }

    if order.len() != steps.len() {
        let unresolved = steps
            .iter()
            .zip(remaining)
            .filter(|(_, count)| *count != 0)
            .map(|(step, _)| step.id.clone())
            .collect();
        return Err(WorkflowError::Cycle { unresolved });
    }
    Ok(order)
}
