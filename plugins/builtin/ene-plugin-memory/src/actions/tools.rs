//! The plugin's own tools: the head's pinned `memory` tool, which acts for the
//! calling companion only, and the hands' `skill_manage` and `context_memory`
//! tools, which never write the person's own skills.

use std::sync::Arc;

use anyhow::Result;
use ene_domain::id::CompanionId;
use ene_domain::types::EmbeddingPurpose;
use ene_plugin_abi::actions::{MemoryUpdateRequest, SkillSaveRequest};
use ene_plugin_abi::hooks::ToolCallOutput;
use ene_plugin_abi::host::{HostContext, IndexDocument, PluginToolCall};
use serde::Deserialize;

use crate::plugin::MemoryPlugin;
use crate::skills::{self, Root};
use crate::storage::{self, ContextMemoryRecord, MemoryMetadata, Premise};

use super::memory::update_premise;
use super::skills::data_dir;
use super::{error_output, overflow_output, text_output};

/// What the work context memo is called in the answers it gives.
const CONTEXT_LABEL: &str = "作業先の環境メモ";
/// How the hands rewrite a memo that would overflow.
const CONTEXT_REWRITE: &str = "action: replace の old_text にいまの本文、new_text に書き直した全体";

/// The head's memory tool, as the head sends it.
#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum MemoryCall {
    /// Keep one memory the person asked about.
    Remember {
        text: String,
        #[serde(default)]
        importance: Option<f64>,
        #[serde(default)]
        scope: Option<String>,
    },
    /// Look one topic up.
    Search {
        query: String,
        #[serde(default)]
        limit: Option<f64>,
    },
    /// Rewrite one premise memo on the spot.
    UpdatePremise {
        text: String,
        #[serde(default)]
        scope: Option<String>,
    },
    /// Change how much one memory matters.
    SetImportance { memory_id: String, importance: f64 },
}

impl MemoryCall {
    /// Whether the call asked for a memory the whole host shares.
    fn wants_shared(&self) -> bool {
        match self {
            Self::Remember { scope, .. } | Self::UpdatePremise { scope, .. } => {
                scope.as_deref() == Some("shared")
            }
            Self::Search { .. } | Self::SetImportance { .. } => false,
        }
    }
}

/// The head's memory tool: it acts for the calling companion only.
pub(super) async fn memory_tool(
    plugin: &MemoryPlugin,
    call: PluginToolCall,
) -> Result<ToolCallOutput> {
    let context = plugin.context()?;
    let Some(companion) = call.companion_id.clone() else {
        return Ok(error_output(
            "どのコンパニオンの記憶か分からないため、この操作はできません。",
        ));
    };
    let Ok(action) = serde_json::from_value::<MemoryCall>(call.arguments) else {
        return Ok(error_output("この操作は、その形の引数では行えません。"));
    };
    let shared = action.wants_shared() && plugin.settings().shared_policy.shares();
    let wants_shared = action.wants_shared();
    Ok(match action {
        MemoryCall::Remember {
            text, importance, ..
        } => remember(&context, &companion, &text, importance, shared).await?,
        MemoryCall::Search { query, limit } => search(&context, &companion, &query, limit).await?,
        MemoryCall::UpdatePremise { text, .. } => {
            update_premise_tool(plugin, &context, &companion, &text, wants_shared).await?
        }
        MemoryCall::SetImportance {
            memory_id,
            importance,
        } => set_importance(&context, &companion, &memory_id, importance).await?,
    })
}

