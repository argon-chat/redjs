//! Compute-only globals for a dedicated isolate VM.

pub mod network;
use super::util::*;
use crate::backend::{request_gc, GcDelivery, GcMode};
#[cfg(feature = "workers")]
use crate::glue;
use core::ffi::c_void;
use network::NetworkPolicy;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub type ErrorHandler = unsafe fn(*mut c_void, u64);
thread_local! {
    static ERRORS: RefCell<HashMap<usize, ErrorHandler>> = RefCell::new(HashMap::new());
    static POLICIES: RefCell<HashMap<usize, Arc<NetworkPolicy>>> = RefCell::new(HashMap::new());
    static FAILED: RefCell<HashMap<usize, (usize, std::time::Instant)>> = RefCell::new(HashMap::new());
    static BUDGETS: RefCell<HashMap<usize, Arc<dyn ByteBudget>>> = RefCell::new(HashMap::new());
}

/// The bytes an isolate holds outside its JS heap: request, response and message bodies, Blobs.
pub trait ByteBudget: Send + Sync {
    /// `false` when the bytes do not fit; the owner then ends the isolate.
    fn reserve(&self, bytes: usize) -> bool;
    fn release(&self, bytes: usize);
    /// Total held bytes for deciding whether a failed response retry can collect again.
    fn held_bytes(&self) -> usize {
        0
    }
    /// How many more bytes fit.
    fn free_bytes(&self) -> usize {
        usize::MAX
    }
    /// A recoverable reservation for optional buffering or a fallible storage write.
    fn try_reserve(&self, bytes: usize) -> bool {
        self.reserve(bytes)
    }
    /// Whether this isolate can still access scoped storage.
    fn storage_active(&self) -> bool {
        true
    }
}

/// Live resource charges for a context without an isolate quota.
#[derive(Default)]
pub struct ResourceBytes(AtomicUsize);

impl ByteBudget for ResourceBytes {
    fn reserve(&self, bytes: usize) -> bool {
        self.0.fetch_add(bytes, Ordering::Relaxed);
        true
    }

    fn release(&self, bytes: usize) {
        self.0.fetch_sub(bytes, Ordering::Relaxed);
    }

    fn held_bytes(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

/// Track body, Blob and other resource charges until their last owner drops them.
///
/// # Safety
/// The caller owns a fresh context on this thread and will release it through redjs.
pub unsafe fn track_resources(g: *mut c_void) -> Result<Arc<ResourceBytes>, &'static str> {
    crate::context::ensure(g);
    BUDGETS.with(|budgets| {
        let mut budgets = budgets.borrow_mut();
        let std::collections::hash_map::Entry::Vacant(slot) = budgets.entry(g as usize) else {
            return Err("The context already has a byte budget");
        };
        let counter = Arc::new(ResourceBytes::default());
        slot.insert(counter.clone());
        Ok(counter)
    })
}

/// What responses leave free: a message that does not fit ends the isolate.
const SPARE: usize = 256 << 10;

/// Bytes held against a budget, given back when dropped.
pub(crate) struct Charge {
    budget: Arc<dyn ByteBudget>,
    response: Option<crate::context::ContextId>,
    bytes: AtomicUsize,
}

impl Charge {
    #[cfg(feature = "storages")]
    pub(crate) fn storage_active(&self) -> bool {
        self.budget.storage_active()
    }

    pub(crate) fn child(&self) -> Arc<Self> {
        Arc::new(Self {
            budget: self.budget.clone(),
            response: self.response,
            bytes: AtomicUsize::new(0),
        })
    }
    pub(crate) fn grow(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        if !self.budget.reserve(bytes) {
            return false;
        }
        self.bytes.fetch_add(bytes, Ordering::AcqRel);
        true
    }

    pub(crate) fn try_resize(&self, size: usize) -> bool {
        let held = self.bytes.load(Ordering::Acquire);
        if size <= held {
            self.shrink(held - size);
            return true;
        }
        self.try_add(size - held)
    }

    /// [`Self::try_resize`] by a difference, for a charge other threads shrink meanwhile.
    pub(crate) fn try_add(&self, bytes: usize) -> bool {
        let spared =
            self.response.is_none() || self.budget.free_bytes() >= bytes.saturating_add(SPARE);
        if !spared || !self.budget.try_reserve(bytes) {
            return false;
        }
        self.bytes.fetch_add(bytes, Ordering::AcqRel);
        true
    }

    /// [`Self::resize`] by a difference.
    pub(crate) fn add(&self, bytes: usize) -> std::io::Result<()> {
        let held = self.bytes.load(Ordering::Acquire);
        if self.try_add(bytes)
            || self
                .response
                .is_some_and(|owner| self.retry(owner, held, held + bytes))
        {
            return Ok(());
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            OVER_BUDGET,
        ))
    }

