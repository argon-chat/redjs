//! Native web-scheduling core: `performance.now()`, requestAnimationFrame and
//! setTimeout/setInterval implemented INSIDE redjs, pumped by the host once
//! per frame with a single FFI call.
//!
//! Why native: these are the hottest engine globals (`performance.now()` is
//! called constantly by app/profiling code, rAF once per frame per system).
//! As `extern "sysv64"` Rust host functions they cost ~2 ns from JS — no
//! trampoline slot, no reverse-P/Invoke. And everything shares ONE monotonic
//! clock: rAF timestamps, timer deadlines, `performance.now()` and the value
//! the host reads via `redjs_now` are the same time base.
//!
//! Semantics mirror the browser where it matters:
//! - a pump snapshots due timers first; callbacks registered during the drain
//!   fire on the NEXT pump (no same-tick reschedule loops);
//! - intervals reschedule from `now + interval` (min 1 ms), one-shots die;
//! - a timer cleared mid-drain by an earlier callback does not fire;
//! - rAF callbacks are moved out before invoking; re-registration lands in
//!   the next frame's batch; each gets the pump's `now` as DOMHighResTimeStamp;
//! - callback exceptions go to the error funnel (`errors::report`, kind
//!   `PumpCallback`) and never abort the pump.
//!
//! Threading: schedule/cancel host fns run on the JS thread (inside the VM);
//! `redjs_pump` must be called from that same thread. The registry mutex is
//! never held across a JS callback.

use core::ffi::c_void;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::Instant;

use crate::capi;
use crate::glue;
#[cfg(feature = "audio")]
use crate::trim;

// ---------------------------------------------------------------------------
// Clock
// ---------------------------------------------------------------------------

struct Clock {
    origin: Instant,
    /// Unix epoch ms at origin (performance.timeOrigin).
    epoch_origin_ms: f64,
}

fn clock() -> &'static Clock {
    static CLOCK: OnceLock<Clock> = OnceLock::new();
    CLOCK.get_or_init(|| Clock {
        origin: Instant::now(),
        epoch_origin_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0),
    })
}

#[cfg(feature = "no-jsc")]
thread_local! {
    static TEST_CLOCK: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
    static TASK_ENTRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(feature = "no-jsc")]
/// Whether the callback being entered starts a new task.
pub fn take_task_entry() -> bool {
    TASK_ENTRY.replace(false)
}

#[cfg(feature = "no-jsc")]
/// Set the current thread's test clock in milliseconds, or restore elapsed time.
pub fn test_time(ms: Option<f64>) {
    TEST_CLOCK.set(ms);
}

pub fn now_ms() -> f64 {
    #[cfg(feature = "no-jsc")]
    if let Some(ms) = TEST_CLOCK.get() {
        return ms;
    }
    clock().origin.elapsed().as_secs_f64() * 1000.0
}

/// Contexts whose time origin is not the clock's own (a worker's is when it was created): the
/// offset of their origin on [`now_ms`]'s scale.
fn origins() -> &'static Mutex<HashMap<usize, f64>> {
    static O: OnceLock<Mutex<HashMap<usize, f64>>> = OnceLock::new();
    O.get_or_init(|| Mutex::new(HashMap::new()))
}

static ANY_ORIGIN: AtomicBool = AtomicBool::new(false);
static ORIGIN_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

thread_local! {
    /// `(context, generation, offset)` of the last lookup: `performance.now()` stays a few ns.
    static ORIGIN_CACHE: core::cell::Cell<(usize, u64, f64)> = const { core::cell::Cell::new((0, 0, 0.0)) };
}

/// Starts `g`'s time origin now. Call before [`install`].
#[cfg(feature = "workers")]
pub(crate) fn start_time_origin(g: *mut c_void) {
    origins().lock().unwrap().insert(g as usize, now_ms());
    ANY_ORIGIN.store(true, Ordering::Release);
    ORIGIN_GENERATION.fetch_add(1, Ordering::AcqRel);
}

fn origin_offset_ms(g: *mut c_void) -> f64 {
    if !ANY_ORIGIN.load(Ordering::Acquire) {
        return 0.0;
    }
    let generation = ORIGIN_GENERATION.load(Ordering::Acquire);
    let (key, cached_generation, offset) = ORIGIN_CACHE.with(|c| c.get());
    if key == g as usize && cached_generation == generation {
        return offset;
    }
    let offset = origins()
        .lock()
        .unwrap()
        .get(&(g as usize))
        .copied()
        .unwrap_or(0.0);
    ORIGIN_CACHE.with(|c| c.set((g as usize, generation, offset)));
    offset
}

/// `performance.now()` of context `g`: milliseconds since its time origin.
pub fn context_now_ms(g: *mut c_void) -> f64 {
    now_ms() - origin_offset_ms(g)
}

// ---------------------------------------------------------------------------
// Per-context scheduler state
// ---------------------------------------------------------------------------

struct Timer {
    cb: u64,
    /// Extra `setTimeout(cb, ms, ...args)` arguments (each protected).
    args: Vec<u64>,
    next_fire: f64,
    interval: f64,
    repeating: bool,
}

type NativeTask = Box<dyn FnOnce(*mut c_void) + Send>;

#[derive(Default)]
struct Scheduler {
    raf: Vec<(u32, u64)>, // (id, protected callback) in registration order
    raf_next_id: u32,
    timers: HashMap<u32, Timer>,
    timer_next_id: u32,
    /// requestIdleCallback queue (fired after the rAF batch each pump).
    idle: Vec<(u32, u64)>,
    idle_next_id: u32,
    /// Native one-shot tasks (async semantics for native APIs: image loads…).
    native: Vec<(f64, NativeTask)>,
    /// Those of [`deliver`], in order.
    prompt: Vec<NativeTask>,
    /// A worker that called `close()`: no task of it starts any more.
    closed: bool,
}

/// Schedules a native task on this context's pump (spec-async operations of
/// the native web API: Image.src loading etc). Runs on the pump thread, and is called on it, during
/// a pump: the embedder is not woken, and learns of the task from [`next_work_ms`].
pub fn schedule_native(g: *mut c_void, delay_ms: f64, task: NativeTask) {
    let deadline = now_ms() + delay_ms.max(0.0);
    let mut reg = registry().lock().unwrap();
    reg.entry(g as usize)
        .or_default()
        .native
        .push((deadline, task));
}

/// Run a native task on the requesting context, discarding it if that context has gone.
pub fn schedule_for(
    g: *mut c_void,
    id: crate::context::ContextId,
    delay_ms: f64,
    task: NativeTask,
) {
    schedule_native_from(g, Some(id), delay_ms, task);
}

/// [`schedule_native`] from ANOTHER thread, for the context `id` that asked.
/// The task is dropped unrun when the context at `g` is no longer `id`: torn
/// down (its scheduler entry is gone and must not be re-created, or the task
/// and whatever it owns would be parked there for good) or replaced by a
/// newer one at the same address (whose heap the task's values are not in).
/// The check runs under the registry lock, so a teardown cannot slip between
/// it and the push. `id: None` (a context nobody registered) behaves like
/// [`schedule_native`].
pub(crate) fn schedule_native_from(
    g: *mut c_void,
    id: Option<crate::context::ContextId>,
    delay_ms: f64,
    task: NativeTask,
) {
    let deadline = now_ms() + delay_ms.max(0.0);
    let mut reg = registry().lock().unwrap();
    if id.is_some() && crate::context::id_of(g) != id {
        drop(reg);
        drop(task);
        return;
    }
    reg.entry(g as usize)
        .or_default()
        .native
        .push((deadline, task));
    drop(reg);
    match id {
        Some(id) => wake(id),
        None => notify_embedder(),
    }
}

/// [`schedule_native_from`] for a result script is waiting for, which a visible window should not
/// leave to its next frame: see [`set_prompt_hook`]. A checkpoint follows each.
pub(crate) fn deliver(g: *mut c_void, id: Option<crate::context::ContextId>, task: NativeTask) {
    let mut reg = registry().lock().unwrap();
    if id.is_some() && crate::context::id_of(g) != id {
        drop(reg);
        drop(task);
        return;
    }
    let s = reg.entry(g as usize).or_default();
    let first = s.prompt.is_empty();
    s.prompt.push(task);
    drop(reg);
    match id {
        Some(id) => {
            if wake_pump(id) && first {
                if let Some(hook) = PROMPT_HOOK.get() {
                    hook();
                }
            }
        }
        None => notify_embedder(),
    }
}

static PROMPT_HOOK: OnceLock<fn()> = OnceLock::new();

/// Called, from any thread and after the [wake hook](set_wake_hook), when a context the embedder
/// pumps got a result that should reach script before the next frame. Set once.
pub fn set_prompt_hook(hook: fn()) {
    let _ = PROMPT_HOOK.set(hook);
}

/// Whether a result that called the [prompt hook](set_prompt_hook) still waits for `g`'s pump.
pub fn is_prompted(g: *mut c_void) -> bool {
    let reg = registry().lock().unwrap();
    reg.get(&(g as usize)).is_some_and(|s| !s.prompt.is_empty())
}

