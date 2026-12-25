//! Прочные записи о внешних действиях: что было запущено и чем закончилось.
//!
//! Это сериализуемые данные без хранения и без деталей процесса. Журнал
//! сессии пишет их в базу, клиенты читают как проекции, исполнитель процесса
//! переводит исход процесса в [`ExternalActionStatus`].

use serde::{Deserialize, Serialize};

use crate::CommandExecution;

/// Род попытки внешнего действия. Определяет, какие записи считаются
/// эффектом и как они показываются в истории сессии.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalActionKind {
    Exec,
    Shell,
    Turn,
    ContinueTurn,
    BackgroundPrompt,
    WorkflowCheck,
    Compaction,
    AgentTurn,
    WorkflowRun,
    WorkflowStep,
    WorkItemPublication,
    WorkerReconciled,
    QueuedTurn,
    /// Вызов MCP шагом графа: намерение записывается до отправки, поэтому
    /// шаг не повторяет вызов, исход которого потерян.
    WorkflowMcpCall,
}

/// Как запускалась попытка. Влияет на ожидание и отмену, не на права.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalActionExecution {
    Foreground,
    Background,
    Terminal,
}

impl From<CommandExecution> for ExternalActionExecution {
    fn from(execution: CommandExecution) -> Self {
        match execution {
            CommandExecution::Foreground => Self::Foreground,
            CommandExecution::Background => Self::Background,
            CommandExecution::Terminal => Self::Terminal,
        }
    }
}

/// Исход попытки. Отсутствие записи об исходе означает «исход неизвестен»,
/// а не «действие не выполнялось»: [`Self::OutcomeUnknown`] использует
/// read-only представление журнала.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExternalActionStatus {
    /// The intent is durable but there is no committed outcome. Since this is
    /// a read-only view, it can also mean a different client is still running it.
    OutcomeUnknown,
    /// Continuation ended without saving a new checkpoint after invoking a tool.
    EffectsUnconfirmed,
    Exited {
        exit_code: Option<i64>,
        success: bool,
    },
    Cancelled,
    TimedOut,
    Completed,
    NeedsInput,
    /// The process backend returned an error. This gives no guarantee about effects.
    Failed,
}

impl ExternalActionStatus {
    /// Завершение процесса с известным кодом возврата.
    pub fn exited(exit_code: Option<i64>, success: bool) -> Self {
        Self::Exited { exit_code, success }
    }

    /// Команда завершилась неуспехом: ненулевой код, таймаут или сбой запуска.
    pub fn command_failed(&self) -> bool {
        matches!(
            self,
            Self::Exited { success: false, .. } | Self::TimedOut | Self::Failed
        )
    }
}

/// Identity of an attempted worktree publication and its proposed Undo group.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct WorkItemPublication {
    pub work_item: String,
    pub change_set: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn action_statuses_keep_the_saved_wire_shape() {
        for (status, expected) in [
            (
                ExternalActionStatus::OutcomeUnknown,
                json!({"status": "outcome_unknown"}),
            ),
            (
                ExternalActionStatus::EffectsUnconfirmed,
                json!({"status": "effects_unconfirmed"}),
            ),
            (
                ExternalActionStatus::Exited {
                    exit_code: Some(1),
                    success: false,
                },
                json!({"status": "exited", "exit_code": 1, "success": false}),
            ),
            (
                ExternalActionStatus::Exited {
                    exit_code: None,
                    success: true,
                },
                json!({"status": "exited", "exit_code": null, "success": true}),
            ),
            (
                ExternalActionStatus::Cancelled,
                json!({"status": "cancelled"}),
            ),
            (
                ExternalActionStatus::TimedOut,
                json!({"status": "timed_out"}),
            ),
            (
                ExternalActionStatus::Completed,
                json!({"status": "completed"}),
            ),
            (
                ExternalActionStatus::NeedsInput,
                json!({"status": "needs_input"}),
            ),
            (ExternalActionStatus::Failed, json!({"status": "failed"})),
        ] {
            assert_eq!(
                serde_json::to_value(status).expect("status serializes"),
                expected
            );
            assert_eq!(
                serde_json::from_value::<ExternalActionStatus>(expected)
                    .expect("status deserializes"),
                status
            );
        }
    }

    #[test]
    fn kinds_and_execution_use_snake_case_names() {
        for (kind, name) in [
            (ExternalActionKind::Exec, "exec"),
            (ExternalActionKind::Shell, "shell"),
            (ExternalActionKind::Turn, "turn"),
            (ExternalActionKind::ContinueTurn, "continue_turn"),
            (ExternalActionKind::BackgroundPrompt, "background_prompt"),
            (ExternalActionKind::WorkflowCheck, "workflow_check"),
            (ExternalActionKind::Compaction, "compaction"),
            (ExternalActionKind::AgentTurn, "agent_turn"),
            (ExternalActionKind::WorkflowRun, "workflow_run"),
            (ExternalActionKind::WorkflowStep, "workflow_step"),
            (
                ExternalActionKind::WorkItemPublication,
                "work_item_publication",
            ),
            (ExternalActionKind::WorkerReconciled, "worker_reconciled"),
            (ExternalActionKind::QueuedTurn, "queued_turn"),
            (ExternalActionKind::WorkflowMcpCall, "workflow_mcp_call"),
        ] {
            assert_eq!(
                serde_json::to_value(kind).expect("kind serializes"),
                Value::from(name)
            );
        }
        assert_eq!(
            serde_json::to_value(ExternalActionExecution::Terminal).expect("execution serializes"),
            Value::from("terminal")
        );
        assert_eq!(
            ExternalActionExecution::from(CommandExecution::Background),
            ExternalActionExecution::Background
        );
    }

    #[test]
    fn only_unsuccessful_exits_timeouts_and_failures_count_as_failed_commands() {
        assert!(
            ExternalActionStatus::Exited {
                exit_code: Some(2),
                success: false
            }
            .command_failed()
        );
        assert!(ExternalActionStatus::TimedOut.command_failed());
        assert!(ExternalActionStatus::Failed.command_failed());
        for status in [
            ExternalActionStatus::Exited {
                exit_code: Some(0),
                success: true,
            },
            ExternalActionStatus::Completed,
            ExternalActionStatus::Cancelled,
            ExternalActionStatus::NeedsInput,
            ExternalActionStatus::OutcomeUnknown,
        ] {
            assert!(!status.command_failed());
        }
    }
}