    #[cfg(feature = "storages")]
    pub(crate) fn limit(&self, max: usize) {
        self.shrink(self.bytes.load(Ordering::Acquire).saturating_sub(max));
    }
    pub(crate) fn shrink(&self, bytes: usize) {
        let taken = self
            .bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                Some(held - bytes.min(held))
            })
            .map_or(0, |held| bytes.min(held));
        if taken > 0 {
            self.budget.release(taken);
        }
    }

    pub(crate) fn resize(&self, size: usize) -> std::io::Result<()> {
        let held = self.bytes.load(Ordering::Acquire);
        if let Some(owner) = self.response {
            if self.try_resize(size) || self.retry(owner, held, size) {
                return Ok(());
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                OVER_BUDGET,
            ));
        }
        if size > held && !self.grow(size - held) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                OVER_BUDGET,
            ));
        }
        if size < held {
            self.shrink(held - size);
        }
        Ok(())
    }
}

pub(crate) fn response_charge(g: *mut c_void) -> Option<Arc<Charge>> {
    let mut charge = charge(g)?;
    Arc::get_mut(&mut charge)?.response = Some(crate::context::id_of(g)?);
    Some(charge)
}

#[cfg(test)]
thread_local! { static FORCED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(feature = "workers")]
impl Charge {
    fn retry(&self, owner: crate::context::ContextId, held: usize, size: usize) -> bool {
        use std::time::{Duration, Instant};
        // Every realm on the app thread shares a heap and a collection cooldown.
        thread_local! { static NEXT: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) }; }
        let bytes = size - held;
        for attempt in 0..2 {
            let reservation = self.child();
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let queued = super::messaging::run_on(owner, move |g| {
                let reserve = || reservation.try_resize(bytes);
                if !reserve() {
                    let key = g as usize;
                    // This response will be dropped on rejection. Its partially buffered
                    // bytes must not count as a release that permits another collection.
                    let used = || reservation.budget.held_bytes().saturating_sub(held);
                    let blocked = FAILED.with(|failed| {
                        failed.borrow().get(&key).is_some_and(|(floor, at)| {
                            at.elapsed() < Duration::from_secs(5) && used() >= *floor
                        })
                    });
                    if blocked {
                        return;
                    }
                    if let Some(delay) = NEXT
                        .get()
                        .and_then(|next| next.checked_duration_since(Instant::now()))
                    {
                        let _ = tx.send(Err(delay));
                        return;
                    }
                    #[cfg(test)]
                    FORCED.with(|n| n.set(n.get() + 1));
                    // SAFETY: this task runs on the live context's own thread.
                    let delivery = unsafe { request_gc(g, GcMode::Full) };
                    let fits = delivery == GcDelivery::Synchronous && reserve();
                    let now = Instant::now();
                    #[cfg(not(feature = "no-jsc"))]
                    let cooldown = if !fits && crate::realm::is_realm(g) {
                        1000
                    } else {
                        25
                    };
                    #[cfg(feature = "no-jsc")]
                    let cooldown = 25;
                    NEXT.set(Some(now + Duration::from_millis(cooldown)));
                    FAILED.with(|failed| {
                        let mut failed = failed.borrow_mut();
                        if fits {
                            failed.remove(&key);
                        } else {
                            failed.insert(key, (used(), now));
                        }
                    });
                    if !fits {
                        return;
                    }
                }
                // Dropping an unanswered or late reply releases its reservation.
                let _ = tx.send(Ok(reservation));
            });
            if !queued {
                return false;
            }
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(reserved)) => {
                    self.bytes
                        .fetch_add(reserved.bytes.swap(0, Ordering::AcqRel), Ordering::AcqRel);
                    return true;
                }
                // Only the blocking body reader waits. The owner must keep pumping.
                Ok(Err(delay)) if attempt == 0 && delay <= Duration::from_millis(25) => {
                    std::thread::sleep(delay)
                }
                _ => return false,
            }
        }
        false
    }
}

#[cfg(not(feature = "workers"))]
impl Charge {
    fn retry(&self, _: crate::context::ContextId, _: usize, _: usize) -> bool {
        false
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let held = *self.bytes.get_mut();
        if held > 0 {
            self.budget.release(held);
        }
    }
}

pub(crate) const OVER_BUDGET: &str =
    "The isolate holds more data than its byte budget allows; release Blobs, bodies and messages it no longer needs";

/// An empty charge against the budget of `g`'s isolate; `None` outside an isolate.
pub(crate) fn charge(g: *mut c_void) -> Option<Arc<Charge>> {
    BUDGETS.with(|b| {
        b.borrow().get(&(g as usize)).map(|budget| {
            Arc::new(Charge {
                budget: budget.clone(),
                response: None,
                bytes: AtomicUsize::new(0),
            })
        })
    })
}

