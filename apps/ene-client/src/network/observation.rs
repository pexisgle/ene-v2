mod touch;

use super::*;
use std::sync::Arc;

type DeviceClient = w::ClientServiceClient<HttpClient>;

/// How often the foreground window is sampled.
const SAMPLE: Duration = Duration::from_secs(5);
/// How often an unchanged screen is reported again, so the host keeps a pulse.
const SCREEN_SAMPLE: Duration = Duration::from_secs(20);
/// Idle past this many seconds counts as away from the machine.
const IDLE_THRESHOLD: u64 = 120;

/// The `eye.watch` rule the host last registered, if any.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Watch {
    target_pattern: String,
    match_kind: MatchKind,
    notify_on: NotifyOn,
    enabled: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MatchKind {
    Title,
    AppId,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NotifyOn {
    Focus,
    Blur,
    TitleChange,
}

impl NotifyOn {
    fn name(self) -> &'static str {
        match self {
            Self::Focus => "focus",
            Self::Blur => "blur",
            Self::TitleChange => "title_change",
        }
    }
}

impl Watch {
    /// Parses the rule the host dispatched; a disabled rule clears the watch.
    pub(crate) fn parse(args: &Value) -> Result<Option<Self>> {
        let watch: Self = serde_json::from_value(args.clone())?;
        Ok(watch.enabled.then_some(watch))
    }

    /// Whether the observed window matches this rule's target.
    ///
    /// The schema documents `target_pattern` as a substring or regular
    /// expression, so it is compiled case-insensitively and falls back to a
    /// substring when it is not valid regex. A pattern that matches nothing is
    /// the model's mistake, not a reason to fail the operation.
    fn matches(&self, window: &ene_platform_os::Window) -> bool {
        let subject = match self.match_kind {
            MatchKind::Title => &window.title,
            MatchKind::AppId => &window.app_id,
        };
        match regex::RegexBuilder::new(&self.target_pattern)
            .case_insensitive(true)
            .build()
        {
            Ok(pattern) => pattern.is_match(subject),
            Err(_) => subject
                .to_lowercase()
                .contains(&self.target_pattern.to_lowercase()),
        }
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
        if !self.enabled {
            return None;
        }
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

/// The rule the host registered; `None` means nothing is watched.
pub(crate) type WatchState = Arc<parking_lot::Mutex<Option<Watch>>>;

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
        crate::observe_linux::Observer::open().is_some()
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
        schema_json: json!({
            "type": "object",
            "properties": {
                "target_pattern": {
                    "type": "string",
                    "description": "A substring or regular expression matched against the window title or app id.",
                },
                "match_kind": {"type": "string", "enum": ["title", "app_id"]},
                "notify_on": {"type": "string", "enum": ["focus", "blur", "title_change"]},
                "enabled": {"type": "boolean"},
            },
            "required": ["target_pattern", "match_kind", "notify_on", "enabled"],
            "additionalProperties": false,
        })
        .to_string(),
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
        observation["watch"] = json!(trigger.name());
    }
    observation.to_string()
}

/// The channels the observer reacts to: who is watching, the desktop toggle,
/// the loaded plugins and the `eye.watch` rule the host registered.
pub(super) struct Sources {
    pub(super) active: watch::Receiver<Vec<w::Activation>>,
    pub(super) enabled: watch::Receiver<bool>,
    pub(super) access: watch::Receiver<DeviceAccess>,
    pub(super) touches: tokio::sync::broadcast::Receiver<crate::renderer::AvatarTouch>,
    pub(super) plugins: watch::Receiver<Arc<[crate::plugins::ClientPlugin]>>,
    pub(super) watch: WatchState,
}

impl Sources {
    /// The generations that watch this device; empty while observation is off.
    fn targets(&self, device: &str) -> Vec<u64> {
        if self.stale() {
            return Vec::new();
        }
        self.active
            .borrow()
            .iter()
            .filter(|active| active.device_id == device)
            .map(|active| active.generation)
            .collect()
    }

    /// Whether the toggle or the activation list moved while a sample was out.
    fn stale(&self) -> bool {
        !self.access.borrow().eyes
            || !*self.enabled.borrow()
            || self.enabled.has_changed().unwrap_or(true)
            || self.access.has_changed().unwrap_or(true)
            || self.active.has_changed().unwrap_or(true)
    }

    /// The transition this window represents, if the `eye.watch` rule fired.
    fn trigger(
        &self,
        previous: Option<&ene_platform_os::Window>,
        window: &ene_platform_os::Window,
    ) -> Option<NotifyOn> {
        self.watch
            .lock()
            .as_ref()
            .and_then(|rule| rule.fires(previous, window))
    }
}

/// What the previous round saw, so an unchanged screen is not reported twice.
#[derive(Default)]
struct Progress {
    sample: Option<Sample>,
    window: Option<ene_platform_os::Window>,
    reported: Option<tokio::time::Instant>,
    #[cfg(target_os = "linux")]
    observer: Option<crate::observe_linux::Observer>,
    #[cfg(target_os = "linux")]
    lock: Option<ene_platform_os::screen_lock::ScreenLock>,
}

impl Progress {
    /// Forgets the last report so the next round is sent in full.
    fn forget(&mut self) {
        self.sample = None;
        self.window = None;
        self.reported = None;
    }

