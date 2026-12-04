//! `MessageChannel` / `MessagePort`, and the inbox through which a context (a window or a worker)
//! is handed work from other threads.
//!
//! A port's state is a [`PortCore`], shared across threads: the messages queued for it, the
//! context that owns it, and a weak link to the port it is entangled with. The JS `MessagePort`
//! is a wrapper of the owning context around that core; transferring a port moves the core into a
//! new wrapper in the receiving context, keeping what is queued. A `Worker` and the worker's
//! global are the two ends of an implicit pair of cores.
//!
//! Each context has one [`Task`] queue, drained by a pump source within the pump's budget, one
//! task at a time with a microtask checkpoint after each. A message posted to an enabled port
//! queues a task at the owner and wakes it.

use core::ffi::c_void;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::serialize::{self, Serialized};
use super::util::*;
use crate::context::ContextId;
use crate::glue;

// ---------------------------------------------------------------------------
// Ports
// ---------------------------------------------------------------------------

/// One end of a message channel, wherever its JS wrapper lives.
pub struct PortCore {
    id: u64,
    inner: Mutex<PortInner>,
}

struct PortInner {
    queue: VecDeque<Serialized>,
    owner: Option<ContextId>,
    enabled: bool,
    closed: bool,
    peer: Weak<PortCore>,
}

impl core::fmt::Debug for PortCore {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PortCore").field("id", &self.id).finish()
    }
}

static NEXT_PORT: AtomicU64 = AtomicU64::new(1);

impl PortCore {
    fn new() -> Arc<PortCore> {
        Arc::new(PortCore {
            id: NEXT_PORT.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(PortInner {
                queue: VecDeque::new(),
                owner: None,
                enabled: false,
                closed: false,
                peer: Weak::new(),
            }),
        })
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PortInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Two entangled ports.
    pub fn pair() -> (Arc<PortCore>, Arc<PortCore>) {
        let (a, b) = (PortCore::new(), PortCore::new());
        a.lock().peer = Arc::downgrade(&b);
        b.lock().peer = Arc::downgrade(&a);
        (a, b)
    }

    /// Queues `message` at the entangled port; dropped when there is none.
    pub fn post(&self, message: Serialized) {
        let peer = self.lock().peer.upgrade();
        let Some(peer) = peer else { return };
        let notify = {
            let mut p = peer.lock();
            if p.closed {
                return;
            }
            p.queue.push_back(message);
            p.owner.filter(|_| p.enabled)
        };
        if let Some(owner) = notify {
            post_task(owner, Task::Port(peer.id));
        }
    }

    /// Disentangles both ends; nothing more arrives here. What the other end already has stays.
    pub fn close(&self) {
        let (peer, dropped) = {
            let mut i = self.lock();
            i.closed = true;
            (core::mem::take(&mut i.peer), core::mem::take(&mut i.queue))
        };
        drop(dropped);
        if let Some(peer) = peer.upgrade() {
            peer.lock().peer = Weak::new();
        }
    }

    /// Starts delivery to the owner, of what is queued too.
    fn enable(&self) {
        let (owner, queued) = {
            let mut i = self.lock();
            if i.enabled || i.closed {
                return;
            }
            i.enabled = true;
            (i.owner, i.queue.len())
        };
        if let Some(owner) = owner {
            for _ in 0..queued {
                post_task(owner, Task::Port(self.id));
            }
        }
    }

    fn set_owner(&self, owner: Option<ContextId>) {
        let mut i = self.lock();
        i.owner = owner;
        i.enabled = false;
    }
}

// ---------------------------------------------------------------------------
// The per-context inbox
// ---------------------------------------------------------------------------

/// Work for a context, run on its thread by its pump.
pub(crate) enum Task {
    /// A message is queued for this port of the context.
    Port(u64),
    Run(Box<dyn FnOnce(*mut c_void) + Send>),
}

/// A port bound to a JS object of the context: where its messages are dispatched.
struct Bound {
    target: u64,
    core: Arc<PortCore>,
}

struct Inbox {
    id: ContextId,
    tasks: Mutex<VecDeque<Task>>,
    queued: AtomicUsize,
    /// A worker that called `close()`: what is queued and what comes later is dropped.
    stopped: AtomicBool,
    /// Touched on the context's thread only; the values are protected in its heap.
    bound: Mutex<HashMap<u64, Bound>>,
}

// SAFETY: `bound` holds JS values that only the owning context's thread reads.
unsafe impl Send for Inbox {}
unsafe impl Sync for Inbox {}

fn inboxes() -> &'static Mutex<HashMap<u64, Arc<Inbox>>> {
    static I: OnceLock<Mutex<HashMap<u64, Arc<Inbox>>>> = OnceLock::new();
    I.get_or_init(|| Mutex::new(HashMap::new()))
}

