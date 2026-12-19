use super::*;
use std::path::Path;

pub(super) fn write_plugin(dir: &Path, id: &str, main: &str) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(
        dir.join("plugin.json"),
        json!({"id": id, "name": id, "version": "1.0.0", "motions": {"wave": "wave.vrma"}})
            .to_string(),
    )?;
    std::fs::write(dir.join("main.js"), main)?;
    Ok(())
}

async fn started(
    main: &str,
) -> Result<(
    ClientPlugin,
    mpsc::UnboundedReceiver<Effect>,
    tempfile::TempDir,
)> {
    let dir = tempfile::tempdir()?;
    write_plugin(dir.path(), "party", main)?;
    std::fs::write(
        dir.path().join("helper.js"),
        "export const twice = (n) => n * 2;",
    )?;
    let (effects, shown) = mpsc::unbounded_channel();
    let plugin = ClientPlugin::start(dir.path().to_owned(), effects).await?;
    Ok((plugin, shown, dir))
}

#[tokio::test]
async fn tools_run_with_their_arguments_and_move_the_avatar() -> Result<()> {
    let (plugin, mut shown, _dir) = started(
        r#"
        import { twice } from "./helper.js";
        export function start(ene) {
            ene.tools.register({
                name: "double",
                description: "doubles a number",
                parameters: { type: "object", properties: { n: { type: "number" } } },
                run: (args, ctx) => {
                    ene.avatar.expression("happy", { character: ctx.companion });
                    return { value: twice(args.n), companion: ctx.companion };
                },
            });
            ene.tools.register({
                name: "later",
                confirm: true,
                run: () => new Promise((done) => setTimeout(() => {
                    ene.avatar.motion("wave");
                    done("waved");
                }, 10)),
            });
        }
        "#,
    )
    .await?;
    let capabilities = plugin.capabilities();
    assert_eq!(capabilities[0].name, "plugin.party.double");
    assert!(capabilities[0].schema_json.contains("$comment"));
    assert!(capabilities[0].read_only && !capabilities[1].read_only);
    let cancel = CancellationToken::new();
    let (value, _) = plugin
        .run_tool("plugin.party.double", json!({"n": 21}), "ene", &cancel)
        .await?;
    assert_eq!(value, json!({"value": 42, "companion": "ene"}));
    let effect = shown.recv().await.context("expression")?;
    assert_eq!(effect.character.as_deref(), Some("ene"));
    assert!(matches!(effect.action, Action::Expression(Some(ref name)) if name == "happy"));

    let (value, _) = plugin
        .run_tool("plugin.party.later", json!({}), "ene", &cancel)
        .await?;
    assert_eq!(value, json!("waved"));
    let effect = shown.recv().await.context("motion")?;
    assert!(effect.character.is_none());
    assert!(
        matches!(effect.action, Action::Motion(Motion::File(ref path), false) if path.ends_with("wave.vrma"))
    );
    Ok(())
}

#[tokio::test]
async fn a_runaway_or_failing_call_is_stopped_and_the_plugin_keeps_serving() -> Result<()> {
    let (plugin, _shown, _dir) = started(
        r#"
        export function start(ene) {
            ene.tools.register({ name: "spin", run: () => { for (;;) {} } });
            ene.tools.register({ name: "fail", run: async () => { throw new Error("broken"); } });
            ene.perception.interpret((sample) => ({
                observation: sample.application,
                interpretation: sample.idle ? "away" : "working",
            }));
        }
        "#,
    )
    .await?;
    let cancel = CancellationToken::new();
    assert!(
        plugin
            .run_tool("plugin.party.spin", json!({}), "ene", &cancel)
            .await
            .is_err()
    );
    let error = plugin
        .run_tool("plugin.party.fail", json!({}), "ene", &cancel)
        .await
        .expect_err("rejected");
    assert!(error.to_string().contains("broken"));
    assert!(plugin.serves_perception());
    let (observation, interpretation) = plugin
        .observe("editor", "secret.txt", Some(true), &cancel)
        .await?;
    assert_eq!(
        (observation.as_str(), interpretation.as_str()),
        ("editor", "away")
    );
    Ok(())
}

#[tokio::test]
async fn a_plugin_without_start_or_with_a_late_tool_fails_to_load() -> Result<()> {
    assert!(started("export const nothing = 1;").await.is_err());
    assert!(started("throw new Error('boom');").await.is_err());
    let (plugin, _shown, _dir) = started(
        r#"
        export function start(ene) {
            ene.on("ping", () => {
                try { ene.tools.register({ name: "late", run: () => 1 }); }
                catch (error) { console.log("refused:", error.message); }
            });
        }
        "#,
    )
    .await?;
    plugin.emit("ping", json!({}));
    assert_eq!(plugin.capabilities().len(), 0);
    Ok(())
}

