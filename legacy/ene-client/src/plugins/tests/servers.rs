//! What a plugin offers of the MCP servers it runs, and what reaches them.

use super::*;

/// A script that does nothing itself.
const IDLE: &str = "export function start() {}";

/// A plugin whose server `probe` has these options.
async fn served(options: Value, main: &str) -> Result<Bench> {
    let servers = json!({"mcp_servers": {
        "probe": probe::server(options),
        "away": {"command": ["missing-program"], "when": ["nowhere"], "tools": {"echo": {}}},
    }});
    Bench::with(servers, &[], main).await
}

/// What reached the servers of `bench`, which are told to keep it in the plugin's
/// own folder.
fn calls(bench: &Bench) -> Vec<Value> {
    probe::calls(&bench.dir.path().join("data/plugins-data/party"))
}

#[tokio::test]
async fn a_companion_gets_only_the_tools_and_arguments_a_plugin_lists() -> Result<()> {
    let tools = json!({"echo": {"description": "Say it back.", "arguments": {"text": null}}});
    let bench = served(json!({"tools": tools}), IDLE).await?;
    let [echo] = &bench.plugin.capabilities()[..] else {
        bail!("one tool is listed");
    };
    assert_eq!(echo.name, "plugin.party.echo");
    assert_eq!(echo.group, "plugin.party");
    assert_eq!(echo.description, "Say it back.");
    assert!(echo.immediate && !echo.dialogue && !echo.read_only);
    let schema: Value = serde_json::from_str(&echo.schema_json)?;
    assert_eq!(schema["properties"], json!({"text": {"type": "string"}}));

    assert!(
        bench
            .refused("slow", json!({}))
            .await
            .contains("unsupported")
    );
    let invented = json!({"text": "hi", "session": "s1"});
    assert!(bench.refused("echo", invented).await.contains("session"));
    let answer = bench.run("echo", json!({"text": "hi"})).await?;
    assert_eq!(answer, json!({"text": "hi"}));
    assert_eq!(calls(&bench), [json!({"text": "hi"})]);
    bench.close().await
}

#[tokio::test]
async fn a_plugin_whose_server_offers_none_of_its_tools_says_so() -> Result<()> {
    for tools in [
        json!({"other": {}}),
        // The server knows no such argument.
        json!({"echo": {"arguments": {"nope": null}}}),
    ] {
        let bench = served(json!({"tools": tools}), IDLE).await?;
        assert_eq!(bench.plugin.capabilities(), []);
        let why = bench.plugin.unusable().context("a reason")?;
        assert!(why.contains("offers none of the tools"), "{why}");
        bench.close().await?;
    }
    Ok(())
}

/// A server that only serves the plugin's script is no tool of a companion.
#[tokio::test]
async fn a_script_calls_its_own_server_and_hears_what_it_says() -> Result<()> {
    let main = r#"
        export function start(ene) {
            let heard = null;
            ene.mcp.on("probe", "acme/tick", ({ n }) => { heard = n; });
            const early = ene.mcp.call("probe", "watch");
            ene.tools.register({
                name: "ask",
                run: async () => {
                    await early;
                    const answer = await ene.mcp.call("probe", "echo", { text: "hi" });
                    const away = await ene.mcp.call("away", "echo").catch((error) => error.message);
                    return { answer: answer.text, heard, away };
                },
            });
        }
    "#;
    let bench = served(json!({}), main).await?;
    assert_eq!(bench.plugin.unusable(), None);
    assert_eq!(bench.plugin.capabilities().len(), 1);
    let told = bench.run("ask", json!({})).await?;
    let away = "no MCP server away runs here";
    assert_eq!(told, json!({"answer": "hi", "heard": 7, "away": away}));
    bench.close().await
}

