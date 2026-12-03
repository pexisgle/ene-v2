//! One shared engine, one compiled module per code revision, bounded instances.
//!
//! The guest ABI is the Core one: the host reserves the request with the
//! guest's own `ene_alloc`, calls an `(ptr, len) -> u64` entrypoint, and frees
//! both buffers through `ene_free`. Nothing but the two `ene` imports reaches
//! the host, every call is charged to the invocation budget, and a cancelled or
//! expired guest is interrupted through its epoch deadline rather than left
//! running.
mod invocation;
#[cfg(test)]
mod lifecycle_tests;

pub use invocation::{DenyServices, Services};

use crate::{Package, Result, contract::Events, limits::*};
use ene_plugin::*;
use invocation::{Invocation, decode, encode};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    future::Future,
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use wasmtime::{
    Caller, Config, Engine, Extern, Linker, Memory, Module, PoolingAllocationConfig, Store,
    TypedFunc, UpdateDeadline,
};

/// Events buffered ahead of a caller that has not caught up yet.
const EVENT_BACKLOG: usize = 32;

/// One invocation per admission slot, so native resources stay bounded.
static SLOTS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(MAX_INSTANCES)));

/// The one engine every instance shares.
static ENGINE: OnceLock<Engine> = OnceLock::new();

/// Host imports are identical for every instance, so they are defined once.
static LINKER: OnceLock<Linker<State>> = OnceLock::new();

type ModuleCache = Mutex<Vec<((String, String), Arc<Module>)>>;

/// Compiled modules, least recently used first and never beyond
/// [`MAX_CACHED_MODULES`]. Keyed by the revision the code snapshot was taken
/// from, so a package that changes on disk never reuses stale code.
static MODULES: LazyLock<ModuleCache> = LazyLock::new(|| Mutex::new(Vec::new()));

pub struct Instance {
    llm: Option<LlmCapabilities>,
    store: Store<State>,
    exports: Option<Exports>,
    package: Package,
    entrypoint: String,
    _permit: Arc<OwnedSemaphorePermit>,
}

impl std::fmt::Debug for Instance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Instance")
            .field("package", &self.package.manifest.id)
            .field("entrypoint", &self.entrypoint)
            .field("usable", &self.exports.is_some())
            .finish_non_exhaustive()
    }
}

/// What a guest may reach while it runs, and whether it must stop.
struct State {
    /// The invocation in flight; a call outside an invocation reaches nothing.
    invocation: Option<Arc<Invocation>>,
    /// Set when the call must unwind: the epoch deadline then traps instead of
    /// yielding, so the guest leaves its frames instead of being abandoned.
    stop: Arc<AtomicBool>,
    /// The first fatal failure a host import raised during the call.
    fault: Option<anyhow::Error>,
}

impl State {
    fn new() -> Self {
        Self {
            invocation: None,
            stop: Arc::new(AtomicBool::new(false)),
            fault: None,
        }
    }
}

/// Which entrypoint a call runs; both share the Core ABI signature.
#[derive(Clone, Copy)]
enum Function {
    Initialize,
    Invoke,
}

impl Function {
    fn of(self, exports: &Exports) -> TypedFunc<(u32, u32), u64> {
        match self {
            Self::Initialize => exports.initialize.clone(),
            Self::Invoke => exports.invoke.clone(),
        }
    }
}

/// The Core ABI exports one instance was built with.
#[derive(Clone)]
struct Exports {
    memory: Memory,
    alloc: TypedFunc<u32, u32>,
    free: TypedFunc<(u32, u32), ()>,
    initialize: TypedFunc<(u32, u32), u64>,
    invoke: TypedFunc<(u32, u32), u64>,
}

/// Why an in-flight guest call ended without a value.
enum Interrupt {
    /// The caller or the event receiver withdrew the invocation.
    Cancelled,
    /// The guest trapped on its own, for example by exhausting its fuel.
    Guest(anyhow::Error),
}

fn execution_timeout(harness: bool) -> Duration {
    if harness {
        HARNESS_EXECUTION_TIMEOUT
    } else {
        EXECUTION_TIMEOUT
    }
}

