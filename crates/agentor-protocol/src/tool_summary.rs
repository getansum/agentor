use serde::{Deserialize, Serialize};

/// What a tool call did, in a few words a client can show without its result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolSummary {
    Count {
        count: usize,
        /// In the plural.
        unit: String,
        /// The tool had more to return.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        partial: bool,
    },
    Changes {
        files: usize,
        /// Added and removed lines, when the change was compared.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<(usize, usize)>,
    },
    /// A command. `id` names the process a background launch left running.
    Process {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        elapsed_ms: u64,
    },
    ProcessFailed {
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
    },
    File {
        status: String,
        path: String,
    },
    Error {
        message: String,
    },
}

impl std::fmt::Display for ToolSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Count {
                count: 1,
                unit,
                partial: false,
            } => write!(f, "1 {}", singular(unit)),
            Self::Count {
                count,
                unit,
                partial,
            } => write!(f, "{count}{} {unit}", if *partial { "+" } else { "" }),
            Self::Changes {
                files,
                lines: Some((added, removed)),
            } => write!(f, "{files} files, +{added} −{removed}"),
            Self::Changes { files, lines: None } => write!(f, "{files} files"),
            Self::Process { id: Some(id), .. } => write!(f, "Process #{id}"),
            Self::Process { elapsed_ms, .. } => write!(f, "{elapsed_ms} ms"),
            Self::ProcessFailed {
                status,
                exit_code: Some(code),
            } => write!(f, "{status} ({code})"),
            Self::ProcessFailed { status, .. } => f.write_str(status),
            Self::File { status, path } => write!(f, "{status} {path}"),
            Self::Error { message } => f.write_str(message),
        }
    }
}

fn singular(unit: &str) -> &str {
    match unit {
        "matches" => "match",
        "entries" => "entry",
        "repositories" => "repository",
        other => other.strip_suffix('s').unwrap_or(other),
    }
}

#[test]
fn counts_read_as_words() {
    let count = |count, unit: &str, partial| {
        ToolSummary::Count {
            count,
            unit: unit.into(),
            partial,
        }
        .to_string()
    };
    assert_eq!(count(1, "matches", false), "1 match");
    assert_eq!(count(1, "lines", true), "1+ lines");
    assert_eq!(count(0, "files", false), "0 files");
}
