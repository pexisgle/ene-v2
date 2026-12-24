//! Desktop plugins as a companion and the desktop use them.

mod computer_use;
mod downloads;
mod scene;
mod servers;

use super::{testing::*, *};
use crate::{overlay::TouchRegion, screen::Screen};
use ene_vrm_wgpu::Attachment;
use parking_lot::Mutex;
use std::path::Path;

/// Longer than anything here takes.
const PATIENCE: Duration = Duration::from_secs(20);

/// A plugin that runs from a folder of its own, and what it has the desktop do.
struct Bench {
    plugin: ClientPlugin,
    shown: mpsc::UnboundedReceiver<Effect>,
    awaiting: Awaited,
    dir: tempfile::TempDir,
}

impl Bench {
    /// The plugin `party`, whose script is `main`.
    async fn new(main: &str) -> Result<Self> {
        Self::with(json!({}), &[], main).await
    }

    /// The same, with `more` in its manifest and `files` beside its script.
    async fn with(more: Value, files: &[(&str, &str)], main: &str) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let mut manifest = json!({"id": "party", "name": "Party"});
        merge(&mut manifest, more);
        write_plugin(dir.path(), &manifest, main)?;
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text)?;
        }
        let (effects, shown) = mpsc::unbounded_channel();
        let context = Context::new(dir.path().join("data"), effects);
        let awaiting = context.awaiting.clone();
        Ok(Self {
            plugin: ClientPlugin::start(dir.path().to_owned(), context).await?,
            shown,
            awaiting,
            dir,
        })
    }

    /// What `tool` answers when ene uses it.
    async fn run(&self, tool: &str, arguments: Value) -> Result<Value> {
        let name = format!("plugin.party.{tool}");
        let answer = self.plugin.run_tool(&name, arguments, "ene");
        Ok(answer.await?.value)
    }

    /// Why `tool` does not run.
    async fn refused(&self, tool: &str, arguments: Value) -> String {
        let answer = self.run(tool, arguments).await;
        answer.expect_err("a refusal").to_string()
    }

    /// The next thing the plugin has the desktop do.
    async fn effect(&mut self) -> Result<Effect> {
        let effect = tokio::time::timeout(PATIENCE, self.shown.recv());
        effect.await?.context("the plugin has stopped")
    }

    /// The next thing it has a character do.
    async fn cue(&mut self) -> Result<Cue> {
        match self.effect().await?.act {
            Act::Cue(cue) => Ok(cue),
            Act::Speak(text) => bail!("said {text}"),
        }
    }

    /// Stops the plugin and removes its folder, which nothing holds any more.
    async fn close(self) -> Result<()> {
        self.plugin.stop().await;
        Ok(self.dir.close()?)
    }

    /// This plugin as the only one that runs.
    fn running(&self) -> watch::Receiver<Running> {
        watch::channel(Running::from([self.plugin.clone()])).1
    }
}

#[tokio::test]
async fn tools_run_with_their_arguments_and_move_the_avatar() -> Result<()> {
    let main = r#"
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
    "#;
    let manifest = json!({"motions": {"wave": "wave.vrma"}});
    let helper = ("helper.js", "export const twice = (n) => n * 2;");
    let mut bench = Bench::with(manifest, &[helper], main).await?;
    let capabilities = bench.plugin.capabilities();
    assert_eq!(capabilities[0].name, "plugin.party.double");
    assert!(capabilities[0].schema_json.contains("$comment"));
    assert!(capabilities[0].read_only && !capabilities[1].read_only);

    let doubled = bench.run("double", json!({"n": 21})).await?;
    assert_eq!(doubled, json!({"value": 42, "companion": "ene"}));
    let effect = bench.effect().await?;
    assert_eq!(effect.character.as_deref(), Some("ene"));
    assert_eq!(effect.act, Act::Cue(Cue::Expression(Some("happy".into()))));

    assert_eq!(bench.run("later", json!({})).await?, json!("waved"));
    let effect = bench.effect().await?;
    assert_eq!(effect.character, None, "nobody was named");
    assert!(
        matches!(effect.act, Act::Cue(Cue::Motion(motion)) if motion.path.ends_with("wave.vrma") && !motion.looping)
    );
    Ok(())
}

