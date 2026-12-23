//! The native Web-API layer: standards-shaped classes defined through JSC's
//! own object model (native constructors, prototype methods/getters via
//! accessors, private-name internal slots, real `instanceof`).
//!
//! ## This tree is not a compatibility shim
//!
//! `CLAUDE.md` rule 1 bans backward-compatibility shims — `compat/`, `legacy/`,
//! `*-old.ts`, deprecated re-exports. That rule is about this repo's own
//! history and does NOT apply here. Nothing in this directory bridges to dead
//! code: these are implementations of *current* web platform specifications for
//! a runtime (JavaScriptCore) that ships the language and none of the browser.
//! They are forward-looking, they are the reason application code can run on
//! a native host at all, and deleting one because the folder looks like a
//! polyfill directory would remove a working API, not a crutch.
//!
//! Native here: DOMException / QuotaExceededError (every "throw an `X`
//! DOMException" in this tree is a real one — see [`domexception`]),
//! Event / CustomEvent / EventTarget, TextEncoder / TextDecoder,
//! Blob / File / FileList (in memory or path-backed, see [`blob`] and
//! [`file`]), URL / URLSearchParams, Headers / Request / Response / fetch and
//! XMLHttpRequest / ProgressEvent (see [`xhr`]; both over a
//! real HTTP/1.1 + TLS client, see [`http`], with an RFC 6265bis cookie store
//! behind `credentials` and the WebSocket handshake, see [`cookies`]),
//! ImageBitmap / HTMLImageElement / Image / createImageBitmap, document /
//! window (+ host hooks), UIEvent / MouseEvent / KeyboardEvent / WheelEvent /
//! FocusEvent / InputEvent / PointerEvent / DragEvent / DataTransfer,
//! `navigator` (a real Navigator whose `userAgent` and `onLine` the embedder
//! sets, see [`navigator`]), DOMPoint / DOMMatrix, Path2D, FormData, XMLSerializer, `structuredClone`
//! over a byte-level structured serializer (see [`serialize`]), the
//! Streams classes and the gzip/deflate codec, and the alert / confirm /
//! prompt host hooks. Console formatting and host element brands are native. Embedders
//! built without the canvas feature get the pixel-copy fallback from `bootstrap.js`.
//!
//! IndexedDB (`indexeddb`, on by default) is its own subtree — see
//! [`indexeddb`] for its client/server shape.
//!
//! Two more surfaces are behind cargo features, because an embedder that has
//! no answer for them should not ship a global that lies: `localStorage` /
//! `sessionStorage` / `StorageEvent` (`storages`, see [`storage`]) and
//! `navigator.clipboard` (`clipboard`, see [`clipboard`]). Both read through a
//! host trait declared here, exactly as [`permissions`] does.
//!
//! Install order: `web::install` (timers/rAF/performance) must come first —
//! image loading and bootstrap use the scheduler. Within this function
//! `streams::install_surface` must follow both `streams::install` and
//! `compression::install`, because `CompressionStream` wraps `RedZip`.

