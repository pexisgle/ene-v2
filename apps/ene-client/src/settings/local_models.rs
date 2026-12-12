//! `接続` → `ローカルモデル`: run models on the host's own hardware.
//!
//! The host detects its memory and GPU and recommends a model per role. The
//! page lets the user tick the roles to run locally, swap a model, and start
//! one setup that downloads the engines and the
//! models, then assigns them to the selected companion.

use super::*;
use crate::network::LocalAction;
use crate::ui::widgets::{ButtonStyle, StatusTone};

/// The roles the page offers, each standing for the uses the host fills.
const LOCAL_ROLES: [(Role, &str, &str); 5] = [
    (
        Role::Embedding,
        "埋め込み",
        "記憶の検索に使います。小さく速いモデルです。",
    ),
    (
        Role::Perception,
        "目",
        "画面の変化を読み取ります。画像は端末の外へ送られません。",
    ),
    (
        Role::Dialogue,
        "対話・作業・整理",
        "会話、作業、記憶の整理を担当します。",
    ),
    (
        Role::Transcription,
        "音声認識",
        "話しかけた声を文字にします（whisper.cpp）。",
    ),
    (
        Role::Synthesis,
        "読み上げ",
        "返事を声にします（VOICEVOX）。",
    ),
];

/// The resource levels, as the host names them, with what each means.
const LEVELS: [(&str, &str, &str); 3] = [
    (
        "light",
        "控えめ（おすすめ）",
        "普段使いのアプリ程度。常駐するモデルは CPU で小さく、GPU は使うときだけ短時間使います。",
    ),
    (
        "standard",
        "標準",
        "常駐するモデルにも GPU を少し使い、使い終わったモデルを 10 分保ちます。",
    ),
    (
        "generous",
        "積極",
        "大きなモデルを優先します。ゲームなど他の重い作業と同時に使うときは向きません。",
    ),
];

/// The llama.cpp builds, as the host names them, with what each needs.
const BACKENDS: [(&str, &str, &str); 6] = [
    (
        "cuda",
        "CUDA（NVIDIA）",
        "NVIDIA の GPU で最も速く動きます。",
    ),
    (
        "vulkan",
        "Vulkan",
        "GPU のドライバーだけで動きます。AMD・Intel・NVIDIA のどれでも使えます。",
    ),
    (
        "rocm",
        "ROCm（AMD）",
        "AMD の HIP ランタイムを使います。文章の読み込みが速くなることがあります。GPU が見つからなければ Vulkan に切り替えます。",
    ),
    (
        "sycl",
        "SYCL（Intel）",
        "Intel Arc 向けのビルドで、必要なランタイムを同梱しています。GPU が見つからなければ Vulkan に切り替えます。",
    ),
    ("metal", "Metal", "Apple シリコンの GPU で動きます。"),
    ("cpu", "CPU のみ", "GPU を使いません。"),
];

const PICKER_IDS: [&str; 4] = [
    "local-model-embedding",
    "local-model-perception",
    "local-model-dialogue",
    "local-model-transcription",
];

/// The roles a fresh page starts with: the light ones every machine runs.
pub(crate) fn default_roles() -> Vec<Role> {
    vec![Role::Embedding, Role::Perception]
}

fn gb(mb: u64) -> String {
    format!("{:.1} GB", mb as f64 / 1024.0)
}

fn recommended(runtime: &w::LocalRuntime, role: Role) -> Option<&str> {
    runtime
        .recommendation
        .as_option()?
        .choices
        .iter()
        .find(|choice| choice.role == role)
        .map(|choice| choice.model_id.as_str())
}

/// The model the page will install for `role`: the user's pick or the
/// recommendation.
fn chosen<'a>(settings: &'a Settings, runtime: &'a w::LocalRuntime, role: Role) -> Option<&'a str> {
    settings
        .local_choices
        .get(&(role as i32))
        .map(String::as_str)
        .or_else(|| recommended(runtime, role))
}

