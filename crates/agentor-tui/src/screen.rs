//! Inline display in the normal terminal buffer. Only the live tail is redrawn.

use std::io::{self, Stdout, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use crossterm::{
    cursor::{Hide, MoveDown, MoveToColumn, MoveUp, Show},
    queue,
    style::{Color, Print, ResetColor, SetBackgroundColor, SetForegroundColor},
    terminal::{self, BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::completion::Menu;
use crate::markdown;
pub(crate) mod draft;
pub(crate) mod goal;
mod panel;
mod question;
mod suggestions;
use goal::GoalLine;

/// Shared handle for updating the visible terminal without touching the editor.
#[derive(Clone)]
pub struct TerminalStatus(Arc<Mutex<Screen>>);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum TerminalState {
    /// The client is opening and does not read the keyboard yet.
    #[default]
    Starting,
    /// The editor reads the keyboard.
    Ready,
    WaitingForModel,
    Responding,
    Working,
    RunningTool,
    RunningTools,
    RunningCommand,
    WaitingForApproval,
    WaitingForAnswer,
}

impl TerminalState {
    fn label(self) -> &'static str {
        match self {
            Self::Starting => "Starting",
            Self::Ready => "Ready",
            Self::WaitingForModel => "Waiting for model",
            Self::Responding => "Responding",
            Self::Working => "Working",
            Self::RunningTool => "Running tool",
            Self::RunningTools => "Running tools",
            Self::RunningCommand => "Running command",
            Self::WaitingForApproval => "Waiting for approval",
            Self::WaitingForAnswer => "Waiting for answer",
        }
    }

    fn needs_input(self) -> bool {
        matches!(self, Self::WaitingForApproval | Self::WaitingForAnswer)
    }

    fn is_busy(self) -> bool {
        !matches!(self, Self::Starting | Self::Ready) && !self.needs_input()
    }
}

/// Writes to the transcript above the live display, or directly when redirected.
pub struct TerminalOutput {
    status: Option<TerminalStatus>,
    pending: Vec<u8>,
    stdout: Stdout,
}

impl TerminalStatus {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(Screen::default())))
    }

    fn screen(&self) -> io::Result<MutexGuard<'_, Screen>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("terminal unavailable"))
    }

    pub(crate) fn redraw(&self) -> io::Result<()> {
        self.screen()?.draw("")
    }

    /// Restore a completed response directly into scrollback, without a streaming preview.
    pub fn restore_response(&self, source: &str) -> io::Result<()> {
        let (columns, _) = terminal::size()?;
        let rows = markdown::render(source, usize::from(columns.saturating_sub(1)));
        self.screen()?.draw_rows("", &rows)
    }

    /// Show a saved user message with the same styling as a submitted prompt.
    pub fn restore_prompt(&self, value: &str) -> io::Result<()> {
        let (columns, _) = terminal::size()?;
        let rows = submitted_prompt(value, usize::from(columns.saturating_sub(1)));
        self.screen()?.draw_rows("", &rows)
    }

    /// Extend the provisional response. The keyboard tick refreshes it in batches.
    pub fn markdown_delta(&self, text: &str) -> io::Result<()> {
        let mut screen = self.screen()?;
        let first = screen.markdown.source.is_empty();
        screen.markdown.source.push_str(text);
        screen.markdown.dirty = true;
        if first {
            screen.draw("")?;
        }
        Ok(())
    }

    pub fn refresh(&self) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen.markdown.dirty || screen.spinner() != screen.last_spinner {
            screen.draw("")?;
        }
        Ok(())
    }

    /// Commit one compact, styled tool result to scrollback.
    pub fn tool_result(&self, label: &str, detail: &str, success: Option<bool>) -> io::Result<()> {
        let mut screen = self.screen()?;
        let (columns, _) = terminal::size()?;
        let width = usize::from(columns.saturating_sub(1));
        let (marker, color) = match success {
            Some(true) => ("✓", Color::Green),
            Some(false) => ("✗", Color::Red),
            None => ("•", Color::Yellow),
        };
        let detail = if detail.is_empty() {
            String::new()
        } else {
            format!(" · {}", fit(detail, width / 3))
        };
        let label = fit(label, width.saturating_sub(4 + detail.width()));
        let line = if width < 4 + detail.width() {
            fit(&format!("{marker} {label}{detail}"), width)
        } else {
            let detail = color_diff_detail(&detail);
            let (name, arguments) = label.split_once(" · ").unwrap_or((&label, ""));
            let name = accent(name, Color::Cyan);
            if arguments.is_empty() {
                format!("  {} {name}{detail}", accent(marker, color))
            } else {
                format!("  {} {name} · {arguments}{detail}", accent(marker, color))
            }
        };
        screen.draw_rows("", &[line])
    }

    /// Render a unified diff in scrollback, retaining plain text in the output.
    pub fn diff(&self, text: &str) -> io::Result<()> {
        let (columns, _) = terminal::size()?;
        let width = usize::from(columns.saturating_sub(1)).max(1);
        let mut rows = Vec::new();
        for line in text.lines() {
            let color = match line.as_bytes().first() {
                Some(b'+') => Some(Color::Green),
                Some(b'-') => Some(Color::Red),
                Some(b'@') => Some(Color::Cyan),
                _ => None,
            };
            let wrapped = wrap_tail(line, width, usize::MAX);
            if wrapped.is_empty() {
                rows.push(String::new());
            }
            rows.extend(wrapped.into_iter().map(|line| match color {
                Some(color) => accent(&line, color),
                None => line,
            }));
        }
        self.screen()?.draw_rows("", &rows)
    }

    /// Commit the formatted response to native terminal scrollback.
    pub fn finish_markdown(&self) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen.markdown.source.is_empty() {
            return Ok(());
        }
        let mut response = std::mem::take(&mut screen.markdown);
        let (columns, _) = terminal::size()?;
        response.update(usize::from(columns.saturating_sub(1)));
        screen.draw_rows("", &response.preview.rows[response.sent..])
    }

    pub fn configure(&self, model: &str, mode: &str) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen.model == model && screen.mode == mode {
            return Ok(());
        }
        screen.model = clean(model);
        screen.mode = clean(mode);
        screen.draw("")
    }

    pub fn context_usage(&self, label: String) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen.context != label {
            screen.context = clean(&label);
            screen.draw("")?;
        }
        Ok(())
    }

    pub fn session_label(&self, label: String) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen.session_label != label {
            screen.session_label = label;
            screen.draw("")?;
        }
        Ok(())
    }

    pub fn session_goal(&self, goal: Option<GoalLine>) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen.goal == goal {
            return Ok(());
        }
        if screen.goal.as_ref().map(|g| g.id) != goal.as_ref().map(|g| g.id) {
            screen.goal_expanded = false;
        }
        screen.goal = goal;
        if let Some(goal) = screen.goal.as_ref().filter(|g| g.finished()) {
            let width = usize::from(terminal::size()?.0.saturating_sub(1));
            let line = goal.header(width, None);
            return screen.draw_rows("", &[line]);
        }
        screen.draw("")
    }

    pub(crate) fn toggle_goal(&self) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen
            .goal
            .as_ref()
            .is_some_and(|g| !g.finished() && !g.criteria.is_empty())
        {
            screen.goal_expanded = !screen.goal_expanded;
            screen.draw("")?;
        }
        Ok(())
    }

    pub fn activity(&self, state: TerminalState, activity: Option<String>) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen.state == state && screen.activity == activity {
            return Ok(());
        }
        if state.is_busy() && !screen.state.is_busy() {
            screen.busy_since = Some(Instant::now());
        }
        screen.state = state;
        screen.activity = activity;
        screen.draw("")
    }

    pub fn background(
        &self,
        rows: Vec<String>,
        count: usize,
        notices: &[String],
    ) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen.background == rows && screen.background_count == count && notices.is_empty() {
            return Ok(());
        }
        screen.background = rows;
        screen.background_count = count;
        screen.busy_since.get_or_insert_with(Instant::now);
        // Keep the active response's unfinished line separate from notifications.
        let (columns, _) = terminal::size()?;
        let width = usize::from(columns.saturating_sub(1));
        screen.draw(
            &notices
                .iter()
                .map(|line| {
                    let color = if line.contains('✓') {
                        Color::Green
                    } else {
                        Color::Yellow
                    };
                    format!("{}\n", accent(&fit(&format!("  {line}"), width), color))
                })
                .collect::<String>(),
        )
    }

    pub(crate) fn has_pending(&self) -> io::Result<bool> {
        Ok(self.screen()?.has_pending)
    }

    pub fn pending_input(&self, rows: Vec<String>, has_pending: bool) -> io::Result<()> {
        let mut screen = self.screen()?;
        screen.has_pending = has_pending;
        if screen.pending_input != rows {
            screen.pending_input = rows;
            screen.draw("")?;
        }
        Ok(())
    }

    pub(crate) fn edit(&self, prompt: &str, value: &str, cursor: usize) -> io::Result<()> {
        self.edit_menu(prompt, value, cursor, None)
    }

    pub(crate) fn edit_menu(
        &self,
        prompt: &str,
        value: &str,
        cursor: usize,
        menu: Option<Menu>,
    ) -> io::Result<()> {
        let mut screen = self.screen()?;
        if screen.menu == menu
            && screen.editor.as_ref().is_some_and(
                |(current_prompt, current_value, current_cursor)| {
                    current_prompt == prompt && current_value == value && *current_cursor == cursor
                },
            )
        {
            return Ok(());
        }
        screen.menu = menu;
        screen.editor = Some((prompt.to_owned(), value.to_owned(), cursor));
        screen.draw("")
    }

    pub(crate) fn finish_edit(&self, submitted: bool) -> io::Result<()> {
        let mut screen = self.screen()?;
        let (prompt, value, _) = screen.editor.take().unwrap_or_default();
        screen.menu = None;
        if screen.question.is_some() {
            // The question owns the transcript until the answer has been validated.
            return Ok(());
        }
        if submitted {
            if prompt == "> " && !value.trim().is_empty() {
                let (columns, _) = terminal::size()?;
                let rows = submitted_prompt(&value, usize::from(columns.saturating_sub(1)));
                return screen.draw_rows("", &rows);
            }
            screen.draw(&format!("{}{value}\n", clean(&prompt)))
        } else {
            screen.draw("")
        }
    }
}

