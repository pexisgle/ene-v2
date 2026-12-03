//! Manually configurable model connections and the built-in search presets.
use ene_rpc::{ProviderKind, ProviderPreset, model_selection::Role};

fn preset(
    label: &str,
    kind: ProviderKind,
    adapter: &str,
    endpoint: &str,
    signup_url: &str,
) -> ProviderPreset {
    ProviderPreset {
        label: label.into(),
        kind: kind.into(),
        adapter: adapter.into(),
        endpoint: endpoint.into(),
        signup_url: signup_url.into(),
        ..Default::default()
    }
}

fn search() -> Vec<ProviderPreset> {
    [
        ("Mwmbl", "mwmbl", "https://api.mwmbl.org/api/v2/search/", ""),
        ("SearXNG", "searxng", "", ""),
        (
            "Brave Search",
            "brave",
            "https://api.search.brave.com/res/v1/web/search",
            "https://api.search.brave.com/",
        ),
        (
            "Tavily",
            "tavily",
            "https://api.tavily.com/search",
            "https://app.tavily.com/",
        ),
        (
            "Exa",
            "exa",
            "https://api.exa.ai/search",
            "https://dashboard.exa.ai/",
        ),
    ]
    .into_iter()
    .map(|(label, adapter, endpoint, signup)| {
        preset(label, ProviderKind::Search, adapter, endpoint, signup)
    })
    .collect()
}

pub(crate) fn fallbacks() -> Vec<ProviderPreset> {
    let mut manual = preset("OpenAI 互換", ProviderKind::OpenaiCompatible, "", "", "");
    manual.roles = [
        Role::Dialogue,
        Role::Work,
        Role::Reflection,
        Role::Perception,
        Role::Policy,
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    std::iter::once(manual).chain(search()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_advertises_role_presets_and_model_dimensions() -> anyhow::Result<()> {
        let state = tempfile::tempdir()?;
        let (host, running) = crate::actor::Actor::start(state.path().into()).await?;
        let db = host
            .call(|actor| Box::pin(async { Ok(actor.db.clone()) }))
            .await?;
        let list = crate::plugins::catalog::list(&db).await?;
        let for_role = |role: Role| {
            list.presets
                .iter()
                .filter(move |row| row.roles.contains(&role.into()))
        };
        for role in [
            Role::Dialogue,
            Role::Work,
            Role::Reflection,
            Role::Perception,
            Role::Policy,
        ] {
            assert_eq!(for_role(role).count(), 8);
            assert_eq!(
                for_role(role).next().map(|p| p.adapter.as_str()),
                Some("openrouter")
            );
        }
        assert_eq!(for_role(Role::Synthesis).count(), 4);
        assert_eq!(
            for_role(Role::Synthesis).next().map(|p| p.kind),
            Some(ProviderKind::Plugin.into())
        );
        assert_eq!(for_role(Role::Transcription).count(), 4);
        assert!(for_role(Role::Transcription).any(|p| p.options_json.contains("raw")));
        let widths = for_role(Role::Embedding)
            .map(|p| (p.adapter.as_str(), p.embedding_dimensions))
            .collect::<Vec<_>>();
        assert_eq!(widths, [("sakura", 1024), ("", 1536)]);
        assert!(
            for_role(Role::Embedding)
                .any(|p| p.model_embedding_dimensions.get("qwen3-embedding-4b") == Some(&2560))
        );
        let search = list
            .presets
            .iter()
            .filter(|p| p.kind == ProviderKind::Search && p.roles.is_empty());
        assert_eq!(
            search.map(|p| p.label.as_str()).collect::<Vec<_>>(),
            ["Mwmbl", "SearXNG", "Brave Search", "Tavily", "Exa"]
        );
        host.shutdown.cancel();
        running.await?;
        Ok(())
    }
}
