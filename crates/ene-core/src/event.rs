//! What a companion must be told about, as one value the host keeps until a
//! turn answers it.
//!
//! The prompt an event becomes lives here, so a schedule, a run and a card all
//! say what they mean in the same words whatever wrote them.

use serde::{Deserialize, Serialize};

/// One event waiting for a companion's turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// A schedule fell due.
    ScheduleDue { instruction: String },
    /// A run of work ended.
    WorkEnded { ending: Ending, report: String },
    /// A run of work said something on its way.
    WorkProgress { text: String },
    /// A call is waiting for the person's answer.
    ApprovalPending { operation: String },
}

/// How a run of work ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ending {
    Finished,
    Failed,
    /// The host cannot tell whether the run's last step took effect.
    Unknown,
}

impl Ending {
    /// How the ending reads in the prompt.
    fn text(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Failed => "failed and is no longer running",
            Self::Unknown => "ended without knowing whether its last step took effect",
        }
    }
}

impl Event {
    /// What the turn that answers this event is started with.
    pub fn prompt(&self) -> String {
        match self {
            Self::ScheduleDue { instruction } => format!("[Scheduled request] {instruction}"),
            Self::WorkEnded { ending, report } => {
                format!("[Work outcome] The work {}. {report}", ending.text())
            }
            Self::WorkProgress { text } => format!("[Work progress] {text}"),
            Self::ApprovalPending { operation } => format!("[Approval pending] {operation}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_becomes_the_prompt_its_turn_answers() {
        let cases = [
            (
                Event::ScheduleDue {
                    instruction: "water the plants".into(),
                },
                "[Scheduled request] water the plants",
            ),
            (
                Event::WorkEnded {
                    ending: Ending::Finished,
                    report: "the notes are summarized".into(),
                },
                "[Work outcome] The work finished. the notes are summarized",
            ),
            (
                Event::WorkEnded {
                    ending: Ending::Failed,
                    report: "the model stopped".into(),
                },
                "[Work outcome] The work failed and is no longer running. the model stopped",
            ),
            (
                Event::WorkEnded {
                    ending: Ending::Unknown,
                    report: "no answer came back".into(),
                },
                "[Work outcome] The work ended without knowing whether its last step took effect. no answer came back",
            ),
            (
                Event::WorkProgress {
                    text: "three of five".into(),
                },
                "[Work progress] three of five",
            ),
            (
                Event::ApprovalPending {
                    operation: "work.write".into(),
                },
                "[Approval pending] work.write",
            ),
        ];
        for (event, prompt) in cases {
            assert_eq!(event.prompt(), prompt);
        }
    }

    #[test]
    fn an_event_survives_a_round_trip_through_json() -> anyhow::Result<()> {
        for event in [
            Event::ScheduleDue {
                instruction: "water the plants".into(),
            },
            Event::WorkEnded {
                ending: Ending::Unknown,
                report: "「確認できません」".into(),
            },
            Event::WorkProgress {
                text: "halfway".into(),
            },
            Event::ApprovalPending {
                operation: "work.write".into(),
            },
        ] {
            let text = serde_json::to_string(&event)?;
            assert!(text.contains("\"kind\":"), "{text}");
            assert_eq!(serde_json::from_str::<Event>(&text)?, event);
        }
        assert_eq!(
            serde_json::to_string(&Event::WorkEnded {
                ending: Ending::Failed,
                report: String::new(),
            })?,
            r#"{"kind":"work_ended","ending":"failed","report":""}"#
        );
        Ok(())
    }
}