fn color_diff_detail(detail: &str) -> String {
    let Some((prefix, stats)) = detail.rsplit_once(" · ") else {
        return detail.to_owned();
    };
    let Some((added, removed)) = stats.split_once('/') else {
        return detail.to_owned();
    };
    if added
        .strip_prefix('+')
        .and_then(|value| value.parse::<usize>().ok())
        .is_some()
        && removed
            .strip_prefix('-')
            .and_then(|value| value.parse::<usize>().ok())
            .is_some()
    {
        format!(
            "{prefix} · {}/{}",
            accent(added, Color::Green),
            accent(removed, Color::Red)
        )
    } else {
        detail.to_owned()
    }
}

fn submitted_prompt(value: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let heading = format!("You › {value}");
    let color = colors_enabled();
    heading
        .split('\n')
        .flat_map(|line| {
            if line.is_empty() {
                vec![String::new()]
            } else {
                wrap_tail(line, width, usize::MAX)
            }
        })
        .map(|line| {
            if color {
                let background = SetBackgroundColor(Color::Rgb {
                    r: 36,
                    g: 49,
                    b: 65,
                });
                let foreground = SetForegroundColor(Color::Rgb {
                    r: 235,
                    g: 242,
                    b: 250,
                });
                let padding = " ".repeat(width.saturating_sub(line.width()));
                format!("{background}{foreground}{line}{padding}{ResetColor}")
            } else {
                line
            }
        })
        .collect()
}

