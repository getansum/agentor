//! A question stays in scrollback. Only the choices, hint and draft are live.
use super::{
    TerminalStatus, UnicodeWidthStr, fit, io, markdown, panel::Panel, submitted_prompt, terminal,
    wrap_tail,
};
use crate::Question;

pub(super) struct Choices {
    labels: Vec<String>,
    multiple: bool,
}

impl TerminalStatus {
    /// Start a temporary answer editor. Pair with `end_question` even on cancellation.
    pub fn begin_question(&self, question: Question<'_>) -> io::Result<()> {
        let width = usize::from(terminal::size()?.0.saturating_sub(1));
        let heading = fit(&format!("  ? Question #{}", question.id), width);
        let panel = Panel::Question;
        let mut rows = vec![String::new(), panel.row(&heading, width, true)];
        let indent = if width > 8 { "    " } else { "" };
        if width > 0 {
            for line in markdown::render(question.text, width - indent.len()) {
                rows.push(panel.row(&format!("{indent}{line}"), width, false));
            }
        }
        let mut screen = self.screen()?;
        screen.question = Some(Choices {
            labels: question.options.iter().map(|s| s.to_string()).collect(),
            multiple: question.multiple,
        });
        screen.draw_rows("", &rows)
    }

    /// Echo only a parsed answer, never the editor's numeric selection.
    pub fn end_question(&self, answer: Option<&str>) -> io::Result<()> {
        let mut screen = self.screen()?;
        screen.question = None;
        if let Some(answer) = answer {
            let width = usize::from(terminal::size()?.0.saturating_sub(1));
            return screen.draw_rows("", &submitted_prompt(answer, width));
        }
        screen.draw("")
    }
}

impl Choices {
    pub(super) fn rows(
        &self,
        width: usize,
        room: usize,
        selected: Option<usize>,
        draft: &str,
    ) -> Vec<String> {
        if room == 0 || width == 0 {
            return Vec::new();
        }
        let mut rows = Vec::new();
        let typed = draft
            .trim()
            .trim_end_matches(',')
            .split(',')
            .map(|s| s.trim().parse::<usize>())
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_default();
        let focus = selected
            .or_else(|| typed.last()?.checked_sub(1))
            .filter(|&i| i < self.labels.len())
            .unwrap_or(0);
        let limit = room.saturating_sub(3).max(1);
        let page = limit.min(8).min(self.labels.len());
        let start = (focus + 1).saturating_sub(page);
        let mut spare = limit - page;
        for (i, label) in self.labels.iter().enumerate().skip(start).take(page) {
            let number = i + 1;
            let active = selected == Some(i) || typed.contains(&number);
            let marker = if active { "❯" } else { " " };
            let prefix = format!("  {marker} {number}. ");
            let indent = prefix.width();
            let available = width.saturating_sub(indent);
            let lines = wrap_tail(label, available, usize::MAX);
            let count = lines.len().min(spare + 1).max(1);
            spare -= count - 1;
            for line in 0..count {
                let lead = if line == 0 {
                    fit(&prefix, width)
                } else {
                    " ".repeat(indent)
                };
                let text = if line + 1 == count && lines.len() > count {
                    fit(&lines[line..].concat(), available)
                } else {
                    lines.get(line).cloned().unwrap_or_default()
                };
                rows.push(Panel::Question.row(&format!("{lead}{text}"), width, active));
            }
        }
        if rows.len() < room {
            let hint = match (self.labels.is_empty(), draft.trim().is_empty(), selected) {
                (_, false, _) | (_, _, Some(_)) => "Enter submit · Esc back",
                (true, _, _) => "Type a reply · Empty Enter skips · Esc back",
                _ if self.multiple => "↑↓ select · 1,2 or text · Empty Enter skips · Esc back",
                _ => "↑↓ select · Number or text · Empty Enter skips · Esc back",
            };
            let page_info = if page < self.labels.len() {
                format!("{}–{} / {} · ", start + 1, start + page, self.labels.len())
            } else {
                String::new()
            };
            let hint = fit(&format!("    {page_info}{hint}"), width);
            rows.push(Panel::Question.row(&hint, width, false));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_choices_visible_while_typing_and_scrolls_to_selection() {
        let choices = Choices {
            labels: (1..=12).map(|i| format!("Вариант {i}")).collect(),
            multiple: true,
        };
        let initial = choices.rows(80, 20, None, "");
        assert!(initial.iter().any(|r| r.contains("1,2")));
        let typed = choices.rows(80, 20, None, "1,3");
        assert_eq!(typed.iter().filter(|r| r.contains('❯')).count(), 2);
        assert!(typed.iter().any(|r| r.contains("Вариант 2")));
        for room in 1..16 {
            let rows = choices.rows(40, room, Some(11), "");
            assert!(rows.len() <= room);
            assert!(
                rows.iter()
                    .any(|r| r.contains("❯ 12.") && r.contains("Вариант 12"))
            );
        }
    }

    #[test]
    fn long_choices_wrap_without_hiding_other_options_or_leaking_controls() {
        let choices = Choices {
            labels: vec!["long label ".repeat(20), "safe\x1b]52".into()],
            multiple: false,
        };
        let rows = choices.rows(24, 9, None, "");
        assert!(rows[1].contains("label"));
        assert!(rows.iter().any(|r| r.contains("safe]52")));
        assert!(rows.len() <= 9);
    }
}
