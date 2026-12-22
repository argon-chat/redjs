//! Simulated network conditions over real loopback sockets. Its own process, one test at a time:
//! the conditions are process-wide.
//!
//!   cargo test --release --no-default-features --features net-h2 --test network_conditions
//!   cargo test --release --no-default-features --test network_conditions

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use redjs::api::Context;
use redjs::ffi;
use redjs::webapi::cookies::Credentials;
use redjs::webapi::http::cache::CacheMode;
use redjs::webapi::http::{
    send, set_conditions, Cancel, Conditions, HttpError, Redirect, Request, Response,
};
use redjs::webapi::websocket::accept_key;

static SERIAL: Mutex<()> = Mutex::new(());

struct Clean(#[allow(dead_code)] MutexGuard<'static, ()>);
impl Drop for Clean {
    fn drop(&mut self) {
        set_conditions(None);
    }
}

fn simulate(conditions: Conditions) -> Clean {
    let guard = Clean(SERIAL.lock().unwrap_or_else(|p| p.into_inner()));
    set_conditions(Some(conditions));
    guard
}

/// The head of the next request on `sock`, with its body read off.
fn head(sock: &mut TcpStream) -> Option<String> {
    let (mut got, mut byte) = (Vec::new(), [0u8; 1]);
    while !got.ends_with(b"\r\n\r\n") {
        sock.read_exact(&mut byte).ok()?;
        got.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&got).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map_or(0, |n| n.trim().parse().unwrap());
    sock.read_exact(&mut vec![0; length]).ok()?;
    Some(head)
}

/// Answers `/big` with 40 KB and `/hang` with a head whose body never comes; counts what reaches it.
fn serve() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            let hits = counter.clone();
            std::thread::spawn(move || {
                while let Some(head) = head(&mut sock) {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let hang = head.contains(" /hang ");
                    let size = if head.contains(" /big ") { 40_000 } else { 2 };
                    let _ = write!(sock, "HTTP/1.1 200 OK\r\ncontent-length: {size}\r\n\r\n");
                    if !hang {
                        let _ = sock.write_all(&vec![b'x'; size]);
                    }
                }
            });
        }
    });
    (base, hits)
}

fn request(url: String, body: Option<Vec<u8>>) -> (Result<Response, HttpError>, Duration) {
    let started = Instant::now();
    let result = send(
        &Request {
            method: if body.is_some() { "POST" } else { "GET" }.into(),
            url,
            headers: vec![],
            body,
            redirect: Redirect::Follow,
            credentials: Credentials::Omit,
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_millis(700),
            observer: None,
            cache: CacheMode::Default,
        },
        &Cancel::default(),
    );
    (result, started.elapsed())
}

#[test]
fn latency_and_bandwidth_hold_requests_back() {
    let (base, _) = serve();
    let _c = simulate(Conditions {
        latency: Duration::from_millis(150),
        download: Some(40_000),
        upload: Some(40_000),
        ..Conditions::default()
    });
    let (small, took) = request(format!("{base}/small"), None);
    assert_eq!(small.unwrap().body, b"xx");
    assert!((150..900).contains(&took.as_millis()), "{took:?}");
    // Longer than the stall budget: a slow line is not a stalled one.
    let (big, took) = request(format!("{base}/big"), None);
    assert_eq!(big.unwrap().body.len(), 40_000);
    assert!(took >= Duration::from_millis(1000), "{took:?}");
    let (sent, took) = request(format!("{base}/small"), Some(vec![0; 40_000]));
    sent.unwrap();
    assert!(took >= Duration::from_millis(1000), "{took:?}");

    set_conditions(None);
    let (big, took) = request(format!("{base}/big"), None);
    big.unwrap();
    assert!(took < Duration::from_millis(500), "{took:?}");
}

#[test]
fn a_blocked_url_and_an_offline_network_reach_no_server() {
    let (base, hits) = serve();
    let _c = simulate(Conditions {
        blocked: vec!["/small*track".into()],
        ..Conditions::default()
    });
    request(format!("{base}/small?track=1"), None)
        .0
        .unwrap_err();
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    request(format!("{base}/small"), None).0.unwrap();

    let offline = Conditions {
        offline: true,
        ..Conditions::default()
    };
    set_conditions(Some(offline.clone()));
    request(format!("{base}/small"), None).0.unwrap_err();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // The pooled transport cuts what is under way; the blocking one notices at its next read.
    if cfg!(feature = "net-h2") {
        set_conditions(None);
        let cut = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            set_conditions(Some(offline));
        });
        let (hung, took) = request(format!("{base}/hang"), None);
        hung.unwrap_err();
        assert!(took < Duration::from_millis(600), "{took:?}");
        cut.join().unwrap();
    }
}

