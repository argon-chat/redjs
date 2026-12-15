use super::*;
use crate::api::{Context, Error, Value};
use crate::webapi::testing::{self, private_bytes};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const STACK: usize = 8 << 20;

fn on_thread<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(f)
        .unwrap()
}

/// Allocates, leaves timers armed and promises pending, then is torn down mid-flight.
const WORKLOAD: &str = r#"
globalThis.kept = [];
for (let i = 0; i < 20000; i++) kept.push({ i, s: 'x' + i, a: [i, i + 1] });
globalThis.fired = 0;
for (let i = 0; i < 20; i++) setTimeout(() => { fired++; }, i);
setInterval(() => { kept.push({}); }, 1);
Promise.resolve().then(() => new Promise((r) => setTimeout(r, 1))).then(() => { fired++; });
new Promise(() => {});
queueMicrotask(() => { kept.push(new ArrayBuffer(1 << 16)); });
new Uint8Array(1 << 20).fill(7).length
"#;

struct Probe(Arc<AtomicBool>);

impl Drop for Probe {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A host object reachable from the global: only the end of its heap finalizes it.
fn probe(c: &Context) -> Arc<AtomicBool> {
    let finalized = Arc::new(AtomicBool::new(false));
    unsafe {
        let class = crate::webapi::util::make_host_class::<Probe>("Probe");
        let object =
            crate::webapi::util::host_create(c.raw(), class, 0, Probe(Arc::clone(&finalized)));
        crate::capi::JSClassRelease(class);
        c.global_set("probe", Value(object)).unwrap();
    }
    finalized
}

/// One worker's life on the calling thread: create, install the web layer, run, pump, destroy.
fn worker_cycle() {
    let c = testing::ctx();
    let g = c.raw();
    let handle = unsafe { prepare(g) };
    let waker = Arc::downgrade(&crate::web::waker(crate::context::id_of(g).unwrap()));
    let finalized = probe(&c);
    testing::s(&c, WORKLOAD);
    let until = Instant::now() + Duration::from_millis(25);
    while Instant::now() < until {
        unsafe { crate::web::pump(g, 7, core::ptr::null_mut()) };
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_ne!(testing::s(&c, "fired"), "0", "the timers ran");
    c.gc();
    assert!(!finalized.load(Ordering::SeqCst));
    unsafe { destroy(g, Some(&handle)).unwrap() };
    assert!(finalized.load(Ordering::SeqCst), "the heap was torn down");
    assert!(waker.upgrade().is_none(), "the timer released the waker");
    assert!(!handle.terminate(), "a destroyed agent is out of reach");
    assert!(crate::context::id_of(g).is_none());
    assert!(!crate::webapi::util::has_state(g));
    assert!(!crate::web::has_scheduler(g));
}

#[test]
fn a_second_preparation_is_out_of_reach_after_destroy_too() {
    on_thread(|| {
        let c = testing::ctx();
        let g = c.raw();
        let first = unsafe { prepare(g) };
        let second = unsafe { prepare(g) };
        unsafe { destroy(g, Some(&second)).unwrap() };
        assert!(!first.terminate());
        assert!(!second.terminate());
    })
    .join()
    .unwrap();
}

/// The engine alone: a context without the web layer.
fn bare_cycle() {
    let c = Context::new();
    let g = c.raw();
    let finalized = probe(&c);
    testing::s(
        &c,
        "globalThis.kept = Array.from({ length: 20000 }, (_, i) => ({ i })); 0",
    );
    unsafe { destroy(g, None).unwrap() };
    assert!(finalized.load(Ordering::SeqCst), "the heap was torn down");
}

unsafe extern "C" fn count_release(_: *mut c_void, released: *mut c_void) {
    unsafe { &*(released as *const AtomicUsize) }.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn a_lease_stays_put_until_revoked_and_then_every_view_is_empty() {
    on_thread(|| {
        let c = testing::ctx();
        let mut memory = vec![0u8; 4096];
        let released = Box::leak(Box::new(AtomicUsize::new(0)));
        let ctx = released as *const AtomicUsize as *mut c_void;
        let lease = unsafe {
            c.arraybuffer_lease(memory.as_mut_ptr().cast(), memory.len(), count_release, ctx)
        }
        .unwrap();
        c.global_set("b", lease).unwrap();
        let seen = testing::s(
            &c,
            "globalThis.v = new Uint8Array(b); globalThis.d = new DataView(b); \
             globalThis.s = v.subarray(16, 32); v[0] = 7; s[0] = 9; \
             const copy = b.transfer(); new Uint8Array(copy)[1] = 5; \
             const listed = (() => { try { structuredClone(b, { transfer: [b] }); return 'moved' } catch (e) { return e.name } })(); \
             [copy.byteLength, new Uint8Array(copy)[0], listed, structuredClone(b).byteLength, b.byteLength].join()",
        );
        assert_eq!(seen, "4096,7,DataCloneError,4096,4096");
        assert_eq!(
            (memory[0], memory[1], memory[16]),
            (7, 0, 9),
            "the host's own bytes, which transfer() copied"
        );
        assert_eq!(released.load(Ordering::SeqCst), 0);
        c.arraybuffer_revoke(lease).unwrap();
        assert_eq!(released.load(Ordering::SeqCst), 1);
        let after = testing::s(
            &c,
            "const dv = (() => { try { return d.getUint8(0) } catch (e) { return e.name } })(); \
             [b.byteLength, v.byteLength, v.length, s.length, v[0], dv].join()",
        );
        assert_eq!(after, "0,0,0,0,,TypeError");
        c.arraybuffer_revoke(lease).unwrap();
        assert_eq!(released.load(Ordering::SeqCst), 1, "released once");
        let plain = c.eval("new ArrayBuffer(8)").unwrap();
        assert!(c.arraybuffer_revoke(plain).is_err(), "only a lease is revoked");
        assert_eq!(testing::s(&c, "String(v[0] = 1)"), "1");
        assert_eq!(memory[0], 7, "a revoked lease no longer writes");
    })
    .join()
    .unwrap();
}

#[test]
fn a_collected_lease_is_released_and_counts_toward_no_heap_limit() {
    on_thread(|| {
        const SIZE: usize = 64 << 20;
        let c = Context::new();
        let g = c.raw();
        let mut memory = vec![0u8; SIZE];
        let released = Box::leak(Box::new(AtomicUsize::new(0)));
        let ctx = released as *const AtomicUsize as *mut c_void;
        const LEASES: usize = 16;
        unsafe {
            let handle = prepare(g);
            assert!(set_heap_limit(g, 16 << 20));
            for _ in 0..LEASES {
                let lease = c
                    .arraybuffer_lease(memory.as_mut_ptr().cast(), SIZE, count_release, ctx)
                    .unwrap();
                c.global_set("held", lease).unwrap();
                let _ = c.eval("(globalThis.views ??= []).push(new Uint8Array(held).fill(1)); 0");
            }
            c.gc();
            assert!(!exceeded_heap_limit(g), "a lease is the host's memory");
            assert!(c.heap_usage().extra_memory < SIZE as u64);
            let _ = c.eval("globalThis.held = undefined; globalThis.views = undefined; 0");
            c.gc();
            assert!(
                released.load(Ordering::SeqCst) >= LEASES - 2,
                "collected leases are released"
            );
            assert!(
                !exceeded_heap_limit(g),
                "a collection that frees leases counts neither them nor their release"
            );
            let _ = c.eval("globalThis.own = new ArrayBuffer(32 << 20); 0");
            c.gc();
            assert!(exceeded_heap_limit(g), "the VM's own buffers still count");
            destroy(g, Some(&handle)).unwrap();
        }
        assert_eq!(released.load(Ordering::SeqCst), LEASES);
        drop(memory);
    })
    .join()
    .unwrap();
}

#[test]
fn a_revoked_lease_stops_counting_before_the_next_full_collection() {
    on_thread(|| {
        const SIZE: usize = 48 << 20;
        let c = Context::new();
        let g = c.raw();
        let mut memory = vec![0u8; SIZE];
        let released = Box::leak(Box::new(AtomicUsize::new(0)));
        let ctx = released as *const AtomicUsize as *mut c_void;
        unsafe {
            let handle = prepare(g);
            assert!(set_heap_limit(g, 64 << 20));
            let lease = c
                .arraybuffer_lease(memory.as_mut_ptr().cast(), SIZE, count_release, ctx)
                .unwrap();
            c.global_set("held", lease).unwrap();
            c.gc();
            c.arraybuffer_revoke(lease).unwrap();
            let _ = c.eval("globalThis.own = new ArrayBuffer(24 << 20); 0");
            let own = |c: &Context| {
                let bytes = c.heap_usage().array_buffers;
                assert!(
                    ((24 << 20)..(32 << 20)).contains(&bytes),
                    "{bytes} bytes of buffers where the VM has 24 MiB"
                );
            };
            glue::rjs_gc(g, 1);
            own(&c);
            assert!(!exceeded_heap_limit(g), "a revoked lease counts no more");
            c.gc();
            own(&c);

            let fresh = c
                .arraybuffer_lease(memory.as_mut_ptr().cast(), SIZE, count_release, ctx)
                .unwrap();
            c.arraybuffer_revoke(fresh).unwrap();
            own(&c);
            glue::rjs_gc(g, 1);
            own(&c);
            c.gc();
            own(&c);
            assert!(!exceeded_heap_limit(g));
            destroy(g, Some(&handle)).unwrap();
        }
        assert_eq!(released.load(Ordering::SeqCst), 2);
        drop(memory);
    })
    .join()
    .unwrap();
}

#[test]
fn optimized_code_sees_a_lease_revoked_inside_its_loop() {
    on_thread(|| {
        let c = Context::new();
        let g = c.raw();
        let mut memory = vec![0u8; 4096];
        let released = Box::leak(Box::new(AtomicUsize::new(0)));
        let ctx = released as *const AtomicUsize as *mut c_void;
        let lease =
            unsafe { c.arraybuffer_lease(memory.as_mut_ptr().cast(), 4096, count_release, ctx) }
                .unwrap();
        c.global_set("lease", lease).unwrap();
        let at = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(-1));
        let target = at.clone();
        let poke = c
            .function("poke", 1, move |_, cf| {
                use crate::webapi::util::{cf_arg, read_number, UNDEF};
                let i = unsafe { read_number(g, cf_arg(cf, 0)) };
                if i as i64 == target.load(Ordering::SeqCst) {
                    assert_eq!(unsafe { glue::rjs_arraybuffer_revoke(g, lease.0) }, 0);
                }
                UNDEF
            })
            .unwrap();
        c.global_set("poke", poke).unwrap();
        testing::s(
            &c,
            "const bytes = new Uint8Array(lease); const words = new Int32Array(lease); \
             const data = new DataView(lease); \
             function step(i, at) { \
               poke(i); \
               bytes[i & 4095] = (i & 127) + 1; words[(i >> 2) & 1023] |= 0; \
               return i > at ? `${bytes.length},${words.length},${bytes[i & 4095]},${words[0]}` : ''; \
             } \
             globalThis.run = (n, at) => { const seen = new Set(); \
               for (let i = 0; i < n; i++) { const s = step(i, at); if (s) seen.add(s); } \
               let read; try { read = data.getUint8(0); } catch (e) { read = e.name; } \
               return [...seen].join('|') + ';' + read; }; \
             for (let k = 0; k < 400; k++) run(10000, -1); ''",
        );
        memory.fill(0);
        at.store(100, Ordering::SeqCst);
        let seen = testing::s(&c, "run(10000, 100)");
        assert_eq!(
            seen, "0,0,undefined,undefined;TypeError",
            "every access after the revoke"
        );
        assert!(memory[..100].iter().all(|b| *b != 0), "writes before it land");
        assert!(memory[100..].iter().all(|b| *b == 0), "no write after it lands");
        assert_eq!(released.load(Ordering::SeqCst), 1);
        drop(memory);
    })
    .join()
    .unwrap();
}

#[test]
fn a_held_buffer_keeps_its_bytes_until_unheld() {
    on_thread(|| {
        let c = Context::new();
        let mut memory = vec![7u8; 4096];
        let released = Box::leak(Box::new(AtomicUsize::new(0)));
        let ctx = released as *const AtomicUsize as *mut c_void;
        let lease =
            unsafe { c.arraybuffer_lease(memory.as_mut_ptr().cast(), 4096, count_release, ctx) }
                .unwrap();
        c.global_set("lease", lease).unwrap();
        let view = c.eval("new Uint8Array(lease, 16)").unwrap();
        let held = c.arraybuffer_hold(view);
        assert!(held.is_held(), "a view holds its buffer");
        assert!(
            c.arraybuffer_revoke(lease).is_err(),
            "a held lease is not revoked"
        );
        assert_eq!(released.load(Ordering::SeqCst), 0);
        assert_eq!(
            c.read_string(c.eval("String(lease.byteLength)").unwrap())
                .unwrap(),
            "4096"
        );
        let bytes = unsafe { crate::webapi::util::bufferish(c.raw(), view.0) }.unwrap();
        assert_eq!((bytes.len(), bytes[0]), (4096 - 16, 7));
        drop(held);
        assert!(
            c.arraybuffer_revoke(lease).is_err(),
            "borrowed bytes hold it too"
        );
        drop(bytes);
        let whole = unsafe { crate::webapi::util::bufferish(c.raw(), lease.0) }.unwrap();
        assert_eq!(whole.len(), 4096);
        assert!(
            c.arraybuffer_revoke(lease).is_err(),
            "a borrowed buffer holds itself"
        );
        drop(whole);
        c.arraybuffer_revoke(lease).unwrap();
        assert_eq!(released.load(Ordering::SeqCst), 1);

        let plain = c
            .eval("globalThis.plain = new ArrayBuffer(64); plain")
            .unwrap();
        let held = c.arraybuffer_hold(plain);
        assert!(held.is_held());
        assert!(
            c.arraybuffer_revoke(plain).is_err(),
            "only a lease is revoked"
        );
        assert_eq!(c.arraybuffer_info(plain).unwrap().byte_length, 64);
        let at = c.arraybuffer_info(plain).unwrap().data as usize;
        let moved = c
            .eval("const t = plain.transfer(); String([plain.byteLength, t.byteLength])")
            .unwrap();
        assert_eq!(c.read_string(moved).unwrap(), "64,64", "transfer() copies");
        assert_eq!(c.arraybuffer_info(plain).unwrap().data as usize, at);
        assert!(c.arraybuffer_detach(plain).is_err());
        drop(held);
        c.arraybuffer_detach(plain).unwrap();

        let small = c.eval("new Uint8Array(4)").unwrap();
        assert!(!c.arraybuffer_hold(small).is_held(), "nothing to hold");
        assert!(!c.arraybuffer_hold(c.eval("({})").unwrap()).is_held());
        drop(memory);
    })
    .join()
    .unwrap();
}

#[test]
fn leases_schedule_no_collections() {
    on_thread(|| {
        const SIZE: usize = 8 << 20;
        let c = Context::new();
        let mut memory = vec![0u8; SIZE];
        let released = Box::leak(Box::new(AtomicUsize::new(0)));
        let ctx = released as *const AtomicUsize as *mut c_void;
        let collections = |c: &Context| {
            let s = c.gc_stats();
            s.eden_collections + s.full_collections
        };
        c.gc();
        let before = collections(&c);
        for _ in 0..200 {
            let lease = unsafe {
                c.arraybuffer_lease(memory.as_mut_ptr().cast(), SIZE, count_release, ctx)
            }
            .unwrap();
            c.global_set("held", lease).unwrap();
            c.arraybuffer_revoke(lease).unwrap();
        }
        let leased = collections(&c) - before;
        c.eval("globalThis.held = undefined").unwrap();
        c.gc();
        let before = collections(&c);
        c.eval("for (let k = 0; k < 200; k++) globalThis.held = new ArrayBuffer(8 << 20); 0")
            .unwrap();
        let owned = collections(&c) - before;
        assert_eq!(leased, 0, "1.6 GB of leases ran {leased} collections");
        assert!(owned > 0, "the same bytes of the VM's own buffers do");
        assert_eq!(released.load(Ordering::SeqCst), 200);
        drop(memory);
    })
    .join()
    .unwrap();
}

#[test]
fn a_collection_over_the_agent_heap_limit_terminates_only_its_vm() {
    let main = Context::new();
    on_thread(|| {
        let c = Context::new();
        let g = c.raw();
        unsafe {
            let handle = prepare(g);
            assert!(set_heap_limit(g, 4 << 20));
            assert!(!exceeded_heap_limit(g));
            let _ = c
                .eval("globalThis.held = Array.from({length: 16}, () => new ArrayBuffer(1 << 20))");
            c.gc();
            assert!(exceeded_heap_limit(g));
            assert!(terminating(g));
            destroy(g, Some(&handle)).unwrap();
        }
    })
    .join()
    .unwrap();
    assert_eq!(testing::s(&main, "6 * 7"), "42");
}

fn run_round(main: &Context, threads: usize, rounds: usize, cycle: fn()) {
    for _ in 0..rounds {
        let workers: Vec<_> = (0..threads).map(|_| on_thread(cycle)).collect();
        testing::s(
            main,
            "globalThis.m = []; for (let i = 0; i < 5000; i++) m.push({ i }); m.length",
        );
        main.gc();
        for w in workers {
            w.join().unwrap();
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn growth_per_cycle(threads: usize, cycles: usize, cycle: fn()) -> Option<f64> {
    let main = testing::ctx();
    run_round(&main, threads, 4, cycle);
    unsafe { glue::rjs_release_memory(main.raw()) };
    let before = private_bytes();
    run_round(&main, threads, cycles, cycle);
    unsafe { glue::rjs_release_memory(main.raw()) };
    let after = private_bytes();
    unsafe { destroy(main.raw(), None).unwrap() };
    let (before, after) = (before?, after?);
    let per = (after as f64 - before as f64) / (threads * cycles) as f64;
    eprintln!(
        "{threads} thread(s) x {cycles}: {:.1} MiB -> {:.1} MiB, {per:.0} bytes per cycle",
        before as f64 / 1048576.0,
        after as f64 / 1048576.0
    );
    Some(per)
}

#[test]
fn a_worker_vm_is_destroyed_on_its_thread() {
    for cycle in [bare_cycle, worker_cycle, worker_cycle] {
        on_thread(cycle).join().unwrap();
    }
}

#[cfg(feature = "audio")]
#[test]
fn the_global_releases_its_weak_track_map() {
    unsafe extern "C" fn destroyed(_: *mut core::ffi::c_void, data: *mut core::ffi::c_void) {
        drop(unsafe { Box::from_raw(data.cast::<Probe>()) });
    }
    on_thread(|| {
        let c = Context::new();
        let finalized = Arc::new(AtomicBool::new(false));
        let data = Box::into_raw(Box::new(Probe(finalized.clone())));
        unsafe {
            glue::rjs_global_weak_object_map(c.raw(), data.cast(), destroyed);
            c.gc();
            assert!(!finalized.load(Ordering::SeqCst));
            destroy(c.raw(), None).unwrap();
        }
        assert!(finalized.load(Ordering::SeqCst));
    })
    .join()
    .unwrap();
}

/// Measures the whole process: run it alone.
#[test]
#[cfg(not(target_os = "linux"))]
#[ignore = "soak: 200 sequential cycles, then 4 threads at once"]
fn soak_worker_vm_teardown() {
    let bare = growth_per_cycle(1, 200, bare_cycle);
    let sequential = growth_per_cycle(1, 200, worker_cycle);
    let parallel = growth_per_cycle(4, 50, worker_cycle);
    for per in [bare, sequential, parallel].into_iter().flatten() {
        assert!(per < 1024.0 * 1024.0, "{per} bytes per cycle");
    }
}

#[cfg(target_os = "linux")]
fn idle_memory(main: &Context) -> (usize, usize) {
    extern "C" {
        fn mi_collect(force: bool);
    }
    unsafe { glue::rjs_release_memory(main.raw()) };
    // The JSC helper and prefault threads retire after up to two ten-second idle periods.
    std::thread::sleep(Duration::from_secs(25));
    unsafe { mi_collect(true) };
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0)
    };
    let smaps = std::fs::read_to_string("/proc/self/smaps_rollup").unwrap();
    let mut kb = 0;
    for line in smaps.lines() {
        let mut fields = line.split_whitespace();
        if matches!(
            fields.next(),
            Some("Anonymous:" | "Swap:" | "Private_Hugetlb:")
        ) {
            kb += fields.next().unwrap().parse::<usize>().unwrap();
        }
    }
    assert!(kb > 0);
    let threads = std::fs::read_dir("/proc/self/task").unwrap().count();
    (threads, kb * 1024)
}

#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(not(feature = "workers"), ignore = "VM teardown soak")]
fn soak_worker_vm_teardown() {
    if std::env::var_os("REDJS_TEARDOWN_GUEST").is_none() {
        let test = std::thread::current();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                test.name().unwrap(),
                "--exact",
                "--include-ignored",
                "--nocapture",
            ])
            .env("REDJS_TEARDOWN_GUEST", "1")
            .env("MIMALLOC_ALLOW_THP", "0")
            .status()
            .unwrap();
        assert!(status.success(), "VM teardown soak exited with {status}");
        return;
    }
    let main = testing::ctx();
    let thousand = || {
        run_round(&main, 1, 100, bare_cycle);
        run_round(&main, 1, 100, worker_cycle);
        run_round(&main, 4, 200, worker_cycle);
    };
    thousand();
    let (threads, before) = idle_memory(&main);
    for _ in 0..8 {
        thousand();
    }
    let (end_threads, after) = idle_memory(&main);
    unsafe { destroy(main.raw(), None).unwrap() };
    eprintln!("8,000 VM lifetimes: {before} -> {after} anonymous plus swapped bytes, {threads} -> {end_threads} threads");
    assert_eq!(threads, end_threads);
    assert!(
        after.saturating_sub(before) <= 1536 * 1024,
        "VM teardown grew from {before} to {after} bytes"
    );
}

#[test]
fn a_context_with_script_on_the_stack_is_not_destroyed() {
    on_thread(|| {
        let c = Context::new();
        let g = c.raw();
        let refused = c
            .function("destroyMe", 0, |g, _| {
                let refused = matches!(unsafe { destroy(g, None) }, Err(Entered));
                Value::boolean(refused).0
            })
            .unwrap();
        c.global_set("destroyMe", refused).unwrap();
        assert_eq!(testing::s(&c, "destroyMe()"), "true");
        unsafe { destroy(g, None).unwrap() };
    })
    .join()
    .unwrap();
}

struct Terminated {
    ran_again: bool,
}

/// A loop that never ends by itself is given this long to end after its termination; only a
/// termination that does not work at all runs into it.
const WATCHDOG: Duration = Duration::from_secs(60);

/// A worker runs `src`, which never returns by itself, until the main thread, `after` later,
/// terminates it; it then tears down.
fn terminate_after(src: &'static str, after: Duration) -> Terminated {
    let (send_handle, handle) = mpsc::channel();
    let (send_done, done) = mpsc::channel();
    let worker = on_thread(move || {
        let c = testing::ctx();
        let g = c.raw();
        let handle = unsafe { prepare(g) };
        send_handle.send(handle.clone()).unwrap();
        let exception = match c.eval(src) {
            Err(Error::Exception(v)) => v,
            other => panic!("the loop ended without a termination: {other:?}"),
        };
        assert!(unsafe { is_termination(g, exception.0) });
        assert!(unsafe { terminating(g) });
        let _ = c.eval("globalThis.ranAgain = true");
        let ran_again = c
            .global_get("ranAgain")
            .map(|v| v.as_bool() == Some(true))
            .unwrap_or(false);
        unsafe { destroy(g, Some(&handle)).unwrap() };
        send_done.send(Terminated { ran_again }).unwrap();
    });
    let handle: TerminationHandle = handle.recv().unwrap();
    std::thread::sleep(after);
    assert!(handle.terminate());
    let out = match done.recv_timeout(WATCHDOG) {
        Ok(out) => out,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().unwrap_err())
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("the loop kept running after its termination")
        }
    };
    assert!(!handle.terminate());
    out
}