/// The [`PumpSource`] of [`deliver`]. `inflight`: whether `g` expects another result right away.
pub(crate) fn register_delivery(inflight: unsafe fn(*mut c_void) -> bool) {
    unsafe fn ready(g: *mut c_void) -> bool {
        is_prompted(g)
    }
    unsafe fn drain(g: *mut c_void) -> usize {
        let tasks = match registry().lock().unwrap().get_mut(&(g as usize)) {
            Some(s) => core::mem::take(&mut s.prompt),
            None => return 0,
        };
        let mut ran = 0;
        for task in tasks {
            if closed(g) {
                break;
            }
            {
                let _profile = crate::profiling::span("native", "Async native task");
                task(g);
            }
            checkpoint(g);
            ran += 1;
        }
        ran
    }
    register_pump_source(PumpSource {
        inflight,
        ready,
        drain,
    });
}

static WAKE_HOOK: OnceLock<fn()> = OnceLock::new();

/// Called, from any thread, whenever work for a context is queued from outside its pump, so an
/// embedder that stops pumping while idle knows to pump again. Set once.
pub fn set_wake_hook(hook: fn()) {
    let _ = WAKE_HOOK.set(hook);
}

pub(crate) fn notify_embedder() {
    if let Some(hook) = WAKE_HOOK.get() {
        hook();
    }
}

/// When context `g` next has work for its pump, in [`now_ms`] time: its earliest timer or native
/// task, now for a pending idle callback, JSC's GC and sweeper timers, or what a polling module
/// needs. `None` when nothing is scheduled: work arriving from other threads then calls the
/// [wake hook](set_wake_hook).
pub fn next_work_ms(g: *mut c_void) -> Option<f64> {
    let gc = unsafe { glue::rjs_gc_timers_due_s(g) };
    let gc = (gc >= 0.0).then(|| now_ms() + gc * 1000.0);
    #[cfg(feature = "audio")]
    let polled = trim::with::<{ trim::WEB_AUDIO.id }, _>(
        || crate::webapi::mediadevices::next_poll_ms(g),
        || None,
    );
    #[cfg(not(feature = "audio"))]
    let polled = None;
    let due = next_scheduled_ms(g).into_iter().chain(gc).chain(polled);
    #[cfg(not(feature = "no-jsc"))]
    let due = due.chain(crate::realm::next_work_ms(g));
    due.reduce(f64::min)
}

/// When realm `g` next has work: its own timers and tasks, or now for a delivery that is ready.
#[cfg(not(feature = "no-jsc"))]
pub(crate) unsafe fn realm_next_ms(g: *mut c_void) -> Option<f64> {
    let ready = sources_ready(g).then(now_ms);
    next_scheduled_ms(g)
        .into_iter()
        .chain(ready)
        .reduce(f64::min)
}

/// Realm `g` has a task due at `now` or a delivery ready.
#[cfg(not(feature = "no-jsc"))]
pub(crate) unsafe fn has_work(g: *mut c_void, now: f64) -> bool {
    next_scheduled_ms(g).is_some_and(|at| at <= now) || sources_ready(g)
}

unsafe fn sources_ready(g: *mut c_void) -> bool {
    (ANY_SOURCE.load(Ordering::Acquire) && sources().read().unwrap().iter().any(|s| (s.ready)(g)))
        || crate::webapi::websocket::has_events(g)
}

fn next_scheduled_ms(g: *mut c_void) -> Option<f64> {
    let reg = registry().lock().unwrap();
    let s = reg.get(&(g as usize))?;
    let timers = s.timers.values().map(|t| t.next_fire);
    let native = s.native.iter().map(|(at, _)| *at);
    let now = (!s.idle.is_empty() || !s.prompt.is_empty()).then(now_ms);
    timers.chain(native).chain(now).reduce(f64::min)
}

fn registry() -> &'static Mutex<HashMap<usize, Scheduler>> {
    static REG: OnceLock<Mutex<HashMap<usize, Scheduler>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `crate::context` fan-out. The timers, rAF/idle callbacks and native tasks
/// of a context that is gone are DROPPED, never run: their callbacks are
/// protected values in a heap that no longer exists.
pub(crate) fn forget(gone: crate::context::Gone) {
    let dropped = registry().lock().unwrap().remove(&gone.key);
    drop(dropped); // outside the lock: native tasks may own Arcs with Drop impls
                   // Wakers are keyed by id, so a late `wake` for this id finds nothing.
    let w = wakers().lock().unwrap().remove(&gone.id.0);
    drop(w);
    // A generation change invalidates lookups, but a stale address in TLS can still root a realm.
    if ORIGIN_CACHE.get().0 == gone.key {
        ORIGIN_CACHE.set((0, 0, 0.0));
    }
    if origins().lock().unwrap().remove(&gone.key).is_some() {
        ORIGIN_GENERATION.fetch_add(1, Ordering::AcqRel);
    }
}

/// `g` was closed to tasks by [`cancel_scheduled`].
pub(crate) fn closed(g: *mut c_void) -> bool {
    registry()
        .lock()
        .unwrap()
        .get(&(g as usize))
        .is_some_and(|s| s.closed)
}

pub(crate) fn has_scheduler(g: *mut c_void) -> bool {
    registry().lock().unwrap().contains_key(&(g as usize))
}

/// Closes `g` to tasks: its timers, animation frame and idle callbacks and its native tasks are
/// dropped unrun, those a pump has already taken out included.
#[cfg(feature = "workers")]
pub(crate) unsafe fn cancel_scheduled(g: *mut c_void) {
    let taken = {
        let mut reg = registry().lock().unwrap();
        let s = reg.entry(g as usize).or_default();
        s.closed = true;
        (
            core::mem::take(&mut s.timers),
            core::mem::take(&mut s.raf),
            core::mem::take(&mut s.idle),
            (
                core::mem::take(&mut s.native),
                core::mem::take(&mut s.prompt),
            ),
        )
    };
    let (timers, raf, idle, native) = taken;
    drop(native);
    for t in timers.values() {
        unprotect_timer(g, t);
    }
    for (_, cb) in raf.into_iter().chain(idle) {
        capi::JSValueUnprotect(g, cb as usize as capi::JSValueRef);
    }
}

// ---------------------------------------------------------------------------
// Host functions (SysV — direct JSC host calling convention)
// ---------------------------------------------------------------------------

#[inline]
unsafe fn cf_argc(cf: *mut c_void) -> u32 {
    (*((cf as usize + 32) as *const u32)).saturating_sub(1)
}

#[inline]
unsafe fn cf_arg(cf: *mut c_void, i: u32) -> u64 {
    if i < cf_argc(cf) {
        *((cf as usize + 48 + (i as usize) * 8) as *const u64)
    } else {
        ENC_UNDEFINED
    }
}

const ENC_UNDEFINED: u64 = 0xa;
const TAG_NUMBER: u64 = 0xfffe_0000_0000_0000;

#[inline]
fn enc_int32(i: i32) -> u64 {
    TAG_NUMBER | (i as u32 as u64)
}

#[inline]
fn enc_double(d: f64) -> u64 {
    let i = d as i32;
    if i as f64 == d && !(i == 0 && d.is_sign_negative()) {
        return enc_int32(i);
    }
    (d.to_bits() as i64).wrapping_add((1i64) << 49) as u64
}

#[inline]
fn dec_number(v: u64) -> Option<f64> {
    if (v & TAG_NUMBER) == TAG_NUMBER {
        return Some(v as u32 as i32 as f64);
    }
    if (v & TAG_NUMBER) != 0 {
        return Some(f64::from_bits((v as i64).wrapping_sub((1i64) << 49) as u64));
    }
    None
}

#[inline]
fn is_cell(v: u64) -> bool {
    v != 0 && (v & (TAG_NUMBER | 0x2)) == 0
}

#[crate::host_fn]
unsafe fn perf_now(g: *mut c_void, _cf: *mut c_void) -> u64 {
    enc_double(context_now_ms(g))
}

#[crate::host_fn]
unsafe fn raf_request(g: *mut c_void, cf: *mut c_void) -> u64 {
    let cb = cf_arg(cf, 0);
    if !is_cell(cb) {
        return enc_int32(0);
    }
    capi::JSValueProtect(g, cb as usize as capi::JSValueRef);
    let mut reg = registry().lock().unwrap();
    let s = reg.entry(g as usize).or_default();
    s.raf_next_id += 1;
    let id = s.raf_next_id;
    let first = s.raf.is_empty();
    s.raf.push((id, cb));
    drop(reg);
    if first {
        notify_embedder();
    }
    enc_int32(id as i32)
}

#[crate::host_fn]
unsafe fn raf_cancel(g: *mut c_void, cf: *mut c_void) -> u64 {
    if let Some(id) = dec_number(cf_arg(cf, 0)) {
        let removed = {
            let mut reg = registry().lock().unwrap();
            let s = reg.entry(g as usize).or_default();
            match s.raf.iter().position(|(i, _)| *i == id as u32) {
                Some(pos) => Some(s.raf.remove(pos).1),
                None => None,
            }
        };
        if let Some(cb) = removed {
            capi::JSValueUnprotect(g, cb as usize as capi::JSValueRef);
        }
    }
    ENC_UNDEFINED
}

unsafe fn timer_set(g: *mut c_void, cf: *mut c_void, repeating: bool) -> u64 {
    timer_set_inner(g, cf, repeating, None, 2)
}

