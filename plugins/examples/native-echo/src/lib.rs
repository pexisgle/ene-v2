//! A native extension in plain Rust: `echo` returns its arguments and
//! `ping` answers with an event. It follows the C ABI in
//! `crates/ene-platform-os/src/extension.rs`; any language that can export
//! `ene_extension_init` works the same way.
use std::{
    ffi::{CStr, CString, c_char, c_void},
    sync::OnceLock,
};

#[derive(Debug)]
#[repr(C)]
pub struct EneHost {
    abi: u32,
    context: *mut c_void,
    emit: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char),
}

#[derive(Debug)]
#[repr(C)]
pub struct EneExtension {
    abi: u32,
    call: unsafe extern "C" fn(*const c_char, *const c_char, *mut *mut c_char) -> i32,
    free_result: unsafe extern "C" fn(*mut c_char),
    shutdown: Option<unsafe extern "C" fn()>,
}

struct Host(*const EneHost);
// SAFETY: ene keeps the host table alive and its `emit` may be called from any thread.
unsafe impl Send for Host {}
// SAFETY: as above; the table itself is never written after `init`.
unsafe impl Sync for Host {}

static HOST: OnceLock<Host> = OnceLock::new();
static TABLE: EneExtension = EneExtension {
    abi: 1,
    call,
    free_result,
    shutdown: None,
};

/// # Safety
/// `host` must point to a host table that outlives the extension.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ene_extension_init(host: *const EneHost) -> *const EneExtension {
    if host.is_null() || HOST.set(Host(host)).is_err() {
        return std::ptr::null();
    }
    &raw const TABLE
}

fn emit(event: &str, json: &str) {
    let Some(Host(host)) = HOST.get() else { return };
    let (Ok(event), Ok(json)) = (CString::new(event), CString::new(json)) else {
        return;
    };
    // SAFETY: `init` stored a non-null pointer that ene keeps alive.
    let host = unsafe { &**host };
    // SAFETY: both strings are NUL-terminated and live through the call.
    unsafe { (host.emit)(host.context, event.as_ptr(), json.as_ptr()) };
}

unsafe extern "C" fn call(
    name: *const c_char,
    args: *const c_char,
    result: *mut *mut c_char,
) -> i32 {
    // SAFETY: ene passes NUL-terminated strings that live through the call.
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
    // SAFETY: as above.
    let args = unsafe { CStr::from_ptr(args) }
        .to_string_lossy()
        .into_owned();
    let (code, text) = match name.as_ref() {
        "echo" => (0, args),
        "ping" => {
            emit("pong", &args);
            (0, r#"{"sent":true}"#.to_owned())
        }
        other => (1, format!("unknown call {other}")),
    };
    let text = CString::new(text).unwrap_or_default();
    // SAFETY: ene passes a valid out-pointer and frees it with `free_result`.
    unsafe { *result = text.into_raw() };
    code
}

unsafe extern "C" fn free_result(result: *mut c_char) {
    if !result.is_null() {
        // SAFETY: `result` came from `CString::into_raw` in `call`.
        drop(unsafe { CString::from_raw(result) });
    }
}
