//! What a client shows of a conversation: a pure function of its records.
//!
//! A live session and a reopened one read the same records, so they show the
//! same transcript. An entry is identified by the position of the record that
//! opened it; nothing depends on indexes of messages or on arrival times.

use std::{collections::HashMap, sync::Arc};

use crate::{
    AttemptId, ContextPayload, DialogueMessage, DialoguePayload, EffectPayload,
    ExternalActionExecution, ExternalActionStatus, ImageRef, ModelPayload, Payload, Question,
    Record, RecordSeq, ToolResultContent, ToolSummary, ToolsPayload, TurnPayload,
};

/// One entry of a transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptEntry {
    /// The record that opened the entry: its stable identity.
    pub seq: RecordSeq,
    /// The latest record that changed it. A fork at this position keeps the
    /// entry whole.
    pub last: RecordSeq,
    pub item: TranscriptItem,
}

#[derive(Clone, Debug, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "an entry is shared through an Arc, never moved by value"
)]
pub enum TranscriptItem {
    User {
        text: String,
        images: Vec<ImageRef>,
    },
    Agent {
        text: String,
        state: TextState,
        /// This branch keeps a replacement written by the user, not the model.
        edited_by_user: bool,
    },
    /// The provider's reasoning, for display only.
    Reasoning {
        text: String,
        running: bool,
    },
    Tool(ToolEntry),
    /// A summary took the place of the older history in the model's requests.
    Compacted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextState {
    Streaming,
    /// The step finished, or the branch contains a saved user edit.
    Complete,
    /// The step ended without being accepted: the text is not in the history.
    Partial,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolEntry {
    pub call_id: String,
    pub name: String,
    /// The call's arguments as a JSON object.
    pub arguments: serde_json::Value,
    pub status: ToolStatus,
    pub result: Option<ToolOutput>,
    /// How the background process this call launched ended, if recorded.
    pub process: Option<ExternalActionStatus>,
}

impl ToolEntry {
    /// The result as text; empty until there is one.
    pub fn output(&self) -> &str {
        self.result.as_ref().map_or("", |result| &result.text)
    }

    pub fn diff(&self) -> Option<&str> {
        self.result.as_ref()?.diff.as_deref()
    }

    pub fn summary(&self) -> Option<&ToolSummary> {
        self.result.as_ref()?.summary.as_ref()
    }

    pub fn images(&self) -> &[ImageRef] {
        self.result.as_ref().map_or(&[], |result| &result.images)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Done,
    Failed,
    /// The turn ended before the call returned.
    Stopped,
    /// The records end without a result and no turn is running.
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub diff: Option<String>,
    pub summary: Option<ToolSummary>,
    pub images: Vec<ImageRef>,
    pub duration_ms: Option<u64>,
}

/// The transcript of one conversation. Cloning shares the entries.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Transcript {
    entries: Arc<Vec<Arc<TranscriptEntry>>>,
    head: RecordSeq,
    question: Option<Question>,
    /// Where the running model step writes its text.
    text: Option<usize>,
    reasoning: Option<usize>,
    /// Tool entries by the background attempt their call launched.
    processes: HashMap<AttemptId, usize>,
}

impl Transcript {
    /// The transcript of a conversation nobody has open: what its records
    /// leave unfinished has no known outcome.
    pub fn saved<'a>(records: impl IntoIterator<Item = &'a Record>) -> Self {
        let mut transcript = Self::default();
        for record in records {
            transcript.apply(record);
        }
        transcript.settle(ToolStatus::Unknown);
        transcript
    }

    /// The transcript of a session whose instance was opened after the record
    /// `opened_at`. What was left unfinished before has no known outcome,
    /// unless its turn waits for the operator; what follows is running.
    pub fn opened<'a>(records: impl IntoIterator<Item = &'a Record>, opened_at: RecordSeq) -> Self {
        let mut transcript = Self::default();
        let mut records = records.into_iter().peekable();
        while let Some(record) = records.next_if(|record| record.session.seq <= opened_at) {
            transcript.apply(record);
        }
        transcript.abandon();
        for record in records {
            transcript.apply(record);
        }
        transcript
    }

    pub fn entries(&self) -> &[Arc<TranscriptEntry>] {
        &self.entries
    }

    /// The position of the last applied record.
    pub fn head(&self) -> RecordSeq {
        self.head
    }

    /// The question that waits for an answer or for the turn to continue.
    pub fn question(&self) -> Option<&Question> {
        self.question.as_ref()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether both hold the same version of the entries.
    pub fn same_entries(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.entries, &other.entries)
    }