/// The setup the page asks for.
pub(crate) fn request(settings: &Settings, companion_id: &str) -> Option<w::LocalSetupRequest> {
    let runtime = settings.local_runtime.as_ref()?;
    let roles: Vec<Role> = LOCAL_ROLES
        .iter()
        .map(|(role, ..)| *role)
        .filter(|role| settings.local_roles.contains(role))
        .collect();
    if roles.is_empty() {
        return None;
    }
    let choices = roles
        .iter()
        .filter_map(|role| {
            let pick = settings.local_choices.get(&(*role as i32))?;
            (Some(pick.as_str()) != recommended(runtime, *role)).then(|| w::LocalChoice {
                role: (*role).into(),
                model_id: pick.clone(),
                ..Default::default()
            })
        })
        .collect();
    Some(w::LocalSetupRequest {
        roles: roles.into_iter().map(Into::into).collect(),
        choices,
        backend: settings.local_backend.clone().unwrap_or_default(),
        companion_id: companion_id.to_owned(),
        ..Default::default()
    })
}

pub(super) fn page(settings: &Settings, studio: Studio<'_>, cx: &Context<Window>) -> AnyElement {
    let theme = Theme::strawberry_milk();
    let refresh = widgets::action_button(
        "local-refresh",
        "再読み込み",
        Tone::Ghost,
        cx,
        |window, _, cx| window.apply_settings(Action::Local(LocalAction::Refresh), cx),
    );
    let heading = widgets::section_heading("この PC で動かすモデル", Some(refresh), &theme);
    let Some(runtime) = settings.local_runtime.as_ref() else {
        return div()
            .v_flex()
            .gap(px(12.))
            .child(heading)
            .child(
                div()
                    .text_sm()
                    .text_color(theme.ink_muted)
                    .child("ホストの環境を確認しています…"),
            )
            .into_any_element();
    };
    let job = runtime.job.as_option().cloned().unwrap_or_default();
    div()
        .v_flex()
        .w_full()
        .gap(px(14.))
        .child(heading)
        .child(hardware_card(runtime, &theme))
        .child(level_card(runtime, &job, &theme, cx))
        .child(usage_card(runtime, &theme))
        .child(roles_card(settings, runtime, &job, &theme, cx))
        .child(backend_card(settings, runtime, &job, &theme, cx))
        .child(setup_bar(settings, runtime, &job, studio, &theme, cx))
        .child(engines_card(runtime, &job, &theme, cx))
        .child(installed_card(runtime, &job, &theme, cx))
        .into_any_element()
}

fn hardware_card(runtime: &w::LocalRuntime, theme: &Theme) -> AnyElement {
    let hardware = runtime.hardware.as_option().cloned().unwrap_or_default();
    let gpus = if hardware.gpus.is_empty() {
        "GPU: 検出なし".to_owned()
    } else {
        hardware
            .gpus
            .iter()
            .map(|gpu| {
                if gpu.integrated {
                    format!("GPU: {}（内蔵・メインメモリを共有）", gpu.name)
                } else if gpu.memory_mb == 0 {
                    format!("GPU: {}（メモリは導入後に確認）", gpu.name)
                } else {
                    format!("GPU: {}（{}）", gpu.name, gb(gpu.memory_mb))
                }
            })
            .collect::<Vec<_>>()
            .join("、")
    };
    let notes = runtime
        .recommendation
        .as_option()
        .map_or_else(Vec::new, |plan| plan.notes.clone());
    widgets::card(theme)
        .px(px(16.))
        .py(px(12.))
        .gap(px(6.))
        .child(div().text_sm().child(format!(
            "メモリ {}（空き {}）・CPU {} スレッド・空きディスク {}",
            gb(hardware.memory_mb),
            gb(hardware.available_memory_mb),
            hardware.cpus,
            gb(hardware.disk_free_mb)
        )))
        .child(div().text_sm().child(gpus))
        .children(
            notes
                .into_iter()
                .map(|note| div().text_xs().text_color(theme.ink_muted).child(note)),
        )
        .into_any_element()
}

