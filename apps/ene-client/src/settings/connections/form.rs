//! The editor of a connection: its name, its key, and what it reaches.

use super::{
    super::{
        declared::Declared,
        fields::Fields,
        host,
        models::face,
        order,
        sheet::{Editor, Sheet, fill},
    },
    preset_of, probe,
};
use crate::{host::Answer, ui::dropdown::Choice};
use ene_rpc::{
    self as w,
    connection::{Credential, Target},
    mcp_server::Transport,
    model_provider::At,
    model_selection::Role,
};
use gpui::{App, Context, SharedString};

/// What a connection reaches, and how.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reach {
    /// A service that lends models.
    Model,
    /// An MCP server at an address.
    Http,
    /// An MCP server the host starts.
    Stdio,
    /// An agent the host starts.
    Agent,
}

/// The ways to an MCP server.
const TRANSPORTS: &[(&str, Reach)] = &[
    ("HTTP", Reach::Http),
    ("stdio（コマンドで起動）", Reach::Stdio),
];

impl Reach {
    pub(super) fn of(connection: &w::Connection) -> Option<Self> {
        Some(match connection.target.as_ref()? {
            Target::Model(_) => Self::Model,
            Target::Agent(_) => Self::Agent,
            Target::Mcp(server) => match server.transport.as_ref()? {
                Transport::Http(_) => Self::Http,
                Transport::Stdio(_) => Self::Stdio,
            },
        })
    }
}

/// A connection taken apart: whatever it may reach has its place here, so what was
/// typed for one way is still there after a look at another.
pub(super) struct ConnectionForm {
    /// Who it is; what it reaches is said below.
    connection: w::Connection,
    reach: Reach,
    model: w::ModelProvider,
    /// Where the model provider answers.
    url: String,
    /// What the service of the model provider declares.
    settings: Declared,
    http: w::McpHttp,
    program: w::Command,
    tools: Vec<String>,
    trust_read_only: bool,
    /// A new key, empty while the one there is stays.
    key: String,
    /// The variable of the host that holds the key instead.
    key_env: String,
    /// The services a new connection can start from.
    presets: Vec<w::ProviderPreset>,
    /// Where a person gets a key.
    signup: String,
}

impl ConnectionForm {
    /// A new connection that reaches something by `reach`.
    pub(super) fn blank(reach: Reach, presets: &[w::ProviderPreset]) -> Self {
        // The host already keeps the connection of a preset with an id.
        let offered = |preset: &&w::ProviderPreset| {
            preset.connection.id.is_empty() && Reach::of(&preset.connection) == Some(reach)
        };
        let connection = w::Connection {
            enabled: true,
            ..Default::default()
        };
        Self {
            reach,
            model: w::ModelProvider {
                at: Some(At::Endpoint(String::new())),
                ..Default::default()
            },
            presets: presets.iter().filter(offered).cloned().collect(),
            ..Self::of(&connection, presets)
        }
    }

    /// The saved `connection`.
    pub(super) fn of(connection: &w::Connection, presets: &[w::ProviderPreset]) -> Self {
        let model = connection.model().cloned().unwrap_or_default();
        let server = connection.mcp().cloned().unwrap_or_default();
        let preset = preset_of(presets, connection);
        Self {
            reach: Reach::of(connection).unwrap_or(Reach::Model),
            url: model.endpoint().to_owned(),
            settings: Declared::of(
                model.settings.clone(),
                preset.map(|preset| preset.settings.clone()),
            ),
            model,
            program: connection.command().cloned().unwrap_or_default(),
            http: match server.transport {
                Some(Transport::Http(http)) => *http,
                _ => w::McpHttp::default(),
            },
            tools: server.tools,
            trust_read_only: server.trust_read_only,
            key: String::new(),
            key_env: connection.env().unwrap_or_default().to_owned(),
            presets: Vec::new(),
            signup: preset.map_or_else(String::new, |preset| preset.signup_url.clone()),
            connection: connection.clone(),
        }
    }

    /// Starts over from the service called `name`.
    fn start_from(&mut self, name: &str) {
        let mut presets = std::mem::take(&mut self.presets);
        if let Some(preset) = presets.iter().find(|preset| preset.connection.name == name) {
            let new = w::Connection {
                enabled: true,
                ..(*preset.connection).clone()
            };
            *self = Self::of(&new, &presets);
        }
        self.presets = std::mem::take(&mut presets);
    }