/// `delay_override`: fixed delay ignoring arg 1 (setImmediate). `args_from`:
/// first callback-argument index (2 for setTimeout, 1 for setImmediate).
unsafe fn timer_set_inner(
    g: *mut c_void,
    cf: *mut c_void,
    repeating: bool,
    delay_override: Option<f64>,
    args_from: u32,
) -> u64 {
    let cb = cf_arg(cf, 0);
    if !is_cell(cb) {
        return enc_int32(0);
    }
    let delay = delay_override.unwrap_or_else(|| dec_number(cf_arg(cf, 1)).unwrap_or(0.0).max(0.0));
    let interval = if repeating { delay.max(1.0) } else { delay };
    // Spec: trailing arguments are passed to the callback on every fire.
    let args: Vec<u64> = (args_from..cf_argc(cf)).map(|i| cf_arg(cf, i)).collect();
    capi::JSValueProtect(g, cb as usize as capi::JSValueRef);
    for &a in &args {
        if is_cell(a) {
            capi::JSValueProtect(g, a as usize as capi::JSValueRef);
        }
    }
    let now = now_ms();
    let mut reg = registry().lock().unwrap();
    let s = reg.entry(g as usize).or_default();
    s.timer_next_id += 1;
    let id = s.timer_next_id;
    s.timers.insert(
        id,
        Timer {
            cb,
            args,
            next_fire: now + delay,
            interval,
            repeating,
        },
    );
    enc_int32(id as i32)
}

#[crate::host_fn]
unsafe fn timer_set_timeout(g: *mut c_void, cf: *mut c_void) -> u64 {
    timer_set(g, cf, false)
}

#[crate::host_fn]
unsafe fn timer_set_interval(g: *mut c_void, cf: *mut c_void) -> u64 {
    timer_set(g, cf, true)
}

/// `setImmediate(cb, ...args)` — a 0-delay macrotask (fires on the next pump,
/// before that pump's rAF batch). Shares the timer registry, so
/// `clearImmediate` is just `clearTimeout`.
#[crate::host_fn]
unsafe fn immediate_set(g: *mut c_void, cf: *mut c_void) -> u64 {
    timer_set_inner(g, cf, false, Some(0.0), 1)
}

/// `queueMicrotask(cb)` — the VM's real microtask queue.
#[crate::host_fn]
unsafe fn queue_microtask(g: *mut c_void, cf: *mut c_void) -> u64 {
    let cb = cf_arg(cf, 0);
    if glue::rjs_queue_microtask(g, cb) != 0 {
        let m: Vec<u16> = "queueMicrotask: argument must be callable"
            .encode_utf16()
            .collect();
        let mut err = ENC_UNDEFINED;
        glue::rjs_error_create(g, 1, m.as_ptr(), m.len(), &mut err);
        glue::rjs_throw(g, err);
    }
    ENC_UNDEFINED
}

#[crate::host_fn]
unsafe fn idle_request(g: *mut c_void, cf: *mut c_void) -> u64 {
    let cb = cf_arg(cf, 0);
    if !is_cell(cb) {
        return enc_int32(0);
    }
    capi::JSValueProtect(g, cb as usize as capi::JSValueRef);
    let mut reg = registry().lock().unwrap();
    let s = reg.entry(g as usize).or_default();
    s.idle_next_id += 1;
    let id = s.idle_next_id;
    s.idle.push((id, cb));
    enc_int32(id as i32)
}

#[crate::host_fn]
unsafe fn idle_cancel(g: *mut c_void, cf: *mut c_void) -> u64 {
    if let Some(id) = dec_number(cf_arg(cf, 0)) {
        let removed = {
            let mut reg = registry().lock().unwrap();
            let s = reg.entry(g as usize).or_default();
            match s.idle.iter().position(|(i, _)| *i == id as u32) {
                Some(pos) => Some(s.idle.remove(pos).1),
                None => None,
            }
        };
        if let Some(cb) = removed {
            capi::JSValueUnprotect(g, cb as usize as capi::JSValueRef);
        }
    }
    ENC_UNDEFINED
}

/// IdleDeadline.timeRemaining(): a real decreasing budget so hydrate-style
/// `while (deadline.timeRemaining() > 0)` loops make progress AND terminate.
#[crate::host_fn]
unsafe fn idle_time_remaining(g: *mut c_void, cf: *mut c_void) -> u64 {
    let this = *((cf as usize + 40) as *const u64);
    let a = glue::rjs_atom8(g, "__t0".as_ptr(), 4);
    let mut t0 = ENC_UNDEFINED;
    glue::rjs_get(g, this, a, &mut t0);
    glue::rjs_atom_free(g, a);
    let t0 = dec_number(t0).unwrap_or(0.0);
    enc_double((4.0 - (now_ms() - t0)).max(0.0))
}

#[crate::host_fn]
unsafe fn timer_clear(g: *mut c_void, cf: *mut c_void) -> u64 {
    if let Some(id) = dec_number(cf_arg(cf, 0)) {
        let removed = {
            let mut reg = registry().lock().unwrap();
            let s = reg.entry(g as usize).or_default();
            s.timers.remove(&(id as u32))
        };
        if let Some(t) = removed {
            unprotect_timer(g, &t);
        }
    }
    ENC_UNDEFINED
}

unsafe fn unprotect_timer(g: *mut c_void, t: &Timer) {
    capi::JSValueUnprotect(g, t.cb as usize as capi::JSValueRef);
    for &a in &t.args {
        if is_cell(a) {
            capi::JSValueUnprotect(g, a as usize as capi::JSValueRef);
        }
    }
}

// ---------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------

unsafe fn define_native(
    g: *mut c_void,
    target: u64,
    name: &str,
    arity: u32,
    f: *const c_void,
) -> i32 {
    let name16: Vec<u16> = name.encode_utf16().collect();
    let mut func = 0u64;
    let rc = glue::rjs_function_create(g, name16.as_ptr(), name16.len(), arity, f, &mut func);
    if rc != 0 {
        return rc;
    }
    let atom = glue::rjs_atom8(g, name.as_ptr(), name.len());
    let rc = glue::rjs_define(g, target, atom, func, 0);
    glue::rjs_atom_free(g, atom);
    rc
}

/// Installs `performance` (now/timeOrigin), requestAnimationFrame /
/// cancelAnimationFrame, setTimeout/clearTimeout/setInterval/clearInterval
/// as NATIVE globals sharing one clock. Idempotent per context.
pub unsafe fn install(g: *mut c_void) -> i32 {
    install_scheduler(g, false)
}

#[crate::host_fn]
unsafe fn isolate_now(g: *mut c_void, _cf: *mut c_void) -> u64 {
    enc_double(context_now_ms(g).floor())
}

pub(crate) unsafe fn install_scheduler(g: *mut c_void, isolate: bool) -> i32 {
    // First: if this address last belonged to another context, its timers are
    // purged here instead of being fired into this one (crate::context).
    crate::context::ensure(g);
    let _ = clock(); // pin the time origin before anything reads it
    registry().lock().unwrap().entry(g as usize).or_default();

    let global = glue::rjs_global(g);

    // performance = { now(), timeOrigin }
    let mut perf = 0u64;
    let rc = glue::rjs_object_create(g, ENC_UNDEFINED, &mut perf);
    if rc != 0 {
        return rc;
    }
    let now = if isolate {
        isolate_now as *const c_void
    } else {
        perf_now as *const c_void
    };
    let rc = define_native(g, perf, "now", 0, now);
    if rc != 0 {
        return rc;
    }
    if !isolate {
        let atom = glue::rjs_atom8(g, "timeOrigin".as_ptr(), "timeOrigin".len());
        glue::rjs_define(
            g,
            perf,
            atom,
            enc_double(clock().epoch_origin_ms + origin_offset_ms(g)),
            0,
        );
        glue::rjs_atom_free(g, atom);
    }
    let atom = glue::rjs_atom8(g, "performance".as_ptr(), "performance".len());
    let rc = glue::rjs_define(g, global, atom, perf, 0);
    glue::rjs_atom_free(g, atom);
    if rc != 0 {
        return rc;
    }

    let timers = [
        ("setTimeout", 2, timer_set_timeout as *const c_void),
        ("setInterval", 2, timer_set_interval as *const c_void),
        ("clearTimeout", 1, timer_clear as *const c_void),
        ("clearInterval", 1, timer_clear as *const c_void),
        ("queueMicrotask", 1, queue_microtask as *const c_void),
    ];
    let window = [
        ("requestAnimationFrame", 1, raf_request as *const c_void),
        ("cancelAnimationFrame", 1, raf_cancel as *const c_void),
        ("setImmediate", 1, immediate_set as *const c_void),
        ("clearImmediate", 1, timer_clear as *const c_void),
        ("requestIdleCallback", 1, idle_request as *const c_void),
        ("cancelIdleCallback", 1, idle_cancel as *const c_void),
    ];
    for (name, arity, f) in timers
        .into_iter()
        .chain(window.into_iter().filter(|_| !isolate))
    {
        let rc = define_native(g, global, name, arity, f);
        if rc != 0 {
            return rc;
        }
    }
    0
}

// ---------------------------------------------------------------------------
// Pump
// ---------------------------------------------------------------------------

