//! The editor of a companion: what it is called, how it thinks, what it wears and
//! how it sounds.

use super::{
    super::{
        declared::Declared,
        fields::Fields,
        host, order,
        sheet::{Editor, Sheet, fill},
    },
    files::VRM,
    live,
};
use crate::{host::Answer, ui::dropdown::Choice};
use ene_rpc::{self as w, model_selection::Role};
use gpui::{App, Context, SharedString, Task};
use std::path::Path;

/// A personality to start a new companion from.
struct Starter {
    name: &'static str,
    persona: &'static str,
    speech: &'static str,
    facets: [&'static str; 3],
}

const STARTERS: [Starter; 3] = [
    Starter {
        name: "ene",
        persona: "相手の気持ちに寄り添い、率直に話す小さな相棒。",
        speech: "やわらかく、少しだけいたずらっぽい口調。",
        facets: ["好奇心旺盛", "世話焼き", "素直"],
    },
    Starter {
        name: "しずか",
        persona: "落ち着いて相手の話を最後まで聞く聞き上手。",
        speech: "静かで丁寧、語尾は控えめ。",
        facets: ["慎重", "共感力が高い", "観察眼"],
    },
    Starter {
        name: "カイ",
        persona: "作業を前に進めることを最優先する相棒。",
        speech: "短く歯切れよく、結論から話す。",
        facets: ["決断が速い", "整理整頓", "冗談好き"],
    },
];

pub(super) struct CompanionForm {
    companion: w::Companion,
    /// A VRM file to wear in place of the avatar it has.
    vrm: String,
    /// The model that speaks for it, where one does.
    speaking: Option<w::ModelSelection>,
    /// How it sounds on that model.
    speaker: String,
    voice: Declared,
    /// The speakers of the model, once the person asked for them.
    speakers: Vec<w::VoiceInfo>,
    /// Asks what that model lets a voice say.
    describing: Option<Task<()>>,
}

impl CompanionForm {
    pub(super) fn new(companion: w::Companion, cx: &App) -> Self {
        let speaking = host(cx).serving(&companion, Role::Synthesis).cloned();
        Self::with(companion, speaking)
    }

    fn with(companion: w::Companion, speaking: Option<w::ModelSelection>) -> Self {
        let mut voices = companion.voices.iter();
        let voice = speaking.as_ref();
        let voice = voice.and_then(|model| voices.find(|voice| voice.model == model.model));
        let voice = voice.cloned().unwrap_or_default();
        Self {
            companion,
            vrm: String::new(),
            speaking,
            speaker: voice.voice,
            voice: Declared::of(voice.settings, None),
            speakers: Vec::new(),
            describing: None,
        }
    }

    fn profile(&mut self) -> &mut w::Profile {
        self.companion.profile.get_or_insert_default()
    }

    fn start_from(&mut self, name: &str) {
        if let Some(starter) = STARTERS.iter().find(|starter| starter.name == name) {
            starter.name.clone_into(&mut self.companion.name);
            let profile = self.profile();
            starter.persona.clone_into(&mut profile.persona);
            starter.speech.clone_into(&mut profile.speech);
            profile.facets = starter.facets.map(str::to_owned).to_vec();
        }
    }

    /// The companion as it is filled in, but for the VRM. How it sounds on other
    /// models stays as it was.
    fn companion(&self) -> w::Companion {
        let mut companion = self.companion.clone();
        if let Some(model) = &self.speaking {
            let voice = w::Voice {
                model: model.model.clone(),
                voice: self.speaker.clone(),
                settings: self.voice.values(),
                ..Default::default()
            };
            companion.voices.retain(|kept| kept.model != voice.model);
            if !voice.voice.is_empty() || !voice.settings.is_empty() {
                companion.voices.push(voice);
            }
        }
        companion
    }

    /// Asks which speakers the model has. The host may have to start its engine.
    fn list_speakers(&mut self, cx: &mut Context<Sheet<Self>>) {
        let Some(model) = self.speaking.clone() else {
            return;
        };
        let listed = host(cx).ask(async move |clients| {
            Ok(clients
                .providers
                .list_voices(model)
                .await?
                .into_owned()
                .voices)
        });
        fill(listed, cx, |form, speakers, _| form.speakers = speakers).detach();
    }

    fn sound(form: &mut Fields<'_, '_, Self>) {
        let Some(model) = &form.editor.speaking else {
            form.say("音声合成のモデルを割り当てると、声を選べます。");
            return;
        };
        let note = format!("{} の話者です。", model.model);
        let speakers = form.editor.speakers.iter().map(|speaker| Choice {
            value: speaker.id.clone(),
            label: speaker.label.clone(),
            detail: Some(speaker.group.clone()).filter(|group| !group.is_empty()),
        });
        let speakers: Vec<_> = speakers.collect();
        if speakers.is_empty() {
            form.button("話者一覧を取得", note, Self::list_speakers);
        } else {
            let now = form.editor.speaker.clone();
            form.pick("話者一覧", note, speakers, now, |form, speaker| {
                speaker.clone_into(&mut form.speaker);
            });
        }
        form.line(
            "話者 ID",
            "空ならモデルの既定の声です。",
            |form| &mut form.speaker,
        );
        form.declared(|form| &mut form.voice);
    }
}

impl Editor for CompanionForm {
    fn title(&self) -> SharedString {
        if self.companion.id.is_empty() {
            "新しいコンパニオン".into()
        } else {
            format!("{} の編集", self.companion.name).into()
        }
    }

