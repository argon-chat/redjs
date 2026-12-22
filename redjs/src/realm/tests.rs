use super::*;
use crate::api::Value;
use crate::module_loader::{self, Fetch, ModuleLoader};
use crate::webapi::isolate::{install_isolate, ScopeSpec};
use crate::webapi::util::{define, TRUE, UNDEF};

struct Loader;

impl ModuleLoader for Loader {
    fn resolve(&self, key: &str, _: &str) -> Result<String, String> {
        Ok(key.into())
    }
    fn fetch(&self, _: &str, _: &str, request: Fetch) {
        request.source("export default 42", "realm:test");
    }
}

#[crate::host_fn]
unsafe fn noop(_g: *mut c_void, _cf: *mut c_void) -> u64 {
    UNDEF
}

unsafe fn reported(g: *mut c_void, _: u64) {
    define(g, glue::rjs_global(g), "reported", TRUE, 0);
}

fn host() -> Context {
    let c = Context::new();
    unsafe { crate::ffi::redjs_web_install(c.raw()) };
    c
}

struct Guest {
    context: RealmContext,
    timed_out: Rc<Cell<u32>>,
}

fn guest(host: &Context, task_ms: Option<u64>) -> Guest {
    let timed_out = Rc::new(Cell::new(0));
    let counter = timed_out.clone();
    let context = module_loader::realm(
        host,
        Rc::new(Loader),
        Options {
            task_time: task_ms.map(Duration::from_millis),
            timed_out: Box::new(move || counter.set(counter.get() + 1)),
        },
    )
    .unwrap();
    let spec = ScopeSpec {
        name: "realm",
        wasm: true,
        print: noop,
        post_message: noop,
        close: noop,
        on_error: Some(reported),
    };
    context
        .turn(|c| unsafe { install_isolate(c.raw(), &spec).unwrap() })
        .unwrap();
    Guest { context, timed_out }
}

impl Guest {
    fn run(&self, src: &str) -> Option<Value> {
        self.context.turn(|c| c.eval(src).ok()).flatten()
    }
    fn number(&self, src: &str) -> Option<f64> {
        self.run(src).and_then(|v| v.as_number())
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        unsafe { close(self.context.raw()) };
    }
}

fn pump(host: &Context) {
    unsafe {
        crate::web::pump(
            host.raw(),
            crate::web::PUMP_TIMERS | crate::web::PUMP_MICROTASKS,
            core::ptr::null_mut(),
        )
    };
}

fn number(c: &Context, src: &str) -> f64 {
    c.eval(src).unwrap().as_number().unwrap()
}

/// The host is usable: script runs and its own microtasks drain.
fn host_runs(host: &Context) {
    assert_eq!(number(host, "6 * 7"), 42.0);
    host.eval("globalThis.after = 0; Promise.resolve().then(() => after = 1)")
        .unwrap();
    host.drain_microtasks();
    assert_eq!(number(host, "after"), 1.0);
}

#[test]
fn nested_turns_share_only_their_own_realm() {
    let host = host();
    let a = guest(&host, Some(1000));
    let b = guest(&host, Some(1000));
    a.context
        .turn(|_| {
            assert_eq!(a.number("40 + 2"), Some(42.0));
            assert!(b.context.turn(|_| panic!("sibling turn ran")).is_none());
        })
        .unwrap();
    assert_eq!(b.number("21 * 2"), Some(42.0));
    assert_eq!(a.timed_out.get() + b.timed_out.get(), 0);
    host_runs(&host);
}

