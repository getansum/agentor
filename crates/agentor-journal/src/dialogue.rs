use super::{Journal, SessionReadError, binding};
use agentor_protocol::DialogueMessage;
use agentor_storage::{
    DialogueCursor, DialoguePage, DialoguePageStart, DialogueProjection, SessionPayload,
    SessionStore, StorageError,
};
use agentor_workspace::WorkspaceRoot;
use std::path::Path;

/// A chronological window of the last saved dialogue, without live deltas.
#[derive(Debug)]
pub struct SavedDialoguePage {
    pub messages: Vec<DialogueMessage>,
    /// Pass this to the next page request. `None` means the start was reached.
    pub older: Option<DialogueCursor>,
    /// Visible message count in the saved generation, not including live deltas.
    pub total: usize,
}

impl SessionReadError {
    pub fn is_stale_dialogue_cursor(&self) -> bool {
        matches!(self, Self::Storage(StorageError::StaleDialogueCursor))
    }
}

impl Journal {
    pub fn dialogue_page(
        store: &SessionStore,
        path: &Path,
        root: &WorkspaceRoot,
        workspace: &str,
        number: i64,
        start: DialoguePageStart<'_>,
        limit: usize,
    ) -> Result<SavedDialoguePage, SessionReadError> {
        let root = binding(path, root);
        let page = store.projected_dialogue_page(
            workspace,
            number,
            root.as_os_str().as_encoded_bytes(),
            start,
            limit,
            |payload| Self::project_dialogue(payload, root),
        )?;
        decode_page(page)
    }

    pub fn preview_dialogue(
        store: &SessionStore,
        path: &Path,
        root: &WorkspaceRoot,
        workspace: &str,
        number: i64,
        limit: usize,
    ) -> Result<Option<SavedDialoguePage>, SessionReadError> {
        let root = binding(path, root);
        store
            .preview_dialogue_page(
                workspace,
                number,
                root.as_os_str().as_encoded_bytes(),
                limit,
                |queue, actions| {
                    let queued = crate::PendingInput::saved_work(queue.as_deref())
                        .map_err(|_| SessionReadError::InvalidSnapshot)?;
                    Ok(!queued && !Self::has_unresolved_saved_actions(actions)?)
                },
                |payload| Self::project_dialogue(payload, root),
            )?
            .map(decode_page)
            .transpose()
    }

    fn project_dialogue(
        payload: &SessionPayload,
        root: &Path,
    ) -> Result<DialogueProjection, SessionReadError> {
        let (session, checkpoint) = Self::restore_for_inspection(payload, root)?;
        let preview_eligible = checkpoint.is_none();
        let history = match checkpoint {
            Some(question) => session.history_at_question(&question.tool_call_id),
            None => session.history(),
        }
        .map_err(|_| SessionReadError::InvalidSnapshot)?;
        let rows = history
            .iter()
            .filter_map(super::visible_message)
            .map(|message| {
                serde_json::to_vec(&message).map_err(|_| SessionReadError::InvalidSnapshot)
            })
            .collect::<Result<_, _>>()?;
        Ok(DialogueProjection {
            rows,
            preview_eligible: Some(preview_eligible),
        })
    }
}

