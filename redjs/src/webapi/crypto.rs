//! Native Web Crypto.
use super::util::*;
use core::ffi::c_void;
use std::sync::OnceLock;
mod algorithms;
#[cfg(all(test, feature = "webcrypto"))]
mod behavior;
mod binding;
#[cfg(feature = "webcrypto")]
mod cipher;
#[cfg(feature = "webcrypto")]
mod jwk;
mod registry;
use binding::*;
pub use registry::{Bytes, *};

use crate::glue;

// Private slot bags carry their receiver, so Object.create(crypto) cannot
// inherit a brand and a Proxy around it cannot substitute its own identity.
unsafe fn crypto_bag(g: *mut c_void, receiver: u64) -> Option<u64> {
    if !is_cell(receiver) {
        return None;
    }
    let bag = get_a(g, receiver, with_state(g, |s| s.s_crypto));
    (is_cell(bag) && get(g, bag, "receiver") == receiver).then_some(bag)
}
unsafe fn registry_class() -> crate::capi::JSClassRef {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| make_host_class::<Registry>("SubtleCrypto") as usize) as _
}
unsafe fn key_class() -> crate::capi::JSClassRef {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| make_host_class::<KeyHandle>("CryptoKey") as usize) as _
}
pub(super) unsafe fn registry(g: *mut c_void) -> Registry {
    let subtle = with_state(g, |s| s.subtle);
    host_data::<Registry>(g, registry_class(), subtle)
        .expect("installed SubtleCrypto")
        .clone()
}
pub(super) unsafe fn handle(g: *mut c_void, value: u64) -> Option<KeyHandle> {
    host_data::<KeyHandle>(g, key_class(), value).map(|k| k.clone())
}
unsafe fn freeze_value(g: *mut c_void, obj: u64) {
    let _ = call(g, with_state(g, |s| s.object_freeze), UNDEF, &[obj]);
}
unsafe fn strings<'a>(g: *mut c_void, values: impl Iterator<Item = &'a str>) -> u64 {
    let a = new_array(g);
    for (i, s) in values.enumerate() {
        set_i(g, a, i as u32, js_string(g, s));
    }
    a
}
pub(super) unsafe fn wrap(g: *mut c_void, key: KeyHandle) -> Option<u64> {
    if !registry(g)
        .algorithms()
        .iter()
        .any(|a| std::ptr::eq(*a, key.algorithm))
    {
        return None;
    }
    let st = with_state(g, |s| *s);
    if st.key_proto == UNDEF {
        return None;
    }
    let algorithm = new_object(g, UNDEF);
    define(g, algorithm, "name", js_string(g, key.algorithm.name), 0);
    if let Some(hash) = key.params.hash {
        let h = new_object(g, UNDEF);
        define(g, h, "name", js_string(g, hash), 0);
        freeze_value(g, h);
        define(g, algorithm, "hash", h, 0);
    }
    if let Some(length) = key.params.length {
        define(g, algorithm, "length", enc_f64(length as f64), 0);
    }
    if let Some(curve) = key.params.named_curve {
        define(g, algorithm, "namedCurve", js_string(g, curve), 0);
    }
    freeze_value(g, algorithm);
    let usages = strings(g, key.options.usages.names());
    freeze_value(g, usages);
    let obj = host_create(g, key_class(), st.key_proto, key);
    glue::rjs_define(g, obj, st.key_algorithm, algorithm, 0);
    glue::rjs_define(g, obj, st.key_usages, usages, 0);
    Some(obj)
}
#[crate::host_fn]
unsafe fn key_type(g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(k) = handle(g, cf_this(cf)) else {
        return throw_type_error(g, "Illegal invocation");
    };
    js_string(g, k.kind.name())
}
#[crate::host_fn]
unsafe fn extractable(g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(k) = handle(g, cf_this(cf)) else {
        return throw_type_error(g, "Illegal invocation");
    };
    enc_bool(k.options.extractable)
}
#[crate::host_fn]
unsafe fn key_algorithm(g: *mut c_void, cf: *mut c_void) -> u64 {
    if handle(g, cf_this(cf)).is_none() {
        return throw_type_error(g, "Illegal invocation");
    }
    get_a(g, cf_this(cf), with_state(g, |s| s.key_algorithm))
}
#[crate::host_fn]
unsafe fn key_usages(g: *mut c_void, cf: *mut c_void) -> u64 {
    if handle(g, cf_this(cf)).is_none() {
        return throw_type_error(g, "Illegal invocation");
    }
    get_a(g, cf_this(cf), with_state(g, |s| s.key_usages))
}
#[crate::host_fn]
unsafe fn get_subtle(g: *mut c_void, frame: *mut c_void) -> u64 {
    let Some(bag) = crypto_bag(g, cf_this(frame)) else {
        return throw_type_error(g, "Illegal invocation");
    };
    get(g, bag, "subtle")
}
#[crate::host_fn]
unsafe fn get_random_values(g: *mut c_void, cf: *mut c_void) -> u64 {
    if crypto_bag(g, cf_this(cf)).is_none() {
        return throw_type_error(g, "Illegal invocation");
    }
    let view = cf_arg(cf, 0);
    let mut ta = crate::ffi::RjsTaInfo::default();
    if glue::rjs_typedarray_info(g, view, &mut ta) != 0 {
        return throw_type_error(
            g,
            "crypto.getRandomValues: argument must be an integer typed array",
        );
    }
    // Spec: integer-typed arrays only — a Float16/32/64Array or DataView is
    // "a TypeMismatchError DOMException" (a non-view is the IDL TypeError
    // above) — and at most 65536 bytes, past which "a QuotaExceededError".
    if matches!(ta.kind, 8 | 9 | 12 | 13) {
        return super::domexception::throw(
            g,
            "TypeMismatchError",
            "Failed to execute 'getRandomValues' on 'Crypto': The provided ArrayBufferView is of type \
             float or a DataView, which is not an integer array type.",
        );
    }
    if ta.byte_length > 65536 {
        let msg = format!(
            "Failed to execute 'getRandomValues' on 'Crypto': The ArrayBufferView's byte length ({}) \
             exceeds the number of bytes of entropy available via this API (65536).",
            ta.byte_length
        );
        glue::rjs_throw(
            g,
            super::domexception::create_quota_exceeded(
                g,
                &msg,
                Some(65536.0),
                Some(ta.byte_length as f64),
            ),
        );
        return UNDEF;
    }
    if ta.detached == 0 && !ta.data.is_null() && ta.byte_length > 0 {
        let buf = core::slice::from_raw_parts_mut(ta.data as *mut u8, ta.byte_length as usize);
        let _ = getrandom::fill(buf);
    }
    view // spec: returns the same array
}

