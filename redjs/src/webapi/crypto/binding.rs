use super::super::{domexception, jobs, util::*};
use super::registry::{Bytes, *};
use super::{handle, registry, strings, wrap};
use crate::{ffi, glue};
use core::ffi::c_void;

type Js<T> = std::result::Result<T, u64>;
const INLINE: usize = 64 * 1024;

unsafe fn exception(g: *mut c_void, error: Error) -> u64 {
    if error.0 == "TypeError" {
        error_value(g, 1, &error.1)
    } else {
        domexception::create(g, error.0, &error.1)
    }
}

unsafe fn prop(g: *mut c_void, v: u64, name: &str) -> Js<u64> {
    let mut out = UNDEF;
    if glue::rjs_get(g, v, key(g, name), &mut out) != 0 {
        Err(out)
    } else {
        Ok(out)
    }
}

unsafe fn string(g: *mut c_void, v: u64) -> Js<String> {
    let mut s = UNDEF;
    if glue::rjs_to_string(g, v, &mut s) != 0 {
        return Err(s);
    }
    read_string(g, s).ok_or_else(|| error_value(g, 1, "Expected a string"))
}

unsafe fn sequence(g: *mut c_void, v: u64, mut accept: impl FnMut(String) -> Js<()>) -> Js<()> {
    if glue::rjs_kind(g, v) < 8 {
        return Err(error_value(g, 1, "Expected a sequence of strings"));
    }
    let atom = glue::rjs_atom_iterator(g);
    let mut method = UNDEF;
    let rc = glue::rjs_get(g, v, atom, &mut method);
    glue::rjs_atom_free(g, atom);
    if rc != 0 {
        return Err(method);
    }
    if glue::rjs_kind(g, method) != 9 {
        return Err(error_value(g, 1, "Expected an iterable"));
    }
    let iter = call(g, method, v, &[])?;
    if glue::rjs_kind(g, iter) < 8 {
        return Err(error_value(g, 1, "Expected an iterator"));
    }
    let next = prop(g, iter, "next")?;
    loop {
        let r = call(g, next, iter, &[])?;
        if glue::rjs_kind(g, r) < 8 {
            return Err(error_value(g, 1, "Expected an iterator result"));
        }
        if to_bool(g, prop(g, r, "done")?) {
            return Ok(());
        }
        accept(string(g, prop(g, r, "value")?)?)?;
    }
}

unsafe fn options(g: *mut c_void, cf: *mut c_void, i: u32) -> Js<Options> {
    let extractable = to_bool(g, cf_arg(cf, i));
    let mut usages = Usages::default();
    sequence(g, cf_arg(cf, i + 1), |name| {
        usages.insert(&name).map_err(|e| exception(g, e))
    })?;
    Ok(Options {
        extractable,
        usages,
    })
}

unsafe fn format(g: *mut c_void, v: u64) -> Js<Format> {
    match string(g, v)?.as_str() {
        "raw" => Ok(Format::Raw),
        "jwk" => Ok(Format::Jwk),
        "spki" => Ok(Format::Spki),
        "pkcs8" => Ok(Format::Pkcs8),
        _ => Err(error_value(g, 1, "Unknown key format")),
    }
}

unsafe fn numeric(g: *mut c_void, v: u64) -> Js<f64> {
    let (mut value, mut exc) = (0.0, UNDEF);
    if glue::rjs_to_number_x(g, v, &mut value, &mut exc) != 0 {
        return Err(exc);
    }
    Ok(value.trunc())
}

unsafe fn number(g: *mut c_void, v: u64, max: u32, name: &str) -> Js<u32> {
    let n = numeric(g, v)?;
    if !(0.0..=max as f64).contains(&n) {
        return Err(error_value(g, 1, &format!("{name} is outside its range")));
    }
    Ok(n as u32)
}

unsafe fn copy(g: *mut c_void, v: u64, name: &str) -> Js<Bytes> {
    let Some(b) = hold_bytes(g, v).filter(|b| !b.shared) else {
        return Err(error_value(
            g,
            1,
            &format!("{name} must be a non-shared BufferSource"),
        ));
    };
    if b.byte_length == 0 {
        return Ok(Bytes::default());
    }
    if b.data.is_null() {
        return Err(error_value(g, 1, &format!("{name} has no backing data")));
    }
    // SAFETY: the hold pins this non-shared range until the copy completes.
    Ok(Bytes::new(
        core::slice::from_raw_parts(b.data, b.byte_length).to_vec(),
    ))
}

