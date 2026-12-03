//! Core ABI guest SDK for `wasm32-unknown-unknown` plugins.
//!
//! The host owns the calling convention, so a guest never allocates memory the
//! host has to guess about:
//!
//! 1. The host reserves the request with [`ene_alloc`], writes the JSON
//!    `Operation` there, and calls the entrypoint export with `(ptr, len)`.
//! 2. The entrypoint returns the JSON `Result<T, Failure>` packed as
//!    `((ptr as u64) << 32) | len as u64`, reusing the same exact-size
//!    allocation the host frees through [`ene_free`]. Zero means the reply
//!    could not be produced.
//! 3. A host service reply travels the same way: the host allocates it in guest
//!    memory through [`ene_alloc`] and hands the guest the pointer and length,
//!    so the guest owns the buffer it decodes and frees.
//!
//! Every import lives in the `ene` module. A guest that never calls one still
//! links, because the module is only instantiated when the host builds it.
mod http;
pub use http::{HttpReader, http_json};

use crate::{Event, Failure, HttpChunk, HttpRequest, ServiceRequest};
use serde::{Serialize, de::DeserializeOwned};

/// The request document an argument-less entrypoint never looks at.
#[doc(hidden)]
pub use serde::de::IgnoredAny;

#[link(wasm_import_module = "ene")]
unsafe extern "C" {
    /// Runs one host service, writing the reply's pointer and length into the
    /// two `u32` slots the guest passes.
    fn host_service(
        request_ptr: u32,
        request_len: u32,
        reply_ptr_ptr: u32,
        reply_len_ptr: u32,
    ) -> i32;
    /// Reports one event to the host.
    fn host_emit(event_ptr: u32, event_len: u32) -> i32;
}

/// Reserves `len` bytes of guest memory for the host to write into.
///
/// The allocation must be freed with [`ene_free`] and carries exactly `len`
/// bytes of capacity, so a `Vec::from_raw_parts(ptr, len, len)` taken from it
/// releases the same layout the allocator recorded.
#[unsafe(no_mangle)]
pub extern "C" fn ene_alloc(len: u32) -> u32 {
    if len == 0 {
        return 0;
    }
    let mut bytes = vec![0_u8; len as usize].into_boxed_slice();
    let ptr = bytes.as_mut_ptr() as u32;
    std::mem::forget(bytes);
    ptr
}

/// Releases a buffer reserved by [`ene_alloc`] or handed back by an entrypoint.
#[unsafe(no_mangle)]
pub extern "C" fn ene_free(ptr: u32, len: u32) {
    if len == 0 {
        return;
    }
    // SAFETY: `ptr` and `len` come from `ene_alloc`, which reserved that memory
    // with a capacity and length of exactly `len`, or from `hand_out`, which
    // does the same. Rebuilding the `Vec` with that layout hands the allocator
    // the exact block it gave out.
    unsafe {
        drop(Vec::from_raw_parts(
            ptr as *mut u8,
            len as usize,
            len as usize,
        ))
    }
}

/// Runs one entrypoint: decodes the host's request, calls the handler, and
/// returns the packed reply pointer and length.
///
/// [`export!`](crate::export) generates the `extern "C"` wrapper; a guest that
/// hand-writes its exports calls this directly.
pub fn dispatch<I, O, E>(ptr: u32, len: u32, handler: impl FnOnce(I) -> Result<O, E>) -> u64
where
    I: DeserializeOwned,
    O: Serialize,
    E: Into<Failure>,
{
    let reply: Result<O, Failure> = match serde_json::from_slice::<I>(&request(ptr, len)) {
        Ok(input) => handler(input).map_err(Into::into),
        Err(error) => Err(Failure::from(error)),
    };
    match serde_json::to_vec(&reply) {
        Ok(bytes) => hand_out(&bytes),
        Err(_) => 0,
    }
}

/// Declares one entrypoint export in the Core ABI shape.
///
/// ```ignore
/// ene_plugin::export! {
///     pub fn ene_invoke(operation: Operation) -> Result<Value, Failure> {
///         Ok(serde_json::json!({}))
///     }
/// }
/// ```
///
/// The handler body runs inside the generated dispatcher, so a `return` in it
/// returns from the handler and its `Result` becomes the guest reply. The
/// argument-less form ignores the request document, which the host still sends
/// as `{}`.
#[macro_export]
macro_rules! export {
    ($vis:vis fn $name:ident() -> Result<$ok:ty, $err:ty> $body:block) => {
        #[unsafe(no_mangle)]
        $vis extern "C" fn $name(ptr: u32, len: u32) -> u64 {
            $crate::dispatch::<$crate::IgnoredAny, $ok, $err>(ptr, len, |_request| $body)
        }
    };
    ($vis:vis fn $name:ident($input:ident: $input_ty:ty) -> Result<$ok:ty, $err:ty> $body:block) => {
        #[unsafe(no_mangle)]
        $vis extern "C" fn $name(ptr: u32, len: u32) -> u64 {
            $crate::dispatch::<$input_ty, $ok, $err>(ptr, len, |$input| $body)
        }
    };
}