impl TerminalOutput {
    pub(crate) fn new(status: Option<TerminalStatus>) -> Self {
        Self {
            status,
            pending: Vec::new(),
            stdout: io::stdout(),
        }
    }
}

impl Write for TerminalOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.status.is_some() {
            self.pending.extend_from_slice(bytes);
            Ok(bytes.len())
        } else {
            self.stdout.write(bytes)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(status) = &self.status else {
            return self.stdout.flush();
        };
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut screen = status.screen()?;
        screen
            .partial
            .push_str(&String::from_utf8_lossy(&std::mem::take(&mut self.pending)));
        let complete = screen.partial.rfind('\n').map_or(0, |index| index + 1);
        let mut tail = screen.partial.split_off(complete);
        std::mem::swap(&mut screen.partial, &mut tail);
        screen.draw(&tail)
    }
}

impl Drop for TerminalOutput {
    fn drop(&mut self) {
        let _ = self.flush();
        if let Some(status) = &self.status
            && let Ok(mut screen) = status.screen()
        {
            screen.closed = true;
            let mut stdout = self.stdout.lock();
            let _ = screen.frame.clear(&mut stdout);
            if screen.cursor_hidden {
                let _ = queue!(stdout, Show);
            }
            let _ = write!(stdout, "{}", screen.partial);
            let _ = stdout.flush();
        }
    }
}

