use core::ffi::c_void;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use super::{ExitHook, ImageProvider, InitHook, Shared, WorkerInfo};
use crate::api::Context;
use crate::webapi::messaging::tests::{bound_len, pump_until};
use crate::webapi::testing::{ctx, ok, private_bytes, s};

// The embedder's hooks are set once per process. A test sets its own for the workers its context
// creates (keyed by that context's id) or for one script URL, so tests running at the same time
// never see each other's.

type Hooks<K, V> = Mutex<HashMap<K, Arc<V>>>;

fn init_hooks() -> &'static Hooks<u64, InitHook> {
    static H: OnceLock<Hooks<u64, InitHook>> = OnceLock::new();
    H.get_or_init(Default::default)
}

/// Keyed by the worker's name, so a test reaches the workers its own workers create.
fn exit_hooks() -> &'static Hooks<String, ExitHook> {
    static H: OnceLock<Hooks<String, ExitHook>> = OnceLock::new();
    H.get_or_init(Default::default)
}

fn image_providers() -> &'static Hooks<String, ImageProvider> {
    static H: OnceLock<Hooks<String, ImageProvider>> = OnceLock::new();
    H.get_or_init(Default::default)
}

type PublishHook = dyn Fn(&Shared) + Send + Sync;

fn publish_hooks() -> &'static Hooks<u64, PublishHook> {
    static H: OnceLock<Hooks<u64, PublishHook>> = OnceLock::new();
    H.get_or_init(Default::default)
}

fn max_waits() -> &'static Mutex<HashMap<u64, f64>> {
    static H: OnceLock<Mutex<HashMap<u64, f64>>> = OnceLock::new();
    H.get_or_init(Default::default)
}

fn spawn_failures() -> &'static Mutex<HashSet<u64>> {
    static H: OnceLock<Mutex<HashSet<u64>>> = OnceLock::new();
    H.get_or_init(Default::default)
}

fn install_failures() -> &'static Mutex<HashMap<u64, usize>> {
    static H: OnceLock<Mutex<HashMap<u64, usize>>> = OnceLock::new();
    H.get_or_init(Default::default)
}

pub(super) fn init_hook_for(parent: u64) -> Option<Arc<InitHook>> {
    init_hooks().lock().unwrap().get(&parent).cloned()
}

pub(super) fn exit_hook_for(name: &str) -> Option<Arc<ExitHook>> {
    exit_hooks().lock().unwrap().get(name).cloned()
}

pub(super) fn image_provider_for(url: &str) -> Option<Arc<ImageProvider>> {
    image_providers().lock().unwrap().get(url).cloned()
}

pub(super) fn after_publish(shared: &Shared) {
    let hook = publish_hooks()
        .lock()
        .unwrap()
        .get(&shared.info.parent)
        .cloned();
    if let Some(hook) = hook {
        hook(shared);
    }
}

pub(super) fn max_wait_ms(parent: u64) -> Option<f64> {
    max_waits().lock().unwrap().get(&parent).copied()
}

pub(super) fn spawn_fails(parent: u64) -> bool {
    spawn_failures().lock().unwrap().contains(&parent)
}

pub(super) fn install_failed(parent: u64) {
    *install_failures()
        .lock()
        .unwrap()
        .entry(parent)
        .or_default() += 1;
}

fn context_id(c: &Context) -> u64 {
    crate::context::id_of(c.raw()).unwrap().0
}

/// Undoes a test's own hooks when it ends, passed or not.
struct Unhook(u64);

impl Drop for Unhook {
    fn drop(&mut self) {
        init_hooks().lock().unwrap().remove(&self.0);
        publish_hooks().lock().unwrap().remove(&self.0);
        max_waits().lock().unwrap().remove(&self.0);
        spawn_failures().lock().unwrap().remove(&self.0);
    }
}

/// The workers `c` made whose thread has not ended.
fn live_children(c: &Context) -> usize {
    let parent = context_id(c);
    super::live_workers()
        .iter()
        .filter(|w| w.parent == parent)
        .count()
}