fn inbox_of(id: ContextId) -> Option<Arc<Inbox>> {
    inboxes().lock().unwrap().get(&id.0).cloned()
}

fn inbox(g: *mut c_void) -> Option<Arc<Inbox>> {
    inbox_of(crate::context::id_of(g)?)
}

/// Queues `task` for context `id` and wakes it. False (and the task dropped unrun) when the
/// context is gone.
pub(crate) fn post_task(id: ContextId, task: Task) -> bool {
    let Some(inbox) = inbox_of(id) else {
        return false;
    };
    if inbox.stopped.load(Ordering::Acquire) {
        return false;
    }
    inbox.tasks.lock().unwrap().push_back(task);
    inbox.queued.fetch_add(1, Ordering::AcqRel);
    crate::web::wake(id);
    true
}

/// Drops what is queued for `g` and everything posted to it from now on.
pub(crate) unsafe fn stop_delivery(g: *mut c_void) {
    let Some(inbox) = inbox(g) else { return };
    inbox.stopped.store(true, Ordering::Release);
    let dropped = core::mem::take(&mut *inbox.tasks.lock().unwrap());
    inbox.queued.store(0, Ordering::Release);
    drop(dropped);
}

/// The object `g` delivers port `port`'s messages to.
pub(crate) unsafe fn bound_target(g: *mut c_void, port: u64) -> Option<u64> {
    inbox(g)?.bound.lock().unwrap().get(&port).map(|b| b.target)
}

/// Runs `f` on context `id`'s thread, as a task of its own. False when the context is gone.
pub(crate) fn run_on(id: ContextId, f: impl FnOnce(*mut c_void) + Send + 'static) -> bool {
    post_task(id, Task::Run(Box::new(f)))
}

/// Something is queued for `g`.
pub(crate) unsafe fn has_tasks(g: *mut c_void) -> bool {
    inbox(g).is_some_and(|i| i.queued.load(Ordering::Acquire) > 0)
}

unsafe fn src_ready(g: *mut c_void) -> bool {
    has_tasks(g)
}

unsafe fn src_drain(g: *mut c_void) -> usize {
    let Some(inbox) = inbox(g) else { return 0 };
    if inbox.queued.load(Ordering::Acquire) == 0 {
        return 0;
    }
    crate::web::checkpoint(g);
    let budget_us = crate::web::pump_budget_us();
    let cap = if budget_us == 0 {
        inbox.queued.load(Ordering::Acquire)
    } else {
        usize::MAX
    };
    let start = std::time::Instant::now();
    let mut n = 0usize;
    while n < cap && !inbox.stopped.load(Ordering::Acquire) {
        let Some(task) = inbox.tasks.lock().unwrap().pop_front() else {
            break;
        };
        inbox.queued.fetch_sub(1, Ordering::AcqRel);
        match task {
            Task::Port(port) => deliver(g, &inbox, port),
            Task::Run(f) => f(g),
        }
        crate::web::checkpoint(g);
        n += 1;
        if crate::agent::terminating(g) {
            break;
        }
        if budget_us != 0 && start.elapsed() >= std::time::Duration::from_micros(budget_us as u64) {
            break;
        }
    }
    n
}

/// One message of `port`, as a `message` event at its target (`messageerror` when it cannot be
/// deserialized here).
unsafe fn deliver(g: *mut c_void, inbox: &Inbox, port: u64) {
    let bound = inbox
        .bound
        .lock()
        .unwrap()
        .get(&port)
        .map(|b| (b.target, Arc::clone(&b.core)));
    let Some((target, core)) = bound else { return };
    let message = {
        let mut i = core.lock();
        if i.owner != Some(inbox.id) || !i.enabled || i.closed {
            return;
        }
        i.queue.pop_front()
    };
    let Some(message) = message else { return };
    let event = match serialize::deserialize_with_ports(g, message) {
        Ok((data, ports)) => {
            super::websocket::new_message_event_with_ports(g, "message", data, &ports)
        }
        Err(_) => super::websocket::new_message_event_with_ports(g, "messageerror", NULL, &[]),
    };
    super::events::dispatch(g, target, event);
}