#[test]
fn a_realm_deadline_does_not_cover_host_evaluation() {
    use crate::api::Error::BadArg;

    let host = host();
    let other = Context::new();
    let f = host
        .eval("function mark() { globalThis.entered = true } mark")
        .unwrap();
    let realm = guest(&host, Some(1000));
    realm
        .context
        .turn(|c| {
            assert!(matches!(host.eval("mark()"), Err(BadArg)));
            assert!(matches!(
                host.eval_named_with_bytecode("mark()", "host", None),
                Err(BadArg)
            ));
            assert!(matches!(
                host.eval_module("mark()", "host", None),
                Err(BadArg)
            ));
            assert!(matches!(host.import_module("host"), Err(BadArg)));
            assert!(matches!(host.load_module("host"), Err(BadArg)));
            assert!(matches!(host.call(f, Value::undefined(), &[]), Err(BadArg)));
            assert!(matches!(host.construct(f, &[]), Err(BadArg)));
            assert_eq!(number(c, "40 + 2"), 42.0);
            assert_eq!(number(&other, "6 * 7"), 42.0);
        })
        .unwrap();
    assert_eq!(realm.timed_out.get(), 0);
    assert_eq!(number(&host, "Number('entered' in globalThis)"), 0.0);
    host_runs(&host);
}

#[test]
fn unwind_disarms_the_deadline_and_completes_a_pending_close() {
    let host = host();
    let realm = guest(&host, Some(1000));
    let g = realm.context.raw();
    for closing in [false, true] {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            realm.context.turn(|_| {
                if closing {
                    unsafe { close(g) };
                }
                panic!("task failed");
            })
        }));
        assert!(result.is_err());
        assert!(!in_turn(g));
        assert_eq!(is_realm(g), !closing);
        assert_eq!(realm.number("42"), (!closing).then_some(42.0));
        host_runs(&host);
    }
}

#[test]
fn deadline_expiry_stops_dispatch_before_returning_to_the_host() {
    let host = host();
    let realm = guest(&host, Some(100));
    let out = realm.context.turn(|c| {
        assert!(c.eval("for (;;) {}").is_err());
        unsafe { renew(c.raw()) };
        assert!(crate::web::closed(c.raw()));
        assert!(realm.context.turn(|_| panic!("ran after expiry")).is_none());
        assert_eq!(realm.timed_out.get(), 0);
    });
    assert!(out.is_none());
    assert_eq!(realm.timed_out.get(), 1);
    host_runs(&host);
}

#[test]
fn nested_turn_rechecks_its_renewed_deadline_on_return() {
    let host = host();
    let realm = guest(&host, Some(100));
    let out = realm.context.turn(|_| {
        let nested = realm.context.turn(|c| {
            c.drain_microtasks();
            assert!(c.eval("for (;;) {}").is_err());
        });
        assert!(nested.is_none());
        assert_eq!(realm.timed_out.get(), 0);
    });
    assert!(out.is_none());
    assert_eq!(realm.timed_out.get(), 1);
    host_runs(&host);
}

#[test]
fn an_expired_turn_cannot_start_a_native_task() {
    let host = host();
    let realm = guest(&host, Some(100));
    let out = realm.context.turn(|c| {
        crate::web::schedule_native(c.raw(), 0.0, Box::new(|_| panic!("ran after expiry")));
        assert!(c.eval("for (;;) {}").is_err());
        unsafe { crate::web::pump_realm(c.raw()) };
    });
    assert!(out.is_none());
    assert_eq!(realm.timed_out.get(), 1);
    host_runs(&host);
}

#[test]
fn an_interrupted_drain_skips_hooks_and_rejections() {
    thread_local! {
        static WATCH: Cell<Option<ContextId>> = const { Cell::new(None) };
    }
    unsafe fn hook(g: *mut c_void) {
        if let Some(id) = WATCH.get() {
            assert_ne!(
                crate::context::id_of(g),
                Some(id),
                "hook after interruption"
            );
        }
    }

    let host = host();
    let realm = guest(&host, Some(100));
    realm
        .run("Promise.reject(42); Promise.resolve().then(() => { for (;;) {} })")
        .unwrap();
    crate::web::on_checkpoint(hook);
    WATCH.set(Some(realm.context.id()));
    assert!(realm.context.turn(Context::drain_microtasks).is_none());
    WATCH.set(None);
    assert_eq!(realm.timed_out.get(), 1);
    assert_ne!(
        unsafe { glue::rjs_realm_take_rejections(realm.context.raw()) },
        UNDEF
    );
    host_runs(&host);
}