/// Waits until every worker `c` made has ended its thread.
fn settle(c: &Context) {
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while live_children(c) > 0 {
        assert!(std::time::Instant::now() < end, "a worker kept running");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn pump(c: &Context) {
    let mut stats = crate::ffi::RjsPumpStats::default();
    unsafe { crate::ffi::redjs_pump(c.raw(), 7, &mut stats) };
}

/// Pumps `c` for `ms`, letting late deliveries arrive.
fn pump_for(c: &Context, ms: u64) {
    let end = std::time::Instant::now() + Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        pump(c);
        std::thread::sleep(Duration::from_millis(2));
    }
}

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
fn a_worker_has_the_keyed_promise_combinators() {
    let c = ctx();
    worker_from(
        &c,
        "Promise.all([Promise.allKeyed({ a: 1, b: Promise.resolve(2) }), \
          Promise.allSettledKeyed({ no: Promise.reject(new Error('e')) })]) \
          .then(([all, settled]) => postMessage(JSON.stringify([all, settled.no.status, settled.no.reason.message])));",
        "keyed",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    assert_eq!(s(&c, "got[0]"), r#"[{"a":1,"b":2},"rejected","e"]"#);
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
fn a_window_blob_url_loads_in_a_worker_of_its_origin() {
    let c = ctx();
    s(
        &c,
        "globalThis.got = []; globalThis.u = URL.createObjectURL(new Blob(['payload'])); \
         globalThis.lib = URL.createObjectURL(new Blob(['self.imported = true;'])); \
         const script = `importScripts(${JSON.stringify(lib)}); \
            fetch(${JSON.stringify(u)}).then(r => r.text()).then(t => postMessage([imported, t]), e => postMessage('failed ' + e));`; \
         globalThis.w = new Worker(URL.createObjectURL(new Blob([script]))); w.onmessage = e => got.push(e.data); 0",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0][0] === true && got[0][1] === 'payload'");
    s(&c, "w.terminate(); 0");
}

/// `fetch(url)` in `c`: its text, or `refused`.
fn fetched(c: &Context, url: &str) -> String {
    s(
        c,
        &format!(
            "globalThis.fetched = null; fetch({url:?}).then(r => r.text()).then(t => fetched = t, () => fetched = 'refused'); 0"
        ),
    );
    assert!(pump_until(c, "fetched !== null", 5000));
    s(c, "fetched")
}

#[test]
fn a_blob_url_serves_only_its_makers_origin() {
    let c = ctx();
    let other = ctx();
    crate::webapi::origin::set(
        other.raw(),
        crate::webapi::origin::Origin::parse("app://elsewhere"),
    );
    let url = s(&c, "URL.createObjectURL(new Blob(['postMessage(1);']))");
    assert_eq!(fetched(&other, &url), "refused");
    s(
        &other,
        &format!(
            "location.origin = 'app://redjs'; URL.revokeObjectURL({url:?}); \
             globalThis.got = []; globalThis.errors = []; globalThis.w = new Worker({url:?}); \
             w.onmessage = e => got.push(e.data); w.onerror = e => errors.push(e); 0"
        ),
    );
    assert!(pump_until(&other, "errors.length === 1", 5000));
    settle(&other);
    pump_for(&other, 20);
    ok(
        &other,
        "errors[0].constructor === Event && got.length === 0",
    );
    assert_eq!(fetched(&other, &url), "refused");
    assert_eq!(fetched(&c, &url), "postMessage(1);");
}

#[test]
fn a_data_url_worker_is_of_no_other_origin() {
    let c = ctx();
    s(
        &c,
        "globalThis.heard = []; globalThis.bc = new BroadcastChannel('opaque'); bc.onmessage = e => heard.push(e.data); \
         globalThis.u = URL.createObjectURL(new Blob(['self.imported = true;'])); 0",
    );
    let url = s(&c, "u");
    let script = format!(
        "const bc = new BroadcastChannel('opaque'); bc.onmessage = e => postMessage('heard ' + e.data); \
         onmessage = () => {{ bc.postMessage('from the worker'); \
           let imported; try {{ importScripts({url:?}); imported = 'ran'; }} catch (e) {{ imported = e.name; }} \
           URL.revokeObjectURL({url:?}); \
           fetch({url:?}).then(() => 'fetched', () => 'refused').then(f => postMessage([imported, f])); }}; \
         postMessage('ready');"
    );
    s(
        &c,
        &format!(
            "globalThis.got = []; globalThis.twin = []; globalThis.w = new Worker({0:?}); w.onmessage = e => got.push(e.data); \
             globalThis.v = new Worker({0:?}); v.onmessage = e => twin.push(e.data); 0",
            data_url(&script)
        ),
    );
    assert!(pump_until(
        &c,
        "got.length === 1 && twin.length === 1",
        5000
    ));
    s(&c, "bc.postMessage('from the window'); w.postMessage(0); 0");
    assert!(pump_until(&c, "got.length === 2", 5000));
    pump_for(&c, 50);
    ok(
        &c,
        "got[1][0] === 'NetworkError' && got[1][1] === 'refused'",
    );
    ok(&c, "heard.length === 0 && twin.length === 1");
    assert_eq!(fetched(&c, &url), "self.imported = true;");
    s(&c, "w.terminate(); v.terminate(); 0");
}

#[test]
fn a_rewritten_location_origin_does_not_move_a_window() {
    let dir = std::env::temp_dir().join(format!("redjs-origin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("bc.js"),
        "const bc = new BroadcastChannel('held'); bc.onmessage = e => bc.postMessage('echo ' + e.data); postMessage('ready');",
    )
    .unwrap();
    let c = ctx();
    crate::webapi::fsutil::set_roots(c.raw(), dir.to_str().unwrap(), "");
    s(
        &c,
        "location.origin = 'app://elsewhere'; \
         globalThis.got = []; globalThis.heard = []; globalThis.bc = new BroadcastChannel('held'); \
         bc.onmessage = e => heard.push(e.data); globalThis.w = new Worker('/bc.js'); w.onmessage = e => got.push(e.data); 0",
    );
    assert!(pump_until(&c, "got.length === 1", 5000));
    s(&c, "bc.postMessage('hi'); 0");
    assert!(pump_until(&c, "heard.length === 1", 5000));
    ok(
        &c,
        "heard[0] === 'echo hi' && URL.createObjectURL(new Blob([])).startsWith('blob:app://redjs/')",
    );
    s(&c, "w.terminate(); 0");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn close_drops_the_tasks_its_pump_had_already_taken() {
    let c = ctx();
    worker_from(
        &c,
        "for (const tag of ['a', 'b']) { const r = new FileReader(); \
           r.onloadstart = () => { postMessage(tag); close(); }; r.readAsText(new Blob(['x'])); }",
        "",
    );
    assert!(pump_until(&c, "got.length >= 1", 5000));
    settle(&c);
    pump_for(&c, 50);
    ok(&c, "got.length === 1");
}

#[test]
fn a_worker_name_may_hold_a_nul() {
    let c = ctx();
    worker_from(&c, "postMessage(name);", "a\0b");
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0] === 'a\\0b'");
    s(&c, "w.terminate(); 0");
}

#[test]
fn a_worker_whose_thread_cannot_be_made_fails_to_load() {
    let c = ctx();
    let _unhook = Unhook(context_id(&c));
    spawn_failures().lock().unwrap().insert(context_id(&c));
    worker_from(&c, "postMessage('ran');", "");
    assert!(pump_until(&c, "errors.length === 1", 5000));
    pump_for(&c, 20);
    ok(&c, "errors[0].constructor === Event && got.length === 0");
    assert_eq!(live_children(&c), 0);
    assert_eq!(bound_len(&c), 0, "its Worker is not kept alive");
}

/// A WebSocket server for one connection, on loopback. Its port, and a channel that hears when
/// the client's end of the connection goes.
fn serve_socket() -> (u16, std::sync::mpsc::Receiver<()>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (gone, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut sock, _)) = listener.accept() else {
            return;
        };
        let mut head = Vec::new();
        let mut buf = [0u8; 4096];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match sock.read(&mut buf) {
                Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let key = head
            .lines()
            .find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| value.trim().to_string())
            })
            .unwrap_or_default();
        let answer = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            crate::webapi::websocket::accept_key(&key)
        );
        if sock.write_all(answer.as_bytes()).is_err() {
            return;
        }
        while matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
        let _ = gone.send(());
    });
    (port, heard)
}

