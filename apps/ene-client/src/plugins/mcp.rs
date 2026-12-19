//! MCP servers a desktop plugin starts. Each tool the plugin lists in
//! `plugin.json` becomes one of its capabilities; nothing else is offered.
//!
//! A server is one child process. When it exits unexpectedly, the call in
//! flight has an unknown result and is never retried; the next call starts it
//! again, waiting longer after each failure until the plugin gives up on it and
//! stops offering its tools.
use super::{
    Processes,
    download::{self, Installs},
    manifest::{self, Manifest, McpServer},
};
use anyhow::{Context as _, Result, bail, ensure};
use ene_rpc as w;
use rmcp::{
    RoleClient, ServiceExt as _,
    model::{CallToolRequestParams, ContentBlock},
    service::RunningService,
    transport::TokioChildProcess,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const START_TIMEOUT: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Text past this is cut, so the result fits what the host accepts.
const TEXT_LIMIT: usize = 60 * 1024;

/// How often a broken server is started again, and when the plugin gives up.
struct Retry {
    /// The wait before the second start; it doubles per failure.
    base: Duration,
    /// The longest wait between starts.
    max: Duration,
    /// Failures within `window` after which the plugin is unusable.
    limit: usize,
    window: Duration,
}

#[cfg(not(test))]
const RETRY: Retry = Retry {
    base: Duration::from_secs(1),
    max: Duration::from_secs(8),
    limit: 5,
    window: Duration::from_secs(300),
};
#[cfg(test)]
const RETRY: Retry = Retry {
    base: Duration::from_millis(20),
    max: Duration::from_millis(80),
    limit: 3,
    window: Duration::from_secs(60),
};

/// A tool a server offers.
pub(crate) struct Tool {
    server: Arc<Server>,
    name: String,
}

impl Tool {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The MCP server this tool belongs to, as `plugin.json` names it.
    pub(crate) fn server(&self) -> &str {
        &self.server.name
    }

    /// What the server declares now; a tool that vanished after a restart is
    /// no longer offered.
    pub(crate) fn spec(&self) -> Option<rmcp::model::Tool> {
        self.server.spec(&self.name)
    }

    /// Whether the server says the tool changes nothing.
    pub(crate) fn read_only(&self) -> bool {
        self.spec()
            .as_ref()
            .and_then(|spec| {
                spec.annotations
                    .as_ref()
                    .and_then(|annotations| annotations.read_only_hint)
            })
            .unwrap_or(false)
    }

    /// Calls the tool. Its text comes back as `{"text": …}`, with the first
    /// picture as a frame when it fits what the host accepts.
    pub(crate) async fn call(
        &self,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<(Value, Option<w::ScreenFrame>)> {
        self.server.call(&self.name, arguments, cancel).await
    }
}

/// One server's process, its tool listing and how often it broke.
struct Server {
    /// The name `plugin.json` gives it.
    name: String,
    dir: PathBuf,
    command: Vec<String>,
    env: BTreeMap<String, String>,
    /// Runs its calls one at a time, in the order they arrive.
    exclusive: bool,
    /// The most characters of one line of a result that reach the host, when
    /// the plugin declares a cap.
    max_line_chars: Option<usize>,
    /// The tools the plugin offers; anything else the server lists is ignored.
    offered: Vec<String>,
    processes: Processes,
    /// Read without holding anything across an await.
    live: Mutex<Live>,
    /// Held while a call runs on an exclusive server, and in order.
    gate: tokio::sync::Mutex<()>,
    /// Held while the process is looked at or started.
    state: tokio::sync::Mutex<Running>,
}

#[derive(Default)]
struct Live {
    /// What the running process declares, limited to `offered`.
    specs: BTreeMap<String, rmcp::model::Tool>,
    /// Why this plugin can no longer be used.
    failure: Option<String>,
}

#[derive(Default)]
struct Running {
    service: Option<Arc<RunningService<RoleClient, ()>>>,
    /// When the next start may happen, after a failure.
    retry_at: Option<Instant>,
    /// Failures inside the window, oldest first.
    strikes: Vec<Instant>,
}

/// The MCP servers a plugin started, and the tools they offer.
///
/// A server's process lives as long as this does, even one that offers none of
/// the tools the plugin lists: it is then the only thing that can still say
/// why, and killing it silently is how a plugin ends up declaring nothing.
pub(super) struct Mcp {
    tools: Vec<Tool>,
    servers: Vec<Arc<Server>>,
}

impl std::ops::Deref for Mcp {
    type Target = [Tool];

    fn deref(&self) -> &[Tool] {
        &self.tools
    }
}

impl Mcp {
    /// Why this plugin cannot be used, when one of its servers gave up or lists
    /// nothing it offers.
    pub(super) fn failure(&self) -> Option<String> {
        self.servers.iter().find_map(|server| server.failure())
    }
}

/// Starts the servers meant for this desktop and returns their listed tools.
pub(super) async fn start(
    dir: &Path,
    data: &Path,
    manifest: &Manifest,
    installs: &Installs,
    processes: &Processes,
) -> Result<Mcp> {
    let mut started = Mcp {
        tools: Vec::new(),
        servers: Vec::new(),
    };
    for (name, config) in manifest.servers() {
        let server = Arc::new(Server::new(dir, data, name, config, installs, processes)?);
        server
            .begin()
            .await
            .with_context(|| format!("MCP server {name}"))?;
        let tools = server.offered();
        if tools.is_empty() {
            server.disown(format!(
                "MCP server {name} offers none of the tools plugin.json lists ({})",
                config.tools.join(", ")
            ));
        }
        for tool in tools {
            ensure!(
                started.tools.iter().all(|known: &Tool| known.name != tool),
                "two MCP servers offer the tool {tool}"
            );
            started.tools.push(Tool {
                server: server.clone(),
                name: tool,
            });
        }
        started.servers.push(server);
    }
    Ok(started)
}

impl Server {
    fn new(
        dir: &Path,
        data: &Path,
        name: &str,
        config: &McpServer,
        installs: &Installs,
        processes: &Processes,
    ) -> Result<Self> {
        let command = config
            .command
            .iter()
            .map(|part| download::expand(part, installs, data))
            .collect::<Result<Vec<_>>>()?;
        let env = config
            .env
            .iter()
            .map(|(key, value)| Ok((key.clone(), download::expand(value, installs, data)?)))
            .collect::<Result<_>>()?;
        Ok(Self {
            name: name.to_owned(),
            dir: dir.to_owned(),
            command,
            env,
            exclusive: config.exclusive,
            max_line_chars: config.max_line_chars,
            offered: config.tools.clone(),
            processes: processes.clone(),
            live: Mutex::default(),
            gate: tokio::sync::Mutex::new(()),
            state: tokio::sync::Mutex::default(),
        })
    }

    /// The tools the running process declares, as the plugin offers them.
    fn offered(&self) -> Vec<String> {
        self.live
            .lock()
            .map_or_else(|_| Vec::new(), |live| live.specs.keys().cloned().collect())
    }

    fn spec(&self, tool: &str) -> Option<rmcp::model::Tool> {
        self.live.lock().ok()?.specs.get(tool).cloned()
    }

    /// Why this plugin can no longer be used, if it cannot.
    pub(super) fn failure(&self) -> Option<String> {
        self.live.lock().ok().and_then(|live| live.failure.clone())
    }

    /// Records that this server cannot serve the plugin at all, so the plugin
    /// says why it does nothing instead of declaring nothing in silence.
    fn disown(&self, reason: String) {
        if let Ok(mut live) = self.live.lock() {
            live.failure = Some(reason);
        }
    }

    /// Starts the process once, so a plugin that cannot run is known at start.
    async fn begin(&self) -> Result<()> {
        self.process().await.map(|_| ())
    }

    /// The running process, starting it when it is not running.
    async fn process(&self) -> Result<Arc<RunningService<RoleClient, ()>>> {
        let mut state = self.state.lock().await;
        if let Some(failure) = self.failure() {
            bail!("{failure}");
        }
        if let Some(service) = state.service.clone() {
            if !service.is_transport_closed() {
                return Ok(service);
            }
            // It exited on its own: only the next call starts it again.
            state.service = None;
            self.forget();
            self.strike(&mut state);
            if let Some(failure) = self.failure() {
                bail!("{failure}");
            }
        }
        if let Some(at) = state.retry_at
            && at > Instant::now()
        {
            tokio::time::sleep_until(at.into()).await;
        }
        match self.open().await {
            Ok(service) => {
                state.retry_at = None;
                // It runs again, so earlier failures no longer count.
                state.strikes.clear();
                state.service = Some(service.clone());
                Ok(service)
            }
            Err(error) => {
                self.strike(&mut state);
                Err(error)
            }
        }
    }

    /// Records a failure and, once there were too many too close together,
    /// stops offering this plugin.
    fn strike(&self, state: &mut Running) {
        let now = Instant::now();
        state.strikes.push(now);
        state
            .strikes
            .retain(|at| now.duration_since(*at) <= RETRY.window);
        let count = state.strikes.len();
        let wait = RETRY
            .base
            .saturating_mul(1 << count.saturating_sub(1).min(16) as u32)
            .min(RETRY.max);
        state.retry_at = Some(now + wait);
        if count >= RETRY.limit
            && let Ok(mut live) = self.live.lock()
        {
            live.failure = Some(format!(
                "MCP server {} stopped {} times, so this plugin is no longer used",
                self.name, count
            ));
        }
    }

    /// Forgets the tool listing of a process that is gone.
    fn forget(&self) {
        if let Ok(mut live) = self.live.lock() {
            live.specs.clear();
        }
    }

    /// Marks `dead` as gone, unless another process replaced it already, and
    /// waits longer before the next call starts it again.
    async fn died(&self, dead: &Arc<RunningService<RoleClient, ()>>) {
        let mut state = self.state.lock().await;
        if state
            .service
            .as_ref()
            .is_some_and(|service| Arc::ptr_eq(service, dead))
        {
            state.service = None;
            self.forget();
            self.strike(&mut state);
        }
    }

    /// Starts the process and lists its tools.
    async fn open(&self) -> Result<Arc<RunningService<RoleClient, ()>>> {
        let service = tokio::time::timeout(START_TIMEOUT, self.spawn())
            .await
            .context("the server did not start in time")??;
        let service = Arc::new(service);
        let listed = tokio::time::timeout(START_TIMEOUT, service.list_all_tools())
            .await
            .context("the server did not list its tools")??;
        let specs = listed
            .into_iter()
            .filter(|spec| self.offered.contains(&spec.name.to_string()))
            .map(|spec| (spec.name.to_string(), spec))
            .collect();
        if let Ok(mut live) = self.live.lock() {
            live.specs = specs;
        }
        Ok(service)
    }

    async fn spawn(&self) -> Result<RunningService<RoleClient, ()>> {
        let program = self
            .command
            .first()
            .context("an MCP server needs a command")?;
        let mut command = if program.starts_with("./") {
            tokio::process::Command::new(manifest::inside(&self.dir, program)?)
        } else if Path::new(program).is_absolute() {
            tokio::process::Command::new(program)
        } else {
            rmcp::transport::which_command(program)?
        };
        command
            .args(&self.command[1..])
            .envs(&self.env)
            .current_dir(&self.dir)
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let (transport, _) = TokioChildProcess::builder(command)
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(pid) = transport.id() {
            self.processes.add(pid);
        }
        Ok(().serve(transport).await?)
    }

    /// Calls one of the server's tools.
    async fn call(
        &self,
        tool: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<(Value, Option<w::ScreenFrame>)> {
        let arguments = match arguments {
            Value::Object(arguments) => arguments,
            Value::Null => serde_json::Map::new(),
            _ => bail!("tool arguments must be an object"),
        };
        // An exclusive server runs its calls one at a time, in order.
        let _gate = if self.exclusive {
            Some(self.gate.lock().await)
        } else {
            None
        };
        let service = self.process().await?;
        // A tool that vanished in a restart is not offered any more.
        ensure!(
            self.spec(tool).is_some(),
            "the server no longer offers {tool}"
        );
        let params = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
        let result = tokio::select! {
            () = cancel.cancelled() => None,
            result = tokio::time::timeout(CALL_TIMEOUT, service.call_tool(params)) => {
                result.ok().and_then(Result::ok)
            }
        };
        if service.is_transport_closed() {
            self.died(&service).await;
        }
        // A call that went out but never answered may still have acted.
        let result = result
            .ok_or(crate::computer::UncertainInput)
            .context("the tool did not finish")?;
        reply(result, self.max_line_chars)
    }
}

/// Turns a tool result into the text and picture a companion gets.
///
/// The text is shortened line by line first, when the plugin caps how long a
/// line may be: one long value (a document's text inside a window's tree) would
/// otherwise push every row after it out of what the host keeps.
fn reply(
    result: rmcp::model::CallToolResult,
    max_line_chars: Option<usize>,
) -> Result<(Value, Option<w::ScreenFrame>)> {
    let mut text = Vec::new();
    let mut frame = None;
    for content in result.content {
        match content {
            ContentBlock::Text(part) => text.push(match max_line_chars {
                Some(cap) => shorten_lines(&part.text, cap),
                None => part.text,
            }),
            ContentBlock::Image(image) if frame.is_none() => match picture(&image.data) {
                Ok(picture) => frame = Some(picture),
                Err(error) => text.push(format!("(picture left out: {error})")),
            },
            _ => {}
        }
    }
    let mut text = text.join("\n");
    if text.len() > TEXT_LIMIT {
        text.truncate(text.floor_char_boundary(TEXT_LIMIT));
        text.push_str("\n(the rest was left out)");
    }
    ensure!(result.is_error != Some(true), "the tool failed: {text}");
    Ok((json!({ "text": text }), frame))
}

/// The most characters of a shortened line's end kept, which is where a row of
/// an element tree writes the actions it offers.
const LINE_TAIL_CHARS: usize = 80;

/// `text` with every line longer than `cap` characters shortened.
///
/// Lines are split on `\n` alone, so a `\r` stays inside its line, as part of
/// it: the text of a document is one row and must not become rows of its own.
/// A short line is left exactly as it was. A long one keeps its first `cap`
/// characters, a marker saying how many characters were left out, and, when it
/// closes like a row (`… actions=[invoke]]`), its last [`LINE_TAIL_CHARS`]
/// characters. A line that ends in anything else keeps no tail, so its head has
/// all the room. Counting is in characters, not bytes, so a cap falls on the
/// same place in Japanese as in ASCII.
fn shorten_lines(text: &str, cap: usize) -> String {
    let mut shortened = String::with_capacity(text.len().min(cap.saturating_mul(4) + 4096));
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            shortened.push('\n');
        }
        match shortened_line(line, cap) {
            Some(line) => shortened.push_str(&line),
            None => shortened.push_str(line),
        }
    }
    shortened
}

/// One line, shortened as [`shorten_lines`] describes, or `None` when it fits.
fn shortened_line(line: &str, cap: usize) -> Option<String> {
    let chars = line.chars().count();
    if chars <= cap {
        return None;
    }
    let head = &line[..byte_at_char(line, cap)];
    // What the element offers is written at its end, so a row keeps it; a line
    // that ends in anything else only keeps its head.
    let tail = (chars > cap + LINE_TAIL_CHARS && closes_like_a_row(line))
        .then(|| &line[byte_at_char(line, chars - LINE_TAIL_CHARS)..]);
    let omitted = chars - cap - tail.map_or(0, |tail| tail.chars().count());
    let mut shortened = String::with_capacity(head.len() + tail.map_or(0, str::len) + 32);
    shortened.push_str(head);
    shortened.push_str(&format!(" …[{omitted} chars omitted]"));
    if let Some(tail) = tail {
        shortened.push(' ');
        shortened.push_str(tail);
    }
    Some(shortened)
}

/// The byte `line`'s `index`th character starts at, or its length when it has
/// fewer than that.
fn byte_at_char(line: &str, index: usize) -> usize {
    line.char_indices()
        .nth(index)
        .map_or(line.len(), |(at, _)| at)
}

/// Whether a line ends the way a row of an element tree does, where
/// `[id=AddButton actions=[invoke]]` is the last thing written.
fn closes_like_a_row(line: &str) -> bool {
    line.trim_end_matches(char::is_whitespace).ends_with(']')
}

/// A server's picture as the JPEG frame the host takes, kept at its own size
/// so positions read from it stay right.
fn picture(data: &str) -> Result<w::ScreenFrame> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
    let pixels = image::load_from_memory(&bytes)?.to_rgb8();
    let (width, height) = pixels.dimensions();
    ensure!(
        width.max(height) <= FRAME_EDGE,
        "it is larger than {FRAME_EDGE} pixels"
    );
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode(
        pixels.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgb8,
    )?;
    ensure!(jpeg.len() <= FRAME_BYTES, "it is too large to send");
    Ok(w::ScreenFrame {
        id: crate::network::id(),
        width,
        height,
        jpeg,
        ..Default::default()
    })
}