    /// The connection put together again.
    fn connection(&self) -> w::Connection {
        let server = |transport: Transport| -> Target {
            w::McpServer {
                transport: Some(transport),
                tools: self.tools.clone(),
                trust_read_only: self.trust_read_only,
                ..Default::default()
            }
            .into()
        };
        let target = match self.reach {
            Reach::Model => {
                let mut model = self.model.clone();
                if let Some(At::Endpoint(url)) = &mut model.at {
                    url.clone_from(&self.url);
                }
                model.settings = self.settings.values();
                model.into()
            }
            Reach::Http => server(self.http.clone().into()),
            Reach::Stdio => server(self.program.clone().into()),
            Reach::Agent => self.program.clone().into(),
        };
        // A key that was typed is used, not the variable that held the last one.
        let credential = if self.key.is_empty() && !self.key_env.is_empty() {
            Some(Credential::Env(self.key_env.clone()))
        } else {
            let kept = self.connection.credential.clone();
            kept.filter(|kept| matches!(kept, Credential::Keychain(_)))
        };
        w::Connection {
            target: Some(target),
            credential,
            ..self.connection.clone()
        }
    }

    /// Fills the list of tools with what the saved server offers.
    fn list_tools(&mut self, cx: &mut Context<Sheet<Self>>) {
        let request = probe(&self.connection);
        let offered = host(cx).ask(async move |clients| {
            Ok(clients.settings.probe(request).await?.into_owned().tools)
        });
        fill(offered, cx, |form, tools, _| form.tools = tools).detach();
    }
}

/// What a service is for, as the picker says beside its name.
fn purpose(preset: &w::ProviderPreset) -> Option<String> {
    let mut roles = Role::ASSIGNABLE.iter();
    let first = roles.find(|role| preset.roles.contains(&(**role).into()));
    first.map(|role| face(*role).label.to_owned())
}

impl Editor for ConnectionForm {
    fn title(&self) -> SharedString {
        match (self.connection.id.is_empty(), self.connection.name.as_str()) {
            (false, name) if !name.is_empty() => format!("{name} の設定").into(),
            _ => "接続先の設定".into(),
        }
    }

    fn fields(form: &mut Fields<'_, '_, Self>) {
        let now = &*form.editor;
        let (reach, saved) = (now.reach, !now.connection.id.is_empty());
        let services: Vec<_> = now
            .presets
            .iter()
            .map(|preset| Choice {
                value: preset.connection.name.clone(),
                label: preset.connection.name.clone(),
                detail: purpose(preset),
            })
            .collect();
        if !services.is_empty() {
            let chosen = preset_of(&now.presets, &now.connection);
            let chosen = chosen.map_or_else(String::new, |preset| preset.connection.name.clone());
            let note = "選ぶと、その提供元の入力欄が埋まります。";
            form.pick("サービス", note, services, chosen, Self::start_from);
        }
        if matches!(reach, Reach::Http | Reach::Stdio) {
            form.one_of("つなぎ方", "", TRANSPORTS, |form| &mut form.reach);
        }
        form.line("名前", "", |form| &mut form.connection.name);
        match reach {
            Reach::Model => {
                if matches!(form.editor.model.at, Some(At::Endpoint(_))) {
                    form.line("URL", "", |form| &mut form.url);
                }
            }
            Reach::Http => form.line("サーバーの URL", "", |form| &mut form.http.url),
            Reach::Stdio | Reach::Agent => {
                form.line("コマンド", "", |form| &mut form.program.program);
                form.lines("引数", "1 行に 1 つ。", 3, |form| {
                    &mut form.program.args
                });
            }
        }
        let kept = if form.editor.connection.in_keychain() {
            "保存済みです。空のままなら変わりません。"
        } else {
            "キーが要らない接続先では、空のままにします。"
        };
        form.secret("API キー", kept, |form| &mut form.key);
        // The page to sign up on may come from a plugin.
        if form.editor.signup.starts_with("https://") {
            form.button("キーを取得", "", |form, cx| cx.open_url(&form.signup));
        }
        if reach == Reach::Model {
            form.declared(|form| &mut form.settings);
        }
        if matches!(reach, Reach::Http | Reach::Stdio) {
            let note = "1 行に 1 つ。空なら、サーバーのすべてのツールを使わせます。";
            form.lines("使わせるツール", note, 3, |form| &mut form.tools);
            if saved {
                let note = "保存済みの設定で接続し、上の欄をサーバーのツールで埋めます。";
                form.button("ツール一覧を取得", note, Self::list_tools);
            }
        }
        form.fold("詳細設定", |form| {
            let note = "ホストの環境変数の名前。入力すると、保存したキーの代わりに使います。";
            form.line("キーのある環境変数", note, |form| {
                &mut form.key_env
            });
            match reach {
                Reach::Model => {}
                Reach::Http => {
                    let note = "空なら Authorization に Bearer で送ります。";
                    form.line("キーを送るヘッダー", note, |form| {
                        &mut form.http.auth_header
                    });
                    let note = "Name: Value を 1 行に 1 つ。";
                    form.lines("追加のヘッダー", note, 3, |form| {
                        &mut form.http.headers
                    });
                }
                Reach::Stdio | Reach::Agent => {
                    let note = "起動するプログラムにキーを渡す環境変数の名前。空なら渡しません。";
                    form.line("キーを渡す環境変数", note, |form| {
                        &mut form.program.secret_env_var
                    });
                    form.line("作業フォルダー", "", |form| &mut form.program.cwd);
                    let note = "KEY=VALUE を 1 行に 1 つ。";
                    form.lines("環境変数", note, 3, |form| &mut form.program.env);
                }
            }
            if matches!(reach, Reach::Http | Reach::Stdio) {
                let note = "読み取り専用と申告されたツールは、確認せずに実行します。";
                form.flag("サーバーの申告を信用する", note, |form| {
                    &mut form.trust_read_only
                });
            }
        });
    }

