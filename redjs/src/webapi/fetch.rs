//! `fetch`, `Request` and `Response` (WHATWG Fetch).
//!
//! **A request either happens, or the promise rejects.** Anything this runtime cannot do is refused
//! by name, and `Response` never carries a synthetic status: the only `status: 0` is
//! `Response.error()`, tagged `type: "error"`.
//!
//! ## Bodies
//!
//! `fetch` resolves at the response's head. The body stays in the transport ([`super::http`]), which
//! reads the connection into a bounded buffer ([`super::http::stream`]) and stops while that is full.
//! `body` makes a stream over the buffer that takes from it when script reads; `text()` and its
//! siblings skip the stream and wait for the whole body. A body that breaks off fails whoever reads
//! it and is never a short one.
//!
//! A Response that is collected unread, cancelled or aborted closes its connection (HTTP/1.1) or
//! resets its stream (HTTP/2). So does the end of its context.
//!
//! ## Threading
//!
//! The transport never touches JSC. What it has for script goes through `web::schedule_native_from`
//! and settles on the pump thread with the VM lock held ([`super::body::park`]).

use core::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use super::body::{self, Kind};
use super::class_binding::{Env, JsResult};
use super::headers;
use super::http;
pub use super::http::stream::Watch;
use super::http::stream::{Group, Handle, Shared, Taken};
use super::request::{self, build_plan, extract_body, Plan};
use super::streams::{self, env};
use super::util::*;
use super::{abort, fsutil};
use crate::capi;
use crate::glue;

/// Simultaneous in-flight network requests. Without `net-h2` each one is a
/// thread; past this a request is refused loudly rather than exhausting the
/// thread pool of the process an app is running in. With `net-h2` a request is
/// a task (it queues for a connection like a browser's does), so the ceiling
/// is only a backstop against a runaway loop.
#[cfg(not(feature = "net-h2"))]
const MAX_INFLIGHT: usize = 64;
#[cfg(feature = "net-h2")]
const MAX_INFLIGHT: usize = 4096;
static INFLIGHT: AtomicUsize = AtomicUsize::new(0);

struct InFlight;

