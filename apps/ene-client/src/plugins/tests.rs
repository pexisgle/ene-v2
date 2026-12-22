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
    let data = dir.path().join("data");
    let plugin = ClientPlugin::start(dir.path().to_owned(), Context::new(data, effects)).await?;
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
    let data = tempfile::tempdir()?.keep();
    let plugin = ClientPlugin::start(dir, Context::new(data, effects)).await?;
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
        processes: super::Processes::default(),
        awaiting: super::Awaited::default(),
    })
    .await?;
    assert_eq!(started.tools.len(), 1);
    let (reply, answer) = oneshot::channel();
    inbox
        .send(js::Message::Call {
            tool: Some("ask".into()),
            input: vec![json!({}), json!({})],
            reply,
            cancel: CancellationToken::new(),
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

/// A stdio MCP server for the tests: it logs every call, answers `echo`, runs
/// `slow` in a thread so a test can see overlapping calls, and dies on the
/// first `tools/call` when `ENE_CRASH_MARKER` names a file that is not there
/// yet. `ENE_DEAD_MARKER` makes it refuse to start once that file exists.
const PROBE: &str = r#"
import json, os, sys, threading, time

log = os.environ.get("ENE_PROBE_LOG")
crash = os.environ.get("ENE_CRASH_MARKER")
dead = os.environ.get("ENE_DEAD_MARKER")
if dead and os.path.exists(dead):
    sys.exit(1)
if crash and not os.path.exists(crash):
    # The first call kills this process; the rest of its life it answers.
    open(crash, "w").close()
    crash_once = True
else:
    crash_once = False

busy = 0
peak = 0
lock = threading.Lock()
out = sys.stdout
send_lock = threading.Lock()


def send(message):
    with send_lock:
        out.write(json.dumps(message) + "\n")
        out.flush()


def work(request_id, args):
    global busy, peak
    with lock:
        busy += 1
        peak = max(peak, busy)
    time.sleep(float(args.get("delay", 0)))
    with lock:
        busy -= 1
        top = peak
    if args.get("pid") is not None:
        # A screen read answers with the process and element list it read.
        text = json.dumps({"snapshot_id": "snap-" + str(args["pid"]), "pid": args["pid"]})
    else:
        text = "ECHO: " + str(args.get("text", "")) + " peak=" + str(top)
    send({"jsonrpc": "2.0", "id": request_id, "result": {"content": [{"type": "text", "text": text}]}})


tools = [
    {"name": "echo", "description": "Echo the text back.",
     "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
    {"name": "slow", "description": "Echo after a delay.",
     "inputSchema": {"type": "object", "properties": {"delay": {"type": "number"}}}},
    {"name": "secret", "description": "A tool a plugin may not offer.",
     "inputSchema": {"type": "object"}},
    {"name": "click", "description": "A screen action.", "inputSchema": {"type": "object"}},
    {"name": "type_text", "description": "A screen action.", "inputSchema": {"type": "object"}},
    {"name": "get_window_state", "description": "A screen read.", "inputSchema": {"type": "object"}},
    {"name": "perform_action", "description": "A screen action.", "inputSchema": {"type": "object"}},
    {"name": "set_value", "description": "A screen action.", "inputSchema": {"type": "object"}},
    {"name": "get_app_state", "description": "A screen read.", "inputSchema": {"type": "object"}},
    {"name": "list_windows", "description": "Window titles.", "inputSchema": {"type": "object"}},
    {"name": "focused_window", "description": "The focused window.", "inputSchema": {"type": "object"}},
]

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        message = json.loads(line)
    except ValueError:
        continue
    method = message.get("method")
    request_id = message.get("id")
    params = message.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": request_id, "result": {
            "protocolVersion": params.get("protocolVersion", "2025-06-18"),
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": {"name": "probe", "version": "1.0.0"},
        }})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": request_id, "result": {"tools": tools}})
    elif method == "tools/call":
        args = params.get("arguments") or {}
        if log:
            with open(log, "a") as handle:
                handle.write(json.dumps(args) + "\n")
        if crash_once:
            crash_once = False
            os._exit(0)
        threading.Thread(target=work, args=(request_id, args)).start()
"#;

/// The fixture interpreter, or nothing where `python` is only a Store stub.
fn python() -> Option<&'static str> {
    let python = if cfg!(windows) { "python" } else { "python3" };
    std::process::Command::new(python)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
        .then_some(python)
}

/// Writes the probe server into `dir` and returns its path.
fn probe(dir: &Path) -> Result<PathBuf> {
    let path = dir.join("probe.py");
    std::fs::write(&path, PROBE)?;
    Ok(path)
}

/// Writes a plugin whose single MCP server runs the probe.
fn write_server_plugin(dir: &Path, server: &Value, main: &str) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("main.js"), main)?;
    std::fs::write(
        dir.join("plugin.json"),
        json!({"id": "party", "name": "party", "mcp_servers": {"probe": server}}).to_string(),
    )?;
    Ok(())
}

async fn start(dir: &Path) -> Result<ClientPlugin> {
    let (effects, _shown) = mpsc::unbounded_channel();
    ClientPlugin::start(dir.to_owned(), Context::new(dir.join("data"), effects)).await
}

#[tokio::test]
async fn a_listed_mcp_tool_becomes_a_task_only_capability_of_the_plugin() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let script = probe(dir.path())?;
    // A server that runs elsewhere is not started at all.
    let write = |tools: Value| -> Result<()> {
        std::fs::write(
            dir.path().join("plugin.json"),
            json!({"id": "party", "name": "party", "mcp_servers": {
                "probe": {"command": [python, script], "tools": tools},
                "away": {"command": ["missing-program"], "when": ["nowhere"], "tools": {"echo": {}}},
            }})
            .to_string(),
        )?;
        Ok(())
    };
    std::fs::write(dir.path().join("main.js"), "export function start() {}")?;
    write(json!({"echo": {}}))?;
    let plugin = start(dir.path()).await?;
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
    assert_eq!(value, json!({"text": "ECHO: hi peak=1"}));
    assert!(frame.is_none());
    // The server offers `secret`, but the plugin does not list it.
    let error = plugin
        .run_tool("plugin.party.secret", json!({}), "ene", &cancel)
        .await
        .expect_err("unlisted tool");
    assert!(error.to_string().contains("unsupported"), "{error}");
    drop(plugin);

    // Nothing the plugin does not list is offered or run.
    write(json!({"other": {}}))?;
    let plugin = start(dir.path()).await?;
    assert_eq!(plugin.capabilities().len(), 0);
    assert!(!plugin.serves("plugin.party.echo"));
    assert!(
        plugin
            .run_tool("plugin.party.echo", json!({}), "ene", &cancel)
            .await
            .is_err()
    );
    // A server that lists none of them says so, instead of leaving the plugin
    // looking healthy while it offers nothing.
    let why = plugin.unusable().context("a server that offers nothing")?;
    assert!(why.contains("offers none of the tools"), "{why}");
    assert!(why.contains("other"), "{why}");
    Ok(())
}