fn level_card(
    runtime: &w::LocalRuntime,
    job: &w::LocalJob,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let selected = if runtime.resource_level.is_empty() {
        LEVELS[0].0.to_owned()
    } else {
        runtime.resource_level.clone()
    };
    let help = LEVELS
        .iter()
        .find(|(level, ..)| *level == selected)
        .map_or("", |(_, _, help)| help);
    let choices = LEVELS
        .iter()
        .map(|(level, label, _)| Choice {
            value: (*level).to_owned(),
            label: (*label).to_owned(),
            detail: None,
        })
        .collect();
    let budget = runtime.budget.as_option().cloned().unwrap_or_default();
    let mut limits = format!("常駐: メモリ {}", gb(budget.resident_memory_mb));
    if budget.resident_gpu_mb > 0 {
        limits.push_str(&format!("・GPU {}", gb(budget.resident_gpu_mb)));
    }
    limits.push_str(&format!(
        "／使うときだけ: メモリ {}",
        gb(budget.on_demand_memory_mb)
    ));
    if budget.on_demand_gpu_mb > 0 {
        limits.push_str(&format!("・GPU {}", gb(budget.on_demand_gpu_mb)));
    }
    limits.push_str(&format!(
        "（{} 分使わなければ解放）",
        budget.idle_seconds / 60
    ));
    let select = widgets::deferred_value(cx, |window, level: &String, _, cx| {
        window.apply_settings(Action::Local(LocalAction::SetLevel(level.clone())), cx);
    });
    let picker = div().w(px(260.)).flex_none().child(Picker {
        id: "local-resource-level",
        placeholder: "資源レベル",
        selected,
        choices,
        on_select: select,
    });
    widgets::card(theme)
        .px(px(16.))
        .py(px(12.))
        .gap(px(6.))
        .child(
            div()
                .h_flex()
                .gap(px(12.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .child("資源の使い方"),
                )
                .when(!job.running, |row| row.child(picker)),
        )
        .child(div().text_xs().text_color(theme.ink_muted).child(help))
        .child(div().text_xs().text_color(theme.ink_muted).child(limits))
        .into_any_element()
}

/// What the running models hold right now.
fn usage_card(runtime: &w::LocalRuntime, theme: &Theme) -> AnyElement {
    if runtime.servers.is_empty() {
        return div().into_any_element();
    }
    let total: u64 = runtime.servers.iter().map(|server| server.memory_mb).sum();
    let mut card = widgets::card(theme)
        .px(px(16.))
        .py(px(12.))
        .gap(px(4.))
        .child(
            div()
                .text_sm()
                .child(format!("動作中のモデル（合計メモリ {}）", gb(total))),
        );
    for server in &runtime.servers {
        let label = runtime
            .catalog
            .iter()
            .find(|model| model.id == server.model_id)
            .map_or(server.model_id.as_str(), |model| model.label.as_str());
        card = card.child(div().text_xs().text_color(theme.ink_muted).child(format!(
            "{label}: メモリ {}・{}・{}{}",
            gb(server.memory_mb),
            if server.gpu { "GPU" } else { "CPU" },
            if server.resident {
                "常駐"
            } else {
                "使うときだけ"
            },
            if server.ready {
                ""
            } else {
                "・読み込み中"
            }
        )));
    }
    card.into_any_element()
}

fn roles_card(
    settings: &Settings,
    runtime: &w::LocalRuntime,
    job: &w::LocalJob,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let mut card = widgets::card(theme).px(px(16.)).py(px(8.)).gap(px(4.));
    for ((role, label, help), picker_id) in LOCAL_ROLES.into_iter().zip(PICKER_IDS) {
        let enabled = settings.local_roles.contains(&role);
        let toggle = crate::ui::widgets::toggle_switch(
            gpui::SharedString::from(format!("local-role-{}", role as i32)),
            enabled,
            !job.running,
            theme,
            widgets::deferred(cx, move |window, _, cx| {
                let roles = &mut window.editor().local_roles;
                if let Some(index) = roles.iter().position(|entry| *entry == role) {
                    roles.remove(index);
                } else {
                    roles.push(role);
                }
                cx.notify();
            }),
        );
        let choices: Vec<Choice> = runtime
            .catalog
            .iter()
            .filter(|model| model.roles.contains(&role.into()))
            .map(|model| Choice {
                value: model.id.clone(),
                label: model.label.clone(),
                detail: Some(format!(
                    "{}・メモリ {}・{}{}",
                    gb(model.download_mb),
                    gb(model.memory_mb),
                    model.license,
                    if model.installed {
                        "・導入済み"
                    } else {
                        ""
                    }
                )),
            })
            .collect();
        let selected = chosen(settings, runtime, role)
            .unwrap_or_default()
            .to_owned();
        let note = if selected.is_empty() {
            "この環境ではおすすめのモデルがありません。選ぶと動かせますが、遅くなることがあります。"
        } else if recommended(runtime, role) == Some(selected.as_str()) {
            "おすすめ"
        } else {
            "選択中"
        };
        let select = widgets::deferred_value(cx, move |window, model: &String, _, cx| {
            window
                .editor()
                .local_choices
                .insert(role as i32, model.clone());
            cx.notify();
        });
        card = card.child(
            div()
                .w_full()
                .py(px(8.))
                .h_flex()
                .gap(px(12.))
                .child(toggle)
                .child(
                    div()
                        .v_flex()
                        .w(px(220.))
                        .flex_none()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .child(label),
                        )
                        .child(div().text_xs().text_color(theme.ink_muted).child(help)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .v_flex()
                        .gap(px(2.))
                        .child(Picker {
                            id: picker_id,
                            placeholder: "モデルを選択",
                            selected,
                            choices,
                            on_select: select,
                        })
                        .child(div().text_xs().text_color(theme.ink_muted).child(note)),
                ),
        );
    }
    card.into_any_element()
}

/// The build setup installs: the installed one, else the recommendation.
fn current_backend<'a>(settings: &'a Settings, runtime: &'a w::LocalRuntime) -> &'a str {
    settings.local_backend.as_deref().unwrap_or_else(|| {
        runtime
            .engines
            .iter()
            .find(|engine| engine.engine == "llama.cpp" && !engine.version.is_empty())
            .map(|engine| engine.backend.as_str())
            .or_else(|| {
                runtime
                    .recommendation
                    .as_option()
                    .map(|plan| plan.backend.as_str())
            })
            .unwrap_or_default()
    })
}

/// Lets the user pick another llama.cpp build when the machine can run
/// more than one GPU build.
fn backend_card(
    settings: &Settings,
    runtime: &w::LocalRuntime,
    job: &w::LocalJob,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let offered = runtime
        .recommendation
        .as_option()
        .map_or_else(Vec::new, |plan| plan.backends.clone());
    if offered.len() < 2 {
        return div().into_any_element();
    }
    let recommended = offered.first().cloned().unwrap_or_default();
    let selected = current_backend(settings, runtime).to_owned();
    let label = |name: &str| {
        BACKENDS
            .iter()
            .find(|(backend, ..)| *backend == name)
            .map_or_else(|| name.to_owned(), |(_, label, _)| (*label).to_owned())
    };
    let help = BACKENDS
        .iter()
        .find(|(backend, ..)| *backend == selected)
        .map_or("", |(_, _, help)| help);
    let choices = offered
        .iter()
        .map(|backend| Choice {
            value: backend.clone(),
            label: label(backend),
            detail: (*backend == recommended).then(|| "おすすめ".to_owned()),
        })
        .collect();
    let select = widgets::deferred_value(cx, |window, backend: &String, _, cx| {
        window.editor().local_backend = Some(backend.clone());
        cx.notify();
    });
    widgets::card(theme)
        .px(px(16.))
        .py(px(12.))
        .gap(px(6.))
        .child(
            div()
                .h_flex()
                .gap(px(12.))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .child("GPU の使い方"),
                )
                .when(!job.running, |row| {
                    row.child(div().w(px(260.)).flex_none().child(Picker {
                        id: "local-backend",
                        placeholder: "ビルド",
                        selected,
                        choices,
                        on_select: select,
                    }))
                }),
        )
        .child(div().text_xs().text_color(theme.ink_muted).child(help))
        .child(
            div()
                .text_xs()
                .text_color(theme.ink_muted)
                .child("変えるとセットアップのときに llama.cpp を入れ直します。"),
        )
        .into_any_element()
}

