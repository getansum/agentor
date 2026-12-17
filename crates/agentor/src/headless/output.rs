use std::{io, process::ExitCode};

use agentor_runtime::{
    SessionId,
    headless::{Artifact, Event, Outcome},
};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Text,
    Json,
    Jsonl,
}

pub(crate) fn exit_code(outcome: &Outcome) -> ExitCode {
    match outcome {
        Outcome::Completed { .. } => ExitCode::SUCCESS,
        Outcome::NeedsInput { .. } => ExitCode::from(2),
        Outcome::Failed { .. } => ExitCode::FAILURE,
    }
}

#[derive(Serialize)]
struct FinalRecord<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    session_id: &'a str,
    artifacts: &'a [Artifact],
    #[serde(flatten)]
    outcome: &'a Outcome,
}

/// JSON ignores progress records; JSONL flushes each complete record promptly.
pub(crate) struct Output<W> {
    format: Format,
    session_id: SessionId,
    writer: W,
}

impl<W: io::Write> Output<W> {
    pub(crate) fn new(format: Format, session_id: SessionId, writer: W) -> Self {
        Self {
            format,
            session_id,
            writer,
        }
    }

    pub(super) fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub(super) fn event(&mut self, event: Event<'_>) -> io::Result<()> {
        if self.format == Format::Jsonl {
            write_record(&mut self.writer, &event)?;
        }
        Ok(())
    }

    pub(crate) fn finish(mut self, outcome: &Outcome) -> io::Result<()> {
        if self.format == Format::Text {
            match outcome {
                Outcome::Completed {
                    result: Some(text), ..
                } => writeln!(self.writer, "{text}")?,
                Outcome::NeedsInput { question } => {
                    writeln!(
                        self.writer,
                        "Session {} needs input: {}",
                        self.session_id.as_str(),
                        question.text
                    )?;
                    for (index, option) in question.options.iter().enumerate() {
                        writeln!(self.writer, "  {}. {}", index + 1, option.label)?;
                    }
                }
                _ => (),
            }
            return self.writer.flush();
        }
        write_record(
            &mut self.writer,
            &FinalRecord {
                kind: "result",
                session_id: self.session_id.as_str(),
                artifacts: outcome.artifacts(),
                outcome,
            },
        )
    }
}

pub(crate) fn new_session_id() -> io::Result<SessionId> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    let random = u128::from_be_bytes(bytes);
    SessionId::new(format!("{random:032x}")).map_err(io::Error::other)
}

fn write_record(writer: &mut impl io::Write, record: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, record)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_runtime::headless::FailureCode;
    use serde_json::{Value, json};

    #[test]
    fn only_jsonl_emits_progress_and_neither_format_leaks_diagnostics() {
        let outcome = Outcome::failed(FailureCode::Model, "private diagnostic");
        assert_eq!(exit_code(&outcome), ExitCode::FAILURE);
        for format in [Format::Json, Format::Jsonl] {
            let mut bytes = Vec::new();
            let mut output = Output::new(format, SessionId::new("fixture").unwrap(), &mut bytes);
            output
                .event(Event::TextDelta { text: "partial\n" })
                .unwrap();
            output.finish(&outcome).unwrap();
            assert!(bytes.ends_with(b"\n"));
            let records: Vec<Value> = std::str::from_utf8(&bytes)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let mut expected = Vec::new();
            if format == Format::Jsonl {
                expected.push(json!({"type":"text_delta", "text":"partial\n"}));
            }
            expected.push(json!({"type":"result", "session_id":"fixture", "artifacts":[], "status":"failed", "error":"model"}));
            assert_eq!(records, expected);
        }
    }
}