unsafe fn key_data(g: *mut c_void, v: u64, f: Format) -> Js<KeyData> {
    if f != Format::Jwk {
        return Ok(KeyData::Raw(copy(g, v, "keyData")?));
    }
    if matches!(v, NULL | UNDEF) {
        return Ok(KeyData::Jwk(Jwk::default()));
    }
    if glue::rjs_kind(g, v) < 8 || hold_bytes(g, v).is_some() {
        return Err(error_value(g, 1, "keyData must be a JsonWebKey"));
    }
    let field = |name| -> Js<Option<String>> {
        let x = prop(g, v, name)?;
        (x != UNDEF).then(|| string(g, x)).transpose()
    };
    let alg = field("alg")?;
    let ext = prop(g, v, "ext")?;
    let k = field("k")?.map(zeroize::Zeroizing::new);
    let ops = prop(g, v, "key_ops")?;
    let key_ops = if ops == UNDEF {
        None
    } else {
        let mut names = Vec::new();
        sequence(g, ops, |name| {
            names.push(name);
            Ok(())
        })?;
        Some(names)
    };
    Ok(KeyData::Jwk(Jwk {
        alg,
        ext: (ext != UNDEF).then(|| to_bool(g, ext)),
        k,
        key_ops,
        kty: field("kty")?,
        usage: field("use")?,
    }))
}

struct Root(*mut c_void, u64);
impl Drop for Root {
    fn drop(&mut self) {
        // SAFETY: roots only live through synchronous dictionary conversion.
        unsafe { ffi::redjs_unprotect(self.0, self.1) }
    }
}

unsafe fn normalize(g: *mut c_void, v: u64, op: Op) -> Js<Params> {
    let object = glue::rjs_kind(g, v) >= 8;
    let read_name = || {
        let name = if object { prop(g, v, "name")? } else { v };
        if object && name == UNDEF {
            return Err(error_value(g, 1, "Algorithm name must be a string"));
        }
        string(g, name)
    };
    let name = read_name()?;
    let algorithm = registry(g).lookup(&name, op).map_err(|e| exception(g, e))?;
    let mut fields = Vec::new();
    let members = algorithm
        .params
        .iter()
        .find(|p| p.0 == op)
        .map_or(&[][..], |p| p.1);
    // Conversion to the operation dictionary reads the inherited member again.
    if object {
        read_name()?;
    }
    let mut delayed = Vec::new();
    for &Member(name, idl, required) in members {
        let x = if object { prop(g, v, name)? } else { UNDEF };
        if x == UNDEF {
            if required {
                return Err(error_value(
                    g,
                    1,
                    &format!("{}: {name} is required", algorithm.name),
                ));
            }
            continue;
        }
        let max = match idl {
            Idl::Hash | Idl::Buffer => {
                if matches!(idl, Idl::Buffer) && !hold_bytes(g, x).is_some_and(|b| !b.shared) {
                    return Err(error_value(
                        g,
                        1,
                        &format!("{name} must be a non-shared BufferSource"),
                    ));
                }
                ffi::redjs_protect(g, x);
                delayed.push((name, idl, Root(g, x)));
                continue;
            }
            Idl::U8 => 255,
            Idl::U16 => 65535,
            Idl::U32 => u32::MAX,
        };
        fields.push((name, Value::Number(number(g, x, max, name)?)));
    }
    for (name, idl, x) in delayed {
        let value = match idl {
            Idl::Hash => Value::Hash(normalize(g, x.1, Op::Digest)?.algorithm.name),
            _ => Value::Buffer(copy(g, x.1, name)?),
        };
        fields.push((name, value));
    }
    Ok(Params { algorithm, fields })
}

unsafe extern "C" fn free_bytes(_: *mut c_void, owner: *mut c_void) {
    // SAFETY: JSC invokes this once with the box passed to redjs_arraybuffer_external.
    drop(Box::from_raw(owner.cast::<Bytes>()));
}