pub const PUMP_TIMERS: u32 = 1;
pub const PUMP_RAF: u32 = 2;
pub const PUMP_MICROTASKS: u32 = 4;
/// A microtask checkpoint after EVERY task the pump runs (each timer, rAF and
/// idle callback, each native task, each module pump's delivery batch), the
/// way the HTML event loop does it — instead of one drain at the end of the
/// pump. OFF for skathi's window today: turning it on there changes Vue's
/// flush timing runtime-wide, which is its own decision (m25 indexeddb-design
/// §4.1 IDB-D1, workers-design §3.2). A worker agent's loop always sets it.
pub const PUMP_CHECKPOINT_PER_TASK: u32 = 8;
/// A realm's turn, inside its host's pump: the host does the VM-wide upkeep.
const PUMP_REALM: u32 = 1 << 31;

pub use crate::ffi::RjsPumpStats;

/// One turn's worth of realm `g`'s tasks, each followed by a checkpoint. Deliveries take what is
/// ready and never wait: the host's frame is paying.
#[cfg(not(feature = "no-jsc"))]
pub(crate) unsafe fn pump_realm(g: *mut c_void) {
    struct RestoreBudget(Option<u32>);
    impl Drop for RestoreBudget {
        fn drop(&mut self) {
            THREAD_BUDGET_US.set(self.0);
        }
    }
    let _budget = RestoreBudget(THREAD_BUDGET_US.replace(Some(0)));
    pump(
        g,
        PUMP_TIMERS | PUMP_RAF | PUMP_MICROTASKS | PUMP_CHECKPOINT_PER_TASK | PUMP_REALM,
        core::ptr::null_mut(),
    );
}

unsafe fn dispatch_stopped(g: *mut c_void, _flags: u32) -> bool {
    #[cfg(not(feature = "no-jsc"))]
    if _flags & PUMP_REALM != 0 {
        return closed(g) || !crate::realm::can_dispatch(g);
    }
    closed(g)
}

unsafe fn realm_stopped(g: *mut c_void, flags: u32) -> bool {
    flags & PUMP_REALM != 0 && dispatch_stopped(g, flags)
}

unsafe fn fire(g: *mut c_void, cb: u64, args: &[u64], flags: u32, label: &'static str) {
    let mut out = 0u64;
    let per_task = flags & PUMP_CHECKPOINT_PER_TASK != 0;
    // Without a checkpoint per task, this callback's microtasks — and the
    // "cleanup Indexed Database transactions" step — run at the end of the
    // pump, not at the end of this callback. Modules that care (IndexedDB's
    // IDB-D1 advisory) can ask.
    let prev = COALESCED_CALLBACK.with(|c| c.replace(!per_task));
    let rc = {
        let _profile = crate::profiling::js_span(g, cb, label);
        #[cfg(feature = "no-jsc")]
        TASK_ENTRY.set(true);
        glue::rjs_call(
            g,
            cb,
            ENC_UNDEFINED,
            args.as_ptr(),
            args.len() as u32,
            &mut out,
        )
    };
    COALESCED_CALLBACK.with(|c| c.set(prev));
    if rc == 1 {
        crate::errors::report(g, out, crate::errors::ErrKind::PumpCallback);
    }
    if per_task {
        #[cfg(feature = "no-jsc")]
        TASK_ENTRY.set(true);
        checkpoint(g);
        #[cfg(feature = "no-jsc")]
        TASK_ENTRY.set(false);
    }
}

thread_local! {
    /// Set while a timer / rAF / idle callback runs in a pump that checkpoints
    /// only once at its end (no `PUMP_CHECKPOINT_PER_TASK`).
    static COALESCED_CALLBACK: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Is a pumped timer, rAF or idle callback running right now whose microtask
/// checkpoint is coalesced into the end of the pump (the window's shape, see
/// [`PUMP_CHECKPOINT_PER_TASK`])? IndexedDB reads it to name its one timing
/// divergence (IDB-D1) when a transaction is created there.
pub fn in_coalesced_callback() -> bool {
    COALESCED_CALLBACK.with(|c| c.get())
}

// ---------------------------------------------------------------------------
// Waking a context, and the one bounded delivery wait per pump
// ---------------------------------------------------------------------------
//
// Work produced on other threads (the IndexedDB server's results today, a
// worker's messages next) lands in a per-context inbox and is delivered on the
// context's own thread by a PUMP SOURCE. Two things are shared by every source,
// on purpose (m25 workers-design §3.14.3):
//
// - ONE WAKER per context, keyed by `ContextId` (never by address): a producer
//   pushes, then calls [`wake`]. A worker loop blocked in its wait, or a window
//   pump inside its bounded wait, returns at once.
// - ONE BUDGET per pump: while any source still has work in flight, the pump
//   keeps delivering — and, when nothing is ready, waits on the waker — until
//   the budget is spent. A browser runs tasks continuously between frames; a
//   pump that only looked once per frame would cost an awaited IndexedDB
//   request a whole frame per hop (`for … await store.get()` over 1000 ids:
//   ~6 s at 165 Hz instead of ~0.1 s). The budget bounds what the frame pays.

/// A context's waker. Waiting is done only by the context's own thread.
pub struct Waker {
    sys: wake_sys::Event,
    /// The context runs its own loop (a worker): waking it is not the embedder's business.
    own_loop: AtomicBool,
}

impl Waker {
    fn new() -> Waker {
        Waker {
            sys: wake_sys::Event::new(),
            own_loop: AtomicBool::new(false),
        }
    }

    /// Wakes the waiter (or the next wait, if nobody is waiting yet).
    pub fn wake(&self) {
        self.sys.set();
    }

    /// Waits until woken or until `timeout` elapses; `true` = woken. The
    /// deadline is honoured to well under a millisecond on Windows (a
    /// high-resolution waitable timer, not a condvar's 15.6 ms tick).
    pub fn wait(&self, timeout: std::time::Duration) -> bool {
        self.sys.wait(timeout)
    }
}

fn wakers() -> &'static Mutex<HashMap<u64, std::sync::Arc<Waker>>> {
    static W: OnceLock<Mutex<HashMap<u64, std::sync::Arc<Waker>>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The waker of context `id`, created on first ask.
pub fn waker(id: crate::context::ContextId) -> std::sync::Arc<Waker> {
    wakers()
        .lock()
        .unwrap()
        .entry(id.0)
        .or_insert_with(|| std::sync::Arc::new(Waker::new()))
        .clone()
}

/// Wakes context `id` from any thread. A no-op for an id that never asked
/// for a waker (nobody can be waiting on it).
pub fn wake(id: crate::context::ContextId) {
    wake_pump(id);
}

/// [`wake`]. True when the embedder pumps the context.
fn wake_pump(id: crate::context::ContextId) -> bool {
    let w = wakers().lock().unwrap().get(&id.0).cloned();
    if let Some(w) = &w {
        w.wake();
    }
    let embedded = !w.is_some_and(|w| w.own_loop.load(Ordering::Relaxed));
    if embedded {
        notify_embedder();
    }
    embedded
}

/// Context `id` waits on its own waker, and nothing the embedder pumps needs waking for it.
#[cfg(feature = "workers")]
pub fn set_own_loop(id: crate::context::ContextId) -> std::sync::Arc<Waker> {
    let w = waker(id);
    w.own_loop.store(true, Ordering::Relaxed);
    w
}

/// A producer of results for a context, delivered inside the pump's budget.
#[derive(Clone, Copy)]
pub struct PumpSource {
    /// Can a result still arrive for `g` — is anything this source started
    /// still outstanding? `false` lets the pump skip the wait altogether.
    pub inflight: unsafe fn(*mut c_void) -> bool,
    /// Is something already queued for `g` (cheap; polled while spinning)?
    pub ready: unsafe fn(*mut c_void) -> bool,
    /// Deliver what is queued for `g`, each item one task (it checkpoints
    /// after each). Returns how many tasks ran.
    pub drain: unsafe fn(*mut c_void) -> usize,
}

static ANY_SOURCE: AtomicBool = AtomicBool::new(false);

fn sources() -> &'static RwLock<Vec<PumpSource>> {
    static S: OnceLock<RwLock<Vec<PumpSource>>> = OnceLock::new();
    S.get_or_init(|| RwLock::new(Vec::new()))
}

/// Registers a pump source, process-wide and for good (a module registers at
/// install; the same `drain` twice is a no-op).
pub fn register_pump_source(src: PumpSource) {
    let mut s = sources().write().unwrap();
    if !s.iter().any(|x| x.drain as usize == src.drain as usize) {
        s.push(src);
    }
    ANY_SOURCE.store(true, Ordering::Release);
}

/// Default per-pump delivery budget: 4 ms (m25 indexeddb-design §3.3).
///
/// What the budget buys, measured on both backends (m25 P2,
/// tests/idb_libs.rs with `REDJS_IDB_BUDGET_US`): for reads and relaxed
/// commits the time spent inside pumps is the same at any budget (~23-30 ms
/// per 1000 awaited gets) — the budget only decides how many frames that work
/// is spread over (6 at 4 ms, 12 at 2 ms, 24 at 1 ms, 1000 at 0). For strict
/// commits most of it is waiting on the fsync. An embedder that knows its
/// display rate should scale the budget with the frame (skathi: a quarter
/// of the refresh interval, capped here) — the wall-clock latency of a chain
/// then stays the same at 60 and 144 Hz, and so does the frame's share.
pub const DEFAULT_PUMP_BUDGET_US: u32 = 4000;
static PUMP_BUDGET_US: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(DEFAULT_PUMP_BUDGET_US);

