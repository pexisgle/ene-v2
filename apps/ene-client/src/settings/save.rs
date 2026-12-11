//! Translating the open editor back into host mutations.
//!
//! Saving closes the form once it produces an action.

use super::provider_form::{
    ADAPTER, API_KEY, ARGS, AUTH_HEADER, COMMAND, CREDENTIAL_ENV, CWD, ENDPOINT, ENV, HEADERS,
    NAME, OPTIONS_JSON, PLUGIN_ID, PROVIDER, SECRET_ENV, TOOLS,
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

pub(super) fn split_list(raw: &str, separator: char) -> Vec<String> {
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
        Form::Provider => provider_action(&drafts),
        Form::Companion | Form::Role => companion_action(&drafts, form),
        Form::Policy => Ok(policy_action(&drafts)),
        Form::Rule => Ok(rule_action(&drafts)),
        Form::Plugin if drafts.text(0).is_empty() => {
            Err("プラグインのフォルダーを選んでください。")
        }
        Form::Plugin => {
            let target = settings.target();
            let installed = settings.data.plugins.iter().find(|p| p.id == target);
            if !target.is_empty() && installed.is_none() {
                Err("更新対象のプラグインが見つかりません。")
            } else {
                let mut plugin = installed.cloned().unwrap_or_default();
                plugin.path = drafts.text(0);
                Ok(Action::PutPlugin(plugin))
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
    connection.name = drafts.text(NAME);
    connection.endpoint = drafts.text(ENDPOINT);
    connection.command = drafts.text(COMMAND);
    connection.args = drafts.lines(ARGS);
    connection.plugin_id = drafts.text(PLUGIN_ID);
    connection.provider = drafts.text(PROVIDER);
    connection.credential_env = Some(drafts.text(CREDENTIAL_ENV)).filter(|name| !name.is_empty());
    connection.adapter = drafts.text(ADAPTER);
    if connection.kind == w::ProviderKind::Model && connection.adapter.is_empty() {
        // A name and URL with no service picked describe an OpenAI-compatible
        // server, as the service picker's hint invites.
        if connection.endpoint.is_empty() {
            return Err("サービスを選ぶか、接続先の URL を入力してください。");
        }
        super::provider_form::COMPATIBLE.clone_into(&mut connection.adapter);
    }
    connection.options_json = drafts.text(OPTIONS_JSON);
    connection.cwd = drafts.text(CWD);
    connection.env = parse_kv_lines(&drafts.text(ENV), '=')?;
    connection.secret_env_var = drafts.text(SECRET_ENV);
    connection.auth_header = drafts.text(AUTH_HEADER);
    connection.headers = parse_kv_lines(&drafts.text(HEADERS), ':')?;
    let all = settings.connection.mcp_tools.all;
    connection.mcp_tools = is_mcp(connection.kind.as_known())
        .then(|| w::McpToolScope {
            all,
            names: if all {
                Vec::new()
            } else {
                split_list(&drafts.text(TOOLS), ',')
            },
            ..Default::default()
        })
        .into();
    let secret = Some(drafts.unmask(API_KEY)).filter(|key| !key.is_empty());
    Ok(Action::PutConnection(connection, secret))
}

fn credential_action(drafts: &Drafts<'_>) -> Option<Action> {
    let settings = drafts.settings;
    let secret = drafts.unmask(0);
    if secret.is_empty() {
        return None;
    }
    Some(Action::Credential(w::CredentialChange {
        connection_id: settings.connection.id.clone(),
        secret: Some(secret),
        ..Default::default()
    }))
}

fn companion_action(drafts: &Drafts<'_>, form: Form) -> Result<Action, &'static str> {
    let settings = drafts.settings;
    let mut companion = settings.companion.clone();
    if form == Form::Companion {
        companion.name = drafts.text(0);
        companion.profile = Some(w::Profile {
            persona: drafts.text(1),
            speech: drafts.text(2),
            facets: drafts.lines(3),
            examples: drafts.lines(4),
            background: drafts.lines(5),
            expressions: drafts.lines(6),
            ..Default::default()
        })
        .into();
        companion.avatar = drafts.text(7);
        companion.voice = drafts.text(8);
        companion.voice_tuning = Some(w::VoiceTuning {
            speed: tuning(&drafts.text(9), 1.0, 0.5, 2.0),
            pitch: tuning(&drafts.text(10), 0.0, -0.15, 0.15),
            style: drafts.text(11),
            ..Default::default()
        })
        .into();
    } else {
        let model = drafts.text(0);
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
        companion.models.push(super::role_editor::selection(
            settings.role,
            settings.connection.id.clone(),
            model,
            dimensions(drafts, settings.role),
            settings.reasoning_effort,
            previous,
        ));
    }
    Ok(Action::PutCompanion(companion))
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
    Action::Policy(policy)
}

fn rule_action(drafts: &Drafts<'_>) -> Action {
    Action::PutRule(w::Rule {
        operation: drafts.text(0),
        pattern: drafts.text(1),
        effect: drafts.settings.rule_effect.into(),
        ..Default::default()
    })
}

fn package_action(drafts: &Drafts<'_>) -> Option<Action> {
    let settings = drafts.settings;
    let path = drafts.text(0);
    if path.is_empty() {
        return None;
    }
    if settings.target().is_empty() {
        return Some(Action::Import(PathBuf::from(path)));
    }
    Some(Action::Export(
        w::ExportRequest {
            companion_id: settings.target().to_owned(),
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
    Action::PutCompanion(next)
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
