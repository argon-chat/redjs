//! A dedicated worker's global: `DedicatedWorkerGlobalScope`, its `WorkerLocation`, and what goes
//! from the worker to its creator (uncaught exceptions, console lines).

use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use std::rc::Rc;
use std::sync::Arc;

use super::super::messaging::{self, PortCore};
use super::super::util::*;
use super::Shared;
use crate::glue;

/// What the worker on this thread is.
pub(super) struct Scope {
    pub g: *mut c_void,
    pub shared: Arc<Shared>,
    pub url: ::url::Url,
    pub module: bool,
    pub inside: Arc<PortCore>,
    pub closing: Cell<bool>,
}

thread_local! {
    static SCOPE: RefCell<Option<Rc<Scope>>> = const { RefCell::new(None) };
}

pub(super) fn enter(scope: Scope) -> Rc<Scope> {
    let scope = Rc::new(scope);
    SCOPE.with(|s| *s.borrow_mut() = Some(Rc::clone(&scope)));
    scope
}

pub(super) fn leave() {
    SCOPE.with(|s| s.borrow_mut().take());
}

fn scope(g: *mut c_void) -> Option<Rc<Scope>> {
    SCOPE.with(|s| s.borrow().as_ref().filter(|s| s.g == g).cloned())
}

/// The worker `g` is, when it is one.
pub(super) fn current(g: *mut c_void) -> Option<Rc<Scope>> {
    scope(g)
}

/// `[worker <label>]` goes in front of what `g` prints, when it is a worker.
pub(crate) fn label(g: *mut c_void) -> Option<String> {
    scope(g).map(|s| s.shared.label())
}

/// The URL relative URLs of `g` resolve against: a worker's own, a window's `location.href`.
pub(super) unsafe fn base_url(g: *mut c_void) -> ::url::Url {
    if let Some(s) = scope(g) {
        return s.url.clone();
    }
    let location = get(g, glue::rjs_global(g), "location");
    let href = if is_cell(location) {
        read_string(g, get(g, location, "href")).unwrap_or_default()
    } else {
        String::new()
    };
    ::url::Url::parse(&href).unwrap_or_else(|_| ::url::Url::parse("app://redjs/").unwrap())
}

pub(super) use super::super::origin::{inner_url as origin_url, serialize as origin_of};

/// The bytes of `url` for a script loaded from `base`: a same-origin app file, a `data:` URL, or
/// the `blob` its `blob:` URL resolved to for the loading context.
#[cfg(not(feature = "no-jsc"))]
pub(super) unsafe fn load(
    source: &super::super::fsutil::Source,
    base: &::url::Url,
    url: &::url::Url,
    blob: Option<&super::super::url::BlobEntry>,
) -> Option<Vec<u8>> {
    match url.scheme() {
        "blob" => blob?.range.read().ok(),
        _ => super::super::fsutil::read_script(source, &origin_url(base), url),
    }
}

/// Runs `source` as a classic script of `g`, named `url`. The exception, if it threw.
#[cfg(not(feature = "no-jsc"))]
pub(super) unsafe fn evaluate(g: *mut c_void, source: &[u8], url: &str) -> Result<(), u64> {
    let source = source.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(source);
    let mut out = UNDEF;
    match glue::rjs_eval8(
        g,
        source.as_ptr(),
        source.len(),
        url.as_ptr(),
        url.len(),
        &mut out,
    ) {
        0 => Ok(()),
        _ => Err(out),
    }
}

/// Around the text of a module worker that no build bundled: an async function, so the text is
/// strict, has `this` undefined and declarations of its own, may `await`, and what it throws is
/// reported. It adds no line in front, so a line of the text keeps its number.
const MODULE_HEAD: &str = "(async function () {\"use strict\";";
#[cfg(not(feature = "no-jsc"))]
const MODULE_TAIL: &str = "\n}).call(undefined).catch((e) => reportError(e));";

impl Scope {
    /// A module worker from a `blob:` or `data:` URL: its text runs inside [`MODULE_HEAD`].
    pub fn runs_as_written(&self) -> bool {
        self.module && matches!(self.url.scheme(), "blob" | "data")
    }
}