#[test]
fn terminating_a_worker_cuts_its_web_sockets() {
    let (port, gone) = serve_socket();
    let c = ctx();
    worker_from(
        &c,
        &format!(
            "const ws = new WebSocket('ws://127.0.0.1:{port}/'); ws.onopen = () => postMessage('open'); \
             ws.onerror = () => postMessage('error');"
        ),
        "",
    );
    assert!(pump_until(&c, "got.length === 1", 10_000));
    ok(&c, "got[0] === 'open'");
    s(&c, "w.terminate(); 0");
    assert!(
        gone.recv_timeout(Duration::from_secs(20)).is_ok(),
        "the connection outlived its worker"
    );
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
fn deferred_compilation_wakes_a_sleeping_worker() {
    let c = ctx();
    if c.global_get("WebAssembly").unwrap().is_undefined() {
        return;
    }
    worker_from(
        &c,
        "onmessage = async () => {
            const bytes = new Uint8Array([0,97,115,109,1,0,0,0,1,7,1,96,2,127,127,1,127,3,2,1,0,7,7,1,3,97,100,100,0,0,10,9,1,7,0,32,0,32,1,106,11]);
            const start = performance.now();
            for (let k=0; k<3; k++) await WebAssembly.compile(bytes);
            postMessage(performance.now() - start);
        };",
        "",
    );
    s(&c, "w.postMessage(0); 0");
    assert!(pump_until(&c, "got.length === 1", 10000));
    s(&c, "w.terminate(); 0");
    ok(&c, "got[0] < 750");
}