#[macro_use]
mod class_binding;
pub mod abort;
#[cfg(feature = "audio")]
pub mod audio;
#[cfg(feature = "audio")]
mod audio_worklet;
#[cfg(feature = "battery")]
pub mod battery;
pub mod blob;
mod body;
mod bootstrap;
#[cfg(feature = "canvas")]
pub mod canvas2d;
#[cfg(feature = "clipboard")]
pub mod clipboard;
pub mod compression;
pub mod cookies;
pub mod crypto;
pub mod dialogs;
pub mod dom;
pub mod domexception;
pub mod event_interfaces;
pub mod events;
pub mod eventsource;
pub mod fetch;
pub mod file;
pub mod file_reader;
pub mod formdata;
pub mod fsutil;
pub mod geometry;
#[doc(hidden)]
pub mod gpu_ext;
pub mod headers;
#[cfg(feature = "audio")]
pub mod hrtf;
pub mod http;
pub mod image;
#[cfg(feature = "indexeddb")]
pub mod indexeddb;
mod interface_tags;
pub mod isolate;
mod jobs;
#[cfg(feature = "audio")]
pub mod mediadevices;
#[cfg(feature = "audio")]
pub mod mediastream;
#[cfg(feature = "workers")]
pub mod messaging;
pub mod mime;
pub mod navigator;
mod origin;
#[cfg(feature = "audio")]
pub mod osc;
pub mod path2d;
#[cfg(feature = "audio")]
pub mod pcm;
pub mod performance;
pub mod permissions;
pub mod platform;
pub mod report_error;
pub mod request;
pub mod serialize;
#[cfg(feature = "storages")]
pub mod storage;
pub mod streams;
pub mod textcodec;
pub mod uievents;
pub mod url;
pub mod urlpattern;
pub mod util;
pub mod websocket;
#[cfg(feature = "workers")]
pub mod worker;
pub mod xhr;
pub mod xmlser;

use core::ffi::c_void;

pub use bootstrap::{console_hook, set_console_hook, set_console_hook_active};

use crate::trim;
use util::*;

#[cfg(not(feature = "canvas"))]
const CANVAS_FALLBACK_JS: &str = include_str!("../bootstrap.js");

/// Shared harness for the web-API tests: a real JSC context with the whole
/// native layer installed — the same thing an embedder runs. Every assertion in
/// the modules below goes through actual JS, because the half these modules can
/// get wrong is the JSC wiring (prototype chains, `instanceof`, accessor
/// `this`), and pure-Rust unit tests cannot see any of it.
#[cfg(test)]
pub mod testing {
    use crate::api::{Context, Error};

    pub fn ctx() -> Context {
        let c = Context::new();
        unsafe {
            assert_eq!(crate::ffi::redjs_web_install(c.raw()), 0);
            assert_eq!(
                crate::ffi::redjs_webshim_install(
                    c.raw(),
                    core::ptr::null(),
                    0,
                    core::ptr::null(),
                    0
                ),
                0
            );
        }
        c
    }

    /// Evaluate; the result stringified. Panics with the JS message on throw.
    pub fn s(c: &Context, src: &str) -> String {
        match c.eval(src) {
            Ok(v) => c
                .to_rust_string(v)
                .unwrap_or_else(|_| "<unstringifiable>".into()),
            Err(Error::Exception(e)) => {
                let (m, _) = c.error_info(e);
                panic!("eval threw:\n  {src}\n  → {m}")
            }
            Err(e) => panic!("eval failed:\n  {src}\n  → {e}"),
        }
    }

    /// Evaluate expecting a boolean `true`. The workhorse: a JS expression that
    /// is false fails loudly with its own source as the message.
    pub fn ok(c: &Context, src: &str) {
        let got = s(c, src);
        assert_eq!(got, "true", "expected true from: {src}");
    }

    /// The message of the exception `src` throws. Panics if it did NOT throw —
    /// which is what makes a refusal test unable to pass by accident.
    pub fn throws(c: &Context, src: &str) -> String {
        match c.eval(src) {
            Err(Error::Exception(e)) => c.error_info(e).0,
            Err(e) => panic!("expected a JS exception, got {e}: {src}"),
            Ok(v) => {
                let shown = c
                    .to_rust_string(v)
                    .unwrap_or_else(|_| "<unstringifiable>".into());
                panic!("expected a throw from `{src}`, but it returned {shown}")
            }
        }
    }

    /// The process's private bytes (commit charge), where the platform reports them.
    #[cfg(windows)]
    pub fn private_bytes() -> Option<usize> {
        #[repr(C)]
        #[derive(Default)]
        struct Counters {
            cb: u32,
            page_faults: u32,
            sizes: [usize; 8],
            private_usage: usize,
        }
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
        }
        let mut counters = Counters {
            cb: core::mem::size_of::<Counters>() as u32,
            ..Default::default()
        };
        let ok =
            unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
        (ok != 0).then_some(counters.private_usage)
    }

    #[cfg(not(windows))]
    pub fn private_bytes() -> Option<usize> {
        None
    }
}