/// Runs `source` as the body of a module with no imports or exports. The exception, if the text
/// does not parse; what it throws while running is reported instead.
#[cfg(not(feature = "no-jsc"))]
pub(super) unsafe fn evaluate_module_text(
    g: *mut c_void,
    source: &[u8],
    url: &str,
) -> Result<(), u64> {
    let source = source.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(source);
    let mut text = Vec::with_capacity(MODULE_HEAD.len() + source.len() + MODULE_TAIL.len());
    text.extend_from_slice(MODULE_HEAD.as_bytes());
    let body = text.len();
    text.extend_from_slice(source);
    // A hashbang is only allowed at the very start of a source: here it is a comment.
    if source.starts_with(b"#!") {
        text[body..body + 2].copy_from_slice(b"//");
    }
    text.extend_from_slice(MODULE_TAIL.as_bytes());
    evaluate(g, &text, url)
}

/// The column in the script of `g` as written, for a position in what ran: [`MODULE_HEAD`] shares
/// the first line with a module worker's text.
pub(crate) fn column_as_written(
    g: *mut c_void,
    kind: crate::errors::ErrKind,
    filename: &str,
    line: u32,
    column: u32,
) -> u32 {
    // Relayed from a worker of `g`'s own: it has the column its script was written with.
    if kind == crate::errors::ErrKind::Worker {
        return column;
    }
    match scope(g) {
        Some(s) if line == 1 && s.runs_as_written() && filename == s.url.as_str() => {
            column.saturating_sub(MODULE_HEAD.len() as u32)
        }
        _ => column,
    }
}

/// `exc`, thrown by evaluating `source` as a script, is the SyntaxError of module syntax: the text
/// parses as a module and not as a script.
#[cfg(not(feature = "no-jsc"))]
pub(super) unsafe fn failed_as_module_text(g: *mut c_void, exc: u64, source: &[u8]) -> bool {
    let source = source.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(source);
    is_cell(exc)
        && crate::errors::read_string_prop(g, exc, "name") == "SyntaxError"
        && glue::rjs_parses_only_as_module(g, source.as_ptr(), source.len()) == 1
}

// ---------------------------------------------------------------------------
// Toward the creator
// ---------------------------------------------------------------------------

/// Hands what the worker `g` did not handle to its creator: an exception to its `Worker` object, a
/// promise rejection to the window's host handler. False when `g` is not a worker.
pub(crate) unsafe fn to_parent(g: *mut c_void, exc: u64, kind: crate::errors::ErrKind) -> bool {
    let Some(s) = scope(g) else {
        return false;
    };
    if crate::agent::is_termination(g, exc) || s.shared.stopped() {
        return true;
    }
    let (header, stack) = crate::errors::describe(g, exc);
    if kind == crate::errors::ErrKind::UnhandledRejection {
        let message = if is_cell(exc) {
            crate::errors::read_string_prop(g, exc, "message")
        } else {
            String::new()
        };
        let (name, text) = if message.is_empty() {
            (String::new(), header)
        } else {
            (crate::errors::read_string_prop(g, exc, "name"), message)
        };
        super::relay_rejection(
            s.shared.parent(),
            super::Rejection {
                label: s.shared.label(),
                name,
                text,
                stack,
            },
        );
        return true;
    }
    let (filename, lineno, colno) = if is_cell(exc) {
        let filename = read_string(g, get(g, exc, "sourceURL")).unwrap_or_default();
        let line = number(g, exc, "line");
        let column = column_as_written(g, kind, &filename, line, number(g, exc, "column"));
        (filename, line, column)
    } else {
        (String::new(), 0, 0)
    };
    let (name, text) = if is_cell(exc) {
        (
            crate::errors::read_string_prop(g, exc, "name"),
            crate::errors::read_string_prop(g, exc, "message"),
        )
    } else {
        (String::new(), header.clone())
    };
    super::relay_uncaught(
        &s.shared,
        super::Uncaught {
            message: format!("Uncaught {header}"),
            filename,
            lineno,
            colno,
            name,
            text,
            stack,
        },
    );
    true
}

unsafe fn number(g: *mut c_void, obj: u64, key: &str) -> u32 {
    dec_f64(get(g, obj, key))
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map_or(0, |n| n as u32)
}