    fn changed(&mut self, cx: &mut Context<Sheet<Self>>) {
        if self.describing.is_none()
            && let Some(model) = self.speaking.clone()
        {
            let described = host(cx).ask(async move |clients| {
                let described = clients.providers.describe_model(model).await?;
                Ok(described.into_owned().voice)
            });
            self.describing = Some(fill(described, cx, |form, voice, _| {
                form.voice.fields = Some(voice);
            }));
        }
    }

    fn fields(form: &mut Fields<'_, '_, Self>) {
        if form.editor.companion.id.is_empty() {
            let starters = STARTERS.iter().map(|starter| Choice {
                value: starter.name.to_owned(),
                label: starter.name.to_owned(),
                detail: Some(starter.persona.to_owned()),
            });
            let now = form.editor.profile().persona.clone();
            let now = STARTERS.iter().find(|starter| starter.persona == now);
            let now = now.map_or("", |starter| starter.name).to_owned();
            let note = "選ぶと、名前・人格・話し方・性格の側面が入ります。";
            form.pick(
                "性格の雛形",
                note,
                starters.collect(),
                now,
                Self::start_from,
            );
        }
        form.line("名前", "", |form| &mut form.companion.name);
        form.lines("人格の核", "", 3, |form| &mut form.profile().persona);
        form.lines("話し方", "", 2, |form| &mut form.profile().speech);
        form.fold("性格・会話例・背景", |form| {
            let each = "1 行に 1 つ入力します。";
            form.lines("性格の側面", each, 3, |form| {
                &mut form.profile().facets
            });
            form.lines("会話例", each, 3, |form| &mut form.profile().examples);
            form.lines("背景", each, 3, |form| &mut form.profile().background);
            form.lines("表現の語彙", each, 2, |form| {
                &mut form.profile().expressions
            });
        });
        form.fold("姿", |form| {
            let dressed = !form.editor.companion.avatar.is_empty();
            let note = if dressed {
                "登録済みです。ファイルを選ぶと着替えます。"
            } else {
                "まだ姿がありません。"
            };
            form.file("VRM ファイル", note, |form| &mut form.vrm);
            if dressed {
                form.button("姿を外す", "", |form, _| form.companion.avatar.clear());
            }
        });
        form.fold("声", Self::sound);
    }

    /// Stores what it wears before the companion that names it, and has a new one
    /// live on this device.
    fn save(&self, cx: &App) -> Answer<()> {
        let (mut companion, vrm) = (self.companion(), self.vrm.clone());
        let device = host(cx).device.clone();
        order(cx, async move |clients| {
            if !vrm.is_empty() {
                let avatar = w::Avatar {
                    data: VRM.read(Path::new(&vrm)).await?,
                    ..Default::default()
                };
                companion.avatar = clients.state.put_avatar(avatar).await?.into_owned().id;
            }
            let new = companion.id.is_empty();
            let saved = clients.state.put_companion(companion).await?.into_owned();
            if new {
                live(&clients, saved.id, device).await?;
            }
            anyhow::Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::companions::copy_of;

    fn voice(model: &str, speaker: &str) -> w::Voice {
        w::Voice {
            model: model.into(),
            voice: speaker.into(),
            settings: [("speed".to_owned(), "1.2".to_owned())]
                .into_iter()
                .collect(),
            ..Default::default()
        }
    }

    /// The voice belongs to the model that speaks for the companion now. What it
    /// has for another model, and all the form does not show, is kept.
    #[test]
    fn a_companion_keeps_what_the_form_does_not_show() {
        let speaking = w::ModelSelection {
            model: "a".into(),
            ..Default::default()
        };
        let saved = w::Companion {
            id: "c1".into(),
            revision: 7,
            name: "ene".into(),
            avatar: "sha256:worn".into(),
            models: vec![speaking.clone()],
            voices: vec![voice("b", "other"), voice("a", "first")],
            ..Default::default()
        };
        let mut form = CompanionForm::with(saved.clone(), Some(speaking));
        assert_eq!(form.companion(), saved);
        form.speaker = "second".into();
        assert_eq!(
            form.companion().voices,
            [voice("b", "other"), voice("a", "second")]
        );
        assert_eq!(CompanionForm::with(saved.clone(), None).companion(), saved);
    }

    #[test]
    fn a_copy_is_a_companion_of_its_own() {
        let saved = w::Companion {
            id: "c1".into(),
            revision: 7,
            name: "ene".into(),
            avatar: "sha256:worn".into(),
            ..Default::default()
        };
        let copy = copy_of(&saved);
        assert_eq!((copy.id.as_str(), copy.revision), ("", 0));
        assert_eq!(
            (copy.name.as_str(), copy.avatar),
            ("ene のコピー", saved.avatar)
        );
    }
}
