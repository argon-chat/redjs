//! A context whose Web Audio was cut out: what it lacks is what `WEB_AUDIO.names` says it does. Its own
//! process, as it edits the table of removed features of the running image.

use redjs::api::Context;
use redjs::trim::{self, WEB_AUDIO};
use std::collections::BTreeSet;
use std::ffi::c_void;

extern "C" {
    static Bun__removableFeatureState: [u8; 0];
}

#[cfg(windows)]
unsafe fn make_writable(page: *mut c_void, bytes: usize) {
    extern "system" {
        fn VirtualProtect(at: *mut c_void, bytes: usize, to: u32, old: *mut u32) -> i32;
    }
    assert_ne!(VirtualProtect(page, bytes, 4, &mut 0), 0);
}

#[cfg(unix)]
unsafe fn make_writable(page: *mut c_void, bytes: usize) {
    assert_eq!(
        libc::mprotect(page, bytes, libc::PROT_READ | libc::PROT_WRITE),
        0
    );
}

fn remove(id: u16) {
    const REMOVAL: usize = 24;
    const PAGE: usize = 1 << 14;
    // SAFETY: the byte is inside the engine glue's table, and only this thread runs.
    unsafe {
        let byte = (&raw const Bun__removableFeatureState as *mut u8).add(REMOVAL + id as usize);
        make_writable((byte as usize & !(PAGE - 1)) as *mut c_void, PAGE);
        byte.write_volatile(1);
    }
}

fn context() -> Context {
    let c = Context::new();
    // SAFETY: the context is live and this thread made it.
    let rc = unsafe {
        assert_eq!(redjs::ffi::redjs_web_install(c.raw()), 0);
        redjs::ffi::redjs_webshim_install(c.raw(), core::ptr::null(), 0, core::ptr::null(), 0)
    };
    assert_eq!(rc, 0);
    c
}

fn names(ctx: &Context) -> BTreeSet<String> {
    let list = ctx
        .eval(
            "[globalThis, navigator].flatMap((o) =>
                Object.getOwnPropertyNames(o).filter((n) => o[n] !== undefined)).join()",
        )
        .unwrap();
    let list = ctx.to_rust_string(list).unwrap();
    list.split(',').map(str::to_string).collect()
}

fn known(name: &str) -> bool {
    WEB_AUDIO.names.iter().any(|n| match n.strip_suffix('*') {
        Some(start) => name.starts_with(start),
        None => name == *n,
    })
}

#[test]
fn a_context_without_web_audio_lacks_the_names_of_the_part() {
    let whole = names(&context());
    remove(WEB_AUDIO.id);
    assert!(!trim::present::<{ WEB_AUDIO.id }>());
    let cut = context();
    let said = cut
        .eval(
            "(() => {
                const said = [];
                console.error = (m) => said.push(m);
                AudioContext; AudioContext; navigator.mediaDevices;
                AudioContext = 5;
                const assigned = AudioContext === 5;
                delete globalThis.AudioContext;
                return `${said.length} ${assigned}`;
            })()",
        )
        .unwrap();
    assert_eq!(cut.to_rust_string(said).unwrap(), "2 true");

    let left = names(&cut);
    let gone: Vec<_> = whole.difference(&left).collect();
    assert!(gone.len() > 30, "{gone:?}");
    let unknown: Vec<_> = gone.into_iter().filter(|n| !known(n)).collect();
    assert!(
        unknown.is_empty(),
        "add these to WEB_AUDIO.names: {unknown:?}"
    );
    let shared: Vec<_> = left.iter().filter(|n| known(n)).collect();
    assert!(shared.is_empty(), "these stay without the part: {shared:?}");

    // SAFETY: this thread made the context, and no JavaScript runs.
    unsafe { redjs::web::pump(cut.raw(), redjs::web::PUMP_TIMERS, std::ptr::null_mut()) };
    redjs::web::next_work_ms(cut.raw());
}
