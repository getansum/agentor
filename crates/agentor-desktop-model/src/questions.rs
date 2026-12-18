//! Local selection for one pending question. The editor owns free-form text.
use agentor_protocol::{AnswerQuestion, Question, QuestionAnswer, QuestionId, QuestionOption};

pub struct Draft {
    question: Question,
    selected: Vec<String>,
}

impl Draft {
    pub fn new(question: Question) -> Self {
        Self {
            question,
            selected: Vec::new(),
        }
    }

    pub fn question(&self) -> &Question {
        &self.question
    }

    pub fn selected(&self, index: usize) -> bool {
        self.question
            .options
            .get(index)
            .is_some_and(|option| self.selected.contains(&option.id))
    }

    pub fn toggle(&mut self, index: usize) {
        let Some(option) = self.question.options.get(index) else {
            return;
        };
        if self.selected.contains(&option.id) {
            self.selected.retain(|id| id != &option.id);
        } else {
            if !self.question.multiple {
                self.selected.clear();
            }
            self.selected.push(option.id.clone());
        }
    }

    /// A custom reply temporarily overrides the selection until the text is cleared.
    pub fn answer(&self, text: &str) -> Option<AnswerQuestion> {
        let answer = if text.trim().is_empty() {
            QuestionAnswer::Selected(self.selected.clone())
        } else {
            QuestionAnswer::Text(text.into())
        };
        let reply = AnswerQuestion {
            question_id: self.question.id,
            answer,
        };
        self.question.validate_answer(&reply).ok()?;
        Some(reply)
    }

    pub fn skip(&self) -> AnswerQuestion {
        AnswerQuestion {
            question_id: self.question.id,
            answer: QuestionAnswer::Skipped,
        }
    }
}

pub fn example() -> Question {
    Question {
        id: QuestionId(7),
        text: "Which checks should I run?".into(),
        multiple: true,
        options: [
            ("unit", "Unit tests"),
            ("lint", "Clippy"),
            ("ui", "Desktop tests"),
        ]
        .into_iter()
        .map(|(id, label)| QuestionOption {
            id: id.into(),
            label: label.into(),
        })
        .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_selection_replaces_and_multi_toggles() {
        for multiple in [false, true] {
            let mut draft = Draft::new(Question {
                multiple,
                ..example()
            });
            draft.toggle(0);
            draft.toggle(1);
            assert_eq!(draft.selected(0), multiple);
            assert!(draft.selected(1));
            if multiple {
                assert_eq!(
                    draft.answer("").unwrap().answer,
                    QuestionAnswer::Selected(vec!["unit".into(), "lint".into()])
                );
                draft.toggle(0);
            }
            assert_eq!(
                draft.answer("").unwrap().answer,
                QuestionAnswer::Selected(vec!["lint".into()])
            );
            draft.toggle(1);
            assert!(draft.answer(" ").is_none());
        }
    }

    #[test]
    fn text_overrides_options_and_skip_targets_the_same_question() {
        let mut draft = Draft::new(example());
        draft.toggle(0);
        assert_eq!(
            draft.answer("All").unwrap().answer,
            QuestionAnswer::Text("All".into())
        );
        assert_eq!(
            draft.skip(),
            AnswerQuestion {
                question_id: example().id,
                answer: QuestionAnswer::Skipped
            }
        );
    }
}
