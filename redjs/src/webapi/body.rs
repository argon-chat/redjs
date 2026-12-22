//! Reading a `Request` or `Response` body whole, and the operations of a context that wait for the
//! network.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use super::class_binding::*;
use super::http::stream::{Group, Handle, Shared, Taken};
use super::http::{ErrorKind, HttpError};
use super::streams::env;
use super::{blob, domexception, formdata, isolate};

/// What script asked for.
#[derive(Clone, Copy)]
pub(super) enum Kind {
    ArrayBuffer,
    Bytes,
    Text,
    Json,
    Blob,
    FormData,
}

/// Script gets a body this large as it is; copying a smaller one into the heap is cheaper.
const ADOPT: usize = 64 * 1024;

unsafe extern "C" fn free_bytes(_: *mut c_void, owner: *mut c_void) {
    drop(Box::from_raw(owner.cast::<Vec<u8>>()));
}

/// `bytes` as a `Uint8Array`, or as an `ArrayBuffer`.
pub(super) unsafe fn bytes_value(g: *mut c_void, mut bytes: Vec<u8>, view: bool) -> JsResult {
    if bytes.len() < ADOPT {
        let array = make_u8(g, &bytes);
        if !is_cell(array) {
            return Err(error_value(g, 2, "Array buffer allocation failed"));
        }
        return Ok(if view { array } else { get(g, array, "buffer") });
    }
    if bytes.capacity() - bytes.len() > bytes.len() / 4 {
        bytes.shrink_to_fit();
    }
    let mut owner = Box::new(bytes);
    let (data, len) = (owner.as_mut_ptr().cast(), owner.len());
    let (free, owner) = (free_bytes as *const c_void, Box::into_raw(owner).cast());
    let mut out = UNDEF;
    let status = if view {
        crate::ffi::redjs_typedarray_external(g, 2, data, len, free, owner, &mut out)
    } else {
        crate::ffi::redjs_arraybuffer_external(g, data, len, free, owner, &mut out)
    };
    if status == 0 {
        Ok(out)
    } else {
        Err(out)
    }
}

/// The whole body as `kind`; `Err` is the exception.
pub(super) unsafe fn package(g: *mut c_void, kind: Kind, bytes: Vec<u8>, mime: String) -> JsResult {
    let text = |bytes: &[u8]| {
        let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
        js_string(g, &String::from_utf8_lossy(body))
    };
    match kind {
        Kind::ArrayBuffer => bytes_value(g, bytes, false),
        Kind::Bytes => bytes_value(g, bytes, true),
        Kind::Text => Ok(text(&bytes)),
        Kind::Json => call(g, with_state(g, |s| s.json_parse), UNDEF, &[text(&bytes)]),
        Kind::Blob => blob::try_create(g, UNDEF, bytes, mime),
        Kind::FormData => formdata::decode(g, bytes, &mime),
    }
}

/// The exception for a request or a body that failed. `what` begins the message of a network error.
pub(super) unsafe fn failure(cx: Env, error: &HttpError, signal: u64, what: &str) -> u64 {
    match error.kind {
        ErrorKind::Aborted => {
            if is_cell(signal) && truthy_flag(cx.field(signal, "aborted")) {
                let reason = cx.field(signal, "reason");
                if reason != UNDEF && reason != NULL {
                    return reason;
                }
            }
            domexception::create(cx.g, "AbortError", "The operation was aborted")
        }
        ErrorKind::OverBudget => {
            domexception::create(cx.g, "QuotaExceededError", isolate::OVER_BUDGET)
        }
        _ => cx.type_error(&format!("{what}: {}", error.message)),
    }
}

// ---- operations that wait for the network -----------------------------------

#[derive(Default)]
struct Waiting {
    /// Every response body of the context, for its end.
    bodies: Group,
    free: Vec<u32>,
    slots: u32,
}

fn contexts() -> MutexGuard<'static, HashMap<usize, Waiting>> {
    static CONTEXTS: OnceLock<Mutex<HashMap<usize, Waiting>>> = OnceLock::new();
    CONTEXTS.get_or_init(Default::default).lock().unwrap()
}

/// The context is gone: so are its connections.
pub(crate) fn forget(gone: crate::context::Gone) {
    let waiting = contexts().remove(&gone.key);
    if let Some(mut w) = waiting {
        w.bodies.abort();
    }
}

