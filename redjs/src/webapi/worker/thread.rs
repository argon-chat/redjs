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
    pub origin: super::super::origin::Origin,
}

/// Starts the worker's thread. False when the system would not make one.
pub(super) fn spawn(start: Start) -> bool {
    #[cfg(test)]
    if super::tests::spawn_fails(start.shared.info.parent) {
        return false;
    }
    // A thread's name cannot hold a NUL; a worker's can.
    let name = format!("redjs-worker:{}", start.shared.label().replace('\0', ""));
    std::thread::Builder::new()
        .name(name)
        .stack_size(STACK)
        .spawn(move || run(start))
        .is_ok()
}

/// However the thread ends, a panic included, the worker lets go of its thread slot, its entry in
/// the list and its `Worker` object.
struct Exit {
    shared: Arc<Shared>,
    inside: Arc<PortCore>,
}

impl Drop for Exit {
    fn drop(&mut self) {
        if std::thread::panicking() {
            super::load_failed(&self.shared);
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
    };
    if !exit.shared.stopped() {
        // SAFETY: this thread owns the context it makes and nothing else.
        unsafe { run_worker(start) };
    }
}

/// However the thread leaves its context, a panic included, the context and its VM are destroyed.
struct Teardown<'a> {
    g: *mut c_void,
    id: ContextId,
    handle: crate::agent::TerminationHandle,
    inside: &'a Arc<PortCore>,
    url: &'a ::url::Url,
    info: &'a super::WorkerInfo,
}

impl Drop for Teardown<'_> {
    fn drop(&mut self) {
        super::terminate_children(self.id);
        // SAFETY: on the thread that made the context, with no script of it on the stack.
        unsafe {
            messaging::unbind(self.g, self.inside);
            scope::leave();
            crate::web::set_thread_pump_budget_us(None);
            let (info, id) = (self.info, self.id);
            if std::panic::catch_unwind(|| super::run_exit_hook(info, id)).is_err() {
                eprintln!("[redjs] worker {}: the exit hook panicked", self.url);
            }
            if crate::agent::destroy(self.g, Some(&self.handle)).is_err() {
                eprintln!(
                    "[redjs] worker {}: its context could not be destroyed",
                    self.url
                );
            }
        }
    }
}

/// The VM's lock, let go however the scope ends, a panic included.
struct Locked(*mut c_void);

impl Locked {
    unsafe fn take(g: *mut c_void) -> Locked {
        glue::rjs_lock(g);
        Locked(g)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: taken by `take` on this thread, on a context that outlives the guard.
        unsafe { glue::rjs_unlock(self.0) };
    }
}

unsafe fn run_worker(start: Start) {
    let Start {
        shared,
        url,
        module,
        inside,
        source,
        blob,
        origin,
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
    super::super::origin::set(g, origin);
    let handle = crate::agent::prepare(g);
    let _teardown = Teardown {
        g,
        id,
        handle: handle.clone(),
        inside: &inside,
        url: &url,
        info: &shared.info,
    };
    shared.publish(id, handle);
    #[cfg(test)]
    super::tests::after_publish(&shared);
    let waker = crate::web::set_own_loop(id);
    crate::web::set_thread_pump_budget_us(Some(0));

    scope::enter(Scope {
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
        // The embedder's install runs script, so it gets the lock the script does.
        let locked = Locked::take(g);
        super::run_init_hook(&shared.info, g);
        let started = start_script(&context, &bytes, &url, entry);
        crate::web::checkpoint(g);
        drop(locked);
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
}

/// Evaluates the script, or starts the image's entry module. What either throws is reported. False
/// when the script cannot run at all, which is the worker's load failure.
unsafe fn start_script(
    context: &crate::api::Context,
    bytes: &[u8],
    url: &::url::Url,
    entry: Option<u32>,
) -> bool {
    let g = context.raw();
    #[cfg(feature = "native-aot")]
    if let Some(entry) = entry {
        let _ = context.global_set("__SK_AOT_HOST__", context.global());
        return match context.run_aot_module(entry) {
            Ok(_) => true,
            Err(crate::api::Error::Exception(exc)) => {
                crate::errors::report(g, exc.0, crate::errors::ErrKind::PumpCallback);
                true
            }
            Err(_) => false,
        };
    }
    #[cfg(not(feature = "native-aot"))]
    let _ = entry;
    let as_written = scope::current(g).is_some_and(|s| s.runs_as_written());
    let evaluated = if as_written {
        scope::evaluate_module_text(g, bytes, url.as_str())
    } else {
        scope::evaluate(g, bytes, url.as_str())
    };
    match evaluated {
        Ok(()) => true,
        Err(exc) if as_written && scope::failed_as_module_text(g, exc, bytes) => {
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
