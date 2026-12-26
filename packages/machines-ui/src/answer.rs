//! Answers to an agent's questions while they are being chosen.
use std::collections::BTreeSet;

use bcode_machines_ui_models::{Ask, AskKind, Question, QuestionAnswer};

/// The answers so far to one request.
#[derive(Debug, Default)]
pub struct Draft {
    ask: String,
    answers: Vec<QuestionAnswer>,
    /// Chosen options of the question that is being answered, where several may be.
    pub marked: BTreeSet<usize>,
}

impl Draft {
    /// Begin anew when another request is shown.
    pub fn follow(&mut self, ask: Option<&Ask>) {
        let id = ask.map_or("", |ask| &*ask.id);
        if self.ask != id {
            *self = Self {
                ask: id.to_owned(),
                ..Self::default()
            };
        }
    }

    /// Which question is being answered, counted from zero.
    pub const fn position(&self) -> usize {
        self.answers.len()
    }

    /// The question that is being answered.
    pub fn question<'a>(&self, ask: &'a Ask) -> Option<&'a Question> {
        match &ask.kind {
            AskKind::Questions { questions } => questions.get(self.position()),
            _ => None,
        }
    }

    /// Choose an option. Returns all answers when that was the last one missing.
    pub fn choose(&mut self, ask: &Ask, option: usize) -> Option<Vec<QuestionAnswer>> {
        let question = self.question(ask)?;
        let choice = question.options.get(option)?;
        if question.several {
            if !self.marked.remove(&option) {
                self.marked.insert(option);
            }
            return None;
        }
        self.take(
            ask,
            QuestionAnswer {
                chosen: vec![choice.value.clone()],
                text: None,
            },
        )
    }

    /// Answer with the marked options.
    pub fn choose_marked(&mut self, ask: &Ask) -> Option<Vec<QuestionAnswer>> {
        let question = self.question(ask)?;
        let chosen: Vec<_> = self
            .marked
            .iter()
            .filter_map(|index| question.options.get(*index))
            .map(|option| option.value.clone())
            .collect();
        if chosen.is_empty() {
            return None;
        }
        self.take(ask, QuestionAnswer { chosen, text: None })
    }

    /// Answer in one's own words, beside options that are marked.
    pub fn write(&mut self, ask: &Ask, text: String) -> Option<Vec<QuestionAnswer>> {
        let question = self.question(ask)?;
        let chosen = self
            .marked
            .iter()
            .filter_map(|index| question.options.get(*index))
            .map(|option| option.value.clone())
            .collect();
        self.take(
            ask,
            QuestionAnswer {
                chosen,
                text: Some(text),
            },
        )
    }

    fn take(&mut self, ask: &Ask, answer: QuestionAnswer) -> Option<Vec<QuestionAnswer>> {
        self.marked.clear();
        self.answers.push(answer);
        self.question(ask)
            .is_none()
            .then(|| std::mem::take(&mut self.answers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_machines_ui_models::Choice;

    #[test]
    fn answers_are_complete_with_the_last_question() {
        let options = || ["a", "b", "c"].map(Choice::plain).to_vec();
        let ask = Ask {
            id: "1".to_owned(),
            kind: AskKind::Questions {
                questions: vec![
                    Question {
                        options: options(),
                        ..Question::default()
                    },
                    Question {
                        options: options(),
                        several: true,
                        free: true,
                        ..Question::default()
                    },
                ],
            },
        };
        let mut draft = Draft::default();
        draft.follow(Some(&ask));
        assert_eq!(draft.choose(&ask, 9), None, "no such option");
        assert_eq!(draft.choose(&ask, 1), None);
        assert_eq!(draft.position(), 1);
        assert_eq!(draft.choose_marked(&ask), None, "nothing is marked");
        for option in [0, 1, 2, 1] {
            assert_eq!(draft.choose(&ask, option), None);
        }
        let answers = draft.choose_marked(&ask).expect("all are answered");
        assert_eq!(answers[0].chosen, ["b"]);
        assert_eq!(answers[1].chosen, ["a", "c"]);
        draft.follow(Some(&ask));
        assert_eq!(draft.position(), 0);
        draft.choose(&ask, 0);
        draft.follow(None);
        draft.follow(Some(&ask));
        assert_eq!(draft.position(), 0, "another request begins anew");
    }
}