#[derive(Default)]
struct Screen {
    model: String,
    mode: String,
    context: String,
    session_label: String,
    goal: Option<GoalLine>,
    goal_expanded: bool,
    state: TerminalState,
    busy_since: Option<Instant>,
    last_spinner: Option<char>,
    cursor_hidden: bool,
    activity: Option<String>,
    background: Vec<String>,
    background_count: usize,
    pending_input: Vec<String>,
    has_pending: bool,
    partial: String,
    markdown: MarkdownPreview,
    editor: Option<(String, String, usize)>,
    menu: Option<Menu>,
    question: Option<question::Choices>,
    frame: Frame,
    closed: bool,
}

#[derive(Default)]
struct MarkdownPreview {
    source: String,
    preview: markdown::Preview,
    committed: usize,
    sent: usize,
    width: usize,
    dirty: bool,
}

impl MarkdownPreview {
    fn update(&mut self, width: usize) {
        if self.dirty || self.width != width {
            self.preview = markdown::preview(&self.source, width, self.committed);
            self.sent = 0;
            self.width = width;
            self.dirty = false;
        }
    }

    fn split(&mut self, available: usize) -> (&[String], &[String]) {
        let start = self.sent;
        if let Some((byte, rows)) = self.preview.overflow(available)
            && rows > self.sent
        {
            self.committed = byte;
            self.sent = rows;
        }
        let rows = &self.preview.rows;
        let visible = self.sent.max(rows.len().saturating_sub(available));
        (&rows[start..self.sent], &rows[visible..])
    }
}

impl Frame {
    fn clear(&mut self, output: &mut impl Write) -> io::Result<()> {
        if !self.rows.is_empty() {
            move_row(output, self.cursor.0, 0)?;
            queue!(output, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
            *self = Frame::default();
        }
        Ok(())
    }
}

impl Screen {
    fn idle_label(&self, width: usize) -> Option<String> {
        (!self.session_label.is_empty() && self.goal.as_ref().is_none_or(GoalLine::finished))
            .then(|| accent(&fit(&self.session_label, width), Color::Cyan))
    }

    fn draw(&mut self, transcript: &str) -> io::Result<()> {
        self.draw_rows(transcript, &[])
    }