/// `bytes` held for `g`'s isolate. `Ok(None)` outside an isolate, `Err` when they do not fit.
pub(crate) fn charged(g: *mut c_void, bytes: usize) -> Result<Option<Arc<Charge>>, ()> {
    match charge(g) {
        Some(c) if !c.grow(bytes) => Err(()),
        other => Ok(other),
    }
}

/// Retry after synchronous GC. A deferred collection or failed retry starts a one-second cooldown.
pub(crate) fn collected<T, E>(
    g: *mut c_void,
    error: E,
    retry: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    retry_after_gc(
        error,
        || {
            // SAFETY: called by a host function of `g`.
            unsafe { request_gc(g, GcMode::Full) }
        },
        retry,
    )
}

fn retry_after_gc<T, E>(
    error: E,
    collect: impl FnOnce() -> GcDelivery,
    retry: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    use std::time::{Duration, Instant};
    thread_local! { static VAIN: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) }; }
    if VAIN
        .get()
        .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
    {
        return Err(error);
    }
    let result = match collect() {
        GcDelivery::Synchronous => retry(),
        GcDelivery::Deferred => Err(error),
    };
    VAIN.set(result.is_err().then(Instant::now));
    result
}

pub(crate) unsafe fn report(g: *mut c_void, error: u64) -> bool {
    if let Some(handler) = ERRORS.with(|errors| errors.borrow().get(&(g as usize)).copied()) {
        handler(g, error);
        return true;
    }
    false
}

pub(crate) fn network_policy(g: *mut c_void) -> Option<Arc<NetworkPolicy>> {
    POLICIES.with(|p| p.borrow().get(&(g as usize)).cloned())
}

pub(crate) fn forget(gone: crate::context::Gone) {
    if let Some(policy) = POLICIES.with(|p| p.borrow_mut().remove(&gone.key)) {
        policy.close();
    }
    FAILED.with(|f| f.borrow_mut().remove(&gone.key));
    BUDGETS.with(|b| b.borrow_mut().remove(&gone.key));
    ERRORS.with(|errors| errors.borrow_mut().remove(&gone.key));
}

/// What an isolate's scope gets beyond the compute-only globals.
pub struct Io<'a> {
    pub network: Option<&'a Arc<NetworkPolicy>>,
    /// `Blob`, `File` and the streams, for granted modules that take or return them.
    pub streams: bool,
    /// Where the bodies and Blobs the isolate holds are counted.
    pub budget: Arc<dyn ByteBudget>,
}

pub struct ScopeSpec<'a> {
    pub name: &'a str,
    pub wasm: bool,
    pub print: HostFn,
    pub post_message: HostFn,
    pub close: HostFn,
    pub on_error: Option<ErrorHandler>,
}

#[cfg(feature = "workers")]
const SUPPRESSED: &[&str] = &["SharedArrayBuffer", "ShadowRealm", "$vm"];

#[cfg(feature = "workers")]
/// Installs the compute scope on a fresh context. Failure requires discarding the context.
///
/// # Safety
/// The caller owns the VM and has evaluated no source or installed any other scope in it.
pub unsafe fn install_isolate(g: *mut c_void, spec: &ScopeSpec<'_>) -> Result<(), &'static str> {
    install(g, spec, None, super::crypto::Registry::default())
}

#[cfg(feature = "workers")]
/// [`install_isolate`] plus the I/O classes `io` grants.
///
/// # Safety
/// The caller owns the VM and has evaluated no source or installed any other scope in it.
pub unsafe fn install_with_grants(
    g: *mut c_void,
    spec: &ScopeSpec<'_>,
    io: &Io<'_>,
) -> Result<(), &'static str> {
    install(g, spec, Some(io), super::crypto::Registry::default())
}

#[cfg(feature = "workers")]
/// Installs the granted isolate scope with the host's Web Crypto algorithms.
///
/// # Safety
/// The caller owns a fresh VM, as for [`install_with_grants`].
pub unsafe fn install_with_crypto(
    g: *mut c_void,
    spec: &ScopeSpec<'_>,
    io: &Io<'_>,
    registry: super::crypto::Registry,
) -> Result<(), &'static str> {
    install(g, spec, Some(io), registry)
}