/// Stores one memory the companion was asked to keep.
async fn remember(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    text: &str,
    importance: Option<f64>,
    shared: bool,
) -> Result<ToolCallOutput> {
    let importance = importance
        .unwrap_or(storage::DEFAULT_IMPORTANCE)
        .clamp(0.0, storage::MAX_IMPORTANCE);
    let id = uuid::Uuid::now_v7().to_string();
    let metadata = MemoryMetadata::fresh(importance, Vec::new(), &storage::now_iso8601());
    let embedding = crate::recall::embed(context, text, EmbeddingPurpose::Document).await;
    let document = storage::memory_document(
        &id,
        (!shared).then(|| companion.clone()),
        &storage::clamp_chars(text, storage::MEMORY_TEXT_BUDGET),
        &metadata,
        embedding,
    )?;
    context.index_put(document).await?;
    let scope = if shared {
        "、仲間とも分け合います"
    } else {
        ""
    };
    Ok(text_output(format!("覚えました（{id}{scope}）。")))
}

/// Searches the companion's memories for one topic.
async fn search(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    query: &str,
    limit: Option<f64>,
) -> Result<ToolCallOutput> {
    let limit = limit.map_or(5, |value| value.clamp(1.0, 20.0) as usize);
    let embedding = crate::recall::embed(context, query, EmbeddingPurpose::Query).await;
    let hits = storage::search_memories(
        context,
        companion,
        Some(query.to_owned()),
        embedding,
        limit.saturating_mul(2),
    )
    .await?;
    if hits.is_empty() {
        return Ok(text_output("ぴったり合う思い出は見つかりませんでした。"));
    }
    let mut text = String::from("思い出したこと:\n");
    for hit in hits.iter().take(limit) {
        text.push_str(&format!("- {}\n", hit.text.trim()));
    }
    Ok(text_output(text))
}

/// Rewrites a premise memo on the spot, leaving the cached head alone.
async fn update_premise_tool(
    plugin: &MemoryPlugin,
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    text: &str,
    wants_shared: bool,
) -> Result<ToolCallOutput> {
    // The shared memo is what the companions of this host live by, so the
    // person's `shared_policy` decides whether a companion may write it at all.
    if wants_shared && !plugin.settings().shared_policy.shares() {
        return Ok(error_output(
            "いまは仲間と共有しない設定なので、共通の前提メモは書き換えられません。",
        ));
    }
    let premise = if wants_shared {
        Premise::Shared
    } else {
        Premise::Companion(companion.clone())
    };
    let current = premise.load(context).await?;
    if !storage::fits(text, storage::PREMISE_BUDGET) {
        return Ok(overflow_output(
            "前提メモ",
            &current.text,
            storage::PREMISE_BUDGET,
            "action: update_premise の text に、全体を書き直した本文",
        ));
    }
    // The whole text over whatever the memo holds now: the companion read it
    // above, and the settings page's own revision check belongs to the screen.
    let request = MemoryUpdateRequest {
        id: premise.name(),
        text: Some(text.to_owned()),
        importance: None,
        base_revision: None,
    };
    match update_premise(plugin, context, &request, premise).await {
        Ok(_) => Ok(text_output(
            "前提メモを書き換えました。先頭のメモは次の会話圧縮で入れ替え、いまは今回の末尾で補います。",
        )),
        Err(_) => Ok(error_output(
            "前提メモはほかの書き込みと重なりました。少し置いて、もう一度書き直してください。",
        )),
    }
}

/// Changes how much one memory matters: only a memory the calling companion
/// owns, or a shared one, since another companion's private memory is not its
/// to weigh.
async fn set_importance(
    context: &Arc<dyn HostContext>,
    companion: &CompanionId,
    id: &str,
    importance: f64,
) -> Result<ToolCallOutput> {
    if !(0.0..=storage::MAX_IMPORTANCE).contains(&importance) {
        return Ok(error_output(format!(
            "大切さは 0 から {} までで指定します。",
            storage::MAX_IMPORTANCE
        )));
    }
    let Some(document) = context.index_get(id).await? else {
        return Ok(error_output("その記憶は見つかりませんでした。"));
    };
    if document
        .companion_id
        .as_ref()
        .is_some_and(|owner| owner != companion)
    {
        return Ok(error_output(
            "その記憶は別のコンパニオンのものなので、大切さは変えられません。",
        ));
    }
    let mut metadata = storage::metadata_of(&document.metadata);
    metadata.importance = importance;
    metadata.updated_at = storage::now_iso8601();
    metadata.revision = metadata.revision.saturating_add(1);
    context
        .index_put(IndexDocument {
            metadata: serde_json::to_value(&metadata)?,
            ..document
        })
        .await?;
    Ok(text_output(format!("大切さを {importance} に変えました。")))
}