#[cfg(feature = "indexeddb")]
#[test]
fn an_interrupted_indexeddb_checkpoint_stops_the_batch() {
    use crate::webapi::indexeddb::{self, memory::MemoryBackend, Partition};

    let host = host();
    let partition = Partition::new(Box::new(|| {
        Box::new(MemoryBackend::new(indexeddb::DEFAULT_QUOTA))
    }));
    let realm = guest(&host, Some(150));
    realm
        .context
        .turn(|c| {
            // SAFETY: this turn owns the fresh realm on its VM thread.
            unsafe { indexeddb::install_partition(c.raw(), &partition) }.unwrap();
            c.eval(
                "indexedDB.databases().then(() => {
                    const end = performance.now() + 500;
                    while (performance.now() < end) {}
                });
                indexedDB.databases()",
            )
            .unwrap();
        })
        .unwrap();
    // The server processes this query after both requests, before the host pumps.
    partition.usage().unwrap();
    let inbox = indexeddb::server::register_inbox(realm.context.id());
    assert_eq!(inbox.len(), 2);
    pump(&host);
    assert_eq!(realm.timed_out.get(), 1);
    assert_eq!(inbox.len(), 1);
    host_runs(&host);
}

#[test]
fn a_panicking_checkpoint_hook_does_not_block_the_next_drain() {
    thread_local! {
        static PANIC_FOR: Cell<Option<ContextId>> = const { Cell::new(None) };
    }
    unsafe fn hook(g: *mut c_void) {
        if PANIC_FOR
            .get()
            .is_some_and(|id| crate::context::id_of(g) == Some(id))
        {
            PANIC_FOR.set(None);
            panic!("checkpoint hook");
        }
    }

    let host = host();
    let realm = guest(&host, Some(1000));
    crate::web::on_checkpoint(hook);
    PANIC_FOR.set(Some(realm.context.id()));
    crate::web::set_thread_pump_budget_us(Some(1234));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        realm
            .context
            .turn(|c| unsafe { crate::web::pump_realm(c.raw()) })
    }));
    let restored = crate::web::pump_budget_us();
    crate::web::set_thread_pump_budget_us(None);
    assert!(result.is_err());
    assert_eq!(restored, 1234);
    realm
        .run("globalThis.done = 0; Promise.resolve().then(() => done++)")
        .unwrap();
    realm.context.turn(Context::drain_microtasks).unwrap();
    assert_eq!(realm.number("done"), Some(1.0));
}

#[test]
fn a_panicking_loader_drop_does_not_interrupt_realm_teardown() {
    struct PanickingLoader;
    impl ModuleLoader for PanickingLoader {
        fn resolve(&self, _: &str, _: &str) -> Result<String, String> {
            unreachable!()
        }
        fn fetch(&self, _: &str, _: &str, _: Fetch) {
            unreachable!()
        }
    }
    impl Drop for PanickingLoader {
        fn drop(&mut self) {
            panic!("loader drop");
        }
    }

    let host = host();
    let realm = module_loader::realm(
        &host,
        Rc::new(PanickingLoader),
        Options {
            task_time: None,
            timed_out: Box::new(|| unreachable!()),
        },
    )
    .unwrap();
    let g = realm.raw();
    crate::web::schedule_native(g, 0.0, Box::new(|_| {}));
    unsafe { close(g) };
    assert!(!crate::web::has_scheduler(g));
    assert!(!is_realm(g));
    host_runs(&host);
}

#[test]
fn deferred_tasks_each_get_a_checkpoint_and_a_fresh_deadline() {
    let host = host();
    let realm = guest(&host, Some(250));
    realm
        .run(
            "globalThis.seen = new Set(); globalThis.drained = 0; globalThis.missed = 0;
         globalThis.registries = Array.from({length: 8}, (_, i) => {
             const registry = new FinalizationRegistry(() => {
                 if (seen.has(i)) return;
                 if (drained !== seen.size) missed++;
                 seen.add(i);
                 const end = performance.now() + 50;
                 while (performance.now() < end) {}
                 Promise.resolve().then(() => drained++);
             });
             for (let j = 0; j < 32; ++j) registry.register({}, j);
             return registry;
         })",
        )
        .unwrap();
    host.gc();
    pump(&host);
    assert_eq!(realm.timed_out.get(), 0);
    assert_eq!(realm.number("drained"), Some(8.0));
    assert_eq!(realm.number("missed"), Some(0.0));
    host_runs(&host);
}