pub(super) fn track(g: *mut c_void, body: &Arc<Shared>) {
    contexts().entry(g as usize).or_default().bodies.add(body);
}

/// The objects of parked operations. An array of the context's own rather than protected values, so
/// that a context that ends with operations pending takes them along.
unsafe fn parked(g: *mut c_void) -> u64 {
    let key = with_state(g, |s| s.s_parked);
    let global = glue::rjs_global(g);
    let list = glue::rjs_private_slot(g, global, key);
    if is_cell(list) {
        return list;
    }
    let list = new_array(g);
    glue::rjs_define(g, global, key, list, 0);
    list
}

#[derive(Clone, Copy)]
struct Ctx(*mut c_void);
// SAFETY: only names the queue to post to; never dereferenced off its thread.
unsafe impl Send for Ctx {}
impl Ctx {
    fn ptr(self) -> *mut c_void {
        self.0
    }
}

/// Keeps `state` alive until the returned function is called, on any thread; `resume` then runs with
/// it on the context's own.
pub(super) unsafe fn park<T: Send + 'static>(
    cx: Env,
    state: u64,
    resume: unsafe fn(Env, u64, T),
) -> impl FnOnce(T) + Send + 'static {
    let slot = {
        let mut contexts = contexts();
        let w = contexts.entry(cx.g as usize).or_default();
        w.free.pop().unwrap_or_else(|| {
            w.slots += 1;
            w.slots - 1
        })
    };
    glue::rjs_define_index(cx.g, parked(cx.g), slot, state);
    let (ctx, id) = (Ctx(cx.g), crate::context::id_of(cx.g));
    move |value| {
        crate::web::schedule_native_from(
            ctx.ptr(),
            id,
            0.0,
            Box::new(move |g| unsafe {
                let list = parked(g);
                let state = get_i(g, list, slot);
                glue::rjs_define_index(g, list, slot, UNDEF);
                if let Some(w) = contexts().get_mut(&(g as usize)) {
                    w.free.push(slot);
                }
                resume(env(g), state, value);
            }),
        );
    }
}

// ---- reading a network body whole -------------------------------------------

struct Consumer {
    body: Handle,
    kind: Kind,
    mime: String,
}

fn consumer_class() -> crate::capi::JSClassRef {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| unsafe { make_host_class::<Consumer>("BodyConsumer") as usize })
        as crate::capi::JSClassRef
}

const BROKE: &str = "The response body could not be read";

/// A promise for the whole of an untouched `body`.
pub(super) unsafe fn consume(cx: Env, body: Handle, kind: Kind, mime: String, signal: u64) -> u64 {
    body.read_whole();
    let promise = cx.pending();
    if body.is_over() {
        cx.settle(promise, finish(cx, &body, kind, mime, signal));
        return promise;
    }
    let state = cx.record();
    let consumer = host_create(cx.g, consumer_class(), UNDEF, Consumer { body, kind, mime });
    cx.put(state, "consumer", consumer);
    cx.put(state, "promise", promise);
    cx.put(state, "signal", signal);
    wait(cx, state);
    promise
}

unsafe fn finish(cx: Env, body: &Handle, kind: Kind, mime: String, signal: u64) -> JsResult {
    let taken = body.take(|| Box::new(|| {}));
    // What a failed body left in the buffer goes now, not with the promise's garbage.
    body.cancel();
    match taken {
        Taken::Data(bytes, _) => package(cx.g, kind, bytes, mime),
        Taken::Failed(e) => Err(failure(cx, &e, signal, BROKE)),
        Taken::End | Taken::Pending => package(cx.g, kind, Vec::new(), mime),
    }
}

unsafe fn wait(cx: Env, state: u64) {
    let c = cx.field(state, "consumer");
    let Some(c) = host_data::<Consumer>(cx.g, consumer_class(), c) else {
        return;
    };
    if !c.body.when_over(|| {
        let resume = park(cx, state, |cx, state, ()| wait(cx, state));
        Box::new(move || resume(()))
    }) {
        return;
    }
    let mime = std::mem::take(&mut c.mime);
    let result = finish(cx, &c.body, c.kind, mime, cx.field(state, "signal"));
    cx.settle(cx.field(state, "promise"), result);
}
