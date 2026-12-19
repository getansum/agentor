//! Context usage for one request, never cumulative billing totals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Props {
    Pending { window: Option<u64> },
    Ready(Report),
}
impl Default for Props {
    fn default() -> Self {
        Self::Pending { window: None }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub estimated_input: Option<u64>,
    pub actual_input: Option<u64>,
    pub input_budget: Option<u64>,
    pub window: Option<u64>,
    /// Relative serialized sizes of the components actually included.
    pub parts: Vec<(Kind, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Instructions,
    Project,
    Tools,
    Messages,
    Results,
    Other,
    Used,
    Free,
    Reserve,
}
impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Instructions => "System instructions",
            Self::Project => "Project & memory",
            Self::Tools => "Tool definitions",
            Self::Messages => "Conversation",
            Self::Results => "Tool results",
            Self::Other => "Other context",
            Self::Used => "Input",
            Self::Free => "Free space",
            Self::Reserve => "Reserved",
        }
    }
}

pub struct Usage {
    pub headline: String,
    pub percent: String,
    pub segments: Vec<(Kind, u64)>,
    pub cells: Vec<Kind>,
    pub warning: Option<String>,
}
pub fn tokens(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.)
    } else {
        n.to_string()
    }
}
impl Report {
    pub fn usage(&self) -> Option<Usage> {
        let used = self.actual_input.or(self.estimated_input)?;
        let window = self.window.filter(|n| *n > 0);
        let mut segments = Vec::new();
        let total: u128 = self.parts.iter().map(|(_, n)| u128::from(*n)).sum();
        let mut cumulative = 0u128;
        let mut assigned = 0;
        // Round cumulative boundaries, so small categories cannot create extra tokens.
        for &(kind, n) in &self.parts {
            if n == 0 {
                continue;
            }
            cumulative += u128::from(n);
            let end = (cumulative * u128::from(used) / total) as u64;
            if end > assigned {
                segments.push((kind, end - assigned));
            }
            assigned = end;
        }
        if total == 0 {
            segments.push((Kind::Used, used));
        }
        let mut cells = Vec::new();
        let mut warning = None;
        let mut percent = String::new();
        let mut headline = format!(
            "{}{}",
            if self.actual_input.is_some() {
                ""
            } else {
                "≈"
            },
            tokens(used)
        );
        if let Some(window) = window {
            let budget = self.input_budget.unwrap_or(window).min(window);
            let free = budget.saturating_sub(used);
            segments.push((Kind::Free, free));
            let reserve = window.saturating_sub(used.max(budget));
            if reserve > 0 {
                segments.push((Kind::Reserve, reserve));
            }
            let mut end = 0u128;
            for &(kind, n) in &segments {
                end += u128::from(n);
                cells.resize(
                    ((100 * end + u128::from(window) / 2) / u128::from(window)).min(100) as usize,
                    kind,
                );
            }
            percent = format!("{:.0}% used", 100. * used as f64 / window as f64);
            headline.push_str(&format!(" / {}", tokens(window)));
            if used > window {
                warning = Some(format!("{} tokens over limit", tokens(used - window)));
            } else if free <= window / 20 {
                warning = Some("Context nearly full".into());
            }
        }
        headline.push_str(" tokens");
        Some(Usage {
            headline,
            percent,
            segments,
            cells,
            warning,
        })
    }
}
pub fn example() -> Props {
    use Kind::*;
    Props::Ready(Report {
        estimated_input: Some(21300),
        actual_input: Some(20982),
        input_budget: Some(28000),
        window: Some(32768),
        parts: vec![
            (Instructions, 8),
            (Project, 5),
            (Tools, 12),
            (Messages, 50),
            (Results, 25),
        ],
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_and_zero_are_distinct() {
        let mut r = Report::default();
        assert!(r.usage().is_none());
        r.actual_input = Some(0);
        r.estimated_input = Some(100);
        let u = r.usage().unwrap();
        assert_eq!(u.headline, "0 tokens");
        assert!(u.cells.is_empty());
    }
    #[test]
    fn accounts_for_whole_window() {
        let Props::Ready(r) = example() else {
            unreachable!()
        };
        let u = r.usage().unwrap();
        assert_eq!(u.cells.len(), 100);
        assert_eq!(u.segments.iter().map(|s| s.1).sum::<u64>(), 32768);
        assert!(u.segments.contains(&(Kind::Free, 7018)));
        assert!(u.segments.contains(&(Kind::Reserve, 4768)));
    }
    #[test]
    fn overflow_is_bounded() {
        let r = Report {
            window: Some(100),
            estimated_input: Some(120),
            ..Report::default()
        };
        let u = r.usage().unwrap();
        assert_eq!(u.cells.len(), 100);
        assert!(u.warning.is_some());
    }
}