#[tokio::test]
async fn a_runaway_or_failing_call_is_stopped_and_the_plugin_keeps_serving() -> Result<()> {
    let main = r#"
        export function start(ene) {
            ene.tools.register({ name: "spin", run: () => { for (;;) {} } });
            ene.tools.register({ name: "fail", run: async () => { throw new Error("broken"); } });
            ene.perception.interpret((sample) => ({
                observation: sample.application,
                interpretation: sample.idle ? "away" : "working",
            }));
        }
    "#;
    let bench = Bench::new(main).await?;
    bench.refused("spin", json!({})).await;
    assert!(bench.refused("fail", json!({})).await.contains("broken"));
    assert!(bench.plugin.serves_perception());
    let seen = bench.plugin.observe("editor", "secret.txt", Some(true));
    assert_eq!(seen.await?, ("editor".into(), "away".into()));
    Ok(())
}

#[tokio::test]
async fn a_plugin_that_cannot_start_does_not_load() {
    for main in ["export const nothing = 1;", "throw new Error('boom');"] {
        assert!(Bench::new(main).await.is_err(), "{main}");
    }
}

#[tokio::test]
async fn a_script_learns_at_once_what_cannot_be() -> Result<()> {
    let main = r#"
        export function start(ene) {
            const attempts = [
                () => ene.tools.register({ name: "late", run: () => 1 }),
                () => ene.avatar.motion("moonwalk"),
                () => ene.avatar.lookAt({ yaw: 120, pitch: 0 }),
                () => ene.avatar.lookAt({ yaw: 30, pitch: -10 }),
                () => ene.avatar.lookAt(null),
            ];
            ene.tools.register({
                name: "try",
                run: () => attempts.map((attempt) => {
                    try { attempt(); return "done"; } catch (error) { return error.message; }
                }),
            });
        }
    "#;
    let mut bench = Bench::new(main).await?;
    let told: Vec<String> = serde_json::from_value(bench.run("try", json!({})).await?)?;
    assert!(told[0].contains("start"), "{told:?}");
    assert_eq!(told[1], "unknown motion moonwalk");
    assert!(told[2].contains("yaw"), "{told:?}");
    assert_eq!(told[3..], ["done", "done"]);
    assert_eq!(bench.plugin.capabilities().len(), 1, "no tool was added");
    assert_eq!(bench.cue().await?, Cue::LookAt(Some([30., -10.])));
    assert_eq!(bench.cue().await?, Cue::LookAt(None));
    Ok(())
}

#[tokio::test]
async fn the_reference_example_cheers_and_interprets() -> Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/examples/reference");
    let data = tempfile::tempdir()?;
    let (effects, shown) = mpsc::unbounded_channel();
    let context = Context::new(data.path(), effects);
    let mut bench = Bench {
        awaiting: context.awaiting.clone(),
        plugin: ClientPlugin::start(dir, context).await?,
        shown,
        dir: data,
    };
    let cheer = bench
        .plugin
        .run_tool("plugin.reference.cheer", json!({}), "ene");
    assert_eq!(cheer.await?.value, json!({"cheered": true}));
    assert!(matches!(bench.cue().await?, Cue::Expression(Some(_))));
    assert!(
        matches!(bench.cue().await?, Cue::Attach { attachment: Attachment::Emitter(it), .. } if it.shader.is_some())
    );
    assert!(matches!(bench.cue().await?, Cue::Detach { .. }));
    let (observation, _) = bench.plugin.observe("editor", "private", None).await?;
    assert_eq!(observation, "editor");
    Ok(())
}

#[tokio::test]
async fn speech_goes_to_the_host_for_the_named_character() -> Result<()> {
    let main = r#"
        export function start(ene) {
            ene.tools.register({
                name: "greet",
                run: (args, ctx) => {
                    ene.speak("こんにちは", { character: ctx.companion });
                    ene.speak("誰に？");
                    try { ene.speak("  "); } catch (error) { return "refused"; }
                    return "spoke";
                },
            });
        }
    "#;
    let bench = Bench::new(main).await?;
    assert_eq!(bench.run("greet", json!({})).await?, json!("refused"));
    // What it asked for is carried out until nobody can ask any more.
    drop(bench.plugin);
    let said = Mutex::new(Vec::new());
    let speak = async |request: w::SpeakRequest| {
        said.lock().push((request.companion_id, request.text));
        Ok(())
    };
    perform(bench.shown, crate::overlay::testing::dark(), speak).await;
    let once = [("ene".to_owned(), "こんにちは".to_owned())];
    assert_eq!(*said.lock(), once, "one of them names nobody");
    Ok(())
}

