//! Dedicated workers. `new Worker(url)` runs one classic script on an OS thread with a VM of its
//! own; the `Worker` object and the worker's global are the two ends of a message channel.
//!
//! The creator's side lives here: the `Worker` class, the process-wide list of workers (at most
//! [`MAX_THREADS`] run at once, the rest wait for one to exit) and the embedder's hooks. The
//! worker's side is in `scope` (its global) and `thread` (its loop).

mod scope;
#[cfg(test)]
mod tests;
mod thread;

use core::ffi::c_void;
#[cfg(not(feature = "no-jsc"))]
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::messaging::{self, PortCore};
use super::origin::Origin;
use super::util::*;
use crate::agent::TerminationHandle;
use crate::context::ContextId;

pub(crate) use scope::{column_as_written, console_to_parent, install_scope, label, to_parent};

/// What a script image is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptKind {
    Worker,
    Worklet,
}

/// A script about to start in a context of its own.
#[derive(Debug)]
pub struct ScriptRequest<'a> {
    pub kind: ScriptKind,
    /// A worker's absolute URL; a worklet module's URL as `addModule` got it.
    pub url: &'a str,
    /// The app file the URL names, without a leading `/` (`_vn/fs/1a2b3c4d/worker.js`).
    pub path: &'a str,
    /// The fallback source. Empty for an image-only runtime.
    pub source: &'a [u8],
}

/// A native image that runs a script in place of its source.
#[derive(Clone, Copy, Debug)]
pub struct ScriptImage {
    /// Mapped for the process lifetime, admitted beforehand when using JavaScriptCore.
    pub bytes: &'static [u8],
    pub identity: [u8; 16],
    /// The one-based entry module.
    pub entry: u32,
}