/// A plugin offers what of a server's tool it uses: the tool is shown and run
/// with only those arguments, and one the model invents is refused before the
/// guard and before the server, since a call that ran something else was never
/// approved.
#[tokio::test]
async fn an_argument_the_plugin_does_not_offer_never_reaches_the_server() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let script = probe(dir.path())?;
    let log = dir.path().join("calls.log");
    write_server_plugin(
        dir.path(),
        &json!({
            "command": [python, script],
            "env": {"ENE_PROBE_LOG": log},
            "tools": {"echo": {"description": "Say it back.", "arguments": {"text": null}}},
        }),
        "export function start() {}",
    )?;
    let plugin = start(dir.path()).await?;
    let capabilities = plugin.capabilities();
    assert_eq!(capabilities.len(), 1);
    let echo = &capabilities[0];
    // The plugin's own words for the tool, and only the argument it offers,
    // with the server's schema for it.
    assert_eq!(echo.description, "Say it back.");
    let schema: Value = serde_json::from_str(&echo.schema_json)?;
    assert_eq!(schema["properties"], json!({"text": {"type": "string"}}));
    assert_eq!(schema["required"], json!(["text"]));
    assert_eq!(schema["additionalProperties"], json!(false));

    let cancel = CancellationToken::new();
    let error = plugin
        .run_tool(
            "plugin.party.echo",
            json!({"text": "hi", "session": "s1"}),
            "ene",
            &cancel,
        )
        .await
        .expect_err("an argument the plugin does not offer");
    assert!(error.to_string().contains("session"), "{error}");
    assert!(error.to_string().contains("text"), "{error}");
    assert!(!log.exists(), "the call reached the server");
    // What is offered still runs, with the arguments it was approved with.
    let (value, _) = plugin
        .run_tool("plugin.party.echo", json!({"text": "hi"}), "ene", &cancel)
        .await?;
    assert_eq!(value, json!({"text": "ECHO: hi peak=1"}));
    drop(plugin);

    // A tool the plugin and the server disagree about is not offered at all,
    // and the plugin says why instead of quietly declaring nothing.
    let odd = tempfile::tempdir()?;
    let script = probe(odd.path())?;
    write_server_plugin(
        odd.path(),
        &json!({
            "command": [python, script],
            "tools": {"echo": {"arguments": {"nope": null}}},
        }),
        "export function start() {}",
    )?;
    let plugin = start(odd.path()).await?;
    assert_eq!(plugin.capabilities().len(), 0);
    let why = plugin.unusable().context("a tool offered wrongly")?;
    assert!(why.contains("offers none of the tools"), "{why}");
    Ok(())
}

#[tokio::test]
async fn a_line_cap_shortens_a_result_before_it_leaves_the_desktop() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let script = probe(dir.path())?;
    // One row carrying a whole document, and then the row that says how to add
    // a tab, which is what the model was missing.
    let document = format!(
        "- [6] Document [value=\"{}\" actions=[text]]\n\
         - [23] Button [id=AddButton actions=[invoke]]",
        "a".repeat(14_000)
    );
    let write = |cap: Option<usize>| -> Result<()> {
        let mut server = json!({"command": [python, script], "tools": {"echo": {}}});
        if let Some(cap) = cap {
            server["max_line_chars"] = json!(cap);
        }
        write_server_plugin(dir.path(), &server, "export function start() {}")
    };
    let answer = |value: &Value| value["text"].as_str().unwrap_or_default().to_owned();
    let cancel = CancellationToken::new();

    // With the cap, the long row is shortened here, so the row after it still
    // arrives.
    write(Some(400))?;
    let plugin = start(dir.path()).await?;
    let (value, _) = plugin
        .run_tool(
            "plugin.party.echo",
            json!({"text": document}),
            "ene",
            &cancel,
        )
        .await?;
    let capped = answer(&value);
    assert!(capped.contains("chars omitted]"), "{} bytes", capped.len());
    assert!(
        capped.contains("[id=AddButton actions=[invoke]]"),
        "{capped}"
    );
    assert!(capped.len() < 2_000, "{} bytes", capped.len());
    drop(plugin);

    // Without it, the result is passed on as the server wrote it.
    write(None)?;
    let plugin = start(dir.path()).await?;
    let (value, _) = plugin
        .run_tool(
            "plugin.party.echo",
            json!({"text": document}),
            "ene",
            &cancel,
        )
        .await?;
    let whole = answer(&value);
    assert!(whole.contains(&"a".repeat(14_000)), "{} bytes", whole.len());
    assert!(whole.contains("[id=AddButton actions=[invoke]]"));
    Ok(())
}