#[tokio::test]
async fn frame_handlers_run_until_they_unsubscribe() -> Result<()> {
    let main = r#"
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
    "#;
    let counted = Bench::new(main).await?.run("count", json!({})).await?;
    assert_eq!(counted["frames"], 3);
    assert!(counted["total"].as_f64().is_some_and(|time| time > 0.));
    Ok(())
}

#[tokio::test]
async fn plugins_hear_when_the_desktop_locks() -> Result<()> {
    let main = r#"
        export function start(ene) {
            ene.on("lock", ({ locked }) => ene.avatar.expression(locked ? "sleepy" : "happy"));
        }
    "#;
    let mut bench = Bench::new(main).await?;
    let (state, screen) = watch::channel(Screen::default());
    tokio::spawn(forward_lock(bench.running(), screen));
    for locked in [Some(true), Some(true), None, Some(false)] {
        state.send_modify(|screen| screen.locked = locked);
        tokio::task::yield_now().await;
    }
    for face in ["sleepy", "happy"] {
        assert_eq!(bench.cue().await?, Cue::Expression(Some(face.into())));
    }
    assert!(bench.shown.try_recv().is_err(), "it changed twice");
    Ok(())
}

#[tokio::test]
async fn plugins_hear_clicks_and_drags() -> Result<()> {
    let main = r#"
        export function start(ene) {
            ene.on("touch", ({ character, region }) => ene.avatar.expression(region, { character }));
            ene.on("drag", ({ character, active }) =>
                ene.avatar.expression(active ? "surprised" : "relaxed", { character }));
        }
    "#;
    let mut bench = Bench::new(main).await?;
    let (touches, receiver) = broadcast::channel(8);
    tokio::spawn(forward_touches(bench.running(), receiver));
    for (gesture, face) in [
        (Gesture::Click(TouchRegion::Head), "head"),
        (Gesture::Drag(true), "surprised"),
        (Gesture::Drag(false), "relaxed"),
    ] {
        touches.send(Touch {
            character: "ene".into(),
            gesture,
        })?;
        let effect = bench.effect().await?;
        assert_eq!(effect.character.as_deref(), Some("ene"));
        assert_eq!(effect.act, Act::Cue(Cue::Expression(Some(face.into()))));
    }
    Ok(())
}

#[tokio::test]
async fn plugins_know_which_processes_are_ene_and_when_the_user_is_asked() -> Result<()> {
    let main = r#"
        export function start(ene) {
            ene.tools.register({
                name: "desk",
                run: ({ pids }) => ({
                    own: pids.map((pid) => ene.desktop.ownsProcess(pid)),
                    awaiting: ene.desktop.awaitingUser(),
                }),
            });
        }
    "#;
    let bench = Bench::new(main).await?;
    let line = probe::command(&bench.dir.path().to_string_lossy());
    let mut child = std::process::Command::new(&line[0])
        .args(&line[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()?;
    let pids = json!([std::process::id(), child.id(), computer_use::OTHER]);
    for awaiting in [false, true] {
        bench.awaiting.set(awaiting);
        let told = bench.run("desk", json!({"pids": pids})).await?;
        let expected = json!({"own": [true, true, false], "awaiting": awaiting});
        assert_eq!(told, expected);
    }
    child.kill()?;
    child.wait()?;
    Ok(())
}

/// One long plugin name must not keep this desktop from connecting.
#[tokio::test]
async fn a_long_plugin_name_is_cut_to_what_the_host_accepts() -> Result<()> {
    let name = "画".repeat(Capability::MAX_LABEL);
    let main = r#"
        export function start(ene) { ene.tools.register({ name: "wave", run: () => "waved" }); }
    "#;
    let bench = Bench::with(json!({"name": name}), &[], main).await?;
    let capability = &bench.plugin.capabilities()[0];
    assert_eq!(capability.title, "wave", "its own title is its name");
    assert!(name.starts_with(&capability.source));
    assert!(capability.is_valid());
    Ok(())
}
