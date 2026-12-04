//! Lifecycle gates: every way a call can end releases what it holds.
//!
//! Each test builds a guest that parks inside one host import, then stops the
//! invocation through the deadline, the token, the receiver or a plain drop.
//! Whatever the stop, the guest must not be resumed, the slot must come back,
//! and no event may arrive afterwards.
use super::*;
use serde_json::json;
use std::{
    pin::Pin,
    sync::{Weak, atomic::Ordering},
};
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug)]
enum WaitSite {
    Precheck,
    ServiceCheck,
    Handle,
    ServicePostcheck,
    EventCheck,
    Postcheck,
    FullSend,
    Cpu,
}

#[derive(Clone, Copy, Debug)]
enum Stop {
    Timeout,
    Cancel,
    Drop,
    ReceiverClosed,
}

/// Services that park at one point of the call until the test releases them.
struct PendingServices {
    site: WaitSite,
    checks: AtomicUsize,
    entered: Notify,
    released: Arc<Notify>,
}

/// Signals that the call let go of a parked service, however it ended.
struct Released(Arc<Notify>);

impl Drop for Released {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl PendingServices {
    fn new(site: WaitSite) -> Self {
        Self {
            site,
            checks: AtomicUsize::new(0),
            entered: Notify::new(),
            released: Arc::new(Notify::new()),
        }
    }

    async fn pending<T>(&self) -> T {
        let _released = Released(self.released.clone());
        self.entered.notify_one();
        std::future::pending().await
    }
}

impl Services for PendingServices {
    fn check(&self) -> Pin<Box<dyn Future<Output = std::result::Result<(), Failure>> + Send + '_>> {
        Box::pin(async move {
            let check = self.checks.fetch_add(1, Ordering::SeqCst) + 1;
            let pending = match self.site {
                WaitSite::Precheck => check == 1,
                WaitSite::ServiceCheck | WaitSite::EventCheck | WaitSite::Postcheck => check == 2,
                WaitSite::ServicePostcheck => check == 3,
                _ => false,
            };
            if pending {
                return self.pending().await;
            }
            if matches!(self.site, WaitSite::FullSend) && check == 2 {
                self.entered.notify_one();
            }
            Ok(())
        })
    }

    fn handle(
        &self,
        _: ServiceRequest,
    ) -> Pin<Box<dyn Future<Output = std::result::Result<Value, Failure>> + Send + '_>> {
        Box::pin(async move {
            if matches!(self.site, WaitSite::Handle) {
                return self.pending().await;
            }
            Ok(Value::Null)
        })
    }
}

fn target() -> CharacterTarget {
    CharacterTarget {
        device_id: "device".into(),
        character_id: "character".into(),
    }
}

fn operation() -> Operation {
    Operation::Character {
        target: target(),
        event: CharacterEvent::Activated,
    }
}

fn event(text: &str) -> Event {
    Event::Character {
        target: target(),
        action: CharacterAction::Speak { text: text.into() },
    }
}

/// Where the fixture keeps the documents the host and the guest exchange.
const REPLY: usize = 0;
const SLOTS: usize = 32;
const EVENT: usize = 64;
const REQUEST: usize = 512;
const HEAP: usize = 4096;