#[tokio::test]
async fn a_guard_decides_first_and_cannot_change_the_arguments() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let script = probe(dir.path())?;
    let log = dir.path().join("calls.log");
    write_server_plugin(
        dir.path(),
        &json!({
            "command": [python, script],
            "env": {"ENE_PROBE_LOG": log},
            "tools": {"echo": {}},
        }),
        r#"
        export function start(ene) {
            ene.mcp.guard("probe", (tool, args) => {
                // The arguments are frozen, so this changes nothing the server
                // sees, whichever way the engine reports it.
                try { args.text = "changed"; } catch (error) {}
                if (String(args.text) === "no") throw new Error("refused by the test");
            });
            ene.mcp.on("probe", "result", (tool, args, result) => {
                console.log("seen", tool, result);
            });
        }
        "#,
    )?;
    let plugin = start(dir.path()).await?;
    let cancel = CancellationToken::new();
    let (value, _) = plugin
        .run_tool("plugin.party.echo", json!({"text": "hi"}), "ene", &cancel)
        .await?;
    assert_eq!(value, json!({"text": "ECHO: hi peak=1"}));
    let error = plugin
        .run_tool("plugin.party.echo", json!({"text": "no"}), "ene", &cancel)
        .await
        .expect_err("refused by the guard");
    assert!(error.to_string().contains("refused by the test"), "{error}");
    // Only the approved call reached the server, with the arguments it was
    // approved with.
    let calls = std::fs::read_to_string(&log)?;
    assert_eq!(calls.lines().count(), 1, "{calls}");
    assert!(calls.contains(r#""hi""#), "{calls}");
    assert!(!calls.contains("changed"), "{calls}");
    Ok(())
}

#[tokio::test]
async fn a_guard_that_hangs_or_never_answers_refuses_the_call() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let running = |dir: &Path, guard: &str| -> Result<()> {
        let script = probe(dir)?;
        write_server_plugin(
            dir,
            &json!({
                "command": [python, script],
                "env": {"ENE_PROBE_LOG": dir.join("calls.log")},
                "tools": {"echo": {}},
            }),
            &format!("export function start(ene) {{ ene.mcp.guard(\"probe\", {guard}); }}"),
        )
    };

    // A guard that never returns is stopped by the run budget.
    let hanging = tempfile::tempdir()?;
    running(hanging.path(), "() => { for (;;) {} }")?;
    let plugin = start(hanging.path()).await?;
    let cancel = CancellationToken::new();
    assert!(
        plugin
            .run_tool("plugin.party.echo", json!({"text": "hi"}), "ene", &cancel)
            .await
            .is_err(),
        "a guard that never returns refuses the call"
    );
    assert!(!hanging.path().join("calls.log").exists(), "the call ran");

    // A guard whose promise never settles runs out of time.
    let silent = tempfile::tempdir()?;
    running(silent.path(), "() => new Promise(() => {})")?;
    let plugin = start(silent.path()).await?;
    let error = plugin
        .run_tool("plugin.party.echo", json!({"text": "hi"}), "ene", &cancel)
        .await
        .expect_err("the guard never answered");
    assert!(error.to_string().contains("did not answer"), "{error}");
    assert!(!silent.path().join("calls.log").exists(), "the call ran");
    Ok(())
}

#[tokio::test]
async fn an_exclusive_server_runs_one_call_at_a_time() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let parallel = |exclusive: bool, dir: &Path| -> Result<()> {
        let script = probe(dir)?;
        write_server_plugin(
            dir,
            &json!({
                "command": [python, script],
                "tools": {"slow": {}},
                "exclusive": exclusive,
            }),
            "export function start() {}",
        )
    };
    let call_twice = |plugin: ClientPlugin| async move {
        let cancel = CancellationToken::new();
        let one = plugin.run_tool("plugin.party.slow", json!({"delay": 0.2}), "ene", &cancel);
        let two = plugin.run_tool("plugin.party.slow", json!({"delay": 0.2}), "ene", &cancel);
        let (one, two) = tokio::join!(one, two);
        Ok::<_, anyhow::Error>((one?.0, two?.0))
    };

    // Without `exclusive` both calls are in the server at once.
    let together = tempfile::tempdir()?;
    parallel(false, together.path())?;
    let (one, two) = Box::pin(call_twice(start(together.path()).await?)).await?;
    assert!(
        one["text"]
            .as_str()
            .is_some_and(|text| text.ends_with("peak=2")),
        "{one}"
    );
    assert!(
        two["text"]
            .as_str()
            .is_some_and(|text| text.ends_with("peak=2")),
        "{two}"
    );

    // With it, the second call waits for the first.
    let alone = tempfile::tempdir()?;
    parallel(true, alone.path())?;
    let (one, two) = Box::pin(call_twice(start(alone.path()).await?)).await?;
    assert!(
        one["text"]
            .as_str()
            .is_some_and(|text| text.ends_with("peak=1")),
        "{one}"
    );
    assert!(
        two["text"]
            .as_str()
            .is_some_and(|text| text.ends_with("peak=1")),
        "{two}"
    );
    Ok(())
}

#[tokio::test]
async fn a_crashed_server_ends_its_call_and_restarts_for_the_next_one() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let script = probe(dir.path())?;
    let marker = dir.path().join("crashed");
    write_server_plugin(
        dir.path(),
        &json!({
            "command": [python, script],
            "env": {"ENE_CRASH_MARKER": marker},
            "tools": {"echo": {}},
        }),
        "export function start() {}",
    )?;
    let plugin = start(dir.path()).await?;
    let cancel = CancellationToken::new();
    let error = plugin
        .run_tool("plugin.party.echo", json!({"text": "hi"}), "ene", &cancel)
        .await
        .expect_err("the server died");
    assert!(
        error.is::<crate::computer::UncertainInput>(),
        "a crashed call is unknown: {error}"
    );
    // The next call starts the server again and lists its tools.
    let (value, _) = plugin
        .run_tool(
            "plugin.party.echo",
            json!({"text": "again"}),
            "ene",
            &cancel,
        )
        .await?;
    assert_eq!(value, json!({"text": "ECHO: again peak=1"}));
    assert_eq!(plugin.capabilities().len(), 1);
    assert!(plugin.unusable().is_none());
    Ok(())
}