#[test]
fn effects_become_renderer_commands() {
    let assets = Path::new("/missing-assets");
    assert!(matches!(
        command(
            &Action::Expression(Some("neutral".into())),
            "ene".into(),
            assets
        ),
        Some(Command::Expression { name: None, .. })
    ));
    assert!(
        command(
            &Action::Motion(Motion::Preset("wave".into()), false),
            "ene".into(),
            assets
        )
        .is_none()
    );
}

#[tokio::test]
async fn the_reference_example_cheers_and_interprets() -> Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/examples/reference");
    let (effects, mut shown) = mpsc::unbounded_channel();
    let plugin = ClientPlugin::start(dir, effects).await?;
    let cancel = CancellationToken::new();
    let (value, _) = plugin
        .run_tool("plugin.reference.cheer", json!({}), "ene", &cancel)
        .await?;
    assert_eq!(value, json!({"cheered": true}));
    let mut actions = Vec::new();
    while let Ok(effect) = shown.try_recv() {
        actions.push(effect.action);
    }
    assert!(matches!(actions[0], Action::Expression(Some(_))));
    assert!(matches!(&actions[1], Action::Emitter { emitter: Some(e), .. } if e.shader.is_some()));
    assert!(matches!(actions[2], Action::Emitter { emitter: None, .. }));
    let (observation, _) = plugin.observe("editor", "private", None, &cancel).await?;
    assert_eq!(observation, "editor");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn javascript_awaits_native_calls_and_hears_native_events() -> Result<()> {
    let dir = tempfile::tempdir()?;
    write_plugin(
        dir.path(),
        "bridge",
        r#"
        export function start(ene) {
            let heard = null;
            ene.native.on("tick", (data) => { heard = data.n; });
            ene.tools.register({
                name: "ask",
                run: async () => ({ answer: await ene.native.call("ping", { q: 1 }), heard }),
            });
        }
        "#,
    )?;
    // Answers the first request after an event, as an extension process would.
    let fake = r#"read line; echo '{"event":"tick","data":{"n":7}}'; echo '{"id":1,"result":"pong"}'; read line"#;
    let (effects, _shown) = mpsc::unbounded_channel();
    let (inbox, started) = js::spawn(js::Setup {
        id: "bridge".into(),
        dir: dir.path().to_owned(),
        main: dir.path().join("main.js"),
        motions: std::collections::BTreeMap::new(),
        effects,
        native: Some(vec!["sh".into(), "-c".into(), fake.into()]),
    })
    .await?;
    assert_eq!(started.tools.len(), 1);
    let (reply, answer) = oneshot::channel();
    inbox
        .send(js::Message::Call {
            tool: Some("ask".into()),
            input: vec![json!({}), json!({})],
            reply,
        })
        .ok()
        .context("plugin")?;
    let value = tokio::time::timeout(Duration::from_secs(5), answer).await???;
    assert_eq!(value, json!({"answer": "pong", "heard": 7}));
    let _stopped = inbox.send(js::Message::Stop);
    Ok(())
}

#[tokio::test]
async fn scene_objects_are_added_moved_removed_and_cleared_on_stop() -> Result<()> {
    let (plugin, mut shown, dir) = started(
        r#"
        export function start(ene) {
            ene.tools.register({
                name: "hat",
                run: (args, ctx) => {
                    const hat = ene.scene.add("hat.glb", { bone: "head", offset: [0, 0.1, 0], character: ctx.companion });
                    ene.scene.set(hat, { scale: 2, spin: [0, 45, 0], duration: 0.5 });
                    const spare = ene.scene.add("hat.glb");
                    ene.scene.remove(spare);
                    try { ene.scene.add("../outside.glb"); } catch (error) { return { hat, refused: true }; }
                    return { hat, refused: false };
                },
            });
        }
        "#,
    )
    .await?;
    std::fs::write(dir.path().join("hat.glb"), b"glTF")?;
    let cancel = CancellationToken::new();
    let (value, _) = plugin
        .run_tool("plugin.party.hat", json!({}), "ene", &cancel)
        .await?;
    assert_eq!(value, json!({"hat": "party/1", "refused": true}));
    let mut next = async || shown.recv().await.context("effect");
    let added = next().await?;
    assert_eq!(added.character.as_deref(), Some("ene"));
    assert!(
        matches!(&added.action, Action::Prop { id, prop: Some(prop), .. }
        if id == "party/1" && prop.bone.as_deref() == Some("head") && prop.offset == [0., 0.1, 0.])
    );
    assert!(
        matches!(next().await?.action, Action::Prop { prop: Some(ref prop), duration, .. }
            if prop.scale == 2. && prop.spin == [0., 45., 0.] && duration == 0.5)
    );
    assert!(
        matches!(next().await?.action, Action::Prop { ref id, prop: Some(_), .. } if id == "party/2")
    );
    assert!(
        matches!(next().await?.action, Action::Prop { ref id, prop: None, .. } if id == "party/2")
    );
    drop(plugin);
    let cleared = next().await?;
    assert_eq!(cleared.character.as_deref(), Some("ene"));
    assert!(matches!(cleared.action, Action::Prop { ref id, prop: None, .. } if id == "party/1"));
    Ok(())
}

