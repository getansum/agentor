//! Count source information, not range permutations or freshly issued edit IDs.
use agentor_model::ToolCall;
use serde_json::Value;
use std::hash::{DefaultHasher, Hash, Hasher};

use super::seen::Seen;

#[derive(Default)]
pub(super) struct Coverage {
    lines: Seen<65536>,
    repeated_lines: usize,
    new_lines: usize,
    repeated_page: bool,
    progress: bool,
    observed_source: bool,
}

impl Coverage {
    pub(super) fn observe(&mut self, call: &ToolCall, value: &Value, novelty: &mut bool) -> bool {
        let mut total = 0;
        let mut new = 0;
        let mut add = |path: &str, number: u64, text: &str| {
            let mut h = DefaultHasher::new();
            (
                path.trim_start_matches("./"),
                number,
                text.trim_end_matches(['\r', '\n']),
            )
                .hash(&mut h);
            total += 1;
            if self.lines.insert(h.finish()) {
                new += 1;
            }
        };
        let start = call
            .arguments
            .get("start_line")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let mut page = |path: &str, data: &Value| {
            if let Some(text) = data["text"].as_str() {
                for (offset, line) in text.lines().enumerate() {
                    add(path, start + offset as u64, line);
                }
            } else if let Some(lines) = data["lines"].as_array() {
                for (offset, line) in lines.iter().enumerate() {
                    if let Some(text) = line["text"].as_str() {
                        add(
                            line["path"].as_str().unwrap_or(path),
                            line["number"].as_u64().unwrap_or(start + offset as u64),
                            text,
                        );
                    }
                }
            }
        };
        match call.name.as_str() {
            "read" if value["unchanged"] == true => {
                self.observed_source = true;
                self.repeated_page = true;
                self.repeated_lines += 1;
                return true;
            }
            "read" | "grep" => page(
                call.arguments
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                value,
            ),
            "read_batch" => {
                for row in value["results"].as_array().into_iter().flatten() {
                    if let Some(path) = row["path"].as_str() {
                        page(path, &row["result"]);
                    }
                }
            }
            crate::process::PROCESS_LOG
            | crate::process::AGENT_REPLY
            | crate::process::LEGACY_OUTPUT => {
                if let Some(stream) = value["stream"].as_str() {
                    let snippets = value["matches"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|hit| hit["snippet"].as_str());
                    for text in value["text"].as_str().into_iter().chain(snippets) {
                        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
                            add(stream, 0, line);
                        }
                    }
                }
            }
            "exec" | "shell" | "process_output" | "process_wait" => {
                for stream in ["stdout", "stderr", "terminal"] {
                    if let Some(text) = value[stream]["text"]
                        .as_str()
                        .or_else(|| value["progress"][format!("{stream}_tail")].as_str())
                    {
                        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
                            add(stream, 0, line);
                        }
                    }
                }
            }
            "edit" | "write" | "apply_patch" | "move" | "delete" | "agent_accept"
            | "team_rework" | "team_accept" => {
                return true;
            }
            _ => return false,
        }
        if total == 0 {
            return matches!(
                call.name.as_str(),
                "read"
                    | "read_batch"
                    | "grep"
                    | crate::process::PROCESS_LOG
                    | crate::process::AGENT_REPLY
                    | crate::process::LEGACY_OUTPUT
            );
        }
        agentor_diagnostics::debug!(event = "source_coverage", lines = total, new_lines = new);
        self.observed_source = true;
        if matches!(call.name.as_str(), "read" | "read_batch") {
            // Even one newly discovered line can be the point of a sliding
            // window. Only entirely redundant pages count as stalled steps.
            if new > 0 {
                self.progress = true;
            } else {
                self.repeated_page = true;
            }
        } else if new == 0 {
            self.repeated_page = true;
        }
        self.repeated_lines += total - new;
        self.new_lines += new;
        *novelty |= new > 0;
        true
    }

    // Feed the existing no-progress policy. Small incidental search hits
    // between duplicate pages neither spend nor reset a stalled step.
    pub(super) fn step(&mut self, novelty: bool) -> Step {
        let redundant = std::mem::take(&mut self.repeated_page);
        let progress = std::mem::take(&mut self.progress);
        let source = std::mem::take(&mut self.observed_source);
        if progress || self.new_lines >= self.repeated_lines || (novelty && !source) {
            self.new_lines = 0;
            self.repeated_lines = 0;
        } else if novelty {
            return if redundant {
                Step::Stalled
            } else {
                Step::Incidental
            };
        }
        if progress || novelty {
            Step::Progress
        } else {
            Step::Stalled
        }
    }

    pub(super) fn publication(&mut self) {
        self.progress = true;
    }

    pub(super) fn unavailable(&self) -> bool {
        self.lines.unavailable()
    }

    pub(super) fn repeating(&self) -> bool {
        self.repeated_lines > self.new_lines
    }
}

pub(super) enum Step {
    Progress,
    Incidental,
    Stalled,
}
