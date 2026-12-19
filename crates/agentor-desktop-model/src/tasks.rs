//! Background tasks in reverse submission order, including terminal states.
use agentor_protocol::{SessionSnapshot, TaskIdentity, TaskProjection, TaskState, TaskType};
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Props {
    pub tasks: Vec<TaskProjection>,
    labels: HashMap<TaskIdentity, String>,
}

impl Props {
    pub fn from_snapshot(
        snapshot: &SessionSnapshot,
        mut label: impl FnMut(TaskIdentity) -> Option<String>,
    ) -> Self {
        let tasks: Vec<_> = snapshot
            .tasks
            .iter()
            .rev()
            .filter(|task| task.id.task_type != TaskType::Turn)
            .copied()
            .collect();
        let labels = tasks
            .iter()
            .filter_map(|task| {
                let text = label(task.id)?
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                (!text.is_empty()).then_some((task.id, text))
            })
            .collect();
        Self { tasks, labels }
    }

    pub fn title(&self, id: TaskIdentity) -> String {
        self.labels.get(&id).cloned().unwrap_or_else(|| title(id))
    }
}

pub fn title(id: TaskIdentity) -> String {
    let kind = match id.task_type {
        TaskType::Process => "Process",
        TaskType::Prompt => "Prompt",
        TaskType::WorkflowCheck => "Workflow check",
        TaskType::Compaction => "Compaction",
        TaskType::Turn => "Turn",
        TaskType::Agent => "Agent",
    };
    format!("{kind} #{} · service {}", id.local_number, id.service)
}

pub fn example() -> Props {
    Props {
        tasks: [
            (TaskType::WorkflowCheck, TaskState::Failed),
            (TaskType::Agent, TaskState::Completed),
            (TaskType::Process, TaskState::Running),
        ]
        .into_iter()
        .map(|(task_type, status)| TaskProjection {
            id: TaskIdentity {
                service: 1,
                task_type,
                local_number: 1,
            },
            status,
        })
        .collect(),
        labels: [(
            TaskIdentity {
                service: 1,
                task_type: TaskType::Process,
                local_number: 1,
            },
            "cargo test -p agentor-desktop".into(),
        )]
        .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_protocol::{SessionInstanceId, SessionPhase};

    #[test]
    fn newest_first_across_types_and_services() {
        let mut snapshot = SessionSnapshot {
            instance_id: SessionInstanceId(1),
            session_id: None,
            agent_id: None,
            tasks: example().tasks,
            active_command: None,
            queued_commands: vec![],
            revision: 1,
            phase: SessionPhase::Idle,
            messages: Default::default(),
            partial_answer: String::new(),
            active_tool: None,
        };
        let mut other = snapshot.tasks[0];
        other.id.service = 2;
        snapshot.tasks.push(other);
        let mut turn = other;
        turn.id.task_type = TaskType::Turn;
        snapshot.tasks.push(turn);
        let process = snapshot.tasks[2].id;
        let props = Props::from_snapshot(&snapshot, |id| {
            if id == process {
                Some(" cargo\n test ".into())
            } else {
                Some("  ".into())
            }
        });
        assert_eq!(props.tasks.len(), 4);
        assert_eq!(props.tasks[0], other);
        assert_eq!(props.tasks[1], snapshot.tasks[2]);
        assert_eq!(props.tasks[2], snapshot.tasks[1]);
        assert_eq!(props.tasks[3], snapshot.tasks[0]);
        assert_eq!(props.title(process), "cargo test");
        assert_eq!(props.title(other.id), title(other.id));
        assert_ne!(props.title(props.tasks[3].id), props.title(other.id));
        snapshot.tasks = vec![turn];
        assert_eq!(
            Props::from_snapshot(&snapshot, |_| panic!("turn is not shown")),
            Props::default()
        );
        snapshot.tasks.clear();
        assert_eq!(Props::from_snapshot(&snapshot, |_| None), Props::default());
    }
}
