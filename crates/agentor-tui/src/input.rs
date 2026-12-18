use std::io::{self, BufRead, IsTerminal, Write};

use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute, terminal,
};
use tui_input::{Input, InputRequest, backend::crossterm::EventHandler};

use crate::{TerminalOutput, TerminalStatus};

pub enum PromptLine {
    Submitted(String),
    Interrupted,
    Eof,
}

/// A keyboard action while a model turn owns the foreground.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnAction {
    Cancel,
    Detach,
    Submit(String),
    Queue(String),
    Urgent(String),
    Recall,
}

/// Reads a single submission. Only chat prompts opt in to recall history.
pub trait PromptInput {
    fn read_prompt(
        &mut self,
        output: &mut impl Write,
        prompt: &str,
        remember: bool,
    ) -> io::Result<PromptLine>;

    /// `None` means Ctrl+B detached the turn without deciding this request.
    fn read_turn_confirmation(
        &mut self,
        output: &mut impl Write,
    ) -> io::Result<Option<PromptLine>> {
        let prompt = if self.is_interactive() {
            "Confirm > "
        } else {
            ""
        };
        self.read_prompt(output, prompt, false).map(Some)
    }

    fn is_interactive(&self) -> bool {
        false
    }

    fn status(&self) -> Option<TerminalStatus> {
        None
    }

    fn poll_turn_action(&mut self) -> io::Result<Option<TurnAction>> {
        Ok(None)
    }

    fn restore_draft(&mut self, _text: String) {}
    fn select_chat(&mut self, _id: i64) {}
}

impl<R: BufRead> PromptInput for R {
    fn read_prompt(
        &mut self,
        output: &mut impl Write,
        prompt: &str,
        _remember: bool,
    ) -> io::Result<PromptLine> {
        write!(output, "{prompt}")?;
        output.flush()?;
        let mut line = String::new();
        Ok(if self.read_line(&mut line)? == 0 {
            PromptLine::Eof
        } else {
            PromptLine::Submitted(line)
        })
    }
}

/// Uses the main terminal buffer when stdin and stdout are terminals.
/// Redirected input and output use the original line-oriented protocol.
pub struct TerminalInput {
    status: Option<TerminalStatus>,
    history: Vec<String>,
    draft: Input,
    editing: EditState,
    chat: i64,
    drafts: std::collections::HashMap<i64, Input>,
}

impl TerminalInput {
    pub fn open() -> (Self, TerminalOutput) {
        let status = (io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && std::env::var_os("TERM").as_deref() != Some(std::ffi::OsStr::new("dumb")))
        .then(TerminalStatus::new);
        let output = TerminalOutput::new(status.clone());
        (
            Self {
                status,
                history: Vec::new(),
                draft: Input::default(),
                editing: EditState::default(),
                chat: 0,
                drafts: Default::default(),
            },
            output,
        )
    }
}

impl PromptInput for TerminalInput {
    fn read_prompt(
        &mut self,
        output: &mut impl Write,
        prompt: &str,
        remember: bool,
    ) -> io::Result<PromptLine> {
        let Some(status) = &self.status else {
            return io::stdin().lock().read_prompt(output, prompt, remember);
        };
        output.flush()?;
        let _raw = RawInput::open()?;
        let history = if remember {
            self.history.as_slice()
        } else {
            &[]
        };
        let mut editor = if remember {
            std::mem::take(&mut self.draft)
        } else {
            Input::default()
        };
        let mut separate = EditState::default();
        let result = edit_line(
            status,
            prompt,
            history,
            &mut editor,
            if remember {
                Shortcut::Chat
            } else {
                Shortcut::None
            },
            if remember {
                &mut self.editing
            } else {
                &mut separate
            },
        );
        if remember {
            self.editing.reset();
        }
        if matches!(&result, Ok(EditResult::TurnCommand)) {
            self.draft = editor;
            status.finish_edit(false)?;
            let command = edit_line(
                status,
                "/turn ",
                &[],
                &mut Input::default(),
                Shortcut::None,
                &mut EditState::default(),
            );
            status.finish_edit(matches!(&command, Ok(EditResult::Submitted(_))))?;
            return Ok(match command? {
                EditResult::Submitted(command) => PromptLine::Submitted(format!("/turn {command}")),
                _ => PromptLine::Interrupted,
            });
        }
        let result = result.map(|line| match line {
            EditResult::Submitted(line) => PromptLine::Submitted(line),
            EditResult::Eof => PromptLine::Eof,
            EditResult::Recall => PromptLine::Submitted("/queue edit\n".into()),
            _ => PromptLine::Interrupted,
        });
        status.finish_edit(matches!(&result, Ok(PromptLine::Submitted(_))))?;
        if let Ok(PromptLine::Submitted(line)) = &result {
            let entry = line.strip_suffix('\n').unwrap_or(line);
            if remember
                && !entry.trim().is_empty()
                && self.history.last().is_none_or(|last| last != entry)
            {
                self.history.push(entry.to_owned());
            }
        }
        result
    }

