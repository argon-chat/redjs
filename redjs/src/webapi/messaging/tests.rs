use crate::api::Context;
use crate::webapi::testing::{ctx, ok, s};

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