/// Copies the request the host wrote into `ptr` for `len` bytes.
fn request(ptr: u32, len: u32) -> Vec<u8> {
    if len == 0 {
        return Vec::new();
    }
    // SAFETY: the host reserved this buffer through `ene_alloc` and wrote `len`
    // bytes before calling the entrypoint. It reads the buffer again only after
    // the entrypoint returns, so it stays live for this borrow.
    let raw = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
    raw.to_vec()
}

/// Copies `bytes` into an exact-size allocation and returns the packed pair the
/// host reads with [`ene_free`].
fn hand_out(bytes: &[u8]) -> u64 {
    let Ok(len) = u32::try_from(bytes.len()) else {
        return 0;
    };
    if len == 0 {
        return 0;
    }
    let mut out = bytes.to_vec().into_boxed_slice();
    let ptr = out.as_mut_ptr() as u32;
    std::mem::forget(out);
    (u64::from(ptr) << 32) | u64::from(len)
}

/// Runs one host service and returns its raw reply document.
fn call(request: &ServiceRequest) -> Result<Vec<u8>, Failure> {
    let input = serde_json::to_vec(request)?;
    let Ok(len) = u32::try_from(input.len()) else {
        return Err(Failure::new("request_too_large"));
    };
    let mut slots = [0_u32; 2];
    let slots_ptr = slots.as_mut_ptr();
    // SAFETY: `host_service` is the import declared above. It reads `len` bytes
    // at `input` for the duration of the call and writes two `u32` values
    // through `slots_ptr`, which points at two writable `u32`s.
    let code = unsafe {
        host_service(
            input.as_ptr() as u32,
            len,
            slots_ptr as u32,
            slots_ptr.wrapping_add(1) as u32,
        )
    };
    if code != 0 {
        return Err(Failure::new("service_failed"));
    }
    let [reply_ptr, reply_len] = slots;
    if reply_len == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: the host reserved this reply through `ene_alloc`, so it carries
    // exactly `reply_len` bytes of capacity and length. The guest owns it now
    // and frees it when the `Vec` is dropped.
    Ok(
        unsafe {
            Vec::from_raw_parts(reply_ptr as *mut u8, reply_len as usize, reply_len as usize)
        },
    )
}

/// Runs one host service and decodes its typed reply.
#[expect(
    clippy::needless_pass_by_value,
    reason = "public SDK helpers take owned request values"
)]
pub fn service<T: DeserializeOwned>(request: ServiceRequest) -> Result<T, Failure> {
    let reply = call(&request)?;
    match serde_json::from_slice::<Result<T, Failure>>(&reply) {
        Ok(result) => result,
        Err(_) => Err(Failure::new("invalid_host_reply")),
    }
}

/// Runs one host service and discards its reply without building a `Value`.
fn acknowledged(request: ServiceRequest) -> Result<(), Failure> {
    service::<serde::de::IgnoredAny>(request).map(drop)
}

/// Wait between job-status requests. The host interrupts the wait on cancellation.
pub fn http_wait(millis: u32) -> Result<(), Failure> {
    acknowledged(ServiceRequest::HttpWait { millis })
}

/// Starts an HTTP exchange through the host broker.
pub fn http_open(request: HttpRequest) -> Result<HttpChunk, Failure> {
    service(ServiceRequest::HttpOpen { request })
}

/// Reads the next chunk of a brokered response.
pub fn http_read(handle: String) -> Result<HttpChunk, Failure> {
    service(ServiceRequest::HttpRead { handle })
}

/// Releases a brokered response.
pub fn http_close(handle: String) -> Result<(), Failure> {
    service(ServiceRequest::HttpClose { handle })
}

/// Emits a structured log message to the host (`Service::Log`).
pub fn log(message: impl Into<String>) -> Result<(), Failure> {
    acknowledged(ServiceRequest::Log {
        message: message.into(),
    })
}

/// Reads this plugin's saved configuration document (`Service::Configuration`).
pub fn configuration() -> Result<serde_json::Value, Failure> {
    service(ServiceRequest::Configuration)
}

/// Reads a value from this plugin's isolated key-value state (`Service::State`).
pub fn state_read(key: impl Into<String>) -> Result<Option<serde_json::Value>, Failure> {
    service(ServiceRequest::StateRead { key: key.into() })
}

/// Writes a value into this plugin's isolated key-value state (`Service::State`).
pub fn state_write(key: impl Into<String>, value: serde_json::Value) -> Result<(), Failure> {
    acknowledged(ServiceRequest::StateWrite {
        key: key.into(),
        value,
    })
}

/// Reports an event to the host without expecting a reply.
#[expect(
    clippy::needless_pass_by_value,
    reason = "public SDK helpers take owned event values"
)]
pub fn emit(event: Event) -> Result<(), Failure> {
    let bytes = serde_json::to_vec(&event)?;
    let Ok(len) = u32::try_from(bytes.len()) else {
        return Err(Failure::new("event_too_large"));
    };
    // SAFETY: `host_emit` is the import declared above. It reads `len` bytes at
    // `bytes` and copies them before returning, so it never keeps the pointer.
    if unsafe { host_emit(bytes.as_ptr() as u32, len) } == 0 {
        Ok(())
    } else {
        Err(Failure::new("event_rejected"))
    }
}
