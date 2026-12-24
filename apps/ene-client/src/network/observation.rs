//! What this device notices by itself: the window in front, while the person
//! lets their companion see it, and clicks on a companion.

use super::operations::{Outbox, message};
use crate::{
    overlay::{Gesture, Touch},
    plugins::Running,
    screen::ScreenState,
};
use ene_platform_os::{Observer, Window, capture};
use ene_rpc::{self as w, device_message::Payload};
use ene_workspace::picture;
use serde_json::json;
use std::{collections::HashMap, time::Duration};
use tokio::{
    sync::{
        broadcast::{self, error::RecvError},
        watch,
    },
    time::Instant,
};

/// How often the window in front is read.
const SAMPLE: Duration = Duration::from_secs(5);
/// How often an unchanged screen is reported again, with a picture, so the host
/// keeps a pulse.
const PICTURE: Duration = Duration::from_secs(20);
/// No input for this many seconds counts as being away from the machine.
const IDLE_THRESHOLD: u64 = 120;
/// Clicks on one companion closer together than this are one touch.
const TOUCH_INTERVAL: Duration = Duration::from_millis(500);

/// A pattern the host's schema calls a substring or a regular expression: one
/// that is not a valid expression is looked for as it is.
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

/// When a companion asked to be told about a window.
struct Rule {
    id: String,
    subject: fn(&Window) -> &str,
    target: Target,
    trigger: Trigger,
}

#[derive(Clone, Copy)]
enum Trigger {
    Focus,
    Blur,
    TitleChange,
}

impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Self::Focus => "focus",
            Self::Blur => "blur",
            Self::TitleChange => "title_change",
        }
    }
}

impl Rule {
    /// `None` for a rule this build does not know.
    fn parse(rule: &w::WatchRule) -> Option<Self> {
        Some(Self {
            id: rule.id.clone(),
            subject: match rule.match_kind.as_known()? {
                w::WatchMatch::Title => |window| &window.title,
                w::WatchMatch::AppId => |window| &window.app_id,
                w::WatchMatch::Unspecified => return None,
            },
            target: Target::new(&rule.target_pattern),
            trigger: match rule.notify_on.as_known()? {
                w::WatchTrigger::Focus => Trigger::Focus,
                w::WatchTrigger::Blur => Trigger::Blur,
                w::WatchTrigger::TitleChange => Trigger::TitleChange,
                w::WatchTrigger::Unspecified => return None,
            },
        })
    }

    fn matches(&self, window: &Window) -> bool {
        self.target.is_match((self.subject)(window))
    }

    /// Whether going from the window reported last to this one is what the rule
    /// waits for, so it fires once rather than on every sample.
    fn fires(&self, before: Option<&Window>, now: &Window) -> bool {
        let matched = before.is_some_and(|before| self.matches(before));
        match self.trigger {
            Trigger::Focus => self.matches(now) && !matched,
            Trigger::Blur => !self.matches(now) && matched,
            Trigger::TitleChange => {
                self.matches(now)
                    && before.is_some_and(|before| {
                        before.app_id == now.app_id && before.title != now.title
                    })
            }
        }
    }
}

/// The rules of every companion on this device.
#[derive(Default)]
pub(super) struct Rules(Vec<Rule>);

impl Rules {
    pub(super) fn parse(rules: &w::WatchRules) -> Self {
        Self(rules.rules.iter().filter_map(Rule::parse).collect())
    }

    fn fired(&self, before: Option<&Window>, now: &Window) -> Vec<&Rule> {
        let rules = self.0.iter();
        rules.filter(|rule| rule.fires(before, now)).collect()
    }
}

/// Whether this desktop can tell which window is in front: a Wayland compositor
/// may not.
pub(super) fn supported() -> bool {
    Observer::open().is_some()
}

/// The sense this desktop declares while the eyes are on: it reports by itself,
/// and nothing calls it.
pub(super) fn sense() -> w::Capability {
    w::Capability {
        name: "eye.sense".into(),
        title: "画面を見る".into(),
        source: "本体".into(),
        sense: true,
        schema_json: json!({"type": "object"}).to_string(),
        ..Default::default()
    }
}