/// Answers the opening handshake; the request's head.
fn upgrade(sock: &mut TcpStream) -> String {
    let (mut got, mut byte) = (Vec::new(), [0u8; 1]);
    while !got.ends_with(b"\r\n\r\n") {
        sock.read_exact(&mut byte).unwrap();
        got.push(byte[0]);
    }
    let head = String::from_utf8(got).unwrap();
    let key = head
        .lines()
        .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
        .unwrap();
    let _ = write!(
        sock,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept_key(key)
    );
    head
}

/// Answers every message with `echo`, and says `hello` first.
fn socket() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            upgrade(&mut sock);
            let _ = sock.write_all(b"\x81\x05hello");
            // A masked frame of a message under 126 bytes.
            let mut frame = [0u8; 6];
            while sock.read_exact(&mut frame).is_ok() {
                let mut payload = vec![0; usize::from(frame[1] & 0x7f)];
                if sock.read_exact(&mut payload).is_err() {
                    break;
                }
                let _ = sock.write_all(b"\x81\x04echo");
            }
        }
    });
    port
}

/// A client frame's opcode and length, its payload read off.
fn client_frame(sock: &mut TcpStream) -> Option<(u8, usize)> {
    let mut head = [0u8; 2];
    sock.read_exact(&mut head).ok()?;
    let mut length = [0u8; 8];
    let size = match head[1] & 0x7f {
        126 => 2,
        127 => 8,
        n => {
            length[7] = n;
            0
        }
    };
    sock.read_exact(&mut length[8 - size..]).ok()?;
    let n = u64::from_be_bytes(length) as usize;
    sock.read_exact(&mut vec![0; n + 4]).ok()?;
    Some((head[0] & 0x0f, n))
}

const FLOOD: usize = 60;
const PIECE: usize = 4000;

/// Sends `FLOOD` messages of `PIECE` bytes at once on `/flood`, answers a message of any size with
/// its length, and closes when asked to.
fn flooding_socket() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(AtomicUsize::new(0));
    let counter = received.clone();
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            let received = counter.clone();
            std::thread::spawn(move || {
                let head = upgrade(&mut sock);
                if head.starts_with("GET /flood ") {
                    let mut out = sock.try_clone().unwrap();
                    let mut frame = vec![0x82, 126];
                    frame.extend((PIECE as u16).to_be_bytes());
                    frame.resize(4 + PIECE, b'x');
                    out.write_all(&frame.repeat(FLOOD)).unwrap();
                }
                while let Some((opcode, n)) = client_frame(&mut sock) {
                    if opcode == 8 {
                        let _ = sock.write_all(b"\x88\x02\x03\xe8");
                        break;
                    }
                    received.fetch_add(n, Ordering::SeqCst);
                    let text = n.to_string();
                    let _ = sock.write_all(&[0x81, text.len() as u8]);
                    let _ = sock.write_all(text.as_bytes());
                }
            });
        }
    });
    (port, received)
}

fn web_context() -> Context {
    let c = Context::new();
    unsafe {
        ffi::redjs_web_install(c.raw());
        ffi::redjs_webshim_install(c.raw(), core::ptr::null(), 0, core::ptr::null(), 0);
    }
    c
}

const NEXT: &str = "globalThis.next = (t, name) => \
                    new Promise(r => t.addEventListener(name, r, { once: true }));";