#[tokio::test]
async fn speech_goes_to_the_host_for_the_named_character() -> Result<()> {
    let (plugin, mut shown, _dir) = started(
        r#"
        export function start(ene) {
            ene.tools.register({
                name: "greet",
                run: (args, ctx) => {
                    ene.speak("こんにちは", { character: ctx.companion });
                    try { ene.speak("  "); } catch (error) { return "refused"; }
                    return "spoke";
                },
            });
        }
        "#,
    )
    .await?;
    let cancel = CancellationToken::new();
    let (value, _) = plugin
        .run_tool("plugin.party.greet", json!({}), "ene", &cancel)
        .await?;
    assert_eq!(value, json!("refused"));
    let effect = shown.recv().await.context("effect")?;
    assert!(matches!(&effect.action, Action::Speak(text) if text == "こんにちは"));

    let (effects, receiver) = mpsc::unbounded_channel();
    let (speech, mut heard) = mpsc::channel(4);
    let shown = tokio::spawn(super::show(receiver, None, "assets".into(), speech));
    effects.send(effect)?;
    effects.send(Effect {
        plugin: "party".into(),
        character: None,
        action: Action::Speak("誰に？".into()),
    })?;
    drop(effects);
    shown.await?;
    assert!(matches!(
        heard.recv().await,
        Some(crate::network::Action::Speak(ref companion, ref text))
            if companion == "ene" && text == "こんにちは"
    ));
    assert!(heard.recv().await.is_none());
    Ok(())
}

#[tokio::test]
async fn particles_take_options_and_a_shader_from_the_plugin_folder() -> Result<()> {
    let (plugin, mut shown, dir) = started(
        r#"
        export function start(ene) {
            ene.tools.register({
                name: "sparkle",
                run: () => {
                    const id = ene.scene.emit({ bone: "rightHand", rate: 40, size: [0.05, 0],
                        color: [1, 0.8, 0.2, 1], shader: "spark.wgsl" });
                    ene.scene.set(id, { rate: 0 });
                    const refusals = [
                        () => ene.scene.emit({ shader: "broken.wgsl" }),
                        () => ene.scene.emit({ rate: -1 }),
                        () => ene.scene.emit({ colour: [1, 1, 1, 1] }),
                        () => ene.scene.set(id, { scale: 2 }),
                    ].map((attempt) => { try { attempt(); return false; } catch { return true; } });
                    ene.scene.remove(id);
                    return refusals;
                },
            });
        }
        "#,
    )
    .await?;
    std::fs::write(
        dir.path().join("spark.wgsl"),
        "fn shade(p: Particle) -> vec4f { return p.color * (1.0 - p.age); }",
    )?;
    std::fs::write(
        dir.path().join("broken.wgsl"),
        "fn shade(p: Particle) -> vec4f { return p.colour; }",
    )?;
    let cancel = CancellationToken::new();
    let (value, _) = plugin
        .run_tool("plugin.party.sparkle", json!({}), "ene", &cancel)
        .await?;
    assert_eq!(value, json!([true, true, true, true]));
    let mut next = async || shown.recv().await.context("effect");
    let Action::Emitter {
        id,
        emitter: Some(emitter),
    } = next().await?.action
    else {
        anyhow::bail!("expected an emitter");
    };
    assert_eq!(id, "party/1");
    assert_eq!(emitter.bone.as_deref(), Some("rightHand"));
    assert_eq!(emitter.size, [0.05, 0.]);
    assert_eq!(emitter.color, [[1., 0.8, 0.2, 1.]; 2]);
    assert!(
        emitter
            .shader
            .is_some_and(|shader| shader.contains("1.0 - p.age"))
    );
    assert!(
        matches!(next().await?.action, Action::Emitter { emitter: Some(ref e), .. } if e.rate == 0.)
    );
    assert!(matches!(
        next().await?.action,
        Action::Emitter { emitter: None, .. }
    ));
    Ok(())
}

