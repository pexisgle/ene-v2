//! Foreground-window observation: the `eye.watch` rules, the periodic sample
//! and the avatar touches the renderer reports.

use super::*;
use std::sync::Arc;

type Outbox = mpsc::UnboundedSender<w::DeviceMessage>;

/// How often the foreground window is sampled.
const SAMPLE: Duration = Duration::from_secs(5);
/// How often an unchanged screen is reported again, so the host keeps a pulse.
const SCREEN_SAMPLE: Duration = Duration::from_secs(20);
/// Idle past this many seconds counts as away from the machine.
const IDLE_THRESHOLD: u64 = 120;
/// Interactions of one companion closer together than this are one report.
const TOUCH_INTERVAL: Duration = Duration::from_millis(500);

/// The `eye.watch` rule exactly as the host dispatches it.
#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Rule {
    /// A substring or regular expression matched against the window title or app id.
    target_pattern: String,
    match_kind: MatchKind,
    notify_on: NotifyOn,
    enabled: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MatchKind {
    Title,
    AppId,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NotifyOn {
    Focus,
    Blur,
    TitleChange,
}

/// A rule's target, compiled once when the host registers the rule.
///
/// The schema documents `target_pattern` as a substring or regular expression,
/// so it is compiled case-insensitively and kept as a substring when it is not
/// valid regex. A pattern that matches nothing is the model's mistake, not a
/// reason to fail the operation.
enum Target {
    Pattern(regex::Regex),
    Text(String),
}

impl Target {
    fn new(pattern: &str) -> Self {
        regex::RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .map_or_else(|_| Self::Text(pattern.to_lowercase()), Self::Pattern)
    }

    fn is_match(&self, subject: &str) -> bool {
        match self {
            Self::Pattern(pattern) => pattern.is_match(subject),
            Self::Text(text) => subject.to_lowercase().contains(text),
        }
    }
}

/// One rule the host registered.
pub(crate) struct Watch {
    match_kind: MatchKind,
    notify_on: NotifyOn,
    target: Target,
}

impl Watch {
    /// Parses the rule the host dispatched; a disabled rule clears the watch.
    pub(crate) fn parse(args: Value) -> Result<Option<Self>> {
        let rule: Rule = serde_json::from_value(args)?;
        if !rule.enabled {
            return Ok(None);
        }
        Ok(Some(Self {
            match_kind: rule.match_kind,
            notify_on: rule.notify_on,
            target: Target::new(&rule.target_pattern),
        }))
    }

    /// Whether the observed window matches this rule's target.
    fn matches(&self, window: &ene_platform_os::Window) -> bool {
        self.target.is_match(match self.match_kind {
            MatchKind::Title => &window.title,
            MatchKind::AppId => &window.app_id,
        })
    }

    /// The transition this sample represents, if the rule fired.
    ///
    /// The comparison is against the window of the last report, so a rule
    /// wakes the host on entry and exit rather than on every sample.
    fn fires(
        &self,
        previous: Option<&ene_platform_os::Window>,
        window: &ene_platform_os::Window,
    ) -> Option<NotifyOn> {
        let matched = self.matches(window);
        let was_matched = previous.is_some_and(|last| self.matches(last));
        let fired = match self.notify_on {
            NotifyOn::Focus => matched && !was_matched,
            NotifyOn::Blur => !matched && was_matched,
            NotifyOn::TitleChange => {
                matched
                    && previous.is_some_and(|last| {
                        last.app_id == window.app_id && last.title != window.title
                    })
            }
        };
        fired.then_some(self.notify_on)
    }
}

/// The rules of every companion on this device, by the id the host gave them.
#[derive(Default)]
pub(crate) struct Watches(Vec<(String, Watch)>);

impl Watches {
    /// The list the host sent; a rule this device cannot read is skipped.
    pub(crate) fn parse(rules: &w::WatchRules) -> Self {
        Self(
            rules
                .rules
                .iter()
                .filter_map(|rule| {
                    let args = serde_json::from_str(&rule.arguments_json).ok()?;
                    Some((rule.id.clone(), Watch::parse(args).ok()??))
                })
                .collect(),
        )
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// The first transition this window represents and every rule it fired.
    fn fired(
        &self,
        previous: Option<&ene_platform_os::Window>,
        window: &ene_platform_os::Window,
    ) -> (Option<NotifyOn>, Vec<String>) {
        let mut first = None;
        let mut ids = Vec::new();
        for (id, rule) in &self.0 {
            if let Some(notify_on) = rule.fires(previous, window) {
                first.get_or_insert(notify_on);
                ids.push(id.clone());
            }
        }
        (first, ids)
    }
}

/// The rules the host registered; empty means nothing is watched.
pub(crate) type WatchState = Arc<parking_lot::Mutex<Watches>>;

/// Whether this desktop can provide the foreground window required by `eye.watch`.
pub(crate) fn supported() -> bool {
    #[cfg(windows)]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        // Opening an observer is the probe: a compositor without the
        // toplevel protocol is reported as unsupported.
        ene_platform_os::observe_linux::Observer::open().is_some()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        false
    }
}

/// The `eye.watch` declaration this client publishes when the eyes are on.
pub(crate) fn watch_capability() -> w::Capability {
    w::Capability {
        name: "eye.watch".into(),
        description: "Watch for a window becoming active, losing focus, or changing title, and \
                      report it as soon as it matches."
            .into(),
        schema_json: capability_schema::<Rule>().to_string(),
        read_only: true,
        ..Default::default()
    }
}

/// One foreground-window sample, compared to decide whether to report.
#[derive(Clone, PartialEq)]
struct Sample {
    application: String,
    title: String,
    idle: Option<bool>,
}

/// The observation the host stores, with the active window's title.
fn observation_text(sample: &Sample, trigger: Option<NotifyOn>) -> String {
    let mut observation = json!({
        "application": sample.application,
        "title": sample.title,
        "idle": sample.idle,
    });
    if let Some(trigger) = trigger {
        observation["watch"] = json!(trigger);
    }
    observation.to_string()
}

/// The channels the observer reacts to: who is watching, the desktop toggle,
/// the loaded plugins and the `eye.watch` rule the host registered.
pub(super) struct Sources {
    pub(super) active: watch::Receiver<Vec<w::Activation>>,
    pub(super) enabled: watch::Receiver<bool>,
    pub(super) access: watch::Receiver<DeviceAccess>,
    pub(super) touches: tokio::sync::broadcast::Receiver<crate::overlay::renderer::AvatarTouch>,
    pub(super) plugins: watch::Receiver<Arc<[crate::plugins::ClientPlugin]>>,
    pub(super) watch: WatchState,
    /// The desktop lock state the client's one lock watcher publishes.
    #[cfg(target_os = "linux")]
    pub(super) screen_lock: crate::screen_lock::LockState,
}

impl Sources {
    /// Whether a companion on this device watches it now.
    fn watching(&self, device: &str) -> bool {
        !self.stale()
            && self
                .active
                .borrow()
                .iter()
                .any(|active| active.device_id == device)
    }

    /// Whether the desktop is showing this session rather than a lock surface.
    ///
    /// A Wayland lock surface can leave the last toplevel marked as active, so
    /// a Wayland session is asked about the lock before the observer is
    /// trusted, and an unknown lock state counts as locked.
    fn unlocked(&self) -> bool {
        #[cfg(target_os = "linux")]
        if ene_platform_os::computer::wayland_session() {
            return shows_session(*self.screen_lock.borrow());
        }
        true
    }

    /// Whether the toggle or the activation list moved while a sample was out.
    fn stale(&self) -> bool {
        !self.access.borrow().eyes
            || !*self.enabled.borrow()
            || self.enabled.has_changed().unwrap_or(true)
            || self.access.has_changed().unwrap_or(true)
            || self.active.has_changed().unwrap_or(true)
    }

    /// The transition this window represents and the rules it fired.
    fn trigger(
        &self,
        previous: Option<&ene_platform_os::Window>,
        window: &ene_platform_os::Window,
    ) -> (Option<NotifyOn>, Vec<String>) {
        self.watch.lock().fired(previous, window)
    }
}

/// Whether a lock state read on a portal session lets the observer be
/// trusted: only a lock service that answered "unlocked" does.
#[cfg(target_os = "linux")]
fn shows_session(locked: Option<bool>) -> bool {
    locked == Some(false)
}

/// The screen handles one session keeps open.
///
/// The sample and the interaction path both read the foreground window through
/// this value.
#[derive(Default)]
struct Screen {
    #[cfg(target_os = "linux")]
    observer: Option<ene_platform_os::observe_linux::Observer>,
}

impl Screen {
    /// Reads the foreground window through the channel this platform allows.
    fn observation(&mut self, unlocked: bool) -> ene_platform_os::Observation {
        if !unlocked {
            self.forget();
            return ene_platform_os::Observation::default();
        }
        #[cfg(target_os = "linux")]
        {
            // On Wayland the observer only opens through the compositor's
            // toplevel protocol: a session without it stays unobserved
            // instead of quietly falling back to XWayland, and the
            // screenshot portal is never bypassed.
            if self.observer.is_none() {
                self.observer = ene_platform_os::observe_linux::Observer::open();
            }
            self.observer
                .as_mut()
                .map_or_default(ene_platform_os::observe_linux::Observer::observe)
        }
        #[cfg(windows)]
        {
            ene_platform_os::observe()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            ene_platform_os::Observation::default()
        }
    }

    /// Drops the observer, so the next round re-reads the toplevel list.
    fn forget(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.observer = None;
        }
    }
}