    fn save(&self, cx: &App) -> Answer<()> {
        let change = w::ConnectionChange {
            connection: Some(self.connection()).into(),
            secret: Some(self.key.clone()).filter(|key| !key.is_empty()),
            ..Default::default()
        };
        order(cx, async move |clients| {
            clients.settings.put_connection(change).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(target: impl Into<Target>) -> w::Connection {
        w::Connection {
            id: "one".into(),
            revision: 3,
            name: "接続".into(),
            enabled: true,
            target: Some(target.into()),
            credential: Some(Credential::Keychain(Box::default())),
            ..Default::default()
        }
    }

    fn program() -> w::Command {
        w::Command {
            program: "npx".into(),
            args: vec!["-y".into(), "server".into()],
            env: [("LANG".to_owned(), "ja".to_owned())].into_iter().collect(),
            secret_env_var: "TOKEN".into(),
            ..Default::default()
        }
    }

    fn server(transport: impl Into<Transport>) -> w::McpServer {
        w::McpServer {
            transport: Some(transport.into()),
            tools: vec!["read".into()],
            trust_read_only: true,
            ..Default::default()
        }
    }

    /// Opening an editor and saving it changes nothing, whatever the connection
    /// reaches.
    #[test]
    fn a_connection_saved_untouched_stays_as_it_was() {
        let provider = w::ModelProvider {
            adapter: "openai-compatible".into(),
            at: Some(At::Endpoint("https://models.example/v1".into())),
            settings: [("api".to_owned(), "chat".to_owned())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let http = w::McpHttp {
            url: "https://tools.example/mcp".into(),
            auth_header: "X-Key".into(),
            ..Default::default()
        };
        for connection in [
            saved(provider),
            // The host's own runtime answers nowhere a person could say.
            saved(w::ModelProvider {
                adapter: "local".into(),
                ..Default::default()
            }),
            saved(server(http)),
            saved(server(program())),
            saved(program()),
        ] {
            assert_eq!(
                ConnectionForm::of(&connection, &[]).connection(),
                connection
            );
        }
    }

    /// A key is in one place: the one typed now, the host's variable, or the
    /// keychain it was in.
    #[test]
    fn a_typed_key_or_a_named_variable_replaces_the_key_before_it() {
        let connection = saved(program());
        let mut form = ConnectionForm::of(&connection, &[]);
        form.key_env = "AGENT_KEY".into();
        assert_eq!(form.connection().env(), Some("AGENT_KEY"));
        form.key = "secret".into();
        assert!(form.connection().in_keychain());
        let from_env = ConnectionForm::of(&form.connection(), &[]);
        assert_eq!(from_env.key_env, "");
    }

    /// A new connection takes everything its service says, and reaches it once an
    /// address is typed where the service has none.
    #[test]
    fn a_new_connection_starts_from_a_service() {
        let service = |name: &str, adapter: &str, url: &str| w::ProviderPreset {
            connection: Some(w::Connection {
                name: name.into(),
                target: w::ModelProvider {
                    adapter: adapter.into(),
                    at: Some(At::Endpoint(url.into())),
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        let mut kept = service("このホスト", "local", "");
        kept.connection.get_or_insert_default().id = "local".into();
        let presets = [
            kept,
            service("クラウド", "cloud", "https://cloud.example/v1"),
            service("自宅", "home", ""),
        ];
        let mut form = ConnectionForm::blank(Reach::Model, &presets);
        let offered = form
            .presets
            .iter()
            .map(|preset| preset.connection.name.clone());
        assert_eq!(offered.collect::<Vec<_>>(), ["クラウド", "自宅"]);
        for (name, url) in [("クラウド", "https://cloud.example/v1"), ("自宅", "")] {
            form.start_from(name);
            let connection = form.connection();
            assert_eq!((connection.name.as_str(), connection.enabled), (name, true));
            assert_eq!(
                connection.model().map(w::ModelProvider::endpoint),
                Some(url)
            );
            assert_eq!(form.presets.len(), 2, "another service can still be picked");
        }
        form.url = "http://127.0.0.1:8000/v1".into();
        let connection = form.connection();
        let model = connection
            .model()
            .map(|model| (model.adapter.as_str(), model.endpoint()));
        assert_eq!(model, Some(("home", "http://127.0.0.1:8000/v1")));
    }
}
