//! Background tasks in submission order, including terminal states.
use agentor_protocol::{SessionSnapshot, TaskIdentity, TaskProjection, TaskState, TaskType};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Props {
    pub tasks: Vec<TaskProjection>,
}

impl From<&SessionSnapshot> for Props {
    fn from(snapshot: &SessionSnapshot) -> Self {
        Self {
            tasks: snapshot.tasks.clone(),
        }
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_protocol::{SessionInstanceId, SessionPhase};

    #[test]
    fn snapshot_preserves_order_and_distinguishes_services() {
        let mut snapshot = SessionSnapshot {
            instance_id: SessionInstanceId(1),
            session_id: None,
            agent_id: None,
            tasks: example().tasks,
            active_command: None,
            queued_commands: vec![],
            revision: 1,
            phase: SessionPhase::Idle,
            messages: vec![],
            partial_answer: String::new(),
            active_tool: None,
        };
        let mut other = snapshot.tasks[0];
        other.id.service = 2;
        snapshot.tasks.push(other);
        let props = Props::from(&snapshot);
        assert_eq!(props.tasks, snapshot.tasks);
        assert_ne!(title(props.tasks[0].id), title(other.id));
        snapshot.tasks.clear();
        assert_eq!(Props::from(&snapshot), Props::default());
    }
}