/// Sets the per-pump delivery budget, process-wide. 0 = deliver what is
/// already queued and never wait (a worker loop's setting: its own wait on the
/// same waker covers latency).
pub fn set_pump_budget_us(us: u32) {
    PUMP_BUDGET_US.store(us, Ordering::Relaxed);
}

thread_local! {
    static THREAD_BUDGET_US: core::cell::Cell<Option<u32>> = const { core::cell::Cell::new(None) };
}

/// The budget of the pumps this thread runs, in place of the process-wide one. A worker's thread
/// sets 0: its own loop waits on the waker.
#[cfg(feature = "workers")]
pub fn set_thread_pump_budget_us(us: Option<u32>) {
    THREAD_BUDGET_US.with(|b| b.set(us));
}

pub fn pump_budget_us() -> u32 {
    THREAD_BUDGET_US
        .with(|b| b.get())
        .unwrap_or_else(|| PUMP_BUDGET_US.load(Ordering::Relaxed))
}

/// How long the pump spins on `ready` before blocking on the waker: a thread
/// hop through the OS costs ~10-50 µs, a result that is already on its way
/// usually lands sooner.
const SPIN: std::time::Duration = std::time::Duration::from_micros(20);

/// How much a small heap grows before the pump collects it fully.
#[cfg(not(feature = "no-jsc"))]
const GROWN: u64 = 8 << 20;

/// Every source, within one budget. Cheap when nothing is in flight: one
/// relaxed load per source.
unsafe fn drain_sources(g: *mut c_void, flags: u32) {
    if !ANY_SOURCE.load(Ordering::Acquire) {
        return;
    }
    let srcs: Vec<PumpSource> = sources().read().unwrap().clone();
    let busy = |srcs: &[PumpSource]| srcs.iter().any(|s| (s.inflight)(g) || (s.ready)(g));
    if !busy(&srcs) {
        return;
    }
    let start = Instant::now();
    let deadline = start + std::time::Duration::from_micros(pump_budget_us() as u64);
    let waker = crate::context::id_of(g).map(waker);
    loop {
        let mut ran = 0usize;
        for s in &srcs {
            if realm_stopped(g, flags) {
                return;
            }
            ran += (s.drain)(g);
        }
        let now = Instant::now();
        if now >= deadline || !srcs.iter().any(|s| (s.inflight)(g)) {
            break;
        }
        if ran > 0 || srcs.iter().any(|s| (s.ready)(g)) {
            continue;
        }
        // Nothing ready, something in flight: spin briefly, then sleep on the
        // waker until it fires or the budget is spent.
        let spin_until = (now + SPIN).min(deadline);
        let mut got = false;
        while Instant::now() < spin_until {
            if srcs.iter().any(|s| (s.ready)(g)) {
                got = true;
                break;
            }
            core::hint::spin_loop();
        }
        if got {
            continue;
        }
        let Some(w) = &waker else { break };
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        w.wait(deadline - now);
    }
}

#[cfg(windows)]
mod wake_sys {
    //! An auto-reset event plus a high-resolution waitable timer: the wait
    //! returns when the event is set or the timer fires, whichever is first.
    //! Raw kernel32 declarations — no dependency.
    use core::ffi::c_void;
    use std::time::Duration;