#[crate::host_fn]
unsafe fn print(g: *mut c_void, cf: *mut c_void) -> u64 {
    let level = dec_f64(cf_arg(cf, 0)).unwrap_or(0.0) as i32;
    let msg = read_string(g, cf_arg(cf, 1)).unwrap_or_default();
    #[cfg(feature = "workers")]
    let msg = match worker::label(g) {
        Some(label) => format!("[worker {label}] {msg}"),
        None => msg,
    };
    match level {
        2 => eprintln!("[js:warn] {msg}"),
        3 => eprintln!("[js:error] {msg}"),
        _ => println!("[js] {msg}"),
    }
    UNDEF
}

/// `crate::context` fan-out: every per-context registry in this tree drops the
/// gone context's key, so a context created later at the same address installs
/// from nothing instead of being mistaken for an already-installed one. Nothing
/// here touches JS — the heap these entries pointed into no longer exists.
pub(crate) fn forget(gone: crate::context::Gone) {
    isolate::forget(gone);
    util::forget_state(gone);
    worker_scopes().lock().unwrap().remove(&gone.key);
    #[cfg(feature = "workers")]
    worker::forget(gone);
    abort::forget(gone);
    #[cfg(feature = "battery")]
    battery::forget(gone);
    blob::forget(gone);
    body::forget(gone);
    jobs::forget(gone);
    #[cfg(feature = "canvas")]
    canvas2d::forget(gone);
    #[cfg(feature = "clipboard")]
    clipboard::forget(gone);
    domexception::forget(gone);
    file::forget(gone);
    file_reader::forget(gone);
    #[cfg(feature = "audio")]
    trim::when::<{ trim::WEB_AUDIO.id }>(|| {
        audio::forget(gone);
        mediadevices::forget(gone);
        mediastream::forget(gone);
    });
    #[cfg(feature = "workers")]
    messaging::forget(gone);
    compression::forget(gone);
    dialogs::forget(gone);
    event_interfaces::forget(gone);
    eventsource::forget(gone);
    request::forget(gone);
    formdata::forget(gone);
    fsutil::forget(gone);
    geometry::forget(gone);
    headers::forget(gone);
    #[cfg(feature = "indexeddb")]
    indexeddb::forget(gone);
    navigator::forget(gone);
    origin::forget(gone);
    path2d::forget(gone);
    permissions::forget(gone);
    platform::forget(gone);
    report_error::forget(gone);
    serialize::forget(gone);
    #[cfg(feature = "storages")]
    storage::forget(gone);
    streams::forget(gone);
    uievents::forget(gone);
    url::forget(gone);
    urlpattern::forget(gone);
    if let Some(ext) = gpu_ext::get() {
        ext.forget(gone);
    }
    websocket::forget(gone);
    xhr::forget(gone);
}

fn worker_scopes() -> &'static std::sync::Mutex<std::collections::HashSet<usize>> {
    static W: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<usize>>> =
        std::sync::OnceLock::new();
    W.get_or_init(Default::default)
}

/// `g`'s global is a dedicated worker's, not a window's.
pub(crate) fn is_worker_scope(g: *mut c_void) -> bool {
    cfg!(feature = "workers") && worker_scopes().lock().unwrap().contains(&(g as usize))
}

/// The window's globals.
pub unsafe fn install(g: *mut c_void, scripts_root: &str, assets_root: &str) -> i32 {
    install_with_crypto(g, scripts_root, assets_root, crypto::Registry::default())
}

/// Installs window globals with a snapshot of the embedder's algorithms.
pub unsafe fn install_with_crypto(
    g: *mut c_void,
    scripts_root: &str,
    assets_root: &str,
    registry: crypto::Registry,
) -> i32 {
    install_profile(g, scripts_root, assets_root, false, registry)
}