#[test]
fn terminate_stops_an_empty_loop_after_it_tiered_up() {
    let out = terminate_after("for (;;) {}", Duration::from_millis(1500));
    assert!(!out.ran_again, "a terminated agent runs no script");
}

#[test]
fn terminate_survives_nested_c_api_calls_in_constructors() {
    let out = terminate_after("for (;;) new DOMException()", Duration::from_millis(150));
    assert!(!out.ran_again);
}

#[test]
fn terminate_stops_a_loop_of_native_calls() {
    let out = terminate_after(
        "const big = Array.from({ length: 5000 }, (_, i) => ({ i, s: 'v' + i })); while (true) JSON.stringify(big);",
        Duration::from_millis(800),
    );
    assert!(!out.ran_again);
}

#[test]
fn terminate_stops_a_timer_callback_inside_the_pump() {
    let (send_handle, handle) = mpsc::channel();
    let (send_done, done) = mpsc::channel();
    let worker = on_thread(move || {
        let c = testing::ctx();
        let g = c.raw();
        let handle = unsafe { prepare(g) };
        testing::s(&c, "globalThis.after = 0; setTimeout(() => { for (;;) {} }, 0); setTimeout(() => { after++; }, 1); 0");
        send_handle.send(handle.clone()).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        unsafe { crate::web::pump(g, 7, core::ptr::null_mut()) };
        assert!(unsafe { terminating(g) });
        unsafe { crate::web::pump(g, 7, core::ptr::null_mut()) };
        let after = c.global_get("after").unwrap();
        unsafe { destroy(g, Some(&handle)).unwrap() };
        send_done.send(after.as_number()).unwrap();
    });
    let handle: TerminationHandle = handle.recv().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(handle.terminate());
    let after = match done.recv_timeout(WATCHDOG) {
        Ok(after) => after,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().unwrap_err())
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("the timer callback kept running after its termination")
        }
    };
    assert_eq!(after, Some(0.0), "nothing ran after the termination");
}