impl InFlight {
    fn new() -> Self {
        INFLIGHT.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        INFLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Response
// ---------------------------------------------------------------------------

struct ResponseState {
    data: RespData,
    /// Of a network body, for devtools: it outlives [`Body::Net`] and holds no connection.
    shared: Option<Arc<Shared>>,
}

enum Body {
    /// The spec's null body.
    Null,
    Bytes(Arc<Vec<u8>>, Option<Arc<super::isolate::Charge>>),
    /// Untouched, in the transport.
    Net(Handle),
    /// The `ReadableStream` in the `body` slot.
    Stream,
    /// Read whole without a stream.
    Spent,
}

struct RespData {
    body: Body,
    headers: Vec<(String, String)>,
    url: String,
    status: i32,
    status_text: String,
    redirected: bool,
    /// `"basic"` for a real reply, `"error"` for `Response.error()`.
    kind: &'static str,
    /// How the network delivered it, for an embedder's devtools; `None` for a
    /// response that never crossed a network (constructed, local, `data:`).
    /// Not reachable from script.
    net: Option<NetInfo>,
}

/// Transport facts about one network response (its final hop), for an
/// embedder's devtools. Never reachable from script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetInfo {
    /// `"h2"` or `"http/1.1"` (ALPN spelling, as `nextHopProtocol` reports it).
    pub protocol: &'static str,
    /// The connection had already carried an earlier request.
    pub reused: bool,
    /// Process-unique connection number: equal ids shared one connection.
    pub connection_id: u64,
    /// The address the connection was made to.
    pub remote_addr: Option<std::net::SocketAddr>,
    /// The final hop's `Set-Cookie` lines exactly as received. The jar has
    /// stored them and the `Response` script sees has none (Fetch's forbidden
    /// response-header names); this copy is for devtools only.
    pub set_cookies: Vec<String>,
    /// What the HTTP cache did for the final hop (`Hit`: no connection was
    /// used, and the transport fields above are empty). Until the body has
    /// ended, what it will do if the body is complete.
    pub cache: http::cache::Outcome,
}

/// The [`NetInfo`] of a `Response` object, if it came off the network. For an
/// embedder's devtools (skathi's Network panel): `response` is the JS
/// `Response` the app received, read on the JS thread — e.g. from a host
/// function the devtools tee calls with it. `None` for a response that never
/// crossed a network (constructed, local file, `data:`).
///
/// # Safety
/// `g` is a live context's global object and `response` a value of its heap;
/// call on that context's thread.
pub unsafe fn net_info(g: *mut c_void, response: u64) -> Option<NetInfo> {
    let state = host_data::<ResponseState>(g, with_state(g, |s| s.response_class), response)?;
    let mut info = state.data.net.clone()?;
    if let Some(outcome) = state.shared.as_ref().and_then(|s| s.outcome.get()) {
        info.cache = *outcome;
    }
    Some(info)
}

/// Shows `watch` the body of `response` from its first byte, without reading it for the app or
/// holding it back. False when its bytes are out of reach: script has begun to read them, or they
/// are in a stream of its own.
///
/// # Safety
/// As for [`net_info`].
pub unsafe fn watch_body(g: *mut c_void, response: u64, watch: Arc<dyn Watch>) -> bool {
    let class = with_state(g, |s| s.response_class);
    let Some(state) = host_data::<ResponseState>(g, class, response) else {
        return false;
    };
    match &state.data.body {
        Body::Net(body) => body.watch(watch),
        Body::Bytes(bytes, _) => {
            watch.chunk(bytes);
            watch.end(Ok(None));
        }
        Body::Null => watch.end(Ok(None)),
        Body::Stream | Body::Spent => return false,
    }
    true
}

impl RespData {
    fn mime(&self) -> String {
        http::header(&self.headers, "content-type")
            .map(|s| s.to_string())
            .unwrap_or_default()
    }
}

unsafe fn this_resp<'a>(g: *mut c_void, cf: *mut c_void) -> Option<&'a mut RespData> {
    host_data::<ResponseState>(g, with_state(g, |s| s.response_class), cf_this(cf))
        .map(|s| &mut s.data)
}

unsafe fn create_response(g: *mut c_void, data: RespData, shared: Option<Arc<Shared>>) -> u64 {
    let st = with_state(g, |s| *s);
    host_create(
        g,
        st.response_class,
        st.response.proto,
        ResponseState { data, shared },
    )
}

/// A body made by script; in an isolate it counts against the byte budget until it is read.
unsafe fn constructed_body(g: *mut c_void, bytes: Vec<u8>) -> Result<Body, u64> {
    match super::isolate::charged(g, bytes.len()) {
        Ok(charge) => Ok(Body::Bytes(Arc::new(bytes), charge)),
        Err(()) => Err(throw_error(g, 2, super::isolate::OVER_BUDGET)),
    }
}

// ---------------------------------------------------------------------------
// Errors and promises
// ---------------------------------------------------------------------------

pub const ERR: u32 = 0;
pub const TYPE_ERR: u32 = 1;

pub unsafe fn make_error(g: *mut c_void, kind: u32, name: &str, msg: &str) -> u64 {
    let m: Vec<u16> = msg.encode_utf16().collect();
    let mut err = UNDEF;
    glue::rjs_error_create(g, kind, m.as_ptr(), m.len(), &mut err);
    if !name.is_empty() && is_cell(err) {
        define(g, err, "name", js_string(g, name), 0);
    }
    err
}

/// A promise already rejected with `value`.
pub unsafe fn reject_with(g: *mut c_void, value: u64) -> u64 {
    let (mut res, mut rej, mut p) = (0u64, 0u64, 0u64);
    if crate::ffi::redjs_promise_create(g, &mut res, &mut rej, &mut p) != 0 {
        return UNDEF;
    }
    let _ = call(g, rej, UNDEF, &[value]);
    p
}

/// The rejection every refusal goes through. `TypeError` is what a browser
/// rejects `fetch` with, and the message names the thing we would not do.
pub unsafe fn reject_refusal(g: *mut c_void, msg: &str) -> u64 {
    let e = make_error(g, TYPE_ERR, "", msg);
    reject_with(g, e)
}

// ---------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------

unsafe fn body_stream(g: *mut c_void, response: u64) -> u64 {
    get_a(g, response, with_state(g, |s| s.s_response_body))
}

unsafe fn signal_of(g: *mut c_void, response: u64) -> u64 {
    get_a(g, response, with_state(g, |s| s.s_fetch))
}

/// Whether the body has been read or is being read.
unsafe fn unusable(cx: Env, response: u64, data: &RespData) -> bool {
    match data.body {
        Body::Spent => true,
        Body::Stream => streams::body::unusable(cx, body_stream(cx.g, response)),
        _ => false,
    }
}

/// The body as the stream in the `body` slot, made on first use.
unsafe fn stream_body(cx: Env, response: u64, data: &mut RespData) -> JsResult {
    let g = cx.g;
    let stream = match std::mem::replace(&mut data.body, Body::Stream) {
        Body::Null => {
            data.body = Body::Null;
            return Ok(NULL);
        }
        Body::Stream => return Ok(body_stream(g, response)),
        Body::Bytes(bytes, charge) => streams::body::memory(cx, bytes, charge)?,
        Body::Spent => streams::body::spent(cx)?,
        Body::Net(body) => {
            let signal = signal_of(g, response);
            let (stream, source) = streams::body::network(cx, body, signal)?;
            if is_cell(signal) {
                watch_signal(cx, signal, source)?;
            }
            stream
        }
    };
    set_stream(g, response, stream);
    Ok(stream)
}

unsafe fn set_stream(g: *mut c_void, response: u64, stream: u64) {
    glue::rjs_define(g, response, with_state(g, |s| s.s_response_body), stream, 0);
}

unsafe fn read_body(g: *mut c_void, cf: *mut c_void, kind: Kind, who: &str) -> u64 {
    let this = cf_this(cf);
    let Some(d) = this_resp(g, cf) else {
        return reject_refusal(g, &format!("Response.{who} called on a non-Response"));
    };
    let cx = env(g);
    if unusable(cx, this, d) {
        return reject_refusal(
            g,
            &format!("Response.{who}: body has already been consumed"),
        );
    }
    let mime = d.mime();
    let bytes = match std::mem::replace(&mut d.body, Body::Spent) {
        Body::Null => {
            d.body = Body::Null;
            Vec::new()
        }
        Body::Bytes(bytes, _) => Arc::try_unwrap(bytes).unwrap_or_else(|b| b.to_vec()),
        Body::Net(body) => return body::consume(cx, body, kind, mime, signal_of(g, this)),
        Body::Stream | Body::Spent => {
            d.body = Body::Stream;
            return streams::body::collect(cx, body_stream(g, this), kind, mime);
        }
    };
    cx.promises(body::package(g, kind, bytes, mime).map(|v| cx.resolved(v)))
}

macro_rules! resp_getter {
    ($name:ident, |$d:ident, $g:ident| $body:expr) => {
        #[crate::host_fn]
        unsafe fn $name($g: *mut c_void, cf: *mut c_void) -> u64 {
            match this_resp($g, cf) {
                Some($d) => $body,
                None => throw_type_error($g, "Response getter called on a non-Response"),
            }
        }
    };
}

resp_getter!(resp_ok, |d, g| {
    let _ = g;
    enc_bool(d.status >= 200 && d.status < 300)
});
resp_getter!(resp_status, |d, g| {
    let _ = g;
    enc_i32(d.status)
});
resp_getter!(resp_status_text, |d, g| {
    let s = d.status_text.clone();
    js_string(g, &s)
});
resp_getter!(resp_url, |d, g| {
    let s = d.url.clone();
    js_string(g, &s)
});
resp_getter!(resp_redirected, |d, g| {
    let _ = g;
    enc_bool(d.redirected)
});
#[crate::host_fn]
unsafe fn resp_body_used(g: *mut c_void, cf: *mut c_void) -> u64 {
    match this_resp(g, cf).map(|d| &d.body) {
        Some(Body::Spent) => TRUE,
        Some(Body::Stream) => enc_bool(streams::body::disturbed(
            env(g),
            body_stream(g, cf_this(cf)),
        )),
        Some(_) => FALSE,
        None => throw_type_error(g, "Response getter called on a non-Response"),
    }
}
resp_getter!(resp_type, |d, g| {
    let k = d.kind;
    js_string(g, k)
});

/// Cached per spec identity: `res.headers === res.headers`.
#[crate::host_fn]
unsafe fn resp_headers(g: *mut c_void, cf: *mut c_void) -> u64 {
    let this = cf_this(cf);
    let slot = atom_priv(g, "redjs#respHeaders");
    let cached = get_a(g, this, slot);
    if is_cell(cached) {
        glue::rjs_atom_free(g, slot);
        return cached;
    }
    let Some(d) = this_resp(g, cf) else {
        glue::rjs_atom_free(g, slot);
        return throw_type_error(g, "Response.headers on a non-Response");
    };
    let list = d.headers.clone();
    let h = headers::create(g, list);
    glue::rjs_define(g, this, slot, h, 0);
    glue::rjs_atom_free(g, slot);
    h
}

#[crate::host_fn]
unsafe fn resp_body(g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(data) = this_resp(g, cf) else {
        return throw_type_error(g, "Response.body on a non-Response");
    };
    let cx = env(g);
    cx.throws(stream_body(cx, cf_this(cf), data))
}

macro_rules! resp_reader {
    ($name:ident, $kind:ident, $who:literal) => {
        #[crate::host_fn]
        unsafe fn $name(g: *mut c_void, cf: *mut c_void) -> u64 {
            read_body(g, cf, Kind::$kind, $who)
        }
    };
}
resp_reader!(resp_array_buffer, ArrayBuffer, "arrayBuffer");
resp_reader!(resp_bytes, Bytes, "bytes");
resp_reader!(resp_text, Text, "text");
resp_reader!(resp_json, Json, "json");
resp_reader!(resp_blob, Blob, "blob");
resp_reader!(resp_form_data, FormData, "formData");

#[crate::host_fn]
unsafe fn resp_clone(g: *mut c_void, cf: *mut c_void) -> u64 {
    let this = cf_this(cf);
    let class = with_state(g, |s| s.response_class);
    let Some(state) = host_data::<ResponseState>(g, class, this) else {
        return throw_type_error(g, "Response.clone called on a non-Response");
    };
    let cx = env(g);
    let d = &mut state.data;
    if unusable(cx, this, d) {
        return throw_type_error(g, "Response.clone: body has already been consumed");
    }
    // One copy serves both when all of it is here. In an isolate it would leave the budget.
    if let Body::Net(body) = &d.body {
        if body.is_complete() && body.request().charge.is_none() {
            body.read_whole();
            if let Taken::Data(bytes, _) = body.take(|| Box::new(|| {})) {
                d.body = Body::Bytes(Arc::new(bytes), None);
            }
        }
    }
    let (body, branch) = match &d.body {
        Body::Null => (Body::Null, UNDEF),
        Body::Bytes(bytes, charge) => (Body::Bytes(bytes.clone(), charge.clone()), UNDEF),
        _ => {
            let split = stream_body(cx, this, d).and_then(|s| streams::body::split(cx, s));
            let (own, branch) = match split {
                Ok(branches) => branches,
                Err(e) => return cx.throws(Err(e)),
            };
            set_stream(g, this, own);
            (Body::Stream, branch)
        }
    };
    let data = RespData {
        body,
        headers: d.headers.clone(),
        url: d.url.clone(),
        status: d.status,
        status_text: d.status_text.clone(),
        redirected: d.redirected,
        kind: d.kind,
        net: d.net.clone(),
    };
    let copy = create_response(g, data, state.shared.clone());
    if branch != UNDEF {
        set_stream(g, copy, branch);
    }
    copy
}

/// Reads a `ResponseInit` / `RequestInit` `headers` + `status` + `statusText`.
unsafe fn response_init(
    g: *mut c_void,
    init: u64,
    default_mime: Option<String>,
) -> Result<(i32, String, Vec<(String, String)>), String> {
    let mut list = Vec::new();
    let mut status = 200i32;
    let mut status_text = String::new();
    if is_cell(init) {
        let h = get(g, init, "headers");
        list = headers::from_init(g, h)?;
        let s = get(g, init, "status");
        if s != UNDEF {
            let n = read_number(g, s);
            if !(200.0..=599.0).contains(&n) {
                return Err(format!("status {n} is outside the range 200-599"));
            }
            status = n as i32;
        }
        let t = get(g, init, "statusText");
        if t != UNDEF {
            status_text = read_string(g, t).unwrap_or_default();
        }
    }
    if let Some(mime) = default_mime {
        if !list.iter().any(|(k, _)| k == "content-type") && !mime.is_empty() {
            list.push(("content-type".into(), mime));
        }
    }
    Ok((status, status_text, list))
}

#[crate::host_fn]
unsafe fn response_construct(g: *mut c_void, cf: *mut c_void) -> u64 {
    let body_v = cf_arg(cf, 0);
    let cx = env(g);
    let streamed = streams::body::is_stream(cx, body_v);
    if streamed && streams::body::unusable(cx, body_v) {
        return throw_type_error(g, "new Response: the stream is locked or has been read");
    }
    let (bytes, implied) = if streamed {
        (None, None)
    } else {
        match extract_body(g, body_v) {
            Ok(Some((b, m))) => (Some(b), m),
            Ok(None) => (None, None),
            Err(m) => return throw_type_error(g, &format!("new Response: {m}")),
        }
    };
    let (status, status_text, headers) = match response_init(g, cf_arg(cf, 1), implied) {
        Ok(v) => v,
        Err(m) => return throw_type_error(g, &format!("new Response: {m}")),
    };
    let body = match bytes {
        _ if streamed => Body::Stream,
        None => Body::Null,
        Some(bytes) => match constructed_body(g, bytes) {
            Ok(body) => body,
            Err(thrown) => return thrown,
        },
    };
    let response = create_response(
        g,
        RespData {
            body,
            headers,
            url: String::new(),
            status,
            status_text,
            redirected: false,
            kind: "default",
            net: None,
        },
        None,
    );
    if streamed {
        set_stream(g, response, body_v);
    }
    response
}

/// `Response.json(data, init)`.
#[crate::host_fn]
unsafe fn response_static_json(g: *mut c_void, cf: *mut c_void) -> u64 {
    let global = glue::rjs_global(g);
    let stringify = get(g, get(g, global, "JSON"), "stringify");
    let text = match call(g, stringify, UNDEF, &[cf_arg(cf, 0)]) {
        Ok(v) => read_string(g, v).unwrap_or_default(),
        Err(e) => {
            glue::rjs_throw(g, e);
            return UNDEF;
        }
    };
    let (status, status_text, list) =
        match response_init(g, cf_arg(cf, 1), Some("application/json".into())) {
            Ok(v) => v,
            Err(m) => return throw_type_error(g, &format!("Response.json: {m}")),
        };
    let body = match constructed_body(g, text.into_bytes()) {
        Ok(body) => body,
        Err(thrown) => return thrown,
    };
    create_response(
        g,
        RespData {
            body,
            headers: list,
            url: String::new(),
            status,
            status_text,
            redirected: false,
            kind: "default",
            net: None,
        },
        None,
    )
}

/// `Response.error()` — the spec's network-error sentinel, and the only `status: 0` here.
#[crate::host_fn]
unsafe fn response_static_error(g: *mut c_void, _cf: *mut c_void) -> u64 {
    create_response(
        g,
        RespData {
            body: Body::Null,
            headers: Vec::new(),
            url: String::new(),
            status: 0,
            status_text: String::new(),
            redirected: false,
            kind: "error",
            net: None,
        },
        None,
    )
}

// ---------------------------------------------------------------------------
// AbortSignal
// ---------------------------------------------------------------------------

fn group_class() -> capi::JSClassRef {
    static CLS: OnceLock<usize> = OnceLock::new();
    *CLS.get_or_init(|| unsafe { make_host_class::<Group>("FetchGroup") as usize })
        as capi::JSClassRef
}

/// What was fetched with `signal`: `group` has the bodies, `sources` a weak reference to each
/// `body` stream. The signal has one algorithm for all of it, however many requests it sees.
unsafe fn fetched_with(cx: Env, signal: u64) -> u64 {
    let key = with_state(cx.g, |s| s.s_fetch);
    let known = glue::rjs_private_slot(cx.g, signal, key);
    if is_cell(known) {
        return known;
    }
    let record = cx.record();
    let group = host_create(cx.g, group_class(), UNDEF, Group::default());
    cx.put(record, "group", group);
    cx.put(record, "sources", new_array(cx.g));
    glue::rjs_define(cx.g, signal, key, record, 0);
    let callback = cx.callback(on_abort, record);
    if abort::is_signal(cx.g, signal) {
        abort::add_algorithm(cx.g, signal, callback);
    } else {
        let listen = get(cx.g, signal, "addEventListener");
        if is_cell(listen) {
            let _ = call(cx.g, listen, signal, &[js_string(cx.g, "abort"), callback]);
        }
    }
    record
}

native_callback!(env, on_abort(cx, cf) throws {
    let record = cx.capture(cf);
    let group = cx.field(record, "group");
    if let Some(group) = host_data::<Group>(cx.g, group_class(), group) {
        group.abort();
    }
    let sources = cx.field(record, "sources");
    cx.put(record, "sources", new_array(cx.g));
    let aborted = http::HttpError::aborted();
    for i in 0..array_len(cx.g, sources) {
        let source = streams::body::deref(cx, get_i(cx.g, sources, i));
        if is_cell(source) {
            let reason = body::failure(cx, &aborted, cx.field(source, "signal"), "");
            streams::body::error(cx, source, reason);
        }
    }
    Ok(UNDEF)
});

/// Has `signal` fail the stream of `source` at once, not when it is next read.
unsafe fn watch_signal(cx: Env, signal: u64, source: u64) -> Result<(), u64> {
    let record = fetched_with(cx, signal);
    let mut sources = cx.field(record, "sources");
    let len = array_len(cx.g, sources);
    let full = dec_f64(cx.field(record, "sweep")).unwrap_or(8.);
    if len as f64 >= full {
        let live = new_array(cx.g);
        let mut n = 0;
        for i in 0..len {
            let weak = get_i(cx.g, sources, i);
            if is_cell(streams::body::deref(cx, weak)) {
                glue::rjs_define_index(cx.g, live, n, weak);
                n += 1;
            }
        }
        sources = live;
        cx.put(record, "sources", live);
        cx.put(record, "sweep", enc_f64(f64::from(n * 2).max(8.)));
    }
    let at = array_len(cx.g, sources);
    glue::rjs_define_index(cx.g, sources, at, streams::body::weak(cx, source)?);
    Ok(())
}

unsafe fn signal_is_aborted(g: *mut c_void, signal: u64) -> bool {
    is_cell(signal) && truthy_flag(get(g, signal, "aborted"))
}

unsafe fn signal_reason(g: *mut c_void, signal: u64) -> u64 {
    let r = if is_cell(signal) {
        get(g, signal, "reason")
    } else {
        UNDEF
    };
    if r == UNDEF || r == NULL {
        super::domexception::create(g, "AbortError", "The operation was aborted")
    } else {
        r
    }
}

// ---------------------------------------------------------------------------
// fetch
// ---------------------------------------------------------------------------

/// A request without an answer yet.
struct Asked {
    body: Option<Handle>,
    head: bool,
}

fn asked_class() -> capi::JSClassRef {
    static CLS: OnceLock<usize> = OnceLock::new();
    *CLS.get_or_init(|| unsafe { make_host_class::<Asked>("FetchRequest") as usize })
        as capi::JSClassRef
}

unsafe fn settle(cx: Env, state: u64, result: Result<http::Response, http::HttpError>) {
    let g = cx.g;
    let asked = cx.field(state, "asked");
    let Some(asked) = host_data::<Asked>(g, asked_class(), asked) else {
        return;
    };
    let Some(body) = asked.body.take() else {
        return;
    };
    let promise = cx.field(state, "promise");
    let signal = cx.field(state, "signal");
    // An abort that landed while the head was queued still wins: the caller
    // asked for the request to stop before it observed an answer.
    let result = if body.request().is_aborted() || signal_is_aborted(g, signal) {
        Err(http::HttpError::aborted())
    } else {
        result
    };
    let resp = match result {
        Ok(resp) => resp,
        Err(e) => {
            // Browsers reject `fetch` with a TypeError for every network
            // failure; the message carries what actually went wrong.
            let err = body::failure(cx, &e, signal, "Failed to fetch");
            body.request().attach_certificate(g, err);
            cx.settle(promise, Err(err));
            return;
        }
    };
    // Fetch's "forbidden response-header names": the jar has already
    // seen them (per hop); script never does, so
    // `headers.get("set-cookie")` is null and `getSetCookie()` is [].
    let mut headers = resp.headers;
    let set_cookies: Vec<String> = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.clone())
        .collect();
    headers.retain(|(k, _)| {
        !k.eq_ignore_ascii_case("set-cookie") && !k.eq_ignore_ascii_case("set-cookie2")
    });
    let net = body.request().policy.is_none().then_some(NetInfo {
        protocol: resp.protocol,
        reused: resp.reused,
        connection_id: resp.connection_id,
        remote_addr: resp.remote_addr,
        set_cookies,
        cache: resp.cache,
    });
    let shared = Arc::clone(&body);
    let response = create_response(
        g,
        RespData {
            body: if asked.head || matches!(resp.status, 204 | 205 | 304) {
                Body::Null
            } else {
                Body::Net(body)
            },
            headers,
            url: resp.url,
            status: resp.status as i32,
            status_text: resp.status_text,
            redirected: resp.redirected,
            kind: "basic",
            net,
        },
        Some(shared),
    );
    if is_cell(signal) {
        glue::rjs_define(g, response, with_state(g, |s| s.s_fetch), signal, 0);
    }
    cx.settle(promise, Ok(response));
}

