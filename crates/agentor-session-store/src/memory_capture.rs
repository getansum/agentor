//! Delivery of memory captures: an intent is written in the transaction that
//! ends its turn and is acknowledged once the memory accepted it.

use std::collections::BTreeSet;

use agentor_protocol::{
    AttemptId, CaptureDelivered, CaptureQueued, MemoryPayload, Payload, RecordKind,
};
use agentor_storage::Seq;
use serde::{Deserialize, Serialize};

use crate::{SessionTape, TapeError, tape::TapeEntry};

/// Only policy-filtered observations and their original provenance are saved;
/// recovery does not mine the saved conversation again.
#[derive(Serialize, Deserialize)]
pub struct CaptureIntent {
    pub turn: String,
    pub scope: [u8; 32],
    pub permit: [u8; 16],
    pub observed: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_watermark: Option<i64>,
    pub candidates: Vec<CaptureCandidate>,
}

#[derive(Serialize, Deserialize)]
pub struct CaptureCandidate {
    pub id: String,
    pub text: String,
    pub user: bool,
    pub reference: String,
}

/// The captures of one conversation awaiting delivery.
pub struct CaptureOutbox(SessionTape);

impl CaptureOutbox {
    pub fn new(tape: SessionTape) -> Self {
        Self(tape)
    }

    /// The record of `intent`, to be committed together with its turn's end.
    pub fn entry(intent: &CaptureIntent, turn: &AttemptId) -> Result<TapeEntry, TapeError> {
        TapeEntry::record(
            RecordKind::MemoryCaptureQueued,
            Some(turn),
            None,
            &Payload::Memory(MemoryPayload::CaptureQueued(CaptureQueued {
                scope: scope_name(&intent.scope),
                intent: serde_json::to_value(intent)?,
            })),
        )
    }

    /// Drains the saved captures of `scope`. `enqueue` returns `false` to
    /// stop; a capture is acknowledged only after it is accepted. One that
    /// cannot be read stays on the tape and does not hold the later ones.
    pub fn deliver(
        self,
        scope: [u8; 32],
        cancellation: &agentor_model::CancellationToken,
        mut enqueue: impl FnMut(CaptureIntent) -> bool,
    ) {
        let records = match self.0.records_of(
            Seq(0),
            &[
                RecordKind::MemoryCaptureQueued,
                RecordKind::MemoryCaptureDelivered,
            ],
        ) {
            Ok(records) => records,
            Err(error) => {
                agentor_diagnostics::warn!(
                    event = "memory_capture_failed",
                    stage = "outbox_read",
                    %error
                );
                return;
            }
        };
        let delivered: BTreeSet<_> = records
            .iter()
            .filter_map(|record| match &record.payload {
                Payload::Memory(MemoryPayload::CaptureDelivered(delivered)) => {
                    Some(delivered.capture)
                }
                _ => None,
            })
            .collect();
        let scope = scope_name(&scope);
        for record in records {
            let seq = record.session.seq;
            let Payload::Memory(MemoryPayload::CaptureQueued(queued)) = record.payload else {
                continue;
            };
            if queued.scope != scope || delivered.contains(&seq) {
                continue;
            }
            let Ok(intent) = serde_json::from_value(queued.intent) else {
                agentor_diagnostics::warn!(
                    event = "memory_capture_failed",
                    stage = "outbox_decode",
                    seq = seq.0
                );
                continue;
            };
            if cancellation.is_cancelled() || !enqueue(intent) {
                return;
            }
            let acknowledged = Payload::Memory(MemoryPayload::CaptureDelivered(CaptureDelivered {
                capture: seq,
            }));
            if let Err(error) = self.0.append(
                RecordKind::MemoryCaptureDelivered,
                record.attempt.as_ref(),
                None,
                &acknowledged,
            ) {
                agentor_diagnostics::warn!(
                    event = "memory_capture_failed",
                    stage = "outbox_ack",
                    %error
                );
                return;
            }
        }
    }
}

fn scope_name(scope: &[u8; 32]) -> String {
    blake3::Hash::from_bytes(*scope).to_hex().to_string()
}
