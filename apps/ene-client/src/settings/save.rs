//! Translating the open editor back into host mutations.
//!
//! Saving closes the form once it produces an action.

use super::provider_form::{
    ADAPTER, ARGS, AUTH_HEADER, COMMAND, CREDENTIAL_ENV, CWD, ENDPOINT, ENTRYPOINT, ENV, HEADERS,
    NAME, OPTIONS_JSON, PLUGIN_ID, SCHEMA_LOCATION, SCHEMA_PROJECT, SECRET_ENV, TOOLS,
};
use super::*;

/// Reads the open form's inputs by index.
struct Drafts<'a> {
    settings: &'a Settings,
    cx: &'a App,
}

impl Drafts<'_> {
    fn text(&self, index: usize) -> String {
        self.settings
            .fields
            .get(index)
            .map_or_else(String::new, |(_, field)| field.text(self.cx))
    }

    fn unmask(&self, index: usize) -> String {
        self.settings
            .fields
            .get(index)
            .and_then(|(_, field)| field.secret(self.cx))
            .filter(|secret| !secret.is_empty())
            .map_or_else(String::new, super::fields::Secret::into_inner)
    }

    fn lines(&self, index: usize) -> Vec<String> {
        split_list(&self.text(index), '\n')
    }
}

fn split_list(raw: &str, separator: char) -> Vec<String> {
    raw.split(separator)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Turns `KEY=VALUE` or `Name: Value` lines into the pairs a map field holds.
pub(super) fn parse_kv_lines(
    raw: &str,
    separator: char,
) -> Result<buffa::Map<String, String>, &'static str> {
    let error = if separator == '=' {
        "環境変数は KEY=VALUE の形式で入力してください。"
    } else {
        "ヘッダーは Name: Value の形式で入力してください。"
    };
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (key, value) = line
                .split_once(separator)
                .filter(|(key, _)| !key.trim().is_empty())
                .ok_or(error)?;
            Ok((key.trim().to_owned(), value.trim().to_owned()))
        })
        .collect()
}

/// Clamps a tuning value into the range the engines accept.
fn tuning(raw: &str, fallback: f32, low: f32, high: f32) -> f32 {
    raw.parse::<f32>()
        .ok()
        .filter(|value| value.is_finite())
        .unwrap_or(fallback)
        .clamp(low, high)
}

/// Builds the mutations the open form represents, closing it on success.
pub(super) fn save_form(
    settings: &mut Settings,
    form: Form,
    cx: &Context<Window>,
) -> Option<Action> {
    let drafts = Drafts { settings, cx };
    let action = match form {
        Form::Credential => credential_action(&drafts).ok_or("API キーを入力してください。"),
        Form::Character => {
            character_action(&drafts).ok_or("キャラクターの名前を入力してください。")
        }
        Form::Provider => provider_action(&drafts),
        Form::Companion | Form::Role => companion_action(&drafts, form),
        Form::Policy => Ok(policy_action(&drafts)),
        Form::Rule => rule_action(&drafts).ok_or("ルールを適用する操作を入力してください。"),
        Form::Plugin if drafts.text(0).is_empty() => {
            Err("プラグインのフォルダーを選んでください。")
        }
        Form::Plugin => {
            let target = settings.editor.as_ref().map_or("", |(_, row)| row.as_str());
            let installed = settings.data.plugins.iter().find(|p| p.id == target);
            if !target.is_empty() && installed.is_none() {
                Err("更新対象のプラグインが見つかりません。")
            } else {
                let mut plugin = installed.cloned().unwrap_or_default();
                plugin.path = drafts.text(0);
                Ok(Action::PutPlugin(w::PluginChange {
                    mutation: mutation(plugin.revision),
                    plugin: Some(plugin).into(),
                    ..Default::default()
                }))
            }
        }
        Form::ClientPlugin => {
            client_plugin_action(&drafts).ok_or("プラグインのフォルダーを選んでください。")
        }
        Form::Package => package_action(&drafts).ok_or("パッケージのファイルを指定してください。"),
    }
    .map_err(|error| settings.form_error = Some(error))
    .ok();
    if action.is_some() && form != Form::Provider {
        settings.close_form();
    }
    action
}

fn client_plugin_action(drafts: &Drafts<'_>) -> Option<Action> {
    let path = PathBuf::from(drafts.text(0));
    if path.as_os_str().is_empty() {
        return None;
    }
    Some(Action::ClientPlugin(crate::plugins::Change::Install(path)))
}