unsafe fn fetch_network(g: *mut c_void, mut plan: Plan) -> u64 {
    // A signal that is already aborted never opens a socket (spec, and it is
    // also the cheapest correct answer).
    if signal_is_aborted(g, plan.signal) {
        let reason = signal_reason(g, plan.signal);
        return reject_with(g, reason);
    }

    body::report_unread(g);
    let full = || match INFLIGHT.load(Ordering::SeqCst) {
        n if n >= MAX_INFLIGHT => Err(()),
        _ => Ok(()),
    };
    if full()
        .or_else(|e| super::isolate::collected(g, e, full))
        .is_err()
    {
        return reject_refusal(
            g,
            &format!("Failed to fetch: more than {MAX_INFLIGHT} requests are already in flight"),
        );
    }

    // The transport keeps copies of the body until the request is done.
    let upload_bytes = plan.body.as_ref().map_or(0, Vec::len);
    let Ok(upload) = super::isolate::charged(g, upload_bytes * 2) else {
        let e = error_value(g, 2, super::isolate::OVER_BUDGET);
        return reject_with(g, e);
    };
    let cancel = match http::Cancel::for_context(g) {
        Ok(c) => c,
        Err(e) => return reject_refusal(g, e),
    };
    if let Some(policy) = &cancel.policy {
        if policy.cookies.is_none() {
            plan.credentials = "omit".into();
        }
        if policy.cache().is_none() {
            plan.cache = "no-store".into();
        }
        plan.headers.retain(|(k, _)| {
            !k.eq_ignore_ascii_case("cookie") && !k.eq_ignore_ascii_case("cookie2")
        });
    }

    let head = plan.method == "HEAD";
    let req = http::Request {
        method: plan.method,
        url: plan.url,
        headers: plan.headers,
        body: plan.body,
        redirect: if plan.redirect == "error" {
            http::Redirect::Error
        } else {
            http::Redirect::Follow
        },
        // `check_supported` already refused anything else.
        credentials: super::cookies::Credentials::parse(&plan.credentials)
            .unwrap_or(super::cookies::Credentials::SameOrigin),
        connect_timeout: CONNECT_TIMEOUT,
        io_timeout: IO_TIMEOUT,
        observer: None,
        // `check_supported` already refused anything else.
        cache: http::cache::CacheMode::parse(&plan.cache).unwrap_or_default(),
    };

    let cx = env(g);
    let promise = cx.pending();
    let state = cx.record();
    cx.put(state, "promise", promise);
    cx.put(state, "signal", plan.signal);
    let over = http::exchange_over("fetch", &req);
    let (sink, body) = http::stream::Sink::new(
        cancel.clone(),
        Box::new(body::park(cx, state, settle)),
        Box::new(move |status| {
            drop(upload);
            over(status);
        }),
    );
    body.hold(Box::new(InFlight::new()));
    body::track(g, &body);
    if is_cell(plan.signal) {
        let group = cx.field(fetched_with(cx, plan.signal), "group");
        if let Some(group) = host_data::<Group>(g, group_class(), group) {
            group.add(&body);
        }
    }
    let asked = Asked {
        body: Some(body),
        head,
    };
    cx.put(state, "asked", host_create(g, asked_class(), UNDEF, asked));
    http::start_streaming(req, (*cancel).clone(), sink);
    promise
}