/// Wasmtime's error type is its own, not `anyhow`'s, so it is re-wrapped once
/// here: every failure inside this crate is an `anyhow` error.
#[allow(clippy::needless_pass_by_value)]
fn vm(error: wasmtime::Error) -> anyhow::Error {
    anyhow::anyhow!("{error}")
}

#[derive(Clone, Copy)]
struct Budget<'a> {
    cancel: &'a CancellationToken,
    events: Option<&'a mpsc::Sender<Event>>,
    timeout: Duration,
    fuel: u64,
}

static EPOCH_ACTIVE: LazyLock<(Mutex<usize>, Condvar)> =
    LazyLock::new(|| (Mutex::new(0), Condvar::new()));

struct EpochGuard;

impl EpochGuard {
    fn new() -> Self {
        let (lock, notify) = &*EPOCH_ACTIVE;
        let mut active = lock.lock();
        *active += 1;
        notify.notify_one();
        Self
    }
}

impl Drop for EpochGuard {
    fn drop(&mut self) {
        let mut active = EPOCH_ACTIVE.0.lock();
        *active -= 1;
    }
}

/// The process engine: bounded resources, async execution, fuel and epochs.
fn engine() -> Result<&'static Engine> {
    if let Some(engine) = ENGINE.get() {
        return Ok(engine);
    }
    // One instance per admission slot: the pooling allocator sizes every pool
    // from these counts, so a slot that is never admitted costs nothing.
    let count = u32::try_from(MAX_INSTANCES).unwrap_or(u32::MAX);
    let mut allocation = PoolingAllocationConfig::default();
    allocation
        .total_core_instances(count)
        .total_memories(count)
        .total_tables(count)
        .total_stacks(count)
        .max_tables_per_module(1)
        .max_memories_per_module(1)
        .table_elements(WASM_TABLE_ELEMENTS)
        .max_memory_size(WASM_MEMORY_PAGES as usize * 65536);
    let mut config = Config::new();
    config
        .consume_fuel(true)
        .epoch_interruption(true)
        .allocation_strategy(allocation)
        // Compilation stays in memory: no ambient cache is consulted, and no
        // guest frame, core dump or memory dump is ever written out.
        .wasm_backtrace_max_frames(None);
    let engine = Engine::new(&config).map_err(vm)?;
    if ENGINE.set(engine).is_ok()
        && let Some(engine) = ENGINE.get()
    {
        let _ticker = std::thread::Builder::new()
            .name("ene-wasm-epoch".into())
            .spawn(move || {
                let (lock, notify) = &*EPOCH_ACTIVE;
                let mut active = lock.lock();
                loop {
                    while *active == 0 {
                        notify.wait(&mut active);
                    }
                    let _ = notify.wait_for(&mut active, EPOCH_TICK);
                    if *active > 0 {
                        engine.increment_epoch();
                    }
                }
            });
    }
    ENGINE
        .get()
        .ok_or_else(|| anyhow::anyhow!("plugin_unavailable"))
}

/// A store whose guest yields at every epoch tick and traps once it must stop.
fn store(engine: &'static Engine) -> Result<Store<State>> {
    let mut store = Store::new(engine, State::new());
    store.epoch_deadline_callback(|store| {
        if store.data().stop.load(Ordering::Relaxed) {
            return Err(wasmtime::Error::msg("cancelled"));
        }
        Ok(UpdateDeadline::Yield(1))
    });
    store.set_epoch_deadline(1);
    store.set_fuel(WASM_FUEL).map_err(vm)?;
    Ok(store)
}

