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

/// Answers every message with `echo`, and says `hello` first.
fn socket() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut sock in listener.incoming().flatten() {
            let mut got = Vec::new();
            let mut byte = [0u8; 1];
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
    let c = Context::new();
    unsafe {
        ffi::redjs_web_install(c.raw());
        ffi::redjs_webshim_install(c.raw(), core::ptr::null(), 0, core::ptr::null(), 0);
    }
    let times = run(
        &c,
        &format!(
            "const next = (t, name) => new Promise(r => t.addEventListener(name, r, {{ once: true }}));
             globalThis.next = next;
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
