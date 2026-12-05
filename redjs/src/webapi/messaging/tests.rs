use core::ffi::c_void;
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Weak};

use super::PortCore;
use crate::api::Context;
use crate::webapi::testing::{ctx, ok, s};

thread_local! {
    static COLLECT_BEFORE_EVENT: Cell<bool> = const { Cell::new(false) };
    static SURVIVED: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
}

/// Runs between the decoding of a message and the making of its event. Armed, it collects the
/// heap there and records whether each transferred port's object was kept.
pub(super) unsafe fn before_event(g: *mut c_void, ports: &[u64]) {
    if !COLLECT_BEFORE_EVENT.with(|c| c.get()) {
        return;
    }
    crate::glue::rjs_gc(g, 0);
    let kept: Vec<bool> = ports
        .iter()
        .map(|&p| crate::glue::rjs_marked_by_last_collection(g, p) == 1)
        .collect();
    SURVIVED.with(|s| s.borrow_mut().extend(kept));
}

/// How many objects `c` keeps alive for their ports.
pub(crate) fn bound_len(c: &Context) -> usize {
    super::inbox(c.raw()).map_or(0, |i| i.bound.lock().unwrap().len())
}

/// The state of the MessagePort `expr` evaluates to.
fn core_of(c: &Context, expr: &str) -> Weak<PortCore> {
    let v = c.eval(expr).unwrap();
    let h = unsafe { super::handle(c.raw(), v.0) }.expect("a MessagePort");
    Arc::downgrade(h.core.as_ref().expect("an attached MessagePort"))
}

fn pump(c: &Context) {
    let mut stats = crate::ffi::RjsPumpStats::default();
    unsafe { crate::ffi::redjs_pump(c.raw(), 7, &mut stats) };
}