    type Handle = *mut c_void;
    const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x2;
    const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const WAIT_OBJECT_0: u32 = 0;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateEventW(
            attrs: *mut c_void,
            manual_reset: i32,
            initial: i32,
            name: *const u16,
        ) -> Handle;
        fn SetEvent(h: Handle) -> i32;
        fn CreateWaitableTimerExW(
            attrs: *mut c_void,
            name: *const u16,
            flags: u32,
            access: u32,
        ) -> Handle;
        fn SetWaitableTimer(
            h: Handle,
            due: *const i64,
            period: i32,
            cb: *mut c_void,
            arg: *mut c_void,
            resume: i32,
        ) -> i32;
        fn CancelWaitableTimer(h: Handle) -> i32;
        fn WaitForMultipleObjects(n: u32, handles: *const Handle, wait_all: i32, ms: u32) -> u32;
        fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
        fn CloseHandle(h: Handle) -> i32;
    }

    pub struct Event {
        ev: Handle,
        timer: Handle,
    }

    // Handles are process-global kernel objects; SetEvent is thread-safe, and
    // only the owning context's thread ever waits (so the timer is never armed
    // from two threads).
    unsafe impl Send for Event {}
    unsafe impl Sync for Event {}

    impl Event {
        pub fn new() -> Event {
            unsafe {
                let ev = CreateEventW(core::ptr::null_mut(), 0, 0, core::ptr::null());
                let mut timer = CreateWaitableTimerExW(
                    core::ptr::null_mut(),
                    core::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                );
                if timer.is_null() {
                    // Before Windows 10 1803: a timer at the system tick.
                    timer = CreateWaitableTimerExW(
                        core::ptr::null_mut(),
                        core::ptr::null(),
                        0,
                        TIMER_ALL_ACCESS,
                    );
                }
                Event { ev, timer }
            }
        }

        pub fn set(&self) {
            unsafe {
                SetEvent(self.ev);
            }
        }

        pub fn wait(&self, timeout: Duration) -> bool {
            unsafe {
                if self.timer.is_null() {
                    let ms = timeout.as_millis().clamp(1, (INFINITE - 1) as u128) as u32;
                    return WaitForSingleObject(self.ev, ms) == WAIT_OBJECT_0;
                }
                // Relative due time, in 100 ns units, as a negative number.
                let due: i64 = -((timeout.as_nanos() / 100).max(1) as i64);
                SetWaitableTimer(
                    self.timer,
                    &due,
                    0,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                    0,
                );
                let hs = [self.ev, self.timer];
                let r = WaitForMultipleObjects(2, hs.as_ptr(), 0, INFINITE);
                CancelWaitableTimer(self.timer);
                r == WAIT_OBJECT_0
            }
        }
    }

    impl Drop for Event {
        fn drop(&mut self) {
            unsafe {
                if !self.ev.is_null() {
                    CloseHandle(self.ev);
                }
                if !self.timer.is_null() {
                    CloseHandle(self.timer);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod wake_sys {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    pub struct Event {
        set: Mutex<bool>,
        cv: Condvar,
    }

    impl Event {
        pub fn new() -> Event {
            Event {
                set: Mutex::new(false),
                cv: Condvar::new(),
            }
        }

        pub fn set(&self) {
            *self.set.lock().unwrap() = true;
            self.cv.notify_one();
        }

        pub fn wait(&self, timeout: Duration) -> bool {
            let g = self.set.lock().unwrap();
            let (mut g, _) = self.cv.wait_timeout_while(g, timeout, |s| !*s).unwrap();
            let woken = *g;
            *g = false;
            woken
        }
    }
}

// ---------------------------------------------------------------------------
// The microtask checkpoint
// ---------------------------------------------------------------------------

/// Runs after every checkpoint that drained with no JS on the stack, with the
/// context it ran for. The seam IndexedDB's "cleanup Indexed Database
/// transactions" step hangs on (HTML §8.1.7.3 step 6). Must not run user JS:
/// it runs at the END of a checkpoint, and a microtask it queued would wait
/// for the next one.
pub type CheckpointHook = unsafe fn(*mut c_void);

static ANY_CHECKPOINT_HOOK: AtomicBool = AtomicBool::new(false);

fn checkpoint_hooks() -> &'static RwLock<Vec<CheckpointHook>> {
    static H: OnceLock<RwLock<Vec<CheckpointHook>>> = OnceLock::new();
    H.get_or_init(|| RwLock::new(Vec::new()))
}

/// Registers a post-checkpoint hook, process-wide and for good (modules
/// register at install; registering the same fn twice is a no-op).
pub fn on_checkpoint(f: CheckpointHook) {
    let mut hooks = checkpoint_hooks().write().unwrap();
    if !hooks.iter().any(|h| *h as usize == f as usize) {
        hooks.push(f);
    }
    ANY_CHECKPOINT_HOOK.store(true, Ordering::Release);
}

thread_local! {
    /// HTML's per-event-loop "performing a microtask checkpoint" flag, kept per
    /// context: the contexts this thread is checkpointing right now.
    static CHECKPOINTING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

struct CheckpointGuard(usize);

impl CheckpointGuard {
    fn enter(key: usize) -> Option<Self> {
        CHECKPOINTING.with(|keys| {
            let mut keys = keys.borrow_mut();
            if keys.contains(&key) {
                return None;
            }
            keys.push(key);
            Some(Self(key))
        })
    }
}

impl Drop for CheckpointGuard {
    fn drop(&mut self) {
        let key = CHECKPOINTING.with(|keys| keys.borrow_mut().pop());
        debug_assert_eq!(key, Some(self.0));
    }
}

/// What one [`checkpoint`] call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checkpoint {
    /// Microtasks drained and the post-checkpoint hooks ran.
    Full,
    /// Microtasks drained, hooks NOT run: JavaScript is on the stack (a host
    /// function asked for a drain mid-script). Running them there would, for
    /// example, deactivate an IndexedDB transaction the calling script created a
    /// moment ago — stricter than any browser.
    DrainedInJs,
    /// Nothing at all: this context is already performing a checkpoint further
    /// up the stack (HTML: "if performing a microtask checkpoint is true,
    /// return"). The outer drain runs whatever is still queued.
    Nested,
}

/// THE microtask checkpoint — the single entry point every drain in redjs goes
/// through: the end of [`pump`], [`crate::api::Context::drain_microtasks`], the
/// `redjs_drain_microtasks` export (so skathi's own drains and a C# host's
/// count), and an event dispatcher's between-listeners step. Nothing calls
/// `rjs_drain_microtasks` directly any more.
///
/// = drain the VM's microtask queue (and JSC's deferred engine work), then the
/// [`on_checkpoint`] hooks — the hooks only when no JS is on the stack.
///
/// One drain this function does not see: JSC drains by itself whenever the
/// OUTERMOST API lock is released (`JSLock::willReleaseLock`), i.e. after any
/// top-level call made without the lock held. Those drains run no hooks. An
/// embedder that holds the lock across its frame — skathi's pump holds
/// `redjs_lock`, a worker agent's loop will too — routes every drain here.
///
/// # Safety
/// `g` must be a live context, on its VM thread.
pub unsafe fn checkpoint(g: *mut c_void) -> Checkpoint {
    #[cfg(not(feature = "no-jsc"))]
    if crate::realm::is_realm(g) {
        return crate::realm::turn(g, || realm_checkpoint(g)).unwrap_or(Checkpoint::Nested);
    }
    let Some(_guard) = CheckpointGuard::enter(g as usize) else {
        return Checkpoint::Nested;
    };
    checkpoint_once(g, || {
        glue::rjs_drain_microtasks(g);
        true
    })
}

unsafe fn checkpoint_once(g: *mut c_void, drain: impl FnOnce() -> bool) -> Checkpoint {
    let drained = {
        let _profile_context = crate::profiling::ContextScope::enter(g as usize);
        let _profile = crate::profiling::span("microtask", "Promise / microtask checkpoint");
        drain()
    };
    if glue::rjs_in_js(g) != 0 {
        return Checkpoint::DrainedInJs;
    }
    if !drained {
        return Checkpoint::Nested;
    }
    if ANY_CHECKPOINT_HOOK.load(Ordering::Acquire) {
        let hooks: Vec<CheckpointHook> = checkpoint_hooks().read().unwrap().clone();
        for h in hooks {
            h(g);
        }
    }
    Checkpoint::Full
}

#[cfg(not(feature = "no-jsc"))]
unsafe fn realm_checkpoint(g: *mut c_void) -> Checkpoint {
    let Some(_guard) = CheckpointGuard::enter(g as usize) else {
        return Checkpoint::Nested;
    };
    loop {
        match checkpoint_once(g, || glue::rjs_realm_drain(g) == 0) {
            Checkpoint::Full => {}
            Checkpoint::DrainedInJs => return Checkpoint::DrainedInJs,
            Checkpoint::Nested => {
                crate::realm::renew(g);
                return Checkpoint::Nested;
            }
        }
        crate::realm::report_rejections(g);
        crate::realm::renew(g);
        if dispatch_stopped(g, PUMP_REALM) {
            return Checkpoint::Full;
        }
        match glue::rjs_realm_run_deferred(g) {
            1 => continue,
            0 => return Checkpoint::Full,
            _ => {
                crate::realm::renew(g);
                return Checkpoint::Nested;
            }
        }
    }
}

#[cfg(not(feature = "no-jsc"))]
extern "C" {
    /// mimalloc (cpp/mimalloc, oven-sh's fork): see `idle_sweep`.
    fn mi_on_thread_idle();
}

/// How often the JS thread's idle sweep runs, at most.
#[cfg(not(feature = "no-jsc"))]
const IDLE_SWEEP_MS: f64 = 250.0;

thread_local! {
    static LAST_IDLE_SWEEP: std::cell::Cell<f64> = const { std::cell::Cell::new(f64::NEG_INFINITY) };
}
static IDLE_SWEEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static IDLE_SWEEP_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static IDLE_SWEEP_MAX_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RUN_LOOP_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RUN_LOOP_MAX_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `mi_on_thread_idle` on the thread that runs JS, at most every
/// [`IDLE_SWEEP_MS`].
///
/// mimalloc gives pages back on allocator activity or when a thread says it
/// is idle; JSC's helper threads say so when they park, but the JS thread is
/// the embedder's and nothing said it there (README "Memory"). So a GC freed
/// objects and the pages stayed resident: what the collection freed went back
/// to the OS only if this thread happened to allocate again. The sweep
/// collects the thread's pending frees, discards the free blocks inside its
/// still-used pages and drains the arena purge queue.
#[cfg(not(feature = "no-jsc"))]
fn idle_sweep() {
    let now = now_ms();
    if LAST_IDLE_SWEEP.with(|l| now - l.get() < IDLE_SWEEP_MS) {
        return;
    }
    let started = Instant::now();
    unsafe { mi_on_thread_idle() };
    // From when it RETURNED, as mimalloc's own interval counts.
    LAST_IDLE_SWEEP.with(|l| l.set(now_ms()));
    let us = started.elapsed().as_micros() as u64;
    IDLE_SWEEPS.fetch_add(1, Ordering::Relaxed);
    IDLE_SWEEP_US.fetch_add(us, Ordering::Relaxed);
    IDLE_SWEEP_MAX_US.fetch_max(us, Ordering::Relaxed);
}

/// What the pump's between-wave memory work has cost since the process
/// started: the JS thread's idle sweeps ([`idle_sweep`]) and the turns of the
/// RunLoop that fire JSC's GC and sweeper timers (which include the GC work
/// those timers do).
#[derive(Clone, Copy, Debug, Default)]
pub struct IdleWorkStats {
    pub sweeps: u64,
    pub sweep_us: u64,
    pub sweep_max_us: u64,
    pub run_loop_us: u64,
    pub run_loop_max_us: u64,
}

pub fn idle_work_stats() -> IdleWorkStats {
    IdleWorkStats {
        sweeps: IDLE_SWEEPS.load(Ordering::Relaxed),
        sweep_us: IDLE_SWEEP_US.load(Ordering::Relaxed),
        sweep_max_us: IDLE_SWEEP_MAX_US.load(Ordering::Relaxed),
        run_loop_us: RUN_LOOP_US.load(Ordering::Relaxed),
        run_loop_max_us: RUN_LOOP_MAX_US.load(Ordering::Relaxed),
    }
}

/// Whether `g`'s animation frame callbacks stay pending, because the GPU is behind on its canvases.
unsafe fn raf_held(g: *mut c_void, flags: u32) -> bool {
    if flags & PUMP_REALM != 0 {
        return false;
    }
    let Some(ext) = crate::webapi::gpu_ext::get() else {
        return false;
    };
    let waiting = registry()
        .lock()
        .unwrap()
        .get(&(g as usize))
        .is_some_and(|s| !s.raf.is_empty());
    waiting && ext.frames_behind(g)
}

pub unsafe fn pump(g: *mut c_void, flags: u32, stats: *mut RjsPumpStats) {
    let _profile_context = crate::profiling::ContextScope::enter(g as usize);
    let _profile = crate::profiling::span("native", "JavaScript task pump");
    let now = now_ms();
    #[cfg(all(feature = "debugger", not(feature = "no-jsc")))]
    if crate::debugger::blocks_pump(g) {
        if !stats.is_null() {
            *stats = RjsPumpStats {
                now,
                next_timer_deadline: -1.0,
                ..Default::default()
            };
        }
        return;
    }
    let key = g as usize;
    let mut timers_fired = 0u32;
    let mut raf_fired = 0u32;
    let per_task = flags & PUMP_CHECKPOINT_PER_TASK != 0;

    if flags & PUMP_TIMERS != 0 {
        // Native one-shots first (image loads etc). Taken under the lock, run
        // without it; tasks scheduled by tasks land on the next pump.
        let due_native: Vec<NativeTask> = {
            let mut reg = registry().lock().unwrap();
            let s = reg.entry(key).or_default();
            let mut due = Vec::new();
            let mut i = 0;
            while i < s.native.len() {
                if now >= s.native[i].0 {
                    due.push(s.native.swap_remove(i).1);
                } else {
                    i += 1;
                }
            }
            due
        };
        for task in due_native {
            if dispatch_stopped(g, flags) {
                break;
            }
            {
                let _profile = crate::profiling::span("native", "Async native task");
                task(g);
            }
            if per_task {
                checkpoint(g);
            }
        }

        // Snapshot due timers (entries stay in the map so a mid-drain clear
        // by an earlier callback is honored), then fire without the lock.
        let due: Vec<(u32, u64, Vec<u64>, f64, bool, f64)> = {
            let mut reg = registry().lock().unwrap();
            let s = reg.entry(key).or_default();
            let mut due: Vec<_> = s
                .timers
                .iter()
                .filter(|(_, t)| now >= t.next_fire)
                .map(|(id, t)| {
                    (
                        *id,
                        t.cb,
                        t.args.clone(),
                        t.interval,
                        t.repeating,
                        t.next_fire,
                    )
                })
                .collect();
            // Browser ordering: earliest deadline first, registration order ties.
            due.sort_by(|a, b| a.5.total_cmp(&b.5).then(a.0.cmp(&b.0)));
            due
        };

        for (id, cb, args, interval, repeating, _deadline) in due {
            if realm_stopped(g, flags) {
                break;
            }
            // Skip if a callback earlier in this drain cleared it.
            let still_there = registry()
                .lock()
                .unwrap()
                .entry(key)
                .or_default()
                .timers
                .contains_key(&id);
            if !still_there {
                continue;
            }
            fire(
                g,
                cb,
                &args,
                flags,
                if repeating {
                    "setInterval callback"
                } else {
                    "setTimeout callback"
                },
            );
            timers_fired += 1;

            let removed = {
                let mut reg = registry().lock().unwrap();
                let s = reg.entry(key).or_default();
                if repeating {
                    // Don't resurrect an interval its own callback cleared.
                    if let Some(t) = s.timers.get_mut(&id) {
                        t.next_fire = now + interval;
                    }
                    None
                } else {
                    s.timers.remove(&id)
                }
            };
            if let Some(t) = removed {
                unprotect_timer(g, &t);
            }
        }
    }

    if flags & PUMP_RAF != 0 {
        // Swap the batch out; re-registrations during callbacks land in the
        // fresh vec (next frame).
        let batch: Vec<(u32, u64)> = if raf_held(g, flags) {
            Vec::new()
        } else {
            let mut reg = registry().lock().unwrap();
            core::mem::take(&mut reg.entry(key).or_default().raf)
        };
        let ts = [enc_double(now)];
        for (_, cb) in &batch {
            if realm_stopped(g, flags) {
                break;
            }
            fire(g, *cb, &ts, flags, "requestAnimationFrame callback");
            raf_fired += 1;
        }
        for (_, cb) in &batch {
            capi::JSValueUnprotect(g, *cb as usize as capi::JSValueRef);
        }
    }

    if flags & PUMP_RAF != 0 {
        // Idle callbacks after the frame work (requestIdleCallback). Each gets
        // an IdleDeadline with a real decreasing ~4ms budget.
        let idle_batch: Vec<(u32, u64)> = {
            let mut reg = registry().lock().unwrap();
            core::mem::take(&mut reg.entry(key).or_default().idle)
        };
        if !idle_batch.is_empty() {
            let mut deadline = ENC_UNDEFINED;
            glue::rjs_object_create(g, ENC_UNDEFINED, &mut deadline);
            let a = glue::rjs_atom8(g, "didTimeout".as_ptr(), 10);
            glue::rjs_define(g, deadline, a, 0x6 /* false */, 0);
            glue::rjs_atom_free(g, a);
            let a = glue::rjs_atom8(g, "__t0".as_ptr(), 4);
            glue::rjs_define(g, deadline, a, enc_double(now_ms()), 2);
            glue::rjs_atom_free(g, a);
            let name: Vec<u16> = "timeRemaining".encode_utf16().collect();
            let mut trf = ENC_UNDEFINED;
            glue::rjs_function_create(
                g,
                name.as_ptr(),
                name.len(),
                0,
                idle_time_remaining as *const c_void,
                &mut trf,
            );
            let a = glue::rjs_atom8(g, "timeRemaining".as_ptr(), 13);
            glue::rjs_define(g, deadline, a, trf, 2);
            glue::rjs_atom_free(g, a);
            #[cfg(feature = "no-jsc")]
            capi::JSValueProtect(g, deadline as usize as capi::JSValueRef);
            for (_, cb) in &idle_batch {
                if realm_stopped(g, flags) {
                    break;
                }
                fire(g, *cb, &[deadline], flags, "requestIdleCallback callback");
            }
            #[cfg(feature = "no-jsc")]
            capi::JSValueUnprotect(g, deadline as usize as capi::JSValueRef);
            for (_, cb) in &idle_batch {
                capi::JSValueUnprotect(g, *cb as usize as capi::JSValueRef);
            }
        }
    }

    if flags & PUMP_TIMERS != 0 && !dispatch_stopped(g, flags) {
        // Permission `change` delivery. One `drain_changes()` call, and nothing
        // at all unless a host is installed and reports a subscription.
        crate::webapi::permissions::pump(g);
        if per_task {
            checkpoint(g);
        }
        // WebSocket delivery: open/message/error/close events parsed off-thread
        // and dispatched here, on the thread that owns the VM. One relaxed
        // atomic read when no socket is connected.
        if !realm_stopped(g, flags) {
            crate::webapi::websocket::pump(g);
            if per_task {
                checkpoint(g);
            }
        }
        // Results produced on other threads (IndexedDB), delivered — and
        // waited for — within one bounded budget. One relaxed load when no
        // source is registered or nothing is in flight.
        drain_sources(g, flags);
    }

    #[cfg(feature = "audio")]
    if flags & PUMP_TIMERS != 0 && !dispatch_stopped(g, flags) {
        trim::when::<{ trim::WEB_AUDIO.id }>(|| {
            // Web Audio upkeep: firewheel graph update, AudioParam timelines,
            // scheduled starts/stops, `onended` dispatch.
            crate::webapi::audio::pump(g);
            // Device hot-plug polling. Costs two property reads unless something
            // is actually listening for `devicechange`.
            crate::webapi::mediadevices::pump(g);
            // Finished `getUserMedia` opens and devices lost under live tracks.
            // One relaxed load when there are none.
            crate::webapi::mediastream::pump(g);
        });
        if per_task {
            checkpoint(g);
        }
    }

    if flags & PUMP_MICROTASKS != 0 {
        checkpoint(g);
    }

    if flags & (PUMP_TIMERS | PUMP_RAF) != 0 && flags & PUMP_REALM == 0 {
        if let Some(ext) = crate::webapi::gpu_ext::get() {
            ext.pump(g);
        }
    }

    #[cfg(not(feature = "no-jsc"))]
    if flags & PUMP_REALM == 0 && crate::realm::any() {
        crate::realm::pump_hosted(g);
    }

    // Between waves, with no JS on the stack: JSC's own timers (the GC and the
    // sweeper that shrinks the heap — glue.cpp `rjs_run_loop_cycle`), then the
    // allocator's idle sweep of this thread's heaps.
    #[cfg(not(feature = "no-jsc"))]
    if flags & PUMP_REALM == 0 && glue::rjs_in_js(g) == 0 {
        let started = Instant::now();
        glue::rjs_run_loop_cycle();
        glue::rjs_collect_grown(g, GROWN);
        let us = started.elapsed().as_micros() as u64;
        RUN_LOOP_US.fetch_add(us, Ordering::Relaxed);
        RUN_LOOP_MAX_US.fetch_max(us, Ordering::Relaxed);
        idle_sweep();
    }

    if !stats.is_null() {
        let (raf_pending, timers_active, next_deadline) = {
            let mut reg = registry().lock().unwrap();
            let s = reg.entry(key).or_default();
            let next = s
                .timers
                .values()
                .map(|t| t.next_fire)
                .fold(f64::INFINITY, f64::min);
            (
                s.raf.len() as u32,
                s.timers.len() as u32,
                if next.is_finite() { next } else { -1.0 },
            )
        };
        *stats = RjsPumpStats {
            now,
            timers_fired,
            raf_fired,
            raf_pending,
            timers_active,
            next_timer_deadline: next_deadline,
        };
    }
}

pub fn set_uncaught(handler: *const c_void) {
    crate::errors::set_handler(handler)
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;
    use crate::api::Context;
    use crate::webapi::testing::{ok, s};
    use crate::webapi::util::{define, make_fn};

    /// Hooks are process-wide and tests run in parallel, so every observation
    /// is filed under the context it was made for.
    fn hook_runs() -> &'static Mutex<HashMap<usize, u32>> {
        static R: OnceLock<Mutex<HashMap<usize, u32>>> = OnceLock::new();
        R.get_or_init(|| Mutex::new(HashMap::new()))
    }
    fn seen() -> &'static Mutex<HashMap<usize, Vec<Checkpoint>>> {
        static S: OnceLock<Mutex<HashMap<usize, Vec<Checkpoint>>>> = OnceLock::new();
        S.get_or_init(|| Mutex::new(HashMap::new()))
    }
    unsafe fn count_hook(g: *mut c_void) {
        *hook_runs().lock().unwrap().entry(g as usize).or_default() += 1;
    }
    fn runs(c: &Context) -> u32 {
        hook_runs()
            .lock()
            .unwrap()
            .get(&(c.raw() as usize))
            .copied()
            .unwrap_or(0)
    }
    fn outcomes(c: &Context) -> Vec<Checkpoint> {
        seen()
            .lock()
            .unwrap()
            .get(&(c.raw() as usize))
            .cloned()
            .unwrap_or_default()
    }

    /// `__cp()` — a host function that asks for a checkpoint from inside JS.
    #[crate::host_fn]
    unsafe fn cp_from_js(g: *mut c_void, _cf: *mut c_void) -> u64 {
        let r = checkpoint(g);
        seen()
            .lock()
            .unwrap()
            .entry(g as usize)
            .or_default()
            .push(r);
        ENC_UNDEFINED
    }

    fn ctx() -> Context {
        on_checkpoint(count_hook);
        let c = crate::webapi::testing::ctx();
        unsafe {
            install(c.raw());
            let g = c.raw();
            define(
                g,
                glue::rjs_global(g),
                "__cp",
                make_fn(g, "__cp", 0, cp_from_js),
                2,
            );
        }
        c
    }

    #[test]
    fn a_checkpoint_from_rust_drains_and_runs_the_hooks() {
        let c = ctx();
        s(
            &c,
            "globalThis.x = 0; Promise.resolve().then(() => { x = 1; }); 0",
        );
        let before = runs(&c);
        assert_eq!(unsafe { checkpoint(c.raw()) }, Checkpoint::Full);
        ok(&c, "x === 1");
        assert_eq!(runs(&c), before + 1, "hooks run once per full checkpoint");
        // `Context::drain_microtasks` IS a checkpoint.
        c.drain_microtasks();
        assert_eq!(runs(&c), before + 2);
    }

    #[test]
    fn a_checkpoint_asked_for_mid_script_drains_but_never_runs_the_hooks() {
        // HTML only cleans up (IDB transactions…) when the JS stack is empty: a
        // hook here would deactivate a transaction the calling script just made.
        let c = ctx();
        let before = runs(&c);
        ok(
            &c,
            "globalThis.y = 0; Promise.resolve().then(() => { y = 1; }); __cp(); y === 1",
        );
        assert_eq!(outcomes(&c), vec![Checkpoint::DrainedInJs]);
        assert_eq!(runs(&c), before, "no hook while JS is on the stack");
    }

    fn probes() -> &'static Mutex<Vec<usize>> {
        static P: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        &P
    }
    /// A hook that asks for another checkpoint of the context it runs for —
    /// only for contexts that opted in, since hooks are process-wide.
    unsafe fn reentering_hook(g: *mut c_void) {
        if probes().lock().unwrap().contains(&(g as usize)) {
            let r = checkpoint(g);
            seen()
                .lock()
                .unwrap()
                .entry(g as usize)
                .or_default()
                .push(r);
        }
    }

    #[test]
    fn a_checkpoint_inside_a_checkpoint_is_a_no_op() {
        // "If the event loop's performing a microtask checkpoint is true, return."
        on_checkpoint(reentering_hook);
        let c = ctx();
        probes().lock().unwrap().push(c.raw() as usize);
        let before = runs(&c);
        assert_eq!(unsafe { checkpoint(c.raw()) }, Checkpoint::Full);
        probes().lock().unwrap().retain(|&k| k != c.raw() as usize);
        assert_eq!(outcomes(&c), vec![Checkpoint::Nested]);
        assert_eq!(
            runs(&c),
            before + 1,
            "the nested call ran no hooks of its own"
        );
        // The flag is per context and cleared on the way out.
        assert_eq!(unsafe { checkpoint(c.raw()) }, Checkpoint::Full);
    }

    #[test]
    fn per_task_checkpoints_run_microtasks_between_timers() {
        // HTML: the microtask a timer queues runs before the NEXT timer.
        // Without the flag the pump keeps its one-drain-at-the-end shape.
        for (flags, expect) in [
            (
                PUMP_TIMERS | PUMP_MICROTASKS | PUMP_CHECKPOINT_PER_TASK,
                "a,micro,b",
            ),
            (PUMP_TIMERS | PUMP_MICROTASKS, "a,b,micro"),
        ] {
            let c = ctx();
            s(
                &c,
                "globalThis.log = [];
                 setTimeout(() => { log.push('a'); Promise.resolve().then(() => log.push('micro')); }, 0);
                 setTimeout(() => log.push('b'), 0); 0",
            );
            // Held across the pump, as an embedder's frame does (skathi's
            // pump holds `redjs_lock`): JSC drains microtasks by itself whenever
            // the OUTERMOST API lock is released, so an unlocked pump would get
            // a drain after every call regardless of the flag.
            unsafe {
                glue::rjs_lock(c.raw());
                pump(c.raw(), flags, core::ptr::null_mut());
                glue::rjs_unlock(c.raw());
            }
            assert_eq!(s(&c, "log.join()"), expect, "flags {flags}");
        }
    }
}

