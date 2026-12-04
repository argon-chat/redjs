use crate::api::Context;
use crate::webapi::messaging::tests::pump_until;
use crate::webapi::testing::{ctx, ok, s};

fn data_url(script: &str) -> String {
    format!(
        "data:text/javascript;base64,{}",
        crate::webapi::fsutil::b64_encode(script.as_bytes())
    )
}

fn worker_from(c: &Context, script: &str, name: &str) {
    s(
        c,
        &format!(
            "globalThis.got = []; globalThis.errors = []; \
             globalThis.w = new Worker({:?}, {{ name: {:?} }}); \
             w.onmessage = e => got.push(e.data); w.onerror = e => errors.push(e); 0",
            data_url(script),
            name
        ),
    );
}

#[test]
fn echo_round_trips_structured_values() {
    let c = ctx();
    worker_from(&c, "onmessage = e => postMessage(e.data);", "echo");
    s(
        &c,
        "const cyclic = { n: 1 }; cyclic.self = cyclic; \
         w.postMessage(cyclic); w.postMessage(new Map([[1, 'a']])); w.postMessage(new Set([2n])); \
         w.postMessage(new Float64Array([1.5, 2.5])); w.postMessage(new Blob(['hi'], { type: 'text/plain' })); \
         w.postMessage(new RangeError('bad')); 0",
    );
    assert!(pump_until(&c, "got.length === 6", 5000));
    ok(&c, "got[0].self === got[0] && got[0].n === 1");
    ok(&c, "got[1] instanceof Map && got[1].get(1) === 'a'");
    ok(&c, "got[2] instanceof Set && got[2].has(2n)");
    ok(&c, "got[3] instanceof Float64Array && got[3][1] === 2.5");
    ok(
        &c,
        "got[4] instanceof Blob && got[4].type === 'text/plain' && got[4].size === 2",
    );
    ok(
        &c,
        "got[5] instanceof RangeError && got[5].message === 'bad'",
    );
    s(
        &c,
        "globalThis.text = null; got[4].text().then(t => text = t); 0",
    );
    assert!(pump_until(&c, "text === 'hi'", 5000));
    s(&c, "w.terminate(); 0");
}

#[test]
fn uncloneable_messages_throw_and_nothing_is_delivered() {
    let c = ctx();
    worker_from(&c, "onmessage = e => postMessage(e.data);", "");
    ok(
        &c,
        "(() => { try { w.postMessage(new Proxy({}, {})); return false; } \
            catch (e) { return e instanceof DOMException && e.name === 'DataCloneError'; } })()",
    );
    ok(
        &c,
        "(() => { try { w.postMessage(() => 1); return false; } \
            catch (e) { return e instanceof DOMException && e.name === 'DataCloneError'; } })()",
    );
    s(&c, "w.postMessage('marker'); 0");
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0] === 'marker'");
    s(&c, "w.terminate(); 0");
}

#[test]
fn transferred_buffers_reach_the_worker_without_a_copy() {
    let c = ctx();
    worker_from(
        &c,
        "onmessage = e => { const b = e.data; new Uint8Array(b)[0] = 9; postMessage(b, [b]); \
         postMessage(b.byteLength); };",
        "",
    );
    s(
        &c,
        "globalThis.buf = new ArrayBuffer(4096); new Uint8Array(buf)[1] = 7; 0",
    );
    let v = c.eval("buf").unwrap();
    let sent = c.arraybuffer_info(v).unwrap().data as usize;
    s(&c, "w.postMessage(buf, { transfer: [buf] }); 0");
    ok(&c, "buf.byteLength === 0");
    assert!(pump_until(&c, "got.length === 2", 5000));
    ok(&c, "got[0] instanceof ArrayBuffer && new Uint8Array(got[0])[0] === 9 && new Uint8Array(got[0])[1] === 7 && got[1] === 0");
    let v = c.eval("got[0]").unwrap();
    assert_eq!(c.arraybuffer_info(v).unwrap().data as usize, sent);
    ok(&c, "(() => { const b = new ArrayBuffer(8); try { w.postMessage([b, Symbol()], [b]); return false; } \
            catch (e) { return e.name === 'DataCloneError' && b.byteLength === 8; } })()");
    s(&c, "w.terminate(); 0");
}