/// What the person has in front of them.
#[derive(Clone, PartialEq)]
struct Sample {
    window: Window,
    /// Whether they are away, where the platform knows.
    idle: Option<bool>,
}

impl Sample {
    /// The most characters kept of a window's title and of its application. However
    /// they are escaped, a report has room for both.
    const MAX_NAME: usize = 300;

    fn new(window: &Window, idle_seconds: Option<u64>) -> Self {
        let short = |name: &str| name.chars().take(Self::MAX_NAME).collect();
        Self {
            window: Window {
                title: short(&window.title),
                app_id: short(&window.app_id),
            },
            idle: idle_seconds.map(|idle| idle >= IDLE_THRESHOLD),
        }
    }

    /// The observation the host stores when no plugin words it.
    fn text(&self, fired: &[&Rule]) -> String {
        let mut observation = json!({
            "application": self.window.app_id,
            "title": self.window.title,
            "idle": self.idle,
        });
        if let Some(rule) = fired.first() {
            observation["watch"] = json!(rule.trigger.name());
        }
        observation.to_string()
    }
}

/// What the host was told last.
struct Reported {
    sample: Sample,
    pictured: Instant,
}

/// Reports the window in front for as long as a companion here may see it.
pub(super) struct Eyes {
    pub outbox: Outbox,
    pub device: String,
    /// Whether the person turned the eyes on here and granted them at the host.
    pub open: watch::Receiver<bool>,
    pub activations: watch::Receiver<Vec<w::Activation>>,
    pub rules: watch::Receiver<Rules>,
    pub plugins: watch::Receiver<Running>,
    pub screen: ScreenState,
}

impl Eyes {
    /// Every change of who may see what starts over, so nothing read before it
    /// is reported after it.
    pub(super) async fn run(self) {
        let (mut open, mut activations) = (self.open.clone(), self.activations.clone());
        let mut plugins = self.plugins.clone();
        loop {
            let here = |active: &w::Activation| active.device_id == self.device;
            let watching =
                *open.borrow_and_update() && activations.borrow_and_update().iter().any(here);
            plugins.mark_unchanged();
            let changed = tokio::select! {
                biased;
                changed = open.changed() => changed,
                changed = activations.changed() => changed,
                changed = plugins.changed() => changed,
                () = self.look(), if watching => return,
            };
            if changed.is_err() {
                return;
            }
        }
    }

    async fn look(&self) {
        let mut observer = Observer::open();
        let mut reported: Option<Reported> = None;
        let mut samples = tokio::time::interval_at(Instant::now() + SAMPLE, SAMPLE);
        samples.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            samples.tick().await;
            let observation = observer.as_mut().map_or_default(Observer::observe);
            let Some(window) = observation.window.filter(|_| self.unlocked()) else {
                // The host hears once that there is nothing to see.
                if reported.take().is_some() {
                    self.report(w::Perception::default());
                }
                continue;
            };
            let sample = Sample::new(&window, observation.idle_seconds);
            reported = Some(self.see(sample, reported).await);
        }
    }

    /// Reports `sample` when it differs from the last one, fires a rule, or the
    /// host has gone without a picture for a while.
    async fn see(&self, sample: Sample, last: Option<Reported>) -> Reported {
        let before = last.as_ref().map(|last| &last.sample);
        // The rules stay borrowed only until the first wait.
        let (fired, plain) = {
            let rules = self.rules.borrow();
            let fired = rules.fired(before.map(|before| &before.window), &sample.window);
            let ids: Vec<String> = fired.iter().map(|rule| rule.id.clone()).collect();
            (ids, sample.text(&fired))
        };
        let pictured = last.as_ref().map(|last| last.pictured);
        let due = pictured.is_none_or(|at| at.elapsed() >= PICTURE);
        if let Some(last) = last
            && last.sample == sample
            && fired.is_empty()
            && !due
        {
            return last;
        }
        let (observation, interpretation) = self.interpret(&sample, plain).await;
        let frame = if due { picture().await } else { None };
        self.report(w::Perception {
            observation,
            interpretation,
            frame: frame.into(),
            fired,
            ..Default::default()
        });
        Reported {
            sample,
            pictured: pictured.filter(|_| !due).unwrap_or_else(Instant::now),
        }
    }

    /// How a plugin words the sample and reads it, or `plain` where none does.
    async fn interpret(&self, sample: &Sample, plain: String) -> (String, String) {
        let plugins = self.plugins.borrow().clone();
        let Some(plugin) = plugins.iter().find(|plugin| plugin.serves_perception()) else {
            return (plain, String::new());
        };
        let Sample { window, idle } = sample;
        plugin
            .observe(&window.app_id, &window.title, *idle)
            .await
            .unwrap_or_else(|error| {
                tracing::debug!(%error, "a plugin did not interpret the window");
                (plain, String::new())
            })
    }

    fn report(&self, perception: w::Perception) {
        let payload = Payload::Perception(Box::new(perception));
        let _closed = self.outbox.send(message(payload));
    }

    /// Whether the desktop shows this session rather than its lock screen.
    fn unlocked(&self) -> bool {
        // A Wayland lock surface can leave the last window marked as active, so
        // there only the word that the screen is unlocked lets it be trusted.
        let locked = self.screen.borrow().locked;
        !locked.unwrap_or_else(ene_platform_os::wayland_session)
    }
}

