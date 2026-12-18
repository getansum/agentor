//! Recent calls from this window. Snapshots supply current activity independently.
use agentor_protocol::{ActiveTool, SessionEventKind};
use std::collections::VecDeque;

#[derive(Default, Clone)]
pub struct Activity {
    pub recent: VecDeque<String>,
    pub active: Option<ActiveTool>,
}
impl Activity {
    pub fn record(&mut self, event: SessionEventKind) {
        match event {
            SessionEventKind::ToolStarted(tool) => self.active = Some(tool),
            SessionEventKind::ToolFinished { id, ok } => {
                let name = self
                    .active
                    .take_if(|tool| tool.id == id)
                    .map_or(id, |tool| tool.name);
                self.recent.push_front(format!(
                    "{} · {name}",
                    if ok { "Completed" } else { "Failed" }
                ));
                self.recent.truncate(50);
            }
            _ => {}
        }
    }
}
#[test]
fn unmatched_end_does_not_finish_the_active_tool() {
    let mut data = Activity::default();
    data.record(SessionEventKind::ToolStarted(ActiveTool {
        id: "a".into(),
        name: "read".into(),
    }));
    data.record(SessionEventKind::ToolFinished {
        id: "b".into(),
        ok: false,
    });
    assert_eq!(data.recent[0], "Failed · b");
    data.record(SessionEventKind::ToolFinished {
        id: "a".into(),
        ok: true,
    });
    assert_eq!(data.recent[0], "Completed · read");
    assert!(data.active.is_none());
}