#[tokio::test]
async fn frame_handlers_run_until_they_unsubscribe() -> Result<()> {
    let (plugin, _shown, _dir) = started(
        r#"
        export function start(ene) {
            let frames = 0, total = 0;
            const stop = ene.on("frame", ({ dt }) => {
                frames += 1;
                total += dt;
                if (frames === 3) stop();
            });
            ene.tools.register({
                name: "count",
                run: () => new Promise((done) => setTimeout(() => done({ frames, total }), 300)),
            });
        }
        "#,
    )
    .await?;
    let cancel = CancellationToken::new();
    let (value, _) = plugin
        .run_tool("plugin.party.count", json!({}), "ene", &cancel)
        .await?;
    assert_eq!(value["frames"], 3);
    let total = value["total"].as_f64().context("total")?;
    assert!(
        (0.05..0.5).contains(&total),
        "two frame steps took {total}s"
    );
    Ok(())
}

#[tokio::test]
async fn plugins_hear_clicks_and_drags() -> Result<()> {
    use crate::overlay::renderer::{AvatarTouch, Gesture};
    let temp = tempfile::tempdir()?;
    let (effects, mut shown) = mpsc::unbounded_channel();
    let catalog = super::Catalog::with_roots(
        temp.path().join("app"),
        temp.path().join("data"),
        super::Preferences::default(),
        effects,
    );
    write_plugin(
        &temp.path().join("app/held"),
        "held",
        r#"
        export function start(ene) {
            ene.on("touch", ({ character, region }) => ene.avatar.expression(region, { character }));
            ene.on("drag", ({ character, active }) =>
                ene.avatar.expression(active ? "surprised" : "relaxed", { character }));
        }
        "#,
    )?;
    catalog.resolve().await;
    let (touches, receiver) = tokio::sync::broadcast::channel(8);
    let forwarding = tokio::spawn(super::forward_touches(catalog.clone(), receiver));
    for gesture in [
        Gesture::Click(Some(ene_vrm_wgpu::TouchRegion::Head)),
        Gesture::Drag(true),
        Gesture::Drag(false),
    ] {
        touches.send(AvatarTouch {
            character: "ene".into(),
            gesture,
        })?;
    }
    drop(touches);
    forwarding.await?;
    let mut faces = Vec::new();
    for _ in 0..3 {
        let effect = tokio::time::timeout(Duration::from_secs(5), shown.recv())
            .await?
            .context("effect")?;
        assert_eq!(effect.character.as_deref(), Some("ene"));
        if let Action::Expression(face) = effect.action {
            faces.extend(face);
        }
    }
    assert_eq!(faces, ["head", "surprised", "relaxed"]);
    Ok(())
}

#[tokio::test]
async fn a_listed_mcp_tool_becomes_a_task_only_capability_of_the_plugin() -> Result<()> {
    let python = if cfg!(windows) { "python" } else { "python3" };
    // Windows ships a `python` stub that only opens the Store, so the fixture
    // runs only where the interpreter actually starts.
    let runs = std::process::Command::new(python)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !runs {
        eprintln!("skipped: the stdio MCP fixture needs {python}");
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let server = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ene-host/tests/fixtures/mcp_echo.py"
    );
    let manifest = |tools: Value| {
        json!({"id": "party", "name": "party", "mcp_servers": {
            "echo": {"command": [python, server], "tools": tools},
            "elsewhere": {"command": ["missing-program"], "when": ["nowhere"], "tools": ["echo"]},
        }})
    };
    std::fs::write(dir.path().join("main.js"), "export function start() {}")?;
    std::fs::write(
        dir.path().join("plugin.json"),
        manifest(json!(["echo"])).to_string(),
    )?;
    let (effects, _shown) = mpsc::unbounded_channel();
    let plugin = ClientPlugin::start(dir.path().to_owned(), effects).await?;
    let capabilities = plugin.capabilities();
    assert_eq!(capabilities.len(), 1);
    let echo = &capabilities[0];
    assert_eq!(echo.name, "plugin.party.echo");
    assert_eq!(echo.group, "plugin.party");
    assert!(echo.immediate && !echo.dialogue && !echo.read_only);
    let cancel = CancellationToken::new();
    let (value, frame) = plugin
        .run_tool("plugin.party.echo", json!({"text": "hi"}), "ene", &cancel)
        .await?;
    assert_eq!(value, json!({"text": "ECHO: hi"}));
    assert!(frame.is_none());
    drop(plugin);

    // A tool the plugin does not list is never offered.
    std::fs::write(
        dir.path().join("plugin.json"),
        manifest(json!(["other"])).to_string(),
    )?;
    let (effects, _shown) = mpsc::unbounded_channel();
    let plugin = ClientPlugin::start(dir.path().to_owned(), effects).await?;
    assert_eq!(plugin.capabilities().len(), 0);
    assert!(!plugin.serves("plugin.party.echo"));
    Ok(())
}
