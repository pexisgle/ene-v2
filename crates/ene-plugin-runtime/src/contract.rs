//! Checks extension semantics independently of the execution backend.
//!
//! Every operation declares what a complete answer looks like, so the same
//! event stream is judged one way whether it arrives from a streamed guest, a
//! buffered guest or a test double. Anything outside that contract is refused
//! rather than ignored.
mod harness;

use crate::{
    Result,
    limits::{MAX_CHUNK, MAX_STREAM_EVENTS},
};
use anyhow::bail;
use ene_plugin::*;

/// A guest broke the Core ABI or an extension's message contract.
#[derive(Debug)]
pub(crate) struct ContractError;

impl std::fmt::Display for ContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid_plugin_contract")
    }
}

impl std::error::Error for ContractError {}

/// What one operation must produce before [`Events::finish`] accepts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expected {
    /// The operation has no terminal-event contract of its own; only the
    /// extension gate applies, and the value carries the answer.
    Any,
    /// One raw HTTP exchange, terminated by a chunk with `done`.
    Http,
    /// Normalized generation events terminated by Finish.
    Generation,
    /// Exactly one model list.
    Models,
    /// Audio chunks terminated by `done`, or one result carrying an audio
    /// handle instead of streaming.
    Audio,
    /// Transcript chunks terminated by `is_final`, or one final transcript
    /// result instead of streaming.
    Transcription,
    /// A harness turn that stops or asks the client for permission.
    Harness,
}

/// How far the terminal event of one invocation has progressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Progress {
    Streaming,
    AwaitingPermission,
    Finished,
}

#[derive(Debug)]
pub struct Events {
    extension: Extension,
    expected: Expected,
    cancelling: bool,
    progress: Progress,
    count: u64,
    character: Option<CharacterTarget>,
}

impl Events {
    pub fn new(operation: &Operation) -> Self {
        Self {
            extension: operation.extension(),
            expected: match operation {
                Operation::GenerateHttp { .. } => Expected::Http,
                Operation::Generate { .. } => Expected::Generation,
                Operation::ListModels { .. } => Expected::Models,
                Operation::Synthesize { .. } => Expected::Audio,
                Operation::Transcribe { .. } => Expected::Transcription,
                Operation::Harness { .. } => Expected::Harness,
                _ => Expected::Any,
            },
            cancelling: matches!(
                operation,
                Operation::Harness {
                    input: HarnessInput::Cancel
                }
            ),
            progress: Progress::Streaming,
            count: 0,
            character: match operation {
                Operation::Character { target, .. } => Some(target.clone()),
                _ => None,
            },
        }
    }

    pub fn accept(&mut self, event: &Event) -> Result<()> {
        if self.progress != Progress::Streaming
            || self.count >= MAX_STREAM_EVENTS
            || event.extension() != self.extension
        {
            bail!(ContractError);
        }
        let progress = match (self.expected, event) {
            (Expected::Generation, Event::Generation { event }) => {
                if matches!(event, GenerationEvent::Finish { .. }) {
                    Progress::Finished
                } else {
                    Progress::Streaming
                }
            }
            (Expected::Models, Event::Models { models }) => {
                if models.len() > 32_768 {
                    bail!(ContractError);
                }
                Progress::Finished
            }
            (Expected::Http, Event::Http { chunk }) => {
                http(chunk)?;
                if chunk.done {
                    Progress::Finished
                } else {
                    Progress::Streaming
                }
            }
            (
                Expected::Audio,
                Event::Audio {
                    data_base64,
                    sample_rate,
                    done,
                },
            ) => {
                if data_base64.len() > MAX_CHUNK || *sample_rate > 192_000 {
                    bail!(ContractError);
                }
                if *done {
                    Progress::Finished
                } else {
                    Progress::Streaming
                }
            }
            (Expected::Transcription, Event::Transcription { text, is_final }) => {
                if text.len() > 16_384 {
                    bail!(ContractError);
                }
                if *is_final {
                    Progress::Finished
                } else {
                    Progress::Streaming
                }
            }
            (Expected::Harness, Event::Harness { event }) => match harness::validate(event)? {
                harness::Progress::Update => Progress::Streaming,
                harness::Progress::AwaitingPermission => Progress::AwaitingPermission,
                harness::Progress::Stopped => Progress::Finished,
            },
            (Expected::Any, Event::Character { target, action }) => {
                self.accept_character(target, action)?;
                Progress::Streaming
            }
            _ => bail!(ContractError),
        };
        self.progress = progress;
        self.count += 1;
        Ok(())
    }