/// What the previous round saw, so an unchanged screen is not reported twice.
#[derive(Default)]
struct Progress {
    sample: Option<Sample>,
    window: Option<ene_platform_os::Window>,
    reported: Option<tokio::time::Instant>,
}

impl Progress {
    /// Forgets the last report so the next round is sent in full.
    fn forget(&mut self) {
        self.sample = None;
        self.window = None;
        self.reported = None;
    }

    /// Tells the host once that the screen went dark, then starts over.
    fn darkened(&mut self, screen: &mut Screen, sources: &Sources, outbox: &Outbox) {
        if self.sample.is_some() {
            report_observation(sources, outbox, ("", ""), None, Vec::new());
        }
        self.forget();
        screen.forget();
    }
}

/// What asking the perception plugin about one sample produced.
enum Perception {
    /// Nothing to add: no plugin serves perception, or it declined.
    Plain,
    /// The plugin's own wording and its interpretation of the screen.
    Interpreted(String, String),
    /// A watched channel changed; the round restarts without reporting.
    Restarted,
    /// The session ended while the plugin was working.
    Stopped,
}

/// Samples the foreground window and reports what it sees to the host.
pub(super) async fn observe_enabled(
    outbox: Outbox,
    device: String,
    mut sources: Sources,
    stop: CancellationToken,
) {
    let mut screen = Screen::default();
    let mut progress = Progress::default();
    let mut last_touch = HashMap::new();
    let mut samples = tokio::time::interval_at(tokio::time::Instant::now() + SAMPLE, SAMPLE);
    samples.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            changed = sources.access.changed() => {
                if changed.is_err() { break; }
                sources.touches = sources.touches.resubscribe();
                progress.forget();
                screen.forget();
            }
            changed = sources.enabled.changed() => {
                if changed.is_err() { break; }
                sources.touches = sources.touches.resubscribe();
                progress.forget();
                screen.forget();
            }
            changed = sources.active.changed() => {
                if changed.is_err() { break; }
                sources.touches = sources.touches.resubscribe();
                progress.forget();
            }
            changed = sources.plugins.changed() => {
                if changed.is_err() { break; }
                progress.forget();
            }
            report = sources.touches.recv() => {
                if let Ok(touch) = report {
                    report_touch(&outbox, &device, &sources, touch, &mut last_touch);
                }
            }
            _ = samples.tick() => {
                if !sample_once(&outbox, &device, &mut sources, &mut screen, &mut progress, &stop).await {
                    break;
                }
            }
        }
    }
}

