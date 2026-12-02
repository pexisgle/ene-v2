//! The host's half of broker routing.
//!
//! A provider plugin declares how its requests may be routed and the host
//! enforces it. With [`BrokerRouting::OpenRouter`] the upstream list a request
//! is limited to is written by the host after the plugin has built the body, so
//! a plugin cannot widen its own routing, and the endpoint must be OpenRouter
//! itself: the camera the routing talks to is the one the operator installed.

use ene_plugin::provider::BrokerRouting;
use rig_core::http_client::Bytes;
use url::Url;

/// The most upstreams one request may be limited to.
const MAX_UPSTREAMS: usize = 32;

/// Whether `only` is a list of plain provider slugs the host may put into a
/// request body. An empty list would route to nothing, so it is refused.
fn upstreams(only: &[String]) -> bool {
    !only.is_empty()
        && only.len() <= MAX_UPSTREAMS
        && only.iter().all(|id| {
            !id.is_empty()
                && id.len() <= 64
                && id.bytes().all(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || {
                        matches!(byte, b'-' | b'_' | b'.')
                    }
                })
        })
}

/// Whether `endpoint` is OpenRouter, the only destination `provider.only`
/// means anything at.
fn is_openrouter(endpoint: &Url) -> bool {
    endpoint
        .host_str()
        .is_some_and(|host| host == "openrouter.ai" || host.ends_with(".openrouter.ai"))
}

/// Checks a declared routing against the endpoint the connection actually uses.
///
/// `Err` carries the reason, so the caller can refuse the connection once
/// rather than discovering the mismatch on the first request.
pub(super) fn validate(routing: &BrokerRouting, endpoint: &Url) -> Result<(), &'static str> {
    match routing {
        BrokerRouting::Direct => Ok(()),
        BrokerRouting::OpenRouter { only } => {
            if !upstreams(only) {
                return Err("plugin routing lists no usable upstream provider");
            }
            if !is_openrouter(endpoint) {
                return Err("openrouter routing requires an openrouter.ai endpoint");
            }
            Ok(())
        }
    }
}

/// The body a request carries after routing is applied.
///
/// An OpenRouter exchange always states the upstreams the host allows and never
/// falls back to another one, replacing whatever the plugin put there. A body
/// that is not a JSON object (a model list request, say) carries no routing and
/// is forwarded untouched.
pub(super) fn apply(routing: &BrokerRouting, body: Bytes) -> Bytes {
    let BrokerRouting::OpenRouter { only } = routing else {
        return body;
    };
    let Ok(serde_json::Value::Object(mut document)) = serde_json::from_slice(&body) else {
        return body;
    };
    document.insert(
        "provider".into(),
        serde_json::json!({"only": only, "allow_fallbacks": false}),
    );
    match serde_json::to_vec(&serde_json::Value::Object(document)) {
        Ok(encoded) => Bytes::from(encoded),
        Err(_) => body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn url(raw: &str) -> Url {
        Url::parse(raw).expect("test URL")
    }

    fn routed(body: &serde_json::Value) -> serde_json::Value {
        let bytes = apply(
            &BrokerRouting::OpenRouter {
                only: vec!["openai".into()],
            },
            Bytes::from(serde_json::to_vec(body).expect("test body")),
        );
        serde_json::from_slice(&bytes).expect("routed body")
    }

    #[test]
    fn openrouter_routing_states_the_upstreams_the_host_allows() {
        // Whatever the plugin asked for is replaced, not merged.
        let body = routed(&json!({
            "model": "openai/gpt",
            "messages": [],
            "provider": {"only": ["any"], "allow_fallbacks": true, "order": ["any"]},
        }));
        assert_eq!(
            body["provider"],
            json!({"only": ["openai"], "allow_fallbacks": false})
        );
        assert_eq!(
            body["model"],
            json!("openai/gpt"),
            "the rest of the body is kept"
        );
        // A body without a routing object still gets one.
        assert_eq!(
            routed(&json!({"messages": []}))["provider"],
            json!({"only": ["openai"], "allow_fallbacks": false})
        );
    }

    #[test]
    fn direct_routing_and_bodies_without_json_are_forwarded_untouched() {
        let original = Bytes::from(vec![1, 2, 3]);
        assert_eq!(
            apply(&BrokerRouting::Direct, original.clone()).as_ref(),
            original.as_ref()
        );
        let listing = Bytes::from(b"not json".to_vec());
        assert_eq!(
            apply(
                &BrokerRouting::OpenRouter {
                    only: vec!["openai".into()],
                },
                listing.clone(),
            )
            .as_ref(),
            listing.as_ref(),
            "a model list request carries no routing"
        );
        let array = Bytes::from(vec![b'[', b'1', b']']);
        assert_eq!(
            apply(
                &BrokerRouting::OpenRouter {
                    only: vec!["openai".into()],
                },
                array.clone(),
            )
            .as_ref(),
            array.as_ref()
        );
    }

    #[test]
    fn routing_is_only_accepted_for_openrouter_and_a_usable_upstream_list() {
        let openrouter = url("https://openrouter.ai/api/v1");
        assert!(validate(&BrokerRouting::Direct, &url("https://api.example/v1")).is_ok());
        assert!(
            validate(
                &BrokerRouting::OpenRouter {
                    only: vec!["openai".into(), "deepinfra".into()],
                },
                &openrouter,
            )
            .is_ok()
        );
        // The endpoint has to be OpenRouter itself; a lookalike host is not.
        for outside in [
            "https://api.example/v1",
            "https://openrouter.ai.evil/v1",
            "https://notopenrouter.ai/v1",
        ] {
            assert!(
                validate(
                    &BrokerRouting::OpenRouter {
                        only: vec!["openai".into()],
                    },
                    &url(outside),
                )
                .is_err(),
                "{outside}"
            );
        }
        // An empty, oversized or non-slug upstream list is refused.
        for only in [
            vec![],
            vec!["OpenAI".into()],
            vec!["open ai".into()],
            vec![String::new()],
            vec!["a".repeat(65)],
            (0..=MAX_UPSTREAMS)
                .map(|index| format!("p{index}"))
                .collect::<Vec<_>>(),
        ] {
            assert!(
                validate(
                    &BrokerRouting::OpenRouter { only: only.clone() },
                    &openrouter
                )
                .is_err(),
                "{only:?}"
            );
        }
    }
}