    fn draw_rows(&mut self, transcript: &str, committed: &[String]) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        let (columns, height) = terminal::size()?;
        let width = usize::from(columns.saturating_sub(1));
        let mut output = Vec::new();
        if !transcript.is_empty() || self.frame.size != (columns, height) {
            // A terminal can clamp the cursor when the viewport shrinks.
            // Do not move it farther than the new viewport when clearing the old tail.
            self.frame.cursor.0 = self.frame.cursor.0.min(height.saturating_sub(1));
            self.frame.clear(&mut output)?;
            for line in transcript.split_terminator('\n') {
                queue!(output, Print(line.trim_end_matches('\r')), Print("\r\n"))?;
            }
        }
        let answering = self.question.is_some();
        let goal = self
            .goal
            .as_ref()
            .filter(|g| !answering && height >= 3 && !g.finished());
        let label = if !answering && height >= 3 {
            self.idle_label(width)
        } else {
            None
        };
        let footer_height = 1 + u16::from(goal.is_some() || label.is_some());
        let draft = self
            .editor
            .as_ref()
            .filter(|_| height > 1)
            .map(|(prompt, value, cursor)| {
                draft::Layout::new(prompt, value, *cursor, width)
                    .visible(usize::from(height.saturating_sub(footer_height + 1)).max(1))
            });
        let prompt_rows = draft.as_ref().map_or(0, |(rows, _, _)| rows.len() as u16);
        // Leave one transcript row on screen when a long preview fills the terminal.
        let body_rows = usize::from(height.saturating_sub(1 + footer_height + prompt_rows));
        let suggestions = self
            .menu
            .as_ref()
            .filter(|_| !answering)
            .map_or_else(Vec::new, |menu| {
                menu.rows(width, body_rows.min(usize::from(height) / 2))
            });
        let body_rows = body_rows.saturating_sub(suggestions.len());
        let spinner = self.spinner();
        let goal_rows = goal.map_or_else(
            || label.into_iter().collect(),
            |goal| {
                let available = if self.goal_expanded && self.menu.is_none() {
                    body_rows.saturating_sub(2).min(usize::from(height) / 2)
                } else {
                    0
                };
                goal.rows(width, available, spinner)
            },
        );
        let body_rows = body_rows.saturating_sub(goal_rows.len().saturating_sub(1));
        let choices = self.question.as_ref().map_or_else(Vec::new, |question| {
            question.rows(
                width,
                body_rows,
                self.menu.as_ref().and_then(|m| m.selected),
                self.editor.as_ref().map_or("", |(_, value, _)| value),
            )
        });
        let body_rows = body_rows.saturating_sub(choices.len());
        let hint = self.editor.as_ref().and_then(|(prompt, _, _)| match () {
            _ if self.menu.is_some() && prompt == "> " => {
                Some("  ↑↓ select · Tab complete · Enter accept · Esc close")
            }
            _ if self.menu.is_some() => Some("  ↑↓ select · Enter accept · Esc back"),
            _ if prompt == "Edit > " => Some("  Enter save · Esc cancel"),
            _ if prompt == "Confirm > " => Some("  yes approve · Esc deny"),
            _ if prompt != "> " => None,
            _ if self.state.is_busy() && self.has_pending => {
                Some("  Enter steer · / commands · ↑ edit · Esc stop")
            }
            _ if self.state.is_busy() => Some("  Enter steer · / commands · Esc stop"),
            _ if self.has_pending => Some("  Enter send · / commands · ↑ edit"),
            _ => Some("  Enter send · / commands"),
        });
        let pending = self
            .pending_input
            .iter()
            .map(String::as_str)
            .chain(hint)
            .take(if answering {
                0
            } else {
                body_rows.saturating_sub(1)
            });
        let body_rows = body_rows.saturating_sub(pending.clone().count());
        let activity = self
            .activity
            .iter()
            .chain(&self.background)
            .take(if answering { 0 } else { body_rows.min(4) });
        let response_rows = body_rows.saturating_sub(activity.clone().count());
        let footer = self.footer(width, spinner.filter(|_| self.state.is_busy()));
        // A paused streaming response belongs above the question, never between
        // its text and choices. Keep its offsets intact until editing finishes.
        let (overflow, preview) = if answering {
            (&[][..], &[][..])
        } else {
            self.markdown.update(width);
            self.markdown.split(response_rows)
        };
        let count = committed.len() + overflow.len();
        let committed = committed.iter().chain(overflow);
        let mut rows = preview.to_vec();
        let response = wrap_tail(
            &self.partial,
            width,
            if answering {
                0
            } else {
                response_rows.saturating_sub(preview.len())
            },
        );
        rows.extend(response.iter().map(|line| fit(line, width)));
        rows.extend(activity.map(|line| activity_row(line, width, spinner)));
        rows.extend(pending.map(|line| {
            if Some(line) == hint {
                return key_hint(line, width);
            }
            accent(
                &fit(line, width),
                if line.starts_with("  ? ") {
                    Color::Yellow
                } else {
                    Color::DarkGrey
                },
            )
        }));
        rows.extend(goal_rows);
        rows.extend(choices);
        let mut cursor_row = rows.len() as u16;
        let cursor_column = if let Some((mut draft, row, column)) = draft {
            if let Some(menu) = &self.menu
                && menu.selected == Some(0)
                && !menu.ghost.is_empty()
            {
                let remaining = width.saturating_sub(draft[row].width());
                draft[row].push_str(&accent(&fit(&menu.ghost, remaining), Color::DarkGrey));
            }
            cursor_row += row as u16;
            rows.extend(draft);
            column
        } else {
            0
        };
        rows.extend(suggestions);
        rows.push(footer);
        let frame = Frame {
            size: (columns, height),
            rows,
            cursor: (cursor_row, cursor_column),
        };
        if count == 0 {
            frame.paint(&self.frame, &mut output)?;
        } else if count + frame.rows.len() <= usize::from(height) {
            // Keep the preview in place when it becomes part of the transcript.
            let rows = committed.chain(&frame.rows).cloned().collect();
            Frame {
                rows,
                cursor: (frame.cursor.0 + count as u16, frame.cursor.1),
                ..Frame::default()
            }
            .paint(&self.frame, &mut output)?;
        } else {
            self.frame.clear(&mut output)?;
            for line in committed {
                queue!(output, Print(line), Print("\r\n"))?;
            }
            frame.paint(&self.frame, &mut output)?;
        }
        let hide_cursor = self.state.is_busy() && self.editor.is_none();
        if hide_cursor != self.cursor_hidden {
            if hide_cursor {
                queue!(output, Hide)?;
            } else {
                queue!(output, Show)?;
            }
        }
        if !output.is_empty() {
            // Terminals that support synchronized updates present the whole patch
            // at once. Elsewhere, only the changed rows have been touched.
            let mut frame_bytes = Vec::new();
            queue!(frame_bytes, BeginSynchronizedUpdate)?;
            frame_bytes.append(&mut output);
            queue!(frame_bytes, EndSynchronizedUpdate)?;
            let mut stdout = io::stdout().lock();
            stdout.write_all(&frame_bytes)?;
            stdout.flush()?;
        }
        self.frame = frame;
        self.last_spinner = spinner;
        self.cursor_hidden = hide_cursor;
        Ok(())
    }