unsafe fn array_buffer(g: *mut c_void, bytes: Bytes) -> Js<u64> {
    let mut bytes = Box::new(bytes);
    let mut out = UNDEF;
    if bytes.is_empty() {
        bytes.reserve(1);
    }
    let rc = ffi::redjs_arraybuffer_external(
        g,
        bytes.as_mut_ptr().cast(),
        bytes.len(),
        free_bytes as *const c_void,
        Box::into_raw(bytes).cast(),
        &mut out,
    );
    if rc == 0 {
        Ok(out)
    } else {
        Err(out)
    }
}

enum Output {
    Buffer(Bytes),
    Key(KeyHandle),
    Bool(bool),
    Jwk(Jwk),
}
unsafe fn convert(g: *mut c_void, result: Result<Output>) -> Js<u64> {
    match result.map_err(|e| exception(g, e))? {
        Output::Buffer(b) => array_buffer(g, b),
        Output::Bool(b) => Ok(enc_bool(b)),
        Output::Key(k) => {
            wrap(g, k).ok_or_else(|| exception(g, Error::unsupported("Unregistered key algorithm")))
        }
        Output::Jwk(j) => {
            let v = new_object(g, UNDEF);
            if let Some(alg) = j.alg {
                define(g, v, "alg", js_string(g, &alg), 0);
            }
            if let Some(ext) = j.ext {
                define(g, v, "ext", enc_bool(ext), 0);
            }
            if let Some(k) = j.k {
                define(g, v, "k", js_string(g, &k), 0);
            }
            if let Some(ops) = j.key_ops {
                define(
                    g,
                    v,
                    "key_ops",
                    strings(g, ops.iter().map(String::as_str)),
                    0,
                );
            }
            if let Some(kty) = j.kty {
                define(g, v, "kty", js_string(g, &kty), 0);
            }
            if let Some(usage) = j.usage {
                define(g, v, "use", js_string(g, &usage), 0);
            }
            Ok(v)
        }
    }
}

fn produced(p: &Params, opts: Options, key: KeyHandle) -> Result<Output> {
    if !std::ptr::eq(p.algorithm, key.algorithm) || key.options != opts {
        return Err(Error::operation(
            "The algorithm returned a key with unexpected properties",
        ));
    }
    Ok(Output::Key(key))
}

type Work = Box<dyn FnOnce() -> Result<Output> + Send>;
enum Lane {
    Inline,
    Regular,
    Pbkdf2,
}
fn lane(len: usize) -> Lane {
    if len > INLINE {
        Lane::Regular
    } else {
        Lane::Inline
    }
}