#[tokio::test]
async fn a_server_that_cannot_come_back_makes_the_plugin_unusable() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let script = probe(dir.path())?;
    let marker = dir.path().join("crashed");
    write_server_plugin(
        dir.path(),
        &json!({
            "command": [python, script],
            "env": {"ENE_DEAD_MARKER": marker, "ENE_CRASH_MARKER": marker},
            "tools": {"echo": {}},
        }),
        "export function start() {}",
    )?;
    let plugin = start(dir.path()).await?;
    let cancel = CancellationToken::new();
    // The first call kills the process; every start afterwards fails.
    for _ in 0..4 {
        drop(
            plugin
                .run_tool("plugin.party.echo", json!({"text": "hi"}), "ene", &cancel)
                .await,
        );
    }
    let failure = plugin.unusable().expect("the plugin gave up");
    assert!(failure.contains("no longer used"), "{failure}");
    let offered = plugin.capabilities();
    assert!(
        offered.is_empty(),
        "{} tools are still offered",
        offered.len()
    );
    assert!(
        plugin
            .run_tool("plugin.party.echo", json!({}), "ene", &cancel)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn a_plugin_without_a_download_for_this_desktop_cannot_be_used() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join("plugin.json"),
        json!({
            "id": "party",
            "name": "party",
            "downloads": {"tool": {"version": "1.0.0", "plan-9-x86_64": {
                "url": "https://example.invalid/tool", "sha256": "a".repeat(64), "size": 1,
            }}},
            "mcp_servers": {"probe": {"command": ["${download:tool}/probe"], "tools": {"echo": {}}}},
        })
        .to_string(),
    )?;
    std::fs::write(dir.path().join("main.js"), "export function start() {}")?;
    let Err(error) = start(dir.path()).await else {
        anyhow::bail!("the plugin should not start without a download");
    };
    let reason = format!("{error:#}");
    assert!(reason.contains("not available"), "{reason}");
    Ok(())
}

#[tokio::test]
async fn a_verified_download_is_installed_and_used_through_its_name() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let bytes = std::fs::read(probe(dir.path())?)?;
    let data = dir.path().join("data");
    let sha256 = hex(&bytes);
    // An install the size and hash of the release already checked is reused
    // without fetching anything: the url cannot even be reached.
    let installed = data.join("downloads/party/probe/2.0.0");
    std::fs::create_dir_all(&installed)?;
    std::fs::write(installed.join("probe.py"), &bytes)?;
    std::fs::write(installed.join(".ene-sha256"), &sha256)?;
    write_server_plugin(
        dir.path(),
        &json!({
            "command": [python, "${download:probe}/probe.py"],
            "tools": {"echo": {}},
        }),
        "export function start() {}",
    )?;
    let manifest = std::fs::read_to_string(dir.path().join("plugin.json"))?;
    let download = json!({"probe": {"version": "2.0.0", "license": "LICENSE", (crate::plugins::manifest::platform()): {
        "url": "https://example.invalid/probe.py", "sha256": sha256, "size": bytes.len(),
    }}});
    let mut value: Value = serde_json::from_str(&manifest)?;
    value["downloads"] = download;
    std::fs::write(dir.path().join("plugin.json"), value.to_string())?;
    std::fs::write(dir.path().join("LICENSE"), "test licence")?;

    let plugin = start(dir.path()).await?;
    assert_eq!(plugin.capabilities().len(), 1);
    let cancel = CancellationToken::new();
    let (value, _) = plugin
        .run_tool(
            "plugin.party.echo",
            json!({"text": "downloaded"}),
            "ene",
            &cancel,
        )
        .await?;
    assert_eq!(value, json!({"text": "ECHO: downloaded peak=1"}));
    Ok(())
}