#[cfg(feature = "workers")]
unsafe fn install(
    g: *mut c_void,
    spec: &ScopeSpec<'_>,
    io: Option<&Io<'_>>,
    registry: super::crypto::Registry,
) -> Result<(), &'static str> {
    let network = io.and_then(|io| io.network);
    let streams = io.is_some_and(|io| io.streams);
    if has_state(g) || crate::web::has_scheduler(g) {
        return Err("The isolate requires a fresh VM");
    }
    if network.is_some_and(|p| !p.claim()) {
        return Err("Another isolate already has this network policy; make one for each isolate");
    }
    let global = glue::rjs_global(g);
    for &name in SUPPRESSED
        .iter()
        .chain((!spec.wasm).then_some(&"WebAssembly"))
    {
        let key = atom(g, name);
        let removed = glue::rjs_delete(g, global, key) == 1 && glue::rjs_has(g, global, key) == 0;
        glue::rjs_atom_free(g, key);
        if !removed {
            return Err(name);
        }
    }
    if glue::rjs_hide_shared_buffer_constructor(g) != 0 {
        return Err("SharedArrayBuffer.prototype.constructor");
    }
    crate::web::start_time_origin(g);
    if crate::web::install_scheduler(g, true) != 0 {
        return Err("The isolate timer functions could not be installed");
    }
    super::initial_state(g);
    if let Some(io) = io {
        BUDGETS.with(|b| b.borrow_mut().insert(g as usize, io.budget.clone()));
    }
    let (event, custom, target) = super::events::install_profile(g, true);
    let target_proto = target.proto;
    if !network.is_some_and(|p| p.has_websocket()) {
        super::websocket::install_message_event(g, event.proto, false);
    }
    update_state(g, |st| {
        st.event = event;
        st.custom_event = custom;
        st.event_target = target;
    });
    super::domexception::install_profile(g, true);
    super::textcodec::install(g);
    let (url_class, url, usp_class, usp, iter_class, iterator) =
        super::url::install_profile(g, false);
    update_state(g, |st| {
        st.url_class = url_class;
        st.url = url;
        st.usp_class = usp_class;
        st.usp = usp;
        st.usp_iter_class = iter_class;
        st.usp_iter_proto = iterator;
    });
    super::crypto::install_registry(g, true, registry);
    super::abort::install(g, target_proto);
    super::platform::install_base64(g);
    if streams || network.is_some_and(|p| p.has_fetch() || p.has_websocket()) {
        let (blob_class, blob) = super::blob::install(g);
        update_state(g, |st| {
            st.blob_class = blob_class;
            st.blob = blob;
        });
        super::file::install(g);
        super::streams::install(g);
        super::compression::install(g);
        super::streams::install_surface(g);
        super::blob::install_stream(g);
    }
    if let Some(policy) = network {
        POLICIES.with(|p| p.borrow_mut().insert(g as usize, policy.clone()));
        if policy.has_fetch() {
            super::formdata::install(g);
            let (response_class, response) = super::fetch::install(g);
            update_state(g, |st| {
                st.response_class = response_class;
                st.response = response;
            });
        }
        if policy.has_websocket() {
            super::websocket::install(g, event.proto, target_proto);
        }
    }
    super::serialize::install(g);
    super::messaging::install_inbox(g);

    glue::rjs_global_reset_prototype(g, target_proto);
    let proxy = glue::rjs_global_this(g);
    if proxy != with_state(g, |s| s.global_proxy) {
        crate::ffi::redjs_protect(g, proxy);
        crate::ffi::redjs_unprotect(g, with_state(g, |s| s.global_proxy));
        update_state(g, |st| {
            st.global_proxy = proxy;
        });
        define(g, global, "globalThis", proxy, 2);
    }
    define(g, global, "self", with_state(g, |s| s.global_proxy), 2);
    define(g, global, "name", js_string(g, spec.name), 1 | 2 | 4);
    define(g, global, "onmessage", NULL, 0);
    for (name, arity, function) in [
        ("postMessage", 1, spec.post_message),
        ("close", 0, spec.close),
    ] {
        define(g, global, name, make_fn(g, name, arity, function), 2);
    }
    super::bootstrap::install_console(g, Some(spec.print))
        .map_err(|_| "The isolate console could not be installed")?;
    if let Some(handler) = spec.on_error {
        ERRORS.with(|errors| errors.borrow_mut().insert(g as usize, handler));
    }
    Ok(())
}

#[cfg(all(test, feature = "workers"))]
mod tests {
    use super::*;
    use crate::api::Context;
    use crate::webapi::testing::{ok, s};

    #[crate::host_fn]
    unsafe fn noop(_g: *mut c_void, _cf: *mut c_void) -> u64 {
        UNDEF
    }