/// A picture of the screen in front, where the system gives one without asking
/// the person.
async fn picture() -> Option<w::ScreenFrame> {
    if !capture::available() {
        return None;
    }
    let take = || picture::encode(&picture::shrink(capture::screen_in_front()?));
    let taken = tokio::task::spawn_blocking(take).await.ok()?;
    let taken = taken.inspect_err(|error| tracing::debug!(%error, "no picture was taken"));
    Some(w::ScreenFrame::new(taken.ok()?))
}

/// Tells the host when the person clicks a companion of this device. That needs
/// no eyes: it is the person reaching out, not the screen.
pub(super) async fn feel(
    outbox: Outbox,
    device: String,
    activations: watch::Receiver<Vec<w::Activation>>,
    mut touches: broadcast::Receiver<Touch>,
) {
    let mut last = HashMap::<String, Instant>::new();
    loop {
        let touch = match touches.recv().await {
            Ok(touch) => touch,
            Err(RecvError::Lagged(_)) => continue,
            Err(RecvError::Closed) => return,
        };
        // Picking a character up says nothing to its companion.
        let Gesture::Click(region) = touch.gesture else {
            continue;
        };
        let character = touch.character;
        last.retain(|_, at| at.elapsed() < TOUCH_INTERVAL);
        let lives =
            |active: &w::Activation| active.device_id == device && active.companion_id == character;
        if last.contains_key(&character) || !activations.borrow().iter().any(lives) {
            continue;
        }
        last.insert(character.clone(), Instant::now());
        let payload = Payload::Touch(Box::new(w::Touch {
            companion_id: character,
            region: region.name().into(),
            ..Default::default()
        }));
        let _closed = outbox.send(message(payload));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::TouchRegion;
    use anyhow::Result;
    use serde_json::Value;
    use tokio::sync::mpsc;

    fn window(title: &str) -> Window {
        Window {
            title: title.into(),
            app_id: "code.exe".into(),
        }
    }

    fn watched(id: &str, target: &str, notify_on: w::WatchTrigger) -> w::WatchRule {
        w::WatchRule {
            id: id.into(),
            target_pattern: target.into(),
            match_kind: w::WatchMatch::Title.into(),
            notify_on: notify_on.into(),
            ..Default::default()
        }
    }

    /// Whether a rule fires going from one title to the next.
    fn fires(target: &str, on: w::WatchTrigger, before: Option<&str>, now: &str) -> bool {
        let rule = Rule::parse(&watched("a", target, on)).expect("a rule this device reads");
        rule.fires(before.map(window).as_ref(), &window(now))
    }

    #[test]
    fn a_rule_fires_only_on_the_change_it_waits_for() {
        let (focus, blur) = (w::WatchTrigger::Focus, w::WatchTrigger::Blur);
        let retitled = w::WatchTrigger::TitleChange;
        assert!(fires("ene", focus, None, "ene — main"));
        assert!(fires("ene", focus, Some("other"), "ene"));
        assert!(!fires("ene", focus, Some("ene — main"), "ene — main"));
        assert!(fires("ene", blur, Some("ene"), "other"));
        assert!(!fires("ene", blur, Some("other"), "ene"));
        assert!(fires("ene", retitled, Some("ene — a"), "ene — b"));
        assert!(!fires("ene", retitled, Some("ene — a"), "ene — a"));
    }

    #[test]
    fn a_pattern_is_an_expression_or_plain_text() {
        let focus = w::WatchTrigger::Focus;
        assert!(fires("(unclosed", focus, None, "Code — (UNCLOSED group"));
        assert!(fires(r"^ene\b", focus, None, "ENE — main"));
        assert!(!fires(r"^ene\b", focus, None, "the ene app"));
    }

    #[test]
    fn every_rule_that_fires_is_reported_and_an_unknown_one_is_left_out() {
        let focus = w::WatchTrigger::Focus;
        let unknown = w::WatchRule {
            match_kind: 9.into(),
            ..watched("d", "ene", focus)
        };
        let rules = Rules::parse(&w::WatchRules {
            rules: vec![
                watched("a", "ene", focus),
                watched("b", "main", focus),
                watched("c", "other", focus),
                watched("d", "ene", w::WatchTrigger::Unspecified),
                unknown,
            ],
            ..Default::default()
        });
        let now = window("ene — main");
        let fired = rules.fired(None, &now);
        let ids: Vec<&str> = fired.iter().map(|rule| rule.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        let sample = Sample {
            window: now.clone(),
            idle: Some(false),
        };
        let told: Value = serde_json::from_str(&sample.text(&fired)).expect("JSON");
        assert_eq!(
            told,
            json!({"application": "code.exe", "title": "ene — main", "idle": false, "watch": "focus"})
        );
        let told: Value = serde_json::from_str(&sample.text(&[])).expect("JSON");
        assert!(told.get("watch").is_none());
    }

    #[test]
    fn a_window_with_an_endless_title_still_fits_a_report() {
        let sample = Sample::new(&window(&"\u{1}".repeat(10_000)), None);
        assert!(sample.text(&[]).len() <= w::Perception::MAX_TEXT);
    }

    #[test]
    fn nothing_calls_the_sense() {
        let sense = sense();
        assert!(sense.sense && !sense.dialogue && !sense.immediate);
        let schema = serde_json::from_str(&sense.schema_json).expect("schema JSON");
        let schema = jsonschema::validator_for(&schema).expect("a valid schema");
        assert!(schema.is_valid(&json!({})));
    }

    #[tokio::test]
    async fn a_click_reaches_the_companion_that_lives_here() -> Result<()> {
        let (outbox, mut sent) = mpsc::unbounded_channel();
        let (_activations, activations) = watch::channel(vec![w::Activation {
            device_id: "desk".into(),
            companion_id: "ene".into(),
            ..Default::default()
        }]);
        let (clicks, touches) = broadcast::channel(8);
        let click = |character: &str, gesture| Touch {
            character: character.into(),
            gesture,
        };
        let body = Gesture::Click(TouchRegion::Body);
        clicks.send(click("elsewhere", body))?;
        clicks.send(click("ene", Gesture::Drag(true)))?;
        clicks.send(click("ene", body))?;
        // A second click right after the first is the same touch.
        clicks.send(click("ene", body))?;
        drop(clicks);
        feel(outbox, "desk".into(), activations, touches).await;
        let told = sent.try_recv()?.payload;
        assert!(
            matches!(&told, Some(Payload::Touch(touch))
                if touch.companion_id == "ene" && touch.region == "body"),
            "{told:?}"
        );
        assert!(sent.try_recv().is_err());
        Ok(())
    }
}