#[test]
fn a_native_completion_wakes_a_sleeping_worker() {
    let c = ctx();
    let _unhook = Unhook(context_id(&c));
    // Nothing but the completion itself wakes this worker before its timer, a minute away.
    max_waits()
        .lock()
        .unwrap()
        .insert(context_id(&c), 120_000.0);
    worker_from(
        &c,
        "setTimeout(() => postMessage('timer'), 60000); \
         onmessage = () => { const t = performance.now(); \
         new Blob(['x'.repeat(1000)]).text().then(() => postMessage(performance.now() - t)); };",
        "",
    );
    s(&c, "w.postMessage(0); 0");
    assert!(pump_until(&c, "got.length === 1", 40_000));
    ok(&c, "typeof got[0] === 'number' && got[0] < 30000");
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
    static SEEN: Mutex<Vec<(super::ScriptKind, String, String, usize)>> = Mutex::new(Vec::new());
    const URL: &str = "app://redjs/sub/img-probe.js";
    image_providers().lock().unwrap().insert(
        URL.to_string(),
        Arc::new(|r: &super::ScriptRequest<'_>| {
            SEEN.lock().unwrap().push((
                r.kind,
                r.url.to_string(),
                r.path.to_string(),
                r.source.len(),
            ));
            None
        }),
    );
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
    image_providers().lock().unwrap().remove(URL);
    assert!(
        seen.iter()
            .any(|(kind, url, path, len)| *kind == super::ScriptKind::Worker
                && url == URL
                && path == "sub/img-probe.js"
                && *len == script.len()),
        "{seen:?}"
    );
    s(&c, "w.terminate(); 0");
    let _ = std::fs::remove_dir_all(dir);
}

/// One worker life on `c`: create, one round trip, terminate.
fn cycle(c: &Context, i: usize) {
    let script = data_url("onmessage = e => postMessage(e.data + 1);");
    s(
        c,
        &format!(
            "globalThis.got = []; globalThis.w = new Worker({script:?}); w.onmessage = e => got.push(e.data); \
             w.postMessage({i}); 0"
        ),
    );
    assert!(pump_until(c, &format!("got[0] === {}", i + 1), 10_000));
    s(c, "w.terminate(); w = null; 0");
}