    /// The accepted dialogue without tools, reasoning and unfinished text.
    pub fn messages(&self) -> Vec<DialogueMessage> {
        self.entries
            .iter()
            .filter_map(|entry| match &entry.item {
                TranscriptItem::User { text, images } if images.is_empty() => {
                    Some(DialogueMessage::User(text.clone()))
                }
                TranscriptItem::User { text, images } => Some(DialogueMessage::UserMedia {
                    text: text.clone(),
                    images: images.clone(),
                }),
                TranscriptItem::Agent {
                    text,
                    state: TextState::Complete,
                    ..
                } => Some(DialogueMessage::Agent(text.clone())),
                _ => None,
            })
            .collect()
    }

    /// The entry the model is writing its text to.
    pub fn streaming(&self) -> Option<&TranscriptEntry> {
        self.entries.get(self.text?).map(|entry| &**entry)
    }

    /// The text of the step the model is writing; empty between steps.
    pub fn streaming_text(&self) -> &str {
        match self.streaming().map(|entry| &entry.item) {
            Some(TranscriptItem::Agent { text, .. }) => text,
            _ => "",
        }
    }

    /// The latest accepted reply of the model.
    pub fn last_reply(&self) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.item {
                TranscriptItem::Agent {
                    text,
                    state: TextState::Complete,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
    }

    /// Adds the next record. A record at or before the head is ignored, so a
    /// batch may overlap what was already read.
    pub fn apply(&mut self, record: &Record) {
        let seq = record.session.seq;
        if seq <= self.head {
            return;
        }
        self.head = seq;
        match &record.payload {
            Payload::Turn(turn) => self.turn(turn),
            Payload::Dialogue(dialogue) => self.dialogue(seq, dialogue),
            Payload::Model(model) => self.model(seq, model),
            Payload::Tools(tools) => self.tool(seq, tools),
            Payload::Context(ContextPayload::CompactionInstalled(_)) => {
                self.push(seq, TranscriptItem::Compacted);
            }
            Payload::Effect(effect) => self.effect(seq, effect),
            _ => {}
        }
    }

    fn turn(&mut self, turn: &TurnPayload) {
        match turn {
            TurnPayload::Started(_) => self.abandon(),
            TurnPayload::Ended(ended) => {
                if ended.outcome == crate::TurnOutcome::WaitingForInput {
                    self.close_step(TextState::Partial);
                } else {
                    self.question = None;
                    self.settle(ToolStatus::Stopped);
                }
            }
        }
    }

    fn dialogue(&mut self, seq: RecordSeq, dialogue: &DialoguePayload) {
        match dialogue {
            DialoguePayload::UserMessage(message) => {
                self.user(seq, &message.text, &message.images);
            }
            DialoguePayload::SteeringAdmitted(message) => {
                self.user(seq, &message.text, &message.images);
            }
            DialoguePayload::ReplyEdited(reply) => {
                self.close_step(TextState::Partial);
                self.question = None;
                self.push(
                    seq,
                    TranscriptItem::Agent {
                        text: reply.text.clone(),
                        state: TextState::Complete,
                        edited_by_user: true,
                    },
                );
            }
            DialoguePayload::QuestionAsked(asked) => {
                self.question = Some(asked.question.clone());
            }
            DialoguePayload::QuestionAnswered(_) | DialoguePayload::QuestionDismissed => {
                self.question = None;
            }
        }
    }

    fn user(&mut self, seq: RecordSeq, text: &str, images: &[ImageRef]) {
        self.close_step(TextState::Partial);
        self.push(
            seq,
            TranscriptItem::User {
                text: text.to_owned(),
                images: images.to_vec(),
            },
        );
    }

    fn model(&mut self, seq: RecordSeq, model: &ModelPayload) {
        match model {
            // A step that is asked for again starts over; what the previous
            // request wrote was never accepted.
            ModelPayload::StepStarted(_) => self.close_step(TextState::Partial),
            ModelPayload::TextDelta(delta) => {
                self.finish_reasoning();
                let index = self.text.unwrap_or_else(|| {
                    let index = self.push(
                        seq,
                        TranscriptItem::Agent {
                            text: String::new(),
                            state: TextState::Streaming,
                            edited_by_user: false,
                        },
                    );
                    self.text = Some(index);
                    index
                });
                self.change(index, seq, |item| {
                    if let TranscriptItem::Agent { text, .. } = item {
                        text.push_str(&delta.text);
                    }
                });
            }
            ModelPayload::ReasoningDelta(delta) => {
                let index = self.reasoning.unwrap_or_else(|| {
                    let index = self.push(
                        seq,
                        TranscriptItem::Reasoning {
                            text: String::new(),
                            running: true,
                        },
                    );
                    self.reasoning = Some(index);
                    index
                });
                self.change(index, seq, |item| {
                    if let TranscriptItem::Reasoning { text, .. } = item {
                        text.push_str(&delta.text);
                    }
                });
            }
            ModelPayload::StepCompleted(step) => {
                self.finish_reasoning();
                match (self.text.take(), &step.text) {
                    (Some(index), accepted) => self.change(index, seq, |item| {
                        if let TranscriptItem::Agent { text, state, .. } = item {
                            if let Some(accepted) = accepted {
                                text.clone_from(accepted);
                            }
                            *state = TextState::Complete;
                        }
                    }),
                    // A blank reply next to tool calls is noise, not a reply.
                    (None, Some(text)) if !text.trim().is_empty() => {
                        self.push(
                            seq,
                            TranscriptItem::Agent {
                                text: text.clone(),
                                state: TextState::Complete,
                                edited_by_user: false,
                            },
                        );
                    }
                    (None, _) => {}
                }
            }
        }
    }

    fn tool(&mut self, seq: RecordSeq, tools: &ToolsPayload) {
        match tools {
            ToolsPayload::Call(call) => {
                self.push(
                    seq,
                    TranscriptItem::Tool(ToolEntry {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        status: ToolStatus::Running,
                        result: None,
                        process: None,
                    }),
                );
            }
            ToolsPayload::Result(result) => {
                // A model may reuse an ID in a later turn: the result belongs
                // to the latest call that has none.
                let Some(index) = self.call(&result.call_id, |tool| tool.result.is_none()) else {
                    return;
                };
                let text = match &result.content {
                    ToolResultContent::Text { text }
                    | ToolResultContent::TextWithObject { text, .. } => text.clone(),
                    ToolResultContent::Object { .. } => String::new(),
                };
                self.change_tool(index, seq, |tool| {
                    tool.status = if result.ok {
                        ToolStatus::Done
                    } else {
                        ToolStatus::Failed
                    };
                    tool.result = Some(ToolOutput {
                        text,
                        diff: result.diff.clone(),
                        summary: result.summary.clone(),
                        images: result.images.clone(),
                        duration_ms: result.duration_ms,
                    });
                });
            }
        }
    }

    fn effect(&mut self, seq: RecordSeq, effect: &EffectPayload) {
        match effect {
            EffectPayload::Started(started)
                if started.execution != ExternalActionExecution::Foreground =>
            {
                if let Some(index) = started
                    .tool_call
                    .as_deref()
                    .and_then(|id| self.call(id, |tool| tool.process.is_none()))
                {
                    self.processes.insert(started.attempt.clone(), index);
                }
            }
            EffectPayload::Finished(finished) => {
                if let Some(index) = self.processes.remove(&finished.attempt) {
                    self.change_tool(index, seq, |tool| {
                        tool.process = Some(finished.status);
                    });
                }
            }
            _ => {}
        }
    }

    fn call(&self, id: &str, matches: impl Fn(&ToolEntry) -> bool) -> Option<usize> {
        self.entries.iter().rposition(|entry| {
            matches!(&entry.item, TranscriptItem::Tool(tool) if tool.call_id == id && matches(tool))
        })
    }

    /// The process that wrote the entries so far is gone, or its turn would
    /// have ended: what it left open has no known outcome. A turn that waits
    /// for the operator is not abandoned.
    fn abandon(&mut self) {
        if self.question.is_none() {
            self.settle(ToolStatus::Unknown);
        }
    }

    /// Nothing is running any more: open calls get `status`.
    fn settle(&mut self, status: ToolStatus) {
        self.close_step(TextState::Partial);
        for index in 0..self.entries.len() {
            if matches!(&self.entries[index].item, TranscriptItem::Tool(tool) if tool.status == ToolStatus::Running)
            {
                let last = self.entries[index].last;
                self.change_tool(index, last, |tool| tool.status = status);
            }
        }
    }

    fn close_step(&mut self, unfinished: TextState) {
        self.finish_reasoning();
        if let Some(index) = self.text.take() {
            let last = self.entries[index].last;
            self.change(index, last, |item| {
                if let TranscriptItem::Agent { state, .. } = item {
                    *state = unfinished;
                }
            });
        }
    }

    fn finish_reasoning(&mut self) {
        if let Some(index) = self.reasoning.take() {
            let last = self.entries[index].last;
            self.change(index, last, |item| {
                if let TranscriptItem::Reasoning { running, .. } = item {
                    *running = false;
                }
            });
        }
    }

    fn push(&mut self, seq: RecordSeq, item: TranscriptItem) -> usize {
        let entries = Arc::make_mut(&mut self.entries);
        entries.push(Arc::new(TranscriptEntry {
            seq,
            last: seq,
            item,
        }));
        entries.len() - 1
    }

    fn change(&mut self, index: usize, seq: RecordSeq, change: impl FnOnce(&mut TranscriptItem)) {
        let entry = Arc::make_mut(&mut Arc::make_mut(&mut self.entries)[index]);
        entry.last = seq;
        change(&mut entry.item);
    }

    fn change_tool(&mut self, index: usize, seq: RecordSeq, change: impl FnOnce(&mut ToolEntry)) {
        self.change(index, seq, |item| {
            if let TranscriptItem::Tool(tool) = item {
                change(tool);
            }
        });
    }
}

#[cfg(test)]
#[path = "transcript_tests.rs"]
mod tests;