unsafe fn prepare(g: *mut c_void, cf: *mut c_void, method: &str) -> Js<(Lane, Work)> {
    let arg = |i| cf_arg(cf, i);
    let get_key = |i| handle(g, arg(i)).ok_or_else(|| error_value(g, 1, "Expected a CryptoKey"));
    let err = |e| exception(g, e);
    let source = |i, name: &str| {
        if hold_bytes(g, arg(i)).is_some_and(|b| !b.shared) {
            Ok(arg(i))
        } else {
            Err(error_value(
                g,
                1,
                &format!("{name} must be a non-shared BufferSource"),
            ))
        }
    };
    match method {
        "digest" => {
            let data = source(1, "data")?;
            let p = normalize(g, arg(0), Op::Digest)?;
            let bytes = copy(g, data, "data")?;
            Ok((
                lane(bytes.len()),
                Box::new(move || p.algorithm.digest.unwrap()(&p, &bytes).map(Output::Buffer)),
            ))
        }
        "importKey" => {
            let f = format(g, arg(0))?;
            if hold_bytes(g, arg(1)).is_some_and(|b| b.shared) {
                return Err(error_value(g, 1, "keyData must not be shared"));
            }
            let opts = options(g, cf, 3)?;
            let p = normalize(g, arg(2), Op::Import)?;
            let data = key_data(g, arg(1), f)?;
            Ok((
                Lane::Inline,
                Box::new(move || {
                    produced(&p, opts, p.algorithm.import.unwrap()(&p, f, data, opts)?)
                }),
            ))
        }
        "generateKey" => {
            let opts = options(g, cf, 1)?;
            let p = normalize(g, arg(0), Op::Generate)?;
            Ok((
                Lane::Inline,
                Box::new(move || produced(&p, opts, p.algorithm.generate.unwrap()(&p, opts)?)),
            ))
        }
        "exportKey" => {
            let f = format(g, arg(0))?;
            let key = get_key(1)?;
            let export = exporter(&key).map_err(err)?;
            Ok((
                Lane::Inline,
                Box::new(move || {
                    Ok(match export(&key, f)? {
                        KeyData::Raw(b) => Output::Buffer(b),
                        KeyData::Jwk(j) => Output::Jwk(j),
                    })
                }),
            ))
        }
        #[cfg(feature = "webcrypto")]
        "encrypt" | "decrypt" => {
            let k = get_key(1)?;
            let input = source(2, "data")?;
            let encrypt = method == "encrypt";
            let p = normalize(g, arg(0), if encrypt { Op::Encrypt } else { Op::Decrypt })?;
            let data = copy(g, input, "data")?;
            k.check(&p, method).map_err(err)?;
            let op = if encrypt {
                p.algorithm.encrypt
            } else {
                p.algorithm.decrypt
            }
            .unwrap();
            Ok((
                lane(data.len()),
                Box::new(move || op(&p, &k, &data).map(Output::Buffer)),
            ))
        }
        #[cfg(feature = "webcrypto")]
        "wrapKey" => {
            let f = format(g, arg(0))?;
            let key = get_key(1)?;
            let k = get_key(2)?;
            let p =
                normalize(g, arg(3), Op::Wrap).or_else(|_| normalize(g, arg(3), Op::Encrypt))?;
            k.check(&p, method).map_err(err)?;
            let export = exporter(&key).map_err(err)?;
            let op = p.algorithm.wrap.or(p.algorithm.encrypt).unwrap();
            let bytes = super::jwk::encode(export(&key, f).map_err(err)?).map_err(err)?;
            let queue = if p.algorithm.wrap.is_some() {
                Lane::Inline
            } else {
                lane(bytes.len())
            };
            Ok((
                queue,
                Box::new(move || op(&p, &k, &bytes).map(Output::Buffer)),
            ))
        }
        #[cfg(feature = "webcrypto")]
        "unwrapKey" => {
            let f = format(g, arg(0))?;
            let input = source(1, "wrappedKey")?;
            let k = get_key(2)?;
            let opts = options(g, cf, 5)?;
            let p =
                normalize(g, arg(3), Op::Unwrap).or_else(|_| normalize(g, arg(3), Op::Decrypt))?;
            let target = normalize(g, arg(4), Op::Import)?;
            let data = copy(g, input, "wrappedKey")?;
            k.check(&p, method).map_err(err)?;
            let op = p.algorithm.unwrap.or(p.algorithm.decrypt).unwrap();
            let queue = if p.algorithm.unwrap.is_some() {
                Lane::Inline
            } else {
                lane(data.len())
            };
            Ok((
                queue,
                Box::new(move || {
                    let decoded = super::jwk::decode(f, op(&p, &k, &data)?)?;
                    produced(
                        &target,
                        opts,
                        target.algorithm.import.unwrap()(&target, f, decoded, opts)?,
                    )
                }),
            ))
        }
        "sign" | "verify" => {
            let k = get_key(1)?;
            let verify = method == "verify";
            let sig = verify.then(|| source(2, "signature")).transpose()?;
            let input = source(if verify { 3 } else { 2 }, "data")?;
            let p = normalize(g, arg(0), if verify { Op::Verify } else { Op::Sign })?;
            let sig = sig.map(|v| copy(g, v, "signature")).transpose()?;
            let data = copy(g, input, "data")?;
            k.check(&p, method).map_err(err)?;
            Ok((
                lane(data.len() + sig.as_ref().map_or(0, |s| s.len())),
                Box::new(move || match sig {
                    Some(sig) => p.algorithm.verify.unwrap()(&p, &k, &sig, &data).map(Output::Bool),
                    None => p.algorithm.sign.unwrap()(&p, &k, &data).map(Output::Buffer),
                }),
            ))
        }
        "deriveBits" | "deriveKey" => {
            let k = get_key(1)?;
            let opts = (method == "deriveKey")
                .then(|| options(g, cf, 3))
                .transpose()?;
            let length = if opts.is_none() && !matches!(arg(2), NULL | UNDEF) {
                Some(numeric(g, arg(2))?.rem_euclid(4294967296.0) as u32)
            } else {
                None
            };
            let p = normalize(g, arg(0), Op::Derive)?;
            let target = if let Some(opts) = opts {
                Some((
                    normalize(g, arg(2), Op::Import)?,
                    normalize(g, arg(2), Op::Length)?,
                    opts,
                ))
            } else {
                None
            };
            k.check(&p, method).map_err(err)?;
            let lane = if p.algorithm.name == "PBKDF2" {
                Lane::Pbkdf2
            } else {
                Lane::Inline
            };
            Ok((
                lane,
                Box::new(move || {
                    let derive = p.algorithm.derive_bits.unwrap();
                    if let Some((import, length, opts)) = target {
                        let bits = length.algorithm.key_length.unwrap()(&length)?;
                        let data = KeyData::Raw(derive(&p, &k, bits)?);
                        produced(
                            &import,
                            opts,
                            import.algorithm.import.unwrap()(&import, Format::Raw, data, opts)?,
                        )
                    } else {
                        derive(&p, &k, length).map(Output::Buffer)
                    }
                }),
            ))
        }
        _ => unreachable!(),
    }
}