fn provider_action(drafts: &Drafts<'_>) -> Result<Action, &'static str> {
    let settings = drafts.settings;
    let mut connection = settings.connection.clone();
    connection.kind = settings.provider.into();
    connection.name = drafts.text(NAME);
    connection.endpoint = drafts.text(ENDPOINT);
    if connection.name.is_empty() {
        return Err("接続先の名前を入力してください。");
    }
    if !matches!(
        settings.provider,
        w::ProviderKind::McpStdio | w::ProviderKind::Plugin
    ) && connection.endpoint.is_empty()
    {
        return Err("接続先の URL を入力してください。");
    }
    connection.command = drafts.text(COMMAND);
    connection.args = drafts.lines(ARGS);
    connection.plugin_id = drafts.text(PLUGIN_ID);
    connection.entrypoint = drafts.text(ENTRYPOINT);
    if settings.provider == w::ProviderKind::Plugin && connection.plugin_id.is_empty() {
        // A name and URL with no service picked describe an OpenAI-compatible
        // server, as the service picker's hint invites.
        if connection.endpoint.is_empty() {
            return Err("サービスを選ぶか、接続先の URL を入力してください。");
        }
        connection.plugin_id = "openai-compatible".into();
        connection.entrypoint = "models".into();
    }
    connection.credential_env = Some(drafts.text(CREDENTIAL_ENV)).filter(|name| !name.is_empty());
    connection.adapter = drafts.text(ADAPTER);
    connection.options_json = options_json(drafts);
    connection.cwd = drafts.text(CWD);
    connection.env = parse_kv_lines(&drafts.text(ENV), '=')?;
    connection.secret_env_var = drafts.text(SECRET_ENV);
    connection.auth_header = drafts.text(AUTH_HEADER);
    connection.headers = parse_kv_lines(&drafts.text(HEADERS), ':')?;
    connection.mcp_tools = is_mcp(Some(settings.provider))
        .then(|| w::McpToolScope {
            all: settings.all_mcp_tools,
            names: if settings.all_mcp_tools {
                Vec::new()
            } else {
                split_list(&drafts.text(TOOLS), ',')
            },
            ..Default::default()
        })
        .into();
    Ok(Action::PutConnection(w::ConnectionChange {
        mutation: mutation(connection.revision),
        connection: Some(connection).into(),
        ..Default::default()
    }))
}

/// The options block, either composed from the explicit inputs or raw.
fn options_json(drafts: &Drafts<'_>) -> String {
    let settings = drafts.settings;
    let adapter = drafts.text(ADAPTER);
    if schema_options::is_agent_platform(&adapter) && !settings.schema_raw {
        return schema_options::compose(
            &drafts.text(SCHEMA_PROJECT),
            &drafts.text(SCHEMA_LOCATION),
        );
    }
    drafts.text(OPTIONS_JSON)
}

fn credential_action(drafts: &Drafts<'_>) -> Option<Action> {
    let settings = drafts.settings;
    let secret = drafts.unmask(0);
    if secret.is_empty() {
        return None;
    }
    if settings.credential_bulk && credentials::is_sakura(&settings.connection) {
        let sakura = credentials::sakura_connections(&settings.data.connections);
        if sakura.len() > 1 {
            return Some(Action::CredentialBulk(sakura, secret));
        }
    }
    Some(Action::Credential(w::CredentialChange {
        mutation: mutation(settings.connection.revision),
        connection_id: settings.connection.id.clone(),
        secret: Some(secret),
        ..Default::default()
    }))
}

pub(super) fn profile(settings: &Settings, cx: &App) -> w::Profile {
    let drafts = Drafts { settings, cx };
    w::Profile {
        name: drafts.text(0),
        persona: drafts.text(1),
        speech: drafts.text(2),
        facets: drafts.lines(3),
        examples: drafts.lines(4),
        background: drafts.lines(5),
        expressions: drafts.lines(6),
        ..Default::default()
    }
}

fn character_action(drafts: &Drafts<'_>) -> Option<Action> {
    let profile = profile(drafts.settings, drafts.cx);
    if profile.name.trim().is_empty() {
        return None;
    }
    let mut character = drafts.settings.character.clone();
    character.profile = Some(profile).into();
    character.avatar = drafts.text(7);
    character.voice = drafts.text(8);
    character.voice_tuning = Some(w::VoiceTuning {
        speed: tuning(&drafts.text(9), 1.0, 0.5, 2.0),
        pitch: tuning(&drafts.text(10), 0.0, -0.15, 0.15),
        style: drafts.text(11),
        ..Default::default()
    })
    .into();
    Some(Action::PutCharacter(w::CharacterChange {
        mutation: mutation(character.revision),
        character: Some(character).into(),
        ..Default::default()
    }))
}

fn companion_action(drafts: &Drafts<'_>, form: Form) -> Result<Action, &'static str> {
    let settings = drafts.settings;
    let mut companion = settings.companion.clone();
    if form == Form::Companion {
        let name = drafts.text(0);
        if settings.creating(Form::Companion) {
            if companion.character_id.is_empty() {
                return Err("キャラクターを選んでください。");
            }
            if name.trim().is_empty() {
                return Err("コンパニオンの名前を入力してください。");
            }
        }
        if !name.is_empty() {
            companion.name = name;
        }
        let text = |index| {
            let value = drafts.text(index);
            (!value.is_empty()).then_some(value)
        };
        let number = |index, range: std::ops::RangeInclusive<f32>| {
            text(index)
                .map(|text| {
                    text.parse::<f32>()
                        .ok()
                        .filter(|number| range.contains(number))
                        .ok_or(match index {
                            3 | 4 => "「アバターと配置」の初期位置を数値で入力してください。",
                            5 => "「アバターと配置」の表示サイズを 50〜200 の数値で入力してください。",
                            7 => "「声と読み上げ」の話速を 0.5〜2.0 の数値で入力してください。",
                            _ => "「声と読み上げ」の音高を -0.15〜0.15 の数値で入力してください。",
                        })
                })
                .transpose()
        };
        let coordinates = f32::MIN..=f32::MAX;
        let position = match (number(3, coordinates.clone())?, number(4, coordinates)?) {
            (None, None) => None,
            (Some(x), Some(y)) => Some(w::AvatarPosition {
                x,
                y,
                ..Default::default()
            }),
            _ => return Err("「アバターと配置」の初期位置は、X と Y の両方を入力してください。"),
        };
        let avatar = w::AvatarOverride {
            model: text(1),
            monitor: text(2),
            position: position.into(),
            size_percent: number(5, 50.0..=200.0)?,
            ..Default::default()
        };
        let voice = w::VoiceOverride {
            speaker: text(6),
            speed: number(7, 0.5..=2.0)?,
            pitch: number(8, -0.15..=0.15)?,
            style: text(9),
            ..Default::default()
        };
        companion.avatar_override = Some(avatar).into();
        companion.voice_override = Some(voice).into();
    } else {
        let model = drafts.text(0);
        if settings.connection.id.is_empty() || model.is_empty() {
            return Err("接続先とモデル ID を指定してください。");
        }
        let previous = companion
            .models
            .iter()
            .find(|m| {
                m.role == settings.role
                    && m.connection_id == settings.connection.id
                    && m.model == model
            })
            .cloned()
            .unwrap_or_default();
        companion.models.retain(|model| model.role != settings.role);
        companion.models.push(w::ModelSelection {
            role: settings.role.into(),
            connection_id: settings.connection.id.clone(),
            model,
            dimensions: dimensions(drafts, settings.role),
            ..previous
        });
    }
    Ok(Action::PutCompanion(w::CompanionChange {
        mutation: mutation(companion.revision),
        companion: Some(companion).into(),
        ..Default::default()
    }))
}

/// The vector width an embedding assignment pins, `0` for every other role.
fn dimensions(drafts: &Drafts<'_>, role: Role) -> u32 {
    if role != Role::Embedding {
        return 0;
    }
    let fixed = super::role_editor::model_dimensions(
        &drafts.settings.presets,
        &drafts.settings.connection,
        &drafts.text(0),
    );
    if fixed != 0 {
        fixed
    } else {
        drafts.text(1).parse::<u32>().unwrap_or_default()
    }
}

fn policy_action(drafts: &Drafts<'_>) -> Action {
    let settings = drafts.settings;
    let mut policy = (*settings.data.policy).clone();
    policy.text = drafts.text(0);
    policy.always_confirm = split_list(&drafts.text(1), ',');
    Action::Policy(w::PolicyChange {
        mutation: mutation(policy.revision),
        policy: Some(policy).into(),
        ..Default::default()
    })
}

fn rule_action(drafts: &Drafts<'_>) -> Option<Action> {
    let operation = drafts.text(0);
    if operation.is_empty() {
        return None;
    }
    let mode = if drafts.settings.rule_allow {
        w::RuleEffect::Allow
    } else {
        w::RuleEffect::Deny
    };
    Some(Action::PutRule(w::RuleChange {
        mutation: mutation(0),
        rule: Some(w::Rule {
            operation,
            receiver: drafts.text(1),
            effect_mode: mode.into(),
            ..Default::default()
        })
        .into(),
        ..Default::default()
    }))
}

fn package_action(drafts: &Drafts<'_>) -> Option<Action> {
    let settings = drafts.settings;
    let path = drafts.text(0);
    if path.is_empty() {
        return None;
    }
    if settings.character.id.is_empty() {
        return Some(Action::Import(PathBuf::from(path)));
    }
    Some(Action::Export(
        w::ExportRequest {
            id: settings.character.id.clone(),
            profile: settings.export_profile,
            avatar: settings.export_avatar,
            voice: settings.export_voice,
            ..Default::default()
        },
        PathBuf::from(path),
    ))
}

/// The mutation that flips one companion between resident and released.
pub(super) fn resident_action(companion: &w::Companion, resident: bool) -> Action {
    let mut next = companion.clone();
    next.resident = resident;
    Action::PutCompanion(w::CompanionChange {
        mutation: mutation(companion.revision),
        companion: Some(next).into(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::parse_kv_lines;
    #[test]
    fn maps_keep_empty_values_and_reject_incomplete_lines() {
        let vars = parse_kv_lines(" A = x=y \n\n B= ", '=').unwrap();
        assert_eq!(vars["A"], "x=y");
        assert_eq!(vars["B"], "");
        assert!(parse_kv_lines("Valid: yes\nmissing separator", ':').is_err());
        assert!(parse_kv_lines(" = secret", '=').is_err());
    }
}