#[test]
fn a_termination_requested_before_the_script_stops_it_on_entry() {
    on_thread(|| {
        let c = testing::ctx();
        let g = c.raw();
        let handle = unsafe { prepare(g) };
        assert!(handle.terminate());
        match c.eval("globalThis.ran = true") {
            Err(Error::Exception(v)) => assert!(unsafe { is_termination(g, v.0) }),
            other => panic!("expected a termination, got {other:?}"),
        }
        assert!(c.global_get("ran").unwrap().is_undefined());
        unsafe { destroy(g, Some(&handle)).unwrap() };
    })
    .join()
    .unwrap();
}

#[test]
#[cfg(feature = "workers")]
fn finalization_wakes_the_owning_agent() {
    on_thread(|| {
        let c = testing::ctx();
        let g = c.raw();
        let handle = unsafe { prepare(g) };
        let waker = crate::web::set_own_loop(crate::context::id_of(g).unwrap());
        testing::s(
            &c,
            "globalThis.done = false;
             globalThis.registry = new FinalizationRegistry(() => done = true);
             for (let i=0; i<64; i++) registry.register({}, i); 0",
        );
        c.gc();
        assert!(waker.wait(Duration::from_secs(2)));
        c.drain_microtasks();
        testing::ok(&c, "done");
        unsafe { destroy(g, Some(&handle)).unwrap() };
    })
    .join()
    .unwrap();
}

