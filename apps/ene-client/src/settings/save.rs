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

/// The changed plain text to send, or None when it still matches the declaration.
fn changed_text(typed: &str, setting: &w::PluginSetting) -> Option<String> {
    let typed = typed.trim();
    (typed != setting.value.trim()).then(|| typed.to_owned())
}

/// The changed sensitive value to send: typed, cleared, or None when kept.
fn changed_secret(typed: &str, cleared: bool) -> Option<String> {
    let typed = typed.trim();
    if !typed.is_empty() {
        Some(typed.to_owned())
    } else if cleared {
        Some(String::new())
    } else {
        None
    }
}

/// The settings the open plugin form changed, as the key/value pairs the host
/// accepts: only what changed, an empty plain value removing the saved one,
/// and a sensitive value only when typed or explicitly cleared.
fn plugin_changes(settings: &Settings, cx: &App) -> Vec<(String, String)> {
    let Some(plugin) = settings
        .data
        .plugins
        .iter()
        .find(|plugin| plugin.id == settings.target())
    else {
        return Vec::new();
    };
    plugin
        .settings
        .iter()
        .enumerate()
        .filter_map(|(index, setting)| {
            let field = &settings.fields.get(index)?.1;
            // A choice is held as its field's text like any plain value; only
            // a sensitive input without choices keeps its own rule.
            let value = if setting.sensitive && setting.choices.is_empty() {
                let typed = field
                    .secret(cx)
                    .map_or_else(String::new, super::fields::Secret::into_inner);
                changed_secret(&typed, settings.plugin_cleared.contains(&setting.key))
            } else {
                changed_text(&field.text(cx), setting)
            }?;
            Some((setting.key.clone(), value))
        })
        .collect()
}

/// Whether the open plugin settings form holds anything to save.
pub(super) fn plugin_form_changed(settings: &Settings, cx: &App) -> bool {
    !plugin_changes(settings, cx).is_empty()
}

/// The mutation the open plugin settings form represents, or None when
/// nothing changed.
fn plugin_settings_action(settings: &Settings, cx: &App) -> Option<Action> {
    let changed = plugin_changes(settings, cx);
    let id = settings.target().to_owned();
    (!changed.is_empty()).then(|| {
        Action::PutPlugin(w::PluginChange {
            id,
            settings: changed.into_iter().collect(),
            ..Default::default()
        })
    })
}

/// Builds the mutations the open form represents, closing it on success.
pub(super) fn save_form(
    settings: &mut Settings,
    form: Form,
    cx: &Context<Window>,
) -> Option<Action> {
    let drafts = Drafts { settings, cx };
    let action = match form {
        // A plugin settings form sends only what changed and never fails;
        // saving with no change just closes it.
        Form::PluginSettings => {
            let action = plugin_settings_action(settings, cx);
            settings.close_form();
            return action;
        }
        Form::Credential => credential_action(&drafts).ok_or("API キーを入力してください。"),
        Form::Provider => provider_action(&drafts),
        Form::Companion | Form::Role => companion_action(&drafts, form),
        Form::Policy => Ok(policy_action(&drafts)),
        Form::Rule => Ok(rule_action(&drafts)),
        Form::Plugin if drafts.text(0).is_empty() => {
            Err("プラグインのフォルダーを選んでください。")
        }
        Form::Plugin => Ok(Action::InstallPlugin(PathBuf::from(drafts.text(0)))),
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
    if connection.kind == w::ProviderKind::Model
        && connection.adapter.is_empty()
        && connection.endpoint.is_empty()
    {
        // A model server with no URL to reach either says nothing.
        return Err("サービスを選ぶか、接続先の URL を入力してください。");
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
    Some(Action::PutConnection(
        settings.connection.clone(),
        Some(secret),
    ))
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
        let params_json = drafts.text(10);
        if !params_json.trim().is_empty()
            && serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&params_json)
                .is_err()
        {
            return Err("声の設定の JSON を確認してください。");
        }
        // The voice belongs to the speech model the companion speaks with now;
        // the voices it keeps for other models stay as they are.
        let model = super::companion_form::speech_model(&companion);
        companion.voices.retain(|voice| voice.model != model);
        companion.voices.push(w::Voice {
            model,
            voice: drafts.text(8),
            speed: Some(tuning(&drafts.text(9), 1.0, 0.5, 2.0)),
            params_json,
            ..Default::default()
        });
    } else {
        let selection = super::role_editor::selection(
            settings.role,
            settings.connection.id.clone(),
            drafts.text(0),
            &drafts.text(1),
        )
        .ok_or("モデルの設定の JSON を確認してください。")?;
        companion.models.retain(|model| model.role != settings.role);
        companion.models.push(selection);
    }
    Ok(Action::PutCompanion(companion))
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
        receiver: drafts.text(2),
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
    use super::{changed_secret, changed_text, parse_kv_lines};
    use ene_rpc::PluginSetting;

    #[test]
    fn maps_keep_empty_values_and_reject_incomplete_lines() {
        let vars = parse_kv_lines(" A = x=y \n\n B= ", '=').unwrap();
        assert_eq!(vars["A"], "x=y");
        assert_eq!(vars["B"], "");
        assert!(parse_kv_lines("Valid: yes\nmissing separator", ':').is_err());
        assert!(parse_kv_lines(" = secret", '=').is_err());
    }

    fn setting(key: &str, value: &str) -> PluginSetting {
        PluginSetting {
            key: key.into(),
            title: key.into(),
            value: value.into(),
            ..Default::default()
        }
    }

    /// Only a changed value goes out; an empty one removes the saved one.
    #[test]
    fn only_changed_values_are_sent() {
        let endpoint = setting("endpoint", "https://example.com");
        for (typed, expected) in [
            ("https://example.com", None),
            ("  https://example.com ", None),
            (
                "https://other.example.com",
                Some("https://other.example.com"),
            ),
            ("", Some("")),
        ] {
            assert_eq!(
                changed_text(typed, &endpoint).as_deref(),
                expected,
                "{typed:?}"
            );
        }

        let mut region = setting("region", "jp");
        region.choices = vec!["jp".into(), "us".into()];
        assert_eq!(changed_text("jp", &region), None);
        assert_eq!(changed_text("us", &region).as_deref(), Some("us"));
    }

    /// A secret goes out only when typed or explicitly cleared.
    #[test]
    fn a_secret_is_sent_only_when_typed_or_cleared() {
        for (typed, cleared, expected) in [
            ("", false, None),
            ("new-key", false, Some("new-key")),
            ("new-key", true, Some("new-key")),
            ("", true, Some("")),
            ("  ", true, Some("")),
            ("  ", false, None),
        ] {
            assert_eq!(
                changed_secret(typed, cleared).as_deref(),
                expected,
                "typed={typed:?} cleared={cleared}"
            );
        }
    }
}
