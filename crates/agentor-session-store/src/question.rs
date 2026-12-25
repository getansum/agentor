//! A turn paused at a question and its answer in the form given to the model.

use agentor_core::SavedQuestion;
use agentor_protocol::{ActivatedSkill, Question, QuestionAnswer, QuestionAsked};
use serde::{Deserialize, Serialize};

/// A turn paused at a question, with its tool call and any accepted answer.
pub struct QuestionCheckpoint {
    pub tool_call_id: String,
    pub question: Question,
    pub answer: Option<SavedAnswer>,
    /// Whether the assignment was attached to the turn; `None` when that was
    /// not recorded.
    pub assignment_attached: Option<bool>,
    /// Exact skill identity and expanded instructions selected explicitly by the user.
    pub skill_activation: Option<(String, String)>,
}

/// An answer in the format sent to the model.
#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum SavedAnswer {
    Answered(AnswerValue),
    Skipped,
}

/// The text or selected option IDs in an accepted answer.
#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum AnswerValue {
    Text { text: String },
    Selected { selected: Vec<String> },
}

impl SavedAnswer {
    /// The answer as clients give it.
    pub fn to_wire(&self) -> QuestionAnswer {
        match self {
            Self::Answered(AnswerValue::Text { text }) => QuestionAnswer::Text(text.clone()),
            Self::Answered(AnswerValue::Selected { selected }) => {
                QuestionAnswer::Selected(selected.clone())
            }
            Self::Skipped => QuestionAnswer::Skipped,
        }
    }
}

impl From<QuestionAnswer> for SavedAnswer {
    fn from(answer: QuestionAnswer) -> Self {
        match answer {
            QuestionAnswer::Text(text) => Self::Answered(AnswerValue::Text { text }),
            QuestionAnswer::Selected(selected) => {
                Self::Answered(AnswerValue::Selected { selected })
            }
            QuestionAnswer::Skipped => Self::Skipped,
        }
    }
}

impl From<SavedQuestion> for QuestionCheckpoint {
    fn from(saved: SavedQuestion) -> Self {
        Self {
            tool_call_id: saved.asked.call_id,
            question: saved.asked.question,
            answer: saved.answer.map(SavedAnswer::from),
            assignment_attached: saved.asked.assignment_attached,
            skill_activation: saved
                .asked
                .skill
                .map(|skill| (skill.id, skill.instructions)),
        }
    }
}

impl QuestionCheckpoint {
    /// The record of the question this checkpoint waits at.
    pub fn to_record(&self) -> QuestionAsked {
        QuestionAsked {
            question: self.question.clone(),
            call_id: self.tool_call_id.clone(),
            assignment_attached: self.assignment_attached,
            skill: self
                .skill_activation
                .clone()
                .map(|(id, instructions)| ActivatedSkill { id, instructions }),
        }
    }
}