    fn accept_character(&self, target: &CharacterTarget, action: &CharacterAction) -> Result<()> {
        if self.character.as_ref() != Some(target) {
            bail!(ContractError);
        }
        match action {
            CharacterAction::Speak { text } if text.len() > 16_384 => {
                bail!(ContractError)
            }
            CharacterAction::Expression { name, duration_ms }
            | CharacterAction::Motion {
                asset: name,
                duration_ms,
            } if name.len() > 128 || *duration_ms > 60_000 => {
                bail!(ContractError)
            }
            _ => Ok(()),
        }
    }

    /// Whether the returned value is the answer, because the guest streamed no
    /// events at all.
    pub(super) fn needs_result(&self) -> bool {
        self.count == 0
    }

    pub fn finish(&self) -> Result<()> {
        let complete = match self.expected {
            Expected::Any => true,
            Expected::Http | Expected::Models | Expected::Generation => {
                self.progress == Progress::Finished
            }
            Expected::Audio | Expected::Transcription => {
                self.needs_result() || self.progress == Progress::Finished
            }
            Expected::Harness if self.cancelling => self.progress == Progress::Finished,
            Expected::Harness => self.progress != Progress::Streaming,
        };
        if complete {
            Ok(())
        } else {
            bail!(ContractError)
        }
    }
}

