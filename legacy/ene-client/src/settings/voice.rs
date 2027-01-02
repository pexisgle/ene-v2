//! `音声`: the microphone, how speech is told apart, and a test of the voice.

use super::{controls::choice, host, prefer, tell};
use crate::{
    desktop::Desk,
    sound::{Hold, Judge, Mode, Pause, Recognition, Sensitivity, VoiceStatus},
    ui::{TagVariant, pill},
};
use ene_rpc as w;
use gpui::{
    App, Axis, IntoElement, ParentElement as _, SharedString, Styled as _, Window,
    base::StyledExt as _,
    component::{
        Disableable as _,
        button::Button,
        input::{Input, InputState},
        progress::Progress,
        setting::{SettingField, SettingGroup, SettingItem},
    },
    div, px,
};

const SENSITIVITIES: &[(&str, Sensitivity)] = &[
    ("低（ノイズ耐性）", Sensitivity::Low),
    ("標準", Sensitivity::Normal),
    ("高（小さい声）", Sensitivity::High),
];
const PAUSES: &[(&str, Pause)] = &[
    ("短め", Pause::Short),
    ("標準", Pause::Normal),
    ("長め", Pause::Long),
];
const MODES: &[(&str, Mode)] = &[
    ("自動検出", Mode::Automatic),
    ("押して話す", Mode::PushToTalk),
    ("ミュート", Mode::Muted),
];
const PHRASE: &str = "こんにちは。音声をテストしています。";

pub(super) fn groups(_: &App) -> Vec<SettingGroup> {
    vec![
        SettingGroup::new()
            .title("マイク")
            .item(microphone())
            .item(SettingItem::new("入力レベル", SettingField::render(level)))
            .item(choice(
                "話しかけ方",
                MODES,
                |cx| Desk::of(cx).ears.mode(),
                |mode, cx| Desk::of(cx).ears.set_mode(mode),
            ))
            .item(test()),
        SettingGroup::new()
            .title("聞き取り")
            .item(choice(
                "検出感度",
                SENSITIVITIES,
                |cx| Desk::of(cx).preferences.get().detection.sensitivity,
                |sensitivity, cx| prefer(cx, |next| next.detection.sensitivity = sensitivity),
            ))
            .item(choice(
                "話し終わりを待つ長さ",
                PAUSES,
                |cx| Desk::of(cx).preferences.get().detection.pause,
                |pause, cx| prefer(cx, |next| next.detection.pause = pause),
            ))
            .item(SettingItem::new(
                "話し終わりの判定",
                SettingField::render(|_, _, cx| judge(cx)),
            )),
        SettingGroup::new().title("読み上げ").item(phrase()),
    ]
}

fn microphone() -> SettingItem {
    let field = SettingField::render(|_, _, cx| {
        let voice = Desk::of(cx).ears.now();
        let (tone, label): (_, SharedString) = match &voice.hearing.failure {
            Some(reason) => (TagVariant::Danger, reason.clone().into()),
            None if voice.hearing.listens() => (TagVariant::Success, "使用中".into()),
            None => (TagVariant::Secondary, "未使用".into()),
        };
        pill(tone, label)
    });
    SettingItem::new("マイク", field)
}

fn level(
    _: &gpui::component::setting::RenderOptions,
    _: &mut Window,
    cx: &mut App,
) -> impl IntoElement + use<> {
    let heard = Desk::of(cx).ears.now().hearing.level;
    div()
        .w(px(180.))
        .child(Progress::new("microphone-level").value(heard as f32))
}

/// Records while it is pressed in, and plays what it heard.
fn test() -> SettingItem {
    let field = SettingField::render(|_, _, cx| {
        let ears = &Desk::of(cx).ears;
        let recording = ears.holds(Hold::Test);
        let doing = doing(&ears.now());
        div()
            .h_flex()
            .gap_2()
            .children(doing.map(|(tone, label)| pill(tone, label)))
            .child(
                Button::new("microphone-test")
                    .label(if recording {
                        "録音を止めて再生"
                    } else {
                        "録音する"
                    })
                    .on_click(move |_, _, cx| {
                        let ears = &Desk::of(cx).ears;
                        if recording {
                            ears.release(Hold::Test);
                        } else {
                            ears.press(Hold::Test);
                        }
                    }),
            )
    });
    SettingItem::new("マイクのテスト", field)
}

/// What the detector and the recognizer are doing, if anything.
fn doing(voice: &VoiceStatus) -> Option<(TagVariant, &'static str)> {
    Some(match voice.recognition {
        Recognition::Failed(reason) => (TagVariant::Danger, reason),
        _ if voice.hearing.speech => (TagVariant::Success, "発話検出中"),
        Recognition::Recording => (TagVariant::Info, "録音中"),
        Recognition::Sending => (TagVariant::Info, "送信中"),
        Recognition::Recognizing => (TagVariant::Info, "認識中"),
        Recognition::Idle if voice.hearing.listens() => (TagVariant::Info, "待機中"),
        Recognition::Idle => return None,
    })
}

/// What tells that a pause ends what is said: the model that the desktop
/// downloads, or the length of the pause.
fn judge(cx: &App) -> impl IntoElement + use<> {
    let (tone, label) = match Desk::of(cx).ears.now().hearing.judge {
        Judge::Preparing => (TagVariant::Info, "無音の長さ（モデルを準備中）"),
        Judge::Silence => (TagVariant::Warning, "無音の長さ（モデル未取得）"),
        Judge::Model => (TagVariant::Success, "Smart Turn"),
    };
    pill(tone, label)
}

/// A sentence for the first companion on this device to say.
fn phrase() -> SettingItem {
    let field = SettingField::render(|_, window, cx| {
        let phrase = window.use_keyed_state("voice-phrase", cx, |window, cx| {
            InputState::new(window, cx).default_value(PHRASE)
        });
        let text = phrase.read(cx).value();
        let speaker = host(cx).here().next().map(|companion| companion.id.clone());
        let missing = text.trim().is_empty() || speaker.is_none();
        div()
            .h_flex()
            .gap_2()
            .child(Input::new(&phrase).aria_label("読み上げる文").w(px(260.)))
            .child(
                Button::new("voice-test")
                    .label("読み上げる")
                    .disabled(missing)
                    .on_click(move |_, _, cx| {
                        let request = w::SpeakRequest {
                            companion_id: speaker.clone().unwrap_or_default(),
                            text: text.to_string(),
                            ..Default::default()
                        };
                        tell(cx, async move |clients| clients.voice.speak(request).await);
                    }),
            )
    });
    SettingItem::new("読み上げのテスト", field)
        .description("この端末にいるコンパニオンの声で読み上げます。")
        .layout(Axis::Vertical)
}