/// Local files and `data:` URIs — the paths that were already here, with the
/// one hole closed: a `data:` URI that does not parse now REJECTS instead of
/// resolving with a status-0 response.
unsafe fn fetch_local(g: *mut c_void, plan: &Plan) -> u64 {
    if plan.method != "GET" && plan.method != "HEAD" {
        return reject_refusal(
            g,
            &format!(
                "fetch: {} is not supported for local and data: URLs — only GET and HEAD are",
                plan.method
            ),
        );
    }
    let fetched = fsutil::fetch_url(g, &plan.url);
    if fetched.status == 0 {
        // fsutil signals "could not even be interpreted" with status 0. That is
        // a failure, and the whole point of this change is that it must not
        // reach JS wearing a Response.
        return reject_refusal(
            g,
            &format!("Failed to fetch {}: the URL could not be read", plan.url),
        );
    }
    let mime = fetched.mime.clone();
    let resp = create_response(
        g,
        RespData {
            body: if plan.method == "GET" {
                Body::Bytes(Arc::new(fetched.bytes), None)
            } else {
                Body::Null
            },
            headers: vec![("content-type".into(), mime)],
            url: plan.url.clone(),
            status: fetched.status,
            status_text: fetched.status_text.to_string(),
            redirected: false,
            kind: "basic",
            net: None,
        },
        None,
    );
    resolved_promise(g, resp)
}

