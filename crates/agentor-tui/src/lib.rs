//! Форматирование событий в основной буфер терминала.

use std::io::{self, Write};

mod completion;
mod input;
mod markdown;
mod screen;

pub use completion::{Candidate, Completions, Suggest};
pub use input::{PromptInput, PromptLine, RawInput, TerminalInput, TurnAction, clipboard_image};
pub use rpassword::prompt_password as prompt_secret;
pub use screen::goal::{GoalLine, Mark};
pub use screen::{TerminalOutput, TerminalState, TerminalStatus};

/// Данные активного вопроса. Номера вариантов начинаются с единицы.
#[derive(Debug, Clone, Copy)]
pub struct Question<'a> {
    pub id: &'a str,
    pub text: &'a str,
    pub options: &'a [&'a str],
    pub multiple: bool,
}

impl Question<'_> {
    pub fn prompt(&self) -> String {
        let hint = match (self.options.is_empty(), self.multiple) {
            (true, _) => "free text",
            (false, false) => "a number or free text",
            (false, true) => "comma-separated numbers or free text",
        };
        format!("Answer #{} ({hint}) > ", self.id.escape_debug())
    }
}

/// Данные для отображения в терминале.
#[derive(Debug, Clone, Copy)]
pub enum TerminalEvent<'a> {
    TextDelta(&'a str),
    Result(&'a str),
    Divider(&'a str),
    Question(Question<'a>),
    Error(&'a str),
}

/// Пишет события в порядке получения и сбрасывает буфер после каждого события.
pub struct TerminalRenderer<W> {
    output: W,
    at_line_start: bool,
}

impl<W: Write> TerminalRenderer<W> {
    pub fn output_mut(&mut self) -> &mut W {
        &mut self.output
    }

    pub fn new(output: W) -> Self {
        Self {
            output,
            at_line_start: true,
        }
    }

    /// Печатает фрагмент ответа сразу. Остальные события начинают отдельную строку.
    pub fn render(&mut self, event: TerminalEvent<'_>) -> io::Result<()> {
        match event {
            TerminalEvent::TextDelta(text) => {
                write_text(&mut self.output, text, true)?;
                if !text.is_empty() {
                    self.at_line_start = text.ends_with('\n');
                }
            }
            TerminalEvent::Divider(label) => {
                let columns = crossterm::terminal::size().map_or(80, |(width, _)| width);
                let width = if columns == 0 {
                    80
                } else {
                    usize::from(columns)
                };
                self.start_line(&screen::divider(label, width))?;
                self.end_line()?;
            }
            TerminalEvent::Result(summary) => {
                self.start_line("  ")?;
                write_text(&mut self.output, summary, false)?;
                self.end_line()?;
            }
            TerminalEvent::Error(message) => {
                self.start_line("Error: ")?;
                write_text(&mut self.output, message, false)?;
                self.end_line()?;
            }
            TerminalEvent::Question(question) => {
                self.question_body(question)?;
                self.start_line(&question.prompt())?;
            }
        }
        self.output.flush()
    }

    /// Завершает незакрытую строку и сбрасывает буфер. Можно вызвать перед приглашением чата.
    pub fn finish(&mut self) -> io::Result<()> {
        self.end_line()?;
        self.output.flush()
    }

    fn start_line(&mut self, prefix: &str) -> io::Result<()> {
        self.end_line()?;
        self.at_line_start = false;
        self.output.write_all(prefix.as_bytes())
    }

    fn end_line(&mut self) -> io::Result<()> {
        if !self.at_line_start {
            self.output.write_all(b"\n")?;
            self.at_line_start = true;
        }
        Ok(())
    }

    /// Print a question and its options before handing the prompt to a line editor.
    pub fn question_body(&mut self, question: Question<'_>) -> io::Result<()> {
        self.end_line()?;
        write_text(&mut self.output, question.text, true)?;
        if !question.text.ends_with('\n') {
            self.output.write_all(b"\n")?;
        }
        for (index, option) in question.options.iter().enumerate() {
            write!(self.output, "  {}. ", index + 1)?;
            write_text(&mut self.output, option, false)?;
            self.output.write_all(b"\n")?;
        }

        self.output.flush()
    }
}

// Экранируем управляющие символы в данных, чтобы они не меняли состояние терминала.
fn write_text(output: &mut impl Write, text: &str, multiline: bool) -> io::Result<()> {
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        if ch.is_control() && !(multiline && matches!(ch, '\n' | '\t')) {
            output.write_all(&text.as_bytes()[start..index])?;
            write!(output, "{}", ch.escape_debug())?;
            start = index + ch.len_utf8();
        }
    }
    output.write_all(&text.as_bytes()[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct BufferedOutput {
        pending: Vec<u8>,
        visible: Vec<u8>,
    }

    impl Write for BufferedOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.pending.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.visible.append(&mut self.pending);
            Ok(())
        }
    }

    #[test]
    fn streams_text_without_inserting_line_breaks() -> io::Result<()> {
        let mut renderer = TerminalRenderer::new(BufferedOutput::default());
        renderer.render(TerminalEvent::TextDelta("Привет"))?;
        assert_eq!(renderer.output.visible, "Привет".as_bytes());
        renderer.render(TerminalEvent::TextDelta(""))?;
        renderer.render(TerminalEvent::TextDelta(", мир!\nСледующая строка"))?;
        assert_eq!(
            renderer.output.visible,
            "Привет, мир!\nСледующая строка".as_bytes()
        );
        renderer.finish()?;
        renderer.finish()?;
        assert_eq!(
            renderer.output.visible,
            "Привет, мир!\nСледующая строка\n".as_bytes()
        );
        Ok(())
    }

    #[test]
    fn renders_results_and_errors_on_separate_lines() -> io::Result<()> {
        let mut output = Vec::new();
        let mut renderer = TerminalRenderer::new(&mut output);
        renderer.render(TerminalEvent::TextDelta("Проверяю"))?;
        renderer.render(TerminalEvent::TextDelta(""))?;
        renderer.render(TerminalEvent::Result("cargo test: 24 из 24 прошли"))?;
        renderer.render(TerminalEvent::TextDelta("Продолжаю\n"))?;
        renderer.render(TerminalEvent::Error("Нет файла\nподробнее"))?;
        assert_eq!(
            output,
            "Проверяю\n  cargo test: 24 из 24 прошли\nПродолжаю\nError: Нет файла\\nподробнее\n"
                .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn renders_numbered_options_and_the_active_prompt() -> io::Result<()> {
        let mut output = Vec::new();
        let mut renderer = TerminalRenderer::new(&mut output);
        renderer.render(TerminalEvent::Question(Question {
            id: "7",
            text: "Что делать?",
            options: &["Использовать значения по умолчанию", "Остановить запуск"],
            multiple: false,
        }))?;
        assert_eq!(
            output,
            concat!(
                "Что делать?\n",
                "  1. Использовать значения по умолчанию\n",
                "  2. Остановить запуск\n",
                "Answer #7 (a number or free text) > "
            )
            .as_bytes()
        );
        Ok(())
    }

    #[test]
    fn renders_multiple_choice_and_free_text_hints() -> io::Result<()> {
        for (options, expected_hint) in [
            (&["A", "B"][..], "comma-separated numbers or free text"),
            (&[][..], "free text"),
        ] {
            let mut output = Vec::new();
            TerminalRenderer::new(&mut output).render(TerminalEvent::Question(Question {
                id: "8",
                text: "Что выбрать?",
                options,
                multiple: true,
            }))?;
            assert!(output.ends_with(format!("Answer #8 ({expected_hint}) > ").as_bytes()));
        }
        Ok(())
    }

    #[test]
    fn escapes_terminal_control_characters() -> io::Result<()> {
        let mut output = Vec::new();
        TerminalRenderer::new(&mut output).render(TerminalEvent::TextDelta("\x1b[2J\rтекст\n"))?;
        assert_eq!(output, "\\u{1b}[2J\\rтекст\n".as_bytes());
        Ok(())
    }

    #[test]
    fn returns_output_errors() {
        struct FlushFails;

        impl Write for FlushFails {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }

        let event = TerminalEvent::TextDelta("data");
        let mut full = [0u8; 0].as_mut_slice();
        assert_eq!(
            TerminalRenderer::new(&mut full)
                .render(event)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WriteZero
        );
        assert_eq!(
            TerminalRenderer::new(FlushFails)
                .render(event)
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }
}
