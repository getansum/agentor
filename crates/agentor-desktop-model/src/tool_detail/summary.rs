use crate::activity::ToolDetail;
use agentor_protocol::ToolSummary;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Summary {
    Text(String),
    Changes(usize, usize),
}

impl Summary {
    pub(crate) fn from_event(event: &ToolSummary<'_>) -> Option<Self> {
        match *event {
            ToolSummary::Changes {
                lines: Some((added, removed)),
                ..
            } if added != 0 || removed != 0 => Some(Self::Changes(added, removed)),
            ToolSummary::Changes { files, .. } => Some(count(files, "files", false)),
            ToolSummary::Count { count: n, unit } => Some(count(n, unit, false)),
            ToolSummary::Process {
                id: None,
                elapsed_ms,
            } if elapsed_ms >= 1000 => {
                Some(Self::Text(format!("{:.1} s", elapsed_ms as f64 / 1000.)))
            }
            _ => None,
        }
    }

    // Older sessions can have only the result. Never infer totals from a diff preview.
    pub fn for_tool(tool: &ToolDetail) -> Option<Self> {
        if tool.summary.is_some() {
            return tool.summary.clone();
        }
        let data: Value = serde_json::from_str(tool.result.as_deref()?).ok()?;
        let (key, unit) = match tool.name.as_str() {
            "read" if data["entries"].is_array() => ("entries", "entries"),
            "read" => ("lines", "lines"),
            "read_batch" => ("results", "files"),
            "grep" if data["counts"].is_array() => ("counts", "files"),
            "grep" if data["lines"].is_array() => ("lines", "matches"),
            "grep" | "glob" => ("paths", "files"),
            "memory_search" => ("entries", "matches"),
            "project_map" => ("files", "files"),
            "symbols" => ("symbols", "symbols"),
            "web_search" => ("results", "results"),
            "github_search_repos" => ("repositories", "repositories"),
            "references" | "definitions" => ("result", "locations"),
            "diagnostics" => ("result", "issues"),
            "semantic_search" => ("matches", "matches"),
            "tool_list" | "tool_search" | "mcp_tools" => ("tools", "tools"),
            _ => return None,
        };
        let items = data[key].as_array()?;
        let n = if tool.name == "grep" && key == "lines" {
            items.iter().filter(|line| line["matched"] != false).count()
        } else {
            items.len()
        };
        Some(count(
            n,
            unit,
            data["truncated"] == true
                || ["next_line", "next_after", "next_offset", "next_page"]
                    .iter()
                    .any(|k| !data[*k].is_null()),
        ))
    }
}

fn count(n: usize, unit: &str, partial: bool) -> Summary {
    let unit = if n != 1 || partial {
        unit
    } else {
        match unit {
            "matches" => "match",
            "entries" => "entry",
            "repositories" => "repository",
            other => other.strip_suffix('s').unwrap_or(other),
        }
    };
    let suffix = if partial { "+" } else { "" };
    Summary::Text(format!("{n}{suffix} {unit}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn totals_and_one_match() {
        assert_eq!(
            Summary::from_event(&ToolSummary::Changes {
                files: 2,
                lines: Some((24, 8))
            }),
            Some(Summary::Changes(24, 8))
        );
        assert_eq!(
            Summary::from_event(&ToolSummary::Count {
                count: 1,
                unit: "matches"
            }),
            Some(Summary::Text("1 match".into()))
        );
        assert_eq!(count(2, "lines", true), Summary::Text("2+ lines".into()));
    }
}