fn decode_page(page: DialoguePage) -> Result<SavedDialoguePage, SessionReadError> {
    Ok(SavedDialoguePage {
        messages: page
            .rows
            .iter()
            .map(|row| serde_json::from_slice(row).map_err(|_| SessionReadError::InvalidSnapshot))
            .collect::<Result<_, _>>()?,
        older: page.older,
        total: page.total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{QuestionCheckpoint, Snapshot, VERSION};
    use agentor_model::{AssistantMessage, Message, ToolCall, ToolResult};
    use agentor_protocol::{Question, QuestionAnswer, QuestionId};

    #[test]
    fn preview_rechecks_saved_work_and_checkpoint_after_cache_is_warm() {
        let dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(dir.path()).unwrap();
        let path = dir.path().join("sessions.sqlite");
        let reader = SessionStore::open(&path).unwrap();
        let mut writer = SessionStore::open(&path).unwrap();
        let entry = writer.create_session("catalog", "Session", None).unwrap();
        let preview =
            || Journal::preview_dialogue(&reader, &path, &root, "catalog", entry.number, 1);
        assert!(preview().unwrap().is_none());
        let mut snapshot = Snapshot {
            root: root.as_path().to_owned(),
            messages: vec![Message::User {
                content: "saved".into(),
            }],
            continuations: None,
            question: None::<QuestionCheckpoint>,
            last_question_id: None,
            goal: None,
            compaction: None,
        };
        let payload = |snapshot: &Snapshot<Vec<Message>, QuestionCheckpoint>| SessionPayload {
            version: VERSION,
            bytes: serde_json::to_vec(snapshot).unwrap(),
        };
        writer.save(&entry.id, &payload(&snapshot)).unwrap();
        assert_eq!(
            preview().unwrap().unwrap().messages,
            vec![DialogueMessage::User("saved".into())]
        );

        assert!(writer.pending_input(&entry.id).unwrap().is_none());
        let queued = br#"{"next":1,"messages":[{"id":1,"kind":"Next","text":"follow up"}]}"#;
        assert!(
            writer
                .replace_pending_input(&entry.id, None, queued)
                .unwrap()
        );
        assert!(preview().unwrap().is_none());
        let handoff =
            br#"{"next":1,"messages":[],"handoffs":[{"id":1,"kind":"Next","text":"claimed"}]}"#;
        assert!(
            writer
                .replace_pending_input(&entry.id, Some(queued), handoff)
                .unwrap()
        );
        assert!(preview().unwrap().is_none());
        assert!(
            writer
                .replace_pending_input(&entry.id, Some(handoff), br#"{"next":1,"messages":[]}"#)
                .unwrap()
        );
        assert!(preview().unwrap().is_some());

        let scope = Journal::operation_scope_at(&path, &entry.id, &root);
        let action = scope.begin_agent("worker", None).unwrap();
        assert!(preview().unwrap().is_none());
        action
            .finish(agentor_protocol::ExternalActionStatus::Completed)
            .unwrap();
        assert!(preview().unwrap().is_some());

        snapshot.messages.push(Message::Assistant(AssistantMessage {
            content: None,
            tool_calls: vec![ToolCall {
                id: "q".into(),
                name: "question".into(),
                arguments: Default::default(),
            }],
        }));
        let id = QuestionId(1);
        snapshot.last_question_id = Some(id);
        snapshot.question = Some(QuestionCheckpoint {
            tool_call_id: "q".into(),
            question: Question {
                id,
                text: "Confirm?".into(),
                options: vec![],
                multiple: false,
            },
            assignment_attached: None,
            skill_activation: None,
            answer: None,
        });
        writer.save(&entry.id, &payload(&snapshot)).unwrap();
        assert!(preview().unwrap().is_none());
        assert!(preview().unwrap().is_none());
        snapshot.question.as_mut().unwrap().answer =
            Some(QuestionAnswer::Text("Yes".into()).into());
        writer.save(&entry.id, &payload(&snapshot)).unwrap();
        assert!(preview().unwrap().is_none());
        assert_eq!(
            Journal::dialogue_page(
                &reader,
                &path,
                &root,
                "catalog",
                entry.number,
                DialoguePageStart::Latest,
                1
            )
            .unwrap()
            .total,
            1
        );

        snapshot.question = None;
        snapshot.messages.pop();
        writer.save(&entry.id, &payload(&snapshot)).unwrap();
        assert!(preview().unwrap().is_some());
    }

    #[test]
    fn saved_dialogue_matches_visible_history_and_checks_binding() {
        let dir = tempfile::tempdir().unwrap();
        let wrong_dir = tempfile::tempdir().unwrap();
        let root = WorkspaceRoot::new(dir.path()).unwrap();
        let wrong_root = WorkspaceRoot::new(wrong_dir.path()).unwrap();
        let path = dir.path().join("sessions.sqlite");
        let mut store = SessionStore::open(&path).unwrap();
        let entry = store.create_session("catalog", "Session", None).unwrap();
        let mut expected = Vec::new();
        let mut messages = Vec::new();
        for i in 0..300 {
            let user = format!("User №{i}");
            let agent = format!("Agent №{i}");
            expected.push(DialogueMessage::User(user.clone()));
            expected.push(DialogueMessage::Agent(agent.clone()));
            messages.extend([
                Message::User { content: user },
                Message::Assistant(AssistantMessage {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: format!("tool-{i}"),
                        name: "test".into(),
                        arguments: Default::default(),
                    }],
                }),
                Message::Tool(ToolResult {
                    tool_call_id: format!("tool-{i}"),
                    content: "Not part of the dialogue".into(),
                    images: vec![],
                }),
                Message::Assistant(AssistantMessage {
                    content: Some(agent),
                    tool_calls: vec![],
                }),
            ]);
        }
        let snapshot = Snapshot {
            root: root.as_path().to_owned(),
            messages,
            continuations: None,
            question: None::<QuestionCheckpoint>,
            last_question_id: None,
            goal: None,
            compaction: None,
        };
        let payload = SessionPayload {
            version: VERSION,
            bytes: serde_json::to_vec(&snapshot).unwrap(),
        };
        store.save(&entry.id, &payload).unwrap();
        let read = |root: &WorkspaceRoot, start: DialoguePageStart<'_>| {
            Journal::dialogue_page(&store, &path, root, "catalog", entry.number, start, 115)
        };
        assert!(matches!(
            read(&wrong_root, DialoguePageStart::Latest),
            Err(SessionReadError::WorkspaceMismatch)
        ));
        let page = read(&root, DialoguePageStart::Latest).unwrap();
        assert_eq!(page.total, expected.len());
        assert_eq!(page.messages, expected[485..]);
        let mut all = vec![page.messages];
        let mut older = page.older;
        assert!(
            read(
                &wrong_root,
                DialoguePageStart::Older(older.as_ref().unwrap())
            )
            .unwrap_err()
            .is_stale_dialogue_cursor()
        );
        while let Some(cursor) = older {
            let page = read(&root, DialoguePageStart::Older(&cursor)).unwrap();
            all.push(page.messages);
            older = page.older;
        }
        assert_eq!(
            all.into_iter().rev().flatten().collect::<Vec<_>>(),
            expected
        );
        let page = read(&root, DialoguePageStart::Before(161)).unwrap();
        assert_eq!(page.messages, expected[46..161]);
        assert_eq!(
            SessionStore::load_existing(&path, &entry.id).unwrap(),
            Some(payload)
        );
    }
}
