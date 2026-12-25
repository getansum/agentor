use agentor_protocol::ToolSummary;

/// What a finished call shows next to its subject.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Summary {
    Text(String),
    /// Added and removed lines.
    Changes(usize, usize),
}

impl Summary {
    /// `None` when the row already says it.
    pub fn new(summary: &ToolSummary) -> Option<Self> {
        match summary {
            ToolSummary::Changes {
                lines: Some((added, removed)),
                ..
            } if *added != 0 || *removed != 0 => Some(Self::Changes(*added, *removed)),
            ToolSummary::Changes { files, .. } => Some(Self::Text(
                ToolSummary::Count {
                    count: *files,
                    unit: "files".into(),
                    partial: false,
                }
                .to_string(),
            )),
            ToolSummary::Count { .. } => Some(Self::Text(summary.to_string())),
            ToolSummary::Process {
                id: None,
                elapsed_ms,
            } if *elapsed_ms >= 1000 => {
                Some(Self::Text(format!("{:.1} s", *elapsed_ms as f64 / 1000.)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn totals_and_durations() {
        let changes = |lines| Summary::new(&ToolSummary::Changes { files: 2, lines });
        assert_eq!(changes(Some((24, 8))), Some(Summary::Changes(24, 8)));
        assert_eq!(changes(None), Some(Summary::Text("2 files".into())));
        let process = |elapsed_ms| {
            Summary::new(&ToolSummary::Process {
                id: None,
                elapsed_ms,
            })
        };
        assert_eq!(process(1500), Some(Summary::Text("1.5 s".into())));
        assert_eq!(process(20), None);
    }
}