#[crate::host_fn]
unsafe fn fetch_fn(g: *mut c_void, cf: *mut c_void) -> u64 {
    // Spec: `fetch` reports argument problems by REJECTING, never by throwing.
    let plan = match build_plan(g, cf_arg(cf, 0), cf_arg(cf, 1)) {
        Ok(p) => p,
        Err(m) => return reject_refusal(g, &format!("Failed to fetch: {m}")),
    };

    if let Some(policy) = super::isolate::network_policy(g) {
        if let Err(e) = policy.check(&plan.url, false) {
            return reject_refusal(g, &e);
        }
        return fetch_network(g, plan);
    }
    let lower = plan.url.trim_start().to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return fetch_network(g, plan);
    }
    if lower.starts_with("blob:") {
        return fetch_blob(g, &plan);
    }
    if let Some(scheme) = unsupported_scheme(&lower) {
        return reject_refusal(
            g,
            &format!("Failed to fetch: the {scheme}: scheme is not supported by this runtime"),
        );
    }
    fetch_local(g, &plan)
}

/// Fetch §"parse a single range header value" with allowWhitespace = true,
/// which is how the blob scheme fetch calls it: `bytes`, optional tabs or
/// spaces, `=`, then `a-b`, `a-` or `-n` with optional tabs or spaces around
/// the numbers (`bytes= 9 - 21`, as Chromium and WPT `fetch/range/blob.any.js`
/// accept), and nothing after. `(start, end)`; `None` for anything else,
/// including a list of ranges. A number too large for `u64` is `u64::MAX`:
/// the spec reads the digits as a mathematical value, so an end past the
/// Blob is clamped by the caller and a start past it is a network error.
fn parse_single_range(v: &str) -> Option<(Option<u64>, Option<u64>)> {
    let b = v.as_bytes();
    let mut i = "bytes".len();
    if !b.starts_with(b"bytes") {
        return None;
    }
    let ws = |i: &mut usize| {
        while *i < b.len() && (b[*i] == b' ' || b[*i] == b'\t') {
            *i += 1;
        }
    };
    let digits = |i: &mut usize| -> Option<u64> {
        let from = *i;
        let mut n = 0u64;
        while *i < b.len() && b[*i].is_ascii_digit() {
            n = n.saturating_mul(10).saturating_add((b[*i] - b'0') as u64);
            *i += 1;
        }
        (*i > from).then_some(n)
    };
    ws(&mut i);
    if b.get(i) != Some(&b'=') {
        return None;
    }
    i += 1;
    ws(&mut i);
    let start = digits(&mut i);
    ws(&mut i);
    if b.get(i) != Some(&b'-') {
        return None;
    }
    i += 1;
    ws(&mut i);
    let end = digits(&mut i);
    if i != b.len() {
        return None;
    }
    match (start, end) {
        (None, None) => None,
        (Some(s), Some(e)) if s > e => None,
        r => Some(r),
    }
}

/// The window the blob scheme serves of a `full`-byte Blob, given the request
/// `headers`: `(start, len, Content-Range)`, the last `None` when no `Range`
/// was asked for. `Err` is why the request is a network error. Shared by
/// `fetch` and `XMLHttpRequest` (super::xhr).
pub(crate) fn blob_range(
    full: u64,
    headers: &[(String, String)],
) -> Result<(u64, u64, Option<String>), String> {
    // "Get `Range`" combines every value with ", ", so two Range headers are
    // a list of ranges, which is a network error.
    let values: Vec<&str> = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("range"))
        .map(|(_, v)| v.as_str())
        .collect();
    if values.is_empty() {
        return Ok((0, full, None));
    }
    let v = values.join(", ");
    let Some(r) = parse_single_range(&v) else {
        return Err(format!("the Range header {v:?} is not a single byte range"));
    };
    let (s, e) = match r {
        // A suffix: the last n bytes (all of them when n is larger).
        (None, Some(n)) => (full.saturating_sub(n), full.saturating_sub(1)),
        (Some(s), e) => {
            if s >= full {
                return Err(format!(
                    "the Range {v:?} starts past the end of a {full}-byte Blob"
                ));
            }
            (s, e.map_or(full - 1, |e| e.min(full - 1)))
        }
        (None, None) => unreachable!(),
    };
    if full == 0 || e < s {
        return Err(format!("the Range {v:?} selects nothing in an empty Blob"));
    }
    Ok((s, e - s + 1, Some(format!("bytes {s}-{e}/{full}"))))
}

/// What a blob fetch settles with, all of it `Send`.
struct BlobDelivery {
    resolve: u64,
    reject: u64,
    signal: u64,
    url: String,
    status: i32,
    headers: Vec<(String, String)>,
}
unsafe impl Send for BlobDelivery {}

impl BlobDelivery {
    unsafe fn settle(self, g: *mut c_void, body: Result<Arc<Vec<u8>>, super::blob::ReadError>) {
        // An abort that landed while the read ran still wins, as for http.
        if signal_is_aborted(g, self.signal) {
            let reason = signal_reason(g, self.signal);
            let _ = call(g, self.reject, UNDEF, &[reason]);
        } else {
            match body {
                Ok(bytes) => {
                    let resp = create_response(
                        g,
                        RespData {
                            body: Body::Bytes(bytes, None),
                            headers: self.headers,
                            url: self.url,
                            status: self.status,
                            status_text: if self.status == 206 {
                                "Partial Content".into()
                            } else {
                                "OK".into()
                            },
                            redirected: false,
                            kind: "basic",
                            net: None,
                        },
                        None,
                    );
                    let _ = call(g, self.resolve, UNDEF, &[resp]);
                }
                Err(e) => {
                    // A network error, as for any blob whose read fails.
                    let err = make_error(
                        g,
                        TYPE_ERR,
                        "",
                        &format!("Failed to fetch: {}: {}", e.name(), e.message()),
                    );
                    let _ = call(g, self.reject, UNDEF, &[err]);
                }
            }
        }
        crate::ffi::redjs_unprotect(g, self.resolve);
        crate::ffi::redjs_unprotect(g, self.reject);
        if is_cell(self.signal) {
            crate::ffi::redjs_unprotect(g, self.signal);
        }
    }
}

/// Fetch §"scheme fetch" for `blob:`: GET only; the entry in this context's
/// store or a network error; `200` with `Content-Length` and `Content-Type`
/// (the Blob's type, even when it is empty), or `206` with `Content-Range`
/// for one valid `Range`. A memory Blob answers at once (its `Arc` shared
/// when the whole of it is asked for); a path-backed one is read on a read
/// thread under the snapshot rule, like `text()`.
unsafe fn fetch_blob(g: *mut c_void, plan: &Plan) -> u64 {
    if plan.method != "GET" {
        return reject_refusal(
            g,
            &format!(
                "Failed to fetch: a blob: URL can only be fetched with GET, not {}",
                plan.method
            ),
        );
    }
    let Some(entry) = super::url::lookup(g, &plan.url) else {
        return reject_refusal(g, "Failed to fetch: this blob: URL is not in the blob URL store (it was revoked, or never created)");
    };
    let (start, len, content_range) = match blob_range(entry.range.len, &plan.headers) {
        Ok(r) => r,
        Err(m) => return reject_refusal(g, &format!("Failed to fetch: {m}")),
    };
    let mut headers = vec![
        ("content-length".to_string(), len.to_string()),
        ("content-type".to_string(), entry.mime.clone()),
    ];
    if let Some(cr) = &content_range {
        headers.push(("content-range".to_string(), cr.clone()));
    }
    let status = if content_range.is_some() { 206 } else { 200 };
    if signal_is_aborted(g, plan.signal) {
        let reason = signal_reason(g, plan.signal);
        return reject_with(g, reason);
    }
    let window = super::blob::Range {
        source: entry.range.source.clone(),
        offset: entry.range.offset + start,
        len,
    };

    let (mut resolve, mut reject, mut promise) = (0u64, 0u64, 0u64);
    if crate::ffi::redjs_promise_create(g, &mut resolve, &mut reject, &mut promise) != 0 {
        return reject_refusal(g, "fetch: could not create a promise");
    }
    crate::ffi::redjs_protect(g, resolve);
    crate::ffi::redjs_protect(g, reject);
    if is_cell(plan.signal) {
        crate::ffi::redjs_protect(g, plan.signal);
    }
    // `Response.url` is serialized with "exclude fragment" (Fetch).
    let url = plan.url.split('#').next().unwrap_or_default().to_string();
    let d = BlobDelivery {
        resolve,
        reject,
        signal: plan.signal,
        url,
        status,
        headers,
    };
    if let super::blob::Source::Memory(arc) = &window.source {
        let body = if window.offset == 0 && window.len as usize == arc.len() {
            Ok(Arc::clone(arc))
        } else {
            window
                .in_memory()
                .map(|b| Arc::new(b.to_vec()))
                .ok_or(super::blob::ReadError::NotReadable)
        };
        d.settle(g, body);
        return promise;
    }
    super::blob::read_async(
        g,
        window,
        Box::new(move |g, r| unsafe { d.settle(g, r.map(Arc::new)) }),
    );
    promise
}