    async fn darkened(
        &mut self,
        sources: &Sources,
        clients: &DeviceClient,
        device: &str,
        targets: &[u64],
    ) {
        if self.sample.is_some() {
            report_observation(sources, clients, device, targets, ("", ""), None).await;
        }
        self.restart();
    }

    /// Forgets the last report and drops the observer with it.
    fn restart(&mut self) {
        self.forget();
        #[cfg(target_os = "linux")]
        {
            self.observer = None;
        }
    }

    /// A Wayland lock surface can leave the last toplevel marked as active.
    async fn unlocked(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        if crate::computer::portal_session() {
            return tokio::time::timeout(Duration::from_secs(2), async {
                if self.lock.is_none() {
                    self.lock = ene_platform_os::screen_lock::ScreenLock::open().await;
                }
                if let Some(lock) = &self.lock {
                    match lock.active().await {
                        Some(locked) => return !locked,
                        None => self.lock = None,
                    }
                }
                false
            })
            .await
            .unwrap_or(false);
        }
        true
    }

    /// Reads the foreground window through the channel this platform allows.
    fn observation(&mut self, unlocked: bool) -> ene_platform_os::Observation {
        if !unlocked {
            #[cfg(target_os = "linux")]
            {
                self.observer = None;
            }
            return ene_platform_os::Observation::default();
        }
        #[cfg(target_os = "linux")]
        {
            // On Wayland the observer only opens through the compositor's
            // toplevel protocol: a session without it stays unobserved
            // instead of quietly falling back to XWayland, and the
            // screenshot portal is never bypassed.
            if self.observer.is_none() {
                self.observer = crate::observe_linux::Observer::open();
            }
            self.observer
                .as_mut()
                .map_or_default(crate::observe_linux::Observer::observe)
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
    clients: DeviceClient,
    device: String,
    mut sources: Sources,
    stop: CancellationToken,
) {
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
                progress.restart();
            }
            changed = sources.enabled.changed() => {
                if changed.is_err() { break; }
                sources.touches = sources.touches.resubscribe();
                progress.restart();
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
                if let Ok(touch) = report && !sources.stale() && progress.unlocked().await {
                    touch::report_touch(&clients, &device, &sources, touch, &mut last_touch).await;
                }
            }
            _ = samples.tick() => {
                if !sample_once(&clients, &device, &mut sources, &mut progress, &stop).await {
                    break;
                }
            }
        }
    }
}

/// Returns `false` if the session ended during the sample.
async fn sample_once(
    clients: &DeviceClient,
    device: &str,
    sources: &mut Sources,
    progress: &mut Progress,
    stop: &CancellationToken,
) -> bool {
    let targets = sources.targets(device);
    if targets.is_empty() {
        return true;
    }
    let unlocked = progress.unlocked().await;
    let observation = progress.observation(unlocked);
    let ene_platform_os::ObservedWindow::Window(window) = observation.window else {
        // A locked or unreadable desktop stops the periodic reports; the host
        // is told once that the screen went dark.
        progress.darkened(sources, clients, device, &targets).await;
        return true;
    };
    let sample = Sample {
        application: window.app_id.clone(),
        title: window.title.clone(),
        idle: observation.idle_seconds.map(|idle| idle >= IDLE_THRESHOLD),
    };
    let trigger = sources.trigger(progress.window.as_ref(), &window);
    let periodic = progress
        .reported
        .is_none_or(|at: tokio::time::Instant| at.elapsed() >= SCREEN_SAMPLE);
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
    if !progress.unlocked().await {
        progress.darkened(sources, clients, device, &targets).await;
        return true;
    }
    report_observation(
        sources,
        clients,
        device,
        &targets,
        (&text, &interpretation),
        frame.as_ref(),
    )
    .await;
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

async fn report_observation(
    sources: &Sources,
    clients: &DeviceClient,
    device: &str,
    targets: &[u64],
    (text, interpretation): (&str, &str),
    frame: Option<&w::ScreenFrame>,
) {
    for &generation in targets {
        if sources.stale() {
            return;
        }
        let _stale = clients
            .report_perception(w::Perception {
                device_id: device.into(),
                generation,
                observation: text.into(),
                interpretation: interpretation.into(),
                frame: frame.cloned().into(),
                ..Default::default()
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn window(title: &str) -> ene_platform_os::Window {
        ene_platform_os::Window {
            title: title.into(),
            app_id: "code.exe".into(),
        }
    }

    fn watch(notify_on: &str) -> Watch {
        serde_json::from_str(&format!(
            r#"{{"target_pattern":"ene","match_kind":"title","notify_on":"{notify_on}","enabled":true}}"#
        ))
        .expect("a parsed watch rule")
    }

    #[test]
    fn a_locked_screen_produces_no_foreground_window() {
        let mut progress = Progress::default();
        assert!(!matches!(
            progress.observation(false).window,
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
        let focus = watch("focus");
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
        let blur = watch("blur");
        assert_eq!(
            blur.fires(Some(&window("ene")), &window("other")),
            Some(NotifyOn::Blur)
        );
        assert_eq!(blur.fires(Some(&window("other")), &window("ene")), None);
        let title = watch("title_change");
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
    fn a_disabled_watch_rule_clears_the_rule() {
        let cleared = Watch::parse(&json!({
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
        assert_eq!(
            schema["required"],
            json!(["target_pattern", "match_kind", "notify_on", "enabled"])
        );
    }
}