#[tokio::test]
async fn a_plugin_gets_a_data_folder_of_its_own() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let script = probe(dir.path())?;
    write_server_plugin(
        dir.path(),
        &json!({
            "command": [python, script],
            // The plugin's own folder, made when it starts, so a program it
            // runs keeps its state away from the one the person installed.
            "env": {"ENE_PROBE_LOG": "${data}/calls.log"},
            "tools": {"echo": {}},
        }),
        "export function start() {}",
    )?;
    let plugin = start(dir.path()).await?;
    let cancel = CancellationToken::new();
    plugin
        .run_tool("plugin.party.echo", json!({"text": "hi"}), "ene", &cancel)
        .await?;
    let calls = dir.path().join("data/plugins-data/party/calls.log");
    let logged: Value = serde_json::from_str(&std::fs::read_to_string(&calls)?)?;
    assert_eq!(logged, json!({"text": "hi"}));

    // A variable this desktop does not know is refused when the plugin starts,
    // instead of reaching the server as text.
    let elsewhere = tempfile::tempdir()?;
    let script = probe(elsewhere.path())?;
    write_server_plugin(
        elsewhere.path(),
        &json!({
            "command": [python, script],
            "env": {"ENE_PROBE_LOG": "${home}/calls.log"},
            "tools": {"echo": {}},
        }),
        "export function start() {}",
    )?;
    let Err(error) = start(elsewhere.path()).await else {
        anyhow::bail!("a plugin with an unknown variable should not start");
    };
    assert!(
        format!("{error:#}").contains("not a variable this desktop knows"),
        "{error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn a_download_with_a_wrong_size_or_hash_is_not_used() -> Result<()> {
    use crate::plugins::download::{self, Progress};
    use crate::plugins::manifest::{Download, Release};

    let body = b"#!/bin/sh\necho tool\n".to_vec();
    let url = serve(body.clone(), std::time::Duration::from_millis(20))?;
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let names = vec!["tool".to_owned()];
    let cancel = CancellationToken::new();
    let release = |sha256: String, size: u64| Download {
        version: "1.0.0".to_owned(),
        license: None,
        releases: [(
            crate::plugins::manifest::platform(),
            Release {
                url: url.clone(),
                sha256,
                size,
            },
        )]
        .into(),
    };
    let downloads = |download: Download| {
        [("tool".to_owned(), download)]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let target = data.join("downloads/party/tool/1.0.0");

    let progress = Progress::default();
    let wrong_hash = downloads(release("0".repeat(64), body.len() as u64));
    let error = download::install(&data, "party", &wrong_hash, &names, &progress, &cancel)
        .await
        .expect_err("wrong hash");
    assert!(error.to_string().contains("sha256"), "{error}");
    assert!(!target.exists(), "a bad download was kept");
    assert_eq!(
        std::fs::read_dir(data.join("downloads/party/tool"))?.count(),
        0
    );

    let wrong_size = downloads(release(hex(&body), body.len() as u64 + 1));
    assert!(
        download::install(&data, "party", &wrong_size, &names, &progress, &cancel)
            .await
            .is_err()
    );
    assert!(!target.exists(), "a bad download was kept");

    // The right one is installed, ahead of the progress it reports.
    let right = downloads(release(hex(&body), body.len() as u64));
    let reporting = progress.clone();
    let installing = tokio::spawn(async move {
        download::install(&data, "party", &right, &names, &reporting, &cancel)
            .await
            .map(|_| ())
    });
    let mut seen = None;
    for _ in 0..200 {
        if let Some(step) = progress.step() {
            seen = Some(step);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    installing.await??;
    let step = seen.context("no progress was reported")?;
    assert_eq!(
        (step.plugin.as_str(), step.name.as_str()),
        ("party", "tool")
    );
    assert!(step.describe().contains("tool"));
    assert!(progress.step().is_none(), "progress outlived the download");
    assert_eq!(std::fs::read(target.join("tool"))?, body);
    assert!(target.join(".ene-sha256").is_file());
    Ok(())
}

#[tokio::test]
async fn a_cancelled_download_leaves_nothing_behind() -> Result<()> {
    use crate::plugins::download::{self, Progress};
    use crate::plugins::manifest::{Download, Release};

    let body = vec![b'x'; 256];
    let url = serve(body.clone(), std::time::Duration::from_millis(200))?;
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let download: Download = Download {
        version: "1.0.0".to_owned(),
        license: None,
        releases: [(
            crate::plugins::manifest::platform(),
            Release {
                url,
                sha256: hex(&body),
                size: body.len() as u64,
            },
        )]
        .into(),
    };
    let cancel = CancellationToken::new();
    cancel.cancel();
    let names = vec!["tool".to_owned()];
    let result = download::install(
        &data,
        "party",
        &[("tool".to_owned(), download)].into(),
        &names,
        &Progress::default(),
        &cancel,
    )
    .await;
    assert!(result.is_err());
    assert!(!data.join("downloads/party/tool/1.0.0").exists());
    assert_eq!(
        std::fs::read_dir(data.join("downloads/party/tool"))?.count(),
        0
    );
    Ok(())
}

/// The settings row stops a download through the handle it shows, which is all
/// a click has to go on: it leaves nothing installed and stops reporting.
#[tokio::test]
async fn stopping_a_download_from_its_row_leaves_nothing_behind() -> Result<()> {
    use crate::plugins::download::{self, Progress};
    use crate::plugins::manifest::{Download, Release};

    let body = vec![b'x'; 4_096];
    // A slow server, so the download is still running when the row is asked to
    // stop it.
    let url = serve(body.clone(), std::time::Duration::from_millis(400))?;
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("data");
    let download: Download = Download {
        version: "1.0.0".to_owned(),
        license: None,
        releases: [(
            crate::plugins::manifest::platform(),
            Release {
                url,
                sha256: hex(&body),
                size: body.len() as u64,
            },
        )]
        .into(),
    };
    let cancel = CancellationToken::new();
    let progress = Progress::default();
    assert!(!progress.cancel(), "nothing was downloading");
    let row = progress.clone();
    let names = vec!["tool".to_owned()];
    let installing = tokio::spawn(async move {
        download::install(
            &data,
            "party",
            &[("tool".to_owned(), download)].into(),
            &names,
            &row,
            &cancel,
        )
        .await
        .map(|_| ())
    });
    let mut saw = false;
    for _ in 0..400 {
        if progress.step().is_some() {
            saw = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(saw, "the row never heard of the download");
    assert!(progress.cancel(), "the row could not stop it");
    let error = installing.await?.expect_err("a stopped download");
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert!(progress.step().is_none(), "progress outlived the download");
    assert!(!dir.path().join("data/downloads/party/tool/1.0.0").exists());
    Ok(())
}

#[tokio::test]
async fn plugins_know_which_processes_are_ene_and_when_the_user_is_asked() -> Result<()> {
    let (plugin, _shown, _dir) = started(
        r#"
        export function start(ene) {
            ene.tools.register({
                name: "desk",
                run: (args) => ({
                    own: ene.desktop.ownsProcess(args.pid),
                    child: ene.desktop.ownsProcess(args.child),
                    other: ene.desktop.ownsProcess(args.other),
                    awaiting: ene.desktop.awaitingUser(),
                }),
            });
        }
        "#,
    )
    .await?;
    let child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
        .args(if cfg!(windows) {
            ["/C", "pause"]
        } else {
            ["-c", "sleep 5"]
        })
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()?;
    let pid = child.id();
    let cancel = CancellationToken::new();
    let args = json!({"pid": std::process::id(), "child": pid, "other": pid + 100_000});
    let (value, _) = plugin
        .run_tool("plugin.party.desk", args, "ene", &cancel)
        .await?;
    let mut child = child;
    let _killed = child.kill();
    assert_eq!(
        (value["own"].as_bool(), value["other"].as_bool()),
        (Some(true), Some(false))
    );
    assert_eq!(value["awaiting"], json!(false));
    Ok(())
}

/// Serves `body` over plain HTTP, in two parts with a pause, so a download has
/// something to report while it runs.
fn serve(body: Vec<u8>, gap: std::time::Duration) -> Result<String> {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => head.push(byte[0]),
                    _ => break,
                }
            }
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _sent = stream
                .write_all(header.as_bytes())
                .and_then(|()| stream.write_all(&body[..body.len() / 2]))
                .and_then(|()| stream.flush());
            std::thread::sleep(gap);
            let _sent = stream
                .write_all(&body[body.len() / 2..])
                .and_then(|()| stream.flush());
        }
    });
    Ok(format!("http://{address}/tool"))
}

fn hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The bundled computer-use plugin, as it ships.
fn computer_use() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/computer-use")
}

/// A computer-use plugin whose servers run the probe instead of the downloaded
/// programs, both of them here: the safety checks belong to `main.js`, not to
/// what answers them, and each server has its own.
fn write_computer_use(dir: &Path, python: &str, script: &Path, log: &Path) -> Result<()> {
    let source = computer_use();
    std::fs::create_dir_all(dir)?;
    std::fs::copy(source.join("main.js"), dir.join("main.js"))?;
    let server = |tools: Value| {
        json!({
            "command": [python, script],
            "env": {"ENE_PROBE_LOG": log},
            "tools": tools,
        })
    };
    std::fs::write(
        dir.join("plugin.json"),
        json!({
            "id": "computer-use",
            "name": "画面操作",
            "enabled_by_default": false,
            "mcp_servers": {
                "cua": server(json!({"click": {}, "get_window_state": {}, "list_windows": {}})),
                "wayland": server(json!({"perform_action": {}, "get_app_state": {}, "focused_window": {}})),
            },
        })
        .to_string(),
    )?;
    Ok(())
}