/// The hands' `skill_manage` tool, as the hands send it.
#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum SkillCall {
    /// Write one learned skill, replacing what the name held.
    Create {
        name: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        context: Option<String>,
        #[serde(default)]
        body: String,
    },
    /// Rewrite part of one learned skill's body.
    Patch {
        name: String,
        old_text: String,
        new_text: String,
    },
    /// Delete one learned skill.
    Delete { name: String },
    /// Read one skill's body.
    Read { name: String },
}

/// The hands' `SKILL.md` tool: the companion's own learned procedures.
pub(super) async fn skill_tool(
    plugin: &MemoryPlugin,
    call: PluginToolCall,
) -> Result<ToolCallOutput> {
    let context = plugin.context()?;
    let Ok(dir) = data_dir(&context) else {
        return Ok(error_output(
            "このホストは作業用のデータ領域を渡していないため、スキルを残せません。",
        ));
    };
    let Ok(call) = serde_json::from_value::<SkillCall>(call.arguments) else {
        return Ok(error_output("この操作は、その形の引数では行えません。"));
    };
    match call {
        // `settings/skills/` belongs to the person: a companion that wrote the
        // same name there would only shadow their document.
        SkillCall::Create {
            name,
            description,
            context,
            body,
        } => {
            if skills::read_from(dir, Root::Settings, &name)?.is_some() {
                return Ok(error_output(
                    "このスキル名は利用者が設定で登録しているため変更できません。",
                ));
            }
            let request = SkillSaveRequest {
                name,
                description,
                context,
                body,
            };
            let document = skills::save(dir, Root::Conversation, &request)?;
            Ok(text_output(format!(
                "スキル `{}` を残しました。",
                document.name
            )))
        }
        SkillCall::Patch {
            name,
            old_text,
            new_text,
        } => {
            let Some(document) = skills::read_from(dir, Root::Conversation, &name)? else {
                return Ok(error_output(
                    if skills::read_from(dir, Root::Settings, &name)?.is_some() {
                        format!(
                            "スキル `{name}` は利用者が設定で登録しているため、ここからは直せません。設定画面から編集してください。"
                        )
                    } else {
                        format!("スキル `{name}` はまだありません。create で作ってください。")
                    },
                ));
            };
            if !document.body.contains(&old_text) {
                return Ok(error_output("その文は本文に見つかりませんでした。"));
            }
            let request = SkillSaveRequest {
                name,
                description: document.description,
                context: document.context,
                body: document.body.replace(&old_text, &new_text),
            };
            let saved = skills::save(dir, Root::Conversation, &request)?;
            Ok(text_output(format!(
                "スキル `{}` を更新しました。",
                saved.name
            )))
        }
        // The person's own document is deleted from the settings screen, never
        // by a companion.
        SkillCall::Delete { name } => {
            if skills::read_from(dir, Root::Conversation, &name)?.is_none() {
                return Ok(
                    if skills::read_from(dir, Root::Settings, &name)?.is_some() {
                        error_output(format!(
                            "スキル `{name}` は利用者が設定で登録しているため、設定画面から削除してください。"
                        ))
                    } else {
                        text_output(format!("スキル `{name}` はまだありません。"))
                    },
                );
            }
            skills::delete_from(dir, Root::Conversation, &name)?;
            Ok(text_output(format!("スキル `{name}` を消しました。")))
        }
        SkillCall::Read { name } => match skills::read(dir, &name)? {
            Some(document) => Ok(text_output(document.body)),
            None => Ok(error_output(format!("スキル `{name}` はまだありません。"))),
        },
    }
}

