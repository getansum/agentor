use agentor_protocol::{AnswerQuestion, InvalidAnswer, Question, QuestionAnswer, QuestionId};
use std::{collections::HashMap, error::Error, fmt};

/// Questions awaiting answers, together with the caller's routing data.
pub struct PendingQuestions<T> {
    entries: HashMap<QuestionId, (Question, T)>,
}

impl<T> Default for PendingQuestions<T> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum QuestionResolutionError {
    NotPending(QuestionId),
    AlreadyPending(QuestionId),
    InvalidAnswer(InvalidAnswer),
}

impl fmt::Display for QuestionResolutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPending(id) => write!(formatter, "question #{} is not pending", id.0),
            Self::AlreadyPending(id) => write!(formatter, "question #{} is already pending", id.0),
            Self::InvalidAnswer(error) => error.fmt(formatter),
        }
    }
}

impl Error for QuestionResolutionError {}

impl<T> PendingQuestions<T> {
    pub fn insert(&mut self, question: Question, caller: T) -> Result<(), QuestionResolutionError> {
        match self.entries.entry(question.id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((question, caller));
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(entry) => {
                Err(QuestionResolutionError::AlreadyPending(*entry.key()))
            }
        }
    }

    pub fn resolve(
        &mut self,
        response: AnswerQuestion,
    ) -> Result<(T, QuestionAnswer), QuestionResolutionError> {
        let id = response.question_id;
        let std::collections::hash_map::Entry::Occupied(entry) = self.entries.entry(id) else {
            return Err(QuestionResolutionError::NotPending(id));
        };
        entry
            .get()
            .0
            .validate_answer(&response)
            .map_err(QuestionResolutionError::InvalidAnswer)?;
        let (_, caller) = entry.remove();
        Ok((caller, response.answer))
    }

    pub fn cancel(&mut self, id: QuestionId) -> Option<T> {
        self.entries.remove(&id).map(|(_, caller)| caller)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(id: u64) -> Question {
        Question {
            id: QuestionId(id),
            text: "How should I proceed?".into(),
            options: vec![],
            multiple: false,
        }
    }

    #[test]
    fn routes_answers_once_even_when_received_out_of_order() {
        let mut questions = PendingQuestions::default();
        questions.insert(question(1), "first").unwrap();
        questions.insert(question(2), "second").unwrap();
        assert_eq!(
            questions.insert(question(2), "wrong caller"),
            Err(QuestionResolutionError::AlreadyPending(QuestionId(2)))
        );

        let mut response = AnswerQuestion {
            question_id: QuestionId(2),
            answer: QuestionAnswer::Text(" ".into()),
        };
        assert_eq!(
            questions.resolve(response.clone()),
            Err(QuestionResolutionError::InvalidAnswer(InvalidAnswer::Empty))
        );
        response.answer = QuestionAnswer::Text("Use defaults".into());
        assert_eq!(
            questions.resolve(response.clone()),
            Ok(("second", response.answer.clone()))
        );
        assert_eq!(
            questions.resolve(response.clone()),
            Err(QuestionResolutionError::NotPending(QuestionId(2)))
        );
        response.question_id = QuestionId(1);
        assert_eq!(
            questions.resolve(response.clone()),
            Ok(("first", response.answer))
        );
    }
}
