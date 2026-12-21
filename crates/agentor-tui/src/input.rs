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

    /// Poll chat in raw mode. A pending draft survives a switch to turn input.
    fn poll_chat_prompt(
        &mut self,
        output: &mut impl Write,
        prompt: &str,
    ) -> io::Result<Option<PromptLine>> {
        self.read_prompt(output, prompt, true).map(Some)
    }

    /// `None` allows a host to detach without deciding this request.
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
    fn suggestions(&mut self, _provider: crate::Suggest) {}
    /// Options for the next non-chat prompt only. Never affect transaction confirmations.
    fn answer_choices(&mut self, _options: Vec<String>) {}
    fn prefill_prompt(&mut self, _text: String) {}
    /// Close the next temporary prompt if its owner withdraws the question.
    fn while_pending(&mut self, _pending: Box<dyn Fn() -> bool + Send>) {}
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
    prefill: String,
    pending_question: Option<Box<dyn Fn() -> bool + Send>>,
    options: Vec<String>,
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
                options: Vec::new(),
                prefill: String::new(),
                pending_question: None,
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

impl TerminalInput {
    fn read_line(
        &mut self,
        output: &mut impl Write,
        prompt: &str,
        remember: bool,
        poll: bool,
    ) -> io::Result<Option<PromptLine>> {
        let Some(status) = &self.status else {
            return io::stdin()
                .lock()
                .read_prompt(output, prompt, remember)
                .map(Some);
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
            Input::from(std::mem::take(&mut self.prefill))
        };
        let mut separate = EditState {
            pending_question: self.pending_question.take(),
            ..Default::default()
        };
        if !remember && !self.options.is_empty() {
            separate.completion =
                crate::completion::Completion::answers(std::mem::take(&mut self.options));
        }
        let result = edit_line(
            status,
            prompt,
            history,
            &mut editor,
            if poll {
                Shortcut::PollChat
            } else if remember {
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
        if matches!(result, Ok(EditResult::Idle)) {
            self.draft = editor;
            return Ok(None);
        }
        if remember {
            self.editing.reset();
        }
        let result = result.map(|line| match line {
            EditResult::Submitted(line) => PromptLine::Submitted(line),
            EditResult::PasteImage => {
                self.draft = editor;
                PromptLine::Submitted("/paste\n".into())
            }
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
        result.map(Some)
    }
}

impl PromptInput for TerminalInput {
    fn prefill_prompt(&mut self, text: String) {
        self.prefill = text;
    }
    fn while_pending(&mut self, pending: Box<dyn Fn() -> bool + Send>) {
        self.pending_question = Some(pending);
    }
    fn answer_choices(&mut self, options: Vec<String>) {
        self.options = options;
    }
    fn suggestions(&mut self, provider: crate::Suggest) {
        self.editing.completion = crate::completion::Completion::new(provider);
    }
    fn read_prompt(
        &mut self,
        output: &mut impl Write,
        prompt: &str,
        remember: bool,
    ) -> io::Result<PromptLine> {
        self.read_line(output, prompt, remember, false)?
            .ok_or_else(|| io::Error::other("Blocking prompt returned idle"))
    }

    fn poll_chat_prompt(
        &mut self,
        output: &mut impl Write,
        prompt: &str,
    ) -> io::Result<Option<PromptLine>> {
        self.read_line(output, prompt, true, true)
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
            Shortcut::None,
            &mut EditState::default(),
        );
        status.finish_edit(matches!(&result, Ok(EditResult::Submitted(_))))?;
        Ok(match result? {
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
            EditResult::Recall | EditResult::PasteImage => TurnAction::Recall,
            EditResult::Submitted(_) => {
                let text = std::mem::take(&mut self.draft).value().to_owned();
                if text.trim().is_empty() {
                    return Ok(None);
                }
                if self.history.last() != Some(&text) {
                    self.history.push(text.clone());
                }
                status.edit("> ", "", 0)?;
                TurnAction::Submit(text)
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
    pending_question: Option<Box<dyn Fn() -> bool + Send>>,
    completion: crate::completion::Completion,
    index: Option<usize>,
    draft: Input,
    pending: Option<Event>,
    last_text: Option<std::time::Instant>,
    pasting: bool,
}

impl EditState {
    fn reset(&mut self) {
        let provider = self.completion.provider.take();
        *self = Self {
            pending: self.pending.take(),
            ..Self::default()
        };
        self.completion.provider = provider;
    }
}

enum EditResult {
    PasteImage,
    Idle,
    Recall,
    Submitted(String),
    Interrupted,
    Eof,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shortcut {
    None,
    Chat,
    PollChat,
    Running,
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
        state.completion.update(editor, running);
        if pending.is_none() && (last_text.is_none() || !event::poll(Duration::ZERO)?) {
            status.edit_menu(
                prompt,
                editor.value(),
                editor.cursor(),
                state.completion.menu.clone(),
            )?;
            if (running || shortcut == Shortcut::PollChat) && !event::poll(Duration::ZERO)? {
                state.index = Some(history_index);
                state.last_text = last_text;
                state.pasting = pasting;
                return Ok(EditResult::Idle);
            }
        }
        if let Some(still_pending) = &state.pending_question {
            if !still_pending() {
                return Ok(EditResult::Interrupted);
            }
            if pending.is_none() && !event::poll(Duration::from_millis(100))? {
                continue;
            }
        }
        let event = match pending.take() {
            Some(event) => event,
            None => event::read()?,
        };
        let recent = last_text.is_some_and(|last| last.elapsed() < BURST);
        pasting &= recent;
        match event {
            Event::Key(key)
                if key.kind != KeyEventKind::Release
                    && key.code != KeyCode::Enter
                    && state.completion.handle(key, editor) =>
            {
                last_text = None;
            }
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
                    if state.completion.handle(key, editor) && !state.completion.answer {
                        last_text = None;
                        continue;
                    }
                    status.edit(prompt, editor.value(), editor.cursor())?;
                    state.pending = pending;
                    return Ok(EditResult::Submitted(format!("{}\n", editor.value())));
                }
                // Windows reports the character in the active keyboard layout.
                (KeyCode::Char('v' | 'м'), KeyModifiers::CONTROL)
                    if matches!(shortcut, Shortcut::Chat | Shortcut::PollChat)
                        && key.kind == KeyEventKind::Press =>
                {
                    if let Ok(text) = arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
                        insert_paste(editor, &text);
                    } else {
                        return Ok(EditResult::PasteImage);
                    }
                }
                (KeyCode::Char('g' | 'п'), KeyModifiers::CONTROL)
                    if key.kind == KeyEventKind::Press =>
                {
                    status.toggle_goal()?
                }
                (KeyCode::Up, KeyModifiers::NONE)
                    if editor.value().is_empty()
                        && shortcut != Shortcut::None
                        && status.has_pending()? =>
                {
                    return Ok(EditResult::Recall);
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
                (KeyCode::Up | KeyCode::Down, KeyModifiers::NONE) => {
                    let down = key.code == KeyCode::Down;
                    let width = usize::from(terminal::size()?.0.saturating_sub(1));
                    let draft = crate::screen::draft::Layout::new(
                        prompt,
                        editor.value(),
                        editor.cursor(),
                        width,
                    );
                    if let Some(cursor) = draft.adjacent(down) {
                        editor.handle(InputRequest::SetCursor(cursor));
                    } else if !down && history_index > 0 {
                        if history_index == history.len() {
                            state.draft = editor.clone();
                        }
                        history_index -= 1;
                        *editor = Input::from(history[history_index].clone());
                    } else if down && history_index < history.len() {
                        history_index += 1;
                        *editor = history
                            .get(history_index)
                            .map_or_else(|| state.draft.clone(), |line| Input::from(line.clone()));
                    }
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

/// Read an owned RGBA snapshot so the clipboard can be released before encoding.
pub fn clipboard_image() -> io::Result<(u32, u32, Vec<u8>)> {
    let image = arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_image())
        .map_err(|_| io::Error::other("No image available on clipboard"))?;
    let dimension = |value| u32::try_from(value).map_err(io::Error::other);
    Ok((
        dimension(image.width)?,
        dimension(image.height)?,
        image.bytes.into_owned(),
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_preserves_newlines_and_inserts_at_the_unicode_cursor() {
        let mut draft = Input::from("я!".to_owned()).with_cursor(1);
        insert_paste(&mut draft, "one\r\n\ttwo\rthree\x1b");
        assert_eq!(draft.value(), "яone\n\ttwo\nthree!");
        assert_eq!(draft.cursor(), 15);
        let layout = crate::screen::draft::Layout::new("> ", draft.value(), draft.cursor(), 80);
        assert_eq!(layout.adjacent(false), Some(9));
    }
}