/// Private bytes per worker life. The whole process is measured: run it alone.
fn soak(cycles: usize) -> Option<f64> {
    let c = ctx();
    for i in 0..10 {
        cycle(&c, i);
    }
    settle(&c);
    c.gc();
    let before = private_bytes();
    for i in 0..cycles {
        cycle(&c, i);
    }
    settle(&c);
    c.gc();
    let after = private_bytes();
    Some((after? as f64 - before? as f64) / cycles as f64)
}

/// A host object whose heap dropping it counts.
struct Probe(Arc<AtomicUsize>);

impl Drop for Probe {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn create_and_terminate_cycles_do_not_pile_up() {
    const CYCLES: usize = 20;
    let c = ctx();
    let _unhook = Unhook(context_id(&c));
    let made = Arc::new(AtomicUsize::new(0));
    let freed = Arc::new(AtomicUsize::new(0));
    let (m, f) = (Arc::clone(&made), Arc::clone(&freed));
    init_hooks().lock().unwrap().insert(
        context_id(&c),
        Arc::new(move |_: &WorkerInfo, g: *mut c_void| unsafe {
            static CLASS: OnceLock<usize> = OnceLock::new();
            let class = *CLASS
                .get_or_init(|| crate::webapi::util::make_host_class::<Probe>("Probe") as usize)
                as crate::capi::JSClassRef;
            let probe = crate::webapi::util::host_create(g, class, 0, Probe(Arc::clone(&f)));
            crate::webapi::util::define(g, crate::glue::rjs_global(g), "probe", probe, 0);
            m.fetch_add(1, Ordering::SeqCst);
        }),
    );
    for i in 0..CYCLES {
        cycle(&c, i);
    }
    settle(&c);
    assert_eq!(made.load(Ordering::SeqCst), CYCLES);
    assert_eq!(
        freed.load(Ordering::SeqCst),
        CYCLES,
        "every worker's heap was torn down"
    );
    pump_for(&c, 20);
    assert_eq!(bound_len(&c), 0, "no Worker object is kept alive");
    let parent = context_id(&c);
    assert!(!super::registry()
        .lock()
        .unwrap()
        .open
        .values()
        .any(|w| w.info.parent == parent));
}

#[test]
fn a_worker_terminated_before_its_global_exists_ends_quietly() {
    let c = ctx();
    let _unhook = Unhook(context_id(&c));
    let ran = Arc::new(AtomicUsize::new(0));
    let r = Arc::clone(&ran);
    publish_hooks().lock().unwrap().insert(
        context_id(&c),
        Arc::new(move |shared: &Shared| {
            shared.terminate();
            r.fetch_add(1, Ordering::SeqCst);
        }),
    );
    worker_from(&c, "postMessage('ran');", "early");
    settle(&c);
    pump_for(&c, 50);
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    ok(&c, "got.length === 0 && errors.length === 0");
    assert_eq!(
        install_failures().lock().unwrap().get(&context_id(&c)),
        None,
        "nothing said its global could not be installed"
    );
    assert_eq!(bound_len(&c), 0);
}

#[test]
fn terminate_all_drops_what_its_workers_sent() {
    let c = ctx();
    s(
        &c,
        &format!(
            "globalThis.got = []; globalThis.errors = []; \
             globalThis.busy = new Worker({:?}); globalThis.done = new Worker({:?}); \
             for (const w of [busy, done]) {{ w.onmessage = e => got.push(e.data); w.onerror = e => errors.push(e); }} 0",
            data_url("for (let i = 0; i < 100; i++) postMessage(i); for (;;) {}"),
            data_url("for (let i = 0; i < 100; i++) postMessage(i); close();"),
        ),
    );
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while live_children(&c) != 1 || !unsafe { crate::webapi::messaging::has_tasks(c.raw()) } {
        assert!(std::time::Instant::now() < end, "the workers never posted");
        std::thread::sleep(Duration::from_millis(2));
    }
    // The busy one has posted, too, once its first message is queued here.
    std::thread::sleep(Duration::from_millis(50));
    super::terminate_all(c.raw());
    settle(&c);
    pump_for(&c, 50);
    ok(&c, "got.length === 0 && errors.length === 0");
    assert_eq!(bound_len(&c), 0);
}

#[test]
fn an_unhandled_rejection_in_a_worker_is_reported_but_not_an_error_event() {
    let c = ctx();
    crate::errors::set_handler(crate::errors::tests::record as *const c_void);
    let window = std::thread::current().id();
    worker_from(
        &c,
        "addEventListener('unhandledrejection', e => { postMessage('saw ' + (e.reason.message || e.reason)); \
           if (e.reason.message === 'quiet') e.preventDefault(); }); \
         Promise.reject(new Error('quiet')); \
         setTimeout(() => Promise.reject(new TypeError('loud')), 10); \
         setTimeout(() => Promise.reject(42), 20);",
        "rejecting",
    );
    assert!(pump_until(&c, "got.length === 3", 5000));
    let key = c.raw() as usize;
    let end = std::time::Instant::now() + Duration::from_secs(5);
    let reports = loop {
        pump(&c);
        let n = crate::errors::tests::reports()
            .lock()
            .unwrap()
            .get(&key)
            .map_or(0, Vec::len);
        if n >= 2 || std::time::Instant::now() > end {
            break crate::errors::tests::reports()
                .lock()
                .unwrap()
                .remove(&key)
                .unwrap_or_default();
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let threads = crate::errors::tests::report_threads()
        .lock()
        .unwrap()
        .remove(&key)
        .unwrap_or_default();
    let headers: Vec<&str> = reports
        .iter()
        .map(|r| r.split('\u{1}').next().unwrap())
        .collect();
    assert_eq!(
        headers,
        vec![
            "TypeError: [worker rejecting] loud",
            "[worker rejecting] 42"
        ]
    );
    assert_eq!(threads, vec![window, window]);
    ok(
        &c,
        "got.sort().join() === 'saw 42,saw loud,saw quiet' && errors.length === 0",
    );
    s(&c, "w.terminate(); 0");
}

#[test]
fn a_panic_on_a_worker_thread_lets_go_of_the_worker() {
    let c = ctx();
    let _unhook = Unhook(context_id(&c));
    let freed = Arc::new(AtomicUsize::new(0));
    let f = Arc::clone(&freed);
    init_hooks().lock().unwrap().insert(
        context_id(&c),
        Arc::new(move |_: &WorkerInfo, g: *mut c_void| unsafe {
            let class = crate::webapi::util::make_host_class::<Probe>("Probe");
            let probe = crate::webapi::util::host_create(g, class, 0, Probe(Arc::clone(&f)));
            crate::webapi::util::define(g, crate::glue::rjs_global(g), "probe", probe, 0);
            panic!("from the init hook")
        }),
    );
    worker_from(&c, "postMessage('ran');", "panics");
    assert!(pump_until(&c, "errors.length === 1", 5000));
    settle(&c);
    assert_eq!(freed.load(Ordering::SeqCst), 1, "its heap was torn down");
    pump_for(&c, 20);
    ok(&c, "errors[0].constructor === Event && got.length === 0");
    assert_eq!(bound_len(&c), 0, "its Worker is not kept alive");
    let parent = context_id(&c);
    assert!(!super::registry()
        .lock()
        .unwrap()
        .open
        .values()
        .any(|w| w.info.parent == parent));
}

#[test]
fn a_module_worker_from_a_url_with_imports_is_a_load_failure() {
    let c = ctx();
    s(
        &c,
        &format!(
            "globalThis.got = []; globalThis.errors = []; \
             globalThis.m = new Worker({:?}, {{ type: 'module' }}); m.onerror = e => errors.push(e); \
             globalThis.n = new Worker({:?}, {{ type: 'module' }}); n.onerror = e => errors.push(e); \
             n.onmessage = e => got.push(e.data); 0",
            data_url("import { x } from './x.js'; postMessage(x);"),
            data_url("JSON.parse('{'); postMessage('unreachable');"),
        ),
    );
    assert!(pump_until(&c, "errors.length === 2", 5000));
    ok(&c, "errors.filter(e => e.constructor === Event).length === 1 \
            && errors.filter(e => e instanceof ErrorEvent && e.message.includes('SyntaxError')).length === 1 \
            && got.length === 0");
    s(&c, "n.terminate(); 0");
    settle(&c);
}

#[test]
fn a_module_worker_from_a_url_runs_as_a_module_body() {
    let c = ctx();
    s(
        &c,
        &format!(
            "globalThis.got = []; globalThis.errors = []; \
             globalThis.m = new Worker({:?}, {{ type: 'module' }}); \
             m.onmessage = e => got.push(e.data); m.onerror = e => errors.push(e); 0",
            data_url(
                "#!/usr/bin/env worker\n\
                 var hidden = 1;\n\
                 const n = await Promise.resolve(41);\n\
                 postMessage([n + 1, this === undefined, 'hidden' in self, (function () { return this; })() === undefined]);\n\
                 await null;\n\
                 throw new Error('late');"
            ),
        ),
    );
    assert!(pump_until(
        &c,
        "got.length === 1 && errors.length === 1",
        5000
    ));
    ok(
        &c,
        "got[0].join() === '42,true,false,true' && errors[0] instanceof ErrorEvent \
         && errors[0].message.includes('late') && errors[0].lineno === 6",
    );
    s(&c, "m.terminate(); 0");
    settle(&c);
}

#[test]
fn a_module_worker_from_a_url_reports_the_column_its_text_has() {
    let c = ctx();
    let text = data_url("null.missing;");
    s(
        &c,
        &format!(
            "globalThis.errors = []; \
             globalThis.m = new Worker({text:?}, {{ type: 'module' }}); m.onerror = e => errors.push(['module', e.lineno, e.colno]); \
             globalThis.n = new Worker({text:?}); n.onerror = e => errors.push(['classic', e.lineno, e.colno]); 0",
        ),
    );
    assert!(pump_until(&c, "errors.length === 2", 5000));
    ok(
        &c,
        "errors[0][1] === 1 && errors[0][2] > 0 && errors[0][1] === errors[1][1] && errors[0][2] === errors[1][2]",
    );
    s(&c, "m.terminate(); n.terminate(); 0");
    settle(&c);
}

/// What the exit hook saw: per worker name, the context id and whether it was still live then.
type Exits = Arc<Mutex<HashMap<String, Vec<(crate::context::ContextId, bool)>>>>;

/// Hooks the exit of the workers with these names; undone when dropped.
struct ExitWatch {
    names: Vec<String>,
    seen: Exits,
}

impl ExitWatch {
    fn new(names: &[&str]) -> ExitWatch {
        let seen: Exits = Default::default();
        for name in names {
            let seen = Arc::clone(&seen);
            exit_hooks().lock().unwrap().insert(
                name.to_string(),
                Arc::new(move |info: &WorkerInfo, id| {
                    seen.lock()
                        .unwrap()
                        .entry(info.name.clone())
                        .or_default()
                        .push((id, crate::context::is_live(id)));
                }),
            );
        }
        ExitWatch {
            names: names.iter().map(|n| n.to_string()).collect(),
            seen,
        }
    }

    /// Waits for the hook to have run for `name`; its id, which must have been live then.
    fn exited(&self, name: &str) -> crate::context::ContextId {
        let end = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(calls) = self.seen.lock().unwrap().get(name) {
                assert_eq!(calls.len(), 1, "the exit hook ran once for {name}");
                let (id, live) = calls[0];
                assert!(live, "the context still existed in the exit hook");
                return id;
            }
            assert!(
                std::time::Instant::now() < end,
                "the exit hook never ran for {name}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for ExitWatch {
    fn drop(&mut self) {
        let mut hooks = exit_hooks().lock().unwrap();
        for name in &self.names {
            hooks.remove(name);
        }
    }
}

/// Waits until context `id` is gone.
fn gone(id: crate::context::ContextId) {
    let end = std::time::Instant::now() + Duration::from_secs(20);
    while crate::context::is_live(id) {
        assert!(
            std::time::Instant::now() < end,
            "context {id:?} outlived its worker"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn the_exit_hook_runs_when_a_worker_is_terminated() {
    let c = ctx();
    let exits = ExitWatch::new(&["exit-terminated"]);
    worker_from(&c, "postMessage('up');", "exit-terminated");
    assert!(pump_until(&c, "got.length === 1", 5000));
    assert!(exits.seen.lock().unwrap().is_empty());
    s(&c, "w.terminate(); 0");
    let id = exits.exited("exit-terminated");
    assert_ne!(
        id.0,
        context_id(&c),
        "the hook gets the worker's own context"
    );
    settle(&c);
    gone(id);
}

#[test]
fn the_exit_hook_runs_when_a_worker_closes_itself() {
    let c = ctx();
    let exits = ExitWatch::new(&["exit-closed"]);
    worker_from(&c, "postMessage('up'); close();", "exit-closed");
    let id = exits.exited("exit-closed");
    settle(&c);
    gone(id);
    pump_for(&c, 20);
    ok(&c, "got.length === 1 && errors.length === 0");
}

#[test]
fn the_exit_hook_runs_for_a_worker_whose_parent_goes_away() {
    let c = ctx();
    let exits = ExitWatch::new(&["exit-outer", "exit-inner"]);
    let inner = "postMessage('inner up');";
    let outer = format!(
        "const n = new Worker(URL.createObjectURL(new Blob([{inner:?}])), {{ name: 'exit-inner' }}); \
         n.onmessage = e => postMessage(e.data);"
    );
    worker_from(&c, &outer, "exit-outer");
    assert!(pump_until(&c, "got.length === 1", 5000));
    s(&c, "w.terminate(); 0");
    let outer = exits.exited("exit-outer");
    let inner = exits.exited("exit-inner");
    assert_ne!(outer, inner);
    settle(&c);
    gone(outer);
    gone(inner);
}

#[test]
fn the_exit_hook_runs_for_a_worker_stopped_before_its_init_hook() {
    let c = ctx();
    let _unhook = Unhook(context_id(&c));
    let exits = ExitWatch::new(&["exit-early"]);
    let inits = Arc::new(AtomicUsize::new(0));
    let i = Arc::clone(&inits);
    init_hooks().lock().unwrap().insert(
        context_id(&c),
        Arc::new(move |_: &WorkerInfo, _: *mut c_void| {
            i.fetch_add(1, Ordering::SeqCst);
        }),
    );
    publish_hooks().lock().unwrap().insert(
        context_id(&c),
        Arc::new(|shared: &Shared| shared.terminate()),
    );
    worker_from(&c, "postMessage('ran');", "exit-early");
    let id = exits.exited("exit-early");
    settle(&c);
    gone(id);
    assert_eq!(inits.load(Ordering::SeqCst), 0);
}

#[test]
fn the_init_hook_runs_javascript_in_the_worker_before_its_script() {
    let c = ctx();
    let _unhook = Unhook(context_id(&c));
    init_hooks().lock().unwrap().insert(
        context_id(&c),
        Arc::new(|_: &WorkerInfo, g: *mut c_void| unsafe {
            let src = "globalThis.fromHook = Promise.resolve([1, 2, 3].map((n) => n * 2).join());";
            let url = "hook.js";
            let mut out = 0u64;
            let status = crate::glue::rjs_eval8(
                g,
                src.as_ptr(),
                src.len(),
                url.as_ptr(),
                url.len(),
                &mut out,
            );
            assert_eq!(status, 0, "the hook's script ran");
        }),
    );
    worker_from(&c, "fromHook.then((v) => postMessage(v));", "hooked");
    assert!(pump_until(&c, "got.length === 1", 5000));
    ok(&c, "got[0] === '2,4,6' && errors.length === 0");
    s(&c, "w.terminate(); 0");
}

#[test]
#[ignore = "long: 100 worker lifetimes"]
fn create_and_terminate_soak() {
    if let Some(per_cycle) = soak(100) {
        eprintln!("{per_cycle:.0} bytes of private memory per worker lifetime");
        assert!(per_cycle < 512.0 * 1024.0, "{per_cycle} bytes per cycle");
    }
}