#[crate::host_fn]
unsafe fn random_uuid(g: *mut c_void, cf: *mut c_void) -> u64 {
    if crypto_bag(g, cf_this(cf)).is_none() {
        return throw_type_error(g, "Illegal invocation");
    }
    new_uuid(g)
}

pub(super) unsafe fn new_uuid(g: *mut c_void) -> u64 {
    let mut b = [0u8; 16];
    let _ = getrandom::fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant 10
    let s = format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    );
    js_string(g, &s)
}

/// Where an algorithm's key advisory goes; called on the JS thread of the context that met the key.
pub type AdvisorySink = unsafe fn(*mut c_void, &str);

fn advised() -> &'static std::sync::Mutex<(Option<AdvisorySink>, Vec<&'static str>)> {
    static A: OnceLock<std::sync::Mutex<(Option<AdvisorySink>, Vec<&'static str>)>> =
        OnceLock::new();
    A.get_or_init(Default::default)
}

/// Routes key advisories to the embedder's log instead of stderr.
pub fn set_advisory_sink(sink: AdvisorySink) {
    advised().lock().unwrap().0 = Some(sink);
}

/// Every key advisory said so far, in order.
pub fn advisories() -> Vec<&'static str> {
    advised().lock().unwrap().1.clone()
}

pub(super) unsafe fn advise(g: *mut c_void, key: &KeyHandle) {
    let Some(msg) = key.algorithm.advisory.and_then(|a| a(&key.params)) else {
        return;
    };
    let sink = {
        let mut a = advised().lock().unwrap();
        if a.1.contains(&msg) {
            return;
        }
        a.1.push(msg);
        a.0
    };
    match sink {
        Some(sink) => sink(g, msg),
        None => eprintln!("[redjs] {msg}"),
    }
}

pub unsafe fn install(g: *mut c_void) {
    install_profile(g, false)
}

