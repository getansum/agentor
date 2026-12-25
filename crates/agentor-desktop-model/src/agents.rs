//! Background agents of the focused session. Inspection is an explicit snapshot.
use agentor_protocol::{SessionPhase, SessionView};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Props {
    pub agents: Vec<Agent>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub id: String,
    pub profile: String,
    pub phase: SessionPhase,
    pub inspection: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Inspect(String),
    Start { id: String, prompt: String },
    Cancel(String),
    Close(String),
}

impl Agent {
    pub fn status(&self) -> &'static str {
        match self.phase {
            SessionPhase::Idle => "Idle",
            SessionPhase::Running => "Running",
            SessionPhase::WaitingForAnswer(_) => "Waiting for answer",
            SessionPhase::AnswerRecorded(_) => "Answer recorded",
            SessionPhase::Failed => "Failed",
        }
    }

    pub fn can_start(&self) -> bool {
        matches!(self.phase, SessionPhase::Idle | SessionPhase::Failed)
    }

    pub fn start(&self, prompt: &str) -> Option<Event> {
        (self.can_start() && !prompt.trim().is_empty()).then(|| Event::Start {
            id: self.id.clone(),
            prompt: prompt.trim().into(),
        })
    }

    pub fn stop(&self) -> Event {
        if self.phase == SessionPhase::Running {
            Event::Cancel(self.id.clone())
        } else {
            Event::Close(self.id.clone())
        }
    }
}

/// What a worker is busy with, or what it said last.
pub fn inspection(view: &SessionView) -> String {
    let transcript = &view.transcript;
    if let SessionPhase::WaitingForAnswer(q) = &view.state.phase {
        format!("Question {}: {}", q.id.0, q.text)
    } else if let Some(tool) = &view.state.active_tool {
        format!("Tool: {}", tool.name)
    } else if !transcript.streaming_text().is_empty() {
        transcript.streaming_text().into()
    } else {
        transcript.last_reply().unwrap_or("No response yet.").into()
    }
}

pub fn example() -> Props {
    Props {
        agents: vec![
            Agent {
                id: "research".into(),
                profile: "reader".into(),
                phase: SessionPhase::Running,
                inspection: Some("Tool: grep".into()),
            },
            Agent {
                id: "review".into(),
                profile: "default".into(),
                phase: SessionPhase::Idle,
                inspection: None,
            },
        ],
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_target_only_the_selected_idle_agent() {
        let props = example();
        let running = &props.agents[0];
        assert_eq!(running.start("test"), None);
        assert_eq!(running.stop(), Event::Cancel("research".into()));
        let idle = &props.agents[1];
        assert_eq!(idle.start("  "), None);
        assert_eq!(
            idle.start(" Обзор "),
            Some(Event::Start {
                id: "review".into(),
                prompt: "Обзор".into()
            })
        );
        assert_eq!(idle.stop(), Event::Close("review".into()));
    }
}