/// Returns `false` if the session ended during the sample.
async fn sample_once(
    outbox: &Outbox,
    device: &str,
    sources: &mut Sources,
    screen: &mut Screen,
    progress: &mut Progress,
    stop: &CancellationToken,
) -> bool {
    if !sources.watching(device) {
        return true;
    }
    // One screen read per round: the lock state, the window and the optional
    // frame all come from the same unlocked moment.
    let unlocked = sources.unlocked();
    let observation = screen.observation(unlocked);
    let ene_platform_os::ObservedWindow::Window(window) = observation.window else {
        // A locked or unreadable desktop stops the periodic reports; the host
        // is told once that the screen went dark.
        progress.darkened(screen, sources, outbox);
        return true;
    };
    let sample = Sample {
        application: window.app_id.clone(),
        title: window.title.clone(),
        idle: observation.idle_seconds.map(|idle| idle >= IDLE_THRESHOLD),
    };
    let (trigger, fired) = sources.trigger(progress.window.as_ref(), &window);
    let periodic = progress
        .reported
        .is_none_or(|at| at.elapsed() >= SCREEN_SAMPLE);
    if progress.sample.as_ref() == Some(&sample) && trigger.is_none() && !periodic {
        return true;
    }
    let (text, interpretation) = match perceive(sources, stop, &sample).await {
        Perception::Stopped => return false,
        Perception::Restarted => {
            sources.touches = sources.touches.resubscribe();
            progress.forget();
            return true;
        }
        Perception::Interpreted(text, interpretation) => (text, interpretation),
        Perception::Plain => (observation_text(&sample, trigger), String::new()),
    };
    if sources.stale() {
        return true;
    }
    let frame = if periodic {
        crate::computer::observe_frame().await
    } else {
        None
    };
    report_observation(sources, outbox, (&text, &interpretation), frame, fired);
    progress.sample = Some(sample);
    progress.window = Some(window);
    if periodic {
        progress.reported = Some(tokio::time::Instant::now());
    }
    true
}

