//! The settings forms the first-run setup in the pod drives.
//!
//! Setup adds a provider with the same form the studio uses and picks the
//! dialogue model with the same assignment editor, so both screens share one
//! editor state and one save path.

use super::*;

/// The setup step whose settings form is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetupStep {
    Provider,
    Model,
}

impl Settings {
    /// The setup step open for `companion`, if the editor shows one.
    pub(crate) fn setup_step(&self, companion: &str) -> Option<SetupStep> {
        if self.creating(Form::Provider) {
            Some(SetupStep::Provider)
        } else if self.editing(Form::Role, companion) && self.role == Role::Dialogue {
            Some(SetupStep::Model)
        } else {
            None
        }
    }

    /// Whether no form is open, so setup may open one without asking.
    pub(crate) fn editor_idle(&self) -> bool {
        self.editor.is_none()
    }

    /// The step a companion without a dialogue model is on.
    pub(crate) fn setup_needed(&self) -> SetupStep {
        if self
            .data
            .connections
            .iter()
            .any(|connection| self.offers(connection, Role::Dialogue))
        {
            SetupStep::Model
        } else {
            SetupStep::Provider
        }
    }

    /// Opens the form for `step`.
    ///
    /// A new provider starts from the first service that can hold a
    /// conversation. Returns the connection whose dialogue models are not
    /// listed yet, so the caller can fetch them.
    pub(crate) fn open_setup(
        &mut self,
        step: SetupStep,
        companion: &w::Companion,
        window: &mut GpuiWindow,
        cx: &mut Context<Window>,
    ) -> Option<String> {
        match step {
            SetupStep::Provider => {
                let connection = conversation_service(&self.presets);
                let specs = provider_form::specs(&connection);
                self.open(Form::Provider, String::new(), specs, window, cx);
                self.connection = connection;
                None
            }
            SetupStep::Model => {
                role_editor::open(self, companion, Role::Dialogue, window, cx);
                let key = (self.connection.id.clone(), Role::Dialogue as i32);
                (!key.0.is_empty() && !self.models.contains_key(&key)).then_some(key.0)
            }
        }
    }

    /// Closes the setup form once its step is done.
    pub(crate) fn close_setup(&mut self, companion: &str) {
        if self.setup_step(companion).is_some() {
            self.close_form();
        }
    }

    /// The dialogue model the open assignment names, if it names one.
    pub(crate) fn dialogue_choice(&self, cx: &App) -> Option<w::ModelSelection> {
        let model = self.fields.first()?.1.text(cx);
        (!model.is_empty() && !self.connection.id.is_empty()).then(|| w::ModelSelection {
            role: Role::Dialogue.into(),
            connection_id: self.connection.id.clone(),
            model,
            ..Default::default()
        })
    }

    /// The open setup form's fields; the provider form keeps its own buttons.
    pub(crate) fn setup_form(&self, step: SetupStep, cx: &Context<Window>) -> AnyElement {
        match step {
            SetupStep::Provider => provider_form::render(self, cx),
            SetupStep::Model => role_editor::fields(self, cx),
        }
    }
}

/// A new connection on the first service that can hold a conversation.
fn conversation_service(presets: &[w::ProviderPreset]) -> w::Connection {
    let preset = presets
        .iter()
        .find(|p| p.roles.contains(&Role::Dialogue.into()));
    let connection = preset.map_or_else(
        || w::Connection {
            kind: w::ProviderKind::Model.into(),
            ..Default::default()
        },
        |preset| w::Connection {
            kind: preset.kind,
            adapter: preset.adapter.clone(),
            plugin_id: preset.plugin_id.clone(),
            provider: preset.provider.clone(),
            name: preset.label.clone(),
            endpoint: preset.endpoint.clone(),
            options_json: preset.options_json.clone(),
            ..Default::default()
        },
    );
    w::Connection {
        enabled: true,
        ..connection
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_starts_from_the_first_service_that_can_hold_a_conversation() {
        let preset = |label: &str, role: Role| w::ProviderPreset {
            label: label.into(),
            kind: w::ProviderKind::Model.into(),
            adapter: label.into(),
            endpoint: format!("https://{label}.example/v1"),
            roles: vec![role.into()],
            ..Default::default()
        };
        let presets = [
            preset("embed", Role::Embedding),
            preset("chat", Role::Dialogue),
            preset("later", Role::Dialogue),
        ];
        let connection = conversation_service(&presets);
        assert!(connection.enabled);
        assert_eq!(connection.id, "", "the host assigns the id");
        assert_eq!(connection.name, "chat");
        assert_eq!(connection.adapter, "chat");
        assert_eq!(connection.endpoint, "https://chat.example/v1");

        let blank = conversation_service(&[]);
        assert!(blank.enabled);
        assert_eq!(blank.kind, w::ProviderKind::Model);
        assert_eq!(blank.endpoint, "");
    }
}
