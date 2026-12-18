//! One live divider above the draft. Measure cells before applying terminal colors.
use super::{Color, UnicodeWidthStr, accent, fit};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Active,
    Pending,
    Working,
    Verified,
    Failed,
    Blocked,
    Cancelled,
}

impl Mark {
    fn paint(self, spinner: Option<char>) -> String {
        let (symbol, color) = match self {
            Self::Active => ('◉', Color::Cyan),
            Self::Pending => ('○', Color::DarkGrey),
            Self::Working => (spinner.unwrap_or('◌'), Color::Cyan),
            Self::Verified => ('✓', Color::Green),
            Self::Failed => ('✗', Color::Red),
            Self::Blocked => ('!', Color::Yellow),
            Self::Cancelled => ('−', Color::DarkGrey),
        };
        accent(&symbol.to_string(), color)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoalLine {
    pub id: u64,
    pub title: String,
    pub state: Mark,
    pub criteria: Vec<(Mark, String)>,
}

fn muted(text: &str) -> String {
    accent(text, Color::DarkGrey)
}

impl GoalLine {
    pub(super) fn finished(&self) -> bool {
        matches!(self.state, Mark::Verified | Mark::Cancelled)
    }

    fn indicators(&self, room: usize, spinner: Option<char>) -> (String, usize) {
        let count = self.criteria.len();
        if count == 0 || room == 0 {
            return (String::new(), 0);
        }
        if count <= room {
            let spaced = count * 2 - 1 <= room;
            let marks = self
                .criteria
                .iter()
                .map(|(mark, _)| mark.paint(spinner))
                .collect::<Vec<_>>();
            return if spaced {
                (marks.join(" "), count * 2 - 1)
            } else {
                (marks.concat(), count)
            };
        }
        let total = |state| self.criteria.iter().filter(|(s, _)| *s == state).count();
        let mut label = format!("✓ {}/{count}", total(Mark::Verified));
        for (state, icon) in [(Mark::Failed, '✗'), (Mark::Blocked, '!')] {
            let n = total(state);
            if n > 0 {
                label = format!("{icon}{n} · {label}");
            }
        }
        let label = fit(&label, room);
        let width = label.width();
        let color = if total(Mark::Failed) > 0 {
            Color::Red
        } else if total(Mark::Blocked) > 0 {
            Color::Yellow
        } else {
            Color::Cyan
        };
        (accent(&label, color), width)
    }

    pub(super) fn header(&self, width: usize, spinner: Option<char>) -> String {
        if width == 0 {
            return String::new();
        }
        let mark = self.state.paint(spinner);
        if width < 12 {
            return format!("{mark}{}", fit(&format!(" {}", self.title), width - 1));
        }
        let sep = muted(" │ ");
        let mut row = format!("{}{mark}{sep}", muted("── "));
        let mut room = width - 7;
        let (icons, cells) = self.indicators(room.saturating_sub(3 + (width / 3).min(24)), spinner);
        if cells > 0 {
            row.push_str(&icons);
            row.push_str(&sep);
            room -= cells + 3;
        }
        let title = fit(&self.title, room);
        room -= title.width();
        row.push_str(&if self.state == Mark::Verified {
            accent(&title, Color::Green)
        } else {
            title
        });
        if room >= 2 {
            let hint = if !self.finished() && !self.criteria.is_empty() && room >= 13 {
                " Ctrl+G ──"
            } else {
                ""
            };
            row.push_str(&muted(&format!(" {}", "─".repeat(room - 1 - hint.width()))));
            if !hint.is_empty() {
                row.push_str(&accent(" Ctrl+G ", Color::Cyan));
                row.push_str(&muted("──"));
            }
        }
        row
    }

    pub(super) fn rows(&self, width: usize, extra: usize, spinner: Option<char>) -> Vec<String> {
        let mut rows = vec![self.header(width, spinner)];
        if extra == 0 || width < 6 || self.criteria.is_empty() {
            return rows;
        }
        let count = self.criteria.len();
        let visible = if count > extra {
            extra.saturating_sub(1).max(1)
        } else {
            count
        };
        let mut indices: Vec<_> = (0..count).collect();
        if visible < count {
            indices.sort_by_key(|&i| match self.criteria[i].0 {
                Mark::Failed | Mark::Blocked | Mark::Working => 0,
                Mark::Pending => 1,
                _ => 2,
            });
            indices.truncate(visible);
            indices.sort_unstable();
        }
        for index in indices {
            let (mark, text) = &self.criteria[index];
            rows.push(format!(
                "   {} {}",
                mark.paint(spinner),
                fit(text, width - 5)
            ));
        }
        if count > visible && extra > visible {
            rows.push(muted(&fit(
                &format!("   … {} more · /goal", count - visible),
                width,
            )));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_and_expanded_fit_and_keep_problems_visible() {
        let mut goal = GoalLine {
            id: 1,
            title: "Проверить 文档".into(),
            state: Mark::Active,
            criteria: vec![],
        };
        assert!(!goal.header(80, None).contains("Ctrl+G"));
        goal.criteria = vec![(Mark::Verified, "Done".into()); 24];
        goal.criteria[16] = (Mark::Failed, "Broken".into());
        goal.criteria[18] = (Mark::Working, "Running".into());
        let compact = goal.rows(40, 0, Some('⠹'));
        assert_eq!(compact.len(), 1);
        assert!(compact[0].contains("✗1"));
        let expanded = goal.rows(80, 3, Some('⠹'));
        assert!(expanded[1].contains("Broken") && expanded[2].contains("Running"));
        assert!(expanded[3].contains("22 more"));
        for width in 0..120 {
            for row in goal.rows(width, 4, Some('⠹')) {
                let plain = row
                    .split('\x1b')
                    .map(|part| {
                        part.split_once('m')
                            .filter(|_| part.starts_with('['))
                            .map_or(part, |(_, text)| text)
                    })
                    .collect::<String>();
                assert!(plain.width() <= width, "{width}: {plain}");
            }
        }
    }
}
