use super::*;

fn parse_kv_lines(raw: &str, sep: char) -> Vec<(String, String)> {
    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let (k, v) = trimmed.split_once(sep)?;
            let k = k.trim();
            if k.is_empty() {
                None
            } else {
                Some((k.to_owned(), v.trim().to_owned()))
            }
        })
        .collect()
}

pub(super) fn save_form(
    settings: &mut Settings,
    form: Form,
    cx: &Context<Window>,
) -> Option<Action> {
    let field = |index: usize| {
        settings
            .fields
            .get(index)
            .map_or_else(String::new, |(_, field)| field.text(cx))
    };
    let lines = |index: usize| -> Vec<String> {
        field(index)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let action = match form {
        Form::Provider => {
            let mut connection = settings.connection.clone();
            connection.kind = settings.provider.into();
            connection.name = field(0);
            connection.endpoint = field(1);
            connection.command = field(2);
            connection.args = lines(3);
            connection.plugin_id = field(4);
            connection.entrypoint = field(5);
            connection.credential_env = Some(field(6)).filter(|name| !name.is_empty());
            connection.adapter = field(8);
            connection.options_json = field(9);
            connection.cwd = field(10);
            connection.env = parse_kv_lines(&field(11), '=').into_iter().collect();
            connection.secret_env_var = field(12);
            connection.auth_header = field(13);
            connection.headers = parse_kv_lines(&field(14), ':').into_iter().collect();
            connection.mcp_tools = is_mcp(Some(settings.provider))
                .then(|| w::McpToolScope {
                    all: settings.all_mcp_tools,
                    names: if settings.all_mcp_tools {
                        Vec::new()
                    } else {
                        field(7)
                            .split(',')
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(str::to_owned)
                            .collect()
                    },
                    ..Default::default()
                })
                .into();
            connection.send_data = if is_mcp(Some(settings.provider)) {
                vec!["承認済みの操作引数".into()]
            } else {
                vec!["割り当てた用途の入力（会話・参照情報・音声など）".into()]
            };
            Action::PutConnection(w::ConnectionChange {
                mutation: mutation(connection.revision),
                connection: Some(connection).into(),
                ..Default::default()
            })
        }
        Form::Credential => Action::Credential(w::CredentialChange {
            mutation: mutation(settings.connection.revision),
            connection_id: settings.connection.id.clone(),
            secret: settings
                .fields
                .first()
                .map(|(_, input)| input.unmask(cx))
                .filter(|value| !value.is_empty()),
            ..Default::default()
        }),
        Form::Character => {
            let mut character = settings.character.clone();
            character.profile = Some(w::Profile {
                name: field(0),
                persona: field(1),
                speech: field(2),
                facets: lines(3),
                examples: lines(4),
                background: lines(5),
                expressions: lines(6),
                ..Default::default()
            })
            .into();
            character.avatar = field(7);
            character.voice = field(8);
            Action::PutCharacter(w::CharacterChange {
                mutation: mutation(character.revision),
                character: Some(character).into(),
                ..Default::default()
            })
        }
        Form::Companion | Form::Role => {
            let mut companion = settings.companion.clone();
            if matches!(form, Form::Companion) {
                companion.name = field(0);
            } else {
                companion.models.retain(|model| model.role != settings.role);
                let model = field(0);
                if !model.is_empty() {
                    companion.models.push(w::ModelSelection {
                        role: settings.role.into(),
                        connection_id: settings.connection.id.clone(),
                        model,
                        ..Default::default()
                    });
                }
            }
            Action::PutCompanion(w::CompanionChange {
                mutation: mutation(companion.revision),
                companion: Some(companion).into(),
                ..Default::default()
            })
        }
        Form::Policy => {
            let mut policy = (*settings.data.policy).clone();
            policy.text = field(0);
            policy.always_confirm = field(1)
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect();
            policy.full_access = settings.full_access;
            Action::Policy(w::PolicyChange {
                mutation: mutation(policy.revision),
                policy: Some(policy).into(),
                ..Default::default()
            })
        }
        Form::Rule => {
            let operation = field(0);
            if operation.is_empty() {
                return None;
            }
            let receiver = field(1);
            let digest = if receiver.is_empty() {
                format!("op:{operation}")
            } else {
                format!("op:{operation}@{receiver}")
            };
            Action::PutRule(w::RuleChange {
                mutation: mutation(0),
                rule: Some(w::Rule {
                    digest,
                    operation,
                    receiver,
                    allow: settings.rule_allow,
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            })
        }
        Form::ClientPlugin => {
            let path = PathBuf::from(field(0));
            if path.as_os_str().is_empty() {
                return None;
            }
            Action::ClientPlugin {
                path,
                enabled: true,
            }
        }
        Form::Plugin => Action::PutPlugin(w::PluginChange {
            mutation: mutation(0),
            plugin: Some(w::Plugin {
                path: field(0),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }),
        Form::Package => {
            let path = field(0);
            if path.is_empty() {
                return None;
            }
            if settings.character.id.is_empty() {
                Action::Import(PathBuf::from(path))
            } else {
                Action::Export(
                    w::ExportRequest {
                        id: settings.character.id.clone(),
                        profile: settings.export_profile,
                        avatar: settings.export_avatar,
                        voice: settings.export_voice,
                        ..Default::default()
                    },
                    PathBuf::from(path),
                )
            }
        }
    };
    settings.form = None;
    settings.fields.clear();
    Some(action)
}
