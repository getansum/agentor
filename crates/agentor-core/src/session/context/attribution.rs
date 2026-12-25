//! Attribute the existing required JSON estimate, not the provider's wire format.
use super::{ContextInputEstimate, Goal, GoalStatus, Message, ModelRequest};
use std::io::{self, Write};

/// UTF-8 offsets recorded as the instruction blocks are appended, never parsed from text.
pub(in crate::session) struct Layout {
    pub project_start: usize,
    pub base_end: usize,
    pub scoped_start: usize,
    pub environment_start: usize,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Parts {
    pub system: u64,
    pub project: u64,
    pub team: u64,
    pub control: u64,
    pub descriptions: u64,
    pub schemas: u64,
    pub goal: u64,
    pub current: u64,
    pub results: u64,
    pub other: u64,
}

// Avoid allocating a second copy of potentially large tool output for tracing.
#[derive(Default)]
struct Size(u64);

impl Write for Size {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn bytes(value: &(impl serde::Serialize + ?Sized)) -> Option<u64> {
    let mut size = Size::default();
    serde_json::to_writer(&mut size, value).ok()?;
    Some(size.0)
}

impl Layout {
    pub(in crate::session) fn measure(
        self,
        request: &ModelRequest,
        goal: Option<&Goal>,
        late_goal: bool,
        // The trailing status message, still separate, and its team part.
        status: Option<(&Message, &str)>,
        estimate: ContextInputEstimate,
        current_len: usize,
    ) -> Option<Parts> {
        let instructions = request.instructions.as_deref().unwrap_or_default();
        // String delimiters belong to the envelope, not to each fragment.
        let fragment = |start, end| bytes(instructions.get(start..end)?)?.checked_sub(2);
        let mut parts = Parts {
            system: fragment(0, self.project_start)?,
            project: fragment(self.project_start, self.base_end)?
                + fragment(self.scoped_start, self.environment_start)?,
            control: fragment(self.base_end, self.scoped_start)?
                + fragment(self.environment_start, instructions.len())?,
            ..Parts::default()
        };
        for tool in &request.tools {
            if let Some(description) = &tool.description {
                parts.descriptions += bytes(description)? - 2;
            }
            parts.schemas += bytes(&tool.parameters)?;
        }
        let mut end = request.messages.len();
        if let Some((message, team)) = status {
            parts.team = bytes(team)?.checked_sub(2)?;
            parts.control += bytes(message)?.checked_sub(parts.team)?;
            end = end.checked_sub(1)?;
        }
        if goal.is_some_and(|goal| goal.status() == GoalStatus::Active) {
            let message = if late_goal {
                request.messages.iter().rev().find(|message| matches!(message, Message::System { content } if content.starts_with("Current user goal:\n")))?
            } else {
                request.messages.first()?
            };
            parts.goal = bytes(message)?;
        }
        // A wakeup has no new user message. Use the assembled turn boundary.
        let current = request.messages.get(end.checked_sub(current_len)?..end)?;
        for message in current {
            if matches!(message, Message::Tool(_)) {
                parts.results += bytes(message)?;
            } else {
                parts.current += bytes(message)?;
            }
        }
        parts.other = estimate.required_json_bytes.checked_sub(
            parts.system
                + parts.project
                + parts.team
                + parts.control
                + parts.descriptions
                + parts.schemas
                + parts.goal
                + parts.current
                + parts.results,
        )?;
        Some(parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::context::build_request;
    use agentor_model::{ToolDefinition, ToolResult};

    #[test]
    fn segments_include_escaped_content_and_only_current_results() {
        let mut request = crate::Session::new(
            "test".into(),
            "Я\nP!ST?".into(),
            vec![ToolDefinition {
                name: "tool".into(),
                description: Some("\"".into()),
                parameters: Default::default(),
            }],
        )
        .request;
        let user = Message::User {
            content: "private".into(),
        };
        let result = Message::Tool(ToolResult {
            tool_call_id: "id".into(),
            content: "value".into(),
            images: vec![],
        });
        request.messages = vec![user.clone(), result.clone(), user.clone(), result.clone()];
        let (assembled, report) =
            build_request(&request, None, None, None, &["note".into()]).unwrap();
        let estimate = report.estimate.unwrap();
        assert!(
            estimate.optional_context_json_bytes > 0 && estimate.selected_history_json_bytes > 0
        );
        let layout = Layout {
            project_start: 3,
            base_end: 4,
            scoped_start: 5,
            environment_start: 6,
        };
        let p = layout
            .measure(&assembled, None, false, None, estimate, 2)
            .unwrap();
        assert_eq!((p.system, p.project, p.control, p.team), (4, 2, 3, 0));
        assert_eq!((p.descriptions, p.schemas, p.goal), (2, 2, 0));
        assert_eq!(p.results, serde_json::to_vec(&result).unwrap().len() as u64);
        assert_eq!(p.current, serde_json::to_vec(&user).unwrap().len() as u64);
        assert_eq!(
            p.other + p.results + p.current + 13,
            estimate.required_json_bytes
        );
    }
}