/// Pumps `c` until `cond` holds, for at most `ms`.
pub(crate) fn pump_until(c: &Context, cond: &str, ms: u64) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    loop {
        pump(c);
        if s(c, cond) == "true" {
            return true;
        }
        if std::time::Instant::now() >= end {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn buffer_data(c: &Context, expr: &str) -> usize {
    let v = c.eval(expr).unwrap();
    c.arraybuffer_info(v).unwrap().data as usize
}

#[test]
fn channel_delivers_in_order_once_started() {
    let c = ctx();
    s(
        &c,
        "globalThis.got = []; const ch = new MessageChannel(); globalThis.ch = ch; \
           ch.port2.addEventListener('message', e => got.push(e.data)); \
           for (let i = 0; i < 5; i++) ch.port1.postMessage(i); 0",
    );
    pump(&c);
    pump(&c);
    ok(&c, "got.length === 0");
    s(&c, "ch.port2.start(); 0");
    assert!(pump_until(&c, "got.length === 5", 2000));
    ok(&c, "got.join() === '0,1,2,3,4'");
}

#[test]
fn onmessage_starts_the_port_and_events_are_message_events() {
    let c = ctx();
    s(
        &c,
        "globalThis.got = []; const ch = new MessageChannel(); \
           ch.port1.onmessage = e => got.push(e); ch.port2.postMessage({ a: [1, 2] }); 0",
    );
    assert!(pump_until(&c, "got.length === 1", 2000));
    ok(&c, "got[0] instanceof MessageEvent && got[0].isTrusted && got[0].data.a[1] === 2 \
            && Array.isArray(got[0].ports) && got[0].ports.length === 0 && Object.isFrozen(got[0].ports)");
}

#[test]
fn close_stops_delivery_both_ways() {
    let c = ctx();
    s(
        &c,
        "globalThis.got = []; const ch = new MessageChannel(); \
           ch.port1.onmessage = e => got.push(1); ch.port2.onmessage = e => got.push(2); \
           ch.port2.close(); ch.port1.postMessage('x'); ch.port2.postMessage('y'); 0",
    );
    for _ in 0..5 {
        pump(&c);
    }
    ok(&c, "got.length === 0");
}

#[test]
fn transferred_port_keeps_its_queued_messages() {
    let c = ctx();
    s(&c, "globalThis.got = []; const outer = new MessageChannel(), inner = new MessageChannel(); \
           inner.port1.postMessage('a'); inner.port1.postMessage('b'); \
           outer.port2.onmessage = e => { const p = e.ports[0]; p.onmessage = m => got.push(m.data); }; \
           outer.port1.postMessage('take', [inner.port2]); globalThis.inner = inner; 0");
    assert!(pump_until(&c, "got.length === 2", 2000));
    ok(&c, "got.join() === 'a,b'");
    ok(
        &c,
        "(() => { try { inner.port2.postMessage(1); return true; } catch { return false; } })()",
    );
}

#[test]
fn uncloneable_messages_throw_and_send_nothing() {
    let c = ctx();
    s(
        &c,
        "globalThis.got = []; const ch = new MessageChannel(); globalThis.ch = ch; \
           ch.port2.onmessage = e => got.push(e.data); 0",
    );
    ok(
        &c,
        "(() => { try { ch.port1.postMessage(new Proxy({}, {})); return false; } \
            catch (e) { return e instanceof DOMException && e.name === 'DataCloneError'; } })()",
    );
    ok(
        &c,
        "(() => { try { ch.port1.postMessage({ f() {} }); return false; } \
            catch (e) { return e instanceof DOMException && e.name === 'DataCloneError'; } })()",
    );
    ok(&c, "(() => { const b = new ArrayBuffer(8); try { ch.port1.postMessage([b, () => 1], [b]); return false; } \
            catch (e) { return e.name === 'DataCloneError' && b.byteLength === 8; } })()");
    ok(
        &c,
        "(() => { try { ch.port1.postMessage(1, [ch.port1]); return false; } \
            catch (e) { return e.name === 'DataCloneError'; } })()",
    );
    for _ in 0..5 {
        pump(&c);
    }
    ok(&c, "got.length === 0");
}

#[test]
fn array_buffer_transfer_moves_the_bytes_without_a_copy() {
    let c = ctx();
    s(
        &c,
        "globalThis.src = new Uint8Array([1, 2, 3, 4]).buffer; 0",
    );
    let before = buffer_data(&c, "src");
    s(
        &c,
        "globalThis.dst = structuredClone(src, { transfer: [src] }); 0",
    );
    ok(
        &c,
        "src.byteLength === 0 && dst.byteLength === 4 && new Uint8Array(dst)[3] === 4",
    );
    assert_eq!(buffer_data(&c, "dst"), before);

    s(&c, "globalThis.got = []; const ch = new MessageChannel(); globalThis.ch = ch; \
           ch.port2.onmessage = e => got.push(e.data); globalThis.big = new ArrayBuffer(1 << 16); 0");
    let sent = buffer_data(&c, "big");
    s(&c, "ch.port1.postMessage(big, [big]); 0");
    ok(&c, "big.byteLength === 0");
    assert!(pump_until(&c, "got.length === 1", 2000));
    assert_eq!(buffer_data(&c, "got[0]"), sent);
}

#[test]
fn transfer_lists_refuse_duplicates_and_detached_buffers() {
    let c = ctx();
    ok(&c, "(() => { const b = new ArrayBuffer(4); try { structuredClone(b, { transfer: [b, b] }); return false; } \
            catch (e) { return e.name === 'DataCloneError' && b.byteLength === 4; } })()");
    ok(&c, "(() => { const b = new ArrayBuffer(4); structuredClone(b, { transfer: [b] }); \
            try { structuredClone(b, { transfer: [b] }); return false; } catch (e) { return e.name === 'DataCloneError'; } })()");
    ok(&c, "(() => { const ch = new MessageChannel(), b = new ArrayBuffer(4); \
            try { ch.port1.postMessage(b, { transfer: [b, b] }); return false; } catch (e) { return e.name === 'DataCloneError'; } })()");
}

#[test]
fn ports_are_not_constructible_and_not_cloneable() {
    let c = ctx();
    ok(&c, "(() => { try { new MessagePort(); return false; } catch (e) { return e instanceof TypeError; } })()");
    ok(&c, "(() => { const ch = new MessageChannel(); try { structuredClone(ch.port1); return false; } \
            catch (e) { return e.name === 'DataCloneError'; } })()");
    ok(&c, "new MessageChannel().port1 instanceof EventTarget");
}

#[test]
fn transferred_ports_outlive_a_collection_before_their_event() {
    let c = ctx();
    s(
        &c,
        "globalThis.got = []; globalThis.echoed = []; const ch = new MessageChannel(); globalThis.ch = ch; \
         globalThis.pairs = Array.from({ length: 8 }, () => new MessageChannel()); \
         pairs.forEach((p, i) => p.port1.onmessage = e => echoed.push(i + ':' + e.data)); \
         ch.port2.onmessage = e => { got.push(e.ports.length); e.ports.forEach((p, i) => p.postMessage('back' + i)); }; \
         ch.port1.postMessage(null, pairs.map(p => p.port2)); 0",
    );
    COLLECT_BEFORE_EVENT.with(|on| on.set(true));
    SURVIVED.with(|kept| kept.borrow_mut().clear());
    let delivered = pump_until(&c, "got.length === 1", 2000);
    COLLECT_BEFORE_EVENT.with(|on| on.set(false));
    assert!(delivered);
    let kept = SURVIVED.with(|kept| kept.borrow().clone());
    assert_eq!(kept, vec![true; 8]);
    ok(&c, "got[0] === 8");
    assert!(pump_until(&c, "echoed.length === 8", 2000));
    ok(
        &c,
        "echoed.sort().join() === [0,1,2,3,4,5,6,7].map(i => i + ':back' + i).join()",
    );
}

/// Host memory the engine only views, freed by the host after the buffer is detached.
struct HostBytes {
    bytes: Box<[u8]>,
    freed: Arc<std::sync::atomic::AtomicUsize>,
}

unsafe extern "C" fn host_bytes_freed(_bytes: *mut c_void, ctx: *mut c_void) {
    let freed = &*(ctx as *const std::sync::atomic::AtomicUsize);
    freed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

unsafe fn external_buffer(c: &Context, name: &str, host: &mut HostBytes, dealloc: bool) {
    let mut out = 0u64;
    let rc = crate::ffi::redjs_arraybuffer_external(
        c.raw(),
        host.bytes.as_mut_ptr().cast(),
        host.bytes.len(),
        if dealloc {
            host_bytes_freed as *const c_void
        } else {
            core::ptr::null()
        },
        Arc::as_ptr(&host.freed) as *mut c_void,
        &mut out,
    );
    assert_eq!(rc, 0);
    c.global_set(name, crate::api::Value(out)).unwrap();
}

#[test]
fn host_memory_is_copied_when_transferred_and_the_source_detached() {
    let c = ctx();
    let freed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut kept = HostBytes {
        bytes: vec![1, 2, 3, 4].into_boxed_slice(),
        freed: Arc::clone(&freed),
    };
    let mut owned = HostBytes {
        bytes: vec![5, 6, 7, 8].into_boxed_slice(),
        freed: Arc::clone(&freed),
    };
    unsafe {
        external_buffer(&c, "kept", &mut kept, false);
        external_buffer(&c, "owned", &mut owned, true);
    }
    s(
        &c,
        "globalThis.got = []; const ch = new MessageChannel(); globalThis.ch = ch; \
         ch.port2.onmessage = e => got.push(e.data); \
         globalThis.copy = structuredClone(kept, { transfer: [kept] }); \
         ch.port1.postMessage(owned, [owned]); 0",
    );
    ok(
        &c,
        "kept.byteLength === 0 && kept.detached && owned.byteLength === 0 && owned.detached",
    );
    assert_eq!(
        freed.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "detached once, freed once"
    );
    kept.bytes.fill(0);
    owned.bytes.fill(0);
    drop(kept);
    drop(owned);
    assert!(pump_until(&c, "got.length === 1", 2000));
    ok(
        &c,
        "new Uint8Array(copy).join() === '1,2,3,4' && new Uint8Array(got[0]).join() === '5,6,7,8'",
    );
}

#[test]
fn resizable_buffers_transfer_and_wasm_memory_is_refused_up_front() {
    let c = ctx();
    ok(&c, "(() => { const r = new ArrayBuffer(4, { maxByteLength: 16 }); new Uint8Array(r)[0] = 5; \
            const d = structuredClone(r, { transfer: [r] }); \
            return r.detached && d.resizable && d.maxByteLength === 16 && d.byteLength === 4 && new Uint8Array(d)[0] === 5; })()");
    ok(&c, "(() => { const a = new ArrayBuffer(8), m = new WebAssembly.Memory({ initial: 1 }); \
            try { structuredClone(a, { transfer: [a, m.buffer] }); return false; } \
            catch (e) { return e.name === 'DataCloneError' && a.byteLength === 8 && m.buffer.byteLength === 65536; } })()");
}

#[test]
fn a_transfer_that_fails_late_takes_nothing() {
    let c = ctx();
    ok(&c, "(() => { const a = new ArrayBuffer(8), b = new ArrayBuffer(8); \
            const value = { get x() { structuredClone(b, { transfer: [b] }); return 1; } }; \
            try { structuredClone(value, { transfer: [a, b] }); return false; } \
            catch (e) { return e.name === 'DataCloneError' && a.byteLength === 8 && !a.detached; } })()");
    ok(&c, "(() => { const ch = new MessageChannel(), other = new MessageChannel(), a = new ArrayBuffer(8); \
            const value = { get x() { other.port1.postMessage(null, [ch.port2]); return 1; } }; \
            try { structuredClone(value, { transfer: [a, ch.port2] }); return false; } \
            catch (e) { return e.name === 'DataCloneError' && a.byteLength === 8; } })()");
}

#[test]
fn a_port_sent_through_its_own_peer_is_dropped_with_the_message() {
    let c = ctx();
    s(
        &c,
        "globalThis.got = []; globalThis.a = new MessageChannel(); globalThis.q = new MessageChannel(); \
         a.port2.onmessage = e => got.push(e.data); \
         a.port1.postMessage('carry', [q.port2]); 0",
    );
    let target = core_of(&c, "a.port2");
    let carried = core_of(&c, "q.port1");
    s(&c, "a.port1.postMessage('doomed', [a.port2]); 0");
    for _ in 0..5 {
        pump(&c);
    }
    ok(&c, "got.length === 0");
    assert!(
        target.upgrade().is_none(),
        "the port sent to itself is gone"
    );
    assert!(
        carried.upgrade().unwrap().peer().is_none(),
        "what was queued for it was released"
    );
}

#[test]
fn two_ports_posted_into_each_other_are_released() {
    let c = ctx();
    s(
        &c,
        "globalThis.x = new MessageChannel(); globalThis.y = new MessageChannel(); 0",
    );
    let first = core_of(&c, "x.port2");
    let second = core_of(&c, "y.port1");
    s(
        &c,
        "x.port1.postMessage(0, [y.port1]); y.port2.postMessage(0, [x.port2]); 0",
    );
    assert!(first.upgrade().is_none());
    assert!(second.upgrade().is_none());
    ok(
        &c,
        "(() => { x.port1.postMessage(1); y.port2.postMessage(1); return true; })()",
    );
}

#[test]
fn a_started_port_whose_peer_is_gone_can_be_collected() {
    const N: usize = 50;
    let c = ctx();
    s(
        &c,
        &format!(
            "globalThis.refs = []; for (let i = 0; i < {N}; i++) {{ const ch = new MessageChannel(); \
             ch.port1.onmessage = () => {{}}; ch.port2.close(); refs.push(new WeakRef(ch.port1)); }} 0"
        ),
    );
    assert!(pump_until(&c, "true", 50));
    for _ in 0..5 {
        pump(&c);
    }
    assert_eq!(bound_len(&c), 0, "nothing keeps the ports alive");
    c.gc();
    let collected: usize = s(&c, "refs.filter(r => r.deref() === undefined).length")
        .parse()
        .unwrap();
    assert!(collected >= N - 5, "{collected} of {N} collected");
}
