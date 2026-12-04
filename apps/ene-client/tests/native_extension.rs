//! The extension process loads the example extension and answers JSON lines.
use anyhow::{Context as _, Result};
use serde_json::{Value, json};
use std::{
    io::{BufRead as _, BufReader, Write as _},
    path::Path,
    process::{Command, Stdio},
};

#[test]
#[ignore = "needs the native-echo example built next to ene-client (cargo build -p native-echo)"]
fn the_extension_process_relays_calls_and_events() -> Result<()> {
    let desktop = Path::new(env!("CARGO_BIN_EXE_ene-client"));
    let library = desktop.with_file_name(format!(
        "{}native_echo{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    let mut child = Command::new(desktop)
        .arg("--native-extension")
        .arg(&library)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("stdin")?;
    let mut output = BufReader::new(child.stdout.take().context("stdout")?).lines();
    let mut next = || -> Result<Value> {
        Ok(serde_json::from_str(
            &output.next().context("output ended")??,
        )?)
    };
    for request in [
        json!({"id": 1, "name": "ping", "args": {"text": "hi"}}),
        json!({"id": 2, "name": "echo", "args": {"text": "hi"}}),
        json!({"id": 3, "name": "missing", "args": null}),
    ] {
        writeln!(input, "{request}")?;
    }
    assert_eq!(next()?, json!({"event": "pong", "data": {"text": "hi"}}));
    assert_eq!(next()?, json!({"id": 1, "result": {"sent": true}}));
    assert_eq!(next()?, json!({"id": 2, "result": {"text": "hi"}}));
    assert_eq!(next()?, json!({"id": 3, "error": "unknown call missing"}));
    drop(input);
    assert!(child.wait()?.success());
    Ok(())
}