/// Asks the perception plugin to interpret the window, keeping the plain text
/// when it is missing or declines.
async fn perceive(sources: &mut Sources, stop: &CancellationToken, sample: &Sample) -> Perception {
    let loaded = sources.plugins.borrow().clone();
    let Some(plugin) = loaded.iter().find(|plugin| plugin.serves_perception()) else {
        return Perception::Plain;
    };
    tokio::select! {
        () = stop.cancelled() => Perception::Stopped,
        _ = sources.access.changed() => Perception::Restarted,
        _ = sources.active.changed() => Perception::Restarted,
        _ = sources.enabled.changed() => Perception::Restarted,
        _ = sources.plugins.changed() => Perception::Restarted,
        result = plugin.observe(&sample.application, &sample.title, sample.idle, stop) => {
            match result {
                Ok((observed, inferred)) => Perception::Interpreted(observed, inferred),
                Err(_) => Perception::Plain,
            }
        }
    }
}

/// Sends the host this device's one report, unless observation was turned
/// off meanwhile.
fn report_observation(
    sources: &Sources,
    outbox: &Outbox,
    (text, interpretation): (&str, &str),
    frame: Option<w::ScreenFrame>,
    fired: Vec<String>,
) {
    if sources.stale() {
        return;
    }
    let report = w::Perception {
        observation: text.into(),
        interpretation: interpretation.into(),
        frame: frame.into(),
        fired,
        ..Default::default()
    };
    let payload = w::device_message::Payload::Perception(Box::new(report));
    let _closed = outbox.send(operations::message(payload));
}

