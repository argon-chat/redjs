//! Realms: a second global object in a live VM, on its host context's thread.
//!
//! A realm shares the host's heap and thread and nothing else: its own global and intrinsics,
//! module registry, scheduler, inbox, microtask queue, unhandled rejections and share of the VM's
//! deferred engine work (finalization callbacks, WebAssembly compilations, `Atomics.waitAsync`).
//! The host's pump runs each realm with work, and nothing of a realm runs anywhere else: the host
//! drains only its own queue, and JSC's deferred work of a realm waits for the realm's turn.
//!
//! Every turn runs with no script on the stack and, when the realm has a task time, under a
//! termination deadline that each completed task renews. A deadline that passes ends the turn,
//! closes the realm to tasks, withdraws the termination and tells the owner; the host's next call
//! runs normally.

use crate::api::Context;
use crate::context::ContextId;
use crate::glue;
use core::ffi::c_void;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use crate::webapi::util::{define, get, make_fn, throw_type_error};

/// How a realm runs.
pub struct Options {
    /// The longest one task may run. `None`: no limit, and a task that never returns blocks the host.
    pub task_time: Option<Duration>,
    /// Called once, after the turn in which a task ran past `task_time`.
    pub timed_out: Box<dyn Fn()>,
}

/// A realm exposes its context only during a turn on its host thread.
pub struct RealmContext {
    context: Context,
    id: ContextId,
}

impl RealmContext {
    pub fn raw(&self) -> *mut c_void {
        self.context.raw()
    }

    pub fn id(&self) -> ContextId {
        self.id
    }

