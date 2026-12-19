//! Background tasks in reverse submission order, including terminal states.
use agentor_protocol::{SessionSnapshot, TaskIdentity, TaskProjection, TaskState, TaskType};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Props {
    pub tasks: Vec<TaskProjection>,
}

impl From<&SessionSnapshot> for Props {
    fn from(snapshot: &SessionSnapshot) -> Self {
        Self {
            tasks: snapshot
                .tasks
                .iter()
                .rev()
                .filter(|task| task.id.task_type != TaskType::Turn)
                .copied()
                .collect(),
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
        let props = Props::from(&snapshot);
        assert_eq!(props.tasks.len(), 4);
        assert_eq!(props.tasks[0], other);
        assert_eq!(props.tasks[1], snapshot.tasks[2]);
        assert_eq!(props.tasks[2], snapshot.tasks[1]);
        assert_eq!(props.tasks[3], snapshot.tasks[0]);
        assert_ne!(title(props.tasks[3].id), title(other.id));
        snapshot.tasks = vec![turn];
        assert_eq!(Props::from(&snapshot), Props::default());
        snapshot.tasks.clear();
        assert_eq!(Props::from(&snapshot), Props::default());
    }
}