#[test]
fn an_agent_terminated_while_idle_is_destroyed() {
    on_thread(|| {
        let c = testing::ctx();
        let g = c.raw();
        let handle = unsafe { prepare(g) };
        testing::s(
            &c,
            "setTimeout(() => {}, 1); Promise.resolve().then(() => {}); 0",
        );
        assert!(handle.terminate());
        assert!(unsafe { terminating(g) });
        unsafe { destroy(g, Some(&handle)).unwrap() };
    })
    .join()
    .unwrap();
}

#[test]
fn an_ordinary_exception_is_not_a_termination() {
    on_thread(|| {
        let c = testing::ctx();
        let g = c.raw();
        let handle = unsafe { prepare(g) };
        match c.eval("throw new Error('plain')") {
            Err(Error::Exception(v)) => assert!(!unsafe { is_termination(g, v.0) }),
            other => panic!("expected an exception, got {other:?}"),
        }
        assert!(!unsafe { terminating(g) });
        assert_eq!(
            testing::s(&c, "1 + 1"),
            "2",
            "an agent keeps running after an error"
        );
        unsafe { destroy(g, Some(&handle)).unwrap() };
    })
    .join()
    .unwrap();
}

/// JSC's GC timers are RunLoop timers of the thread that made the VM: a worker's own cycle runs them.
#[test]
fn a_worker_run_loop_fires_its_own_gc_timers() {
    on_thread(|| {
        let c = testing::ctx();
        let g = c.raw();
        let handle = unsafe { prepare(g) };
        let before = c.gc_stats();
        testing::s(&c, "globalThis.junk = []; for (let i = 0; i < 300000; i++) junk.push({ i }); junk = null; 0");
        assert!(unsafe { glue::rjs_gc_timers_due_s(g) } >= 0.0, "a GC timer is armed");
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut after;
        loop {
            unsafe { glue::rjs_run_loop_cycle() };
            after = c.gc_stats();
            if after.full_collections > before.full_collections || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            after.full_collections > before.full_collections,
            "no full collection from the worker's timers"
        );
        unsafe { destroy(g, Some(&handle)).unwrap() };
    })
    .join()
    .unwrap();
}