/// A dedicated worker's globals: the window's without the document, UI, media and canvas.
#[cfg(feature = "workers")]
pub(crate) unsafe fn install_worker(g: *mut c_void, registry: crypto::Registry) -> i32 {
    crate::context::ensure(g);
    worker_scopes().lock().unwrap().insert(g as usize);
    install_profile(g, "", "", true, registry)
}

/// Globals only a window has; a worker's install leaves them out.
#[cfg(feature = "workers")]
const WINDOW_ONLY: &[&str] = &[
    "Image",
    "HTMLImageElement",
    "requestAnimationFrame",
    "cancelAnimationFrame",
    "requestIdleCallback",
    "cancelIdleCallback",
    "TransitionEvent",
    "AnimationEvent",
    "CompositionEvent",
    "HashChangeEvent",
    "PopStateEvent",
    "PageTransitionEvent",
    "ToggleEvent",
    "MediaQueryListEvent",
    "FormDataEvent",
    "SubmitEvent",
    "ClipboardEvent",
    "TouchEvent",
    "Touch",
    "TouchList",
];

unsafe fn initial_state(g: *mut c_void) {
    jobs::install();
    // Private-name internal slots + hot atoms.
    let s_performance = context_private_key(g, "redjs#performance");
    let s_response_body = context_private_key(g, "redjs#responseBody");
    let s_parked = context_private_key(g, "redjs#parked");
    let s_fetch = context_private_key(g, "redjs#fetchSignal");
    let s_crypto = context_private_key(g, "redjs#crypto");
    let s_listeners = context_private_key(g, "redjs#listeners");
    let s_handler_entries = context_private_key(g, "redjs#handlerEntries");
    let s_event = context_private_key(g, "redjs#event");
    let s_image = context_private_key(g, "redjs#imageBitmap");
    let s_image_request = context_private_key(g, "redjs#imageRequest");
    let s_usp = context_private_key(g, "redjs#searchParams");
    let s_iter_target = context_private_key(g, "redjs#iterTarget");
    let a_type = key(g, "type");
    let a_cb = key(g, "callback");
    let a_flags = key(g, "flags");
    let a_handle_event = key(g, "handleEvent");

    // JSON.parse for Response.json.
    let json_parse = {
        let global = crate::glue::rjs_global(g);
        let json = get(g, global, "JSON");
        let parse = get(g, json, "parse");
        crate::ffi::redjs_protect(g, parse);
        parse
    };

    // Publish a provisional state early: class installers and their runtime
    // callbacks resolve slots/atoms through it. Classes are patched in below
    // (single-threaded install; runtime callbacks can't run until JS runs).
    let global_proxy = get(g, crate::glue::rjs_global(g), "globalThis");
    crate::ffi::redjs_protect(g, global_proxy);

    put_state(
        g,
        WebState {
            svg_image_reader: None,
            svg_image_key: None,
            g,
            global_proxy,
            s_performance,
            s_response_body,
            s_parked,
            s_fetch,
            s_console: context_private_key(g, "redjs#console"),
            s_crypto,
            subtle: UNDEF,
            key_proto: UNDEF,
            key_algorithm: context_private_key(g, "redjs#keyAlgorithm"),
            key_usages: context_private_key(g, "redjs#keyUsages"),
            object_freeze: UNDEF,
            s_listeners,
            s_handler_entries,
            s_event,
            s_image,
            s_image_request,
            s_usp,
            s_iter_target,
            a_type,
            a_cb,
            a_flags,
            a_handle_event,
            event: Class {
                ctor: UNDEF,
                proto: UNDEF,
            },
            custom_event: Class {
                ctor: UNDEF,
                proto: UNDEF,
            },
            message_event_proto: UNDEF,
            event_target: Class {
                ctor: UNDEF,
                proto: UNDEF,
            },
            blob_class: core::ptr::null_mut(),
            blob: Class {
                ctor: UNDEF,
                proto: UNDEF,
            },
            url_class: core::ptr::null_mut(),
            url: Class {
                ctor: UNDEF,
                proto: UNDEF,
            },
            usp_class: core::ptr::null_mut(),
            usp: Class {
                ctor: UNDEF,
                proto: UNDEF,
            },
            usp_iter_class: core::ptr::null_mut(),
            usp_iter_proto: UNDEF,
            bitmap_class: core::ptr::null_mut(),
            bitmap: Class {
                ctor: UNDEF,
                proto: UNDEF,
            },
            image: Class {
                ctor: UNDEF,
                proto: UNDEF,
            },
            response_class: core::ptr::null_mut(),
            response: Class {
                ctor: UNDEF,
                proto: UNDEF,
            },
            document: UNDEF,
            elements: UNDEF,
            json_parse,
        },
    );
}

