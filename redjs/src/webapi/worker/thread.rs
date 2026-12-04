//! A worker's thread: load the script, make the context (from a native image when the embedder
//! has one), run the script, then the event loop until it closes or is terminated.

use core::ffi::c_void;
use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use super::super::fsutil;
use super::super::messaging::{self, PortCore};
use super::scope::{self, Scope};
use super::{ScriptKind, ScriptRequest, Shared};
use crate::glue;

const STACK: usize = 8 << 20;

/// Waits at most this long between checks for a termination.
const MAX_WAIT_MS: f64 = 1000.0;

pub(super) struct Start {
    pub shared: Arc<Shared>,
    pub url: ::url::Url,
    pub module: bool,
    pub inside: Arc<PortCore>,
    pub source: fsutil::Source,
    pub blob: Option<super::super::url::BlobEntry>,
}

pub(super) fn spawn(start: Start) {
    let shared = Arc::clone(&start.shared);
    let spawned = std::thread::Builder::new()
        .name(format!("redjs-worker:{}", shared.label()))
        .stack_size(STACK)
        .spawn(move || run(start));
    if spawned.is_err() {
        super::load_failed(&shared);
        super::ended(&shared);
        super::exited(shared.info.id);
    }
}

fn run(start: Start) {
    let shared = Arc::clone(&start.shared);
    if !shared.stopped() {
        // SAFETY: this thread owns the context it makes and nothing else.
        unsafe { run_worker(start) };
    }
    super::ended(&shared);
    super::exited(shared.info.id);
}

unsafe fn run_worker(start: Start) {
    let Start {
        shared,
        url,
        module,
        inside,
        source,
        blob,
    } = start;
    let Some(bytes) = scope::load(&source, &url, &url, blob.as_ref()) else {
        super::load_failed(&shared);
        return;
    };
    let entry = if matches!(url.scheme(), "blob" | "data") {
        super::select_image(None, url.as_str())
    } else {
        let path = url.path().trim_start_matches('/').to_string();
        let image = super::script_image(&ScriptRequest {
            kind: ScriptKind::Worker,
            url: url.as_str(),
            path: &path,
            source: &bytes,
        });
        super::select_image(image, url.as_str())
    };

    let context = crate::api::Context::new();
    let g = context.raw();
    let Some(id) = crate::context::id_of(g) else {
        return;
    };
    let handle = crate::agent::prepare(g);
    shared.publish(id, handle.clone());
    let waker = crate::web::set_own_loop(id);
    crate::web::set_thread_pump_budget_us(Some(0));

    let scope = scope::enter(Scope {
        g,
        shared: Arc::clone(&shared),
        url: url.clone(),
        module,
        inside: Arc::clone(&inside),
        closing: Cell::new(false),
    });
    crate::web::start_time_origin(g);
    let installed = crate::ffi::redjs_web_install(g) == 0 && super::super::install_worker(g) == 0;
    if installed {
        fsutil::set_source(g, &source);
        fsutil::set_base(g, scope::origin_url(&url));
        let origin = scope::origin_of(&url);
        super::super::url::set_blob_origin(g, if origin == "null" { "sk" } else { &origin });
        #[cfg(feature = "indexeddb")]
        if origin == "null" {
            super::super::indexeddb::set_opaque_origin(g, true);
        }
        messaging::bind(g, glue::rjs_global(g), &inside);
        if let Some(hook) = super::INIT.get() {
            hook(&shared.info, g);
        }
        glue::rjs_lock(g);
        start_script(&context, &bytes, url.as_str(), entry);
        crate::web::checkpoint(g);
        glue::rjs_unlock(g);
        messaging::enable(&inside);
        event_loop(g, &shared, &waker);
    } else {
        eprintln!("[redjs] worker {}: its global could not be installed", url);
        super::load_failed(&shared);
    }

    super::terminate_children(id);
    messaging::unbind(g, &inside);
    inside.close();
    drop(scope);
    scope::leave();
    crate::web::set_thread_pump_budget_us(None);
    if crate::agent::destroy(g, Some(&handle)).is_err() {
        eprintln!("[redjs] worker {url}: its context could not be destroyed");
    }
}

/// Evaluates the script, or starts the image's entry module. What either throws is reported.
unsafe fn start_script(context: &crate::api::Context, bytes: &[u8], url: &str, entry: Option<u32>) {
    let g = context.raw();
    #[cfg(feature = "native-aot")]
    if let Some(entry) = entry {
        let _ = context.global_set("__SK_AOT_HOST__", context.global());
        if let Err(crate::api::Error::Exception(exc)) = context.run_aot_module(entry) {
            crate::errors::report(g, exc.0, crate::errors::ErrKind::PumpCallback);
        }
        return;
    }
    #[cfg(not(feature = "native-aot"))]
    let _ = entry;
    if let Err(exc) = scope::evaluate(g, bytes, url) {
        crate::errors::report(g, exc, crate::errors::ErrKind::PumpCallback);
    }
}

unsafe fn event_loop(g: *mut c_void, shared: &Shared, waker: &crate::web::Waker) {
    let done = || shared.stopped() || crate::agent::terminating(g) || scope::closing(g);
    let flags = crate::web::PUMP_TIMERS
        | crate::web::PUMP_MICROTASKS
        | crate::web::PUMP_CHECKPOINT_PER_TASK;
    while !done() {
        glue::rjs_lock(g);
        crate::web::pump(g, flags, core::ptr::null_mut());
        glue::rjs_unlock(g);
        if done() || messaging::has_tasks(g) {
            continue;
        }
        let wait = match crate::web::next_work_ms(g) {
            Some(at) => (at - crate::web::now_ms()).clamp(0.0, MAX_WAIT_MS),
            None => MAX_WAIT_MS,
        };
        if wait > 0.0 {
            waker.wait(Duration::from_secs_f64(wait / 1000.0));
        }
    }
}
