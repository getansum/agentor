//! Full-width sections for prompts that require operator input.
use crossterm::style::{Attribute, SetAttribute};

use super::{
    Color, ResetColor, SetBackgroundColor, SetForegroundColor, TerminalStatus, UnicodeWidthStr,
    colors_enabled, fit, io, terminal, wrap_tail,
};

#[derive(Clone, Copy)]
pub(super) enum Panel {
    Approval,
    Question,
}

impl Panel {
    pub(super) fn row(self, text: &str, width: usize, emphasis: bool) -> String {
        self.paint(text, width, emphasis, colors_enabled())
    }

    fn paint(self, text: &str, width: usize, emphasis: bool, color: bool) -> String {
        if !color || width == 0 {
            return text.to_owned();
        }
        let (background, title) = match self {
            Self::Approval => (
                Color::Rgb {
                    r: 65,
                    g: 47,
                    b: 27,
                },
                Color::Yellow,
            ),
            Self::Question => (
                Color::Rgb {
                    r: 31,
                    g: 49,
                    b: 63,
                },
                Color::Cyan,
            ),
        };
        let background = SetBackgroundColor(background);
        let foreground = SetForegroundColor(if emphasis { title } else { Color::White });
        let style = format!("{background}{foreground}");
        // Inline Markdown emits only SGR attributes. Its reset also clears our palette.
        let reset = SetAttribute(Attribute::Reset).to_string();
        let visible: String = text
            .split('\x1b')
            .enumerate()
            .map(|(i, part)| {
                if i == 0 {
                    part
                } else {
                    part.split_once('m').map_or(part, |(_, tail)| tail)
                }
            })
            .collect();
        let padding = " ".repeat(width.saturating_sub(visible.width()));
        let text = text.replace(&reset, &format!("{reset}{style}"));
        format!("{style}{text}{padding}{ResetColor}")
    }
}

impl TerminalStatus {
    /// Commit an approval section to scrollback before opening the input editor.
    pub fn approval_panel(&self, title: &str, lines: &[&str]) -> io::Result<()> {
        let width = usize::from(terminal::size()?.0.saturating_sub(1));
        self.screen()?
            .draw_rows("", &approval_rows(title, lines, width))
    }
}

fn approval_rows(title: &str, lines: &[&str], width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let panel = Panel::Approval;
    let indent = if width > 8 { "  " } else { "" };
    let mut rows = vec![
        String::new(),
        panel.row(&fit(&format!("{indent}{title}"), width), width, true),
    ];
    for line in lines.iter().flat_map(|text| text.split('\n')) {
        // Keep control characters visible in approval details without executing them.
        let mut safe = String::new();
        for ch in line.chars() {
            if ch.is_control() {
                safe.extend(ch.escape_debug());
            } else {
                safe.push(ch);
            }
        }
        let wrapped = wrap_tail(&safe, width - indent.len(), usize::MAX);
        if wrapped.is_empty() {
            rows.push(panel.row("", width, false));
        }
        for line in wrapped {
            rows.push(panel.row(&format!("{indent}{line}"), width, false));
        }
    }
    rows.push(String::new());
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_pads_wide_text_and_restores_the_background_after_inline_formatting() {
        let reset = SetAttribute(Attribute::Reset);
        let bold = SetAttribute(Attribute::Bold);
        let text = format!("{bold}界{reset}!");
        let row = Panel::Question.paint(&text, 6, false, true);
        assert!(row.ends_with(&format!("!   {ResetColor}")));
        assert!(row.contains(&format!("{reset}\x1b[48;")));
        assert_eq!(Panel::Question.paint("界!", 6, false, false), "界!");
    }

    #[test]
    fn approval_wraps_all_details_and_separates_the_section() {
        let rows = approval_rows("Approval", &["abcdef\n界!", "yes to approve"], 5);
        let controls = approval_rows("Approval", &["before\x1b[31mafter"], 60);
        assert!(
            controls
                .iter()
                .any(|row| row.contains("before\\u{1b}[31mafter"))
        );
        assert_eq!(rows.first().map(String::as_str), Some(""));
        assert_eq!(rows.last().map(String::as_str), Some(""));
        for text in ["Appr…", "abcde", "f", "界!", "yes t", "o app", "rove"] {
            assert!(rows.iter().any(|row| row.contains(text)), "{rows:?}");
        }
    }
}