unsafe fn install_profile(
    g: *mut c_void,
    scripts_root: &str,
    assets_root: &str,
    worker: bool,
    registry: crypto::Registry,
) -> i32 {
    // Before the idempotence check: a recycled address whose old registrations
    // were never released is detected here, purged, and installed afresh.
    crate::context::ensure(g);
    if has_state(g) {
        return 0; // idempotent
    }
    // Refuse an out-of-order/invalid clock before publishing partial WebState.
    // Native Performance reuses the scheduling singleton rather than fabricating one.
    if !crate::web::has_scheduler(g) || !performance::clock_installed(g) {
        return 2;
    }
    fsutil::set_roots(g, scripts_root, assets_root);

    // Native console fallback for the bootstrap.
    {
        let n16: Vec<u16> = "__rjs_print".encode_utf16().collect();
        let mut f = UNDEF;
        crate::glue::rjs_function_create(
            g,
            n16.as_ptr(),
            n16.len(),
            2,
            print as *const c_void,
            &mut f,
        );
        define(g, crate::glue::rjs_global(g), "__rjs_print", f, 2);
    }

    initial_state(g);

    let (event, custom_event, event_target) = events::install(g);
    let ev_proto = event.proto;
    let et_proto = event_target.proto;
    update_state(g, |st| {
        st.event = event;
        st.custom_event = custom_event;
        st.event_target = event_target;
    });
    performance::install(g, et_proto);

    // Before any class whose methods throw "an X DOMException": they resolve
    // the prototype at throw time, but nothing here may throw a plain Error
    // that a later install would have made a DOMException.
    domexception::install(g);

    textcodec::install(g);

    let (blob_cls, blob) = blob::install(g);
    update_state(g, |st| {
        st.blob_class = blob_cls;
        st.blob = blob;
    });
    // File.prototype chains to Blob.prototype, so the Blob class must exist.
    file::install(g);

    let (url_cls, url, usp_cls, usp, usp_iter_cls, usp_iter_proto) = url::install(g);
    update_state(g, |st| {
        st.url_class = url_cls;
        st.url = url;
        st.usp_class = usp_cls;
        st.usp = usp;
        st.usp_iter_class = usp_iter_cls;
        st.usp_iter_proto = usp_iter_proto;
    });

    let (bitmap_cls, bitmap, image) = image::install(g, et_proto);
    update_state(g, |st| {
        st.bitmap_class = bitmap_cls;
        st.bitmap = bitmap;
        st.image = image;
    });

    let (resp_cls, response) = fetch::install(g);
    update_state(g, |st| {
        st.response_class = resp_cls;
        st.response = response;
    });

    if !worker {
        let (document, elements) = dom::install(g, et_proto);
        update_state(g, |st| {
            st.document = document;
            st.elements = elements;
        });
    }

    crypto::install_registry(g, false, registry);
    formdata::install(g);
    geometry::install(g);
    if !worker {
        path2d::install(g);
        xmlser::install(g);
        dialogs::install(g);
    }
    abort::install(g, et_proto);
    streams::install(g);
    compression::install(g);
    streams::install_surface(g);
    // `Blob.prototype.stream` builds on the ReadableStream that just appeared.
    blob::install_stream(g);
    if !worker {
        uievents::install(g, ev_proto);
    }
    report_error::install(g, ev_proto);
    event_interfaces::install(g, ev_proto);
    urlpattern::install(g);
    // After streams (it captures their prototypes) and before any user
    // script: the Map/Set/Error/ArrayBuffer intrinsics it reads through are
    // captured here, so a later override of `Map.prototype.entries` cannot
    // reach into a clone.
    serialize::install(g);
    // Before mediadevices / permissions / clipboard: each of them attaches to
    // whatever `navigator` exists, and it should be the real Navigator.
    navigator::install(g);
    #[cfg(feature = "battery")]
    if !worker {
        battery::install(g, et_proto);
    }
    if let Some(ext) = gpu_ext::get() {
        ext.install(g, worker);
    } else if !trim::present::<{ trim::WEB_GPU.id }>() {
        trim::absent(
            g,
            get(g, crate::glue::rjs_global(g), "navigator"),
            "navigator.",
            &trim::WEB_GPU,
            &["gpu"],
        );
    }
    #[cfg(feature = "audio")]
    if !worker {
        trim::with::<{ trim::WEB_AUDIO.id }, _>(
            || {
                audio::install(g, et_proto);
                // After audio: `navigator.mediaDevices` only ever hands out ids that
                // `AudioContext.setSinkId` can select, so the two belong together.
                mediadevices::install(g, et_proto);
                // MediaStream attaches its nodes to AudioContext and capture to MediaDevices.
                mediastream::install(g);
            },
            || {
                let names = [
                    "AudioContext",
                    "OfflineAudioContext",
                    "webkitAudioContext",
                    "MediaStream",
                ];
                trim::absent(g, crate::glue::rjs_global(g), "", &trim::WEB_AUDIO, &names);
                let navigator = get(g, crate::glue::rjs_global(g), "navigator");
                trim::absent(
                    g,
                    navigator,
                    "navigator.",
                    &trim::WEB_AUDIO,
                    &["mediaDevices"],
                );
            },
        );
    }
    // `navigator.permissions` answers from whatever `PermissionHost` the
    // embedder installed (possibly none, possibly not yet) — the hook is read
    // per call, so install order here is free.
    permissions::install(g, et_proto);
    // `WebSocket` is a real EventTarget and `MessageEvent`/`CloseEvent` are
    // real `Event` subclasses, so this needs both prototypes — and therefore
    // must follow `events::install`. Nothing connects at install time; the
    // first socket is the first `new WebSocket(...)`.
    websocket::install(g, ev_proto, et_proto);
    #[cfg(feature = "workers")]
    {
        messaging::install(g, et_proto);
        worker::install(g, et_proto);
        if worker {
            worker::install_scope(g, et_proto);
        }
    }
    // `XMLHttpRequest` / `XMLHttpRequestUpload` / `ProgressEvent`, over the
    // transport `fetch` uses. Same needs as `WebSocket`: `Event.prototype`
    // (ProgressEvent) and `EventTarget.prototype`.
    xhr::install(g, ev_proto, et_proto);
    eventsource::install(g, et_proto);
    file_reader::install(g, et_proto);
    // `navigator.clipboard` answers from whatever `ClipboardHost` the embedder
    // installed. AFTER `dom::install`, because it also lands `execCommand` on
    // `document`; the hook itself is read per call, so nothing else orders it.
    #[cfg(feature = "clipboard")]
    if !worker {
        clipboard::install(g, et_proto);
    }
    // `localStorage` / `sessionStorage` + `StorageEvent`, over whatever
    // `StorageHost` the embedder installed. Needs `Event.prototype`
    // (StorageEvent subclasses it). Both Storage proxies must be usable.
    #[cfg(feature = "storages")]
    if !worker && storage::install(g, ev_proto) != 0 {
        return 1;
    }
    // `indexedDB` & co. After `domexception` (every IDB failure is a real
    // DOMException), `serialize` (values are stored as its bytes) and
    // `navigator` (it hangs `navigator.storage` there). Nothing spawns here:
    // the server thread starts at the first open.
    #[cfg(feature = "indexeddb")]
    indexeddb::install(g, ev_proto, et_proto);
    platform::install(g, et_proto);
    // `CanvasRenderingContext2D`, `OffscreenCanvas` & co. After `platform`
    // (getImageData builds ImageData), `image`, `path2d` and `geometry`, and
    // BEFORE bootstrap.js, whose pixel-copy OffscreenCanvas stub only fills
    // in when there is none.
    #[cfg(feature = "canvas")]
    if !worker {
        canvas2d::install(g, et_proto);
    }

    if let Err(exception) = bootstrap::install(g) {
        let (mut msg, mut stack) = (UNDEF, UNDEF);
        crate::glue::rjs_error_info(g, exception, &mut msg, &mut stack);
        eprintln!(
            "[redjs] bootstrap failed: {}",
            read_string(g, msg).unwrap_or_default()
        );
        return 1;
    }
    #[cfg(feature = "workers")]
    if worker {
        let global = crate::glue::rjs_global(g);
        for name in WINDOW_ONLY {
            let key = atom(g, name);
            crate::glue::rjs_delete(g, global, key);
            crate::glue::rjs_atom_free(g, key);
        }
        return 0;
    }
    #[cfg(not(feature = "canvas"))]
    if crate::glue::rjs_kind(
        g,
        get(g, with_state(g, |s| s.global_proxy), "OffscreenCanvas"),
    ) != 9
    {
        let url = "redjs/bootstrap.js";
        let mut out = UNDEF;
        if crate::glue::rjs_eval8(
            g,
            CANVAS_FALLBACK_JS.as_ptr(),
            CANVAS_FALLBACK_JS.len(),
            url.as_ptr(),
            url.len(),
            &mut out,
        ) != 0
        {
            let (mut msg, mut stack) = (UNDEF, UNDEF);
            crate::glue::rjs_error_info(g, out, &mut msg, &mut stack);
            eprintln!(
                "[redjs] canvas fallback failed: {}",
                read_string(g, msg).unwrap_or_default()
            );
            return 1;
        }
    }
    0
}