    const NAMES: &str = concat!(
        "AbortController AbortSignal AggregateError Array ArrayBuffer AsyncDisposableStack Atomics ",
        "BigInt BigInt64Array BigUint64Array Boolean DOMException DataView Date DisposableStack Error ",
        "EvalError Event EventTarget FinalizationRegistry Float16Array Float32Array Float64Array Function ",
        "Infinity Int16Array Int32Array Int8Array Intl Iterator JSON Map Math NaN Number Object Promise ",
        "Proxy RangeError ReferenceError Reflect RegExp Set String SuppressedError Symbol SyntaxError ",
        "Temporal TextDecoder TextEncoder TypeError URIError URL URLSearchParams Uint16Array Uint32Array ",
        "Uint8Array Uint8ClampedArray WeakMap WeakRef WeakSet atob btoa clearInterval ",
        "clearTimeout close console crypto decodeURI decodeURIComponent encodeURI encodeURIComponent ",
        "escape eval globalThis isFinite isNaN name onmessage parseFloat parseInt performance ",
        "postMessage queueMicrotask self setInterval setTimeout structuredClone undefined unescape",
    );

    fn spec(wasm: bool) -> ScopeSpec<'static> {
        ScopeSpec {
            name: "test",
            wasm,
            print: noop,
            post_message: noop,
            close: noop,
            on_error: None,
        }
    }

    #[test]
    fn error_handlers_belong_to_each_context_and_leave_no_pending_exception() {
        unsafe fn throws(g: *mut c_void, _: u64) {
            define(g, crate::glue::rjs_global(g), "reported", TRUE, 0);
            throw_type_error(g, "from the handler");
        }
        let first = Context::new();
        let other = Context::new();
        unsafe {
            install_isolate(
                first.raw(),
                &ScopeSpec {
                    on_error: Some(throws),
                    ..spec(false)
                },
            )
            .unwrap();
            install_isolate(other.raw(), &spec(false)).unwrap();
            assert!(!report(other.raw(), UNDEF));
            crate::agent::destroy(other.raw(), None).unwrap();
            first.eval("Promise.reject('from the guest')").unwrap();
            first.drain_microtasks();
            assert_eq!(glue::rjs_exception_pending(first.raw(), &mut 0), 0);
            ok(&first, "globalThis.reported === true");
            crate::agent::destroy(first.raw(), None).unwrap();
        }
    }

    #[test]
    fn compute_scope() {
        for wasm in [false, true] {
            let context = Context::new();
            let has_wasm = !context.global_get("WebAssembly").unwrap().is_undefined();
            unsafe { install_isolate(context.raw(), &spec(wasm)).unwrap() };
            let mut expected = NAMES.split_whitespace().collect::<Vec<_>>();
            if wasm && has_wasm {
                expected.push("WebAssembly");
                expected.sort_unstable();
                ok(&context, "Object.getPrototypeOf(new WebAssembly.Memory({initial:1, maximum:1, shared:true}).buffer).constructor === Object");
            }
            assert_eq!(
                s(
                    &context,
                    "Object.getOwnPropertyNames(globalThis).sort().join(' ')"
                ),
                expected.join(" ")
            );
            #[cfg(feature = "webcrypto")]
            {
                s(
                    &context,
                    r#"crypto.subtle.generateKey({name:"AES-GCM",length:128},false,["encrypt"]).then(key=>globalThis.localKey=key);0"#,
                );
                context.drain_microtasks();
                ok(
                    &context,
                    "localKey.algorithm.name === 'AES-GCM' && !localKey.extractable",
                );
            }
            ok(&context, "self === globalThis && name === 'test' && !('SharedArrayBuffer' in self) && typeof fetch === 'undefined' && Number.isInteger(performance.now())");
            ok(&context, "structuredClone({v: new Uint8Array([5])}).v[0] === 5 && new URL('https://example.org').hostname === 'example.org' && typeof URL.revokeObjectURL === 'undefined'");
            unsafe { crate::agent::destroy(context.raw(), None).unwrap() };
        }
    }

    #[derive(Default)]
    struct Counted {
        stopped: std::sync::atomic::AtomicBool,
        limit: usize,
        held: AtomicUsize,
    }

    impl ByteBudget for Counted {
        fn held_bytes(&self) -> usize {
            self.held.load(Ordering::Acquire)
        }
        fn reserve(&self, bytes: usize) -> bool {
            self.held
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    n.checked_add(bytes).filter(|&t| t <= self.limit)
                })
                .is_ok()
        }
        fn release(&self, bytes: usize) {
            self.held.fetch_sub(bytes, Ordering::AcqRel);
        }
        fn storage_active(&self) -> bool {
            !self.stopped.load(Ordering::Acquire)
        }
    }

    #[test]
    fn resource_tracking_follows_native_owners_without_an_isolate() {
        let c = Context::new();
        let g = c.raw();
        let counter = unsafe { track_resources(g) }.unwrap();
        assert!(unsafe { track_resources(g) }.is_err());
        let bytes = charged(g, 123).unwrap().unwrap();
        let cancel = super::super::http::Cancel::for_context(g).unwrap();
        assert!(cancel.policy.is_none());
        let body = cancel.charge.as_ref().unwrap().child();
        assert!(body.try_add(456));
        drop(cancel);
        assert_eq!(counter.held_bytes(), 579);
        unsafe { crate::agent::destroy(g, None).unwrap() };
        assert!(charge(g).is_none());
        drop(bytes);
        assert_eq!(counter.held_bytes(), 456);
        std::thread::spawn(move || drop(body)).join().unwrap();
        assert_eq!(counter.held_bytes(), 0);
    }

    #[test]
    fn deferred_gc_does_not_retry_or_request_another_collection_during_cooldown() {
        let requests = std::cell::Cell::new(0);
        let collect = || {
            requests.set(requests.get() + 1);
            GcDelivery::Deferred
        };
        for error in ["first", "second"] {
            let result: Result<(), _> =
                retry_after_gc(error, collect, || panic!("GC still pending"));
            assert_eq!(result, Err(error));
        }
        assert_eq!(requests.get(), 1);
    }

    #[test]
    fn response_pressure_backs_off_until_bytes_are_released() {
        let budget = Arc::new(Counted {
            limit: 4096,
            ..Default::default()
        });
        let c = granted(budget.clone());
        assert!(budget.reserve(4096));
        let before = FORCED.get();
        let requests = |count| {
            let charges: Vec<_> = (0..count)
                .map(|_| response_charge(c.raw()).unwrap())
                .collect();
            let work = std::thread::spawn(move || {
                for charge in charges {
                    assert!(charge.resize(2048).is_err());
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
            });
            while !work.is_finished() {
                unsafe {
                    crate::web::pump(
                        c.raw(),
                        crate::web::PUMP_MICROTASKS | crate::web::PUMP_TIMERS,
                        std::ptr::null_mut(),
                    )
                };
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            work.join().unwrap();
        };
        requests(8);
        assert_eq!(FORCED.get() - before, 1);
        budget.release(1024);
        requests(2);
        assert_eq!(FORCED.get() - before, 2);
        unsafe { crate::agent::destroy(c.raw(), None).unwrap() };
    }

    fn granted(budget: Arc<Counted>) -> Context {
        let policy = NetworkPolicy::new(
            Some(&["https://example.test/*".into()]),
            Some(&["wss://example.test/*".into()]),
        )
        .unwrap();
        let context = Context::new();
        let io = Io {
            network: Some(&policy),
            streams: true,
            budget,
        };
        unsafe { install_with_grants(context.raw(), &spec(false), &io).unwrap() };
        context
    }

    /// Pumps `context` until the async `body` settles.
    fn settle(context: &Context, body: &str) -> String {
        s(
            context,
            &format!("globalThis.out = undefined; (async () => {{ {body} }})().then(v => {{ globalThis.out = String(v); }}, e => {{ globalThis.out = e.name + ': ' + e.message; }}); 0"),
        );
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while s(context, "typeof out") == "undefined" {
            assert!(std::time::Instant::now() < limit, "timed out: {body}");
            unsafe {
                glue::rjs_lock(context.raw());
                crate::web::pump(
                    context.raw(),
                    crate::web::PUMP_MICROTASKS | crate::web::PUMP_TIMERS,
                    std::ptr::null_mut(),
                );
                glue::rjs_unlock(context.raw());
            };
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        s(context, "out")
    }

    /// `/big` is 40 MiB, `/cached` 200 KiB for an hour, `/cut` the same but short. Counts requests.
    fn body_server() -> (u16, Arc<AtomicUsize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(AtomicUsize::new(0));
        let count = served.clone();
        std::thread::spawn(move || {
            for sock in listener.incoming() {
                let (mut sock, count) = (sock.unwrap(), count.clone());
                std::thread::spawn(move || {
                    let mut got = Vec::new();
                    let mut byte = [0u8; 1];
                    while !got.ends_with(b"\r\n\r\n") {
                        if !matches!(sock.read(&mut byte), Ok(1)) {
                            return;
                        }
                        got.push(byte[0]);
                    }
                    count.fetch_add(1, Ordering::AcqRel);
                    let (len, sent) = if got.starts_with(b"GET /big") {
                        (40 << 20, 40 << 20)
                    } else if got.starts_with(b"GET /cut") {
                        (200 << 10, 100 << 10)
                    } else {
                        (200 << 10, 200 << 10)
                    };
                    let head = format!("HTTP/1.1 200 OK\r\nCache-Control: max-age=3600\r\nConnection: close\r\nContent-Length: {len}\r\n\r\n");
                    let _ = sock.write_all(head.as_bytes());
                    let _ = sock.write_all(&vec![b'x'; sent]);
                });
            }
        });
        (port, served)
    }

    #[test]
    fn a_body_counts_against_the_budget_only_while_it_is_unread() {
        let (port, served) = body_server();
        let policy =
            NetworkPolicy::new(Some(&[format!("http://127.0.0.1:{port}/*")]), None).unwrap();
        let dir =
            std::env::temp_dir().join(format!("redjs-isolate-body-{}-{port}", std::process::id()));
        let cache = crate::webapi::http::cache::Cache::open(crate::webapi::http::cache::Config {
            dir: dir.clone(),
            max_bytes: 4 << 20,
            sealer: None,
        })
        .unwrap();
        policy.bind_cache(&cache).unwrap();
        let budget = Arc::new(Counted {
            limit: 3 << 20,
            ..Default::default()
        });
        let c = Context::new();
        let io = Io {
            network: Some(&policy),
            streams: true,
            budget: budget.clone(),
        };
        unsafe { install_with_grants(c.raw(), &spec(false), &io).unwrap() };
        let run = |body: &str| {
            settle(
                &c,
                &body.replace("URL", &format!("http://127.0.0.1:{port}")),
            )
        };

        assert_eq!(
            run("let n = 0; for await (const c of (await fetch('URL/big')).body) n += c.length; return n;"),
            (40 << 20).to_string()
        );
        assert!(
            run("const r = await fetch('URL/big'); return await r.arrayBuffer();")
                .starts_with("QuotaExceededError")
        );
        let read =
            "const r = await fetch('URL/PATH'); return (await r.text().catch(e => e.name)).length;";
        let hits = |path: &str, body: &str| {
            let before = served.load(Ordering::Acquire);
            for _ in 0..2 {
                run(&body.replace("PATH", path));
                cache.usage();
            }
            served.load(Ordering::Acquire) - before
        };
        assert_eq!(
            hits("cached?a", read),
            1,
            "a body that was read whole is stored"
        );
        assert_eq!(
            hits("cached?b", "let n = 0; for await (const c of (await fetch('URL/PATH')).body) n += c.length; return n;"),
            1,
            "and so is one that was read in pieces"
        );
        assert_eq!(hits("cut", read), 2, "an incomplete body is not");
        // More than the isolate may have open, each dropped unread.
        assert_eq!(
            run("for (let i = 0; i < 30; i++) await fetch('URL/big'); return 'ok';"),
            "ok"
        );

        unsafe { crate::agent::destroy(c.raw(), None).unwrap() };
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while budget.held.load(Ordering::Acquire) != 0 {
            assert!(
                std::time::Instant::now() < limit,
                "bytes outlived the isolate"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(cache);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(feature = "storages")]
    #[test]
    fn scoped_storage_charges_only_the_writer_and_releases_on_clear_and_exit() {
        use crate::webapi::storage::{install_scoped, StorageArea};
        let area = Arc::new(StorageArea::default());
        let budgets = [0, 1].map(|_| {
            Arc::new(Counted {
                limit: 1 << 20,
                ..Default::default()
            })
        });
        let [a, b] = budgets.clone().map(granted);
        unsafe {
            install_scoped(a.raw(), Some((area.clone(), 8192)), None).unwrap();
            install_scoped(b.raw(), Some((area.clone(), 8192)), Some(128)).unwrap();
        }
        ok(&a, "typeof sessionStorage === 'undefined'");
        ok(&a, "(localStorage.x='a'.repeat(2048),true)");
        ok(
            &b,
            "Object.keys(localStorage).join() === 'x' && localStorage.getItem('x').length===2048",
        );
        assert!(budgets[0].held.load(Ordering::Acquire) >= 2048);
        assert_eq!(budgets[1].held.load(Ordering::Acquire), 0);
        let full = &budgets[1];
        assert!(full.reserve(full.limit));
        ok(&b,"[localStorage,sessionStorage].every(area=>{try{area.setItem('z','value')}catch(e){return e.name==='QuotaExceededError' && area.getItem('z')===null}return false})");
        ok(&a, "(localStorage.x='b'.repeat(3000),true)");
        ok(&b, "localStorage.x.length===3000");
        assert_eq!(full.held.load(Ordering::Acquire), full.limit);
        full.release(full.limit);
        area.clear().unwrap();
        for budget in &budgets {
            assert_eq!(budget.held.load(Ordering::Acquire), 0);
        }
        ok(&b, "(sessionStorage.x='tmp',localStorage.x='value',true)");
        full.stopped.store(true, Ordering::Release);
        for js in [
            "localStorage.x",
            "sessionStorage.getItem('x')",
            "localStorage.setItem('x','late')",
            "localStorage.clear()",
            "Object.keys(localStorage)",
        ] {
            assert!(b.eval(js).is_err(), "{js}");
        }
        ok(&a, "localStorage.x==='value'");
        area.close();
        assert!(area.clear().is_err());
        assert!(area.delete("x").is_err());
        assert!(area.set("x", "late".into(), 8192).is_err());
        assert_eq!(area.get("x").as_deref(), Some("value"));
        unsafe {
            crate::agent::destroy(a.raw(), None).unwrap();
        }
        assert_eq!(budgets[0].held.load(Ordering::Acquire), 0);
        assert!(budgets[1].held.load(Ordering::Acquire) > 0);
        unsafe {
            crate::agent::destroy(b.raw(), None).unwrap();
        }
        assert_eq!(budgets[1].held.load(Ordering::Acquire), 0);
    }

    #[test]
    fn network_grants_add_only_the_io_classes() {
        let context = granted(Arc::new(Counted::default()));
        let mut expected = NAMES.split_whitespace().collect::<Vec<_>>();
        expected.extend(GRANTED.split_whitespace());
        expected.sort_unstable();
        assert_eq!(
            s(
                &context,
                "Object.getOwnPropertyNames(globalThis).sort().join(' ')"
            ),
            expected.join(" ")
        );
        unsafe { crate::agent::destroy(context.raw(), None).unwrap() };
    }

    const GRANTED: &str = concat!(
        "Blob ByteLengthQueuingStrategy CloseEvent CompressionStream CountQueuingStrategy ",
        "DecompressionStream File FileList FormData Headers MessageEvent ReadableStream ",
        "ReadableStreamDefaultController ReadableStreamDefaultReader RedReadableCore RedWritableCore ",
        "RedZip Request Response TransformStream TransformStreamDefaultController WebSocket ",
        "WritableStream WritableStreamDefaultController WritableStreamDefaultWriter fetch",
    );

    #[test]
    fn blobs_and_bodies_count_against_the_budget_until_the_isolate_ends() {
        let budget = Arc::new(Counted {
            limit: 8192,
            ..Counted::default()
        });
        let context = granted(budget.clone());
        ok(
            &context,
            "globalThis.kept = [new Blob([new Uint8Array(1000)]), new Response(new Uint8Array(1000)), new Request('https://example.test/a', {method: 'POST', body: new Uint8Array(1000)}), new File([new Uint8Array(1000)], 'f')]; true",
        );
        assert!(budget.held.load(Ordering::Acquire) >= 4000);
        for over in [
            "new Blob([new Uint8Array(9000)])",
            "new Response(new Uint8Array(9000))",
            "new File([new Uint8Array(9000)], 'f')",
        ] {
            ok(
                &context,
                &format!("(() => {{ try {{ {over}; return false }} catch (e) {{ return e instanceof RangeError }} }})()"),
            );
        }
        unsafe { crate::agent::destroy(context.raw(), None).unwrap() };
        assert_eq!(budget.held.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_shared_part_keeps_its_charge_and_an_over_budget_clone_throws_range_error() {
        let budget = Arc::new(Counted {
            limit: 4096,
            ..Counted::default()
        });
        let context = granted(budget.clone());
        ok(
            &context,
            "globalThis.full = new Blob([new Uint8Array(4096)]); new Blob([full]).size === 4096 && new File([full], 'f').size === 4096",
        );
        unsafe {
            let g = context.raw();
            let value = context.eval("({ inner: [full] })").unwrap();
            let options = super::super::serialize::Options {
                for_storage: true,
                transfer: &[],
            };
            let stored = super::super::serialize::serialize(g, value.0, &options).unwrap();
            let error = super::super::serialize::deserialize_storage(g, &stored.bytes).unwrap_err();
            define(g, glue::rjs_global(g), "decodeError", error, 0);
        }
        ok(&context, "decodeError instanceof RangeError");
        unsafe { crate::agent::destroy(context.raw(), None).unwrap() };
        assert_eq!(budget.held.load(Ordering::Acquire), 0);
    }

    #[test]
    fn a_network_policy_serves_one_isolate() {
        let policy = NetworkPolicy::new(Some(&["https://example.test/*".into()]), None).unwrap();
        let io = Io {
            network: Some(&policy),
            streams: false,
            budget: Arc::new(Counted::default()),
        };
        let (first, second) = (Context::new(), Context::new());
        unsafe {
            install_with_grants(first.raw(), &spec(false), &io).unwrap();
            assert!(install_with_grants(second.raw(), &spec(false), &io).is_err());
            crate::agent::destroy(first.raw(), None).unwrap();
            crate::agent::destroy(second.raw(), None).unwrap();
        }
    }

    #[test]
    fn a_nonconfigurable_suppressed_name_aborts_install() {
        let c = Context::new();
        c.define(
            c.global(),
            &c.atom("ShadowRealm"),
            crate::api::Value::undefined(),
            4,
        )
        .unwrap();
        unsafe {
            assert_eq!(install_isolate(c.raw(), &spec(false)), Err("ShadowRealm"));
            assert!(!has_state(c.raw()));
            crate::agent::destroy(c.raw(), None).unwrap();
        }
    }
}