pub(super) unsafe fn install_profile(g: *mut c_void, isolate: bool) {
    install_registry(g, isolate, Registry::default())
}
pub(super) unsafe fn install_registry(g: *mut c_void, isolate: bool, registry: Registry) {
    let define_class = if isolate {
        define_class_unpublished
    } else {
        define_class
    };
    if cfg!(feature = "webcrypto") {
        let key = define_class(
            g,
            &ClassSpec {
                name: "CryptoKey",
                arity: 0,
                construct: None,
                parent_proto: 0,
                methods: &[],
                getters: &[
                    ("type", key_type),
                    ("extractable", extractable),
                    ("algorithm", key_algorithm),
                    ("usages", key_usages),
                ],
                accessors: &[],
            },
        );
        let freeze = get(g, get(g, glue::rjs_global(g), "Object"), "freeze");
        crate::ffi::redjs_protect(g, freeze);
        update_state(g, |s| {
            s.key_proto = key.proto;
            s.object_freeze = freeze;
        });
    }
    let subtle_class = define_class(
        g,
        &ClassSpec {
            name: "SubtleCrypto",
            arity: 0,
            construct: None,
            parent_proto: 0,
            methods: METHODS,
            getters: &[],
            accessors: &[],
        },
    );
    let crypto_class = define_class(
        g,
        &ClassSpec {
            name: "Crypto",
            arity: 0,
            construct: None,
            parent_proto: 0,
            methods: &[
                ("getRandomValues", 1, get_random_values),
                ("randomUUID", 0, random_uuid),
            ],
            getters: &[("subtle", get_subtle)],
            accessors: &[],
        },
    );
    let subtle = host_create(g, registry_class(), subtle_class.proto, registry);
    crate::ffi::redjs_protect(g, subtle);
    update_state(g, |s| s.subtle = subtle);
    let crypto = new_object(g, crypto_class.proto);
    let bag = new_object(g, UNDEF);
    define(g, bag, "receiver", crypto, 0);
    define(g, bag, "subtle", subtle, 0);
    glue::rjs_define(g, crypto, with_state(g, |s| s.s_crypto), bag, 0);
    define(g, glue::rjs_global(g), "crypto", crypto, 2);
}

#[cfg(test)]
mod tests {
    use super::super::testing::{ctx, ok};
    #[test]
    fn crypto_singletons_have_native_interfaces_and_keep_their_operations() {
        let context = ctx();
        ok(&context, "crypto instanceof Crypto && crypto.subtle instanceof SubtleCrypto && Object.getPrototypeOf(crypto) === Crypto.prototype && Object.getPrototypeOf(crypto.subtle) === SubtleCrypto.prototype");
        ok(&context, "Object.prototype.toString.call(crypto) === '[object Crypto]' && Object.prototype.toString.call(crypto.subtle) === '[object SubtleCrypto]'");
        ok(&context, "(() => { const a = new Uint8Array(16); return crypto.getRandomValues(a) === a && /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(crypto.randomUUID()) && crypto.subtle.digest('SHA-256', a) instanceof Promise; })()");
    }
    #[test]
    fn native_digest_keeps_its_known_sha256_bytes() {
        let context = ctx();
        context.eval("crypto.subtle.digest('SHA-256', new Uint8Array([1,2,3])).then(bytes => { globalThis.__digestHex = Array.from(new Uint8Array(bytes), byte => byte.toString(16).padStart(2, '0')).join(''); })").unwrap();
        context.drain_microtasks();
        assert_eq!(
            context
                .to_rust_string(context.global_get("__digestHex").unwrap())
                .unwrap(),
            "039058c6f2c0cb492c533b0a4d14ef77cc0f78abccced5287d84a1a2011cfb81"
        );
    }

    #[test]
    fn crypto_constructors_and_forged_receivers_are_rejected() {
        let context = ctx();
        ok(&context, "(() => { const attempts = [() => Crypto(), () => new Crypto(), () => SubtleCrypto(), () => new SubtleCrypto(), () => Crypto.prototype.randomUUID.call({}), () => Crypto.prototype.randomUUID.call(Object.create(crypto)), () => Crypto.prototype.getRandomValues.call(Object.create(Crypto.prototype), new Uint8Array(1)), () => Object.getOwnPropertyDescriptor(Crypto.prototype, 'subtle').get.call({})]; return attempts.every(f => { try { f(); return false; } catch (e) { return e instanceof TypeError; } }); })()");
        context.eval("SubtleCrypto.prototype.digest.call(Object.create(crypto.subtle), 'SHA-256', new Uint8Array(1)).catch(e=>globalThis.badReceiver=e instanceof TypeError)").unwrap();
        context.drain_microtasks();
        ok(&context, "badReceiver");
    }
}