fn setup_bar(
    settings: &Settings,
    runtime: &w::LocalRuntime,
    job: &w::LocalJob,
    studio: Studio<'_>,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let mut bar = div().w_full().v_flex().gap(px(8.));
    if job.running {
        let progress = if job.total_bytes > 0 {
            format!(
                "{}（{} / {}）",
                job.stage,
                gb(job.done_bytes / (1024 * 1024)),
                gb(job.total_bytes / (1024 * 1024))
            )
        } else {
            format!("{}…", job.stage)
        };
        return bar
            .child(
                div()
                    .h_flex()
                    .gap(px(10.))
                    .child(StatusTone::Neutral.pill("準備中", theme))
                    .child(div().text_sm().child(progress)),
            )
            .child(widgets::action_button(
                "local-cancel",
                "キャンセル",
                Tone::Ghost,
                cx,
                |window, _, cx| window.apply_settings(Action::Local(LocalAction::Cancel), cx),
            ))
            .into_any_element();
    }
    if !job.error.is_empty() {
        bar = bar.child(
            div()
                .h_flex()
                .gap(px(10.))
                .child(StatusTone::Danger.pill("失敗", theme))
                .child(div().text_sm().child(explain(&job.error).to_owned())),
        );
    }
    let mut seen = Vec::new();
    let download: u64 = LOCAL_ROLES
        .iter()
        .filter(|(role, ..)| settings.local_roles.contains(role))
        .filter_map(|(role, ..)| chosen(settings, runtime, *role))
        .filter(|id| {
            let fresh = !seen.contains(id);
            seen.push(*id);
            fresh
        })
        .filter_map(|id| runtime.catalog.iter().find(|model| model.id == id))
        .filter(|model| !model.installed)
        .map(|model| model.download_mb)
        .sum();
    let ready = request(settings, studio.companion_id).is_some();
    let companion = studio.companion_id.to_owned();
    bar.child(
        div()
            .h_flex()
            .gap(px(12.))
            .child(widgets::action_button(
                "local-setup",
                "ダウンロードしてセットアップ",
                ButtonStyle::new(Tone::Primary).enabled(ready),
                cx,
                move |window, _, cx| {
                    if let Some(request) = request(window.editor(), &companion) {
                        window.apply_settings(Action::Local(LocalAction::Setup(request)), cx);
                    }
                },
            ))
            .child(div().text_sm().text_color(theme.ink_muted).child(format!(
                "ダウンロード約 {}。セットアップ後、選択中のコンパニオンに割り当てます。",
                gb(download)
            ))),
    )
    .into_any_element()
}