    fn spinner(&self) -> Option<char> {
        const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
        if !self.state.is_busy() && !self.background.iter().any(|line| line.starts_with("  • ")) {
            return None;
        }
        self.busy_since.map(|start| {
            FRAMES[(start.elapsed().as_millis() / 120 % FRAMES.len() as u128) as usize]
        })
    }

    fn footer(&self, width: usize, spinner: Option<char>) -> String {
        let phase = if self.question.is_some() {
            TerminalState::WaitingForAnswer
        } else {
            self.state
        };
        let state = match spinner {
            Some(spinner) if phase.is_busy() => format!("{spinner} {}", phase.label()),
            _ => phase.label().to_owned(),
        };
        let plain = self.footer_text(width, &state);
        if !colors_enabled() {
            return plain;
        }
        let color = if phase.needs_input() {
            Color::Yellow
        } else if self.state.is_busy() {
            Color::Cyan
        } else {
            Color::Green
        };
        let padding = " ".repeat(width.saturating_sub(plain.width()));
        let background = SetBackgroundColor(Color::Rgb {
            r: 27,
            g: 34,
            b: 43,
        });
        let foreground = SetForegroundColor(Color::Rgb {
            r: 211,
            g: 220,
            b: 232,
        });
        let styled = if let Some(start) = plain.find(&state) {
            let end = start + state.len();
            format!(
                "{}{color}{}{foreground}{}",
                &plain[..start],
                &plain[start..end],
                &plain[end..],
                color = SetForegroundColor(color)
            )
        } else {
            plain
        };
        format!("{background}{foreground}{styled}{padding}{ResetColor}")
    }

    fn footer_text(&self, width: usize, state: &str) -> String {
        let context = if self.context.is_empty() {
            String::new()
        } else {
            format!(" · {}", self.context)
        };
        let details = format!(" {state} · {} · {}{context} · ", self.mode, self.model);
        let full = format!("{details}{} in background ", self.background_count);
        if full.width() <= width {
            return full;
        }
        let prefix = format!("{state} · {} · ", self.mode);
        let suffix = format!("{context} · {} bg", self.background_count);
        let remaining = width.saturating_sub(prefix.width() + suffix.width());
        if remaining == 0 {
            return fit(
                &format!("{} · {state}{context} · {}", self.mode, self.model),
                width,
            );
        }
        format!("{prefix}{}{suffix}", fit(&self.model, remaining))
    }
}

fn colors_enabled() -> bool {
    !std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
}

fn accent(text: &str, color: Color) -> String {
    if colors_enabled() {
        format!("{}{text}{ResetColor}", SetForegroundColor(color))
    } else {
        text.to_owned()
    }
}

fn activity_row(line: &str, width: usize, spinner: Option<char>) -> String {
    let (marker, label, color) = if let Some(label) = line.strip_prefix("  • ") {
        (spinner.unwrap_or('•'), label, Color::Cyan)
    } else if let Some(label) = line.strip_prefix("  ? ") {
        ('?', label, Color::Yellow)
    } else if let Some(label) = line.strip_prefix("  ○ ") {
        ('○', label, Color::Yellow)
    } else {
        return fit(line, width);
    };
    if width < 5 {
        return fit(line, width);
    }
    format!(
        "  {} {}",
        accent(&marker.to_string(), color),
        fit(label, width - 4)
    )
}

#[derive(Default)]
struct Frame {
    size: (u16, u16),
    rows: Vec<String>,
    cursor: (u16, u16),
}