/// The console as stderr gets it: the Console Standard's
/// formatter, and errors that say what they are.
#[cfg(test)]
mod console_tests {
    use super::testing::{ctx, ok};

    #[test]
    fn console_formats_like_a_browser_console() {
        let c = ctx();
        // Capture what the console hands the native printer.
        ok(&c, "Object.defineProperty(globalThis, '__rjs_print', { value: function (l, m) { globalThis.__got = m; }, configurable: true, writable: true }), true");
        // %c consumes its CSS and prints nothing (consola's shape).
        ok(&c, "console.log('%cinfo%c %s', 'background:#0BC;\\n  color:white', '', 'hello'), __got === 'info hello'");
        // An Error is its header, then its frames, never JSON's {}.
        ok(&c, "console.error('boom:', new TypeError('bad')), __got.indexOf('boom: TypeError: bad\\n') === 0");
        // Inside an object: the header; a BigInt does not throw.
        ok(&c, "console.log({ e: new Error('x'), n: 1n }), __got === '{\"e\":\"Error: x\",\"n\":\"1n\"}'");
        // %d, %%, leftover arguments, and a lone format string left as written.
        ok(
            &c,
            "console.log('%d items', '42.9', 'extra'), __got === '42 items extra'",
        );
        ok(&c, "console.log('100%% %s', 'done'), __got === '100% done'");
        ok(&c, "console.log('%c'), __got === '%c'");
    }
}