    fn read_turn_confirmation(
        &mut self,
        output: &mut impl Write,
    ) -> io::Result<Option<PromptLine>> {
        let Some(status) = &self.status else {
            return io::stdin().lock().read_turn_confirmation(output);
        };
        output.flush()?;
        let _raw = RawInput::open()?;
        let result = edit_line(
            status,
            "Confirm > ",
            &[],
            &mut Input::default(),
            Shortcut::Detach,
            &mut EditState::default(),
        );
        status.finish_edit(matches!(&result, Ok(EditResult::Submitted(_))))?;
        Ok(match result? {
            EditResult::Detach => None,
            EditResult::Submitted(line) => Some(PromptLine::Submitted(line)),
            EditResult::Eof => Some(PromptLine::Eof),
            _ => Some(PromptLine::Interrupted),
        })
    }

    fn is_interactive(&self) -> bool {
        self.status.is_some()
    }

    fn status(&self) -> Option<TerminalStatus> {
        self.status.clone()
    }

    fn poll_turn_action(&mut self) -> io::Result<Option<TurnAction>> {
        let Some(status) = &self.status else {
            return Ok(None);
        };
        status.refresh()?;
        let result = edit_line(
            status,
            "> ",
            &self.history,
            &mut self.draft,
            Shortcut::Running,
            &mut self.editing,
        )?;
        let action = match result {
            EditResult::Idle => return Ok(None),
            EditResult::Interrupted | EditResult::Eof => TurnAction::Cancel,
            EditResult::Detach => TurnAction::Detach,
            EditResult::Recall => TurnAction::Recall,
            EditResult::TurnCommand => return Ok(None),
            EditResult::Submitted(_) | EditResult::Queue | EditResult::Urgent => {
                let text = std::mem::take(&mut self.draft).value().to_owned();
                if text.trim().is_empty() {
                    return Ok(None);
                }
                if self.history.last() != Some(&text) {
                    self.history.push(text.clone());
                }
                status.edit("> ", "", 0)?;
                match result {
                    EditResult::Queue => TurnAction::Queue(text),
                    EditResult::Urgent => TurnAction::Urgent(text),
                    _ => TurnAction::Submit(text),
                }
            }
        };
        self.editing.reset();
        Ok(Some(action))
    }

    fn restore_draft(&mut self, text: String) {
        self.draft = Input::from(text);
        self.editing.reset();
    }

    fn select_chat(&mut self, id: i64) {
        if self.chat != id {
            self.drafts
                .insert(self.chat, std::mem::take(&mut self.draft));
            self.draft = self.drafts.remove(&id).unwrap_or_default();
            self.editing = EditState::default();
            self.chat = id;
        }
    }
}

/// Restores the terminal's input mode when the outermost reader finishes.
pub struct RawInput(bool);