    /// Runs one task. Returns `None` if the realm cannot run or the task was interrupted.
    /// Host script entry through `Context` returns `Error::BadArg` while this VM has a realm deadline.
    pub fn turn<R>(&self, f: impl FnOnce(&Context) -> R) -> Option<R> {
        if crate::context::id_of(self.raw()) != Some(self.id) {
            return None;
        }
        // SAFETY: this thread owns the handle and the registered context is still the same one.
        unsafe { turn(self.raw(), || f(&self.context)) }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Live,
    /// Ran past its task time: no task of it starts again.
    Ended,
    /// Closed during its own turn: closed when the turn ends.
    Closing,
}

struct Realm {
    g: usize,
    host: ContextId,
    vm: *mut c_void,
    task_ms: Option<f64>,
    timed_out: Box<dyn Fn()>,
    state: Cell<State>,
    /// Values pinned with this realm's context, with their counts.
    pinned: RefCell<HashMap<u64, usize>>,
}

struct Turn {
    g: usize,
    vm: *mut c_void,
    deadline: Cell<*mut c_void>,
    #[cfg(feature = "debugger")]
    ends_at: Cell<f64>,
}

#[cfg(feature = "debugger")]
impl Turn {
    fn arm(&self, ms: f64) {
        self.ends_at.set(crate::web::now_ms() + ms);
        // SAFETY: a turn holds its context until all JS has returned.
        self.deadline
            .set(unsafe { glue::rjs_deadline_arm(self.g as *mut c_void, ms) });
    }
}

/// Stops the clock of the task that runs in the VM of `g` until it is dropped: a person is reading
/// the paused program.
#[cfg(feature = "debugger")]
pub(crate) unsafe fn hold_deadlines(g: *mut c_void) -> impl Drop {
    struct Held(Vec<(usize, f64)>);
    impl Drop for Held {
        fn drop(&mut self) {
            TURNS.with_borrow(|turns| {
                for (g, left) in &self.0 {
                    // One closed meanwhile has a deadline that passed.
                    let turn = turns.iter().find(|turn| turn.g == *g);
                    if let Some(turn) = turn.filter(|turn| turn.deadline.get().is_null()) {
                        turn.arm(*left);
                    }
                }
            });
        }
    }
    if !any() {
        return Held(Vec::new());
    }
    let vm = crate::capi::JSContextGetGroup(g);
    let now = crate::web::now_ms();
    Held(TURNS.with_borrow(|turns| {
        turns
            .iter()
            .filter(|turn| turn.vm == vm && !turn.deadline.get().is_null())
            .filter(|turn| glue::rjs_deadline_fired(turn.deadline.get()) == 0)
            .map(|turn| {
                let deadline = turn.deadline.replace(core::ptr::null_mut());
                let passed = glue::rjs_deadline_disarm(turn.g as *mut c_void, deadline) != 0;
                let left = if passed {
                    0.0
                } else {
                    turn.ends_at.get() - now
                };
                (turn.g, left.max(0.0))
            })
            .collect()
    }))
}

thread_local! {
    static REALMS: RefCell<HashMap<usize, Rc<Realm>>> = RefCell::new(HashMap::new());
    /// Addresses of closed realms whose objects may still be finalized.
    static CLOSED: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
    static ANY: Cell<bool> = const { Cell::new(false) };
    static TURNS: RefCell<Vec<Turn>> = const { RefCell::new(Vec::new()) };
}

fn refresh() {
    let any = REALMS.with(|r| !r.borrow().is_empty()) || CLOSED.with(|c| !c.borrow().is_empty());
    ANY.set(any);
}

/// A realm exists, or did, on this thread. One thread-local read: the host's paths check it first.
#[inline]
pub(crate) fn any() -> bool {
    ANY.get()
}

fn realm(g: *mut c_void) -> Option<Rc<Realm>> {
    REALMS.with(|r| r.borrow().get(&(g as usize)).cloned())
}

/// `g` is a live realm.
pub fn is_realm(g: *mut c_void) -> bool {
    any() && realm(g).is_some()
}

fn in_turn(g: *mut c_void) -> bool {
    TURNS.with(|t| t.borrow().iter().any(|turn| turn.g == g as usize))
}

/// A task deadline belongs to the whole VM, even when a host call changes globals.
#[inline]
pub(crate) fn check_script_entry(context: &Context) -> crate::api::Result<()> {
    if !any() {
        return Ok(());
    }
    TURNS.with_borrow(|turns| {
        for turn in turns {
            if turn.g == context.raw() as usize || turn.deadline.get().is_null() {
                continue;
            }
            // SAFETY: the context is live on this thread.
            if turn.vm == unsafe { crate::capi::JSContextGetGroup(context.raw()) } {
                return Err(crate::api::Error::BadArg);
            }
        }
        Ok(())
    })
}

/// Counts a protect (`true`) or unprotect of `v` in context `ctx`. False when the engine call must be
/// skipped: `ctx` is a closed realm, which let go of everything it pinned.
pub(crate) fn count_protect(ctx: *mut c_void, v: u64, protect: bool) -> bool {
    if !any() {
        return true;
    }
    // A host root may outlive the realm registry during thread teardown.
    let Ok(live) = REALMS.try_with(|r| r.borrow().get(&(ctx as usize)).cloned()) else {
        return false;
    };
    if let Some(r) = live {
        let mut pinned = r.pinned.borrow_mut();
        if protect {
            *pinned.entry(v).or_insert(0) += 1;
        } else if let Some(n) = pinned.get_mut(&v) {
            *n -= 1;
            if *n == 0 {
                pinned.remove(&v);
            }
        }
        return true;
    }
    CLOSED
        .try_with(|c| !c.borrow().contains(&(ctx as usize)))
        .unwrap_or(false)
}

/// A context now lives at `g`: an old realm's address no longer stands for it.
pub(crate) fn address_reused(g: *mut c_void) {
    if any() && CLOSED.with(|c| c.borrow_mut().remove(&(g as usize))) {
        refresh();
    }
}

unsafe extern "C" fn wake_hosts() {
    crate::web::notify_embedder();
}

pub(crate) unsafe fn create(
    host: &Context,
    hooks: crate::module_loader::Hooks,
    options: Options,
) -> Result<RealmContext, &'static str> {
    if !cfg!(feature = "workers") {
        return Err("Realms need redjs's workers feature");
    }
    if is_realm(host.raw()) {
        return Err("A realm cannot host a realm");
    }
    #[cfg(feature = "native-aot")]
    if crate::aot::is_active() {
        return Err("Realms need a VM that runs source; this one runs a native image");
    }
    let g = glue::rjs_realm_create(
        host.raw(),
        hooks.resolve,
        hooks.fetch,
        hooks.meta,
        hooks.report,
        wake_hosts,
    );
    if g.is_null() {
        return Err("The realm could not be created");
    }
    address_reused(g);
    REALMS.with(|r| {
        r.borrow_mut().insert(
            g as usize,
            Rc::new(Realm {
                g: g as usize,
                host: host.id(),
                vm: crate::capi::JSContextGetGroup(g),
                task_ms: options.task_time.map(|t| t.as_secs_f64() * 1000.0),
                timed_out: options.timed_out,
                state: Cell::new(State::Live),
                pinned: RefCell::new(HashMap::new()),
            }),
        )
    });
    refresh();
    crate::ffi::register_context(g);
    let atomics = get(g, glue::rjs_global(g), "Atomics");
    if crate::webapi::util::is_cell(atomics) && glue::rjs_kind(g, atomics) == 8 {
        define(g, atomics, "wait", make_fn(g, "wait", 4, atomics_wait), 2);
    }
    let context = Context::from_raw(g);
    Ok(RealmContext {
        id: context.id(),
        context,
    })
}

