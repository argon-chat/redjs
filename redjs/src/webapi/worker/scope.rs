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

/// The URL whose origin `url` has: a `blob:` URL's inner one, else `url`.
pub(super) fn origin_url(url: &::url::Url) -> ::url::Url {
    if url.scheme() == "blob" {
        if let Ok(inner) = ::url::Url::parse(url.path()) {
            return inner;
        }
    }
    url.clone()
}

/// The serialized origin of `url`; `null` when it is opaque (`data:`).
pub(super) fn origin_of(url: &::url::Url) -> String {
    let url = origin_url(url);
    match url.host_str() {
        Some(host) if url.scheme() != "data" => match url.port() {
            Some(port) => format!("{}://{host}:{port}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        },
        _ => "null".to_string(),
    }
}

/// The bytes of `url` for a script of the worker `g`: a same-origin app file, a `blob:` or a
/// `data:` URL.
pub(super) unsafe fn load(
    source: &super::super::fsutil::Source,
    base: &::url::Url,
    url: &::url::Url,
    blob: Option<&super::super::url::BlobEntry>,
) -> Option<Vec<u8>> {
    match url.scheme() {
        "blob" => match blob {
            Some(entry) => entry.range.read().ok(),
            None => super::super::url::lookup_any(url.as_str())?
                .range
                .read()
                .ok(),
        },
        _ => super::super::fsutil::read_script(source, &origin_url(base), url),
    }
}

/// Runs `source` as a classic script of `g`, named `url`. The exception, if it threw.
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

/// `exc`, thrown by evaluating `source` as a classic script, is the SyntaxError of module syntax:
/// the text is a module and not a script.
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
        (
            read_string(g, get(g, exc, "sourceURL")).unwrap_or_default(),
            number(g, exc, "line"),
            number(g, exc, "column"),
        )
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

const IMPORT: &str = "Failed to execute 'importScripts' on 'WorkerGlobalScope'";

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
        let bytes = if local {
            load(&source, &s.url, url, None)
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
    let global_proxy = state(g).global_proxy;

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

    let location_class = make_host_class::<LocationData>("WorkerLocation");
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
