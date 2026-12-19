//! Декларативные графы работы и локальное состояние их шагов.
//!
//! [`Workflow`] проверяет определение и хранит неизменяемый граф.
//! [`WorkflowRun`] и [`OwnedWorkflowRun`] отслеживают готовность, результаты и
//! блокировки. Вызывающий код сам выполняет шаги и передаёт их результаты;
//! шаблоны промптов хранятся как текст.

mod definition;
mod graph;
mod run;

pub use definition::{InvalidStepId, McpStep, StepId, StepSpec, WorkflowMetadata, WorkflowSpec};
pub use graph::{Workflow, WorkflowError};
pub use run::{
    DependencyResultsError, OwnedWorkflowRun, ReadyStep, RunError, RunReplayError, RunTransition,
    StepOutcome, StepStatus, WorkflowRun,
};

#[cfg(test)]
mod tests;
