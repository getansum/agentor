//! Request diagnostics. A missing metric is different from a reported zero.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Props {
    #[default]
    Pending,
    Unavailable,
    Ready(Report),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub estimated_input: Option<u64>,
    pub actual_input: Option<u64>,
    pub input_budget: Option<u64>,
    pub window: Option<u64>,
    pub output_cap: Option<u32>,
    pub included_turns: usize,
    pub omitted_turns: usize,
    /// Subset of omitted turns covered by the installed summary.
    pub summarized_turns: usize,
    pub session_input: Option<u64>,
    pub session_output: Option<u64>,
}

impl Report {
    pub fn rows(&self) -> [(&'static str, String); 10] {
        let tokens = |value: Option<u64>| value.map_or_else(|| "—".to_owned(), |n| n.to_string());
        [
            ("Estimated input", tokens(self.estimated_input)),
            ("Actual input", tokens(self.actual_input)),
            ("Input budget", tokens(self.input_budget)),
            ("Context window", tokens(self.window)),
            ("Output cap", tokens(self.output_cap.map(u64::from))),
            ("Turns included", self.included_turns.to_string()),
            ("Turns omitted", self.omitted_turns.to_string()),
            ("Of those, summarized", self.summarized_turns.to_string()),
            ("Session input", tokens(self.session_input)),
            ("Session output", tokens(self.session_output)),
        ]
    }
}

pub fn example() -> Props {
    Props::Ready(Report {
        estimated_input: Some(8400),
        actual_input: Some(8192),
        input_budget: Some(28000),
        window: Some(32768),
        output_cap: Some(4096),
        included_turns: 8,
        omitted_turns: 3,
        summarized_turns: 2,
        session_input: Some(48200),
        session_output: Some(5200),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_estimate_does_not_hide_reported_zero() {
        let report = Report {
            actual_input: Some(0),
            ..Report::default()
        };
        let rows = report.rows();
        assert_eq!(rows[0].1, "—");
        assert_eq!(rows[1].1, "0");
        assert_eq!(rows[2].1, "—");
    }
}
