//! Ordered owner questions, responses and model-visible results.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

pub const TIMEOUT_REASON: &str = "user may be away";
pub const MAX_QUESTIONS: usize = 5;
pub const MAX_OPTIONS: usize = 4;
pub const MAX_QUESTION_CHARS: usize = 512;
pub const MAX_OPTION_CHARS: usize = 128;
pub const MAX_ANSWER_CHARS: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OwnerQuestions {
    pub questions: Vec<OwnerQuestion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct OwnerQuestion {
    pub question: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerAnswer {
    Choice { value: String },
    Text { value: String },
    Skipped,
}

/// Interact stops the deadline for an open goal prompt without submitting an answer.
/// Only a host can settle a timeout.
///
/// `secret_inputs` are values the owner inserted as secrets, referenced in the
/// text answers or the reply as `<secret:in1>`, `<secret:in2>`... in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerQuestionAction {
    Interact {},
    Answer {
        answers: Vec<OwnerAnswer>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        secret_inputs: Vec<String>,
    },
    Decline,
    Reply {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        secret_inputs: Vec<String>,
    },
}

impl OwnerQuestionAction {
    /// The texts the owner typed: every text answer in order, or the reply.
    pub fn texts(&self) -> Vec<&str> {
        match self {
            Self::Answer { answers, .. } => answers
                .iter()
                .filter_map(|answer| match answer {
                    OwnerAnswer::Text { value } => Some(value.as_str()),
                    OwnerAnswer::Choice { .. } | OwnerAnswer::Skipped => None,
                })
                .collect(),
            Self::Reply { text, .. } => vec![text.as_str()],
            Self::Interact {} | Self::Decline => Vec::new(),
        }
    }

    pub fn secret_inputs(&self) -> &[String] {
        match self {
            Self::Answer { secret_inputs, .. } | Self::Reply { secret_inputs, .. } => secret_inputs,
            Self::Interact {} | Self::Decline => &[],
        }
    }

    /// Put converted texts back in the order of [`Self::texts`] and drop the
    /// inserted values. `None` when the count differs.
    pub fn with_converted_texts(mut self, texts: Vec<String>) -> Option<Self> {
        let mut texts = texts.into_iter();
        match &mut self {
            Self::Answer {
                answers,
                secret_inputs,
            } => {
                for answer in answers {
                    if let OwnerAnswer::Text { value } = answer {
                        *value = texts.next()?;
                    }
                }
                secret_inputs.clear();
            }
            Self::Reply {
                text,
                secret_inputs,
            } => {
                *text = texts.next()?;
                secret_inputs.clear();
            }
            Self::Interact {} | Self::Decline => {}
        }
        texts.next().is_none().then_some(self)
    }
}

/// Whether `text` is a valid text answer or reply as typed.
pub fn valid_answer_text(text: &str) -> bool {
    valid_text(text, MAX_ANSWER_CHARS)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerQuestionResult {
    Answered { answers: Vec<OwnerAnswer> },
    Declined,
    TimedOut { reason: String },
}

impl OwnerQuestionResult {
    pub fn timed_out() -> Self {
        Self::TimedOut {
            reason: TIMEOUT_REASON.to_owned(),
        }
    }
}

fn valid_text(text: &str, max_chars: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= max_chars && !text.contains('\0')
}

impl OwnerQuestions {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=MAX_QUESTIONS).contains(&self.questions.len()) {
            return Err("provide between one and five questions");
        }
        for question in &self.questions {
            if !valid_text(&question.question, MAX_QUESTION_CHARS) {
                return Err("provide a nonblank question of at most 512 characters");
            }
            if let Some(options) = &question.options {
                if !(2..=MAX_OPTIONS).contains(&options.len()) {
                    return Err("provide two to four options or omit options");
                }
                for (i, option) in options.iter().enumerate() {
                    if !valid_text(option, MAX_OPTION_CHARS)
                        || options[..i]
                            .iter()
                            .any(|prior| prior.trim() == option.trim())
                    {
                        return Err("provide distinct nonblank options of at most 128 characters");
                    }
                }
            }
        }
        Ok(())
    }

    pub fn validate_answers(&self, answers: &[OwnerAnswer]) -> Result<(), &'static str> {
        Self::validate_ordered_answers(&self.questions, answers)
    }

    pub fn validate_ordered_answers(
        questions: &[OwnerQuestion],
        answers: &[OwnerAnswer],
    ) -> Result<(), &'static str> {
        if questions.len() != answers.len() {
            return Err("supply one answer or skip for each question, in order");
        }
        for (question, answer) in questions.iter().zip(answers) {
            match answer {
                OwnerAnswer::Choice { value }
                    if !question
                        .options
                        .as_ref()
                        .is_some_and(|options| options.contains(value)) =>
                {
                    return Err("choice must belong to the corresponding question");
                }
                OwnerAnswer::Text { value } if !valid_text(value, MAX_ANSWER_CHARS) => {
                    return Err("provide a nonblank answer of at most 1024 characters");
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// An open wait in a conversation snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OwnerQuestionView {
    pub wait_id: String,
    pub prompt: OwnerPrompt,
    pub deadline_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerPrompt {
    Questions { questions: Vec<OwnerQuestion> },
    FollowUp { text: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RespondToOwnerQuestion {
    pub session: String,
    pub wait_id: String,
    pub client_request_id: String,
    pub action: OwnerQuestionAction,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn ordered_answers_preserve_skips_and_allow_free_text_for_a_choice() {
        let group: OwnerQuestions = from_value(json!({"questions":[
            {"question":"Zone?","options":["UTC","Local"]},{"question":"When?"}
        ]}))
        .unwrap();
        group.validate().unwrap();
        let answers = vec![
            OwnerAnswer::Text {
                value: "JST".into(),
            },
            OwnerAnswer::Skipped,
        ];
        group.validate_answers(&answers).unwrap();
        assert!(group.validate_answers(&answers[..1]).is_err());
        assert!(
            group
                .validate_answers(&[
                    OwnerAnswer::Skipped,
                    OwnerAnswer::Choice {
                        value: "UTC".into()
                    }
                ])
                .is_err()
        );
        assert_eq!(
            to_value(OwnerQuestionResult::Answered { answers }).unwrap(),
            json!({
                "status":"answered","answers":[{"kind":"text","value":"JST"},{"kind":"skipped"}]
            })
        );
        assert_eq!(
            to_value(OwnerQuestionResult::timed_out()).unwrap(),
            json!({
                "status":"timed_out","reason":"user may be away"
            })
        );
        assert!(from_value::<OwnerQuestionAction>(json!({"kind":"timed_out"})).is_err());
    }

    #[test]
    fn interaction_carries_no_draft_or_timeout_decision() {
        assert_eq!(
            to_value(OwnerQuestionAction::Interact {}).unwrap(),
            json!({"kind":"interact"})
        );
        assert_eq!(
            from_value::<OwnerQuestionAction>(json!({"kind":"interact"})).unwrap(),
            OwnerQuestionAction::Interact {}
        );
        assert!(
            from_value::<OwnerQuestionAction>(json!({"kind":"interact", "text":"unsent draft"}))
                .is_err()
        );
    }

    #[test]
    fn secret_inputs_are_optional_and_omitted_when_empty() {
        let answer = OwnerQuestionAction::Answer {
            answers: vec![OwnerAnswer::Text {
                value: "<secret:in1>".into(),
            }],
            secret_inputs: vec!["pa ss".into()],
        };
        let wire = json!({"kind":"answer","answers":[{"kind":"text","value":"<secret:in1>"}],"secret_inputs":["pa ss"]});
        assert_eq!(to_value(&answer).unwrap(), wire);
        assert_eq!(from_value::<OwnerQuestionAction>(wire).unwrap(), answer);
        let reply = json!({"kind":"reply","text":"done"});
        let parsed = from_value::<OwnerQuestionAction>(reply.clone()).unwrap();
        assert_eq!(
            parsed,
            OwnerQuestionAction::Reply {
                text: "done".into(),
                secret_inputs: vec![]
            }
        );
        assert_eq!(to_value(&parsed).unwrap(), reply);
        assert!(
            from_value::<OwnerQuestionAction>(
                json!({"kind":"reply","text":"x","secret_inputs":"x"})
            )
            .is_err()
        );
    }

    #[test]
    fn converted_texts_replace_only_text_answers_and_drop_inserted_values() {
        let answer = OwnerQuestionAction::Answer {
            answers: vec![
                OwnerAnswer::Text {
                    value: "<secret:in1>".into(),
                },
                OwnerAnswer::Choice { value: "A".into() },
                OwnerAnswer::Skipped,
                OwnerAnswer::Text {
                    value: "again <secret:in1>".into(),
                },
            ],
            secret_inputs: vec!["pa ss".into()],
        };
        assert_eq!(answer.texts(), ["<secret:in1>", "again <secret:in1>"]);
        assert_eq!(answer.secret_inputs(), ["pa ss"]);
        let converted = answer
            .clone()
            .with_converted_texts(vec!["<secret:x>".into(), "again <secret:x>".into()])
            .unwrap();
        assert_eq!(
            converted,
            OwnerQuestionAction::Answer {
                answers: vec![
                    OwnerAnswer::Text {
                        value: "<secret:x>".into()
                    },
                    OwnerAnswer::Choice { value: "A".into() },
                    OwnerAnswer::Skipped,
                    OwnerAnswer::Text {
                        value: "again <secret:x>".into()
                    },
                ],
                secret_inputs: vec![],
            }
        );
        assert!(answer.clone().with_converted_texts(vec![]).is_none());
        assert!(
            answer
                .with_converted_texts(vec!["a".into(), "b".into(), "c".into()])
                .is_none()
        );
        let reply = OwnerQuestionAction::Reply {
            text: "<secret:in1>".into(),
            secret_inputs: vec!["v".into()],
        };
        assert_eq!(
            reply.with_converted_texts(vec!["done".into()]).unwrap(),
            OwnerQuestionAction::Reply {
                text: "done".into(),
                secret_inputs: vec![]
            }
        );
        assert!(OwnerQuestionAction::Decline.texts().is_empty());
        assert!(
            valid_answer_text("ok")
                && !valid_answer_text(" ")
                && !valid_answer_text(&"x".repeat(1025))
        );
    }

    #[test]
    fn malformed_question_groups_are_rejected() {
        for questions in [
            json!([]),
            json!([{"question":" "}]),
            json!([{"question":"Q","options":[]}]),
            json!([{"question":"Q","options":["yes"," yes "]}]),
            json!(vec![json!({"question":"Q"}); 6]),
        ] {
            let group: OwnerQuestions = from_value(json!({"questions":questions})).unwrap();
            assert!(group.validate().is_err());
        }
    }
}