/// The hands' environment memo tool, as the hands send it.
#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum ContextCall {
    /// Read one work context's memo.
    Get {
        #[serde(default)]
        scope: Option<String>,
    },
    /// Append to it.
    Add {
        #[serde(default)]
        scope: Option<String>,
        text: String,
    },
    /// Replace part of it.
    Replace {
        #[serde(default)]
        scope: Option<String>,
        old_text: String,
        new_text: String,
    },
    /// Remove part of it.
    Remove {
        #[serde(default)]
        scope: Option<String>,
        old_text: String,
    },
}

impl ContextCall {
    /// The work context the call names, when it names one.
    fn scope(&self) -> Option<&str> {
        match self {
            Self::Get { scope }
            | Self::Add { scope, .. }
            | Self::Replace { scope, .. }
            | Self::Remove { scope, .. } => scope.as_deref(),
        }
    }
}

/// The hands' environment memo tool: about 2,000 characters per work context,
/// never cut short.
pub(super) async fn context_tool(
    plugin: &MemoryPlugin,
    call: PluginToolCall,
) -> Result<ToolCallOutput> {
    let context = plugin.context()?;
    let Ok(call) = serde_json::from_value::<ContextCall>(call.arguments) else {
        return Ok(error_output("この操作は、その形の引数では行えません。"));
    };
    // One normal form for the scope, so the memo a session is shown is the memo
    // the hands wrote, whatever separators the two wrote it with.
    let scope = storage::normalize_scope(call.scope().unwrap_or_default());
    let record = storage::load_context_memory(&context, &scope).await?;
    let overflow = || {
        overflow_output(
            CONTEXT_LABEL,
            &record.text,
            storage::CONTEXT_BUDGET,
            CONTEXT_REWRITE,
        )
    };
    match call {
        ContextCall::Get { .. } => Ok(text_output(if record.text.trim().is_empty() {
            "まだ何も残っていません。".to_owned()
        } else {
            record.text
        })),
        ContextCall::Add { text, .. } => {
            let combined = if record.text.trim().is_empty() {
                text
            } else {
                format!("{}\n{text}", record.text.trim_end())
            };
            if !storage::fits(&combined, storage::CONTEXT_BUDGET) {
                return Ok(overflow());
            }
            save_context(&context, &scope, &record.text, &combined).await
        }
        ContextCall::Replace {
            old_text, new_text, ..
        } => {
            if !record.text.contains(&old_text) {
                return Ok(error_output("その文は環境メモに見つかりませんでした。"));
            }
            let updated = record.text.replace(&old_text, &new_text);
            if !storage::fits(&updated, storage::CONTEXT_BUDGET) {
                return Ok(overflow());
            }
            save_context(&context, &scope, &record.text, &updated).await
        }
        ContextCall::Remove { old_text, .. } => {
            if !record.text.contains(&old_text) {
                return Ok(error_output("その文は環境メモに見つかりませんでした。"));
            }
            let updated = record.text.replace(&old_text, "");
            save_context(&context, &scope, &record.text, &updated).await
        }
    }
}

/// Writes one work context's environment memo, losing to a write that landed
/// between the read and this call instead of overwriting it.
async fn save_context(
    context: &Arc<dyn HostContext>,
    scope: &str,
    read: &str,
    text: &str,
) -> Result<ToolCallOutput> {
    let changed =
        storage::change::<ContextMemoryRecord>(context, &storage::context_key(scope), |held| {
            if held.map_or("", |held| held.text.as_str()) != read {
                return None;
            }
            Some(ContextMemoryRecord {
                text: text.trim().to_owned(),
                updated_at: storage::now_iso8601(),
            })
        })
        .await?;
    if changed != storage::Change::Written {
        return Ok(error_output(format!(
            "{CONTEXT_LABEL}（{scope}）はほかの書き込みと重なりました。読み直して、もう一度どうぞ。"
        )));
    }
    Ok(text_output(format!(
        "{CONTEXT_LABEL}（{scope}）を更新しました。"
    )))
}