#[test]
fn interrupted_deferred_microtasks_stop_the_next_callback() {
    let host = host();
    let realm = guest(&host, Some(200));
    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    realm
        .context
        .turn(|c| {
            let start = c
                .function("start", 0, move |_, _| {
                    count.set(count.get() + 1);
                    UNDEF
                })
                .unwrap();
            c.global_set("start", start).unwrap();
            c.eval(
                "globalThis.registries = Array.from({length: 8}, () => {
                 let started = false;
                 const registry = new FinalizationRegistry(() => {
                     if (started) return;
                     started = true;
                     start();
                     Promise.resolve().then(() => { for (;;) {} });
                 });
                 for (let j = 0; j < 32; ++j) registry.register({}, j);
                 return registry;
             })",
            )
            .unwrap();
        })
        .unwrap();
    host.gc();
    pump(&host);
    assert_eq!(calls.get(), 1);
    assert_eq!(realm.timed_out.get(), 1);
    host_runs(&host);
}

#[test]
fn interrupted_cached_module_reports_the_termination_instead_of_a_promise() {
    let host = host();
    let source = "export const x = 1; for (;;) {}";
    let url = "app://redjs/realm-timeout.js";
    let cache = host.compile_module_bytecode(source, url).unwrap();
    let realm = guest(&host, Some(100));
    let interrupted = Cell::new(false);
    let out = realm.context.turn(|c| {
        let Err(crate::api::Error::Exception(value)) = c.eval_module(source, url, Some(&cache))
        else {
            panic!("expected a termination exception");
        };
        interrupted.set(unsafe { glue::rjs_is_termination(c.raw(), value.0) } != 0);
    });
    assert!(interrupted.get());
    assert!(out.is_none());
    assert_eq!(realm.timed_out.get(), 1);
    host_runs(&host);
}

#[test]
fn a_replacement_host_does_not_inherit_the_previous_realms() {
    let host = host();
    let realm = guest(&host, None);
    realm.run("globalThis.called = 0; setTimeout(() => called++, 0)");
    assert_eq!(realms_of(host.raw()), vec![realm.context.id()]);
    let previous = host.id();
    assert_ne!(unsafe { crate::context::register(host.raw()) }, previous);
    assert!(realms_of(host.raw()).is_empty());
    assert!(next_work_ms(host.raw()).is_none());
    pump(&host);
    assert_eq!(realm.number("called"), Some(0.0));
}

#[test]
fn closing_dispatch_skips_the_tail_of_a_frame_or_idle_batch() {
    let host = host();
    for api in ["requestAnimationFrame", "requestIdleCallback"] {
        let realm = guest(&host, Some(1000));
        let calls = Rc::new(Cell::new(0));
        let counter = calls.clone();
        realm
            .context
            .turn(|c| {
                assert_eq!(unsafe { crate::web::install_scheduler(c.raw(), false) }, 0);
                let callback = c
                    .function("stopTasks", 0, move |g, _| {
                        counter.set(counter.get() + 1);
                        unsafe { close_to_tasks(g) };
                        UNDEF
                    })
                    .unwrap();
                c.global_set("stopTasks", callback).unwrap();
                c.eval(&format!("{api}(stopTasks); {api}(stopTasks)"))
                    .unwrap();
                unsafe { crate::web::pump_realm(c.raw()) };
            })
            .unwrap();
        assert_eq!(calls.get(), 1, "{api}");
    }
    host_runs(&host);
}

#[test]
fn each_side_drains_only_its_own_microtasks() {
    let host = host();
    let realm = guest(&host, Some(1000));
    host.eval("globalThis.n = 0; Promise.resolve().then(() => n++); queueMicrotask(() => n++)")
        .unwrap();
    realm.run("globalThis.n = 0; Promise.resolve().then(() => n++); queueMicrotask(() => n++)");
    host.drain_microtasks();
    assert_eq!(number(&host, "n"), 2.0);
    assert_eq!(realm.number("n"), Some(0.0));
    realm.context.turn(Context::drain_microtasks).unwrap();
    assert_eq!(realm.number("n"), Some(2.0));
    assert_eq!(number(&host, "n"), 2.0);
}

