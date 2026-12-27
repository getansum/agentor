//! A rewind copies dialogue data only, not the source conversation's execution.

use std::collections::{HashMap, HashSet};

use agentor_protocol::{
    AttemptId, DialoguePayload, FinishReason, ModelPayload, Payload, QuestionId, Record, RecordSeq,
    ReplyEdited, TextState, ToolsPayload, Transcript, TranscriptItem, TurnOutcome, TurnPayload,
};

use crate::{CatalogError, TapeEntry};

pub(crate) enum Cut {
    Before,
    Through,
    Edit(ReplyEdited),
}

pub(crate) fn prefix(
    records: &[Record],
    anchor: RecordSeq,
    cut: Cut,
) -> Result<Vec<TapeEntry>, CatalogError> {
    let through = matches!(&cut, Cut::Through);
    let transcript = Transcript::saved(records);
    let message = transcript
        .entries()
        .iter()
        .find(|entry| {
            entry.seq == anchor
                && matches!(
                    &entry.item,
                    TranscriptItem::User { .. }
                        | TranscriptItem::Agent {
                            state: TextState::Complete,
                            ..
                        }
                )
        })
        .ok_or(CatalogError::NotAMessage(anchor))?;
    if matches!(&cut, Cut::Edit(_)) && !matches!(&message.item, TranscriptItem::Agent { .. }) {
        return Err(CatalogError::NotAMessage(anchor));
    }
    let position = |seq| records.binary_search_by_key(&seq, |record| record.session.seq);
    let opening = position(anchor).map_err(|_| CatalogError::NotAMessage(anchor))?;
    let end = if through {
        let completion = position(message.last).map_err(|_| CatalogError::NotAMessage(anchor))?;
        let after = completion + 1;
        if matches!(&records[completion].payload, Payload::Model(ModelPayload::StepCompleted(step))
            if step.finish_reason == FinishReason::ToolCalls)
        {
            // A visible assistant reply may open a tool batch. Its results
            // belong to the same step, but a question/turn cannot be crossed
            // to gather missing results from later user input.
            after
                + records[after..]
                    .iter()
                    .take_while(|record| !ends_anchor_batch(&record.payload))
                    .count()
        } else {
            after
        }
    } else {
        opening
    };
    let accepted_text: HashMap<_, _> = transcript
        .entries()
        .iter()
        .filter_map(|entry| match &entry.item {
            TranscriptItem::Agent {
                text,
                state: TextState::Complete,
                edited_by_user: false,
            } => Some((entry.last, text)),
            _ => None,
        })
        .collect();
    let mut copy = Prefix::default();
    for record in &records[..end] {
        copy.apply(record, &accepted_text)?;
    }
    if matches!(
        &records[opening].payload,
        Payload::Dialogue(DialoguePayload::SteeringAdmitted(_))
    ) && !through
    {
        // Exclusive cuts must validate steering's boundary too, not silently
        // skip a steering record that interrupted a request or a tool batch.
        copy.check_steering(anchor)?;
    }
    copy.settle_batch()?;
    if let Cut::Edit(reply) = cut {
        // Insert a new dialogue record instead of copying any part of the
        // selected step (including its calls, results and provider state).
        copy.push(&Payload::Dialogue(DialoguePayload::ReplyEdited(reply)))?;
    }
    Ok(copy.entries.into_iter().flatten().collect())
}

fn ends_anchor_batch(payload: &Payload) -> bool {
    matches!(
        payload,
        Payload::Turn(_) | Payload::Model(_) | Payload::Dialogue(_)
    )
}

#[derive(Default)]
struct Prefix<'a> {
    entries: Vec<Option<TapeEntry>>,
    batch: Option<Batch<'a>>,
    request_open: bool,
}