/// Binds `core` to `target` in `g` (owned here, not enabled yet) and keeps `target` alive while
/// it is bound.
pub(crate) unsafe fn bind(g: *mut c_void, target: u64, core: &Arc<PortCore>) {
    let Some(inbox) = inbox(g) else { return };
    core.set_owner(Some(inbox.id));
    crate::ffi::redjs_protect(g, target);
    let old = inbox.bound.lock().unwrap().insert(
        core.id,
        Bound {
            target,
            core: Arc::clone(core),
        },
    );
    if let Some(old) = old {
        crate::ffi::redjs_unprotect(g, old.target);
    }
}

/// Undoes [`bind`]: no more deliveries, and `target` may be collected.
pub(crate) unsafe fn unbind(g: *mut c_void, core: &PortCore) {
    let Some(inbox) = inbox(g) else { return };
    let old = inbox.bound.lock().unwrap().remove(&core.id);
    if let Some(old) = old {
        crate::ffi::redjs_unprotect(g, old.target);
    }
}

/// Starts delivering `core`'s messages to the target it is bound to.
pub(crate) fn enable(core: &PortCore) {
    core.enable();
}

/// `postMessage(message, transfer | options)` through `core`: serialize (with the transfer), then
/// queue at the entangled port. A value that cannot be cloned throws and sends nothing.
/// `source` is the MessagePort being posted from (it may not be in its own transfer list), or
/// `UNDEF`.
pub(crate) unsafe fn post_message(
    g: *mut c_void,
    core: Option<&Arc<PortCore>>,
    source: u64,
    cf: *mut c_void,
    what: &str,
) -> u64 {
    if cf_argc(cf) < 1 {
        return throw_type_error(
            g,
            &format!("{what}: 1 argument required, but only 0 present."),
        );
    }
    let (transfer, keep) = match serialize::transfer_argument(g, cf_arg(cf, 1), what) {
        Ok(t) => t,
        Err(e) => {
            glue::rjs_throw(g, e);
            return UNDEF;
        }
    };
    if is_cell(source) {
        if let Some(i) = transfer.iter().position(|&t| t == source) {
            return super::domexception::throw(
                g,
                "DataCloneError",
                &format!("{what}: Port at index {i} contains the source port."),
            );
        }
    }
    let serialized = serialize::serialize(
        g,
        cf_arg(cf, 0),
        &serialize::Options {
            for_storage: false,
            transfer: &transfer,
        },
    );
    drop(keep);
    match serialized {
        Ok(s) => {
            if let Some(core) = core {
                core.post(s);
            }
            UNDEF
        }
        Err(e) => {
            glue::rjs_throw(g, with_context(g, e, what));
            UNDEF
        }
    }
}

/// A DataCloneError's message with `what` in front, as browsers word it.
unsafe fn with_context(g: *mut c_void, e: u64, what: &str) -> u64 {
    match super::domexception::parts(g, e) {
        Some(p) if p.name == "DataCloneError" => {
            super::domexception::create(g, "DataCloneError", &format!("{what}: {}", p.message))
        }
        _ => e,
    }
}

// ---------------------------------------------------------------------------
// MessagePort / MessageChannel
// ---------------------------------------------------------------------------

struct PortHandle {
    /// `None` once transferred away.
    core: Option<Arc<PortCore>>,
}

struct Classes {
    port_class: crate::capi::JSClassRef,
    port: Class,
    s_ports: *mut c_void,
    s_handlers: *mut c_void,
}

unsafe impl Send for Classes {}
unsafe impl Sync for Classes {}