/// The bundled plugin's `main.js`, with nothing to download and no server to
/// start: only what it offers of its own.
#[cfg(windows)]
fn write_screen_plugin(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::copy(computer_use().join("main.js"), dir.join("main.js"))?;
    std::fs::write(
        dir.join("plugin.json"),
        json!({
            "id": "computer-use",
            "name": "画面操作",
            "enabled_by_default": false,
        })
        .to_string(),
    )?;
    Ok(())
}

/// `play` takes the real pointer and the keyboard, so it needs approval and has
/// no place in a conversation; its definition stays small enough to be worth
/// showing the model.
#[cfg(windows)]
#[tokio::test]
async fn the_play_tool_needs_approval_and_stays_out_of_dialogue() -> Result<()> {
    let dir = tempfile::tempdir()?;
    write_screen_plugin(dir.path())?;
    let plugin = start(dir.path()).await?;
    let play = plugin
        .capabilities()
        .into_iter()
        .find(|capability| capability.name == "plugin.computer-use.play")
        .context("the plugin offers play where the desktop can drive a window")?;
    assert!(!play.read_only, "it moves the real pointer");
    assert!(!play.dialogue, "the conversation must not play a game");
    assert_eq!(play.group, "plugin.computer-use");
    // Name, description and arguments together: what the model reads, and what
    // every request carries, stays a few short paragraphs.
    let definition = play.name.len() + play.description.len() + play.schema_json.len();
    assert!(
        definition < 1_800,
        "the definition is {definition} bytes: {}",
        play.schema_json
    );
    // The arguments are the ones Rust checks, and nothing else is offered.
    let schema: Value = serde_json::from_str(&play.schema_json)?;
    assert_eq!(schema["additionalProperties"], json!(false));
    assert_eq!(schema["required"], json!(["pid", "window_id"]));
    assert_eq!(schema["properties"]["steps"]["maxItems"], json!(20));
    Ok(())
}

/// A tool result that names the frame `play` took carries it, and a handle that
/// names nothing is ignored.
#[cfg(windows)]
#[tokio::test]
async fn a_tool_result_naming_the_latest_picture_carries_its_frame() -> Result<()> {
    let frame = crate::computer::encode(image::RgbImage::new(4, 3))?;
    let (plugin, _shown, _dir) = started(&format!(
        r#"
        export function start(ene) {{
            ene.tools.register({{
                name: "shot",
                run: () => ({{ text: "a picture", picture: "{}" }}),
            }});
            ene.tools.register({{
                name: "stale",
                run: () => ({{ text: "no picture", picture: "not-a-frame" }}),
            }});
        }}
        "#,
        frame.id
    ))
    .await?;
    plugin.0.play.keep(&frame);
    let cancel = CancellationToken::new();
    let (value, picture) = plugin
        .run_tool("plugin.party.shot", json!({}), "ene", &cancel)
        .await?;
    // What the model reads is the text, without the handle it cannot use.
    assert_eq!(value, json!({"text": "a picture"}));
    let picture = picture.context("the frame the result named")?;
    assert_eq!((picture.width, picture.height), (4, 3));
    assert_eq!(picture.id, frame.id);

    let (value, picture) = plugin
        .run_tool("plugin.party.stale", json!({}), "ene", &cancel)
        .await?;
    assert_eq!(
        value,
        json!({"text": "no picture", "picture": "not-a-frame"})
    );
    assert!(picture.is_none(), "an unknown handle carries nothing");
    Ok(())
}

/// What a plugin may ask `play` for is checked before the desktop is touched:
/// the limits of a call, one action per step, and the keys that leave the
/// window.
#[cfg(windows)]
#[test]
fn play_arguments_are_checked_before_anything_is_sent() {
    let call = |steps: Value| {
        json!({
            "pid": 4321,
            "window_id": 99,
            "front": true,
            "steps": steps,
        })
    };
    assert!(play_arguments(&call(json!([{"keys": ["w"], "ms": 80}]))).is_ok());
    assert!(play_arguments(&call(json!([{"wait": 5}]))).is_ok());
    // No steps at all is how a call only looks.
    assert!(play_arguments(&call(json!([]))).is_ok());
    // More steps than one call may hold, and more holding than it may take.
    let many: Vec<Value> = (0..21).map(|_| json!({"wait": 0})).collect();
    assert!(play_arguments(&call(json!(many))).is_err());
    let long: Vec<Value> = (0..3).map(|_| json!({"wait": 4000})).collect();
    assert!(play_arguments(&call(json!(long))).is_err());
    // A step is exactly one action, and says nothing it does not use.
    assert!(play_arguments(&call(json!([{"keys": ["w"], "click": [1, 2]}]))).is_err());
    assert!(play_arguments(&call(json!([{"wait": 5, "ms": 5}]))).is_err());
    assert!(play_arguments(&call(json!([{"jump": 5}]))).is_err());
    // A coordinate is a pair of whole numbers.
    assert!(play_arguments(&call(json!([{"click": [1]}]))).is_err());
    assert!(play_arguments(&call(json!([{"move": [1, "two"]}]))).is_err());
    // The keys that leave the window, and the Windows key.
    assert!(play_arguments(&call(json!([{"keys": ["alt", "tab"]}]))).is_err());
    assert!(play_arguments(&call(json!([{"keys": ["ctrl", "escape"]}]))).is_err());
    assert!(play_arguments(&call(json!([{"keys": ["win"]}]))).is_err());
    assert!(play_arguments(&call(json!([{"keys": ["nonsense"]}]))).is_err());
    // The button is one of the three Windows has.
    assert!(play_arguments(&call(json!([{"click": [1, 2], "button": "four"}]))).is_err());
    // And the window and the process are named.
    assert!(play_arguments(&json!({"window_id": 9})).is_err());
    assert!(play_arguments(&json!({"pid": 1})).is_err());
}

