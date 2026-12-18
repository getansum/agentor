//! Count source information, not range permutations or freshly issued edit IDs.
use agentor_model::ToolCall;
use serde_json::Value;
use std::{
    collections::HashSet,
    hash::{DefaultHasher, Hash, Hasher},
};

#[derive(Default)]
pub(super) struct Coverage {
    lines: HashSet<u64>,
    previous: HashSet<u64>,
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
            // Rotate bounded generations; reaching capacity must neither turn
            // every future line into a repeat nor disable detection for the turn.
            if self.lines.len() >= 65536 {
                std::mem::swap(&mut self.previous, &mut self.lines);
                self.lines.clear();
            }
            let key = h.finish();
            if self.lines.insert(key) && !self.previous.contains(&key) {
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
            "exec" | "shell" => {
                let Some(text) = value["stdout"]["text"].as_str() else {
                    return false;
                };
                // Use output rather than script spelling for long repeated dumps.
                if text.lines().take(8).count() < 8 && self.repeated_lines == 0 {
                    return false;
                }
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    add("", 0, line);
                }
            }
            "edit" | "write" | "apply_patch" | "move" | "delete" | "agent_accept"
            | "team_rework" | "team_accept" => {
                self.progress = true;
                return false;
            }
            "agent_publish" if value["work"]["published"] == true => {
                self.progress = true;
                return false;
            }
            _ => return false,
        }
        if total == 0 {
            return false;
        }
        tracing::debug!(event = "source_coverage", lines = total, new_lines = new);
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
        } else if !redundant && novelty {
            return Step::Incidental;
        }
        if progress || novelty {
            Step::Progress
        } else {
            Step::Stalled
        }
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