/// Sends a click on a companion of this device, at most once per interval.
/// A touch needs no eyes: it is the person reaching out, not the screen.
fn report_touch(
    outbox: &Outbox,
    device: &str,
    sources: &Sources,
    touch: crate::overlay::renderer::AvatarTouch,
    last: &mut HashMap<String, tokio::time::Instant>,
) {
    // Only clicks reach the companion; picking a character up does not.
    let crate::overlay::renderer::Gesture::Click(region) = touch.gesture else {
        return;
    };
    let here = sources
        .active
        .borrow()
        .iter()
        .any(|entry| entry.device_id == device && entry.companion_id == touch.character);
    let now = tokio::time::Instant::now();
    last.retain(|_, previous| now.duration_since(*previous) < TOUCH_INTERVAL);
    if !here || last.contains_key(&touch.character) {
        return;
    }
    use crate::overlay::core::avatar::TouchRegion;
    let region = match region {
        Some(TouchRegion::Head) => "head",
        Some(TouchRegion::Body) => "body",
        None => "",
    };
    last.insert(touch.character.clone(), now);
    let payload = w::device_message::Payload::Touch(Box::new(w::Touch {
        companion_id: touch.character,
        region: region.into(),
        ..Default::default()
    }));
    let _closed = outbox.send(operations::message(payload));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(title: &str) -> ene_platform_os::Window {
        ene_platform_os::Window {
            title: title.into(),
            app_id: "code.exe".into(),
        }
    }

    fn rule(notify_on: &str) -> Watch {
        Watch::parse(json!({
            "target_pattern": "ene",
            "match_kind": "title",
            "notify_on": notify_on,
            "enabled": true,
        }))
        .expect("a parsed watch rule")
        .expect("an enabled rule")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_an_answered_unlock_shows_the_session() {
        assert!(shows_session(Some(false)));
        assert!(!shows_session(Some(true)));
        assert!(!shows_session(None));
    }

    #[test]
    fn a_locked_screen_produces_no_foreground_window() {
        let mut screen = Screen::default();
        assert!(!matches!(
            screen.observation(false).window,
            ene_platform_os::ObservedWindow::Window(_)
        ));
    }

    #[test]
    fn the_observation_carries_the_active_window_title() {
        let sample = Sample {
            application: "code.exe".into(),
            title: "main.rs — ene".into(),
            idle: Some(false),
        };
        let value: Value =
            serde_json::from_str(&observation_text(&sample, None)).expect("observation JSON");
        assert_eq!(value["title"].as_str(), Some("main.rs — ene"));
        assert_eq!(value["application"].as_str(), Some("code.exe"));
        assert_eq!(value["idle"], json!(false));
        assert!(value.get("watch").is_none());
    }

    #[test]
    fn a_trigger_names_the_watch_transition() {
        let sample = Sample {
            application: "code.exe".into(),
            title: "ene".into(),
            idle: None,
        };
        let value: Value = serde_json::from_str(&observation_text(&sample, Some(NotifyOn::Focus)))
            .expect("observation JSON");
        assert_eq!(value["watch"].as_str(), Some("focus"));
    }

    #[test]
    fn a_watch_rule_fires_only_on_the_watched_transition() {
        let focus = rule("focus");
        assert_eq!(
            focus.fires(None, &window("ene — main")),
            Some(NotifyOn::Focus)
        );
        assert_eq!(
            focus.fires(Some(&window("ene — main")), &window("ene — main")),
            None
        );
        assert_eq!(
            focus.fires(Some(&window("other")), &window("ene")),
            Some(NotifyOn::Focus)
        );
        let blur = rule("blur");
        assert_eq!(
            blur.fires(Some(&window("ene")), &window("other")),
            Some(NotifyOn::Blur)
        );
        assert_eq!(blur.fires(Some(&window("other")), &window("ene")), None);
        let title = rule("title_change");
        assert_eq!(
            title.fires(Some(&window("ene — a")), &window("ene — b")),
            Some(NotifyOn::TitleChange)
        );
        assert_eq!(
            title.fires(Some(&window("ene — a")), &window("ene — a")),
            None
        );
    }

    #[test]
    fn a_pattern_that_is_not_regex_is_matched_as_a_substring() {
        let substring = Watch::parse(json!({
            "target_pattern": "(unclosed",
            "match_kind": "title",
            "notify_on": "focus",
            "enabled": true,
        }))
        .expect("a parsed rule")
        .expect("an enabled rule");
        assert_eq!(
            substring.fires(None, &window("Code — (UNCLOSED group")),
            Some(NotifyOn::Focus)
        );
        let anchored = Watch::parse(json!({
            "target_pattern": "^ene\\b",
            "match_kind": "title",
            "notify_on": "focus",
            "enabled": true,
        }))
        .expect("a parsed rule")
        .expect("an enabled rule");
        assert_eq!(
            anchored.fires(None, &window("ENE — main")),
            Some(NotifyOn::Focus)
        );
        assert_eq!(anchored.fires(None, &window("the ene app")), None);
    }

    #[test]
    fn a_disabled_watch_rule_clears_the_rule() {
        let cleared = Watch::parse(json!({
            "target_pattern": "ene",
            "match_kind": "title",
            "notify_on": "focus",
            "enabled": false,
        }))
        .expect("a parsed rule");
        assert!(cleared.is_none());
    }

    #[test]
    fn the_watch_declaration_is_an_object_schema() {
        let capability = watch_capability();
        assert_eq!(capability.name, "eye.watch");
        let schema: Value = serde_json::from_str(&capability.schema_json).expect("schema JSON");
        assert_eq!(schema["type"], json!("object"));
        let validator = jsonschema::validator_for(&schema).expect("valid watch schema");
        let sample =
            json!({"target_pattern":"ene","match_kind":"title","notify_on":"focus","enabled":true});
        assert!(validator.is_valid(&sample));
        for field in ["target_pattern", "match_kind", "notify_on", "enabled"] {
            let mut missing = sample.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(!validator.is_valid(&missing));
        }
    }

    #[tokio::test]
    async fn a_touch_reaches_the_host_without_the_eyes() -> Result<()> {
        use crate::overlay::renderer::AvatarTouch;

        let (outbox, mut sent) = mpsc::unbounded_channel();
        let (_active, active) = watch::channel(vec![w::Activation {
            device_id: "local".into(),
            companion_id: "ene".into(),
            ..Default::default()
        }]);
        let (_ui, access) = watch::channel(DeviceAccess::new(false));
        let (_host, enabled) = watch::channel(false);
        let (_events, touches) = tokio::sync::broadcast::channel(1);
        let (_plugins, plugins) = watch::channel(Arc::from([]));
        let sources = Sources {
            active,
            access,
            enabled,
            touches,
            plugins,
            watch: WatchState::default(),
            #[cfg(target_os = "linux")]
            screen_lock: watch::channel(None).1,
        };
        let touch = |character: &str| AvatarTouch {
            character: character.into(),
            gesture: crate::overlay::renderer::Gesture::Click(Some(
                crate::overlay::core::avatar::TouchRegion::Body,
            )),
        };
        let mut last = HashMap::new();
        report_touch(&outbox, "local", &sources, touch("ene"), &mut last);
        let Some(w::device_message::Payload::Touch(sent_touch)) = sent.try_recv()?.payload else {
            anyhow::bail!("the touch was not sent");
        };
        assert_eq!(
            (sent_touch.companion_id.as_str(), sent_touch.region.as_str()),
            ("ene", "body")
        );
        // A second click within the interval, or on a companion elsewhere, stays here.
        report_touch(&outbox, "local", &sources, touch("ene"), &mut last);
        report_touch(
            &outbox,
            "local",
            &sources,
            touch("other"),
            &mut HashMap::new(),
        );
        assert!(sent.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn every_rule_a_window_fires_is_reported() {
        let rule = |id: &str, target: &str| w::WatchRule {
            id: id.into(),
            arguments_json: json!({
                "target_pattern": target,
                "match_kind": "title",
                "notify_on": "focus",
                "enabled": true,
            })
            .to_string(),
            ..Default::default()
        };
        let watches = Watches::parse(&w::WatchRules {
            rules: vec![rule("a", "ene"), rule("b", "main"), rule("c", "other")],
            ..Default::default()
        });
        let (first, fired) = watches.fired(None, &window("ene — main"));
        assert_eq!(first, Some(NotifyOn::Focus));
        assert_eq!(fired, ["a", "b"]);
    }
}