/// The two Core ABI imports, both answered by the invocation in flight.
fn linker(engine: &'static Engine) -> Result<&'static Linker<State>> {
    if let Some(linker) = LINKER.get() {
        return Ok(linker);
    }
    let mut linker = Linker::new(engine);
    linker
        .func_wrap_async(
            "ene",
            "host_service",
            |caller: Caller<'_, State>,
             (request_ptr, request_len, reply_ptr_ptr, reply_len_ptr): (u32, u32, u32, u32)|
             -> Box<dyn Future<Output = i32> + Send> {
                Box::new(service(
                    caller,
                    request_ptr,
                    request_len,
                    reply_ptr_ptr,
                    reply_len_ptr,
                ))
            },
        )
        .map_err(vm)?
        .func_wrap_async(
            "ene",
            "host_emit",
            |caller: Caller<'_, State>,
             (event_ptr, event_len): (u32, u32)|
             -> Box<dyn Future<Output = i32> + Send> {
                Box::new(emit(caller, event_ptr, event_len))
            },
        )
        .map_err(vm)?;
    let _installed = LINKER.set(linker);
    LINKER
        .get()
        .ok_or_else(|| anyhow::anyhow!("plugin_unavailable"))
}

/// Runs one host service and writes the reply into the slots the guest passed.
async fn service(
    mut caller: Caller<'_, State>,
    request_ptr: u32,
    request_len: u32,
    reply_ptr_ptr: u32,
    reply_len_ptr: u32,
) -> i32 {
    let reply: Result<i32> = async {
        let invocation = live(&caller)?;
        let raw = read(
            &mut caller,
            request_ptr,
            request_len as usize,
            MAX_MESSAGE_BYTES,
        )?;
        invocation.charge(&invocation.bytes, raw.len(), MAX_SERVICE_BYTES)?;
        let request = decode::<ServiceRequest, MAX_MESSAGE_BYTES>(&raw)?;
        // The reply is the guest-visible half: a denied service still answers,
        // so the guest decides what to do about it.
        let document = encode::<_, MAX_CHUNK>(&invocation.service(request).await?)?;
        invocation.charge(&invocation.bytes, document.len(), MAX_SERVICE_BYTES)?;
        let (ptr, len) = write(&mut caller, &document).await?;
        store_u32(&mut caller, reply_ptr_ptr, ptr)?;
        store_u32(&mut caller, reply_len_ptr, len)?;
        Ok(0)
    }
    .await;
    fault(caller, reply)
}

/// Reports one event, charging it to the invocation's stream budget.
async fn emit(mut caller: Caller<'_, State>, event_ptr: u32, event_len: u32) -> i32 {
    let reply: Result<i32> = async {
        let invocation = live(&caller)?;
        let raw = read(&mut caller, event_ptr, event_len as usize, MAX_CHUNK)?;
        invocation.charge(&invocation.stream_bytes, raw.len(), MAX_STREAM_BYTES)?;
        let event = decode::<Event, MAX_CHUNK>(&raw)?;
        invocation.emit(event).await?;
        Ok(0)
    }
    .await;
    fault(caller, reply)
}

/// The invocation a guest import may reach, or the failure it must see.
fn live(caller: &Caller<'_, State>) -> Result<Arc<Invocation>> {
    caller
        .data()
        .invocation
        .clone()
        .ok_or_else(|| anyhow::anyhow!("plugin_unavailable"))
}

/// Keeps the first fatal import failure and asks the guest to give up, instead
/// of trapping: the entrypoint still returns, so the runtime reports the reason
/// that actually stopped the call.
fn fault(mut caller: Caller<'_, State>, outcome: Result<i32>) -> i32 {
    match outcome {
        Ok(code) => code,
        Err(error) => {
            caller.data_mut().fault.get_or_insert(error);
            1
        }
    }
}

/// Copies `len` guest bytes, refusing a buffer past the ABI limit first.
fn read(caller: &mut Caller<'_, State>, ptr: u32, len: usize, limit: usize) -> Result<Vec<u8>> {
    anyhow::ensure!(len <= limit, "invalid_plugin_contract");
    let memory = memory(caller)?;
    let mut bytes = vec![0_u8; len];
    memory
        .read(&*caller, ptr as usize, &mut bytes)
        .map_err(|_| anyhow::anyhow!("invalid_plugin_contract"))?;
    Ok(bytes)
}

/// Copies `bytes` into a fresh guest allocation the guest now owns.
async fn write(caller: &mut Caller<'_, State>, bytes: &[u8]) -> Result<(u32, u32)> {
    let len = u32::try_from(bytes.len()).map_err(|_| anyhow::anyhow!("invalid_plugin_contract"))?;
    let alloc = caller
        .get_export("ene_alloc")
        .and_then(Extern::into_func)
        .ok_or_else(|| anyhow::anyhow!("invalid_plugin_contract"))?
        .typed::<u32, u32>(&*caller)
        .map_err(vm)?;
    let ptr = alloc.call_async(&mut *caller, len).await.map_err(vm)?;
    anyhow::ensure!(ptr != 0 || len == 0, "invalid_plugin_contract");
    memory(caller)?
        .write(&mut *caller, ptr as usize, bytes)
        .map_err(|_| anyhow::anyhow!("invalid_plugin_contract"))?;
    Ok((ptr, len))
}

/// Overwrites one `u32` the guest owns, used for the service reply slots.
fn store_u32(caller: &mut Caller<'_, State>, ptr: u32, value: u32) -> Result<()> {
    memory(caller)?
        .write(&mut *caller, ptr as usize, &value.to_le_bytes())
        .map_err(|_| anyhow::anyhow!("invalid_plugin_contract"))
}

/// The guest's linear memory, the only address space an import can touch.
fn memory(caller: &mut Caller<'_, State>) -> Result<Memory> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| anyhow::anyhow!("invalid_plugin_contract"))
}

/// The compiled module for one `(revision, file)`, reusing a recent one.
async fn module(engine: &'static Engine, package: &Package, file: &str) -> Result<Arc<Module>> {
    let key = (package.revision.clone(), file.to_owned());
    if let Some(module) = recent(&key) {
        return Ok(module);
    }
    let code = package.code(file)?.to_vec();
    let compiled = {
        let engine = engine.clone();
        tokio::task::spawn_blocking(move || Module::new(&engine, &code).map_err(vm)).await?
    }?;
    Ok(remember(key, Arc::new(compiled)))
}

/// Takes the module for `key` if it is cached, marking it most recently used.
fn recent(key: &(String, String)) -> Option<Arc<Module>> {
    let mut modules = MODULES.lock();
    let index = modules.iter().position(|(cached, _)| cached == key)?;
    let (cached, module) = modules.remove(index);
    modules.push((cached, module.clone()));
    Some(module)
}

/// Keeps `module` for `key`, evicting the least recently used entries.
fn remember(key: (String, String), module: Arc<Module>) -> Arc<Module> {
    let mut modules = MODULES.lock();
    modules.retain(|(cached, _)| cached != &key);
    modules.push((key, module.clone()));
    while modules.len() > MAX_CACHED_MODULES {
        let _evicted = modules.remove(0);
    }
    module
}

impl Instance {
    pub async fn load(
        package: Package,
        entrypoint: String,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        Self::load_for_target(package, entrypoint, Target::Host, cancel).await
    }

    #[tracing::instrument(
        name = "wasm.load",
        skip_all,
        fields(plugin_id = %package.manifest.id, entrypoint = %entrypoint, ?expected_target)
    )]
    pub async fn load_for_target(
        package: Package,
        entrypoint: String,
        expected_target: Target,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        if cancel.is_cancelled() {
            return Err(anyhow::anyhow!("cancelled"));
        }
        let entry = package.entry(&entrypoint)?;
        if entry.target != expected_target || entry.target == Target::Acp {
            return Err(anyhow::anyhow!("unsupported_capability"));
        }
        let file = entry.file.clone();
        let permit = SLOTS
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow::anyhow!("plugin_unavailable"))?;
        package.verify()?;
        let engine = engine()?;
        let module = module(engine, &package, &file).await?;
        let mut store = store(engine)?;
        let exports = tokio::select! { biased;
            _ = cancel.cancelled() => return Err(anyhow::anyhow!("cancelled")),
            built = tokio::time::timeout(INITIALIZE_TIMEOUT, instantiate(engine, &module, &mut store)) => {
                built.map_err(|_| anyhow::anyhow!("plugin_deadline_exceeded"))??
            }
        };
        let mut instance = Self {
            llm: None,
            store,
            exports: Some(exports),
            package,
            entrypoint,
            _permit: Arc::new(permit),
        };
        instance.initialize(cancel).await?;
        Ok(instance)
    }

    /// Returns the operations negotiated by this LLM entrypoint.
    pub fn llm_capabilities(&self) -> Option<LlmCapabilities> {
        self.llm
    }

    /// Collect the operations supported by this entrypoint.
    async fn initialize(&mut self, cancel: &CancellationToken) -> Result<()> {
        let entry = self.package.entry(&self.entrypoint)?;
        let declared = entry
            .provider
            .as_ref()
            .and_then(|p| p.operations.get(&Extension::Llm))
            .map(|op| (op.route == ProviderRoute::Wasm, op.wasm_list));
        let provider = entry.provides.contains(&Extension::Llm)
            && declared.is_none_or(|(generate, list)| generate || list);
        let budget = Budget {
            cancel,
            events: None,
            timeout: INITIALIZE_TIMEOUT,
            fuel: WASM_INITIALIZATION_FUEL,
        };
        if provider {
            let capabilities = self
                .call::<LlmCapabilities>(Function::Initialize, b"{}", None, budget)
                .await?;
            if !(capabilities.generate
                || capabilities.model_list
                || (capabilities.openai_http && capabilities.streaming_text))
            {
                return Err(anyhow::anyhow!("unsupported_capability"));
            }
            if let Some((generate, list)) = declared {
                if list && !capabilities.model_list {
                    return Err(anyhow::anyhow!("model discovery is unavailable"));
                }
                if generate
                    && !(capabilities.generate
                        || (capabilities.openai_http && capabilities.streaming_text))
                {
                    return Err(anyhow::anyhow!("model generation is unavailable"));
                }
            }
            self.llm = Some(capabilities);
        } else {
            self.call::<Value>(Function::Initialize, b"{}", None, budget)
                .await?;
        }
        Ok(())
    }

    #[tracing::instrument(
        name = "wasm.invoke",
        skip_all,
        fields(
            plugin_id = %self.package.manifest.id,
            entrypoint = %self.entrypoint,
            extension = ?operation.extension()
        )
    )]
    pub async fn invoke(
        &mut self,
        operation: Operation,
        services: Arc<dyn Services>,
        events: mpsc::Sender<Event>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let entry = self.package.entry(&self.entrypoint)?;
        let extension = operation.extension();
        let accepted = match &operation {
            Operation::Generate { .. } => self.llm.is_some_and(|c| c.generate),
            Operation::GenerateHttp { .. } => {
                self.llm.is_some_and(|c| c.openai_http && c.streaming_text)
            }
            _ => true,
        };
        if !accepted || !entry.provides.contains(&extension) {
            return Err(anyhow::anyhow!("unsupported_capability"));
        }
        let timeout = execution_timeout(extension == Extension::Harness);
        tokio::select! { biased;
            _ = cancel.cancelled() => return Err(anyhow::anyhow!("cancelled")),
            _ = events.closed() => return Err(anyhow::anyhow!("cancelled")),
            checked = tokio::time::timeout(timeout, services.check()) => {
                checked.map_err(|_| anyhow::anyhow!("plugin_deadline_exceeded"))??;
            }
        }
        let input = encode::<_, MAX_MESSAGE_BYTES>(&operation)?;
        let invocation = Arc::new(Invocation {
            services: services.clone(),
            declared: entry.uses.clone(),
            calls: AtomicUsize::new(0),
            bytes: AtomicUsize::new(0),
            stream_bytes: AtomicUsize::new(0),
            events,
            validator: Mutex::new(Events::new(&operation)),
        });
        let mut exports = self.exports.take();
        let value = call_guest::<Value>(
            &mut self.store,
            &mut exports,
            Function::Invoke,
            &input,
            Some(invocation.clone()),
            Budget {
                cancel,
                events: Some(&invocation.events),
                timeout,
                fuel: WASM_FUEL,
            },
        )
        .await?;
        validate(operation, &invocation, &value, &services, cancel, timeout).await?;
        self.exports = exports;
        Ok(value)
    }

    /// Runs one operation and collects its events, for callers that do not
    /// stream and do not need the sender.
    pub async fn invoke_collect(
        &mut self,
        operation: Operation,
        services: Arc<dyn Services>,
        cancel: &CancellationToken,
    ) -> Result<(Value, Vec<Event>)> {
        let (sender, mut receiver) = mpsc::channel(EVENT_BACKLOG);
        let run = self.invoke(operation, services, sender, cancel);
        let collect = async {
            let mut events = Vec::new();
            while let Some(event) = receiver.recv().await {
                events.push(event);
            }
            events
        };
        let (result, events) = tokio::join!(run, collect);
        Ok((result?, events))
    }

    /// Runs one entrypoint, replacing the instance with an unusable one on
    /// failure: a guest interrupted mid-call is never resumed.
    async fn call<T: DeserializeOwned>(
        &mut self,
        function: Function,
        input: &[u8],
        invocation: Option<Arc<Invocation>>,
        budget: Budget<'_>,
    ) -> Result<T> {
        let result = call_guest(
            &mut self.store,
            &mut self.exports,
            function,
            input,
            invocation,
            budget,
        )
        .await;
        if result.is_err() {
            self.exports = None;
        }
        result
    }
}

