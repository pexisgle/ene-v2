//! A token grant is sent by the host. The guest sees neither the exchange nor its response.
use crate::{error::invalid, model::bounded_body};
use anyhow::{Result, ensure};
use http::HeaderValue;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use url::Url;

pub(super) struct Exchange {
    client: reqwest::Client,
    endpoint: Url,
    form: String,
    pointer: String,
    cache: Mutex<Option<(Instant, HeaderValue)>>,
}

impl Exchange {
    pub(super) fn new(
        client: reqwest::Client,
        endpoint: &str,
        field: &str,
        parameters: &BTreeMap<String, String>,
        pointer: Option<&str>,
        secret: &str,
    ) -> Result<Self> {
        // Registration validated the exchange configuration.
        let endpoint = Url::parse(endpoint)?;
        ensure!(!secret.is_empty(), "missing token grant credential");
        let pointer = crate::plugins::catalog::access_token_pointer(pointer);
        let form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(parameters)
            .append_pair(field, secret)
            .finish();
        Ok(Self {
            client,
            endpoint,
            form,
            pointer: pointer.into(),
            cache: Mutex::default(),
        })
    }

    pub(super) async fn header(&self) -> Result<HeaderValue> {
        let mut cache = self.cache.lock().await;
        if let Some((expiry, value)) = cache.as_ref()
            && *expiry > Instant::now()
        {
            return Ok(value.clone());
        }
        let started = Instant::now();
        let response = self
            .client
            .post(self.endpoint.clone())
            .timeout(Duration::from_secs(10))
            .header(
                http::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(self.form.clone())
            .send()
            .await
            .map_err(|_| invalid("provider token endpoint unavailable"))?;
        ensure!(
            response.status().is_success(),
            "provider rejected token exchange"
        );
        let body = bounded_body(response, 64 * 1024).await?;
        let document: Value =
            serde_json::from_slice(&body).map_err(|_| invalid("invalid token response"))?;
        let token = document
            .pointer(&self.pointer)
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty() && token.len() <= 16 * 1024)
            .ok_or_else(|| invalid("access token missing from provider response"))?;
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| invalid("invalid access token"))?;
        value.set_sensitive(true);
        // A token without an advertised lifetime is used only for this request.
        let lifetime = document
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(86_400);
        let reuse = Duration::from_secs(lifetime.saturating_sub((lifetime / 10).min(30)));
        *cache = Some((started + reuse, value.clone()));
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Form, Json, Router, routing::post};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn exchanges_a_custom_grant_and_renews_only_after_expiry() -> Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().route("/issuer", post(move |Form(form): Form<BTreeMap<String, String>>| {
            let count = count.clone();
            async move {
                assert_eq!(form["refresh_token"], "fixture + & token");
                assert_eq!(form["grant_type"], "refresh_token");
                let n = count.fetch_add(1, Ordering::SeqCst);
                Json(serde_json::json!({"issued": {"token":format!("token-{n}")}, "expires_in": if n == 0 {0} else {3600}}))
            }
        }));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/issuer", socket.local_addr()?);
        let _server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(socket, app).await
        }));
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let exchange = Exchange::new(
            client,
            &url,
            "refresh_token",
            &BTreeMap::from([("grant_type".into(), "refresh_token".into())]),
            Some("/issued/token"),
            "fixture + & token",
        )?;
        assert_eq!(exchange.header().await?, "Bearer token-0");
        let (first, second) = tokio::try_join!(exchange.header(), exchange.header())?;
        assert!(first.is_sensitive());
        assert_eq!(first, "Bearer token-1");
        assert_eq!(first, second);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }
}