#[test]
fn an_array_buffer_moves_between_two_threads_without_a_copy() {
    const SIZE: usize = 64 << 20;
    let (send, receive) = mpsc::channel::<(BufferContents, usize)>();
    let source = on_thread(move || {
        let c = testing::ctx();
        let g = c.raw();
        let buffer = c
            .eval("globalThis.b = new ArrayBuffer(64 << 20); const v = new Uint8Array(b); v[0] = 11; v[v.length - 1] = 22; b")
            .unwrap();
        let contents = unsafe { BufferContents::take(g, buffer.0) }.expect("an ArrayBuffer");
        assert_eq!(contents.len(), SIZE);
        assert_eq!(
            testing::s(&c, "b.byteLength"),
            "0",
            "detached in its own context"
        );
        assert!(
            unsafe { BufferContents::take(g, buffer.0) }.is_none(),
            "taken once"
        );
        let at = contents.as_ptr() as usize;
        send.send((contents, at)).unwrap();
        unsafe { destroy(g, None).unwrap() };
    });
    let target = on_thread(move || {
        let (contents, at) = receive.recv().unwrap();
        let c = testing::ctx();
        let g = c.raw();
        let buffer = unsafe { contents.adopt(g) };
        let info = c.arraybuffer_info(Value(buffer)).unwrap();
        assert_eq!(info.data as usize, at, "the same bytes, not a copy");
        c.global_set("b", Value(buffer)).unwrap();
        let seen = testing::s(
            &c,
            "const v = new Uint8Array(b); [b.byteLength, v[0], v[v.length - 1]].join()",
        );
        unsafe { destroy(g, None).unwrap() };
        seen
    });
    source.join().unwrap();
    assert_eq!(target.join().unwrap(), format!("{SIZE},11,22"));
}