/// What the host accepts for a picture.
const FRAME_EDGE: u32 = 1568;
const FRAME_BYTES: usize = 512 * 1024;

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    fn png(width: u32, height: u32) -> Result<String> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(width, height).write_to(&mut bytes, image::ImageFormat::Png)?;
        Ok(base64::engine::general_purpose::STANDARD.encode(bytes.into_inner()))
    }

    #[test]
    fn a_picture_keeps_its_size_or_is_left_out() -> Result<()> {
        let frame = picture(&png(1568, 900)?)?;
        assert_eq!((frame.width, frame.height), (1568, 900));
        assert!(frame.jpeg.starts_with(&[0xff, 0xd8]));
        assert!(picture(&png(1569, 10)?).is_err());
        assert!(picture("not a picture").is_err());
        Ok(())
    }

    /// Lines that fit, and the `\r` a document writes its own breaks with, are
    /// left exactly as they were.
    #[test]
    fn short_lines_are_left_alone() {
        let text = concat!(
            "window_id=111111 pid=2222 elements=50\n",
            "- [6] Document \"テキスト\" [value=\"a\rb\rc\" actions=[text]]\n",
            "- [23] Button \"新しいタブの追加\" [id=AddButton actions=[invoke]]\n",
        )
        .to_owned();
        assert_eq!(shorten_lines(&text, 400), text);
        // A line of exactly the cap is short enough; one character more is not.
        let at_cap = "あ".repeat(400);
        assert_eq!(shorten_lines(&at_cap, 400), at_cap);
        let over = "あ".repeat(401);
        assert!(shorten_lines(&over, 400).contains("chars omitted"));
        // The breaks stay where they were: a `\r` is part of its line, and a
        // `\n` still starts a new one.
        assert_eq!(shorten_lines(&over, 400).matches('\n').count(), 0);
        assert_eq!(
            shorten_lines(&format!("{over}\nshort"), 400)
                .matches('\n')
                .count(),
            1
        );
    }

    /// A row carrying a whole document keeps its head, says what it left out,
    /// and keeps the end that names the element and its actions.
    #[test]
    fn a_long_line_keeps_its_head_its_end_and_a_marker() {
        let line = format!(
            "- [6] Document \"テキスト エディター\" [value=\"{}\"] actions=[set_value,text,scroll]]",
            "a".repeat(14_000)
        );
        let chars = line.chars().count();
        let head: String = line.chars().take(400).collect();
        let tail: String = line.chars().skip(chars - LINE_TAIL_CHARS).collect();
        let shortened = shorten_lines(&line, 400);
        assert_eq!(
            shortened,
            format!(
                "{head} …[{} chars omitted] {tail}",
                chars - 400 - LINE_TAIL_CHARS
            )
        );
        assert!(tail.ends_with("actions=[set_value,text,scroll]]"));
        assert_eq!(shortened.lines().count(), 1);
    }

    /// Counting is in characters, so a Japanese line is cut where an ASCII one
    /// would be and no character is torn in half.
    #[test]
    fn shortening_counts_characters_not_bytes() {
        let line = format!(
            "- [6] Document \"テキスト\" [value=\"{}\"",
            "あ".repeat(1_000)
        );
        let chars = line.chars().count();
        let shortened = shorten_lines(&line, 120);
        let head: String = line.chars().take(120).collect();
        assert!(shortened.starts_with(&head));
        assert!(shortened.contains(&format!(" …[{} chars omitted]", chars - 120)));
        // The tail is kept in characters too, and each is a whole one.
        let line = format!(
            "- [6] Document \"テキスト\" [value=\"{}\"]",
            "あ".repeat(1_000)
        );
        let shortened = shorten_lines(&line, 120);
        let tail: String = line
            .chars()
            .skip(line.chars().count() - LINE_TAIL_CHARS)
            .collect();
        assert!(shortened.ends_with(&tail));
        assert!(shortened.len() > shortened.chars().count());
    }

    /// A line that ends in anything but a row's closing keeps no tail, so its
    /// head gets the room instead.
    #[test]
    fn a_line_that_does_not_close_like_a_row_keeps_no_tail() {
        let line = format!("- a value that runs on: {}", "b".repeat(5_000));
        let shortened = shorten_lines(&line, 200);
        let head: String = line.chars().take(200).collect();
        assert_eq!(
            shortened,
            format!("{head} …[{} chars omitted]", line.chars().count() - 200)
        );
    }

    /// A window tree shaped like the one a real Notepad window answered with:
    /// header lines, short rows, one row carrying a whole document with `\r`
    /// inside it, and then the rows after it, ending with the button that adds
    /// a tab. The host keeps only the first 12,000 bytes of a tool output, so
    /// that is what the shortened result has to fit into, with the rows after
    /// the document still readable.
    #[test]
    fn a_notepad_window_tree_fits_what_the_host_keeps() {
        let mut state = String::from(
            "window_id=111111 pid=2222 elements=50 snapshot_id=s00000001\n\
             element_token for row [N] = s00000001:N (row [1] is \"s00000001:1\")\n\n\
             - Window \"notes.txt - メモ帳\"\n  \
             - [0] Pane [id=ScrollViewer actions=[scroll]]\n    \
             - [1] ScrollBar \"垂直\" [id=VerticalScrollBar actions=[set_value]]\n",
        );
        // One row holds the whole file, its own breaks written as `\r`.
        state.push_str("- [6] Document \"テキスト エディター\" [value=\"");
        for line in 0..420 {
            state.push_str(&format!("line {line}: the editor shows this text\r"));
        }
        state.push_str("the end of the text\" actions=[set_value,text,scroll]]\n");
        for row in [
            "- [7] ScrollBar \"垂直\" [id=NonClientVerticalScrollBar actions=[set_value]]",
            "- [22] Button \"タブを閉じる\" [id=CloseButton actions=[invoke]]",
            "- [23] Button \"新しいタブの追加\" [id=AddButton actions=[invoke]]",
            "- [24] MenuItem \"ファイル\" [id=File actions=[invoke,expand]]",
        ] {
            state.push_str("      ");
            state.push_str(row);
            state.push('\n');
        }
        // The document's own row is the one that does not fit as it stands.
        let document = state
            .lines()
            .find(|line| line.contains("Document"))
            .expect("the document row");
        assert!(
            document.chars().count() > 14_000,
            "{} chars",
            document.chars().count()
        );
        assert!(state.len() > 12_000);

        let shortened = shorten_lines(&state, 400);
        assert!(shortened.len() < 12_000, "{} bytes", shortened.len());
        assert!(shortened.contains("chars omitted]"), "the marker");
        // What the model needs is after the document, and it is all there.
        assert_eq!(
            shortened.matches('\n').count(),
            state.matches('\n').count(),
            "no row is lost or added"
        );
        for row in [
            "[id=CloseButton actions=[invoke]]",
            "[id=AddButton actions=[invoke]]",
            "[id=File actions=[invoke,expand]]",
        ] {
            assert!(shortened.contains(row), "{row}");
        }
        // The document row keeps its name, its actions and a head of the file.
        assert!(
            shortened
                .contains("- [6] Document \"テキスト エディター\" [value=\"line 0: the editor")
        );
        assert!(
            shortened.lines().any(|line| line.contains("Document")
                && line.ends_with("actions=[set_value,text,scroll]]"))
        );
    }
}