fn registry() -> &'static Mutex<HashMap<usize, &'static Classes>> {
    static R: OnceLock<Mutex<HashMap<usize, &'static Classes>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn classes(g: *mut c_void) -> Option<&'static Classes> {
    registry().lock().unwrap().get(&(g as usize)).copied()
}

/// The context is gone: its tasks are dropped unrun and its ports disentangled.
pub(crate) fn forget(gone: crate::context::Gone) {
    registry().lock().unwrap().remove(&gone.key);
    let inbox = inboxes().lock().unwrap().remove(&gone.id.0);
    if let Some(inbox) = inbox {
        let bound: Vec<Bound> = inbox
            .bound
            .lock()
            .unwrap()
            .drain()
            .map(|(_, b)| b)
            .collect();
        for b in &bound {
            b.core.close();
        }
        let tasks = core::mem::take(&mut *inbox.tasks.lock().unwrap());
        drop(tasks);
    }
}

unsafe fn handle<'a>(g: *mut c_void, v: u64) -> Option<&'a mut PortHandle> {
    host_data::<PortHandle>(g, classes(g)?.port_class, v)
}

/// `Some(attached)` for a MessagePort of `g`.
pub(crate) unsafe fn port_state(g: *mut c_void, v: u64) -> Option<bool> {
    handle(g, v).map(|h| h.core.is_some())
}

pub(crate) unsafe fn is_port(g: *mut c_void, v: u64) -> bool {
    handle(g, v).is_some()
}

/// Detaches the MessagePort `v` for a transfer; its core, owned by nobody until adopted.
pub(crate) unsafe fn take_port(g: *mut c_void, v: u64) -> Option<Arc<PortCore>> {
    let core = handle(g, v)?.core.take()?;
    unbind(g, &core);
    core.set_owner(None);
    Some(core)
}

/// A MessagePort of `g` over a transferred core; it delivers once started.
pub(crate) unsafe fn adopt_port(g: *mut c_void, core: Arc<PortCore>) -> u64 {
    let Some(c) = classes(g) else { return UNDEF };
    core.set_owner(crate::context::id_of(g));
    new_port(g, c, core)
}

unsafe fn new_port(g: *mut c_void, c: &Classes, core: Arc<PortCore>) -> u64 {
    host_create(
        g,
        c.port_class,
        c.port.proto,
        PortHandle { core: Some(core) },
    )
}

unsafe fn start(g: *mut c_void, this: u64) {
    let Some(core) = handle(g, this).and_then(|h| h.core.clone()) else {
        return;
    };
    let bound = inbox(g).is_some_and(|i| i.bound.lock().unwrap().contains_key(&core.id));
    if !bound && !core.lock().closed {
        bind(g, this, &core);
    }
    enable(&core);
}

#[crate::host_fn]
unsafe fn port_post_message(g: *mut c_void, cf: *mut c_void) -> u64 {
    let this = cf_this(cf);
    let Some(h) = handle(g, this) else {
        return throw_type_error(g, "Illegal invocation");
    };
    let core = h.core.clone();
    post_message(
        g,
        core.as_ref(),
        this,
        cf,
        "Failed to execute 'postMessage' on 'MessagePort'",
    )
}

#[crate::host_fn]
unsafe fn port_start(g: *mut c_void, cf: *mut c_void) -> u64 {
    let this = cf_this(cf);
    if handle(g, this).is_none() {
        return throw_type_error(g, "Illegal invocation");
    }
    start(g, this);
    UNDEF
}

#[crate::host_fn]
unsafe fn port_close(g: *mut c_void, cf: *mut c_void) -> u64 {
    let this = cf_this(cf);
    let Some(h) = handle(g, this) else {
        return throw_type_error(g, "Illegal invocation");
    };
    if let Some(core) = h.core.clone() {
        core.close();
        unbind(g, &core);
    }
    UNDEF
}

/// The private bag an object keeps its `on*` handlers in.
unsafe fn handler_bag(g: *mut c_void, this: u64, create: bool) -> u64 {
    let Some(c) = classes(g) else { return UNDEF };
    let bag = get_a(g, this, c.s_handlers);
    if is_cell(bag) || !create {
        return bag;
    }
    let fresh = new_object(g, UNDEF);
    glue::rjs_define(g, this, c.s_handlers, fresh, 0);
    fresh
}

/// The `on<name>` event handler attribute of `this`, `null` when unset.
pub(crate) unsafe fn handler_get(g: *mut c_void, this: u64, name: &str) -> u64 {
    let bag = handler_bag(g, this, false);
    let v = if is_cell(bag) {
        get(g, bag, name)
    } else {
        NULL
    };
    if is_cell(v) {
        v
    } else {
        NULL
    }
}

/// Sets the `on<name>` event handler attribute of `this` (anything but an object is `null`).
pub(crate) unsafe fn handler_set(g: *mut c_void, this: u64, name: &str, v: u64) {
    let bag = handler_bag(g, this, true);
    if is_cell(bag) {
        let v = if is_cell(v) && glue::rjs_kind(g, v) >= 8 {
            v
        } else {
            NULL
        };
        define(g, bag, name, v, 0);
    }
}

#[crate::host_fn]
unsafe fn port_get_onmessage(g: *mut c_void, cf: *mut c_void) -> u64 {
    handler_get(g, cf_this(cf), "onmessage")
}

#[crate::host_fn]
unsafe fn port_set_onmessage(g: *mut c_void, cf: *mut c_void) -> u64 {
    let this = cf_this(cf);
    if handle(g, this).is_none() {
        return throw_type_error(g, "Illegal invocation");
    }
    handler_set(g, this, "onmessage", cf_arg(cf, 0));
    // HTML: setting `onmessage` starts the port.
    start(g, this);
    UNDEF
}

#[crate::host_fn]
unsafe fn port_get_onmessageerror(g: *mut c_void, cf: *mut c_void) -> u64 {
    handler_get(g, cf_this(cf), "onmessageerror")
}

#[crate::host_fn]
unsafe fn port_set_onmessageerror(g: *mut c_void, cf: *mut c_void) -> u64 {
    handler_set(g, cf_this(cf), "onmessageerror", cf_arg(cf, 0));
    UNDEF
}

#[crate::host_fn]
unsafe fn channel_construct(g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(c) = classes(g) else {
        return throw_type_error(g, "MessageChannel is not installed in this context");
    };
    let id = crate::context::id_of(g);
    let (a, b) = PortCore::pair();
    a.set_owner(id);
    b.set_owner(id);
    let ports = new_array(g);
    set_i(g, ports, 0, new_port(g, c, a));
    set_i(g, ports, 1, new_port(g, c, b));
    let proto = get(
        g,
        get(g, state(g).global_proxy, "MessageChannel"),
        "prototype",
    );
    let obj = ordinary_create(g, cf_new_target(cf), proto);
    glue::rjs_define(g, obj, c.s_ports, ports, 0);
    obj
}

unsafe fn channel_port(g: *mut c_void, cf: *mut c_void, i: u32) -> u64 {
    let Some(c) = classes(g) else { return UNDEF };
    let ports = get_a(g, cf_this(cf), c.s_ports);
    if !is_cell(ports) {
        return throw_type_error(g, "Illegal invocation");
    }
    get_i(g, ports, i)
}

#[crate::host_fn]
unsafe fn channel_port1(g: *mut c_void, cf: *mut c_void) -> u64 {
    channel_port(g, cf, 0)
}

#[crate::host_fn]
unsafe fn channel_port2(g: *mut c_void, cf: *mut c_void) -> u64 {
    channel_port(g, cf, 1)
}

/// `MessagePort` and `MessageChannel`, and this context's inbox. After `events` and `serialize`.
pub unsafe fn install(g: *mut c_void, event_target_proto: u64) {
    let id = crate::context::ensure(g);
    inboxes().lock().unwrap().entry(id.0).or_insert_with(|| {
        Arc::new(Inbox {
            id,
            tasks: Mutex::new(VecDeque::new()),
            queued: AtomicUsize::new(0),
            stopped: AtomicBool::new(false),
            bound: Mutex::new(HashMap::new()),
        })
    });
    crate::web::register_pump_source(crate::web::PumpSource {
        // Queued work keeps the pump delivering, within its budget: a MessageChannel-driven
        // task loop runs as fast as a browser's, not one hop per frame.
        inflight: src_ready,
        ready: src_ready,
        drain: src_drain,
    });

    let port_class = make_host_class::<PortHandle>("MessagePort");
    let port = define_class(
        g,
        &ClassSpec {
            name: "MessagePort",
            arity: 0,
            construct: None,
            parent_proto: event_target_proto,
            methods: &[
                ("postMessage", 1, port_post_message),
                ("start", 0, port_start),
                ("close", 0, port_close),
            ],
            getters: &[],
            accessors: &[
                ("onmessage", port_get_onmessage, port_set_onmessage),
                (
                    "onmessageerror",
                    port_get_onmessageerror,
                    port_set_onmessageerror,
                ),
            ],
        },
    );
    define_class(
        g,
        &ClassSpec {
            name: "MessageChannel",
            arity: 0,
            construct: Some(channel_construct),
            parent_proto: 0,
            methods: &[],
            getters: &[("port1", channel_port1), ("port2", channel_port2)],
            accessors: &[],
        },
    );
    let classes: &'static Classes = Box::leak(Box::new(Classes {
        port_class,
        port,
        s_ports: atom_priv(g, "redjs#channelPorts"),
        s_handlers: atom_priv(g, "redjs#messagingHandlers"),
    }));
    registry().lock().unwrap().insert(g as usize, classes);
}

#[cfg(test)]
pub(crate) mod tests;