/// Checks that a finished invocation streamed a complete answer.
async fn validate(
    operation: Operation,
    invocation: &Invocation,
    value: &Value,
    services: &Arc<dyn Services>,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<()> {
    {
        let events = invocation.validator.lock();
        events.finish()?;
        // A guest that streamed nothing answers with a result value, which must
        // still be the shape the operation promises.
        if events.needs_result() && matches!(operation, Operation::Synthesize { .. }) {
            SynthesisResult::deserialize(value)?;
        }
    }
    tokio::select! { biased;
        _ = cancel.cancelled() => Err(anyhow::anyhow!("cancelled")),
        _ = invocation.events.closed() => Err(anyhow::anyhow!("cancelled")),
        checked = tokio::time::timeout(timeout, services.check()) => {
            Ok(checked.map_err(|_| anyhow::anyhow!("plugin_deadline_exceeded"))??)
        }
    }
}

struct ActiveCall<'a>(&'a mut Store<State>);

impl Drop for ActiveCall<'_> {
    fn drop(&mut self) {
        let state = self.0.data_mut();
        state.invocation = None;
        state.fault = None;
    }
}

/// One Core ABI exchange: reserve the request, run the entrypoint, free both
/// buffers, and decode the reply.
async fn call_guest<T: DeserializeOwned>(
    store: &mut Store<State>,
    exports: &mut Option<Exports>,
    function: Function,
    input: &[u8],
    invocation: Option<Arc<Invocation>>,
    budget: Budget<'_>,
) -> Result<T> {
    if budget.cancel.is_cancelled() {
        return Err(anyhow::anyhow!("cancelled"));
    }
    anyhow::ensure!(input.len() <= MAX_MESSAGE_BYTES, "invalid_plugin_contract");
    let exports = exports
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("plugin_unavailable"))?
        .clone();
    let len = u32::try_from(input.len()).map_err(|_| anyhow::anyhow!("invalid_plugin_contract"))?;
    let active = ActiveCall(store);
    active.0.data_mut().invocation = invocation;
    active.0.data_mut().fault = None;
    active.0.set_fuel(budget.fuel).map_err(vm)?;
    // The guest owns every buffer, so the host asks it for the request.
    let ptr = exports
        .alloc
        .call_async(&mut *active.0, len)
        .await
        .map_err(vm)?;
    anyhow::ensure!(ptr != 0 || len == 0, "invalid_plugin_contract");
    exports
        .memory
        .write(&mut *active.0, ptr as usize, input)
        .map_err(|_| anyhow::anyhow!("invalid_plugin_contract"))?;
    let packed = execute(active.0, function.of(&exports), (ptr, len), budget).await?;
    let fault = active.0.data_mut().fault.take();
    let reply_ptr = (packed >> 32) as u32;
    let reply_len = packed as u32;
    anyhow::ensure!(
        usize::try_from(reply_len).is_ok_and(|len| len != 0 && len <= MAX_MESSAGE_BYTES),
        "invalid_plugin_contract"
    );
    let mut reply = vec![0_u8; reply_len as usize];
    exports
        .memory
        .read(&*active.0, reply_ptr as usize, &mut reply)
        .map_err(|_| anyhow::anyhow!("invalid_plugin_contract"))?;
    active.0.set_fuel(WASM_INITIALIZATION_FUEL).map_err(vm)?;
    release(active.0, &exports, (ptr, len)).await?;
    release(active.0, &exports, (reply_ptr, reply_len)).await?;
    active.0.set_fuel(WASM_FUEL).map_err(vm)?;
    drop(active);
    if let Some(fault) = fault {
        return Err(fault);
    }
    match decode::<std::result::Result<T, Failure>, MAX_MESSAGE_BYTES>(&reply)? {
        Ok(value) => Ok(value),
        Err(failure) => Err(failure.into()),
    }
}

