use super::*;

pub(super) async fn report_touch(
    clients: &DeviceClient,
    device: &str,
    sources: &Sources,
    touch: crate::overlay::renderer::AvatarTouch,
    last: &mut HashMap<String, tokio::time::Instant>,
) {
    if sources.stale() {
        return;
    }
    let generation = sources
        .active
        .borrow()
        .iter()
        .find(|entry| entry.device_id == device && entry.companion_id == touch.character)
        .map(|entry| entry.generation);
    let Some(generation) = generation else { return };
    let now = tokio::time::Instant::now();
    last.retain(|_, previous| now.duration_since(*previous) < Duration::from_millis(500));
    if last.contains_key(&touch.character) {
        return;
    }
    let mut report = json!({"interaction":"click", "character":touch.character});
    if let Some(region) = touch.region {
        use crate::overlay::core::avatar::TouchRegion;
        report["target"] = match region {
            TouchRegion::Head => "head",
            TouchRegion::Body => "body",
        }
        .into();
    }
    last.insert(touch.character, now);
    report_observation(
        sources,
        clients,
        device,
        &[generation],
        (&report.to_string(), ""),
        None,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn touching_the_avatar_only_crosses_the_network_with_both_grants() -> Result<()> {
        use crate::overlay::renderer::AvatarTouch;
        use connectrpc::{Response, Router, Server, handler_fn};

        let (received, mut reports) = mpsc::unbounded_channel();
        let router = Router::new().route(
            "ene.host.v2.ClientService",
            "ReportPerception",
            handler_fn(move |_, req: w::Perception| {
                let received = received.clone();
                async move {
                    let _closed = received.send(req);
                    Response::ok(w::Empty::default())
                }
            }),
        );
        let server = Server::bind("127.0.0.1:0")
            .await
            .map_err(anyhow::Error::from_boxed)?;
        let uri = format!("http://{}", server.local_addr()?).parse()?;
        let server = tokio::spawn(server.serve(router));
        let client = DeviceClient::new(
            HttpClient::plaintext_http2_only(),
            ClientConfig::new(uri).with_default_timeout(Duration::from_secs(2)),
        );
        let (_active, active) = watch::channel(vec![w::Activation {
            device_id: "local".into(),
            companion_id: "ene".into(),
            generation: 3,
            ..Default::default()
        }]);
        let (ui, access) = watch::channel(DeviceAccess::new(false, false));
        let (host, enabled) = watch::channel(true);
        let (_events, touches) = tokio::sync::broadcast::channel(1);
        let (_plugins, plugins) = watch::channel(Arc::from([]));
        let mut sources = Sources {
            active,
            access,
            enabled,
            touches,
            plugins,
            watch: Default::default(),
        };
        let touch = AvatarTouch {
            character: "ene".into(),
            region: Some(crate::overlay::core::avatar::TouchRegion::Body),
        };
        for (local, grant) in [(false, true), (true, false), (true, true)] {
            ui.send_modify(|access| access.set(local, false));
            host.send_replace(grant);
            sources.access.borrow_and_update();
            sources.enabled.borrow_and_update();
            report_touch(
                &client,
                "local",
                &sources,
                touch.clone(),
                &mut HashMap::new(),
            )
            .await;
            if local && grant {
                let request = reports.try_recv()?;
                assert_eq!(request.generation, 3);
                assert_eq!(
                    serde_json::from_str::<Value>(&request.observation)?,
                    json!({"character":"ene","interaction":"click","target":"body"})
                );
            } else {
                assert!(reports.try_recv().is_err());
            }
        }
        server.abort();
        Ok(())
    }
}