impl RawInput {
    pub fn open() -> io::Result<Self> {
        if terminal::is_raw_mode_enabled()? {
            return Ok(Self(false));
        }
        terminal::enable_raw_mode()?;
        let guard = Self(true);
        if let Err(error) = execute!(io::stdout(), EnableBracketedPaste)
            && error.kind() != io::ErrorKind::Unsupported
        {
            return Err(error);
        }
        Ok(guard)
    }
}

impl Drop for RawInput {
    fn drop(&mut self) {
        if self.0 {
            let _ = execute!(io::stdout(), DisableBracketedPaste);
            let _ = terminal::disable_raw_mode();
        }
    }
}

#[derive(Default)]
struct EditState {
    index: Option<usize>,
    draft: Input,
    pending: Option<Event>,
    last_text: Option<std::time::Instant>,
    pasting: bool,
}

impl EditState {
    fn reset(&mut self) {
        *self = Self {
            pending: self.pending.take(),
            ..Self::default()
        };
    }
}

enum EditResult {
    Idle,
    Queue,
    Recall,
    Urgent,
    Submitted(String),
    Interrupted,
    Eof,
    TurnCommand,
    Detach,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shortcut {
    None,
    Chat,
    Running,
    Detach,
}

fn edit_line(
    status: &TerminalStatus,
    prompt: &str,
    history: &[String],
    editor: &mut Input,
    shortcut: Shortcut,
    state: &mut EditState,
) -> io::Result<EditResult> {
    use std::time::{Duration, Instant};

    // Some consoles deliver a paste as ordinary key events rather than Event::Paste.
    const BURST: Duration = Duration::from_millis(40);
    let running = shortcut == Shortcut::Running;
    let mut history_index = state.index.unwrap_or(history.len());
    let mut pending = state.pending.take();
    let mut last_text = state.last_text;
    let mut pasting = state.pasting;
    loop {
        if pending.is_none() && (last_text.is_none() || !event::poll(Duration::ZERO)?) {
            status.edit(prompt, editor.value(), editor.cursor())?;
            if running && !event::poll(Duration::ZERO)? {
                state.index = Some(history_index);
                state.last_text = last_text;
                state.pasting = pasting;
                return Ok(EditResult::Idle);
            }
        }
        let event = match pending.take() {
            Some(event) => event,
            None => event::read()?,
        };
        let recent = last_text.is_some_and(|last| last.elapsed() < BURST);
        pasting &= recent;
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => match (key.code, key.modifiers)
            {
                (KeyCode::Enter, KeyModifiers::NONE) => {
                    if !pasting {
                        let end = Instant::now() + BURST;
                        while event::poll(end.saturating_duration_since(Instant::now()))? {
                            let next = event::read()?;
                            if matches!(next, Event::Key(key) if key.kind == KeyEventKind::Release)
                            {
                                continue;
                            }
                            pasting = (recent || editor.value().is_empty())
                                && matches!(next, Event::Key(key) if matches!(key.code, KeyCode::Char(_) | KeyCode::Tab | KeyCode::Enter)
                                && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT));
                            pending = Some(next);
                            break;
                        }
                    }
                    if pasting {
                        editor.handle(InputRequest::InsertChar('\n'));
                        last_text = Some(Instant::now());
                        continue;
                    }
                    status.edit(prompt, editor.value(), editor.cursor())?;
                    state.pending = pending;
                    return Ok(EditResult::Submitted(format!("{}\n", editor.value())));
                }
                // Windows reports the character in the active keyboard layout.
                (KeyCode::Char('g' | 'п'), KeyModifiers::CONTROL)
                    if key.kind == KeyEventKind::Press =>
                {
                    status.toggle_goal()?
                }
                (KeyCode::Char('q' | 'й'), KeyModifiers::CONTROL) if running => {
                    return Ok(EditResult::Queue);
                }
                (KeyCode::Enter | KeyCode::Char('s' | 'ы'), KeyModifiers::CONTROL) if running => {
                    return Ok(EditResult::Urgent);
                }
                (KeyCode::Up, KeyModifiers::NONE)
                    if editor.value().is_empty()
                        && matches!(shortcut, Shortcut::Chat | Shortcut::Running)
                        && status.has_pending()? =>
                {
                    return Ok(EditResult::Recall);
                }
                (KeyCode::Char('t' | 'е'), KeyModifiers::CONTROL) if shortcut == Shortcut::Chat => {
                    return Ok(EditResult::TurnCommand);
                }
                (KeyCode::Char('b' | 'и'), KeyModifiers::CONTROL)
                    if running || shortcut == Shortcut::Detach =>
                {
                    return Ok(EditResult::Detach);
                }
                (KeyCode::Enter, KeyModifiers::ALT | KeyModifiers::SHIFT) => {
                    editor.handle(InputRequest::InsertChar('\n'));
                }
                (KeyCode::Esc, KeyModifiers::NONE)
                | (KeyCode::Char('c' | 'с'), KeyModifiers::CONTROL) => {
                    return Ok(EditResult::Interrupted);
                }
                (KeyCode::Char('d' | 'в'), KeyModifiers::CONTROL) if editor.value().is_empty() => {
                    return Ok(EditResult::Eof);
                }
                (KeyCode::Char('d' | 'в'), KeyModifiers::CONTROL) => {
                    editor.handle(InputRequest::DeleteNextChar);
                }
                (KeyCode::Up | KeyCode::Down, KeyModifiers::NONE)
                    if editor.value().contains('\n') =>
                {
                    move_draft_line(editor, key.code == KeyCode::Down);
                }
                (KeyCode::Up, KeyModifiers::NONE) if history_index > 0 => {
                    if history_index == history.len() {
                        state.draft = editor.clone();
                    }
                    history_index -= 1;
                    *editor = Input::from(history[history_index].clone());
                }
                (KeyCode::Down, KeyModifiers::NONE) if history_index < history.len() => {
                    history_index += 1;
                    *editor = history
                        .get(history_index)
                        .map_or_else(|| state.draft.clone(), |line| Input::from(line.clone()));
                }
                (KeyCode::Tab, KeyModifiers::NONE) if pasting => {
                    editor.handle(InputRequest::InsertChar('\t'));
                    last_text = Some(Instant::now());
                }
                _ => {
                    if editor.handle_event(&event).is_some() && matches!(key.code, KeyCode::Char(_))
                    {
                        last_text = Some(Instant::now());
                    }
                }
            },
            Event::Paste(text) => {
                insert_paste(editor, &text);
            }
            Event::Resize(_, _) => status.redraw()?,
            _ => {}
        }
    }
}