type ImageProvider = dyn Fn(&ScriptRequest<'_>) -> Option<ScriptImage> + Send + Sync;

static IMAGES: OnceLock<Box<ImageProvider>> = OnceLock::new();

/// Sets, once per process, where worker and worklet scripts find native images. Called on the
/// script's own thread before its context exists. Without an image, only JSC may run source.
pub fn set_script_images(
    provider: impl Fn(&ScriptRequest<'_>) -> Option<ScriptImage> + Send + Sync + 'static,
) -> bool {
    IMAGES.set(Box::new(provider)).is_ok()
}

pub(crate) fn script_image(request: &ScriptRequest<'_>) -> Option<ScriptImage> {
    #[cfg(test)]
    if let Some(provider) = tests::image_provider_for(request.url) {
        return provider(request);
    }
    IMAGES.get().and_then(|provider| provider(request))
}

#[cfg(feature = "no-jsc")]
pub use crate::agent::ScriptRuntime;

#[cfg(feature = "no-jsc")]
type Factory = fn(ScriptKind, ScriptImage) -> Result<Box<dyn ScriptRuntime>, String>;

#[cfg(feature = "no-jsc")]
static FACTORY: OnceLock<Factory> = OnceLock::new();

/// Supplies an isolated VM on the script's own thread. The embedder validates every image first.
#[cfg(feature = "no-jsc")]
pub fn set_script_runtime(factory: Factory) -> bool {
    FACTORY.set(factory).is_ok()
}

#[cfg(all(feature = "no-jsc", feature = "audio"))]
pub(crate) unsafe fn script_url(g: *mut c_void, spec: &str) -> Option<String> {
    // SAFETY: the worklet asks on the calling context's thread.
    let url = unsafe { scope::base_url(g) }.join(spec).ok()?;
    (!matches!(url.scheme(), "blob" | "data") && super::origin::of(g).has(&url))
        .then(|| url.to_string())
}

#[cfg(feature = "no-jsc")]
pub(crate) fn create_runtime(
    kind: ScriptKind,
    image: Option<ScriptImage>,
) -> Result<Box<dyn ScriptRuntime>, String> {
    let image = image.ok_or("Package this script with its own native image.")?;
    FACTORY
        .get()
        .ok_or("No native script runtime is installed.")?(kind, image)
}

#[cfg(not(feature = "no-jsc"))]
/// Makes this thread's next context run `image`; its entry, or `None` to run the source.
pub(crate) fn select_image(image: Option<ScriptImage>, url: &str) -> Option<u32> {
    #[cfg(feature = "native-aot")]
    {
        if let Some(image) = image {
            // SAFETY: the provider hands out images that are mapped for good and admitted.
            match unsafe { crate::aot::load_further_image_on_thread(image.bytes, image.identity) } {
                Ok(()) => return Some(image.entry),
                Err(e) => report_image_failure(image.identity, url, &e),
            }
        }
        crate::aot::use_no_image_on_thread();
        None
    }
    #[cfg(not(feature = "native-aot"))]
    {
        if let Some(image) = image {
            report_image_failure(image.identity, url, "this build has no native-aot feature");
        }
        None
    }
}

#[cfg(not(feature = "no-jsc"))]
fn report_image_failure(identity: [u8; 16], url: &str, why: &str) {
    static REPORTED: OnceLock<Mutex<HashSet<[u8; 16]>>> = OnceLock::new();
    if REPORTED
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(identity)
    {
        eprintln!(
            "[redjs] the native image for {url} could not be loaded ({why}); running its source"
        );
    }
}

/// A worker as the embedder sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerInfo {
    pub id: u64,
    pub name: String,
    pub url: String,
    /// The creating context's id (`redjs_context_id`).
    pub parent: u64,
}

type InitHook = dyn Fn(&WorkerInfo, *mut c_void) + Send + Sync;

static INIT: OnceLock<Box<InitHook>> = OnceLock::new();

/// Sets, once per process, a hook called on each worker's thread with its context, after its
/// global is installed and before its script runs. False if already set.
pub fn set_worker_init(hook: impl Fn(&WorkerInfo, *mut c_void) + Send + Sync + 'static) -> bool {
    INIT.set(Box::new(hook)).is_ok()
}

fn run_init_hook(info: &WorkerInfo, g: *mut c_void) {
    #[cfg(test)]
    if let Some(hook) = tests::init_hook_for(info.parent) {
        return hook(info, g);
    }
    if let Some(hook) = INIT.get() {
        hook(info, g);
    }
}

type ExitHook = dyn Fn(&WorkerInfo, ContextId) + Send + Sync;

static EXIT: OnceLock<Box<ExitHook>> = OnceLock::new();

/// Sets, once per process, a hook called on each worker's thread with its context's id just before
/// the context is destroyed. It runs whether or not the init hook ran, and must not run script.
/// False if already set.
pub fn set_worker_exit(hook: impl Fn(&WorkerInfo, ContextId) + Send + Sync + 'static) -> bool {
    EXIT.set(Box::new(hook)).is_ok()
}

fn run_exit_hook(info: &WorkerInfo, id: ContextId) {
    #[cfg(test)]
    if let Some(hook) = tests::exit_hook_for(&info.name) {
        return hook(info, id);
    }
    if let Some(hook) = EXIT.get() {
        hook(info, id);
    }
}

/// The workers whose thread has not ended, those waiting for one included. Any thread.
pub fn live_workers() -> Vec<WorkerInfo> {
    let mut list: Vec<WorkerInfo> = registry()
        .lock()
        .unwrap()
        .live
        .values()
        .map(|w| w.info.clone())
        .collect();
    list.sort_by_key(|w| w.id);
    list
}

/// Terminates every worker `context` created; theirs end with them. Any thread.
pub fn terminate_all(context: *mut c_void) {
    if let Some(id) = crate::context::id_of(context) {
        terminate_children(id);
    }
}

/// Terminates the workers `parent` created, those whose thread has ended but whose messages are
/// still on their way included.
pub(crate) fn terminate_children(parent: ContextId) {
    let children: Vec<Arc<Shared>> = registry()
        .lock()
        .unwrap()
        .open
        .values()
        .filter(|w| w.parent() == parent)
        .cloned()
        .collect();
    for w in children {
        w.terminate();
    }
}

/// The context is gone: so are the workers it created.
pub(crate) fn forget(gone: crate::context::Gone) {
    registry().lock().unwrap().classes.remove(&gone.key);
    terminate_children(gone.id);
    registry()
        .lock()
        .unwrap()
        .open
        .retain(|_, w| w.parent() != gone.id);
}

// ---------------------------------------------------------------------------
// The process-wide list
// ---------------------------------------------------------------------------

/// At most this many worker threads run at once; more wait for one to exit.
const MAX_THREADS: usize = 32;

pub(crate) struct Shared {
    info: WorkerInfo,
    /// The creator's end of the implicit channel.
    outside: Arc<PortCore>,
    running: Mutex<Option<(ContextId, TerminationHandle)>>,
    stop: Arc<AtomicBool>,
}

/// Set as soon as the creator requests termination, including during native work.
pub fn terminating(id: ContextId) -> Option<Arc<AtomicBool>> {
    registry().lock().unwrap().live.values().find_map(|worker| {
        let running = worker.running.lock().unwrap();
        running
            .as_ref()
            .filter(|(context, _)| *context == id)
            .map(|_| worker.stop.clone())
    })
}

impl Shared {
    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn parent(&self) -> ContextId {
        ContextId(self.info.parent)
    }

    /// Stops the worker and, at once, everything it sent that has not been delivered yet.
    fn terminate(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.outside.close();
        let running = self.running.lock().unwrap().clone();
        if let Some((id, handle)) = running {
            handle.terminate();
            crate::web::wake(id);
        }
        let withdrawn = {
            let mut r = registry().lock().unwrap();
            let at = r
                .waiting
                .iter()
                .position(|s| s.shared.info.id == self.info.id);
            let start = at.and_then(|at| r.waiting.remove(at));
            if start.is_some() {
                r.live.remove(&self.info.id);
            }
            start
        };
        if let Some(start) = withdrawn {
            ended(&start.shared);
        }
    }

    /// The worker's context runs; a termination asked for before now takes effect.
    fn publish(&self, id: ContextId, handle: TerminationHandle) {
        *self.running.lock().unwrap() = Some((id, handle.clone()));
        if self.stopped() {
            handle.terminate();
        }
    }

    fn label(&self) -> String {
        if self.info.name.is_empty() {
            self.info.id.to_string()
        } else {
            self.info.name.clone()
        }
    }
}

struct Classes {
    class: crate::capi::JSClassRef,
    proto: u64,
}

#[derive(Default)]
struct Registry {
    live: HashMap<u64, Arc<Shared>>,
    /// From `new Worker` until its creator has seen it end.
    open: HashMap<u64, Arc<Shared>>,
    threads: usize,
    waiting: VecDeque<thread::Start>,
    classes: HashMap<usize, Arc<Classes>>,
}

// SAFETY: `classes` holds JS values each read only on its own context's thread.
unsafe impl Send for Registry {}

fn registry() -> &'static Mutex<Registry> {
    static R: OnceLock<Mutex<Registry>> = OnceLock::new();
    R.get_or_init(Default::default)
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn launch(start: thread::Start) {
    let run = {
        let mut r = registry().lock().unwrap();
        r.live
            .insert(start.shared.info.id, Arc::clone(&start.shared));
        r.open
            .insert(start.shared.info.id, Arc::clone(&start.shared));
        if r.threads < MAX_THREADS {
            r.threads += 1;
            Some(start)
        } else {
            r.waiting.push_back(start);
            None
        }
    };
    if let Some(start) = run {
        run_on_slot(start);
    }
}

/// Starts `start` on a thread slot held for it. A worker whose thread cannot be made fails to load
/// and the next waiting one gets the slot.
fn run_on_slot(mut start: thread::Start) {
    loop {
        let shared = Arc::clone(&start.shared);
        // Kept until the failure is on its way: the worker's end going first would retire the
        // `Worker` before its `error` event.
        let inside = Arc::clone(&start.inside);
        if thread::spawn(start) {
            return;
        }
        load_failed(&shared);
        inside.close();
        ended(&shared);
        match next_waiting(shared.info.id) {
            Some(next) => start = next,
            None => return,
        }
    }
}

/// A worker thread is done: the next waiting worker takes its place.
fn exited(id: u64) {
    if let Some(start) = next_waiting(id) {
        run_on_slot(start);
    }
}

/// Worker `id` is done with its thread slot: the next waiting worker to run on it, or `None` with
/// the slot released.
fn next_waiting(id: u64) -> Option<thread::Start> {
    let (next, dropped) = {
        let mut r = registry().lock().unwrap();
        r.live.remove(&id);
        let mut dropped = Vec::new();
        let next = loop {
            match r.waiting.pop_front() {
                Some(s) if s.shared.stopped() => {
                    r.live.remove(&s.shared.info.id);
                    dropped.push(s);
                }
                Some(s) => break Some(s),
                None => {
                    r.threads -= 1;
                    break None;
                }
            }
        };
        (next, dropped)
    };
    for start in &dropped {
        ended(&start.shared);
    }
    next
}

// ---------------------------------------------------------------------------
// The creator's side, run on its thread
// ---------------------------------------------------------------------------

/// The `Worker` object of `shared` in `g`, while it still listens.
unsafe fn worker_object(g: *mut c_void, shared: &Shared) -> Option<u64> {
    if shared.stopped() {
        return None;
    }
    messaging::bound_target(g, shared.outside.id())
}

/// The worker could not start: a plain `error` event at its `Worker`, and nothing more from it.
fn load_failed(shared: &Arc<Shared>) {
    let w = Arc::clone(shared);
    messaging::run_on(shared.parent(), move |g| unsafe {
        if let Some(obj) = worker_object(g, &w) {
            super::events::dispatch(g, obj, super::events::new_trusted_event(g, "error"));
        }
    });
}

/// The worker's thread ended: once what it sent is delivered, its `Worker` no longer keeps itself
/// alive.
fn ended(shared: &Arc<Shared>) {
    let w = Arc::clone(shared);
    let queued = messaging::run_on(shared.parent(), move |g| unsafe {
        messaging::unbind(g, &w.outside);
        w.outside.close();
        registry().lock().unwrap().open.remove(&w.info.id);
    });
    if !queued {
        shared.outside.close();
        registry().lock().unwrap().open.remove(&shared.info.id);
    }
}

/// An exception the worker did not handle, as its `Worker` gets it.
struct Uncaught {
    message: String,
    filename: String,
    lineno: u32,
    colno: u32,
    name: String,
    text: String,
    stack: String,
}

/// HTML: an `error` ErrorEvent at the `Worker`; uncanceled, the exception is reported in the
/// creator's global as if it were its own.
fn relay_uncaught(shared: &Arc<Shared>, e: Uncaught) {
    let w = Arc::clone(shared);
    messaging::run_on(shared.parent(), move |g| unsafe {
        let Some(obj) = worker_object(g, &w) else {
            return;
        };
        let Some(event) =
            super::report_error::error_event(g, &e.message, &e.filename, e.lineno, e.colno, NULL)
        else {
            return;
        };
        if !super::events::dispatch(g, obj, event) || worker_object(g, &w).is_none() {
            return;
        }
        let name = if e.name.is_empty() { "Error" } else { &e.name };
        let error = super::fetch::make_error(g, super::fetch::ERR, name, &e.text);
        if is_cell(error) {
            define(g, error, "stack", js_string(g, &e.stack), 2);
            define(g, error, "sourceURL", js_string(g, &e.filename), 2);
            define(g, error, "line", enc_f64(e.lineno as f64), 2);
            define(g, error, "column", enc_f64(e.colno as f64), 2);
        }
        crate::errors::report(g, error, crate::errors::ErrKind::Worker);
    });
}

/// A promise rejection the worker did not handle, as the window's host handler gets it.
struct Rejection {
    label: String,
    name: String,
    text: String,
    stack: String,
}

/// Browsers fire nothing at the `Worker` for a rejection; it is only reported. The report goes up
/// to the window, whose host handler logs it as an unhandled rejection, its message marked with the
/// worker it came from.
fn relay_rejection(parent: ContextId, r: Rejection) {
    messaging::run_on(parent, move |g| unsafe {
        if let Some(s) = scope::current(g) {
            return relay_rejection(s.shared.parent(), r);
        }
        let error = super::fetch::make_error(
            g,
            super::fetch::ERR,
            "",
            &format!("[worker {}] {}", r.label, r.text),
        );
        if is_cell(error) {
            define(g, error, "name", js_string(g, &r.name), 2);
            define(g, error, "stack", js_string(g, &r.stack), 2);
        }
        crate::errors::funnel(g, error, crate::errors::ErrKind::UnhandledRejection);
    });
}

struct WorkerHandle {
    shared: Arc<Shared>,
}

fn classes(g: *mut c_void) -> Option<Arc<Classes>> {
    registry()
        .lock()
        .unwrap()
        .classes
        .get(&(g as usize))
        .cloned()
}

unsafe fn handle<'a>(g: *mut c_void, v: u64) -> Option<&'a mut WorkerHandle> {
    host_data::<WorkerHandle>(g, classes(g)?.class, v)
}

const CONSTRUCT: &str = "Failed to construct 'Worker'";

/// `{ type, name }`: `(module, name)`.
unsafe fn options(g: *mut c_void, v: u64) -> Result<(bool, String), ()> {
    if v == UNDEF || v == NULL {
        return Ok((false, String::new()));
    }
    if !is_cell(v) {
        throw_type_error(
            g,
            &format!("{CONSTRUCT}: The provided value is not of type 'WorkerOptions'."),
        );
        return Err(());
    }
    let ty = try_get(g, v, "type")?;
    let module = if ty == UNDEF {
        false
    } else {
        match read_string(g, to_js_string(g, ty)?).as_deref() {
            Some("classic") => false,
            Some("module") => true,
            Some(other) => {
                throw_type_error(
                    g,
                    &format!("{CONSTRUCT}: The provided value '{other}' is not a valid enum value of type WorkerType."),
                );
                return Err(());
            }
            None => false,
        }
    };
    let name = try_get(g, v, "name")?;
    let name = if name == UNDEF {
        String::new()
    } else {
        read_string(g, to_js_string(g, name)?).unwrap_or_default()
    };
    Ok((module, name))
}

#[crate::host_fn]
unsafe fn worker_construct(g: *mut c_void, cf: *mut c_void) -> u64 {
    if cf_argc(cf) < 1 {
        return throw_type_error(
            g,
            &format!("{CONSTRUCT}: 1 argument required, but only 0 present."),
        );
    }
    let (Some(c), Some(parent)) = (classes(g), crate::context::id_of(g)) else {
        return throw_type_error(g, "Worker is not installed in this context");
    };
    let Ok(spec) = to_js_string(g, cf_arg(cf, 0)) else {
        return UNDEF;
    };
    let spec = read_string(g, spec).unwrap_or_default();
    let base = scope::base_url(g);
    let Ok(url) = base.join(&spec) else {
        return super::domexception::throw(
            g,
            "SyntaxError",
            &format!("{CONSTRUCT}: The URL '{spec}' is invalid."),
        );
    };
    let Ok((module, name)) = options(g, cf_arg(cf, 1)) else {
        return UNDEF;
    };
    let creator = super::origin::of(g);
    if !matches!(url.scheme(), "blob" | "data") && !creator.has(&url) {
        return super::domexception::throw(
            g,
            "SecurityError",
            &format!(
                "{CONSTRUCT}: Script at '{url}' cannot be accessed from origin '{}'.",
                creator.serialized()
            ),
        );
    }
    // Held from here on, so revoking the URL after construction does not fail the load. A URL
    // another origin made resolves to nothing, which is the worker's load failure.
    let blob = (url.scheme() == "blob")
        .then(|| super::url::lookup(g, url.as_str()))
        .flatten();
    let origin = match url.scheme() {
        "data" => Origin::opaque(),
        _ => creator,
    };

    let (outside, inside) = PortCore::pair();
    let shared = Arc::new(Shared {
        info: WorkerInfo {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            name,
            url: url.to_string(),
            parent: parent.0,
        },
        outside: Arc::clone(&outside),
        running: Mutex::new(None),
        stop: Arc::new(AtomicBool::new(false)),
    });
    let proto = if is_cell(cf_new_target(cf)) {
        get(g, cf_new_target(cf), "prototype")
    } else {
        c.proto
    };
    let obj = host_create(
        g,
        c.class,
        if is_cell(proto) { proto } else { c.proto },
        WorkerHandle {
            shared: Arc::clone(&shared),
        },
    );
    messaging::bind(g, obj, &outside);
    messaging::enable(&outside);
    launch(thread::Start {
        registry: super::crypto::registry(g),
        shared,
        url,
        module,
        inside,
        source: super::fsutil::source_of(g),
        blob,
        origin,
    });
    obj
}

#[crate::host_fn]
unsafe fn worker_post_message(g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(h) = handle(g, cf_this(cf)) else {
        return throw_type_error(g, "Illegal invocation");
    };
    let shared = Arc::clone(&h.shared);
    messaging::post_message(
        g,
        Some(&shared.outside),
        UNDEF,
        cf,
        "Failed to execute 'postMessage' on 'Worker'",
    )
}

#[crate::host_fn]
unsafe fn worker_terminate(g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(h) = handle(g, cf_this(cf)) else {
        return throw_type_error(g, "Illegal invocation");
    };
    let shared = Arc::clone(&h.shared);
    shared.terminate();
    messaging::unbind(g, &shared.outside);
    UNDEF
}

macro_rules! handler_attribute {
    ($get:ident, $set:ident, $name:literal) => {
        #[crate::host_fn]
        unsafe fn $get(g: *mut c_void, cf: *mut c_void) -> u64 {
            messaging::handler_get(g, cf_this(cf), $name)
        }

        #[crate::host_fn]
        unsafe fn $set(g: *mut c_void, cf: *mut c_void) -> u64 {
            if handle(g, cf_this(cf)).is_none() {
                return throw_type_error(g, "Illegal invocation");
            }
            messaging::handler_set(g, cf_this(cf), $name, cf_arg(cf, 0));
            UNDEF
        }
    };
}

handler_attribute!(get_onmessage, set_onmessage, "onmessage");
handler_attribute!(get_onmessageerror, set_onmessageerror, "onmessageerror");
handler_attribute!(get_onerror, set_onerror, "onerror");

/// `Worker`. After `messaging`.
pub unsafe fn install(g: *mut c_void, event_target_proto: u64) {
    let class = context_host_class::<WorkerHandle>(g, "Worker");
    let worker = define_class(
        g,
        &ClassSpec {
            name: "Worker",
            arity: 1,
            construct: Some(worker_construct),
            parent_proto: event_target_proto,
            methods: &[
                ("postMessage", 1, worker_post_message),
                ("terminate", 0, worker_terminate),
            ],
            getters: &[],
            accessors: &[
                ("onmessage", get_onmessage, set_onmessage),
                ("onmessageerror", get_onmessageerror, set_onmessageerror),
                ("onerror", get_onerror, set_onerror),
            ],
        },
    );
    let classes: Arc<Classes> = Arc::new(Classes {
        class,
        proto: worker.proto,
    });
    registry()
        .lock()
        .unwrap()
        .classes
        .insert(g as usize, classes);
}
