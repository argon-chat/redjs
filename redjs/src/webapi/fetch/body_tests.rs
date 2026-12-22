//! Response bodies as they arrive, against servers that decide when each piece goes out.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use super::super::http::stream::WHOLE;
use super::jsc_tests::{fetch_ctx, run};
use crate::api::Context;

/// Runs `answer` on a thread of its own for every connection, with the request's path.
fn serve(answer: impl Fn(&mut TcpStream, &str) + Send + Sync + 'static) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let answer = answer.clone();
            std::thread::spawn(move || {
                let mut got = Vec::new();
                let mut byte = [0u8; 1];
                while !got.ends_with(b"\r\n\r\n") {
                    match sock.read(&mut byte) {
                        Ok(1) => got.push(byte[0]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&got).into_owned();
                answer(&mut sock, head.split(' ').nth(1).unwrap_or_default());
            });
        }
    });
    port
}

fn put(sock: &mut TcpStream, bytes: &[u8]) -> bool {
    sock.write_all(bytes).and_then(|()| sock.flush()).is_ok()
}

fn chunk(bytes: &[u8]) -> Vec<u8> {
    let mut out = format!("{:x}\r\n", bytes.len()).into_bytes();
    out.extend_from_slice(bytes);
    out.extend_from_slice(b"\r\n");
    out
}

const CHUNKED: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";

/// Whether the client goes away within `limit`.
fn hung_up(sock: &mut TcpStream, limit: Duration) -> bool {
    sock.set_read_timeout(Some(limit)).unwrap();
    match sock.read(&mut [0u8; 1]) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => !matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
    }
}