/// A realm runs on its host's thread, which a blocking wait would stop past any deadline.
#[crate::host_fn]
unsafe fn atomics_wait(g: *mut c_void, _cf: *mut c_void) -> u64 {
    throw_type_error(
        g,
        "Atomics.wait would block the thread this realm shares with its host; use Atomics.waitAsync",
    )
}

struct TurnGuard<'a>(&'a Realm);

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        let r = self.0;
        let g = r.g as *mut c_void;
        let turn = TURNS
            .with(|t| t.borrow_mut().pop())
            .expect("active realm turn");
        debug_assert_eq!(turn.g, r.g);
        let deadline = turn.deadline.get();
        // SAFETY: the turn owns its deadline and holds the context until all JS has returned.
        unsafe {
            if !deadline.is_null() && glue::rjs_deadline_disarm(g, deadline) != 0 {
                expire(r);
            }
            if r.state.get() == State::Closing {
                close_now(g, r);
            }
        }
    }
}

unsafe fn expire(r: &Realm) {
    if r.state.get() == State::Live {
        r.state.set(State::Ended);
        close_to_tasks(r.g as *mut c_void);
    }
}

unsafe fn turn_live(r: &Realm) -> bool {
    if r.state.get() != State::Live {
        return false;
    }
    // A nested checkpoint can replace the deadline. Read it only while the turn is borrowed.
    let Some(fired) = TURNS.with(|turns| {
        let turns = turns.borrow();
        let turn = turns.iter().find(|t| t.g == r.g)?;
        let deadline = turn.deadline.get();
        Some(!deadline.is_null() && glue::rjs_deadline_fired(deadline) != 0)
    }) else {
        return false;
    };
    if fired {
        expire(r);
    }
    !fired
}

pub(crate) unsafe fn can_dispatch(g: *mut c_void) -> bool {
    realm(g).is_some_and(|r| turn_live(&r))
}

/// Runs `f` under the realm's deadline, sharing an existing turn only in that same realm.
/// Returns `None` on interruption or refused entry. Non-realm contexts run `f` directly.
///
/// # Safety
/// `g` is a live context of this thread.
pub unsafe fn turn<R>(g: *mut c_void, f: impl FnOnce() -> R) -> Option<R> {
    let Some(r) = realm(g) else {
        return Some(f());
    };
    if r.state.get() != State::Live {
        return None;
    }
    let active = TURNS.with(|t| t.borrow().iter().find(|t| t.vm == r.vm).map(|t| t.g));
    if let Some(owner) = active {
        if owner != r.g || !turn_live(&r) {
            return None;
        }
        let out = f();
        return turn_live(&r).then_some(out);
    }
    if glue::rjs_in_js(g) != 0 {
        return None;
    }
    let deadline = r
        .task_ms
        .map_or(core::ptr::null_mut(), |ms| glue::rjs_deadline_arm(g, ms));
    TURNS.with(|t| {
        t.borrow_mut().push(Turn {
            g: g as usize,
            vm: r.vm,
            deadline: Cell::new(deadline),
            #[cfg(feature = "debugger")]
            ends_at: Cell::new(crate::web::now_ms() + r.task_ms.unwrap_or(0.0)),
        })
    });
    let guard = TurnGuard(&r);
    let out = f();
    drop(guard);
    match r.state.get() {
        State::Live => Some(out),
        State::Closing => None,
        State::Ended => {
            (r.timed_out)();
            None
        }
    }
}

/// The task that just completed in realm `g` gets no more time; the next one starts its own.
/// Called at the end of a checkpoint with no script on the stack.
pub(crate) unsafe fn renew(g: *mut c_void) {
    let Some(r) = realm(g) else { return };
    let Some(ms) = r.task_ms else { return };
    if r.state.get() != State::Live {
        return;
    }
    let expired = TURNS.with(|t| {
        let turns = t.borrow();
        let Some(turn) = turns.iter().find(|turn| turn.g == g as usize) else {
            return false;
        };
        let old = turn.deadline.replace(core::ptr::null_mut());
        debug_assert!(!old.is_null());
        if glue::rjs_deadline_disarm(g, old) != 0 {
            return true;
        }
        turn.deadline.set(glue::rjs_deadline_arm(g, ms));
        #[cfg(feature = "debugger")]
        turn.ends_at.set(crate::web::now_ms() + ms);
        false
    });
    if expired {
        expire(&r);
    }
}