/// One `data` segment, with the escaping a WAT string needs.
fn data(offset: usize, document: &str) -> String {
    format!(
        "(data (i32.const {offset}) \"{}\")",
        document.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

/// A package whose guest parks at `site`, written in the Core ABI.
fn fixture(site: WaitSite) -> (Package, tempfile::TempDir) {
    let reply = serde_json::to_string(&json!({"Ok": {}})).unwrap();
    let event = serde_json::to_string(&event("ready")).unwrap();
    let request = r#"{"type":"state_read","key":"x"}"#;
    let emit = format!(
        "(drop (call $emit (i32.const {EVENT}) (i32.const {})))",
        event.len()
    );
    let serve = format!(
        "(drop (call $service (i32.const {REQUEST}) (i32.const {}) (i32.const {SLOTS}) (i32.const {})))",
        request.len(),
        SLOTS + 4
    );
    let body = match site {
        WaitSite::ServiceCheck | WaitSite::Handle | WaitSite::ServicePostcheck => {
            format!("{serve} {emit}")
        }
        WaitSite::EventCheck | WaitSite::FullSend => emit,
        WaitSite::Cpu => format!("{emit} (loop $spin (br $spin))"),
        WaitSite::Precheck | WaitSite::Postcheck => String::new(),
    };
    let code = wat::parse_str(format!(
        r#"(module
  (import "ene" "host_service" (func $service (param i32 i32 i32 i32) (result i32)))
  (import "ene" "host_emit" (func $emit (param i32 i32) (result i32)))
  (memory (export "memory") 1)
  (global $heap (mut i32) (i32.const {HEAP}))
  {}
  {}
  {}
  (func (export "ene_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $heap))
    (global.set $heap
      (i32.add (global.get $heap) (i32.add (local.get $len) (i32.const 8))))
    (local.get $ptr))
  (func (export "ene_free") (param $ptr i32) (param $len i32))
  (func $reply (param $ptr i32) (param $len i32) (result i64)
    (i64.or
      (i64.shl (i64.extend_i32_u (local.get $ptr)) (i64.const 32))
      (i64.extend_i32_u (local.get $len))))
  (func (export "ene_initialize") (param $ptr i32) (param $len i32) (result i64)
    (call $reply (i32.const {REPLY}) (i32.const {})))
  (func (export "ene_invoke") (param $ptr i32) (param $len i32) (result i64)
    {body}
    (call $reply (i32.const {REPLY}) (i32.const {}))))"#,
        data(REPLY, &reply),
        data(EVENT, &event),
        data(REQUEST, request),
        reply.len(),
        reply.len(),
    ))
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("plugin");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("main.wasm"), code).unwrap();
    std::fs::write(
        root.join("manifest.json"),
        json!({
            "contract_version": CONTRACT_VERSION, "id":"test", "name":"Test", "version":"1",
            "entrypoints":[{"id":"main","file":"main.wasm","target":"host",
                "provides":["character"],"uses":["state"]}]
        })
        .to_string(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        for file in ["manifest.json", "main.wasm"] {
            std::fs::set_permissions(root.join(file), std::fs::Permissions::from_mode(0o600))
                .unwrap();
        }
    }
    (Package::load(&root).unwrap(), temp)
}

/// Waits until the guest is parked, without letting the call finish first.
async fn await_readiness<F>(
    site: WaitSite,
    run: &mut F,
    rx: &mut mpsc::Receiver<Event>,
    services: &PendingServices,
) where
    F: Future<Output = Result<Value>> + Unpin,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut *run => panic!("{site:?} returned before readiness: {result:?}"),
            _ = async {
                if matches!(site, WaitSite::Cpu) {
                    assert_eq!(
                        serde_json::to_value(rx.recv().await.unwrap()).unwrap(),
                        serde_json::to_value(event("ready")).unwrap()
                    );
                } else {
                    services.entered.notified().await;
                }
            } => {}
        }
    })
    .await
    .unwrap();
    if matches!(site, WaitSite::FullSend | WaitSite::Cpu) {
        tokio::select! {
            result = &mut *run => panic!("{site:?} did not remain pending: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
}

/// Stops the call the way `stop` describes, and checks how it ends.
async fn drive_stop<F>(
    site: WaitSite,
    stop: Stop,
    run: std::pin::Pin<Box<F>>,
    rx: &mut mpsc::Receiver<Event>,
    cancel: &CancellationToken,
) where
    F: Future<Output = Result<Value>>,
{
    match stop {
        Stop::Drop => drop(run),
        Stop::Timeout => {
            tokio::time::pause();
            tokio::time::advance(EXECUTION_TIMEOUT + Duration::from_secs(1)).await;
            let result = run.await;
            tokio::time::resume();
            assert!(
                result
                    .as_ref()
                    .is_err_and(|error| error.to_string() == "plugin_deadline_exceeded"),
                "{site:?}: {result:?}"
            );
        }
        Stop::Cancel | Stop::ReceiverClosed => {
            if matches!(stop, Stop::Cancel) {
                cancel.cancel();
            } else {
                rx.close();
            }
            let result = tokio::time::timeout(Duration::from_secs(2), run)
                .await
                .unwrap();
            assert!(
                result
                    .as_ref()
                    .is_err_and(|error| error.to_string() == "cancelled"),
                "{site:?}: {result:?}"
            );
        }
    }
}

static GLOBAL_TEST_LOCK: std::sync::LazyLock<tokio::sync::RwLock<()>> =
    std::sync::LazyLock::new(|| tokio::sync::RwLock::new(()));

/// Everything the stopped call owed the process, in the order it is paid back.
#[allow(clippy::cognitive_complexity, clippy::too_many_arguments)]
async fn assert_post_stop_cleanup(
    site: WaitSite,
    stop: Stop,
    instance: Instance,
    services: Arc<PendingServices>,
    live: &Weak<PendingServices>,
    permit: &Weak<OwnedSemaphorePermit>,
    rx: &mut mpsc::Receiver<Event>,
) {
    if !matches!(site, WaitSite::FullSend | WaitSite::Cpu) {
        // The parked host future is released as soon as the call is dropped.
        tokio::time::timeout(Duration::from_secs(2), services.released.notified())
            .await
            .unwrap();
    }
    if matches!(site, WaitSite::FullSend) {
        assert_eq!(
            serde_json::to_value(rx.recv().await.unwrap()).unwrap(),
            serde_json::to_value(event("queued before invocation")).unwrap()
        );
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        assert!(
            rx.recv().await.is_none(),
            "{site:?}/{stop:?} emitted after stop"
        );
    })
    .await
    .unwrap();
    let mut instance = instance;
    if matches!(site, WaitSite::Cpu) {
        let remaining = instance.store.get_fuel().unwrap();
        assert!(
            remaining < WASM_FUEL,
            "{site:?}/{stop:?} exhausted its fuel instead of being interrupted"
        );
        eprintln!("interrupted with {remaining} of {WASM_FUEL} fuel left");
    }
    let (tx, _rx) = mpsc::channel(1);
    let reuse = instance
        .invoke(
            operation(),
            Arc::new(DenyServices),
            tx,
            &CancellationToken::new(),
        )
        .await;
    if matches!(site, WaitSite::Precheck) {
        assert!(
            reuse.is_ok(),
            "precheck must not enter or retire the guest: {reuse:?}"
        );
    } else {
        assert!(
            reuse
                .as_ref()
                .is_err_and(|error| error.to_string() == "plugin_unavailable"),
            "{site:?}/{stop:?} reused: {reuse:?}"
        );
    }
    drop(instance);
    drop(services);
    tokio::time::timeout(Duration::from_secs(2), async {
        while live.upgrade().is_some() || permit.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(super::SLOTS.clone().try_acquire_owned().is_ok());
    let guest = if matches!(site, WaitSite::Precheck) {
        "untouched"
    } else {
        "discarded"
    };
    eprintln!(
        "gate {site:?}/{stop:?}: classified, wait released, guest {guest}, slot released, no late output"
    );
}

async fn gate(site: WaitSite, stop: Stop) {
    let _guard = GLOBAL_TEST_LOCK.read().await;
    let (package, _temp) = fixture(site);
    let cancel = CancellationToken::new();
    let instance = Instance::load(package, "main".into(), &cancel)
        .await
        .unwrap();
    let permit = Arc::downgrade(&instance._permit);
    let services = Arc::new(PendingServices::new(site));
    let live = Arc::downgrade(&services);
    let (tx, mut rx) = mpsc::channel(1);
    if matches!(site, WaitSite::FullSend) {
        tx.try_send(event("queued before invocation")).unwrap();
    }
    let mut instance = instance;
    let mut run = Box::pin(instance.invoke(operation(), services.clone(), tx, &cancel));
    await_readiness(site, &mut run, &mut rx, &services).await;
    drive_stop(site, stop, run, &mut rx, &cancel).await;
    assert_post_stop_cleanup(site, stop, instance, services, &live, &permit, &mut rx).await;
}

const CALLBACKS: [WaitSite; 7] = [
    WaitSite::Precheck,
    WaitSite::ServiceCheck,
    WaitSite::Handle,
    WaitSite::ServicePostcheck,
    WaitSite::EventCheck,
    WaitSite::Postcheck,
    WaitSite::FullSend,
];

#[tokio::test]
async fn enclosing_timeouts_release_every_pending_wait() {
    for site in CALLBACKS {
        gate(site, Stop::Timeout).await;
    }
}

#[tokio::test]
async fn cancellation_releases_every_pending_wait() {
    for site in CALLBACKS {
        gate(site, Stop::Cancel).await;
    }
}

#[tokio::test]
async fn dropping_invocation_releases_every_pending_wait() {
    for site in CALLBACKS {
        gate(site, Stop::Drop).await;
    }
}

#[tokio::test]
async fn receiver_closure_releases_every_pending_wait() {
    for site in CALLBACKS {
        gate(site, Stop::ReceiverClosed).await;
    }
}

#[tokio::test]
async fn cpu_guest_is_interrupted_and_releases_its_slot() {
    for stop in [
        Stop::Timeout,
        Stop::Cancel,
        Stop::Drop,
        Stop::ReceiverClosed,
    ] {
        gate(WaitSite::Cpu, stop).await;
    }
}

#[tokio::test]
async fn dropping_a_pending_postcheck_discards_the_guest() {
    gate(WaitSite::Postcheck, Stop::Drop).await;
}

/// The Core ABI carries both imports end to end: a service answer the guest may
/// ignore, and an event the host accepts.
#[tokio::test]
async fn a_service_answer_and_an_event_cross_the_core_abi() {
    let (package, _temp) = fixture(WaitSite::Handle);
    let cancel = CancellationToken::new();
    let mut instance = Instance::load(package, "main".into(), &cancel)
        .await
        .unwrap();
    let (value, events) = instance
        .invoke_collect(operation(), Arc::new(DenyServices), &cancel)
        .await
        .unwrap();
    assert_eq!(value, json!({}));
    assert_eq!(events.len(), 1);
    assert_eq!(
        serde_json::to_value(&events[0]).unwrap(),
        serde_json::to_value(event("ready")).unwrap()
    );
}

/// A finished call leaves the guest, its fuel budget and its slot reusable.
#[tokio::test]
async fn a_finished_call_leaves_the_guest_reusable() {
    let _guard = GLOBAL_TEST_LOCK.read().await;
    let (package, _temp) = fixture(WaitSite::EventCheck);
    let cancel = CancellationToken::new();
    let mut instance = Instance::load(package, "main".into(), &cancel)
        .await
        .unwrap();
    for _ in 0..2 {
        let (value, events) = instance
            .invoke_collect(operation(), Arc::new(DenyServices), &cancel)
            .await
            .unwrap();
        assert_eq!(value, json!({}));
        assert_eq!(events.len(), 1);
        assert_eq!(instance.store.get_fuel().unwrap(), WASM_FUEL);
    }
}

/// A list for an extension the entrypoint lacks is refused, and so is a list
/// for an extension that has no models even when the entrypoint provides it.
#[tokio::test]
async fn an_operation_outside_the_entrypoints_extensions_is_refused() {
    let _guard = GLOBAL_TEST_LOCK.read().await;
    let (package, _temp) = fixture(WaitSite::Precheck);
    let cancel = CancellationToken::new();
    let mut instance = Instance::load(package, "main".into(), &cancel)
        .await
        .unwrap();
    for extension in [Extension::Llm, Extension::Character] {
        let (tx, _rx) = mpsc::channel(1);
        let error = instance
            .invoke(
                Operation::ListModels {
                    extension,
                    endpoint: String::new(),
                    options: json!({}),
                },
                Arc::new(DenyServices),
                tx,
                &cancel,
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "unsupported_capability");
    }
}

#[tokio::test]
async fn an_entrypoint_for_another_target_is_refused() {
    let _guard = GLOBAL_TEST_LOCK.read().await;
    let (package, _temp) = fixture(WaitSite::Precheck);
    let cancel = CancellationToken::new();
    let error = Instance::load_for_target(package, "main".into(), Target::Client, &cancel)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "unsupported_capability");
}

/// Admission is bounded by the slots, and a dropped instance gives its slot back.
#[tokio::test]
async fn the_admission_slots_bound_concurrent_instances() {
    let _guard = GLOBAL_TEST_LOCK.write().await;
    let (package, _temp) = fixture(WaitSite::EventCheck);
    let cancel = CancellationToken::new();
    let mut instances = Vec::with_capacity(MAX_INSTANCES);
    for _ in 0..MAX_INSTANCES {
        instances.push(
            Instance::load(package.clone(), "main".into(), &cancel)
                .await
                .unwrap(),
        );
    }
    let error = Instance::load(package.clone(), "main".into(), &cancel)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "plugin_unavailable");
    let released = instances.pop().unwrap();
    drop(released);
    Instance::load(package, "main".into(), &cancel)
        .await
        .unwrap();
}

/// The cache keeps the recent entries and never grows past its bound.
#[tokio::test]
async fn the_compiled_module_cache_is_bounded_and_keeps_the_recent() {
    let _guard = GLOBAL_TEST_LOCK.write().await;
    MODULES.lock().clear();
    let wasm = wat::parse_str("(module)").unwrap();
    let module = Arc::new(Module::new(engine().unwrap(), &wasm).unwrap());
    let stale = ("revision-stale".to_owned(), "main.wasm".to_owned());
    remember(stale.clone(), module.clone());
    for index in 0..MAX_CACHED_MODULES {
        let key = (format!("revision-{index}"), "main.wasm".to_owned());
        remember(key, module.clone());
    }
    assert!(recent(&stale).is_none());
    let keys = {
        let modules = MODULES.lock();
        assert_eq!(modules.len(), MAX_CACHED_MODULES);
        modules
            .iter()
            .map(|(cached, _)| cached.0.clone())
            .collect::<Vec<_>>()
    };
    let newest = format!("revision-{}", MAX_CACHED_MODULES - 1);
    assert_eq!(keys.first().map(String::as_str), Some("revision-0"));
    assert_eq!(keys.last().map(String::as_str), Some(newest.as_str()));
    // A reused module becomes the most recent, so the next eviction is another.
    let key = (newest, "main.wasm".to_owned());
    assert!(recent(&key).is_some());
    let last = MODULES.lock().last().map(|(cached, _)| cached.0.clone());
    assert_eq!(last.as_deref(), Some(key.0.as_str()));
    MODULES.lock().clear();
}