fn until(what: &str, c: &Context, done: impl Fn() -> bool) {
    let limit = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < limit, "timed out: {what}");
        run(c, "");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_chunk_is_read_before_the_next_one_is_sent() {
    let c = fetch_ctx();
    let (go, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let port = serve(move |sock, _| {
        put(sock, CHUNKED);
        for piece in ["one", "two", "three"] {
            put(sock, &chunk(piece.as_bytes()));
            wait.lock().unwrap().recv().unwrap();
        }
        put(sock, b"0\r\n\r\n");
    });
    let read = "const { value, done } = await rd.read(); return done ? 'end' : new TextDecoder().decode(value);";
    assert_eq!(
        run(&c, &format!("const r = await fetch('http://127.0.0.1:{port}/'); globalThis.rd = r.body.getReader(); return r.status;")),
        "200"
    );
    for piece in ["one", "two", "three"] {
        assert_eq!(run(&c, read), piece);
        go.send(()).unwrap();
    }
    assert_eq!(run(&c, read), "end");
}

/// Sends until the client stops taking for a while or `limit` bytes are out.
fn flood(sock: &mut TcpStream, sent: &AtomicUsize, limit: usize) -> bool {
    let block = vec![b'x'; 64 * 1024];
    while sent.load(Ordering::SeqCst) < limit {
        if sock.write_all(&block).is_err() {
            return false;
        }
        sent.fetch_add(block.len(), Ordering::SeqCst);
    }
    true
}

const HUGE: usize = 512 << 20;

fn huge() -> (u16, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let (sent, gone) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (count, closed) = (sent.clone(), gone.clone());
    let port = serve(move |sock, _| {
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {HUGE}\r\n\r\n");
        put(sock, head.as_bytes());
        if !flood(sock, &count, HUGE) {
            closed.store(true, Ordering::SeqCst);
        }
    });
    (port, sent, gone)
}

/// What the server got rid of once it is stuck.
fn settled(c: &Context, sent: &AtomicUsize) -> usize {
    loop {
        let before = sent.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        run(c, "");
        if before > 0 && sent.load(Ordering::SeqCst) == before {
            return before;
        }
        assert!(before < HUGE / 2, "nothing holds the server back");
    }
}

#[test]
fn an_unread_body_holds_the_server_back_and_is_closed_when_collected() {
    let c = fetch_ctx();
    let (port, sent, gone) = huge();
    run(
        &c,
        &format!("globalThis.held = await fetch('http://127.0.0.1:{port}/'); return 0;"),
    );
    // The kernel's socket buffers come on top of ours.
    let stuck = settled(&c, &sent);
    assert!(
        stuck < 64 << 20,
        "{stuck} bytes taken for a body nobody reads"
    );
    assert!(!gone.load(Ordering::SeqCst));
    run(&c, "globalThis.held = undefined; globalThis.__out = 0;");
    until("the collected response closes", &c, || {
        c.gc();
        gone.load(Ordering::SeqCst)
    });
}

#[test]
fn a_reader_moves_the_server_on_and_cancel_closes_it() {
    let c = fetch_ctx();
    let (port, sent, gone) = huge();
    run(
        &c,
        &format!(
            "globalThis.rd = (await fetch('http://127.0.0.1:{port}/')).body.getReader(); return 0;"
        ),
    );
    let stuck = settled(&c, &sent);
    assert_eq!(
        run(
            &c,
            &format!(
                "let n = 0; while (n < {}) n += (await rd.read()).value.length; return n >= 0;",
                stuck + (8 << 20)
            )
        ),
        "true"
    );
    assert!(sent.load(Ordering::SeqCst) > stuck);
    assert_eq!(
        run(&c, "await rd.cancel(); return (await rd.read()).done;"),
        "true"
    );
    until("cancel closes", &c, || gone.load(Ordering::SeqCst));
}

#[test]
fn the_end_of_a_context_closes_what_it_was_reading() {
    let (open, gone) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (opened, closed) = (open.clone(), gone.clone());
    let port = serve(move |sock, path| {
        if path != "/no-head" {
            put(sock, CHUNKED);
            put(sock, &chunk(b"part"));
        }
        opened.fetch_add(1, Ordering::SeqCst);
        if hung_up(sock, Duration::from_secs(20)) {
            closed.fetch_add(1, Ordering::SeqCst);
        }
    });
    let c = fetch_ctx();
    for (path, then) in [
        ("/unread", "globalThis.r = r;"),
        (
            "/reading",
            "globalThis.rd = r.body.getReader(); await rd.read(); rd.read();",
        ),
        ("/whole", "r.text();"),
        ("/no-head", ""),
    ] {
        run(&c, &format!("const p = fetch('http://127.0.0.1:{port}{path}').then(async r => {{ {then} }}); if ('{path}' !== '/no-head') await p; return 0;"));
    }
    until("every request arrives", &c, || {
        open.load(Ordering::SeqCst) == 4
    });
    unsafe { crate::agent::destroy(c.raw(), None).unwrap() };
    let limit = Instant::now() + Duration::from_secs(10);
    while gone.load(Ordering::SeqCst) < 4 {
        assert!(
            Instant::now() < limit,
            "the connection outlived its context"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_abort_fails_the_body_with_its_reason_and_closes() {
    let c = fetch_ctx();
    let gone = Arc::new(AtomicUsize::new(0));
    let closed = gone.clone();
    let port = serve(move |sock, _| {
        put(sock, CHUNKED);
        put(sock, &chunk(b"part"));
        if hung_up(sock, Duration::from_secs(20)) {
            closed.fetch_add(1, Ordering::SeqCst);
        }
    });
    let open = format!("const ac = new AbortController(); const r = await fetch('http://127.0.0.1:{port}/', {{ signal: ac.signal }}); const fail = p => p.then(() => 'ok', e => e.name || e);");
    for (abort, expected) in [("ac.abort()", "AbortError"), ("ac.abort('why')", "why")] {
        for read in [
            "const p = r.text(); ACT; return await fail(p);",
            "const rd = r.body.getReader(); await rd.read(); const p = rd.read(); ACT; return await fail(p);",
            // With what was already received dropped, and nobody reading.
            "const rd = r.body.getReader(); ACT; return await fail(rd.closed);",
            "ACT; return await fail(r.json());",
            "const w = new WritableStream(); const p = r.body.pipeTo(w); ACT; return await fail(p);",
            "const [a, b] = [r.clone(), r]; const p = Promise.all([fail(a.text()), fail(b.text())]); ACT; return [...new Set(await p)].join();",
        ] {
            let script = format!("{open} {}", read.replace("ACT", abort));
            assert_eq!(run(&c, &script), expected, "{read}");
        }
    }
    until("each abort closes", &c, || {
        gone.load(Ordering::SeqCst) == 12
    });
}

#[test]
fn a_body_that_breaks_off_is_an_error_after_what_arrived() {
    let c = fetch_ctx();
    let packed = {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(&b"compressed ".repeat(5000)).unwrap();
        e.finish().unwrap()
    };
    let port = serve(move |sock, path| {
        let gzip = |n: usize| {
            format!("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {n}\r\n\r\n")
                .into_bytes()
        };
        let reply = match path {
            "/short" => b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npart".to_vec(),
            "/chunked" => [CHUNKED, &chunk(b"part"), b"zz\r\n"].concat(),
            "/no-last-chunk" => [CHUNKED, &chunk(b"part")].concat(),
            "/gzip" => [gzip(packed.len()), packed.clone()].concat(),
            "/gzip-short" => {
                let cut = &packed[..packed.len() - 4];
                [gzip(cut.len()), cut.to_vec()].concat()
            }
            _ => {
                let mut bad = packed.clone();
                let crc = bad.len() - 6;
                bad[crc] ^= 1;
                [gzip(bad.len()), bad].concat()
            }
        };
        put(sock, &reply);
    });
    let get = |path: &str, then: &str| {
        run(
            &c,
            &format!(
                "const r = await fetch('http://127.0.0.1:{port}{path}'); const fail = p => p.then(v => 'ok ' + v.length, e => e.name); {then}"
            ),
        )
    };
    for path in [
        "/short",
        "/chunked",
        "/no-last-chunk",
        "/gzip-short",
        "/gzip-crc",
    ] {
        assert_eq!(
            get(path, "return await fail(r.text());"),
            "TypeError",
            "{path}"
        );
        assert_eq!(
            get(path, "let n = 0; try { for await (const c of r.body) n += c.length; return 'ended'; } catch (e) { return (n > 0) + e.name; }"),
            "trueTypeError",
            "{path}"
        );
    }
    assert_eq!(get("/gzip", "return await fail(r.text());"), "ok 55000");
}

#[test]
fn a_body_is_used_once_and_a_stream_tells() {
    let c = fetch_ctx();
    let port = serve(|sock, _| {
        put(sock, CHUNKED);
        for _ in 0..3 {
            put(sock, &chunk(b"abc"));
            std::thread::sleep(Duration::from_millis(10));
        }
        put(sock, b"0\r\n\r\n");
    });
    let cases = [
        ("const a = r.bodyUsed, b = r.body; return [a, r.bodyUsed, b === r.body, b.locked].join();", "false,false,true,false"),
        ("const p = r.text(); return [r.bodyUsed, r.body.locked, await p, await fail(r.text())].join();", "true,true,abcabcabc,TypeError"),
        ("const rd = r.body.getReader(); return [r.bodyUsed, await fail(r.text()), thrown(() => r.clone())].join();", "false,TypeError,TypeError"),
        ("const rd = r.body.getReader(); await rd.read(); rd.releaseLock(); return [r.bodyUsed, r.body.locked, await fail(r.text()), thrown(() => r.clone())].join();", "true,false,TypeError,TypeError"),
        ("await r.body.cancel(); return [r.bodyUsed, await fail(r.arrayBuffer())].join();", "true,TypeError"),
        ("r.body; return await r.text();", "abcabcabc"),
        ("let s = ''; const w = new WritableStream({ write(c) { s += new TextDecoder().decode(c); } }); await r.body.pipeTo(w); return s + r.bodyUsed;", "abcabcabctrue"),
        ("let n = 0; for await (const c of r.body.pipeThrough(new TransformStream())) n += c.length; return n;", "9"),
        ("const q = r.clone(), z = q.clone(); return [await z.text(), await r.text(), (await q.bytes()).length, r.bodyUsed].join();", "abcabcabc,abcabcabc,9,true"),
        ("await new Promise(f => setTimeout(f, 200)); const q = r.clone(); return [await q.text(), await r.text()].join();", "abcabcabc,abcabcabc"),
        ("const b = await r.blob(); return [b.size, await b.text()].join();", "9,abcabcabc"),
        ("return (await r.arrayBuffer()).byteLength;", "9"),
        ("return await fail(r.json());", "SyntaxError"),
        ("return await fail(r.formData());", "TypeError"),
        ("return await new Response(r.body, { status: 201 }).text();", "abcabcabc"),
        ("const rd = r.body.getReader(); return thrown(() => new Response(r.body));", "TypeError"),
    ];
    for (body, expected) in cases {
        let script = format!(
            "const r = await fetch('http://127.0.0.1:{port}/'); \
             const fail = p => p.then(() => 'ok', e => e.name); \
             const thrown = f => {{ try {{ f(); return 'ok'; }} catch (e) {{ return e.name; }} }}; {body}"
        );
        assert_eq!(run(&c, &script), expected, "{body}");
    }
}

#[test]
fn script_made_bodies_stream_and_clone_too() {
    let c = fetch_ctx();
    for (body, expected) in [
        ("const r = new Response('abc'); const s = r.body; return [s === r.body, await new Response(s).text(), r.bodyUsed].join();", "true,abc,true"),
        ("const r = new Response(new Uint8Array(3 << 20)); let n = 0, k = 0; for await (const c of r.body) { n += c.length; k++; } return [n, k].join();", "3145728,3"),
        ("const r = new Response(new ReadableStream({ start(c) { c.enqueue('text'); c.close(); } })); return await r.text().catch(e => e.name);", "TypeError"),
        ("const chunk = new Uint8Array([1]); const r = new Response(new ReadableStream({ start(c) { c.enqueue(chunk); c.close(); } })); const q = r.clone(); const a = (await r.body.getReader().read()).value; const b = (await q.body.getReader().read()).value; return [a === chunk, b === chunk, b[0]].join();", "true,false,1"),
        ("return await new Response('\\uFEFFhi').text();", "hi"),
        ("return [new Response().body, new Response().bodyUsed, await new Response().text()].join('|');", "|false|"),
        ("const r = new Response(''); return [r.body instanceof ReadableStream, (await r.body.getReader().read()).done].join();", "true,true"),
        ("const r = await fetch('data:text/plain,hello'); let s = ''; for await (const c of r.body) s += new TextDecoder().decode(c); return s;", "hello"),
        ("const u = URL.createObjectURL(new Blob(['blobby'])); const r = await fetch(u); return [await r.clone().text(), await r.text()].join();", "blobby,blobby"),
    ] {
        assert_eq!(run(&c, body), expected, "{body}");
    }
}

#[test]
fn form_data_comes_back_as_it_was_sent() {
    let c = fetch_ctx();
    for (body, expected) in [
        ("const f = new FormData(); f.append('a', '1\\r\\n--x'); f.append('na\"me', 'é'); f.append('f', new File(['\\r\\nfile\\r\\n'], 'n.txt', { type: 'text/css' })); \
          const g = await new Response(f).formData(); const x = g.get('f'); \
          return JSON.stringify([g.get('a'), g.get('na\"me'), x.name, x.type, await x.text(), [...g.keys()].length]);",
         "[\"1\\r\\n--x\",\"é\",\"n.txt\",\"text/css\",\"\\r\\nfile\\r\\n\",3]"),
        ("const g = await new Response(new URLSearchParams('a=1&b=x+y&a=%C3%A9')).formData(); return JSON.stringify([...g]);",
         "[[\"a\",\"1\"],[\"b\",\"x y\"],[\"a\",\"é\"]]"),
        ("const g = await new Request('http://x.test/', { method: 'POST', body: new URLSearchParams('q=1') }).formData(); return g.get('q');", "1"),
        ("return await new Response('--b\\r\\nbroken', { headers: { 'content-type': 'multipart/form-data; boundary=b' } }).formData().catch(e => e.name);", "TypeError"),
        ("const t = '--b c\\r\\ncontent-disposition: form-data; name=\"k\"\\r\\n\\r\\nv\\r\\n--b c--'; \
          return (await new Response(t, { headers: { 'content-type': 'Multipart/Form-Data; charset=x; boundary=\"b c\"' } }).formData()).get('k');", "v"),
    ] {
        assert_eq!(run(&c, body), expected, "{body}");
    }
}

#[test]
fn a_head_response_has_a_null_body() {
    let c = fetch_ctx();
    let port = serve(|sock, _| {
        put(sock, b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n");
    });
    assert_eq!(
        run(&c, &format!("const r = await fetch('http://127.0.0.1:{port}/', {{ method: 'HEAD' }}); return [r.body, await r.text(), r.bodyUsed].join('|');")),
        "||false"
    );
}

#[test]
fn a_coding_nobody_can_decode_matters_only_to_a_body() {
    let c = fetch_ctx();
    let port = serve(|sock, path| {
        let (status, length) = match path {
            "/none" => ("204 No Content", None),
            "/same" => ("304 Not Modified", None),
            "/empty" => ("200 OK", Some(0)),
            _ => ("200 OK", Some(4)),
        };
        let length = length.map_or(String::new(), |n| format!("Content-Length: {n}\r\n"));
        put(
            sock,
            format!("HTTP/1.1 {status}\r\nContent-Encoding: br\r\n{length}\r\n").as_bytes(),
        );
        if path == "/body" {
            put(sock, b"br\0\0");
        }
    });
    let get = |method: &str, path: &str| {
        run(&c, &format!("const r = await fetch('http://127.0.0.1:{port}{path}', {{ method: '{method}' }}); return r.status + await r.text().catch(e => e.name);"))
    };
    assert_eq!(get("HEAD", "/head"), "200");
    assert_eq!(get("GET", "/none"), "204");
    assert_eq!(get("GET", "/same"), "304");
    assert_eq!(get("GET", "/empty"), "200");
    assert_eq!(get("GET", "/body"), "200TypeError");
}

#[test]
fn a_body_too_large_to_read_whole_is_refused_as_it_arrives() {
    let c = fetch_ctx();
    let bomb = {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let block = vec![0u8; 1 << 20];
        for _ in 0..WHOLE >> 20 {
            e.write_all(&block).unwrap();
        }
        e.write_all(b"1").unwrap();
        e.finish().unwrap()
    };
    let port = serve(move |sock, path| {
        if path == "/declared" {
            let n = WHOLE + 1;
            put(
                sock,
                format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\n\r\npart").as_bytes(),
            );
            hung_up(sock, Duration::from_secs(20));
        } else {
            let n = bomb.len();
            put(
                sock,
                format!("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {n}\r\n\r\n")
                    .as_bytes(),
            );
            put(sock, &bomb);
        }
    });
    for path in ["/declared", "/bomb"] {
        assert_eq!(
            run(&c, &format!("const r = await fetch('http://127.0.0.1:{port}{path}'); return r.arrayBuffer().catch(e => e.name);")),
            "TypeError",
            "{path}"
        );
    }
    assert_eq!(
        run(&c, &format!("const r = await fetch('http://127.0.0.1:{port}/bomb'); return new Response(r.body).text().catch(e => e.name);")),
        "TypeError"
    );
    assert_eq!(
        run(&c, &format!("let n = 0; for await (const c of (await fetch('http://127.0.0.1:{port}/bomb')).body) n += c.length; return n;")),
        (WHOLE + 1).to_string()
    );
}

#[test]
fn responses_script_drops_do_not_keep_their_connections() {
    let c = fetch_ctx();
    let (open, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (now, peak) = (open.clone(), most.clone());
    let port = serve(move |sock, _| {
        peak.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
        const SIZE: usize = 16 << 20;
        put(
            sock,
            format!("HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\n\r\n").as_bytes(),
        );
        flood(sock, &AtomicUsize::new(0), SIZE);
        now.fetch_sub(1, Ordering::SeqCst);
    });
    let one_by_one = format!("let ok = 0; for (let i = 0; i < 60; i++) ok += (await fetch('http://127.0.0.1:{port}/')).ok; return ok;");
    assert_eq!(run(&c, &one_by_one), "60");
    let peak = most.load(Ordering::SeqCst);
    assert!(peak <= 24, "{peak} connections open at once");

    let together = format!("return (await Promise.all(Array.from({{ length: 30 }}, () => fetch('http://127.0.0.1:{port}/')))).length;");
    assert_eq!(run(&c, &together), "30");
    until(
        "dropped responses close without another request",
        &c,
        || open.load(Ordering::SeqCst) < 8,
    );
}

#[cfg(feature = "workers")]
#[test]
fn a_context_terminated_while_it_reads_ends_quietly() {
    let (go, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let port = serve(move |sock, _| {
        put(sock, CHUNKED);
        put(sock, &chunk(b"part"));
        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(20));
        put(sock, &chunk(b"more"));
        put(sock, b"0\r\n\r\n");
    });
    for read in [
        "const rd = r.body.getReader(); await rd.read(); rd.read();",
        "r.text();",
        "new Response(r.body.pipeThrough(new TransformStream())).text();",
    ] {
        let c = fetch_ctx();
        let g = c.raw();
        let handle = unsafe { crate::agent::prepare(g) };
        run(
            &c,
            &format!("const r = await fetch('http://127.0.0.1:{port}/'); {read} return 0;"),
        );
        while crate::web::is_prompted(g) {
            run(&c, "");
        }
        assert!(handle.terminate());
        go.send(()).unwrap();
        let limit = Instant::now() + Duration::from_secs(20);
        while !crate::web::is_prompted(g) {
            assert!(Instant::now() < limit, "{read}: nothing arrived");
            std::thread::sleep(Duration::from_millis(1));
        }
        unsafe {
            crate::glue::rjs_lock(g);
            crate::web::pump(g, crate::web::PUMP_TIMERS, core::ptr::null_mut());
            crate::glue::rjs_unlock(g);
            crate::agent::destroy(g, Some(&handle)).unwrap();
        }
    }
}

/// Records what a watched body showed.
#[derive(Default)]
struct Seen {
    bytes: AtomicUsize,
    end: Mutex<Option<bool>>,
}

impl crate::webapi::fetch::Watch for Seen {
    fn chunk(&self, bytes: &[u8]) {
        self.bytes.fetch_add(bytes.len(), Ordering::SeqCst);
    }
    fn end(
        &self,
        result: Result<
            Option<crate::webapi::http::cache::Outcome>,
            &crate::webapi::http::HttpError,
        >,
    ) {
        assert!(self.end.lock().unwrap().replace(result.is_ok()).is_none());
    }
}

#[test]
fn a_watched_body_shows_every_byte_and_its_end_without_being_read() {
    let c = fetch_ctx();
    let port = serve(|sock, path| {
        put(sock, CHUNKED);
        put(sock, &chunk(b"first"));
        std::thread::sleep(Duration::from_millis(50));
        put(sock, &chunk(b"second"));
        if path == "/whole" {
            put(sock, b"0\r\n\r\n");
        }
    });
    for (path, whole) in [("/whole", true), ("/broken", false)] {
        run(
            &c,
            &format!("globalThis.r = await fetch('http://127.0.0.1:{port}{path}'); return 0;"),
        );
        let seen = Arc::new(Seen::default());
        let response = c.global_get("r").unwrap();
        assert!(unsafe { super::watch_body(c.raw(), response.0, seen.clone()) });
        assert_eq!(
            run(
                &c,
                "return [r.bodyUsed, await r.text().catch(e => e.name)].join();"
            ),
            if whole {
                "false,firstsecond"
            } else {
                "false,TypeError"
            }
        );
        assert_eq!(seen.bytes.load(Ordering::SeqCst), 11);
        assert_eq!(*seen.end.lock().unwrap(), Some(whole));
        assert!(!unsafe { super::watch_body(c.raw(), response.0, seen) });
    }
}
