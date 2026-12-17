use std::io::{self, Write};

use agentor_protocol::{Question, QuestionAnswer};
use agentor_tui::{
    PromptInput, PromptLine, Question as TerminalQuestion, TerminalEvent, TerminalRenderer,
};

use agentor_runtime::parse_answer;

pub(super) fn ask(
    question: &Question,
    input: &mut impl PromptInput,
    output: &mut impl Write,
    interruptible: bool,
) -> io::Result<Option<QuestionAnswer>> {
    let labels = question
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect::<Vec<_>>();
    let display = TerminalQuestion {
        id: &question.id.0.to_string(),
        text: &question.text,
        options: &labels,
        multiple: question.multiple,
    };
    TerminalRenderer::new(&mut *output).question_body(display)?;
    let prompt = display.prompt();
    loop {
        let line = match super::read_prompt(input, output, &prompt, false)? {
            PromptLine::Submitted(line) => line,
            PromptLine::Interrupted if interruptible => return Ok(None),
            PromptLine::Interrupted => continue,
            PromptLine::Eof => {
                if !input.is_interactive() {
                    writeln!(output)?;
                    output.flush()?;
                }
                return Ok(None);
            }
        };
        match parse_answer(question, &line) {
            Ok(answer) => return Ok(Some(answer)),
            Err(error) => {
                if !input.is_interactive() {
                    writeln!(output)?;
                }
                TerminalRenderer::new(&mut *output)
                    .render(TerminalEvent::Error(&error.to_string()))?;
            }
        }
    }
}