#[test]
fn a_port_handed_to_a_worker_keeps_its_queued_messages() {
    let c = ctx();
    worker_from(
        &c,
        "onmessage = e => { const p = e.ports[0]; p.onmessage = m => postMessage(m.data); };",
        "",
    );
    s(
        &c,
        "const ch = new MessageChannel(); ch.port1.postMessage('a'); ch.port1.postMessage('b'); \
         w.postMessage('port', [ch.port2]); globalThis.ch = ch; 0",
    );
    assert!(pump_until(&c, "got.length === 2", 5000));
    ok(&c, "got.join() === 'a,b'");
    s(&c, "ch.port1.postMessage('c'); 0");
    assert!(pump_until(&c, "got.length === 3", 5000));
    s(&c, "ch.port1.close(); ch.port1.postMessage('d'); 0");
    for _ in 0..20 {
        let mut stats = crate::ffi::RjsPumpStats::default();
        unsafe { crate::ffi::redjs_pump(c.raw(), 7, &mut stats) };
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    ok(&c, "got.length === 3");
    s(&c, "w.terminate(); 0");
}

#[test]
fn the_worker_global_is_a_worker_scope() {
    let c = ctx();
    worker_from(
        &c,
        "postMessage([self === globalThis, typeof window, typeof document, name, \
          location.href.startsWith('data:'), self instanceof DedicatedWorkerGlobalScope, \
          self instanceof EventTarget, typeof requestAnimationFrame, typeof localStorage, \
          typeof alert, typeof OffscreenCanvas, typeof Image, typeof fetch, typeof indexedDB, \
          typeof Worker, typeof MessageChannel, navigator instanceof WorkerNavigator, \
          typeof Navigator, typeof structuredClone, typeof importScripts, typeof location.origin, \
          typeof performance.now(), typeof XMLHttpRequest, typeof WebSocket, typeof crypto.getRandomValues].join());",
        "probe",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    assert_eq!(
        s(&c, "got[0]"),
        "true,undefined,undefined,probe,true,true,true,undefined,undefined,undefined,undefined,undefined,\
         function,object,function,function,true,undefined,function,function,string,number,function,function,function"
    );
    ok(
        &c,
        "typeof window === 'object' && typeof document === 'object'",
    );
    s(&c, "w.terminate(); 0");
}

#[test]
fn broadcast_channels_reach_workers_of_the_same_origin() {
    let dir = std::env::temp_dir().join(format!("redjs-bc-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("bc.js"),
        "const bc = new BroadcastChannel('news'); bc.onmessage = e => bc.postMessage('echo ' + e.data); postMessage('ready');",
    )
    .unwrap();
    let c = ctx();
    crate::webapi::fsutil::set_roots(c.raw(), dir.to_str().unwrap(), "");
    s(
        &c,
        "globalThis.got = []; globalThis.heard = []; globalThis.bc = new BroadcastChannel('news'); \
         bc.onmessage = e => heard.push(e.data); globalThis.w = new Worker('/bc.js'); w.onmessage = e => got.push(e.data); 0",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    s(&c, "bc.postMessage('hi'); 0");
    assert!(pump_until(&c, "heard.length === 1", 5000));
    ok(&c, "heard[0] === 'echo hi'");
    s(&c, "w.terminate(); 0");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "heavy: 40 workers at once"]
fn workers_past_the_thread_cap_wait_for_one_to_exit() {
    let c = ctx();
    let script = data_url("postMessage(1);");
    s(&c, &format!("globalThis.up = 0; globalThis.ws = []; for (let i = 0; i < 40; i++) {{ const w = new Worker({script:?}); w.onmessage = () => up++; ws.push(w); }} 0"));
    assert!(pump_until(&c, "up === 32", 30_000));
    assert!(!pump_until(&c, "up > 32", 300));
    assert!(super::registry().lock().unwrap().threads <= super::MAX_THREADS);
    s(&c, "for (let i = 0; i < 8; i++) ws[i].terminate(); 0");
    assert!(pump_until(&c, "up === 40", 30_000));
    s(&c, "ws.forEach(w => w.terminate()); 0");
}

#[test]
#[ignore = "measurement: prints what a worker costs"]
fn worker_cost() {
    let c = ctx();
    let script = data_url("postMessage(0); onmessage = () => {};");
    for _ in 0..3 {
        s(&c, &format!("globalThis.got = []; globalThis.w = new Worker({script:?}); w.onmessage = e => got.push(e.data); 0"));
        assert!(pump_until(&c, "got.length === 1", 10_000));
        s(&c, "w.terminate(); 0");
    }
    let mut first_message = Vec::new();
    for _ in 0..20 {
        let started = std::time::Instant::now();
        s(&c, &format!("globalThis.got = []; globalThis.w = new Worker({script:?}); w.onmessage = e => got.push(e.data); 0"));
        assert!(pump_until(&c, "got.length === 1", 10_000));
        first_message.push(started.elapsed());
        s(&c, "w.terminate(); 0");
    }
    first_message.sort();
    let idle = 16;
    let before = private_bytes();
    s(&c, &format!("globalThis.ws = []; globalThis.ready = 0; for (let i = 0; i < {idle}; i++) {{ const w = new Worker({script:?}); w.onmessage = () => ready++; ws.push(w); }} 0"));
    assert!(pump_until(&c, &format!("ready === {idle}"), 20_000));
    std::thread::sleep(std::time::Duration::from_millis(500));
    let after = private_bytes();
    eprintln!(
        "new Worker -> first message: median {:?}, min {:?}, max {:?}",
        first_message[first_message.len() / 2],
        first_message[0],
        first_message[first_message.len() - 1]
    );
    if let (Some(a), Some(b)) = (after, before) {
        eprintln!(
            "private bytes per idle worker: {:.0}",
            (a as f64 - b as f64) / idle as f64
        );
    }
    s(&c, "ws.forEach(w => w.terminate()); 0");
}

#[test]
fn blob_and_nested_workers_run() {
    let c = ctx();
    s(
        &c,
        "globalThis.got = []; \
         const inner = `onmessage = e => postMessage(e.data * 2);`; \
         const outer = `const u = URL.createObjectURL(new Blob([${JSON.stringify(inner)}])); \
             const n = new Worker(u); n.onmessage = e => postMessage(['nested', e.data, location.protocol]); n.postMessage(21);`; \
         const url = URL.createObjectURL(new Blob([outer], { type: 'text/javascript' })); \
         globalThis.w = new Worker(url); URL.revokeObjectURL(url); w.onmessage = e => got.push(e.data); 0",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(
        &c,
        "got[0][0] === 'nested' && got[0][1] === 42 && got[0][2] === 'blob:'",
    );
    s(&c, "w.terminate(); 0");
}

#[test]
fn a_window_blob_url_loads_in_a_worker_through_fetch() {
    let c = ctx();
    s(
        &c,
        "globalThis.u = URL.createObjectURL(new Blob(['payload'])); 0",
    );
    let url = s(&c, "u");
    worker_from(
        &c,
        &format!("fetch({url:?}).then(r => r.text()).then(t => postMessage(t), e => postMessage('failed ' + e));"),
        "",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0] === 'payload'");
    s(&c, "w.terminate(); 0");
}

#[test]
fn an_unreferenced_worker_lives_while_it_runs() {
    let c = ctx();
    s(
        &c,
        &format!(
            "globalThis.got = []; (() => {{ const w = new Worker({:?}); w.onmessage = e => got.push(e.data); }})(); 0",
            data_url("setTimeout(() => { postMessage('late'); close(); }, 50);")
        ),
    );
    c.gc();
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0] === 'late'");
}

#[test]
fn close_stops_the_timers_and_the_worker() {
    let c = ctx();
    worker_from(
        &c,
        "let n = 0; setInterval(() => { n++; postMessage(n); if (n === 3) close(); }, 1);",
        "",
    );
    assert!(pump_until(&c, "got.length === 3", 5000));
    let end = std::time::Instant::now() + std::time::Duration::from_millis(100);
    while std::time::Instant::now() < end {
        let mut stats = crate::ffi::RjsPumpStats::default();
        unsafe { crate::ffi::redjs_pump(c.raw(), 7, &mut stats) };
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    ok(&c, "got.length === 3 && got[2] === 3");
}

#[test]
fn terminate_stops_a_busy_worker_and_silences_it() {
    let c = ctx();
    worker_from(&c, "postMessage('started'); for (;;) {}", "spin");
    assert!(pump_until(&c, "got.length === 1", 5000));
    let id = {
        let list = super::live_workers();
        list.iter()
            .find(|w| w.name == "spin")
            .map(|w| w.id)
            .unwrap()
    };
    s(&c, "w.terminate(); w.postMessage('ignored'); 0");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while super::live_workers().iter().any(|w| w.id == id) {
        assert!(std::time::Instant::now() < end, "the worker kept running");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(pump_until(&c, "true", 50));
    ok(&c, "got.length === 1 && errors.length === 0");
}

#[test]
fn an_uncaught_worker_error_goes_to_its_global_then_its_worker_object() {
    let c = ctx();
    worker_from(
        &c,
        "self.onerror = (msg, file, line, col, err) => { postMessage(['global', typeof msg, err instanceof Error]); }; \
         onmessage = e => { if (e.data === 'cancel') self.onerror = () => true; throw new Error('boom'); };",
        "",
    );
    s(&c, "w.postMessage('throw'); 0");
    assert!(pump_until(
        &c,
        "got.length === 1 && errors.length === 1",
        5000
    ));
    ok(
        &c,
        "got[0][0] === 'global' && got[0][1] === 'string' && got[0][2] === true",
    );
    ok(&c, "errors[0] instanceof ErrorEvent && errors[0].cancelable && errors[0].lineno > 0 \
            && errors[0].filename.startsWith('data:') && errors[0].message.includes('boom') && errors[0].error === null");
    s(&c, "w.postMessage('cancel'); 0");
    for _ in 0..50 {
        let mut stats = crate::ffi::RjsPumpStats::default();
        unsafe { crate::ffi::redjs_pump(c.raw(), 7, &mut stats) };
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    ok(&c, "errors.length === 1");
    s(&c, "w.terminate(); 0");
}

#[test]
fn a_missing_script_is_a_plain_error_event() {
    let c = ctx();
    s(
        &c,
        "globalThis.errors = []; globalThis.w = new Worker('/no/such/worker.js'); \
         w.onerror = e => errors.push(e); 0",
    );
    assert!(pump_until(&c, "errors.length === 1", 5000));
    ok(
        &c,
        "errors[0].constructor === Event && errors[0].type === 'error'",
    );
}

#[test]
fn other_origins_are_refused() {
    let c = ctx();
    ok(
        &c,
        "(() => { try { new Worker('https://example.com/w.js'); return false; } \
            catch (e) { return e instanceof DOMException && e.name === 'SecurityError'; } })()",
    );
    ok(
        &c,
        "(() => { try { new Worker('data:,', { type: 'wrong' }); return false; } \
            catch (e) { return e instanceof TypeError; } })()",
    );
}

#[test]
fn an_unhandled_worker_error_reaches_the_host_handler_on_the_window_thread() {
    let c = ctx();
    crate::errors::set_handler(crate::errors::tests::record as *const core::ffi::c_void);
    let window = std::thread::current().id();
    worker_from(&c, "throw new TypeError('from the worker');", "");
    assert!(pump_until(&c, "errors.length === 1", 5000));
    let key = c.raw() as usize;
    let reports = crate::errors::tests::reports()
        .lock()
        .unwrap()
        .remove(&key)
        .unwrap_or_default();
    let threads = crate::errors::tests::report_threads()
        .lock()
        .unwrap()
        .remove(&key)
        .unwrap_or_default();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].starts_with("TypeError: from the worker"));
    assert_eq!(threads, vec![window]);
    s(&c, "w.terminate(); 0");
}

#[test]
fn import_scripts_runs_in_order_and_fails_as_a_network_error() {
    let c = ctx();
    let a = data_url("self.order = (self.order || []).concat('a');");
    let b = data_url("self.order = (self.order || []).concat('b');");
    worker_from(
        &c,
        &format!(
            "importScripts({a:?}, {b:?}); \
             let failed; try {{ importScripts({a:?}, 'https://example.invalid/script.js'); }} catch (e) {{ failed = e.name; }} \
             postMessage([order.join(), failed]);"
        ),
        "",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0][0] === 'a,b' && got[0][1] === 'NetworkError'");
    s(&c, "w.terminate(); 0");

    s(
        &c,
        &format!(
            "globalThis.m = new Worker({:?}, {{ type: 'module' }}); m.onmessage = e => got.push(e.data); 0",
            data_url("try { importScripts(); postMessage('ran'); } catch (e) { postMessage(e instanceof TypeError); }")
        ),
    );
    assert!(pump_until(&c, "got.length === 2", 5000));
    ok(&c, "got[1] === true");
    s(&c, "m.terminate(); 0");
}

#[test]
fn a_native_completion_wakes_a_sleeping_worker() {
    let c = ctx();
    worker_from(
        &c,
        "onmessage = () => { const t = performance.now(); \
         new Blob(['x'.repeat(1000)]).text().then(() => postMessage(performance.now() - t)); };",
        "",
    );
    s(&c, "w.postMessage(0); 0");
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0] < 500");
    s(&c, "w.terminate(); 0");
}

#[test]
fn a_worker_checkpoints_after_every_task() {
    let c = ctx();
    worker_from(
        &c,
        "const seen = []; \
         setTimeout(() => { seen.push('t1'); Promise.resolve().then(() => seen.push('m1')); }, 0); \
         setTimeout(() => { seen.push('t2'); postMessage(seen.join()); }, 0);",
        "",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0] === 't1,m1,t2'");
    s(&c, "w.terminate(); 0");
}

#[test]
fn the_image_provider_is_asked_and_none_runs_the_source() {
    use std::sync::Mutex;
    static SEEN: Mutex<Vec<(super::ScriptKind, String, String, usize)>> = Mutex::new(Vec::new());
    super::set_script_images(|r| {
        SEEN.lock().unwrap().push((
            r.kind,
            r.url.to_string(),
            r.path.to_string(),
            r.source.len(),
        ));
        None
    });
    let dir = std::env::temp_dir().join(format!("redjs-worker-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let script = "postMessage('from source');";
    std::fs::write(dir.join("sub").join("img-probe.js"), script).unwrap();
    let c = ctx();
    crate::webapi::fsutil::set_roots(c.raw(), dir.to_str().unwrap(), "");
    s(
        &c,
        "globalThis.got = []; globalThis.w = new Worker('/sub/img-probe.js'); w.onmessage = e => got.push(e.data); 0",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0] === 'from source'");
    let seen = SEEN.lock().unwrap().clone();
    assert!(
        seen.iter()
            .any(|(kind, url, path, len)| *kind == super::ScriptKind::Worker
                && url == "app://redjs/sub/img-probe.js"
                && path == "sub/img-probe.js"
                && *len == script.len()),
        "{seen:?}"
    );
    s(&c, "w.terminate(); 0");
    let _ = std::fs::remove_dir_all(dir);
}

fn soak(cycles: usize) -> Option<f64> {
    let c = ctx();
    let script = data_url("onmessage = e => postMessage(e.data + 1);");
    let one = |i: usize| {
        s(
            &c,
            &format!(
                "globalThis.got = []; globalThis.w = new Worker({script:?}); w.onmessage = e => got.push(e.data); \
                 w.postMessage({i}); 0"
            ),
        );
        assert!(pump_until(&c, &format!("got[0] === {}", i + 1), 10_000));
        s(&c, "w.terminate(); w = null; 0");
    };
    for i in 0..10 {
        one(i);
    }
    let settle = || {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !super::live_workers().is_empty() && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        c.gc();
    };
    settle();
    let before = private_bytes();
    for i in 0..cycles {
        one(i);
    }
    settle();
    let after = private_bytes();
    Some((after? as f64 - before? as f64) / cycles as f64)
}

#[cfg(windows)]
fn private_bytes() -> Option<usize> {
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_faults: u32,
        sizes: [usize; 8],
        private_usage: usize,
    }
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    }
    let mut counters = Counters {
        cb: core::mem::size_of::<Counters>() as u32,
        ..Default::default()
    };
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    (ok != 0).then_some(counters.private_usage)
}

#[cfg(not(windows))]
fn private_bytes() -> Option<usize> {
    None
}

#[test]
fn create_and_terminate_cycles_do_not_pile_up() {
    if let Some(per_cycle) = soak(20) {
        assert!(
            per_cycle < 4.0 * 1024.0 * 1024.0,
            "{per_cycle} bytes per cycle"
        );
    }
}

#[test]
#[ignore = "long: 100 worker lifetimes"]
fn create_and_terminate_soak() {
    if let Some(per_cycle) = soak(100) {
        eprintln!("{per_cycle:.0} bytes of private memory per worker lifetime");
        assert!(per_cycle < 512.0 * 1024.0, "{per_cycle} bytes per cycle");
    }
}