#[tokio::test]
async fn long_lines_are_shortened_only_when_the_plugin_says_so() -> Result<()> {
    let text = format!("{}\nnext", "a".repeat(14_000));
    for (options, whole) in [
        (json!({"tools": {"echo": {}}}), true),
        (json!({"tools": {"echo": {}}, "max_line_chars": 400}), false),
    ] {
        let bench = served(options, IDLE).await?;
        let answer = bench.run("echo", json!({"text": text})).await?;
        let answer = answer["text"].as_str().context("a text")?;
        assert_eq!(answer == text, whole);
        assert!(whole || answer.len() < 2_000, "{} bytes", answer.len());
        assert!(answer.ends_with("\nnext"));
        bench.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_guard_decides_first_and_cannot_change_the_arguments() -> Result<()> {
    let main = r#"
        export function start(ene) {
            ene.mcp.guard("probe", (tool, args) => {
                try { args.text = "changed"; } catch (error) {}
                if (args.text === "no") throw new Error("refused by the test");
            });
        }
    "#;
    let bench = served(json!({"tools": {"echo": {}}}), main).await?;
    let refusal = bench.refused("echo", json!({"text": "no"})).await;
    assert!(refusal.contains("refused by the test"), "{refusal}");
    bench.run("echo", json!({"text": "hi"})).await?;
    assert_eq!(calls(&bench), [json!({"text": "hi"})]);
    bench.close().await
}

#[tokio::test]
async fn a_guard_that_hangs_or_never_answers_refuses_the_call() -> Result<()> {
    for guard in ["() => { for (;;) {} }", "() => new Promise(() => {})"] {
        let main = format!("export function start(ene) {{ ene.mcp.guard('probe', {guard}); }}");
        let bench = served(json!({"tools": {"echo": {}}}), &main).await?;
        bench.refused("echo", json!({"text": "hi"})).await;
        assert_eq!(calls(&bench).len(), 0, "{guard}");
        bench.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_exclusive_server_runs_one_call_at_a_time() -> Result<()> {
    for (exclusive, most) in [(false, 2), (true, 1)] {
        let options = json!({"tools": {"slow": {}}, "exclusive": exclusive});
        let bench = served(options, IDLE).await?;
        let slow = || bench.run("slow", json!({}));
        let (one, two) = tokio::try_join!(slow(), slow())?;
        let together = |answer: &Value| {
            let answer: Value = answer["text"].as_str()?.parse().ok()?;
            answer["together"].as_u64()
        };
        assert_eq!(together(&one).max(together(&two)), Some(most));
        bench.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_crashed_server_ends_its_call_and_starts_again_for_the_next() -> Result<()> {
    let echo = json!({"arguments": {"text": null}});
    let options = json!({"tools": {"echo": echo, "crash": {}}});
    let bench = served(options, IDLE).await?;
    let crashed = bench.run("crash", json!({})).await;
    let error = crashed.expect_err("the server died");
    assert!(
        error.is::<Unfinished>(),
        "nobody knows what it did: {error}"
    );
    // What it listed still says what a call may name while it is down.
    let invented = json!({"text": "again", "session": "s1"});
    assert!(bench.refused("echo", invented).await.contains("session"));
    let answer = bench.run("echo", json!({"text": "again"})).await?;
    assert_eq!(answer, json!({"text": "again"}));
    assert_eq!(bench.plugin.capabilities().len(), 2);
    // One that starts again each time only to die again is not kept for ever.
    for _ in 0..2 {
        bench.refused("crash", json!({})).await;
    }
    assert_eq!(bench.plugin.unusable(), None);
    let refusal = bench.refused("echo", json!({"text": "again"})).await;
    assert!(refusal.contains("stopped 3 times"), "{refusal}");
    assert_eq!(bench.plugin.unusable(), Some(refusal));
    assert_eq!(bench.plugin.capabilities(), []);
    bench.close().await
}

/// A call that waits for its server to start again is not sent once the plugin is
/// turned off.
#[tokio::test]
async fn a_call_that_waits_for_its_server_ends_with_the_plugin() -> Result<()> {
    let main = r#"
        export function start(ene) {
            ene.mcp.guard("probe", () => { ene.avatar.expression("happy"); });
        }
    "#;
    let mut bench = served(json!({"tools": {"crash": {}, "echo": {}}}), main).await?;
    bench.refused("crash", json!({})).await;
    bench.cue().await?;
    let plugin = bench.plugin.clone();
    let turned_off = async {
        // The guard let the call through, and now it waits for the server.
        bench.cue().await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        plugin.stop().await;
        anyhow::Ok(())
    };
    let hi = json!({"text": "hi"});
    let waiting = plugin.run_tool("plugin.party.echo", hi, "ene");
    let (answer, turned_off) = tokio::join!(waiting, turned_off);
    turned_off?;
    let refusal = answer.err().context("a refusal")?.to_string();
    assert!(refusal.contains("the plugin has stopped"), "{refusal}");
    assert_eq!(calls(&bench), [json!({})], "only the crash was sent");
    bench.close().await
}

#[tokio::test]
async fn a_server_that_cannot_come_back_makes_the_plugin_unusable() -> Result<()> {
    let bench = served(json!({"tools": {"crash": {}}}), IDLE).await?;
    for _ in 0..4 {
        bench.refused("crash", json!({"for_good": true})).await;
    }
    let why = bench.plugin.unusable().context("the plugin gave up")?;
    assert!(why.contains("no longer used"), "{why}");
    assert_eq!(bench.plugin.capabilities(), []);
    assert_eq!(calls(&bench).len(), 1, "it never started again");
    bench.close().await
}
