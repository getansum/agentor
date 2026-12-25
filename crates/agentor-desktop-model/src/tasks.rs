//! Background tasks in reverse submission order, including terminal states.
use agentor_protocol::{SessionState, TaskIdentity, TaskProjection, TaskState, TaskType};
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Props {
    pub tasks: Vec<TaskProjection>,
    labels: HashMap<TaskIdentity, String>,
}

impl Props {
    pub fn new(
        state: &SessionState,
        mut label: impl FnMut(TaskIdentity) -> Option<String>,
    ) -> Self {
        let tasks: Vec<_> = state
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
        TaskType::Process => "Background command",
        TaskType::Wakeup => "Wakeup",
        TaskType::Prompt => "Prompt",
        TaskType::WorkflowCheck => "Workflow check",
        TaskType::Compaction => "Compaction",
        TaskType::Turn => "Turn",
        TaskType::Agent => "Agent",
    };
    kind.into()
}

pub fn example() -> Props {
    let mut props = Props::default();
    let mut add = |task_type, local_number, status, label: Option<&str>| {
        let id = TaskIdentity {
            service: 1,
            task_type,
            local_number,
        };
        props.tasks.push(TaskProjection { id, status });
        if let Some(label) = label {
            props.labels.insert(id, label.into());
        }
    };
    add(TaskType::WorkflowCheck, 1, TaskState::Failed, None);
    add(TaskType::Agent, 1, TaskState::Completed, None);
    add(
        TaskType::Wakeup,
        2,
        TaskState::Running,
        Some("Monitor #1 · test result:"),
    );
    add(
        TaskType::Wakeup,
        1,
        TaskState::Running,
        Some("Timer 60s · Check CI"),
    );
    add(
        TaskType::Process,
        1,
        TaskState::Running,
        Some("cargo test -p agentor-desktop"),
    );
    props
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_protocol::SessionPhase;

    #[test]
    fn newest_first_across_types_and_services() {
        let fixture = example();
        let mut state = crate::fixtures::state(SessionPhase::Idle);
        state.tasks = fixture.tasks;
        let mut other = state.tasks[0];
        other.id.service = 2;
        state.tasks.push(other);
        let expected: Vec<_> = state.tasks.iter().rev().copied().collect();
        let mut turn = other;
        turn.id.task_type = TaskType::Turn;
        state.tasks.push(turn);
        let monitor = state.tasks[2].id;
        let timer = state.tasks[3].id;
        let process = state.tasks[4].id;
        let props = Props::new(&state, |id| {
            if id == process {
                Some(" cargo\n test ".into())
            } else if id.task_type == TaskType::Wakeup {
                fixture.labels.get(&id).cloned()
            } else {
                Some("  ".into())
            }
        });
        assert_eq!(props.tasks, expected);
        assert_eq!(title(timer), "Wakeup");
        assert_eq!(props.title(timer), "Timer 60s · Check CI");
        assert_eq!(props.title(monitor), "Monitor #1 · test result:");
        assert_eq!(props.title(process), "cargo test");
        assert_eq!(props.title(other.id), title(other.id));
        assert_eq!(props.title(other.id), "Workflow check");
        assert_ne!(props.tasks.last().unwrap().id, other.id);
        state.tasks = vec![turn];
        assert_eq!(
            Props::new(&state, |_| panic!("turn is not shown")),
            Props::default()
        );
        state.tasks.clear();
        assert_eq!(Props::new(&state, |_| None), Props::default());
    }
}