fn engines_card(
    runtime: &w::LocalRuntime,
    job: &w::LocalJob,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let installed: Vec<_> = runtime
        .engines
        .iter()
        .filter(|engine| !engine.version.is_empty() || engine.external)
        .collect();
    if installed.is_empty() {
        return div().into_any_element();
    }
    let outdated = installed
        .iter()
        .any(|engine| !engine.latest_version.is_empty() && engine.latest_version != engine.version);
    let mut card = widgets::card(theme).px(px(16.)).py(px(12.)).gap(px(6.));
    for engine in installed {
        let text = if engine.external {
            format!("{}: 環境変数で指定したサーバー", engine.engine)
        } else if engine.latest_version.is_empty() || engine.latest_version == engine.version {
            format!("{} {}（{}）", engine.engine, engine.version, engine.backend)
        } else {
            format!(
                "{} {}（{}）→ {} に更新できます",
                engine.engine, engine.version, engine.backend, engine.latest_version
            )
        };
        card = card.child(div().text_sm().child(text));
    }
    card.child(
        div()
            .h_flex()
            .gap(px(8.))
            .child(widgets::action_button(
                "local-check-updates",
                "更新を確認",
                ButtonStyle::new(Tone::Ghost).enabled(!job.running),
                cx,
                |window, _, cx| window.apply_settings(Action::Local(LocalAction::CheckUpdates), cx),
            ))
            .when(outdated, |row| {
                row.child(widgets::action_button(
                    "local-update",
                    "更新する",
                    ButtonStyle::new(Tone::Soft).enabled(!job.running),
                    cx,
                    |window, _, cx| window.apply_settings(Action::Local(LocalAction::Update), cx),
                ))
            }),
    )
    .into_any_element()
}