fn insert_paste(editor: &mut Input, text: &str) {
    let text: String = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    let cursor = editor.cursor();
    let mut value = editor.value().to_owned();
    let byte = value
        .char_indices()
        .nth(cursor)
        .map_or(value.len(), |(byte, _)| byte);
    value.insert_str(byte, &text);
    *editor = Input::from(value).with_cursor(cursor + text.chars().count());
}

fn move_draft_line(editor: &mut Input, down: bool) {
    let value = editor.value();
    let byte = value
        .char_indices()
        .nth(editor.cursor())
        .map_or(value.len(), |(byte, _)| byte);
    let start = value[..byte].rfind('\n').map_or(0, |position| position + 1);
    let column = value[start..byte].chars().count();
    let next = if down {
        value[byte..].find('\n').map(|position| byte + position + 1)
    } else {
        start
            .checked_sub(1)
            .map(|end| value[..end].rfind('\n').map_or(0, |position| position + 1))
    };
    if let Some(next) = next {
        let width = value[next..]
            .split('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count();
        editor.handle(InputRequest::SetCursor(
            value[..next].chars().count() + column.min(width),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_preserves_newlines_and_inserts_at_the_unicode_cursor() {
        let mut draft = Input::from("я!".to_owned()).with_cursor(1);
        insert_paste(&mut draft, "one\r\n\ttwo\rthree\x1b");
        assert_eq!(draft.value(), "яone\n\ttwo\nthree!");
        assert_eq!(draft.cursor(), 15);
        move_draft_line(&mut draft, false);
        assert_eq!(draft.cursor(), 9);
    }
}
