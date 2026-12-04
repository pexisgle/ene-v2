//! Loads a desktop plugin's native extension through ene's small C ABI.
//!
//! ```c
//! #define ENE_EXTENSION_ABI 1
//! typedef struct EneHost {
//!     uint32_t abi;
//!     void *context;
//!     /* Sends an event to the plugin's ene.native.on handlers. Any thread. */
//!     void (*emit)(void *context, const char *event, const char *json);
//! } EneHost;
//! typedef struct EneExtension {
//!     uint32_t abi;
//!     /* Handles ene.native.call(name, args). Sets *result to JSON (or an
//!        error message when it returns non-zero) that the extension owns
//!        until free_result. */
//!     int32_t (*call)(const char *name, const char *args, char **result);
//!     void (*free_result)(char *result);
//!     void (*shutdown)(void); /* may be NULL */
//! } EneExtension;
//! const EneExtension *ene_extension_init(const EneHost *host);
//! ```
//!
//! The library runs in a process of its own, so this module only crosses
//! strings: the caller turns them into its protocol.
use anyhow::{Context as _, Result, ensure};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    path::Path,
};

const ABI: u32 = 1;

/// Receives `(event, json)` from the extension, possibly on its own threads.
pub type Emit = Box<dyn Fn(&str, &str) + Send + Sync>;

#[derive(Debug)]
#[repr(C)]
struct EneHost {
    abi: u32,
    context: *mut c_void,
    emit: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char),
}

#[derive(Debug)]
#[repr(C)]
struct EneExtension {
    abi: u32,
    call: unsafe extern "C" fn(*const c_char, *const c_char, *mut *mut c_char) -> i32,
    free_result: unsafe extern "C" fn(*mut c_char),
    shutdown: Option<unsafe extern "C" fn()>,
}

type Init = unsafe extern "C" fn(*const EneHost) -> *const EneExtension;

/// A loaded extension. The library and the host table stay loaded until
/// the process exits, since extension threads may still call `emit`.
#[derive(Debug)]
pub struct Extension {
    table: &'static EneExtension,
}

impl Extension {
    pub fn load(library: &Path, emit: Emit) -> Result<Self> {
        // SAFETY: loading runs the library's initializers; the user installed
        // this plugin and chose to trust it, and it runs in its own process.
        let library = unsafe { libloading::Library::new(library) }
            .with_context(|| format!("cannot load {}", library.display()))?;
        let library: &'static libloading::Library = Box::leak(Box::new(library));
        // SAFETY: the symbol is declared by the ABI above with this signature.
        let init = unsafe { library.get::<Init>(b"ene_extension_init\0") }
            .context("the library has no ene_extension_init")?;
        let context: &'static Emit = Box::leak(Box::new(emit));
        let host: &'static EneHost = Box::leak(Box::new(EneHost {
            abi: ABI,
            context: std::ptr::from_ref(context).cast_mut().cast(),
            emit: emit_event,
        }));
        // SAFETY: `host` lives for the rest of the process, as the ABI requires.
        let table = unsafe { init(host) };
        ensure!(!table.is_null(), "the extension refused to start");
        // SAFETY: the extension returned a non-null table it keeps alive.
        let table = unsafe { &*table };
        ensure!(
            table.abi == ABI,
            "the extension uses ABI {}, ene uses {ABI}",
            table.abi
        );
        Ok(Self { table })
    }

    /// Calls `name` with JSON arguments; `Err` carries the extension's message.
    pub fn call(&self, name: &str, args: &str) -> Result<String, String> {
        let name = CString::new(name).map_err(|_| "invalid call name".to_owned())?;
        let args = CString::new(args).map_err(|_| "invalid arguments".to_owned())?;
        let mut result: *mut c_char = std::ptr::null_mut();
        // SAFETY: both strings are NUL-terminated and outlive the call, and
        // `result` is a valid out-pointer.
        let code = unsafe { (self.table.call)(name.as_ptr(), args.as_ptr(), &raw mut result) };
        let text = if result.is_null() {
            String::new()
        } else {
            // SAFETY: the ABI makes `result` a NUL-terminated string the
            // extension owns until `free_result`.
            let text = unsafe { CStr::from_ptr(result) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: `result` came from this extension and is freed once.
            unsafe { (self.table.free_result)(result) };
            text
        };
        if code == 0 { Ok(text) } else { Err(text) }
    }
}

impl Drop for Extension {
    fn drop(&mut self) {
        if let Some(shutdown) = self.table.shutdown {
            // SAFETY: the extension offered this function for exactly this.
            unsafe { shutdown() };
        }
    }
}

unsafe extern "C" fn emit_event(context: *mut c_void, event: *const c_char, json: *const c_char) {
    if context.is_null() || event.is_null() {
        return;
    }
    // SAFETY: `context` is the leaked `Emit` this module handed out.
    let emit = unsafe { &*context.cast::<Emit>() };
    // SAFETY: the ABI makes `event` a NUL-terminated string for this call.
    let event = unsafe { CStr::from_ptr(event) }.to_string_lossy();
    let json = if json.is_null() {
        "null".into()
    } else {
        // SAFETY: the ABI makes `json` a NUL-terminated string for this call.
        unsafe { CStr::from_ptr(json) }.to_string_lossy()
    };
    // A panic must not unwind into the extension's C frames.
    let _ignored = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| emit(&event, &json)));
}