impl Frame {
    fn paint(&self, previous: &Self, output: &mut impl Write) -> io::Result<()> {
        let mut row = previous.cursor.0;
        let mut moved = false;
        let mut allocated = previous.rows.len().saturating_sub(1) as u16;
        for index in 0..self.rows.len().max(previous.rows.len()) {
            let next = self.rows.get(index);
            let old = previous.rows.get(index);
            if next == old {
                continue;
            }
            let target = index as u16;
            if target > allocated {
                move_row(output, row, allocated)?;
                // Newlines can scroll the real buffer, unlike cursor-down.
                queue!(
                    output,
                    Print("\r\n".repeat(usize::from(target - allocated)))
                )?;
                allocated = target;
            } else {
                move_row(output, row, target)?;
            }
            queue!(
                output,
                MoveToColumn(0),
                Print(next.map_or("", String::as_str))
            )?;
            if old.is_some() {
                queue!(output, Clear(ClearType::UntilNewLine))?;
            }
            row = target;
            moved = true;
        }
        if moved || self.cursor != previous.cursor {
            move_row(output, row, self.cursor.0)?;
            queue!(output, MoveToColumn(self.cursor.1))?;
        }
        Ok(())
    }
}

fn move_row(output: &mut impl Write, from: u16, to: u16) -> io::Result<()> {
    if from > to {
        queue!(output, MoveUp(from - to))?;
    } else if to > from {
        queue!(output, MoveDown(to - from))?;
    }
    Ok(())
}

fn key_hint(line: &str, width: usize) -> String {
    fit(line, width)
        .split_inclusive(' ')
        .map(|word| {
            let color = match word.trim() {
                "↑↓" | "↑" | "Enter" | "Tab" | "Esc" | "/" => Color::Cyan,
                _ => Color::DarkGrey,
            };
            accent(word, color)
        })
        .collect()
}

pub(crate) fn divider(label: &str, width: usize) -> String {
    if width < 5 {
        return "─".repeat(width);
    }
    let label = fit(label, width - 4);
    let bars = width - label.width() - 2;
    format!(
        "{} {label} {}",
        "─".repeat(bars / 2),
        "─".repeat(bars - bars / 2)
    )
}

#[test]
fn divider_fills_one_row_even_in_narrow_terminals() {
    for width in 0..100 {
        let line = divider("Сжатие\n漢字…", width);
        assert_eq!(line.width(), width);
        assert!(!line.contains('\n'));
    }
}

fn fit(text: &str, width: usize) -> String {
    let text = clean(text);
    if text.width() <= width {
        return text;
    }
    let mut used = 0;
    let mut fitted: String = text
        .graphemes(true)
        .take_while(|grapheme| {
            used += grapheme.width();
            used < width
        })
        .collect();
    if width > 0 {
        fitted.push('…');
    }
    fitted
}

fn clean(text: &str) -> String {
    text.replace('\t', "    ")
        .chars()
        .filter(|ch| !ch.is_control())
        .collect()
}

