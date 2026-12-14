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
    context: Context,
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
    unsafe { install_isolate(context.raw(), &spec).unwrap() };
    Guest { context, timed_out }
}

impl Guest {
    fn run(&self, src: &str) -> Option<Value> {
        unsafe { turn(self.context.raw(), || self.context.eval(src).ok()) }.flatten()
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
fn each_side_drains_only_its_own_microtasks() {
    let host = host();
    let realm = guest(&host, Some(1000));
    host.eval("globalThis.n = 0; Promise.resolve().then(() => n++); queueMicrotask(() => n++)")
        .unwrap();
    realm.run("globalThis.n = 0; Promise.resolve().then(() => n++); queueMicrotask(() => n++)");
    host.drain_microtasks();
    assert_eq!(number(&host, "n"), 2.0);
    assert_eq!(realm.number("n"), Some(0.0));
    realm.context.drain_microtasks();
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
    realm.context.drain_microtasks();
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
    realm.context.drain_microtasks();
    assert_eq!(realm.timed_out.get(), 1);
    host_runs(&host);
}

#[test]
fn each_task_gets_its_own_time() {
    let host = host();
    let realm = guest(&host, Some(80));
    realm.run(
        "globalThis.done = 0; const spin = () => { const end = Date.now() + 30; while (Date.now() < end); done++ };
         for (let i = 0; i < 6; i++) setTimeout(spin, 0)",
    );
    std::thread::sleep(Duration::from_millis(2));
    pump(&host);
    assert_eq!(realm.timed_out.get(), 0);
    assert_eq!(realm.number("done"), Some(6.0));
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
    realm.context.drain_microtasks();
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
    let close_self = realm
        .context
        .function("closeSelf", 0, move |_, _| {
            unsafe { close(g) };
            UNDEF
        })
        .unwrap();
    realm.context.global_set("closeSelf", close_self).unwrap();
    assert!(realm.run("closeSelf(); for (;;) {}").is_none());
    assert!(!is_realm(g));
    assert_eq!(realm.timed_out.get(), 0);
    host_runs(&host);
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
             Promise.resolve().then(() => {}); new FinalizationRegistry(() => {}).register({}, 1)",
        );
        let pinned = realm.context.object();
        realm.context.protect(pinned);
        drop(realm);
    };
    for _ in 0..8 {
        round(&host);
    }
    let before = globals(&host);
    for _ in 0..64 {
        round(&host);
    }
    pump(&host);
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