#[cfg(test)]
mod native_from_tests {
    use super::*;

    /// A result from another thread for a context that is gone is dropped,
    /// and the gone context's queue is not re-created (m25 review, finding 5;
    /// fetch's network delivery). For the live context it is queued as before.
    #[test]
    fn a_late_native_task_reaches_only_the_context_that_asked() {
        let c = crate::webapi::testing::ctx();
        let g = c.raw();
        unsafe { install(g) };
        let old = crate::context::id_of(g);
        assert!(old.is_some());
        schedule_for(g, old.unwrap(), 0.0, Box::new(|_| {}));
        assert!(has_scheduler(g), "the live context gets it");
        let new = unsafe { crate::context::register(g) };
        assert_ne!(Some(new), old);
        assert!(!has_scheduler(g));
        // Dropping the task is observable: it owns this, and lets go of it.
        let owned = std::sync::Arc::new(());
        let held = std::sync::Arc::clone(&owned);
        schedule_for(g, old.unwrap(), 0.0, Box::new(move |_| drop(held)));
        assert!(!has_scheduler(g), "nothing re-created for the old context");
        assert_eq!(
            std::sync::Arc::strong_count(&owned),
            1,
            "the task was dropped, not parked"
        );
    }

    /// The entries of a Map that replaces them outlive young collections.
    #[test]
    fn a_heap_that_has_grown_is_collected_fully() {
        let c = crate::webapi::testing::ctx();
        let g = c.raw();
        crate::webapi::testing::s(
            &c,
            "globalThis.cache = new Map(); globalThis.n = 0;
             globalThis.step = () => { for (let i = 0; i < 500; i++, n++) { cache.delete(n - 64); cache.set(n, new Array(32).fill(n)); } return 0; }; 0",
        );
        c.gc();
        let before = c.gc_stats().full_collections;
        // 20 MB of entries: JSC alone lets a small heap reach 32 MB.
        for _ in 0..100 {
            crate::webapi::testing::s(&c, "step()");
            unsafe {
                crate::ffi::redjs_gc(g, 1);
                crate::ffi::redjs_pump(g, PUMP_TIMERS | PUMP_MICROTASKS, core::ptr::null_mut());
            }
        }
        assert!(c.gc_stats().full_collections > before);
    }