/// Hands the realm's unhandled rejections to [`crate::errors::report`], inside its turn.
pub(crate) unsafe fn report_rejections(g: *mut c_void) {
    let reasons = glue::rjs_realm_take_rejections(g);
    if reasons == crate::webapi::util::UNDEF {
        return;
    }
    crate::ffi::redjs_protect(g, reasons);
    let n = crate::webapi::util::array_len(g, reasons);
    for i in 0..n {
        let reason = crate::webapi::util::get_i(g, reasons, i);
        crate::errors::report(g, reason, crate::errors::ErrKind::UnhandledRejection);
    }
    crate::ffi::redjs_unprotect(g, reasons);
}

#[cfg_attr(not(feature = "workers"), allow(unused_variables))]
unsafe fn close_to_tasks(g: *mut c_void) {
    #[cfg(feature = "workers")]
    {
        crate::web::cancel_scheduled(g);
        crate::webapi::messaging::stop_delivery(g);
    }
}

/// Ends realm `g`: nothing of it runs again, the registries let go of it, what it pinned is
/// unpinned and its context is released. Inside its own turn, the script still running is
/// stopped and the rest happens when the turn ends.
///
/// # Safety
/// `g` is a realm of this thread. The caller has dropped every value of it that it holds.
pub unsafe fn close(g: *mut c_void) {
    let Some(r) = realm(g) else { return };
    if in_turn(g) {
        r.state.set(State::Closing);
        close_to_tasks(g);
        TURNS.with(|t| {
            if let Some(turn) = t.borrow().iter().find(|turn| turn.g == g as usize) {
                let old = turn.deadline.get();
                if !old.is_null() {
                    glue::rjs_deadline_disarm(g, old);
                }
                turn.deadline.set(glue::rjs_deadline_arm(g, 0.0));
            }
        });
        return;
    }
    close_now(g, &r);
}

unsafe fn close_now(g: *mut c_void, r: &Realm) {
    close_to_tasks(g);
    glue::rjs_realm_close(g);
    let _closing = crate::trampoline::release_context(g);
    // The GC observer and field atom cache belong to the shared VM and outlive its realms.
    crate::context::release_live(g);
    REALMS.with(|realms| realms.borrow_mut().remove(&(g as usize)));
    let pinned = std::mem::take(&mut *r.pinned.borrow_mut());
    for (v, n) in pinned {
        for _ in 0..n {
            crate::capi::unprotect_uncounted(g, v as usize as crate::capi::JSValueRef);
        }
    }
    CLOSED.with(|c| c.borrow_mut().insert(g as usize));
    refresh();
    crate::capi::JSGlobalContextRelease(g);
}

/// The realms of `host` that are still live.
fn hosted(host: *mut c_void) -> Vec<Rc<Realm>> {
    let Some(id) = crate::context::id_of(host) else {
        return Vec::new();
    };
    REALMS.with(|r| {
        r.borrow()
            .values()
            .filter(|r| r.host == id && r.state.get() == State::Live)
            .cloned()
            .collect()
    })
}

/// Runs a turn of each realm of `host` that has work. From the end of the host's pump.
pub(crate) unsafe fn pump_hosted(host: *mut c_void) {
    if !any() || is_realm(host) || glue::rjs_in_js(host) != 0 {
        return;
    }
    for r in hosted(host) {
        let g = r.g as *mut c_void;
        if r.state.get() == State::Live && has_work(g) {
            turn(g, || crate::web::pump_realm(g));
        }
    }
}

unsafe fn has_work(g: *mut c_void) -> bool {
    glue::rjs_realm_pending(g) != 0 || crate::web::has_work(g, crate::web::now_ms())
}

/// The earliest work of a realm of `host`, for [`crate::web::next_work_ms`].
pub(crate) fn next_work_ms(host: *mut c_void) -> Option<f64> {
    if !any() {
        return None;
    }
    hosted(host)
        .iter()
        .filter_map(|r| unsafe {
            let g = r.g as *mut c_void;
            if glue::rjs_realm_pending(g) != 0 {
                Some(crate::web::now_ms())
            } else {
                crate::web::realm_next_ms(g)
            }
        })
        .reduce(f64::min)
}

/// The context id of each live realm of `host`.
pub fn realms_of(host: *mut c_void) -> Vec<ContextId> {
    hosted(host)
        .iter()
        .filter_map(|r| crate::context::id_of(r.g as *mut c_void))
        .collect()
}

#[cfg(all(test, feature = "workers"))]
mod tests;
