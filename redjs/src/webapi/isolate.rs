//! Compute-only globals for a dedicated isolate VM.

use super::util::*;
use crate::glue;
use core::ffi::c_void;
use std::cell::RefCell;
use std::collections::HashMap;

pub type ErrorHandler = unsafe fn(*mut c_void, u64);
thread_local! {
    static ERRORS: RefCell<HashMap<usize, ErrorHandler>> = RefCell::new(HashMap::new());
}

pub(crate) unsafe fn report(g: *mut c_void, error: u64) -> bool {
    if let Some(handler) = ERRORS.with(|errors| errors.borrow().get(&(g as usize)).copied()) {
        handler(g, error);
        return true;
    }
    false
}

pub(crate) fn forget(gone: crate::context::Gone) {
    ERRORS.with(|errors| errors.borrow_mut().remove(&gone.key));
}

pub struct ScopeSpec<'a> {
    pub name: &'a str,
    pub wasm: bool,
    pub print: HostFn,
    pub post_message: HostFn,
    pub close: HostFn,
    pub on_error: Option<ErrorHandler>,
}

const SUPPRESSED: &[&str] = &["SharedArrayBuffer", "ShadowRealm", "$vm"];

/// Installs the compute scope on a fresh context. Failure requires discarding the context.
///
/// # Safety
/// The caller owns the VM and has evaluated no source or installed any other scope in it.
pub unsafe fn install_isolate(g: *mut c_void, spec: &ScopeSpec<'_>) -> Result<(), &'static str> {
    if has_state(g) || crate::web::has_scheduler(g) {
        return Err("The isolate requires a fresh VM");
    }
    let global = glue::rjs_global(g);
    for &name in SUPPRESSED
        .iter()
        .chain((!spec.wasm).then_some(&"WebAssembly"))
    {
        let key = atom(g, name);
        let removed = glue::rjs_delete(g, global, key) == 1 && glue::rjs_has(g, global, key) == 0;
        glue::rjs_atom_free(g, key);
        if !removed {
            return Err(name);
        }
    }
    if glue::rjs_hide_shared_buffer_constructor(g) != 0 {
        return Err("SharedArrayBuffer.prototype.constructor");
    }
    crate::web::start_time_origin(g);
    if crate::web::install_scheduler(g, true) != 0 {
        return Err("The isolate timer functions could not be installed");
    }
    super::initial_state(g);
    let (event, custom, target) = super::events::install_profile(g, true);
    let target_proto = target.proto;
    super::websocket::install_message_event(g, event.proto, false);
    update_state(g, |st| {
        st.event = event;
        st.custom_event = custom;
        st.event_target = target;
    });
    super::domexception::install_profile(g, true);
    super::textcodec::install(g);
    let (url_class, url, usp_class, usp, iter_class, iterator) =
        super::url::install_profile(g, false);
    update_state(g, |st| {
        st.url_class = url_class;
        st.url = url;
        st.usp_class = usp_class;
        st.usp = usp;
        st.usp_iter_class = iter_class;
        st.usp_iter_proto = iterator;
    });
    super::crypto::install_profile(g, true);
    super::abort::install(g, target_proto);
    super::platform::install_base64(g);
    super::serialize::install(g);
    super::messaging::install_inbox(g);

    glue::rjs_global_reset_prototype(g, target_proto);
    let proxy = glue::rjs_global_this(g);
    if proxy != with_state(g, |s| s.global_proxy) {
        crate::ffi::redjs_protect(g, proxy);
        crate::ffi::redjs_unprotect(g, with_state(g, |s| s.global_proxy));
        update_state(g, |st| {
            st.global_proxy = proxy;
        });
        define(g, global, "globalThis", proxy, 2);
    }
    define(g, global, "self", with_state(g, |s| s.global_proxy), 2);
    define(g, global, "name", js_string(g, spec.name), 1 | 2 | 4);
    define(g, global, "onmessage", NULL, 0);
    for (name, arity, function) in [
        ("postMessage", 1, spec.post_message),
        ("close", 0, spec.close),
    ] {
        define(g, global, name, make_fn(g, name, arity, function), 2);
    }
    super::bootstrap::install_console(g, Some(spec.print))
        .map_err(|_| "The isolate console could not be installed")?;
    if let Some(handler) = spec.on_error {
        ERRORS.with(|errors| errors.borrow_mut().insert(g as usize, handler));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Context;
    use crate::webapi::testing::{ok, s};

    #[crate::host_fn]
    unsafe fn noop(_g: *mut c_void, _cf: *mut c_void) -> u64 {
        UNDEF
    }

    const NAMES: &str = concat!(
        "AbortController AbortSignal AggregateError Array ArrayBuffer AsyncDisposableStack Atomics ",
        "BigInt BigInt64Array BigUint64Array Boolean DOMException DataView Date DisposableStack Error ",
        "EvalError Event EventTarget FinalizationRegistry Float16Array Float32Array Float64Array Function ",
        "Infinity Int16Array Int32Array Int8Array Intl Iterator JSON Map Math NaN Number Object Promise ",
        "Proxy RangeError ReferenceError Reflect RegExp Set String SuppressedError Symbol SyntaxError ",
        "Temporal TextDecoder TextEncoder TypeError URIError URL URLSearchParams Uint16Array Uint32Array ",
        "Uint8Array Uint8ClampedArray WeakMap WeakRef WeakSet atob btoa clearInterval ",
        "clearTimeout close console crypto decodeURI decodeURIComponent encodeURI encodeURIComponent ",
        "escape eval globalThis isFinite isNaN name onmessage parseFloat parseInt performance ",
        "postMessage queueMicrotask self setInterval setTimeout structuredClone undefined unescape",
    );

    fn spec(wasm: bool) -> ScopeSpec<'static> {
        ScopeSpec {
            name: "test",
            wasm,
            print: noop,
            post_message: noop,
            close: noop,
            on_error: None,
        }
    }

    #[test]
    fn error_handlers_belong_to_each_context_and_leave_no_pending_exception() {
        unsafe fn throws(g: *mut c_void, _: u64) {
            define(g, crate::glue::rjs_global(g), "reported", TRUE, 0);
            throw_type_error(g, "from the handler");
        }
        let first = Context::new();
        let other = Context::new();
        unsafe {
            install_isolate(
                first.raw(),
                &ScopeSpec {
                    on_error: Some(throws),
                    ..spec(false)
                },
            )
            .unwrap();
            install_isolate(other.raw(), &spec(false)).unwrap();
            assert!(!report(other.raw(), UNDEF));
            crate::agent::destroy(other.raw(), None).unwrap();
            first.eval("Promise.reject('from the guest')").unwrap();
            first.drain_microtasks();
            assert_eq!(glue::rjs_exception_pending(first.raw(), &mut 0), 0);
            ok(&first, "globalThis.reported === true");
            crate::agent::destroy(first.raw(), None).unwrap();
        }
    }

    #[test]
    fn compute_scope() {
        for wasm in [false, true] {
            let context = Context::new();
            let has_wasm = !context.global_get("WebAssembly").unwrap().is_undefined();
            unsafe { install_isolate(context.raw(), &spec(wasm)).unwrap() };
            let mut expected = NAMES.split_whitespace().collect::<Vec<_>>();
            if wasm && has_wasm {
                expected.push("WebAssembly");
                expected.sort_unstable();
                ok(&context, "Object.getPrototypeOf(new WebAssembly.Memory({initial:1, maximum:1, shared:true}).buffer).constructor === Object");
            }
            assert_eq!(
                s(
                    &context,
                    "Object.getOwnPropertyNames(globalThis).sort().join(' ')"
                ),
                expected.join(" ")
            );
            ok(&context, "self === globalThis && name === 'test' && !('SharedArrayBuffer' in self) && typeof fetch === 'undefined' && Number.isInteger(performance.now())");
            ok(&context, "structuredClone({v: new Uint8Array([5])}).v[0] === 5 && new URL('https://example.org').hostname === 'example.org' && typeof URL.revokeObjectURL === 'undefined'");
            unsafe { crate::agent::destroy(context.raw(), None).unwrap() };
        }
    }

    #[test]
    fn a_nonconfigurable_suppressed_name_aborts_install() {
        let c = Context::new();
        c.define(
            c.global(),
            &c.atom("ShadowRealm"),
            crate::api::Value::undefined(),
            4,
        )
        .unwrap();
        unsafe {
            assert_eq!(install_isolate(c.raw(), &spec(false)), Err("ShadowRealm"));
            assert!(!has_state(c.raw()));
            crate::agent::destroy(c.raw(), None).unwrap();
        }
    }
}