fn exporter(key: &KeyHandle) -> Result<ExportFn> {
    let export = key
        .algorithm
        .export
        .ok_or_else(|| Error::unsupported("This algorithm cannot export keys"))?;
    if !key.options.extractable {
        return Err(Error::access("Key is not extractable"));
    }
    Ok(export)
}

unsafe fn invoke(g: *mut c_void, cf: *mut c_void, method: &str, arity: u32) -> u64 {
    if cf_this(cf) != with_state(g, |s| s.subtle) {
        return rejected_promise(g, 1, "Illegal invocation");
    }
    if cf_argc(cf) < arity {
        return rejected_promise(g, 1, &format!("{method}: missing argument"));
    }
    let (lane, work) = match prepare(g, cf, method) {
        Ok(job) => job,
        Err(e) => return domexception::rejected_with(g, e),
    };
    let run = move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
            .unwrap_or_else(|_| Err(Error::operation("Cryptographic operation failed")))
    };
    if matches!(lane, Lane::Inline) {
        return match convert(g, run()) {
            Ok(v) => resolved_promise(g, v),
            Err(e) => domexception::rejected_with(g, e),
        };
    }
    let (mut resolve, mut reject, mut promise) = (0, 0, 0);
    if ffi::redjs_promise_create(g, &mut resolve, &mut reject, &mut promise) != 0 {
        return UNDEF;
    }
    ffi::redjs_protect(g, resolve);
    ffi::redjs_protect(g, reject);
    let kind = if matches!(lane, Lane::Pbkdf2) {
        jobs::Kind::Pbkdf2
    } else {
        jobs::Kind::Crypto
    };
    jobs::run(g, kind, run, move |g, result| {
        // SAFETY: the inbox only runs this callback in the original live context.
        unsafe {
            let (f, v) = match convert(g, result) {
                Ok(v) => (resolve, v),
                Err(e) => (reject, e),
            };
            let _ = call(g, f, UNDEF, &[v]);
            ffi::redjs_unprotect(g, resolve);
            ffi::redjs_unprotect(g, reject);
        }
    });
    promise
}

macro_rules! methods {
    ($( $fn:ident, $name:literal, $arity:literal; )*) => {
        $(
        #[crate::host_fn]
        unsafe fn $fn(g:*mut c_void,cf:*mut c_void)->u64 { invoke(g,cf,$name,$arity) }
        )*
        pub(super) const METHODS:&[(&str,u32,HostFn)]=&[$(($name,$arity,$fn)),*];
    }
}
#[cfg(not(feature = "webcrypto"))]
methods! { digest,"digest",2; }
#[cfg(feature = "webcrypto")]
methods! {
    digest,"digest",2;
    generate_key,"generateKey",3;
    import_key,"importKey",5;
    export_key,"exportKey",2;
    encrypt,"encrypt",3;
    decrypt,"decrypt",3;
    wrap_key,"wrapKey",4;
    unwrap_key,"unwrapKey",7;
    sign,"sign",3;
    verify,"verify",4;
    derive_bits,"deriveBits",2;
    derive_key,"deriveKey",5;
}