/// A scheme we recognise as a scheme but will not serve. Anything without a
/// scheme is a local path and goes to `fetch_local`.
pub(crate) fn unsupported_scheme(lower_url: &str) -> Option<&'static str> {
    for s in ["ws", "wss", "ftp", "ftps", "about", "chrome", "javascript"] {
        if lower_url.starts_with(s) && lower_url[s.len()..].starts_with(':') {
            return Some(s);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// install
// ---------------------------------------------------------------------------

pub unsafe fn install(g: *mut c_void) -> (crate::capi::JSClassRef, Class) {
    // Order matters only in that `Request` and `Response` both want `Headers`.
    body::install();
    headers::install(g);
    request::install(g);

    let resp_cls = context_host_class::<ResponseState>(g, "Response");
    let response = define_class(
        g,
        &ClassSpec {
            name: "Response",
            arity: 0,
            construct: Some(response_construct),
            parent_proto: 0,
            methods: &[
                ("arrayBuffer", 0, resp_array_buffer),
                ("bytes", 0, resp_bytes),
                ("text", 0, resp_text),
                ("json", 0, resp_json),
                ("blob", 0, resp_blob),
                ("formData", 0, resp_form_data),
                ("clone", 0, resp_clone),
            ],
            getters: &[
                ("ok", resp_ok),
                ("status", resp_status),
                ("statusText", resp_status_text),
                ("url", resp_url),
                ("redirected", resp_redirected),
                ("bodyUsed", resp_body_used),
                ("body", resp_body),
                ("type", resp_type),
                ("headers", resp_headers),
            ],
            accessors: &[],
        },
    );
    define(
        g,
        response.ctor,
        "json",
        make_fn(g, "json", 2, response_static_json),
        2,
    );
    define(
        g,
        response.ctor,
        "error",
        make_fn(g, "error", 0, response_static_error),
        2,
    );

    let n16: Vec<u16> = "fetch".encode_utf16().collect();
    let mut f = UNDEF;
    glue::rjs_function_create(
        g,
        n16.as_ptr(),
        n16.len(),
        2,
        fetch_fn as *const c_void,
        &mut f,
    );
    define(g, glue::rjs_global(g), "fetch", f, 2);

    (resp_cls, response)
}

// ---------------------------------------------------------------------------
// Tests — through real JS, against a real socket
// ---------------------------------------------------------------------------

#[cfg(test)]
mod body_tests;

#[cfg(test)]
pub(super) mod jsc_tests {
    use crate::api::Context;
    use crate::webapi::testing::*;
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    /// The shared `testing::ctx` installs the web classes but not the scheduler
    /// (`web::install`), which normally comes from the host. `fetch` needs it:
    /// results are delivered as native tasks on the pump, and the tests below
    /// also use `setTimeout`.
    pub(in crate::webapi) fn fetch_ctx() -> Context {
        let c = ctx();
        unsafe {
            crate::web::install(c.raw());
        }
        c
    }

    /// Runs an async body to completion, pumping the scheduler (which is where
    /// a fetch result comes back through) and the microtask queue.
    pub(in crate::webapi) fn run(c: &Context, body: &str) -> String {
        s(
            c,
            &format!(
                "globalThis.__out = '<pending>'; (async () => {{ {body} }})().then(\
                   v => {{ globalThis.__out = String(v); }}, \
                   e => {{ globalThis.__out = 'ERROR: ' + ((e && e.name ? e.name + ': ' : '') + ((e && e.message) || e)); }}); 'started'"
            ),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            unsafe {
                crate::glue::rjs_lock(c.raw());
                crate::web::pump(
                    c.raw(),
                    crate::web::PUMP_TIMERS | crate::web::PUMP_MICROTASKS,
                    core::ptr::null_mut(),
                );
                crate::glue::rjs_unlock(c.raw());
            }
            c.drain_microtasks();
            let out = s(c, "globalThis.__out");
            if out != "<pending>" {
                return out;
            }
            if Instant::now() > deadline {
                return "<timed out>".into();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A loopback listener answering each connection with the next canned reply.
    fn serve(replies: Vec<Vec<u8>>) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for reply in replies {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match sock.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            got.extend_from_slice(&buf[..n]);
                            if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                                let len = String::from_utf8_lossy(&got[..i])
                                    .lines()
                                    .find_map(|l| {
                                        l.to_ascii_lowercase()
                                            .strip_prefix("content-length:")
                                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                    })
                                    .unwrap_or(0);
                                if got.len() >= i + 4 + len {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = sock.write_all(&reply);
                let _ = sock.flush();
                let _ = sock.shutdown(std::net::Shutdown::Write);
            }
        });
        port
    }

    // -- the defect this epic exists for -------------------------------------

    #[test]
    fn an_http_url_no_longer_resolves_with_a_synthetic_status_zero() {
        // THE regression test. The old implementation logged to stderr and
        // resolved a Response with status 0 and an empty body, so a caller saw
        // a success-shaped answer to a request that never happened. Nothing
        // here may resolve with a fabricated status again: either a real
        // response comes back, or the promise rejects.
        let c = fetch_ctx();
        let port = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi".to_vec()
        ]);
        let out = run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}/x'); \
                 if (r.status === 0) return 'FABRICATED STATUS 0'; \
                 return r.status + ':' + (await r.text());"
            ),
        );
        assert_eq!(out, "200:hi");
    }

    #[test]
    fn a_failed_request_rejects_rather_than_resolving() {
        // Nothing is listening on port 1. A resolved promise here — with any
        // status, any body — is the bug.
        let c = fetch_ctx();
        let out = run(
            &c,
            "try { const r = await fetch('http://127.0.0.1:1/nope'); \
               return 'RESOLVED ' + r.status; } \
             catch (e) { return 'rejected'; }",
        );
        assert_eq!(out, "rejected", "a failed fetch must reject, not resolve");
    }

    #[test]
    fn a_failed_request_rejects_with_a_typeerror_like_a_browser() {
        let c = fetch_ctx();
        let out = run(
            &c,
            "try { await fetch('http://127.0.0.1:1/nope'); return 'RESOLVED'; } \
             catch (e) { return (e instanceof TypeError) + ':' + /Failed to fetch/.test(e.message); }",
        );
        assert_eq!(out, "true:true");
    }

    #[test]
    fn an_unsupported_scheme_rejects_by_name_instead_of_resolving() {
        let c = fetch_ctx();
        for (url, needle) in [
            ("ws://example.com/socket", "ws"),
            ("ftp://example.com/f", "ftp"),
        ] {
            let out = run(
                &c,
                &format!(
                    "try {{ const r = await fetch('{url}'); return 'RESOLVED ' + r.status; }} \
                     catch (e) {{ return e.message; }}"
                ),
            );
            assert!(
                out.contains(needle),
                "expected {needle}: to be named in the rejection, got {out}"
            );
            assert!(
                !out.starts_with("RESOLVED"),
                "{url} resolved instead of rejecting: {out}"
            );
        }
    }

    #[test]
    fn every_unsupported_option_is_refused_by_its_own_name() {
        let c = fetch_ctx();
        let cases = [
            ("{ redirect: 'manual' }", "manual"),
            ("{ credentials: 'bogus' }", "bogus"),
            ("{ mode: 'no-cors' }", "no-cors"),
            ("{ cache: 'only-if-cached' }", "only-if-cached"),
            ("{ integrity: 'sha256-abc' }", "integrity"),
            ("{ method: 'CONNECT' }", "CONNECT"),
        ];
        for (init, needle) in cases {
            let out = run(
                &c,
                &format!(
                    "try {{ const r = await fetch('http://127.0.0.1:1/x', {init}); \
                       return 'RESOLVED ' + r.status; }} \
                     catch (e) {{ return e.message; }}"
                ),
            );
            assert!(
                !out.starts_with("RESOLVED"),
                "{init} resolved instead of rejecting: {out}"
            );
            assert!(
                out.contains(needle),
                "{init} did not name {needle:?} in its refusal: {out}"
            );
        }
    }

    // -- the working path ------------------------------------------------------

    #[test]
    fn json_headers_and_status_come_back_from_a_real_server() {
        let c = fetch_ctx();
        let port = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Trace: abc\r\nContent-Length: 27\r\n\r\n{\"instance\":\"eu\",\"ok\":true}".to_vec(),
        ]);
        let out = run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}/resolve'); \
                 const j = await r.json(); \
                 return [r.ok, r.status, r.statusText, r.type, r.headers.get('x-trace'), \
                         r.headers.get('content-type'), j.instance, j.ok].join('|');"
            ),
        );
        assert_eq!(out, "true|200|OK|basic|abc|application/json|eu|true");
    }

    // -- credentials and the jar (webapi::cookies has the rules) --------------

    /// A loopback server that answers each of `n` connections with
    /// `reply(request head)` — so a reply can echo the Cookie it received.
    fn serve_fn(n: usize, reply: impl Fn(&str) -> String + Send + 'static) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for _ in 0..n {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
                let mut got = Vec::new();
                let mut buf = [0u8; 4096];
                while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => got.extend_from_slice(&buf[..k]),
                    }
                }
                let head = String::from_utf8_lossy(&got).into_owned();
                let _ = sock.write_all(reply(&head).as_bytes());
                let _ = sock.flush();
                let _ = sock.shutdown(std::net::Shutdown::Write);
            }
        });
        port
    }

    /// The reply: echo the request's Cookie header as the body, plus `extra`
    /// response headers.
    fn echo_cookie(head: &str, extra: &str) -> String {
        let cookie = head
            .lines()
            .find_map(|l| {
                l.strip_prefix("cookie: ")
                    .or_else(|| l.strip_prefix("Cookie: "))
            })
            .unwrap_or("-")
            .to_string();
        format!(
            "HTTP/1.1 200 OK\r\n{extra}Content-Length: {}\r\n\r\n{cookie}",
            cookie.len()
        )
    }

    #[test]
    fn include_stores_set_cookie_and_sends_it_back_and_omit_does_neither() {
        let _g = super::super::cookies::test_lock();
        super::super::cookies::reset_for_tests();
        let c = fetch_ctx();
        let port = serve_fn(4, |head| {
            if head.starts_with("GET /login") {
                echo_cookie(
                    head,
                    "Set-Cookie: sid=abc; Path=/; HttpOnly\r\nSet-Cookie: theme=dark; Path=/\r\n",
                )
            } else {
                echo_cookie(head, "")
            }
        });
        let out = run(
            &c,
            &format!(
                "const base = 'http://127.0.0.1:{port}'; \
                 const a = await fetch(base + '/login', {{ credentials: 'include' }}); \
                 const first = await a.text(); \
                 const hidden = [String(a.headers.get('set-cookie')), a.headers.getSetCookie().length, \
                                 [...a.headers.keys()].includes('set-cookie')].join(','); \
                 const b = await (await fetch(base + '/me', {{ credentials: 'include' }})).text(); \
                 const c = await (await fetch(base + '/me', {{ credentials: 'omit' }})).text(); \
                 const d = await (await fetch(base + '/me')).text(); \
                 return [first, hidden, b, c, d].join('|');"
            ),
        );
        assert_eq!(out, "-|null,0,false|sid=abc; theme=dark|-|-");
        super::super::cookies::reset_for_tests();
    }

    #[test]
    fn document_cookie_is_empty_and_ignores_writes() {
        let _g = super::super::cookies::test_lock();
        super::super::cookies::reset_for_tests();
        super::super::cookies::set_from_header(
            &url::Url::parse("https://example.com/").unwrap(),
            "visible=1",
            super::super::cookies::Api::Http,
        )
        .unwrap();
        let c = fetch_ctx();
        let out = s(
            &c,
            "document.cookie = 'x=1'; JSON.stringify([typeof document.cookie, document.cookie])",
        );
        assert_eq!(out, "[\"string\",\"\"]");
        assert!(
            super::super::cookies::get(None)
                .iter()
                .all(|k| k.name != "x"),
            "the write went nowhere"
        );
        super::super::cookies::reset_for_tests();
    }

    #[test]
    fn a_post_sends_its_method_headers_and_body() {
        let c = fetch_ctx();
        let port = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
        ]);
        let out = run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}/api/envelope', {{ \
                    method: 'POST', \
                    headers: {{ 'Content-Type': 'application/json', 'X-Token': 'abc' }}, \
                    body: JSON.stringify({{ hello: 'world' }}) }}); \
                 return r.status + ':' + (await r.text());"
            ),
        );
        assert_eq!(out, "200:ok");
    }

    #[test]
    fn an_error_status_is_a_resolved_response_not_a_rejection() {
        let c = fetch_ctx();
        let port = serve(vec![
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\ndown".to_vec(),
        ]);
        let out = run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}/x'); \
                 return [r.ok, r.status, r.statusText, await r.text()].join('|');"
            ),
        );
        assert_eq!(out, "false|503|Service Unavailable|down");
    }

    #[test]
    fn redirects_are_followed_and_the_final_url_is_reported() {
        let c = fetch_ctx();
        let port = serve(vec![
            b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\n\r\n".to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone".to_vec(),
        ]);
        let out = run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}/start'); \
                 return [r.status, r.redirected, r.url.endsWith('/final'), await r.text()].join('|');"
            ),
        );
        assert_eq!(out, "200|true|true|done");
    }

    #[test]
    fn net_info_reports_the_transport_and_keeps_set_cookie_for_devtools_only() {
        let c = fetch_ctx();
        let port = serve(vec![
            b"HTTP/1.1 200 OK\r\nSet-Cookie: a=1; Path=/\r\nSet-Cookie: b=2\r\nContent-Length: 2\r\n\r\nok".to_vec(),
        ]);
        let out = run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}/x'); globalThis.__resp = r; \
                 return [String(r.headers.get('set-cookie')), await r.text()].join('|');"
            ),
        );
        // Script never sees Set-Cookie (Fetch's forbidden response-header names)...
        assert_eq!(out, "null|ok");
        // ...the embedder's devtools do, with the rest of the transport facts.
        let v = c.global_get("__resp").unwrap();
        let info =
            unsafe { super::net_info(c.raw(), v.0) }.expect("a network response carries NetInfo");
        assert_eq!(info.protocol, "http/1.1");
        assert!(!info.reused);
        assert!(info.connection_id > 0);
        assert_eq!(info.remote_addr.map(|a| a.port()), Some(port));
        assert_eq!(
            info.set_cookies,
            vec!["a=1; Path=/".to_string(), "b=2".to_string()]
        );
        let constructed = c.eval("new Response('x')").unwrap();
        assert!(unsafe { super::net_info(c.raw(), constructed.0) }.is_none());
    }

    #[test]
    fn the_response_body_is_a_readable_stream() {
        let c = fetch_ctx();
        let port = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nhello world".to_vec(),
        ]);
        let out = run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}/x'); \
                 if (!(r.body instanceof ReadableStream)) return 'NOT A STREAM'; \
                 const rd = r.body.getReader(); let text = ''; \
                 for (;;) {{ const {{ value, done }} = await rd.read(); if (done) break; \
                   text += new TextDecoder().decode(value); }} \
                 return text;"
            ),
        );
        assert_eq!(out, "hello world");
    }

    #[test]
    fn a_204_has_a_null_body() {
        let c = fetch_ctx();
        let port = serve(vec![b"HTTP/1.1 204 No Content\r\n\r\n".to_vec()]);
        let out = run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}/x'); \
                 return [r.status, r.body === null, (await r.text()).length].join('|');"
            ),
        );
        assert_eq!(out, "204|true|0");
    }

    #[test]
    fn a_body_cannot_be_read_twice() {
        let c = fetch_ctx();
        let port = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi".to_vec()
        ]);
        let out = run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}/x'); \
                 await r.text(); \
                 try {{ await r.text(); return 'READ TWICE'; }} catch (e) {{ return 'rejected:' + r.bodyUsed; }}"
            ),
        );
        assert_eq!(out, "rejected:true");
    }

    // -- AbortSignal -----------------------------------------------------------

    #[test]
    fn a_pre_aborted_signal_rejects_with_its_own_reason() {
        let c = fetch_ctx();
        let out = run(
            &c,
            "const ac = new AbortController(); ac.abort(new Error('nope')); \
             try { await fetch('http://127.0.0.1:1/x', { signal: ac.signal }); return 'RESOLVED'; } \
             catch (e) { return e.message; }",
        );
        assert_eq!(out, "nope");
    }

    #[test]
    fn aborting_mid_flight_rejects_the_pending_fetch() {
        // A server that accepts and then never answers. Without the socket
        // shutdown behind AbortController this sits on the 60s read timeout.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let held = listener.accept();
            std::thread::sleep(Duration::from_secs(30));
            drop(held);
        });

        let c = fetch_ctx();
        let started = Instant::now();
        let out = run(
            &c,
            &format!(
                "const ac = new AbortController(); \
                 const p = fetch('http://127.0.0.1:{port}/silent', {{ signal: ac.signal }}); \
                 setTimeout(() => ac.abort(), 200); \
                 try {{ await p; return 'RESOLVED'; }} catch (e) {{ \
                   return e instanceof DOMException ? e.name + '/' + e.code : 'not a DOMException: ' + e.name; }}"
            ),
        );
        assert_eq!(out, "AbortError/20");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "abort did not cut the connection short"
        );
    }

    // -- Headers, which used to be a trap ---------------------------------------

    #[test]
    fn headers_set_append_and_delete_actually_do_something() {
        // These three were bound to a no-op host function: `h.set(...)` returned
        // undefined and changed nothing, so an Authorization header assembled
        // this way was never sent and never reported missing.
        let c = fetch_ctx();
        let out = run(
            &c,
            "const h = new Headers(); \
             h.set('Authorization', 'Bearer abc'); \
             h.append('X-Multi', '1'); h.append('X-Multi', '2'); \
             h.set('X-Gone', 'x'); h.delete('X-Gone'); \
             return [h.get('authorization'), h.get('x-multi'), h.has('x-gone'), String(h.get('x-gone'))].join('|');",
        );
        assert_eq!(out, "Bearer abc|1, 2|false|null");
    }

    #[test]
    fn a_headers_record_initializer_keeps_every_key() {
        // The old constructor read exactly one key — `content-type` — and
        // dropped the rest without a word.
        let c = fetch_ctx();
        let out = run(
            &c,
            "const h = new Headers({ 'Content-Type': 'application/json', \
                                     'X-Token': 'abc', 'Accept': 'text/plain' }); \
             return [h.get('content-type'), h.get('x-token'), h.get('accept')].join('|');",
        );
        assert_eq!(out, "application/json|abc|text/plain");
    }

    #[test]
    fn headers_iterate_sorted_and_from_pairs() {
        let c = fetch_ctx();
        let out = run(
            &c,
            "const h = new Headers([['x-b', '2'], ['x-a', '1']]); \
             return [...h].map(([k, v]) => k + '=' + v).join(',');",
        );
        assert_eq!(out, "x-a=1,x-b=2");
    }

    #[test]
    fn an_injected_header_value_is_refused() {
        let c = fetch_ctx();
        let out = run(
            &c,
            "const h = new Headers(); \
             try { h.set('X-Evil', 'a\\r\\nX-Injected: 1'); return 'ACCEPTED'; } \
             catch (e) { return 'refused'; }",
        );
        assert_eq!(out, "refused");
    }

    // -- Request, which used to drop its own arguments ---------------------------

    #[test]
    fn a_request_keeps_the_method_headers_and_body_it_was_given() {
        // The bootstrap stub built `{ url, method, headers: new Headers() }` and
        // discarded init.headers and init.body outright, so
        // `fetch(new Request(url, {method:'POST', body}))` sent an empty GET.
        let c = fetch_ctx();
        let out = run(
            &c,
            "const r = new Request('http://example.com/x', { \
               method: 'post', headers: { 'X-Token': 'abc' }, body: 'payload' }); \
             return [r.method, r.url, r.headers.get('x-token'), await r.text()].join('|');",
        );
        assert_eq!(out, "POST|http://example.com/x|abc|payload");
    }

    #[test]
    fn fetch_accepts_a_request_object() {
        let c = fetch_ctx();
        let port = serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
        ]);
        let out = run(
            &c,
            &format!(
                "const req = new Request('http://127.0.0.1:{port}/x', {{ method: 'POST', body: 'abc' }}); \
                 const r = await fetch(req); return r.status + ':' + (await r.text());"
            ),
        );
        assert_eq!(out, "200:ok");
    }

    #[test]
    fn a_readable_stream_body_is_refused_by_name() {
        let c = fetch_ctx();
        let out = run(
            &c,
            "const body = new ReadableStream({ start(c) { c.enqueue(new Uint8Array([1])); c.close(); } }); \
             try { await fetch('http://127.0.0.1:1/x', { method: 'POST', body }); return 'ACCEPTED'; } \
             catch (e) { return /ReadableStream/.test(e.message) ? 'named' : 'unnamed: ' + e.message; }",
        );
        assert_eq!(out, "named");
    }

    // -- Response ----------------------------------------------------------------

    #[test]
    fn response_error_is_the_only_status_zero_and_says_so() {
        let c = fetch_ctx();
        let out = run(
            &c,
            "const r = Response.error(); return r.status + '|' + r.type + '|' + r.ok;",
        );
        assert_eq!(out, "0|error|false");
    }

    #[test]
    fn response_json_builds_a_json_response() {
        let c = fetch_ctx();
        let out = run(
            &c,
            "const r = Response.json({ a: 1 }, { status: 201 }); \
             return [r.status, r.headers.get('content-type'), await r.text()].join('|');",
        );
        assert_eq!(out, "201|application/json|{\"a\":1}");
    }

    #[test]
    fn a_data_uri_still_works_and_a_broken_one_rejects() {
        let c = fetch_ctx();
        let ok = run(
            &c,
            "const r = await fetch('data:text/plain,hello'); return await r.text();",
        );
        assert_eq!(ok, "hello");

        let bad = run(
            &c,
            "try { const r = await fetch('data:text/plain;base64'); return 'RESOLVED ' + r.status; } \
             catch (e) { return 'rejected'; }",
        );
        assert_eq!(
            bad, "rejected",
            "a malformed data: URI must not resolve with a fake status"
        );
    }
}
