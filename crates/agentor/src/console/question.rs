use std::io::{self, Write};

use super::background_turn::BackgroundTurns;
use agentor_protocol::{AnswerQuestion, Question, QuestionAnswer, SessionPhase};
use agentor_runtime::{SessionHandle, team::AgentInstanceId};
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
    Ok(read_answer(question, input, output, interruptible, None)?.map(|(_, answer)| answer))
}

fn read_answer(
    question: &Question,
    input: &mut impl PromptInput,
    output: &mut impl Write,
    interruptible: bool,
    deferred: Option<&agentor_runtime::PendingInput>,
) -> io::Result<Option<(String, QuestionAnswer)>> {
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
    let status = input.status();
    let prompt = if let Some(status) = &status {
        output.flush()?;
        status.begin_question(display)?;
        "  Answer › ".to_owned()
    } else {
        TerminalRenderer::new(&mut *output).question_body(display)?;
        display.prompt()
    };
    let result = prompt_answer(question, input, output, interruptible, deferred, &prompt);
    if let Some(status) = status {
        let label = result
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|(_, answer)| answer_label(question, answer));
        status.end_question(label.as_deref())?;
    }
    result
}

fn answer_label(question: &Question, answer: &QuestionAnswer) -> String {
    match answer {
        QuestionAnswer::Text(text) => text.clone(),
        QuestionAnswer::Skipped => "Skipped".into(),
        QuestionAnswer::Selected(ids) => ids
            .iter()
            .map(|id| {
                question
                    .options
                    .iter()
                    .find(|o| &o.id == id)
                    .map_or(id.as_str(), |o| o.label.as_str())
            })
            .collect::<Vec<_>>()
            .join(" · "),
    }
}

fn prompt_answer(
    question: &Question,
    input: &mut impl PromptInput,
    output: &mut impl Write,
    interruptible: bool,
    deferred: Option<&agentor_runtime::PendingInput>,
    prompt: &str,
) -> io::Result<Option<(String, QuestionAnswer)>> {
    loop {
        if let Some(queue) = deferred {
            let queue = queue.clone();
            let id = question.id;
            input.while_pending(Box::new(move || {
                queue.question().is_some_and(|q| q.id == id)
            }));
        }
        if input.status().is_some() {
            input.answer_choices(question.options.iter().map(|o| o.label.clone()).collect());
        }
        let line = match super::read_prompt(input, output, prompt, false)? {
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
        let line = match line.trim() {
            "/question" => continue,
            "/question skip" => String::new(),
            _ => line,
        };
        match parse_answer(question, &line) {
            Ok(answer) => return Ok(Some((line, answer))),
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

pub(super) struct Reply {
    pub owner: SessionHandle,
    pub number: i64,
    pub answer: AnswerQuestion,
}

enum Route {
    Conversation(i64, Box<SessionHandle>),
    Deferred(agentor_runtime::PendingInput),
    Turn(usize),
    Agent(AgentInstanceId),
}

/// Resolve the selected snapshot, never a newly arrived question at the same index.
pub(super) fn open(
    argument: &str,
    session: &SessionHandle,
    others: Vec<(i64, SessionHandle)>,
    turns: &mut BackgroundTurns,
    input: &mut impl PromptInput,
    output: &mut impl Write,
) -> io::Result<Option<Reply>> {
    let mut renderer = TerminalRenderer::new(&mut *output);
    let skip = match argument.trim() {
        "" => false,
        "skip" => true,
        _ => {
            renderer.render(TerminalEvent::Error("Usage: /question [skip]"))?;
            return Ok(None);
        }
    };
    let mut pending = Vec::new();
    for (number, owner) in std::iter::once((0, session.clone())).chain(others) {
        let label = if number == 0 {
            "This conversation".into()
        } else {
            format!("Session #{number}")
        };
        let phase = owner.phase();
        if !turns.owns_question(owner.snapshot().instance_id, &phase)
            && let SessionPhase::WaitingForAnswer(q) = phase
        {
            pending.push((
                Route::Conversation(number, Box::new(owner.clone())),
                label.clone(),
                q,
            ));
        }
        if let Some(q) = owner.pending_input().question() {
            pending.push((Route::Deferred(owner.pending_input().clone()), label, q));
        }
    }
    for (id, label, q) in turns.questions() {
        pending.push((Route::Turn(id), label, q));
    }
    for agent in session.coordination().list().unwrap_or_default() {
        if let SessionPhase::WaitingForAnswer(q) = agent.phase {
            let id = agent.member.instance_id;
            pending.push((Route::Agent(id.clone()), id.0, q));
        }
    }
    let index = match pending.len() {
        0 => {
            renderer.render(TerminalEvent::Result("No pending questions."))?;
            return Ok(None);
        }
        1 => 0,
        _ => {
            let labels = pending
                .iter()
                .map(|(_, label, q)| format!("{label} · {}", q.text))
                .collect::<Vec<_>>();
            let Some(index) = super::choose(
                input,
                renderer.output_mut(),
                if skip {
                    "Skip question > "
                } else {
                    "Question > "
                },
                labels,
            )?
            else {
                return Ok(None);
            };
            index
        }
    };
    let (route, label, q) = pending.swap_remove(index);
    if input.status().is_none() || label != "This conversation" {
        renderer.render(TerminalEvent::Result(&label))?;
    }
    let (text, answer) = if skip {
        (String::new(), QuestionAnswer::Skipped)
    } else {
        let deferred = if let Route::Deferred(queue) = &route {
            Some(queue)
        } else {
            None
        };
        let Some(reply) = read_answer(&q, input, renderer.output_mut(), true, deferred)? else {
            if deferred
                .is_some_and(|queue| queue.question().is_none_or(|current| current.id != q.id))
            {
                renderer.render(TerminalEvent::Result("Question withdrawn."))?;
            }
            return Ok(None);
        };
        reply
    };
    let skipped = answer == QuestionAnswer::Skipped;
    let result = match route {
        Route::Conversation(number, owner) => {
            return Ok(Some(Reply {
                owner: *owner,
                number,
                answer: AnswerQuestion {
                    question_id: q.id,
                    answer,
                },
            }));
        }
        Route::Turn(id) => {
            turns.reply(id, q.id, answer, renderer.output_mut())?;
            return Ok(None);
        }
        Route::Deferred(queue) => queue.answer(q.id, &text).map_err(|e| e.to_string()),
        Route::Agent(id) => session
            .coordination()
            .answer(&id, q.id, &text)
            .map_err(|e| e.to_string()),
    };
    match result {
        Err(error) => renderer.render(TerminalEvent::Error(&error)),
        Ok(()) if input.status().is_some() && !skip => Ok(()),
        Ok(()) => renderer.render(TerminalEvent::Result(if skipped {
            "Question skipped."
        } else {
            "Answer submitted."
        })),
    }?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentor_protocol::{QuestionId, QuestionOption};

    #[test]
    fn transcript_uses_labels_in_answer_order_and_preserves_free_text() {
        let question = Question {
            id: QuestionId(4),
            text: "What next?".into(),
            multiple: true,
            options: vec![
                QuestionOption {
                    id: "check".into(),
                    label: "Проверить".into(),
                },
                QuestionOption {
                    id: "save".into(),
                    label: "Сохранить".into(),
                },
            ],
        };
        let answer = parse_answer(&question, "2,1").unwrap();
        assert_eq!(answer_label(&question, &answer), "Сохранить · Проверить");
        let answer = parse_answer(&question, "Свой ответ").unwrap();
        assert_eq!(answer_label(&question, &answer), "Свой ответ");
    }
}
