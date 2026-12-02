//! Deterministic contract fixtures, not a production task engine.
#[cfg(target_family = "wasm")]
mod guest {
    use ene_plugin::*;
    use serde_json::{Value, json};
    use std::cell::{Cell, RefCell};

    ene_plugin::export! {
        pub fn ene_initialize() -> Result<Value, Failure> {
            Ok(json!({"events":true,"state":true,"consultation":true,"cancellation":true,"formats":["pcm_s16le"]}))
        }
    }

    thread_local! {
        static STEP: Cell<Step> = const { Cell::new(Step::Idle) };
        static CWD: RefCell<String> = const { RefCell::new(String::new()) };
    }
    /// The harness session state a real guest derives from the turn inputs:
    /// `Start` opens (or reopens) the session, `Prompt` continues the live
    /// one, and a turn parked on a permission request answers `Respond`.
    #[derive(Clone, Copy, PartialEq)]
    enum Step {
        /// No harness session: only `Start` is valid.
        Idle,
        /// A session exists with no turn in flight: `Prompt` continues it.
        Live,
        /// A turn is parked on the permission request: `Respond` or `Cancel`.
        AwaitingPermission,
    }

    const PERMISSION: &str = "permission-1";

    fn text_of(prompt: &[ContentBlock]) -> String {
        prompt
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn harness(input: &HarnessInput) -> Result<HarnessEvent, Failure> {
        Ok(match input {
            HarnessInput::Start { prompt, cwd } => {
                // The host opens a session only when it holds none, so a
                // second `Start` begins a fresh session rather than failing.
                STEP.set(Step::AwaitingPermission);
                CWD.set(cwd.clone());
                let instruction = text_of(prompt);
                emit_update(SessionUpdate::Plan(Plan::new(vec![
                    PlanEntry::new(
                        "参照データを確認する",
                        PlanEntryPriority::High,
                        PlanEntryStatus::InProgress,
                    ),
                    PlanEntry::new(
                        "結果をまとめる",
                        PlanEntryPriority::Medium,
                        PlanEntryStatus::Pending,
                    ),
                ])))?;
                let mut chunk = ContentChunk::new(text_block(format!(
                    "{instruction} の参照データを確認します。"
                )));
                chunk.message_id = Some("progress".into());
                emit_update(SessionUpdate::AgentMessageChunk(chunk))?;
                emit_update(SessionUpdate::ToolCall(
                    ToolCall::new("tool-1", "参照データを確認")
                        .name("reference.inspect")
                        .kind(ToolKind::Read),
                ))?;
                HarnessEvent::RequestPermission {
                    request_id: PERMISSION.into(),
                    tool_call: ToolCallUpdate::new(
                        "tool-1",
                        ToolCallUpdateFields::new()
                            .name("reference.inspect".to_owned())
                            .raw_input(json!({"item": "reference data"})),
                    ),
                    options: vec![
                        PermissionOption::new("allow", "許可する", PermissionOptionKind::AllowOnce),
                        PermissionOption::new("deny", "拒否する", PermissionOptionKind::RejectOnce),
                    ],
                }
            }
            HarnessInput::Prompt { prompt } => {
                if STEP.get() != Step::Live {
                    return Err(Failure::new("no harness session"));
                }
                let follow_up = text_of(prompt);
                let cwd = CWD.with_borrow(Clone::clone);
                let mut chunk = ContentChunk::new(text_block(format!(
                    "追加指示「{follow_up}」を受け付けました。作業ディレクトリは {cwd} です。"
                )));
                chunk.message_id = Some("follow-up".into());
                emit_update(SessionUpdate::AgentMessageChunk(chunk))?;
                HarnessEvent::Stop {
                    stop_reason: StopReason::EndTurn,
                }
            }
            HarnessInput::Respond {
                request_id,
                outcome,
            } => {
                if STEP.get() != Step::AwaitingPermission {
                    return Err(Failure::new("no permission request"));
                }
                if request_id != PERMISSION {
                    return Err(Failure::new("wrong permission request"));
                }
                STEP.set(Step::Live);
                let allowed = matches!(
                    outcome,
                    RequestPermissionOutcome::Selected(selected)
                        if selected.option_id.0.as_ref() == "allow"
                );
                if allowed {
                    emit_update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                        "tool-1",
                        ToolCallUpdateFields::new().status(ToolCallStatus::InProgress),
                    )))?;
                    emit_update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                        "tool-1",
                        ToolCallUpdateFields::new()
                            .status(ToolCallStatus::Completed)
                            .content(vec![ToolCallContent::Content(Content::new(text_block(
                                "参照データを確認しました。",
                            )))]),
                    )))?;
                    let mut chunk = ContentChunk::new(text_block("参照タスクを完了しました。"));
                    chunk.message_id = Some("report".into());
                    emit_update(SessionUpdate::AgentMessageChunk(chunk))?;
                    HarnessEvent::Stop {
                        stop_reason: StopReason::EndTurn,
                    }
                } else {
                    HarnessEvent::Stop {
                        stop_reason: StopReason::Refusal,
                    }
                }
            }
            HarnessInput::Cancel => {
                // A cancelled turn leaves a live session, as ACP does.
                if STEP.get() != Step::Idle {
                    STEP.set(Step::Live);
                }
                HarnessEvent::Stop {
                    stop_reason: StopReason::Cancelled,
                }
            }
            // `HarnessInput` is `#[non_exhaustive]`, so a plugin built against
            // this SDK must tolerate a host that sends a kind it does not know.
            // Ending the turn is the safe default: staying live would leave the
            // host waiting on an event that never arrives.
            _ => HarnessEvent::Stop {
                stop_reason: StopReason::Refusal,
            },
        })
    }

    fn emit_update(update: SessionUpdate) -> Result<(), Failure> {
        emit(Event::Harness {
            event: HarnessEvent::Update { update },
        })
    }

    ene_plugin::export! {
        pub fn ene_invoke(operation: Operation) -> Result<Value, Failure> {
            match operation {
                Operation::Transcribe { request } => {
                    if request.sample_rate != 16_000 || request.pcm_base64.is_empty() {
                        return Err(Failure::new("expected nonempty 16 kHz fixture audio"));
                    }
                    return Ok(serde_json::to_value(TranscriptionResult {
                        text: "reference transcript".into(),
                    })?);
                }
                Operation::Observe {
                    application, idle, ..
                } => {
                    return Ok(json!({"observation":application,"interpretation":
                        if idle == Some(true) { "離席中" } else { "前面アプリを検出" }}));
                }
                Operation::Character { target, event } => {
                    if let CharacterEvent::Custom { data, .. } = &event {
                        let name = data
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or_else(|| Failure::new("name required"))?;
                        emit(Event::Character {
                            target,
                            action: CharacterAction::Expression {
                                name: name.into(),
                                duration_ms: 0,
                            },
                        })?;
                        return Ok(json!({}));
                    }
                    if matches!(
                        event,
                        CharacterEvent::Activated | CharacterEvent::ConversationFinished { .. }
                    ) {
                        // The state service holds a JSON value, so a stored count
                        // survives a host that changed its own bookkeeping.
                        let count = state_read("visits")?
                            .and_then(|value| value.as_u64())
                            .unwrap_or(0)
                            .checked_add(1)
                            .ok_or_else(|| Failure::new("visit count overflow"))?;
                        state_write("visits", json!(count))?;
                        emit(Event::Character {
                            target,
                            action: CharacterAction::Expression {
                                name: "happy".into(),
                                duration_ms: 1500,
                            },
                        })?;
                        return Ok(json!({"visits":count}));
                    }
                }
                Operation::Harness { input } => {
                    let event = harness(&input)?;
                    emit(Event::Harness { event })?;
                }
                Operation::Hook { event } => {
                    let decision = match event {
                        HookEvent::Perception { .. } => HookDecision::MaskPerception {
                            observation: false,
                            interpretation: true,
                        },
                        HookEvent::PreSpeech { .. } => HookDecision::TuneSpeech { speed: 1.05 },
                        _ => HookDecision::Continue,
                    };
                    return Ok(serde_json::to_value(decision)?);
                }
                _ => return Err(Failure::new("unsupported operation")),
            }
            Ok(json!({}))
        }
    }
}