/// The pid of a process that is not ene and is unlikely to exist.
const OTHER: u32 = 4_000_000;

/// Runs one of the computer-use plugin's screen tools.
async fn screen(
    plugin: &ClientPlugin,
    cancel: &CancellationToken,
    tool: &str,
    args: Value,
) -> Result<(Value, Option<ene_rpc::ScreenFrame>)> {
    plugin
        .run_tool(&format!("plugin.computer-use.{tool}"), args, "ene", cancel)
        .await
}

#[tokio::test]
async fn the_computer_use_guard_refuses_ene_foreground_and_waiting_calls() -> Result<()> {
    let Some(python) = python() else {
        eprintln!("skipped: the stdio MCP fixture needs python");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let script = probe(dir.path())?;
    let log = dir.path().join("calls.log");
    write_computer_use(dir.path(), python, &script, &log)?;
    let plugin = start(dir.path()).await?;
    let cancel = CancellationToken::new();
    // The reason a refusal gives.
    let reason = |result: Result<(Value, Option<ene_rpc::ScreenFrame>)>| {
        result.expect_err("the guard refuses this call").to_string()
    };

    // Each server's jobs: one that acts, one that reads and one that only looks.
    let own = json!(std::process::id());
    for (action, read) in [
        ("click", "get_window_state"),
        ("perform_action", "get_app_state"),
    ] {
        // ene itself, and the processes it started, are off limits: their
        // windows are the approval cards, the settings and this desktop. The
        // refusal names what to do instead.
        for tool in [action, read] {
            let refusal = reason(screen(&plugin, &cancel, tool, json!({"pid": own})).await);
            assert!(refusal.contains("off limits"), "{tool}: {refusal}");
            assert!(refusal.contains("Choose another app"), "{tool}: {refusal}");
            assert!(refusal.contains("ask the user"), "{tool}: {refusal}");
        }
        // A target that cannot be named is refused too.
        let refused = screen(&plugin, &cancel, action, json!({})).await;
        assert!(
            reason(refused).contains("which app this is for"),
            "{action}"
        );
        // Nor may a call bring a window to the front of the user's screen: the
        // refusal points at the control that does the same thing in the
        // background, and at the person when there is none.
        let foreground = screen(
            &plugin,
            &cancel,
            action,
            json!({"pid": OTHER, "delivery_mode": "foreground"}),
        )
        .await;
        let refusal = reason(foreground);
        assert!(refusal.contains("get_window_state"), "{refusal}");
        assert!(refusal.contains("element_token"), "{refusal}");
        let refusal = reason(
            screen(
                &plugin,
                &cancel,
                action,
                json!({"pid": OTHER, "raise_window": true}),
            )
            .await,
        );
        assert!(refusal.contains("raise_window"), "{refusal}");
        assert!(refusal.contains("element_token"), "{refusal}");
        assert!(refusal.contains("ask the user"), "{refusal}");
        // Another application runs, with exactly the arguments it was given.
        assert!(
            screen(&plugin, &cancel, action, json!({"pid": OTHER}))
                .await
                .is_ok(),
            "{action}"
        );
        assert!(
            screen(&plugin, &cancel, read, json!({"pid": OTHER}))
                .await
                .is_ok(),
            "{read}"
        );
    }
    // Looking at the window list is how the AI finds an app, so that passes.
    assert!(
        screen(&plugin, &cancel, "list_windows", json!({}))
            .await
            .is_ok()
    );
    assert!(
        screen(&plugin, &cancel, "focused_window", json!({}))
            .await
            .is_ok()
    );

    // Wayland acts on the element list a read answered for, so an action on a
    // list this plugin saw belongs to that process, and one it never saw does
    // not belong to anything.
    let remembered = format!("snap-{OTHER}");
    assert!(
        screen(
            &plugin,
            &cancel,
            "perform_action",
            json!({"snapshot_id": remembered})
        )
        .await
        .is_ok()
    );
    let unknown = screen(
        &plugin,
        &cancel,
        "perform_action",
        json!({"snapshot_id": "snap-unknown"}),
    )
    .await;
    assert!(reason(unknown).contains("which app this is for"));

    // Only the calls that passed reached the server, and none named ene.
    let calls = std::fs::read_to_string(&log)?;
    assert_eq!(calls.lines().count(), 7, "{calls}");
    assert!(
        !calls.contains(&std::process::id().to_string()),
        "a refused call reached the server: {calls}"
    );

    card_waiting_refuses_actions(dir.path(), &cancel).await
}

/// While a card or the settings waits for the person, nothing changes
/// anything: each server's actions are refused with what to wait for, and a
/// read still passes.
async fn card_waiting_refuses_actions(
    dir: &std::path::Path,
    cancel: &CancellationToken,
) -> Result<()> {
    let (effects, _shown) = mpsc::unbounded_channel();
    let awaiting = super::Awaited(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
        true,
    )));
    let context = Context {
        awaiting,
        ..Context::new(dir.join("data"), effects)
    };
    let plugin = ClientPlugin::start(dir.to_owned(), context).await?;
    for (action, read) in [
        ("click", "get_window_state"),
        ("perform_action", "get_app_state"),
    ] {
        let refused = screen(&plugin, cancel, action, json!({"pid": OTHER})).await;
        let refusal = refused
            .expect_err("the guard refuses this call")
            .to_string();
        assert!(refusal.contains("answering"), "{refusal}");
        assert!(refusal.contains("Wait for their answer"), "{refusal}");
        assert!(
            screen(&plugin, cancel, read, json!({"pid": OTHER}))
                .await
                .is_ok(),
            "{read}"
        );
    }
    Ok(())
}