/// Frees one guest buffer through the guest's own allocator.
async fn release(store: &mut Store<State>, exports: &Exports, buffer: (u32, u32)) -> Result<()> {
    // A guest that will not release its own buffer fast is not trusted with
    // another call, so the free is bounded like the invocation it follows.
    let freed = tokio::time::timeout(
        INTERRUPT_GRACE,
        exports.free.call_async(&mut *store, buffer),
    )
    .await
    .map_err(|_| anyhow::anyhow!("invalid_plugin_contract"))?;
    freed.map_err(vm)
}

/// Runs one entrypoint under its fuel budget, its deadline and the epoch that
/// lets cancellation and the deadline reach a running guest.
async fn execute(
    store: &mut Store<State>,
    function: TypedFunc<(u32, u32), u64>,
    args: (u32, u32),
    budget: Budget<'_>,
) -> Result<u64> {
    let engine = store.engine().clone();
    store.set_fuel(budget.fuel).map_err(vm)?;
    let stop = store.data().stop.clone();
    stop.store(false, Ordering::Relaxed);
    let _epoch = EpochGuard::new();
    let closed = async {
        match budget.events {
            Some(events) => events.closed().await,
            None => std::future::pending().await,
        }
    };
    let mut call = Box::pin(function.call_async(&mut *store, args));
    let outcome = tokio::time::timeout(budget.timeout, async {
        tokio::select! { biased;
            _ = budget.cancel.cancelled() => Err(Interrupt::Cancelled),
            () = closed => Err(Interrupt::Cancelled),
            result = &mut call => result.map_err(|error| Interrupt::Guest(vm(error))),
        }
    })
    .await;
    let error = match outcome {
        Ok(Ok(value)) => return Ok(value),
        Ok(Err(Interrupt::Guest(error))) => return Err(error),
        Ok(Err(Interrupt::Cancelled)) => anyhow::anyhow!("cancelled"),
        Err(_elapsed) => anyhow::anyhow!("plugin_deadline_exceeded"),
    };
    stop.store(true, Ordering::Relaxed);
    engine.increment_epoch();
    drop(call);
    Err(error)
}

/// Builds one instance from a compiled module and resolves the Core ABI exports.
async fn instantiate(
    engine: &'static Engine,
    module: &Module,
    store: &mut Store<State>,
) -> Result<Exports> {
    let instance = linker(engine)?
        .instantiate_async(&mut *store, module)
        .await
        .map_err(vm)?;
    Ok(Exports {
        memory: instance
            .get_memory(&mut *store, "memory")
            .ok_or_else(|| anyhow::anyhow!("invalid_plugin_contract"))?,
        alloc: typed(&instance, store, "ene_alloc")?,
        free: typed(&instance, store, "ene_free")?,
        initialize: typed(&instance, store, "ene_initialize")?,
        invoke: typed(&instance, store, "ene_invoke")?,
    })
}

/// Resolves one Core ABI export, refusing a module that does not export it.
fn typed<Params, Results>(
    instance: &wasmtime::Instance,
    store: &mut Store<State>,
    name: &str,
) -> Result<TypedFunc<Params, Results>>
where
    Params: wasmtime::WasmParams,
    Results: wasmtime::WasmResults,
{
    instance
        .get_typed_func(&mut *store, name)
        .map_err(|_| anyhow::anyhow!("invalid_plugin_contract"))
}