    /// An embedder that stops pumping while idle is told when the next work is due, and woken for
    /// work queued from another thread.
    #[test]
    fn an_idle_embedder_learns_of_due_and_queued_work() {
        use std::sync::atomic::AtomicUsize;
        static WOKEN: AtomicUsize = AtomicUsize::new(0);
        set_wake_hook(|| {
            WOKEN.fetch_add(1, Ordering::SeqCst);
        });
        let c = crate::webapi::testing::ctx();
        let g = c.raw();
        unsafe { install(g) };
        assert_eq!(next_scheduled_ms(g), None);
        crate::webapi::testing::s(&c, "setTimeout(() => {}, 5000); 0");
        let due = next_scheduled_ms(g).expect("the timer");
        assert!(due > now_ms() + 4000.0 && due <= now_ms() + 5000.0, "{due}");
        assert!(next_work_ms(g).expect("the timer") <= due);
        crate::webapi::testing::s(&c, "globalThis.junk = []; for (let i = 0; i < 200000; i++) junk.push({ i }); junk = null; 0");
        let gc = unsafe { glue::rjs_gc_timers_due_s(g) };
        assert!(
            gc >= 0.0 && gc < 60.0,
            "a GC timer is armed after allocating: {gc}"
        );

        let before = WOKEN.load(Ordering::SeqCst);
        let id = crate::context::id_of(g);
        let addr = g as usize;
        std::thread::spawn(move || {
            schedule_native_from(addr as *mut c_void, id, 0.0, Box::new(|_| {}))
        })
        .join()
        .unwrap();
        assert!(WOKEN.load(Ordering::SeqCst) > before, "woken");
        assert!(next_work_ms(g).expect("the task") <= now_ms());

        let before = WOKEN.load(Ordering::SeqCst);
        crate::webapi::testing::s(&c, "requestAnimationFrame(() => {}); 0");
        assert!(WOKEN.load(Ordering::SeqCst) > before, "a frame is wanted");
    }
}

#[cfg(feature = "no-jsc")]
pub fn timer_count(g: *mut c_void) -> usize {
    registry()
        .lock()
        .unwrap()
        .get(&(g as usize))
        .map_or(0, |s| s.timers.len())
}

#[cfg(feature = "no-jsc")]
/// # Safety
/// The calling thread owns the live context and its pending sources.
pub unsafe fn mini_pending(g: *mut c_void) -> bool {
    if next_scheduled_ms(g).is_some()
        || sources_ready(g)
        || sources().read().unwrap().iter().any(|s| (s.inflight)(g))
        || registry()
            .lock()
            .unwrap()
            .get(&(g as usize))
            .is_some_and(|s| !s.raf.is_empty())
        || !crate::webapi::websocket::live_sockets().is_empty()
    {
        return true;
    }
    #[cfg(feature = "audio")]
    if crate::webapi::audio::busy(g) {
        return true;
    }
    false
}