fn installed_card(
    runtime: &w::LocalRuntime,
    job: &w::LocalJob,
    theme: &Theme,
    cx: &Context<Window>,
) -> AnyElement {
    let models: Vec<_> = runtime
        .catalog
        .iter()
        .filter(|model| model.installed)
        .collect();
    if models.is_empty() {
        return div().into_any_element();
    }
    let mut card = widgets::card(theme).px(px(16.)).py(px(8.)).gap(px(2.));
    for model in models {
        let id = model.id.clone();
        card = card.child(
            div()
                .w_full()
                .py(px(6.))
                .h_flex()
                .justify_between()
                .gap(px(12.))
                .child(div().text_sm().child(format!(
                    "{}（{}・{}）",
                    model.label,
                    gb(model.download_mb),
                    model.license
                )))
                .child(widgets::action_button(
                    gpui::SharedString::from(format!("local-remove-{}", model.id)),
                    "削除",
                    ButtonStyle::new(Tone::Danger).enabled(!job.running),
                    cx,
                    move |window, _, cx| {
                        window.apply_settings(Action::Local(LocalAction::Remove(id.clone())), cx);
                    },
                )),
        );
    }
    div()
        .v_flex()
        .gap(px(8.))
        .child(widgets::section_heading("導入済みのモデル", None, theme))
        .child(card)
        .into_any_element()
}

/// Explains a host failure in Japanese, leaving unknown messages as sent.
fn explain(message: &str) -> &str {
    match message {
        "download cancelled" | "local server start cancelled" => "キャンセルしました。",
        "downloaded file does not match its published checksum" => {
            "ダウンロードしたファイルが公開されているチェックサムと一致しません。もう一度お試しください。"
        }
        "not enough free disk space for the local models" => "ディスクの空き容量が足りません。",
        "this machine has too little memory for the chosen roles" => {
            "この環境のメモリでは選んだ用途を動かせません。"
        }
        "download source unreachable" | "download interrupted" => {
            "ダウンロード先に接続できません。ネットワークを確認して、もう一度お試しください。"
        }
        "local server failed to start; the model may not fit in memory" => {
            "ローカルサーバーを起動できませんでした。メモリが足りない可能性があります。"
        }
        message if message.starts_with("no prebuilt server") => {
            "この環境向けのビルド済みサーバーがありません。ENE_HOST_LLAMA_SERVER または ENE_HOST_WHISPER_SERVER でサーバーを指定してください。"
        }
        _ => message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_failures_read_in_japanese() {
        assert_eq!(explain("download cancelled"), "キャンセルしました。");
        assert_eq!(explain("something new"), "something new");
    }
}