impl<'a> Prefix<'a> {
    fn apply(
        &mut self,
        record: &'a Record,
        accepted_text: &HashMap<RecordSeq, &String>,
    ) -> Result<(), CatalogError> {
        let seq = record.session.seq;
        match &record.payload {
            Payload::Dialogue(
                DialoguePayload::UserMessage(_) | DialoguePayload::ReplyEdited(_),
            ) => {
                self.settle_batch()?;
                self.request_open = false;
            }
            Payload::Dialogue(DialoguePayload::SteeringAdmitted(_)) => {
                self.check_steering(seq)?;
                self.settle_batch()?;
            }
            Payload::Model(
                ModelPayload::StepStarted(_)
                | ModelPayload::TextDelta(_)
                | ModelPayload::ReasoningDelta(_),
            ) => {
                self.settle_batch()?;
                self.request_open = true;
                return Ok(());
            }
            Payload::Model(ModelPayload::StepCompleted(step)) => {
                self.settle_batch()?;
                self.request_open = false;
                if step.finish_reason == FinishReason::ToolCalls {
                    self.batch = Some(Batch::new(seq, record.attempt.as_ref()));
                }
                if step.text.is_none()
                    && let Some(text) = accepted_text.get(&seq)
                {
                    let mut step = step.clone();
                    step.text = Some((*text).clone());
                    self.push(&Payload::Model(ModelPayload::StepCompleted(step)))?;
                    return Ok(());
                }
            }
            Payload::Tools(ToolsPayload::Call(call)) => {
                let batch = self
                    .batch
                    .as_mut()
                    .ok_or(CatalogError::RewindToolBatch(seq))?;
                if !batch.results.is_empty()
                    || batch.attempt != record.attempt.as_ref()
                    || !batch.calls.insert(&call.call_id)
                {
                    return Err(CatalogError::RewindToolBatch(batch.seq));
                }
            }
            Payload::Tools(ToolsPayload::Result(result)) => {
                let batch = self
                    .batch
                    .as_mut()
                    .ok_or(CatalogError::RewindToolBatch(seq))?;
                if !batch.calls.contains(result.call_id.as_str())
                    || batch.attempt != record.attempt.as_ref()
                    || !batch.results_in_attempt.insert(&result.call_id)
                {
                    return Err(CatalogError::RewindToolBatch(batch.seq));
                }
                if let Some(previous) = batch.results.insert(&result.call_id, self.entries.len()) {
                    // A question continuation may resubmit an already saved
                    // result. Retain the same latest result as projection.
                    self.entries[previous] = None;
                }
            }
            Payload::Dialogue(DialoguePayload::QuestionAsked(asked)) => {
                if let Some(batch) = &mut self.batch {
                    batch.question = Some(asked.question.id);
                }
                return Ok(());
            }
            Payload::Turn(TurnPayload::Started(started)) => {
                self.request_open = false;
                if let Some(batch) = &mut self.batch
                    && started.continues.is_some()
                    && started.continues == batch.question
                {
                    batch.attempt = Some(&started.attempt);
                    batch.results_in_attempt.clear();
                } else {
                    self.settle_batch()?;
                }
                return Ok(());
            }
            Payload::Turn(TurnPayload::Ended(ended)) => {
                self.request_open = false;
                if ended.outcome != TurnOutcome::WaitingForInput {
                    self.settle_batch()?;
                }
                return Ok(());
            }
            // A branch rebuilds context from its own dialogue and current
            // workspace. No provider context, goal or executable state comes across.
            _ => return Ok(()),
        }
        self.push(&record.payload)
    }

    fn push(&mut self, payload: &Payload) -> Result<(), CatalogError> {
        self.entries.push(Some(TapeEntry::dialogue(payload)?));
        Ok(())
    }

    fn check_steering(&self, seq: RecordSeq) -> Result<(), CatalogError> {
        if self.request_open || self.batch.as_ref().is_some_and(|batch| !batch.complete()) {
            return Err(CatalogError::RewindSteering(seq));
        }
        Ok(())
    }

    fn settle_batch(&mut self) -> Result<(), CatalogError> {
        if let Some(batch) = self.batch.take()
            && !batch.complete()
        {
            return Err(CatalogError::RewindToolBatch(batch.seq));
        }
        Ok(())
    }
}

struct Batch<'a> {
    seq: RecordSeq,
    attempt: Option<&'a AttemptId>,
    calls: HashSet<&'a str>,
    results: HashMap<&'a str, usize>,
    results_in_attempt: HashSet<&'a str>,
    question: Option<QuestionId>,
}

impl<'a> Batch<'a> {
    fn new(seq: RecordSeq, attempt: Option<&'a AttemptId>) -> Self {
        Self {
            seq,
            attempt,
            calls: HashSet::new(),
            results: HashMap::new(),
            results_in_attempt: HashSet::new(),
            question: None,
        }
    }

    fn complete(&self) -> bool {
        !self.calls.is_empty() && self.calls.len() == self.results.len()
    }
}