#[test]
fn the_host_pump_runs_the_realm_tasks() {
    let host = host();
    let realm = guest(&host, Some(1000));
    realm.run("globalThis.t = 0; setTimeout(() => Promise.resolve().then(() => t = 1), 0)");
    assert!(crate::web::next_work_ms(host.raw()).is_some());
    for _ in 0..20 {
        pump(&host);
        if realm.number("t") == Some(1.0) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(realm.number("t"), Some(1.0));
    let imported = realm.run("import('realm:test').then(m => globalThis.m = m.default)");
    assert!(imported.is_some());
    realm.context.turn(Context::drain_microtasks).unwrap();
    assert_eq!(realm.number("m"), Some(42.0));
}

#[test]
fn a_task_past_its_time_ends_the_realm_and_the_host_runs_on() {
    let host = host();
    let realm = guest(&host, Some(50));
    assert!(realm.run("for (;;) {}").is_none());
    assert_eq!(realm.timed_out.get(), 1);
    assert!(realm.run("1").is_none(), "an ended realm runs no task");
    host_runs(&host);
    pump(&host);
    host_runs(&host);
}

#[test]
fn an_endless_microtask_chain_is_one_task() {
    let host = host();
    let realm = guest(&host, Some(50));
    realm.run("(function f() { Promise.resolve().then(f) })()");
    assert!(realm.context.turn(Context::drain_microtasks).is_none());
    assert_eq!(realm.timed_out.get(), 1);
    host_runs(&host);
}

#[test]
fn each_task_gets_its_own_time() {
    let host = host();
    let realm = guest(&host, Some(80));
    realm.run(
        "globalThis.done = 0; const spin = () => { const end = performance.now() + 30; while (performance.now() < end); done++ };
         for (let i = 0; i < 6; i++) setTimeout(spin, 0)",
    );
    std::thread::sleep(Duration::from_millis(2));
    pump(&host);
    assert_eq!(realm.timed_out.get(), 0);
    assert_eq!(realm.number("done"), Some(6.0));
}

#[test]
fn host_deferred_work_survives_an_interrupted_batch() {
    let host = host();
    let _realm = guest(&host, None);
    host.eval(
        "globalThis.seen = new Set(); let first = true;
         globalThis.registries = Array.from({length: 16}, (_, i) => {
             const registry = new FinalizationRegistry(() => {
                 seen.add(i);
                 if (first) { first = false; const end = performance.now() + 2000; while (performance.now() < end) {} }
             });
             for (let j = 0; j < 32; ++j) registry.register({}, j);
             return registry;
         })",
    ).unwrap();
    host.gc();
    unsafe {
        let deadline = glue::rjs_deadline_arm(host.raw(), 100.0);
        host.drain_microtasks();
        assert_ne!(glue::rjs_deadline_disarm(host.raw(), deadline), 0);
    }
    assert_eq!(number(&host, "seen.size"), 1.0);
    host.gc();
    host.drain_microtasks();
    assert_eq!(number(&host, "seen.size"), 16.0);
    host_runs(&host);
}

#[test]
fn a_looping_finalization_callback_ends_only_the_realm() {
    let host = host();
    let realm = guest(&host, Some(50));
    realm.run(
        "globalThis.registry = new FinalizationRegistry(() => { for (;;) {} });
         (() => { for (let i = 0; i < 64; i++) registry.register({}, i) })()",
    );
    host.eval(
        "globalThis.cleaned = 0; globalThis.own = new FinalizationRegistry(() => cleaned++);
         (() => { for (let i = 0; i < 64; i++) own.register({}, i) })()",
    )
    .unwrap();
    for _ in 0..50 {
        host.gc();
        pump(&host);
        host.drain_microtasks();
        if realm.timed_out.get() == 1 && number(&host, "cleaned") > 0.0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(realm.timed_out.get(), 1);
    assert!(number(&host, "cleaned") > 0.0);
    host_runs(&host);
}

#[test]
fn unhandled_rejections_are_reported_in_the_realm() {
    let host = host();
    let realm = guest(&host, Some(1000));
    realm.run("Promise.reject(new Error('lost')); Promise.reject(1).catch(() => {})");
    host.drain_microtasks();
    assert_eq!(realm.number("globalThis.reported ? 1 : 0"), Some(0.0));
    realm.context.turn(Context::drain_microtasks).unwrap();
    assert_eq!(realm.number("globalThis.reported ? 1 : 0"), Some(1.0));
    assert!(host.eval("globalThis.reported").unwrap().is_undefined());
}

#[test]
fn a_realm_cannot_block_its_thread_in_a_wait() {
    let host = host();
    let realm = guest(&host, Some(1000));
    let src = "const shared = new WebAssembly.Memory({ initial: 1, maximum: 1, shared: true }).buffer;
        try { Atomics.wait(new Int32Array(shared), 0, 0, 10); 0 } catch (e) { e instanceof TypeError ? 1 : 2 }";
    assert_eq!(realm.number(src), Some(1.0));
    assert_eq!(number(&host, src), 0.0);
}

#[test]
fn a_realm_closed_in_its_own_turn_closes_after_it() {
    let host = host();
    let realm = guest(&host, None);
    let g = realm.context.raw();
    unsafe {
        turn(g, || {
            close(g);
            assert!(is_realm(g));
        })
    };
    assert!(!is_realm(g));
    host_runs(&host);
}

#[test]
fn a_realm_closed_by_its_own_script_stops_it() {
    let host = host();
    let realm = guest(&host, None);
    let g = realm.context.raw();
    realm
        .context
        .turn(|c| {
            let close_self = c
                .function("closeSelf", 0, move |_, _| {
                    unsafe { close(g) };
                    UNDEF
                })
                .unwrap();
            c.global_set("closeSelf", close_self).unwrap();
        })
        .unwrap();
    assert!(realm.run("closeSelf(); for (;;) {}").is_none());
    assert!(!is_realm(g));
    assert_eq!(realm.timed_out.get(), 0);
    host_runs(&host);
}

#[test]
fn closing_a_realm_keeps_the_hosts_gc_observer() {
    let host = host();
    host.gc();
    let before = host.gc_stats().full_collections;
    drop(guest(&host, None));
    host.gc();
    assert!(host.gc_stats().full_collections > before);
}

#[test]
fn web_and_clock_caches_do_not_keep_a_closed_realm_alive() {
    // Let the frame holding the guest pointers leave the stack before JSC scans it.
    #[inline(never)]
    fn use_web_state(host: &Context) {
        let realm = guest(host, None);
        realm
            .run("new URLSearchParams().entries().next(); performance.now()")
            .unwrap();
    }

    let host = host();
    host.gc();
    let before = host.heap_stats().global_object_count;
    use_web_state(&host);
    pump(&host);
    host.gc();
    host.gc();
    assert_eq!(host.heap_stats().global_object_count, before);
}

#[test]
fn closed_realms_leave_nothing_behind() {
    let host = host();
    let globals = |host: &Context| {
        host.gc();
        host.heap_stats().global_object_count
    };
    let round = |host: &Context| {
        let realm = guest(host, Some(1000));
        realm.run(
            "globalThis.keep = new Array(1000).fill({}); setTimeout(() => {}, 60000);
             Promise.resolve().then(() => {});
             globalThis.registry = new FinalizationRegistry(() => {}); registry.register({}, 1)",
        );
        realm.context.turn(|c| c.protect(c.object())).unwrap();
        host.gc();
        drop(realm);
    };
    for _ in 0..8 {
        round(&host);
    }
    let before = globals(&host);
    for _ in 0..64 {
        round(&host);
    }
    let after = globals(&host);
    assert!(
        after <= before + 2,
        "{before} globals before, {after} after"
    );
    host_runs(&host);
}

#[test]
fn an_unprotect_after_close_is_ignored() {
    let host = host();
    let realm = guest(&host, None);
    let c = unsafe { Context::from_raw(realm.context.raw()) };
    let v = c.object();
    c.protect(v);
    c.protect(v);
    drop(realm);
    c.unprotect(v);
    c.unprotect(v);
    host_runs(&host);
}

#[cfg(feature = "debugger")]
mod debugged {
    use super::*;
    use crate::debugger::*;

    struct Stops {
        contexts: Rc<RefCell<Vec<usize>>>,
        on_pause: Box<dyn Fn(&Pause)>,
    }

    impl Handler for Stops {
        fn paused(&self, pause: &Pause) -> Resume {
            self.contexts.borrow_mut().push(pause.context());
            (self.on_pause)(pause);
            Resume::Continue
        }
    }

    fn attach(
        host: &Context,
        on_pause: impl Fn(&Pause) + 'static,
    ) -> (Debugger, Rc<RefCell<Vec<usize>>>) {
        let contexts = Rc::new(RefCell::new(Vec::new()));
        let handler = Stops {
            contexts: contexts.clone(),
            on_pause: Box::new(on_pause),
        };
        let debugger = Debugger::attach(host, handler).unwrap();
        let app = Breakpoint::new(Scripts::Url("app.js".into()), 0, 0);
        debugger.set_breakpoint(app).unwrap();
        (debugger, contexts)
    }

    fn run(c: &Context) -> Option<f64> {
        let value = c.eval_named("Math.abs(-6) * 7", "app.js").ok()?;
        value.as_number()
    }

    #[test]
    fn a_debugger_serves_the_contexts_it_was_given() {
        let host = host();
        let (debugger, stops) = attach(&host, |_| {});
        let added = guest(&host, None);
        let other = guest(&host, None);
        added
            .context
            .turn(|c| debugger.add_context(c).unwrap())
            .unwrap();
        assert_eq!(run(&host), Some(42.0));
        assert_eq!(added.context.turn(run).flatten(), Some(42.0));
        assert_eq!(other.context.turn(run).flatten(), Some(42.0));
        let both = [host.raw() as usize, added.context.raw() as usize];
        assert_eq!(*stops.borrow(), both);

        added
            .context
            .turn(|c| debugger.remove_context(c).unwrap())
            .unwrap();
        added.context.turn(run).unwrap();
        assert_eq!(stops.borrow().len(), 2);

        let foreign = Context::new();
        assert_eq!(debugger.add_context(&foreign), Err(Error::OtherVm));
    }

    #[test]
    fn a_closed_context_leaves_the_debugger_to_the_others() {
        let host = host();
        let (debugger, stops) = attach(&host, |_| {});
        let realm = guest(&host, None);
        realm
            .context
            .turn(|c| debugger.add_context(c).unwrap())
            .unwrap();
        drop(realm);
        host.gc();
        assert_eq!(run(&host), Some(42.0));
        assert_eq!(stops.borrow().len(), 1);
        assert!(debugger.is_attached());
    }

    #[test]
    fn a_pause_does_not_use_up_the_time_of_its_task() {
        let host = host();
        let realm = guest(&host, Some(200));
        let (debugger, stops) = attach(&host, |pause| {
            std::thread::sleep(Duration::from_millis(400));
            assert!(!pause.is_ending());
            let frame = pause.frames(0, 1).unwrap().list[0].id;
            let sum = pause.evaluate(frame, "40 + 2").unwrap();
            assert_eq!(sum.value.text, "42");
        });
        realm
            .context
            .turn(|c| debugger.add_context(c).unwrap())
            .unwrap();
        assert_eq!(realm.context.turn(run).flatten(), Some(42.0));
        assert_eq!((stops.borrow().len(), realm.timed_out.get()), (1, 0));

        let endless = "Math.abs(1); for (;;) {}";
        let ended = realm
            .context
            .turn(|c| c.eval_named(endless, "app.js").is_err());
        assert!(ended.is_none());
        assert_eq!((stops.borrow().len(), realm.timed_out.get()), (2, 1));
        host_runs(&host);
    }
}