#[test]
fn contents_nobody_adopts_are_freed() {
    on_thread(|| {
        let c = testing::ctx();
        let g = c.raw();
        let taken = || {
            let buffer = c.eval("new ArrayBuffer(64 << 20)").unwrap();
            unsafe { BufferContents::take(g, buffer.0) }.unwrap()
        };
        drop(taken());
        let before = private_bytes();
        for _ in 0..24 {
            let contents = taken();
            std::thread::spawn(move || drop(contents)).join().unwrap();
        }
        if let (Some(before), Some(after)) = (before, private_bytes()) {
            let grown = after.saturating_sub(before);
            assert!(
                grown < 256 << 20,
                "{grown} bytes kept after dropping 1.5 GiB of contents"
            );
        }
        unsafe { destroy(g, None).unwrap() };
    })
    .join()
    .unwrap();
}

#[test]
fn shared_and_detached_buffers_are_not_taken() {
    on_thread(|| {
        let c = testing::ctx();
        let g = c.raw();
        for src in [
            "new Uint8Array(8)",
            "({})",
            "(() => { const b = new ArrayBuffer(8); b.transfer(); return b; })()",
            "typeof SharedArrayBuffer == 'function' ? new SharedArrayBuffer(8) : 0",
        ] {
            let v = c.eval(src).unwrap();
            assert!(unsafe { BufferContents::take(g, v.0) }.is_none(), "{src}");
        }
        unsafe { destroy(g, None).unwrap() };
    })
    .join()
    .unwrap();
}