fn http(chunk: &HttpChunk) -> Result<()> {
    if chunk.handle.len() > 1024
        || chunk.headers.len() > MAX_HTTP_HEADER_FIELDS
        || chunk
            .headers
            .iter()
            .map(|(key, value)| key.len() + value.len())
            .sum::<usize>()
            > MAX_HTTP_HEADER_BYTES
        || chunk.data_base64.len() > MAX_CHUNK
    {
        bail!(ContractError);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models() -> Operation {
        Operation::ListModels {
            endpoint: String::new(),
            options: serde_json::json!({}),
        }
    }

    fn transcription() -> Operation {
        Operation::Transcribe {
            request: TranscriptionRequest {
                endpoint: "http://127.0.0.1".into(),
                options: serde_json::json!({}),
                model: "m".into(),
                pcm_base64: "AAAA".into(),
                sample_rate: 16_000,
                language: None,
            },
        }
    }

    #[test]
    fn operation_specific_results_require_the_correct_terminal_event() {
        let mut events = Events::new(&models());
        assert!(events.finish().is_err());
        assert!(
            events
                .accept(&Event::Http {
                    chunk: HttpChunk {
                        handle: String::new(),
                        status: 200,
                        headers: Default::default(),
                        data_base64: String::new(),
                        done: true,
                    }
                })
                .is_err()
        );
        events.accept(&Event::Models { models: vec![] }).unwrap();
        events.finish().unwrap();
        assert!(events.accept(&Event::Models { models: vec![] }).is_err());
    }

    #[test]
    fn character_action_limits_are_enforced_by_the_runtime() {
        let target = CharacterTarget {
            device_id: "device".into(),
            character_id: "character".into(),
        };
        let mut events = Events::new(&Operation::Character {
            target: target.clone(),
            event: CharacterEvent::Activated,
        });
        for action in [
            CharacterAction::Speak {
                text: "a".repeat(16385),
            },
            CharacterAction::Expression {
                name: "a".repeat(129),
                duration_ms: 1,
            },
            CharacterAction::Motion {
                asset: "a".repeat(129),
                duration_ms: 1,
            },
            CharacterAction::Expression {
                name: "happy".into(),
                duration_ms: 60001,
            },
            CharacterAction::Motion {
                asset: "wave".into(),
                duration_ms: 60001,
            },
        ] {
            assert!(
                events
                    .accept(&Event::Character {
                        target: target.clone(),
                        action
                    })
                    .is_err()
            );
        }
        events
            .accept(&Event::Character {
                target,
                action: CharacterAction::Expression {
                    name: "a".repeat(128),
                    duration_ms: 60000,
                },
            })
            .unwrap();
    }

    #[test]
    fn character_events_cannot_change_the_authorized_target() {
        let target = CharacterTarget {
            device_id: "device".into(),
            character_id: "character".into(),
        };
        let mut events = Events::new(&Operation::Character {
            target: target.clone(),
            event: CharacterEvent::Activated,
        });
        let event = |target| Event::Character {
            target,
            action: CharacterAction::Speak {
                text: "hello".into(),
            },
        };
        for other in [
            CharacterTarget {
                device_id: "other".into(),
                ..target.clone()
            },
            CharacterTarget {
                character_id: "other".into(),
                ..target.clone()
            },
        ] {
            assert!(events.accept(&event(other)).is_err());
        }
        events.accept(&event(target)).unwrap();
    }

    #[test]
    fn f22_streaming_audio_and_transcription_events_validate_bounds_and_terminal() {
        let mut tts = Events::new(&Operation::Synthesize {
            request: SynthesisRequest {
                endpoint: "http://127.0.0.1".into(),
                options: serde_json::json!({}),
                model: "m".into(),
                text: "hi".into(),
                voice: "v".into(),
                speed: 1.0,
                format: AudioFormat::Pcm16,
            },
        });
        tts.accept(&Event::Audio {
            data_base64: "AAAA".into(),
            sample_rate: 24_000,
            done: false,
        })
        .unwrap();
        tts.accept(&Event::Audio {
            data_base64: String::new(),
            sample_rate: 24_000,
            done: true,
        })
        .unwrap();
        // Events after `done: true` must be rejected.
        assert!(
            tts.accept(&Event::Audio {
                data_base64: "AAAA".into(),
                sample_rate: 24_000,
                done: false,
            })
            .is_err()
        );

        let mut stt = Events::new(&transcription());
        stt.accept(&Event::Transcription {
            text: "こんに".into(),
            is_final: false,
        })
        .unwrap();
        stt.accept(&Event::Transcription {
            text: "こんにちは".into(),
            is_final: true,
        })
        .unwrap();
        assert!(
            stt.accept(&Event::Transcription {
                text: "extra".into(),
                is_final: false,
            })
            .is_err()
        );
    }

    /// A streamed transcript is complete only once a final chunk arrives, and a
    /// silent guest answers with a result value instead.
    #[test]
    fn a_streamed_transcript_owes_a_final_chunk_unless_it_returns_a_result() {
        let mut events = Events::new(&transcription());
        assert!(events.needs_result());
        events.finish().unwrap();
        events
            .accept(&Event::Transcription {
                text: "partial".into(),
                is_final: false,
            })
            .unwrap();
        assert!(!events.needs_result());
        assert!(events.finish().is_err());
        events
            .accept(&Event::Transcription {
                text: "final".into(),
                is_final: true,
            })
            .unwrap();
        events.finish().unwrap();
    }

    /// The `Expected` classifier is the only gate: an event the operation does
    /// not name is refused instead of silently counted.
    #[test]
    fn an_unexpected_event_fails_closed() {
        let target = CharacterTarget {
            device_id: "device".into(),
            character_id: "character".into(),
        };
        let mut events = Events::new(&Operation::Character {
            target: target.clone(),
            event: CharacterEvent::Activated,
        });
        assert!(
            events
                .accept(&Event::Transcription {
                    text: "hi".into(),
                    is_final: true,
                })
                .is_err()
        );
        let mut list = Events::new(&models());
        assert!(
            list.accept(&Event::Character {
                target,
                action: CharacterAction::Speak { text: "hi".into() },
            })
            .is_err()
        );
        assert!(list.accept(&Event::Models { models: vec![] }).is_ok());
        assert!(list.accept(&Event::Models { models: vec![] }).is_err());
    }
}