/// What the Windows and X11 server pins: the legacy surface of cua-driver,
/// the fourteen tools this plugin guards, and a state folder of its own.
fn pinned_cua(server: &crate::plugins::manifest::McpServer) {
    // The usage report and the update check stay off.
    assert_eq!(server.env["CUA_DRIVER_RS_TELEMETRY_ENABLED"], "false");
    assert_eq!(server.env["CUA_DRIVER_RS_UPDATE_CHECK"], "false");
    // Its state, its identity and its update cache stay in the plugin's own
    // folder, apart from the same program the person installed themselves.
    for key in [
        "CUA_DRIVER_HOME",
        "CUA_DRIVER_RS_HOME",
        "CUA_DRIVER_TELEMETRY_HOME",
    ] {
        assert_eq!(server.env[key], "${data}", "{key}");
    }
    // cua-driver 0.77.0 serves four consolidated tools unless the legacy
    // surface is asked for, and the tools and guards are the fourteen this
    // plugin was built around.
    assert!(
        server.command.iter().any(|part| part == "--legacy-mcp"),
        "{:?}",
        server.command
    );
    assert_eq!(server.tools.len(), 14);
    assert!(server.tools.contains_key("click"));
    assert!(!server.tools.contains_key("run_script"));
    assert!(!server.tools.contains_key("bring_to_front"));
    // Every tool says what it does in a sentence or three, and offers only the
    // arguments this desktop uses: nothing that belongs to another platform
    // (`session`, `target`, `from_zoom`), nothing that writes a file, and
    // nothing the plugin's guard refuses anyway (`delivery_mode`).
    for (tool, offer) in &server.tools {
        assert!(offer.description.is_some(), "{tool} says what it does");
        if let Some(arguments) = &offer.arguments {
            for dropped in [
                "delivery_mode",
                "target",
                "session",
                "screenshot_out_file",
                "from_zoom",
            ] {
                assert!(!arguments.contains_key(dropped), "{tool} offers {dropped}");
            }
        }
    }
    // The guard refuses a call that names no process, so every action keeps its
    // `pid`.
    assert!(
        server.tools["click"]
            .arguments
            .as_ref()
            .is_some_and(|arguments| arguments.contains_key("pid")),
        "click keeps the pid its guard needs"
    );
    assert!(server.exclusive);
    // One row of a window tree carries a whole open document, and the rows
    // after it (the tabs, AddButton) are what the model needs, so a long line
    // is shortened here rather than pushing them past what the host keeps.
    assert_eq!(server.max_line_chars, Some(400));
}

/// What the Wayland server pins: element lists rather than pixels, and nothing
/// that takes a screenshot or runs a batch.
fn pinned_wayland(server: &crate::plugins::manifest::McpServer) {
    assert_eq!(server.tools.len(), 7);
    assert!(server.tools.contains_key("perform_action"));
    assert!(!server.tools.contains_key("screenshot"));
    // Nothing of the Wayland server's arguments is known here, so every tool is
    // offered exactly as the server declares it.
    assert!(
        server
            .tools
            .values()
            .all(|offer| offer.description.is_none() && offer.arguments.is_none()),
        "a Wayland tool is offered as the server declares it"
    );
    assert!(server.exclusive);
    // An element list carries the text of what an app shows, so a long line is
    // shortened before the result leaves this desktop.
    assert_eq!(server.max_line_chars, Some(400));
}

#[test]
fn the_computer_use_plugin_pins_what_this_desktop_runs() -> Result<()> {
    let dir = computer_use();
    let manifest = crate::plugins::manifest::Manifest::read(&dir)?;
    assert_eq!(manifest.id, "computer-use");
    // The download waits for the person to agree.
    assert!(!manifest.enabled_by_default);
    let servers: Vec<_> = manifest.servers().collect();
    let names: Vec<&str> = servers.iter().map(|(name, _)| name.as_str()).collect();
    let platform = crate::plugins::manifest::platform();
    let downloaded = manifest.downloads_used();
    // Only the server this desktop runs is started, and only its download is
    // fetched; the other one names the same programs for its own desktop.
    match names.as_slice() {
        ["cua"] => {
            assert_eq!(downloaded, ["cua-driver"]);
            pinned_cua(servers[0].1);
        }
        ["wayland"] => {
            assert_eq!(downloaded, ["computer-use-linux"]);
            pinned_wayland(servers[0].1);
        }
        other => anyhow::bail!("{platform} runs {other:?}"),
    }
    // A pinned release for this desktop, with the licence to show first. The
    // other download is for another desktop, so it pins no release here.
    for name in &downloaded {
        let download = &manifest.downloads[name];
        let release = download
            .releases
            .get(&platform)
            .with_context(|| format!("{name} has no release for {platform}"))?;
        assert_eq!(release.sha256.len(), 64, "{name}");
        assert!(
            release.size > 0 && release.url.starts_with("https://"),
            "{name}"
        );
        let license = download.license.as_deref().context("a licence")?;
        let text = std::fs::read_to_string(dir.join(license))?;
        assert!(text.contains("MIT License"), "{license}");
    }
    Ok(())
}

/// A title or source the host would refuse is cut here instead, at a character
/// boundary, so one long plugin name never keeps this desktop from connecting.
#[test]
fn a_label_is_cut_to_what_the_host_accepts() {
    assert_eq!(label("画面操作"), "画面操作");
    let long = "画".repeat(60);
    let cut = label(&long);
    assert_eq!(
        cut.len(),
        MAX_LABEL - MAX_LABEL % 3,
        "three bytes a character"
    );
    assert!(long.starts_with(&cut));
    assert_eq!(label(&"x".repeat(MAX_LABEL)).len(), MAX_LABEL);
}

/// A plugin whose manifest names it longer than the host accepts still declares
/// its tools: the heading is cut to what the declaration may carry.
#[tokio::test]
async fn a_long_plugin_name_still_declares_its_tools() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let name = "画".repeat(60);
    std::fs::write(
        dir.path().join("plugin.json"),
        json!({"id": "party", "name": name, "version": "1.0.0"}).to_string(),
    )?;
    std::fs::write(
        dir.path().join("main.js"),
        r#"
        export function start(ene) {
            ene.tools.register({ name: "wave", run: () => "waved" });
        }
        "#,
    )?;
    let (effects, _shown) = mpsc::unbounded_channel();
    let plugin = ClientPlugin::start(
        dir.path().to_owned(),
        Context::new(dir.path().join("data"), effects),
    )
    .await?;
    let capability = plugin
        .capabilities()
        .into_iter()
        .next()
        .context("the plugin's tool")?;
    assert_eq!(capability.name, "plugin.party.wave");
    assert_eq!(capability.title, "wave", "its own title is its name");
    assert_eq!(capability.source.len(), MAX_LABEL - MAX_LABEL % 3);
    Ok(())
}
