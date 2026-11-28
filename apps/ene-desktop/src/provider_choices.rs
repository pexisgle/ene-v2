use ene_rpc::ProviderKind;

#[derive(Clone, Copy)]
pub(crate) struct Preset {
    pub label: &'static str,
    pub kind: ProviderKind,
    pub adapter: &'static str,
    pub endpoint: &'static str,
    pub signup_url: &'static str,
}

pub(crate) const CHAT: &[Preset] = &[
    Preset {
        label: "OpenRouter",
        kind: ProviderKind::Native,
        adapter: "openrouter",
        endpoint: "https://openrouter.ai/api/v1",
        signup_url: "https://openrouter.ai/keys",
    },
    Preset {
        label: "OpenAI",
        kind: ProviderKind::OpenaiCompatible,
        adapter: "",
        endpoint: "https://api.openai.com/v1",
        signup_url: "https://platform.openai.com/api-keys",
    },
    Preset {
        label: "Anthropic",
        kind: ProviderKind::Native,
        adapter: "anthropic",
        endpoint: "https://api.anthropic.com",
        signup_url: "https://console.anthropic.com/settings/keys",
    },
    Preset {
        label: "Google Gemini",
        kind: ProviderKind::Native,
        adapter: "gcp.gemini",
        endpoint: "https://generativelanguage.googleapis.com",
        signup_url: "https://aistudio.google.com/apikey",
    },
    Preset {
        label: "Google Agent Platform",
        kind: ProviderKind::Native,
        adapter: ene_domain::agent_platform::ADAPTER,
        endpoint: ene_domain::agent_platform::ENDPOINT,
        signup_url: "https://console.cloud.google.com/apis/credentials",
    },
    Preset {
        label: "さくらのAI Engine",
        kind: ProviderKind::OpenaiCompatible,
        adapter: "sakura",
        endpoint: "https://api.ai.sakura.ad.jp/v1",
        signup_url: "https://www.sakura.ad.jp/aipf/",
    },
    Preset {
        label: "Ollama（ローカル）",
        kind: ProviderKind::OpenaiCompatible,
        adapter: "",
        endpoint: "http://127.0.0.1:11434/v1",
        signup_url: "",
    },
    Preset {
        label: "OpenAI 互換",
        kind: ProviderKind::OpenaiCompatible,
        adapter: "",
        endpoint: "",
        signup_url: "",
    },
];

pub(crate) const VOICEVOX: Preset = Preset {
    label: "VOICEVOX",
    kind: ProviderKind::Voicevox,
    adapter: "",
    endpoint: "http://127.0.0.1:50021",
    signup_url: "https://voicevox.hiroshiba.jp/",
};

pub(crate) const SEARCH: &[Preset] = &[
    Preset {
        label: "Mwmbl",
        kind: ProviderKind::Search,
        adapter: "mwmbl",
        endpoint: "https://api.mwmbl.org/api/v2/search/",
        signup_url: "",
    },
    Preset {
        label: "SearXNG",
        kind: ProviderKind::Search,
        adapter: "searxng",
        endpoint: "",
        signup_url: "",
    },
    Preset {
        label: "Brave Search",
        kind: ProviderKind::Search,
        adapter: "brave",
        endpoint: "https://api.search.brave.com/res/v1/web/search",
        signup_url: "https://api.search.brave.com/",
    },
    Preset {
        label: "Tavily",
        kind: ProviderKind::Search,
        adapter: "tavily",
        endpoint: "https://api.tavily.com/search",
        signup_url: "https://app.tavily.com/",
    },
    Preset {
        label: "Exa",
        kind: ProviderKind::Search,
        adapter: "exa",
        endpoint: "https://api.exa.ai/search",
        signup_url: "https://dashboard.exa.ai/",
    },
];
