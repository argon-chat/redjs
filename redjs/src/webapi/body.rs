//! Reading a `Request` or `Response` body whole, and the operations of a context that wait for the
//! network.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::class_binding::*;
use super::http::stream::{Group, Handle, Ledger, Shared, Taken};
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
        // The engine ends the process rather than make a longer string.
        Kind::Text | Kind::Json if bytes.len() > i32::MAX as usize => {
            Err(error_value(g, 2, "The body is too long for a string"))
        }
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
    /// `None` for an isolate, whose budget counts its bodies and collects for them.
    ledger: Option<Arc<Ledger>>,
    collection: Collection,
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
    let mut contexts = contexts();
    let w = contexts.entry(g as usize).or_default();
    if body.request().policy.is_none() {
        let ledger = w.ledger.get_or_insert_with(|| {
            w.collection.id = crate::context::id_of(g);
            Ledger::new(g as usize)
        });
        let _ = body.ledger.set(ledger.clone());
    }
    w.bodies.add(body);
}

/// Tells the collector what `g`'s unread bodies hold.
pub(super) unsafe fn report_unread(g: *mut c_void) {
    let held = contexts()
        .get(&(g as usize))
        .and_then(|w| w.ledger.as_ref()?.report());
    if let Some(bytes) = held {
        glue::rjs_report_extra_memory(g, bytes as u64);
    }
}

// ---- responses script dropped -----------------------------------------------
//
// `(await fetch(url)).ok` leaves a response that keeps a connection, or a stream of one, until it is
// collected, and the engine sees no reason to collect. So its context is asked to when a request
// waits for the connection, or when the context has many.

#[derive(Default)]
struct Collection {
    id: Option<crate::context::ContextId>,
    queued: bool,
    /// Unread bodies after the last one.
    left: usize,
    next: Option<Instant>,
    /// Grows while collections free little: script keeps its responses.
    pause: Duration,
}

/// From this many unread bodies on, a context is asked to collect without a request waiting.
const MANY: usize = 6;

impl Waiting {
    fn collect(&mut self, origin: Option<u64>, least: usize) {
        let c = &self.collection;
        let Some(ledger) = self.ledger.as_ref().filter(|_| !c.queued) else {
            return;
        };
        if c.next.is_some_and(|at| Instant::now() < at) || self.bodies.unread(origin) < least {
            return;
        }
        self.collection.queued = true;
        let (ctx, id) = (Ctx(ledger.context as *mut c_void), self.collection.id);
        // SAFETY: a task of the context runs on its thread.
        crate::web::deliver(ctx.ptr(), id, Box::new(|g| unsafe { collect(g) }));
    }
}

/// `body` has waited for a reader for a while.
pub(super) fn collect_unread(body: &Shared) {
    let Some(ledger) = body.ledger.get() else {
        return;
    };
    if let Some(w) = contexts().get_mut(&ledger.context) {
        w.collect(None, MANY);
    }
}

/// A request waits for a connection to `origin`.
#[cfg(feature = "net-h2")]
pub(super) fn collect_unread_of(origin: u64) {
    for w in contexts().values_mut() {
        w.collect(Some(origin), 1);
    }
}

/// How many bodies hold a connection to `origin` that nobody reads from.
#[cfg(feature = "net-h2")]
pub(super) fn unread_of(origin: u64) -> usize {
    let contexts = contexts();
    contexts
        .values()
        .map(|w| w.bodies.unread(Some(origin)))
        .sum()
}

unsafe fn collect(g: *mut c_void) {
    let unread = || {
        contexts()
            .get(&(g as usize))
            .map_or(0, |w| w.bodies.unread(None))
    };
    let before = unread();
    glue::rjs_gc(g, 1);
    let after = unread();
    // The young ones are most of what is ever dropped. The rest goes without stopping script.
    let vain = 2 * after > before;
    if vain {
        glue::rjs_gc(g, 2);
    }
    if let Some(w) = contexts().get_mut(&(g as usize)) {
        let c = &mut w.collection;
        c.queued = false;
        c.pause = match vain {
            false => Duration::ZERO,
            true if after < c.left => PAUSE,
            true => (2 * c.pause).clamp(PAUSE, Duration::from_secs(60)),
        };
        c.left = after;
        c.next = Some(Instant::now() + c.pause);
    }
}

/// Enough for a concurrent collection.
const PAUSE: Duration = Duration::from_millis(250);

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
        crate::web::deliver(
            ctx.ptr(),
            id,
            Box::new(move |g| unsafe {
                let list = parked(g);
                let state = get_i(g, list, slot);
                if !is_cell(state) || crate::agent::terminating(g) {
                    return;
                }
                glue::rjs_define_index(g, list, slot, UNDEF);
                if let Some(w) = contexts().get_mut(&(g as usize)) {
                    w.free.push(slot);
                }
                resume(env(g), state, value);
            }),
        );
    }
}

// ---- fast bodies ------------------------------------------------------------

/// A chunk of at least this much is followed by the next one shortly.
const FAST: usize = 16 * 1024;
/// How long the pump expects it, within its budget. After that the reader is woken as any other.
const SHORTLY: Duration = Duration::from_millis(10);

thread_local! {
    static EXPECTING: Cell<Option<(usize, Instant)>> = const { Cell::new(None) };
}

/// `g` took a chunk of `last` bytes and now waits for more. Taking a fast body once per frame, or at a
/// turn of the host's loop for each small piece, would leave most of that time unused.
pub(super) fn expect_more(g: *mut c_void, last: usize) {
    EXPECTING.set((last >= FAST).then(|| (g as usize, Instant::now() + SHORTLY)));
}

unsafe fn expecting(g: *mut c_void) -> bool {
    EXPECTING
        .get()
        .is_some_and(|(of, until)| of == g as usize && Instant::now() < until)
}

pub(super) fn install() {
    crate::web::register_delivery(expecting);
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