fn run(c: &Context, body: &str) -> String {
    let read = |code: &str| {
        let value = c.eval(code).unwrap_or_else(|e| panic!("{e}"));
        c.to_rust_string(value).unwrap()
    };
    read(&format!(
        "globalThis.out = ''; (async () => {{ {body} }})().then(v => {{ out = String(v) }}, \
         e => {{ out = 'ERROR ' + e }}); ''"
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    unsafe { ffi::redjs_lock(c.raw()) };
    let out = loop {
        unsafe { ffi::redjs_pump(c.raw(), 1 | 2 | 4, core::ptr::null_mut()) };
        let out = read("out");
        if !out.is_empty() {
            break out;
        }
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(1));
    };
    unsafe { ffi::redjs_unlock(c.raw()) };
    out
}

#[test]
fn a_websocket_is_slowed_down_cut_and_blocked() {
    let port = socket();
    let _c = simulate(Conditions {
        latency: Duration::from_millis(200),
        ..Conditions::default()
    });
    let c = web_context();
    let times = run(
        &c,
        &format!(
            "{NEXT}
             const start = Date.now();
             globalThis.ws = new WebSocket('ws://127.0.0.1:{port}/');
             const hello = next(ws, 'message');
             await next(ws, 'open');
             const opened = Date.now();
             if ((await hello).data !== 'hello') throw 'order';
             const sent = Date.now();
             let left = 8;
             const all = new Promise(r => {{ ws.onmessage = () => {{ if (!--left) r() }} }});
             for (let i = 0; i < 8; i++) ws.send('x');
             await all;
             const took = Date.now() - sent;
             return (opened - start >= 200) + ' ' + (took >= 200 && took < 800)"
        ),
    );
    assert_eq!(times, "true true");

    run(
        &c,
        "globalThis.cut = next(ws, 'close'); globalThis.off = next(window, 'offline'); return 1",
    );
    set_conditions(Some(Conditions {
        offline: true,
        ..Conditions::default()
    }));
    assert_eq!(
        run(
            &c,
            "await off; return (await cut).code + ' ' + navigator.onLine"
        ),
        "1006 false"
    );
    set_conditions(Some(Conditions {
        blocked: vec!["ws://127.0.0.1*/".into()],
        ..Conditions::default()
    }));
    let blocked = format!(
        "const ws = new WebSocket('ws://127.0.0.1:{port}/');
         const e = await Promise.race([next(ws, 'open'), next(ws, 'error')]);
         return e.type + ' ' + navigator.onLine"
    );
    assert_eq!(run(&c, &blocked), "error true");
}

#[test]
fn a_backlog_leaves_room_for_http_and_goes_with_the_conditions() {
    let (port, received) = flooding_socket();
    let (base, _) = serve();
    let _c = simulate(Conditions {
        download: Some(10_000),
        upload: Some(10_000),
        ..Conditions::default()
    });
    let c = web_context();
    // 24 s of the simulated line in each direction.
    run(
        &c,
        &format!(
            "{NEXT}
             globalThis.ws = new WebSocket('ws://127.0.0.1:{port}/flood');
             ws.binaryType = 'arraybuffer';
             globalThis.pieces = 0;
             globalThis.answers = 0;
             globalThis.all = new Promise(done => {{
                 ws.onmessage = e => {{
                     typeof e.data === 'string' ? answers++ : pieces++;
                     if (pieces === {FLOOD} && answers === 11) done();
                 }};
             }});
             await next(ws, 'open');
             ws.send(new Uint8Array(200000));
             for (let i = 0; i < 10; i++) ws.send(new Uint8Array(4000));
             await next(ws, 'message');
             return 1"
        ),
    );
    let (small, took) = request(format!("{base}/small"), None);
    small.unwrap();
    assert!(took < Duration::from_millis(1500), "{took:?}");
    let upload = std::thread::spawn({
        let url = format!("{base}/small");
        move || request(url, Some(vec![0; 200_000]))
    });
    let download = std::thread::spawn({
        let url = format!("{base}/big");
        move || request(url, None)
    });
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(received.load(Ordering::SeqCst), 0);
    assert!(!upload.is_finished() && !download.is_finished());

    set_conditions(None);
    let cleared = Instant::now();
    let left = run(&c, "await all; return ws.bufferedAmount");
    assert_eq!(left, "0");
    assert_eq!(received.load(Ordering::SeqCst), 240_000);
    upload.join().unwrap().0.unwrap();
    download.join().unwrap().0.unwrap();
    let took = cleared.elapsed();
    assert!(took < Duration::from_millis(1500), "{took:?}");
}

/// Both sides of the closing handshake wait behind more data than its timeout allows for.
#[test]
fn a_slow_websocket_closes_cleanly_after_its_data() {
    let (port, received) = flooding_socket();
    let _c = simulate(Conditions {
        latency: Duration::from_millis(100),
        download: Some(40_000),
        upload: Some(40_000),
        ..Conditions::default()
    });
    let c = web_context();
    let closed = run(
        &c,
        &format!(
            "{NEXT}
             const down = new WebSocket('ws://127.0.0.1:{port}/flood');
             const up = new WebSocket('ws://127.0.0.1:{port}/');
             await Promise.all([next(down, 'open'), next(up, 'open')]);
             up.send(new Uint8Array(240000));
             up.close(1000);
             down.close(1000);
             const all = await Promise.all([next(up, 'close'), next(down, 'close')]);
             return all.map(e => e.code + ' ' + e.wasClean).join()"
        ),
    );
    assert_eq!(closed, "1000 true,1000 true");
    assert_eq!(received.load(Ordering::SeqCst), 240_000);
}
