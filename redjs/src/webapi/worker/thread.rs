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
use crate::context::ContextId;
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

/// However the thread ends, a panic included, the worker lets go of its thread slot, its entry in
/// the list and its `Worker` object.
struct Exit {
    shared: Arc<Shared>,
    inside: Arc<PortCore>,
    context: Cell<Option<ContextId>>,
}

impl Drop for Exit {
    fn drop(&mut self) {
        if std::thread::panicking() {
            super::load_failed(&self.shared);
            if let Some(id) = self.context.get() {
                super::terminate_children(id);
            }
        }
        self.inside.close();
        super::ended(&self.shared);
        super::exited(self.shared.info.id);
    }
}

fn run(start: Start) {
    let exit = Exit {
        shared: Arc::clone(&start.shared),
        inside: Arc::clone(&start.inside),
        context: Cell::new(None),
    };
    if !exit.shared.stopped() {
        // SAFETY: this thread owns the context it makes and nothing else.
        unsafe { run_worker(start, &exit.context) };
    }
}

unsafe fn run_worker(start: Start, context_id: &Cell<Option<ContextId>>) {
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
    context_id.set(Some(id));
    let handle = crate::agent::prepare(g);
    shared.publish(id, handle.clone());
    #[cfg(test)]
    super::tests::after_publish(&shared);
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
    let installed = !shared.stopped()
        && crate::ffi::redjs_web_install(g) == 0
        && super::super::install_worker(g) == 0;
    if installed {
        fsutil::set_source(g, &source);
        fsutil::set_base(g, scope::origin_url(&url));
        #[cfg(feature = "indexeddb")]
        if scope::origin_of(&url) == "null" {
            super::super::indexeddb::set_opaque_origin(g, true);
        }
        messaging::bind(g, glue::rjs_global(g), &inside);
        super::run_init_hook(&shared.info, g);
        glue::rjs_lock(g);
        let started = start_script(&context, &bytes, &url, module, entry);
        crate::web::checkpoint(g);
        glue::rjs_unlock(g);
        if started {
            messaging::enable(&inside);
            event_loop(g, &shared, &waker);
        } else {
            super::load_failed(&shared);
        }
    } else if !shared.stopped() && !crate::agent::terminating(g) {
        eprintln!("[redjs] worker {url}: its global could not be installed");
        #[cfg(test)]
        super::tests::install_failed(shared.info.parent);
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

/// Evaluates the script, or starts the image's entry module. What either throws is reported. False
/// when the script cannot run at all, which is the worker's load failure.
unsafe fn start_script(
    context: &crate::api::Context,
    bytes: &[u8],
    url: &::url::Url,
    module: bool,
    entry: Option<u32>,
) -> bool {
    let g = context.raw();
    #[cfg(feature = "native-aot")]
    if let Some(entry) = entry {
        let _ = context.global_set("__SK_AOT_HOST__", context.global());
        if let Err(crate::api::Error::Exception(exc)) = context.run_aot_module(entry) {
            crate::errors::report(g, exc.0, crate::errors::ErrKind::PumpCallback);
        }
        return true;
    }
    #[cfg(not(feature = "native-aot"))]
    let _ = entry;
    match scope::evaluate(g, bytes, url.as_str()) {
        Ok(()) => true,
        Err(exc)
            if module
                && matches!(url.scheme(), "blob" | "data")
                && scope::failed_as_module_text(g, exc, bytes) =>
        {
            eprintln!(
                "[redjs] worker {}: a module worker from a {} URL must not contain import or export \
                 statements, because it is not bundled",
                url_for_message(url),
                url.scheme()
            );
            false
        }
        Err(exc) => {
            crate::errors::report(g, exc, crate::errors::ErrKind::PumpCallback);
            true
        }
    }
}

/// A `data:` URL is the whole script: only its start is worth printing.
fn url_for_message(url: &::url::Url) -> String {
    const MAX: usize = 64;
    let s = url.as_str();
    if s.len() <= MAX {
        return s.to_string();
    }
    let mut end = MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

unsafe fn event_loop(g: *mut c_void, shared: &Shared, waker: &crate::web::Waker) {
    let done = || shared.stopped() || crate::agent::terminating(g) || scope::closing(g);
    #[cfg(test)]
    let max_wait = super::tests::max_wait_ms(shared.info.parent).unwrap_or(MAX_WAIT_MS);
    #[cfg(not(test))]
    let max_wait = MAX_WAIT_MS;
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
            Some(at) => (at - crate::web::now_ms()).clamp(0.0, max_wait),
            None => max_wait,
        };
        if wait > 0.0 {
            waker.wait(Duration::from_secs_f64(wait / 1000.0));
        }
    }
}