/// A console line of the worker `g`, sent to the window to reach the console hook there. False
/// when `g` is not a worker.
pub(crate) unsafe fn console_to_parent(g: *mut c_void, method: &str, line: &str) -> bool {
    let Some(s) = scope(g) else {
        return false;
    };
    forward_console(
        &s.shared,
        method.to_string(),
        format!("[worker {}] {line}", s.shared.label()),
    );
    true
}

fn forward_console(shared: &Shared, method: String, line: String) {
    messaging::run_on(shared.parent(), move |g| match scope(g) {
        Some(s) => forward_console(&s.shared, method, line),
        None => {
            if let Some(hook) = super::super::bootstrap::console_hook() {
                hook(&method, &line);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// The global
// ---------------------------------------------------------------------------

#[crate::host_fn]
unsafe fn post_message(g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(s) = scope(g) else {
        return throw_type_error(g, "Illegal invocation");
    };
    messaging::post_message(
        g,
        Some(&s.inside),
        UNDEF,
        cf,
        "Failed to execute 'postMessage' on 'DedicatedWorkerGlobalScope'",
    )
}

#[crate::host_fn]
unsafe fn close(g: *mut c_void, _cf: *mut c_void) -> u64 {
    let Some(s) = scope(g) else {
        return throw_type_error(g, "Illegal invocation");
    };
    s.closing.set(true);
    crate::web::cancel_scheduled(g);
    messaging::stop_delivery(g);
    UNDEF
}

/// The worker on this thread called `close()`.
pub(super) fn closing(g: *mut c_void) -> bool {
    scope(g).is_some_and(|s| s.closing.get())
}

#[cfg(not(feature = "no-jsc"))]
const IMPORT: &str = "Failed to execute 'importScripts' on 'WorkerGlobalScope'";

#[cfg(feature = "no-jsc")]
#[crate::host_fn]
unsafe fn import_scripts(g: *mut c_void, cf: *mut c_void) -> u64 {
    if cf_argc(cf) == 0 && scope(g).is_some_and(|s| !s.module) {
        return UNDEF;
    }
    throw_type_error(
        g,
        "Dynamic scripts are unavailable. Bundle the imports into the worker image.",
    )
}

#[cfg(not(feature = "no-jsc"))]
#[crate::host_fn]
unsafe fn import_scripts(g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(s) = scope(g) else {
        return throw_type_error(g, "Illegal invocation");
    };
    if s.module {
        return throw_type_error(
            g,
            &format!("{IMPORT}: Module scripts don't support importScripts()."),
        );
    }
    let mut urls = Vec::new();
    for i in 0..cf_argc(cf) {
        let Ok(spec) = to_js_string(g, cf_arg(cf, i)) else {
            return UNDEF;
        };
        let spec = read_string(g, spec).unwrap_or_default();
        match s.url.join(&spec) {
            Ok(url) => urls.push(url),
            Err(_) => {
                return super::super::domexception::throw(
                    g,
                    "SyntaxError",
                    &format!("{IMPORT}: The URL '{spec}' is invalid."),
                )
            }
        }
    }
    let source = super::super::fsutil::source_of(g);
    let origin = origin_url(&s.url);
    let mut scripts = Vec::with_capacity(urls.len());
    for url in &urls {
        let local = match url.scheme() {
            "blob" | "data" => true,
            _ => same_origin(url, &origin),
        };
        let blob = (url.scheme() == "blob")
            .then(|| super::super::url::lookup(g, url.as_str()))
            .flatten();
        let bytes = if local {
            load(&source, &s.url, url, blob.as_ref())
        } else {
            None
        };
        let Some(bytes) = bytes else {
            return super::super::domexception::throw(
                g,
                "NetworkError",
                &format!("{IMPORT}: The script at '{url}' failed to load."),
            );
        };
        scripts.push(bytes);
    }
    for (url, bytes) in urls.iter().zip(&scripts) {
        if let Err(exc) = evaluate(g, bytes, url.as_str()) {
            glue::rjs_throw(g, exc);
            return UNDEF;
        }
    }
    UNDEF
}

struct LocationData(::url::Url);

thread_local! {
    static LOCATION_CLASS: Cell<crate::capi::JSClassRef> = const { Cell::new(core::ptr::null_mut()) };
}

unsafe fn location<'a>(g: *mut c_void, v: u64) -> Option<&'a mut LocationData> {
    host_data::<LocationData>(g, LOCATION_CLASS.with(|c| c.get()), v)
}

macro_rules! location_getter {
    ($name:ident, |$u:ident| $body:expr) => {
        #[crate::host_fn]
        unsafe fn $name(g: *mut c_void, cf: *mut c_void) -> u64 {
            let Some(LocationData($u)) = location(g, cf_this(cf)) else {
                return throw_type_error(g, "Illegal invocation");
            };
            let value: String = $body;
            js_string(g, &value)
        }
    };
}

location_getter!(loc_href, |u| u.to_string());
location_getter!(loc_origin, |u| origin_of(u));
location_getter!(loc_protocol, |u| format!("{}:", u.scheme()));
location_getter!(loc_host, |u| match (u.host_str(), u.port()) {
    (Some(h), Some(p)) => format!("{h}:{p}"),
    (Some(h), None) => h.to_string(),
    _ => String::new(),
});
location_getter!(loc_hostname, |u| u
    .host_str()
    .unwrap_or_default()
    .to_string());
location_getter!(loc_port, |u| u
    .port()
    .map(|p| p.to_string())
    .unwrap_or_default());
location_getter!(loc_pathname, |u| u.path().to_string());
location_getter!(loc_search, |u| match u.query() {
    Some(q) if !q.is_empty() => format!("?{q}"),
    _ => String::new(),
});
location_getter!(loc_hash, |u| match u.fragment() {
    Some(f) if !f.is_empty() => format!("#{f}"),
    _ => String::new(),
});

/// The worker's global: `self`, `name`, `location`, `postMessage`, `close`, `importScripts` and
/// the event handler attributes, on `DedicatedWorkerGlobalScope`. Before `bootstrap`.
pub(crate) unsafe fn install_scope(g: *mut c_void, event_target_proto: u64) {
    let Some(s) = scope(g) else {
        return;
    };
    let global = glue::rjs_global(g);
    let global_proxy = with_state(g, |s| s.global_proxy);

    let scope_class = define_class(
        g,
        &ClassSpec {
            name: "WorkerGlobalScope",
            arity: 0,
            construct: None,
            parent_proto: event_target_proto,
            methods: &[("importScripts", 0, import_scripts)],
            getters: &[],
            accessors: &[],
        },
    );
    let dedicated = define_class(
        g,
        &ClassSpec {
            name: "DedicatedWorkerGlobalScope",
            arity: 0,
            construct: None,
            parent_proto: scope_class.proto,
            methods: &[("postMessage", 1, post_message), ("close", 0, close)],
            getters: &[],
            accessors: &[],
        },
    );
    glue::rjs_global_reset_prototype(g, dedicated.proto);

    let location_class = context_host_class::<LocationData>(g, "WorkerLocation");
    LOCATION_CLASS.with(|c| c.set(location_class));
    let location_proto = define_class(
        g,
        &ClassSpec {
            name: "WorkerLocation",
            arity: 0,
            construct: None,
            parent_proto: 0,
            methods: &[("toString", 0, loc_href)],
            getters: &[
                ("href", loc_href),
                ("origin", loc_origin),
                ("protocol", loc_protocol),
                ("host", loc_host),
                ("hostname", loc_hostname),
                ("port", loc_port),
                ("pathname", loc_pathname),
                ("search", loc_search),
                ("hash", loc_hash),
            ],
            accessors: &[],
        },
    )
    .proto;
    let location = host_create(
        g,
        location_class,
        location_proto,
        LocationData(s.url.clone()),
    );

    define(g, global, "self", global_proxy, 2);
    define(g, global, "location", location, 1 | 4);
    define(g, global, "name", js_string(g, &s.shared.info.name), 2 | 4);
    for name in [
        "onmessage",
        "onmessageerror",
        "onerror",
        "onunhandledrejection",
        "onrejectionhandled",
    ] {
        define(g, global, name, NULL, 0);
    }
}