// Keep the recent portion of a long streaming line visible until its newline.
fn wrap_tail(text: &str, width: usize, rows: usize) -> Vec<String> {
    if text.is_empty() || width == 0 || rows == 0 {
        return Vec::new();
    }
    let text = clean(text);
    let mut lines = std::collections::VecDeque::new();
    let mut line = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let (grapheme, next) = if grapheme.width() > width {
            ("…", 1)
        } else {
            (grapheme, grapheme.width())
        };
        if used + next > width && !line.is_empty() {
            if lines.len() == rows {
                lines.pop_front();
            }
            lines.push_back(std::mem::take(&mut line));
            used = 0;
        }
        line.push_str(grapheme);
        used += next;
    }
    if lines.len() == rows {
        lines.pop_front();
    }
    lines.push_back(line);
    lines.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_label_returns_when_goal_finishes() {
        let mut screen = Screen {
            session_label: "#7 · Сессия".into(),
            ..Default::default()
        };
        let label = screen.idle_label(80).unwrap();
        assert!(label.contains("#7 · Сессия"));
        for state in [
            goal::Mark::Active,
            goal::Mark::Verified,
            goal::Mark::Cancelled,
        ] {
            screen.goal = Some(GoalLine {
                id: 1,
                title: "Goal".into(),
                state,
                criteria: vec![],
            });
            assert_eq!(
                screen.idle_label(80).as_ref(),
                (state != goal::Mark::Active).then_some(&label)
            );
        }
    }

    #[test]
    fn streaming_scrolls_before_finish_and_commits_each_row_once() {
        let mut response = MarkdownPreview::default();
        let mut history = Vec::new();
        for chunk in [
            "# Heading\n\n",
            "First paragraph with enough words to span several rows and more.\n\n",
            "- first\n- second\n- third\n- fourth\n",
            "\n```rust\n",
            "one\ntwo\nthree\nfour\n",
            "five\nsix\n```\n\n",
            "End of the answer.",
        ] {
            response.source.push_str(chunk);
            response.dirty = true;
            response.update(16);
            let (overflow, visible) = response.split(3);
            history.extend_from_slice(overflow);
            let mut display = history.clone();
            display.extend_from_slice(visible);
            assert_eq!(display, markdown::render(&response.source, 16));
            assert!(response.split(3).0.is_empty());
        }
        assert!(history.len() > 10);
        history.extend_from_slice(&response.preview.rows[response.sent..]);
        assert_eq!(history, markdown::render(&response.source, 16));
    }

    #[test]
    fn short_deltas_preserve_all_lines_in_lists_code_and_tables() {
        for source in [
            "- one\n- two\n- three\n- four\n- five\n- six\n",
            "```rust\none\ntwo\nthree\nfour\nfive\nsix\n```\n",
            "| n | value |\n| --- | --- |\n| 1 | a |\n| 2 | b |\n| 3 | c |\n| 4 | d |\n",
            "Первый абзац текста.\n\nВторой абзац текста.\n\nПоследний абзац.",
        ] {
            let mut response = MarkdownPreview::default();
            let mut history = Vec::new();
            for ch in source.chars() {
                response.source.push(ch);
                response.dirty = true;
                response.update(16);
                history.extend_from_slice(response.split(2).0);
            }
            assert!(!history.is_empty());
            history.extend_from_slice(&response.preview.rows[response.sent..]);
            assert_eq!(history, markdown::render(source, 16));
        }
    }

    #[test]
    fn resize_reflows_only_uncommitted_text() {
        let mut response = MarkdownPreview {
            source: "абвгдежзиклмнопрстуфхцчш".into(),
            ..MarkdownPreview::default()
        };
        let mut history = String::new();
        for width in [5, 3, 12] {
            response.update(width);
            let (overflow, visible) = response.split(2);
            history.push_str(&overflow.concat());
            assert_eq!(format!("{history}{}", visible.concat()), response.source);
        }
    }

    #[test]
    fn streaming_update_rewrites_only_the_changed_row() -> io::Result<()> {
        let mut previous = Frame {
            rows: vec!["Heading".into(), "partial".into(), "Responding".into()],
            cursor: (2, 0),
            ..Frame::default()
        };
        let next = Frame {
            rows: vec![
                "Heading".into(),
                "partial answer".into(),
                "Responding".into(),
            ],
            cursor: (2, 0),
            ..Frame::default()
        };
        let mut output = Vec::new();
        next.paint(&previous, &mut output)?;
        let written = String::from_utf8_lossy(&output);
        assert!(written.contains("partial answer"));
        assert!(!written.contains("Heading"));
        assert!(!written.contains("Responding"));
        assert!(!written.contains("\x1b[J"));
        output.clear();
        next.paint(&next, &mut output)?;
        assert!(output.is_empty());
        previous.cursor = (2, 1);
        previous.paint(&next, &mut output)?;
        assert!(String::from_utf8_lossy(&output).ends_with("\x1b[2G"));
        Ok(())
    }

    #[test]
    fn narrow_status_retains_mode_and_background_count() {
        let screen = Screen {
            state: TerminalState::Responding,
            mode: "read-write".into(),
            model: "a-long-model-identifier".into(),
            background_count: 2,
            ..Screen::default()
        };
        let footer = screen.footer_text(40, "Responding");
        assert!(footer.width() <= 40);
        assert!(footer.contains("Responding · read-write · a-long"));
        assert!(footer.ends_with("2 bg"));
    }

    #[test]
    fn live_task_label_stays_in_place_when_spinner_changes() {
        let first = activity_row("  • Process #0 · running", 72, Some('⠋'));
        let second = activity_row("  • Process #0 · running", 72, Some('⠙'));
        assert_eq!(first.replace('⠋', "⠙"), second);
        assert_eq!(
            activity_row("  ○ Process #1 · queued", 72, Some('⠋')),
            activity_row("  ○ Process #1 · queued", 72, Some('⠙'))
        );
        assert_eq!(wrap_tail("漢字", 1, 2), ["…", "…"]);
    }

    #[test]
    fn spinner_stops_when_the_user_needs_to_act() {
        let mut screen = Screen {
            state: TerminalState::WaitingForModel,
            busy_since: Some(Instant::now()),
            ..Screen::default()
        };
        assert!(screen.spinner().is_some());
        screen.state = TerminalState::WaitingForApproval;
        assert!(screen.spinner().is_none());
        screen.state = TerminalState::Ready;
        assert!(screen.spinner().is_none());
    }
}
