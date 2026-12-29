//! URL→file resolution for fetch/Image + content-type guessing + data: URI
//! decoding.

use core::ffi::c_void;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Default, Clone)]
pub struct Roots {
    pub scripts: PathBuf,
    pub assets: PathBuf,
}

fn roots() -> &'static Mutex<HashMap<usize, Roots>> {
    static R: OnceLock<Mutex<HashMap<usize, Roots>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn set_roots(g: *mut c_void, scripts: &str, assets: &str) {
    roots().lock().unwrap().insert(
        g as usize,
        Roots {
            scripts: PathBuf::from(scripts),
            assets: PathBuf::from(assets),
        },
    );
}

pub fn get_roots(g: *mut c_void) -> Roots {
    roots()
        .lock()
        .unwrap()
        .get(&(g as usize))
        .cloned()
        .unwrap_or_default()
}

// --- host content provider -------------------------------------------------
// An embedder can route every content-relative local read through a single
// host-side content provider (an asset bank or loose files), registered
// per context via `redjs_content_provider_set`. Standard C ABI — these are
// called BY Rust, not by JSC, so no SysV trampoline is involved.

/// Receives the full decoded bytes of one read. Called exactly once per hit.
pub type ContentSinkFn = unsafe extern "C" fn(sink_ctx: *mut c_void, ptr: *const u8, len: usize);

/// Host read: UTF-8 content-relative path in, `sink` called once with the
/// decoded bytes on success. Returns 0 on hit, non-zero on miss (the caller
/// then falls back to on-disk root resolution).
pub type ContentReadFn = unsafe extern "C" fn(
    path_ptr: *const u8,
    path_len: usize,
    sink: ContentSinkFn,
    sink_ctx: *mut c_void,
) -> i32;

#[derive(Clone, Copy)]
enum Provider {
    Host(ContentReadFn),
    #[cfg(feature = "no-jsc")]
    Package(fn(&str) -> Option<&'static [u8]>),
}

impl Provider {
    fn read(self, key: &str) -> Option<Vec<u8>> {
        match self {
            Provider::Host(read) => {
                let mut bytes = Vec::new();
                // SAFETY: the host reads the key synchronously and the sink borrows this vector.
                let rc = unsafe {
                    read(
                        key.as_ptr(),
                        key.len(),
                        vec_sink,
                        &mut bytes as *mut Vec<u8> as *mut c_void,
                    )
                };
                if rc != 0 {
                    return None;
                }
                Some(bytes)
            }
            #[cfg(feature = "no-jsc")]
            Provider::Package(read) => read(key).map(<[u8]>::to_vec),
        }
    }
}

fn providers() -> &'static Mutex<HashMap<usize, Provider>> {
    static P: OnceLock<Mutex<HashMap<usize, Provider>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

#[test]
fn content_provider_distinguishes_empty_content_from_an_unhandled_key() {
    unsafe extern "C" fn read(
        path: *const u8,
        len: usize,
        sink: ContentSinkFn,
        ctx: *mut c_void,
    ) -> i32 {
        // SAFETY: Provider::read holds both the key and destination through the callback.
        unsafe {
            match std::slice::from_raw_parts(path, len) {
                b"empty" => sink(ctx, std::ptr::null(), 0),
                b"file" => sink(ctx, b"hello".as_ptr(), 5),
                _ => return 1,
            }
        }
        0
    }
    let provider = Provider::Host(read);
    assert_eq!(provider.read("empty"), Some(vec![]));
    assert_eq!(provider.read("file").unwrap(), b"hello");
    assert_eq!(provider.read("missing"), None);
}

pub fn set_content_provider(g: *mut c_void, read: Option<ContentReadFn>) {
    let mut map = providers().lock().unwrap();
    match read {
        Some(f) => {
            map.insert(g as usize, Provider::Host(f));
        }
        None => {
            map.remove(&(g as usize));
        }
    }
}

/// Serve local URLs only from the mapped application package, with no disk fallback.
#[cfg(feature = "no-jsc")]
pub fn set_package_provider(g: *mut c_void, read: fn(&str) -> Option<&'static [u8]>) {
    providers()
        .lock()
        .unwrap()
        .insert(g as usize, Provider::Package(read));
}

fn bases() -> &'static Mutex<HashMap<usize, ::url::Url>> {
    static B: OnceLock<Mutex<HashMap<usize, ::url::Url>>> = OnceLock::new();
    B.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Local reads of `g` resolve against `base` (a worker's URL): relative URLs and absolute ones of
/// its origin name the file at their path; anything else is not local to it.
#[cfg(feature = "workers")]
pub(crate) fn set_base(g: *mut c_void, base: ::url::Url) {
    bases().lock().unwrap().insert(g as usize, base);
}

/// A recycled address must not inherit another context's roots or provider.
pub(crate) fn forget(gone: crate::context::Gone) {
    roots().lock().unwrap().remove(&gone.key);
    providers().lock().unwrap().remove(&gone.key);
    bases().lock().unwrap().remove(&gone.key);
}

fn get_content_provider(g: *mut c_void) -> Option<Provider> {
    providers().lock().unwrap().get(&(g as usize)).copied()
}

#[cfg(feature = "workers")]
/// Where a context's local reads come from, to hand to a context that reads the same files.
#[derive(Clone, Default)]
pub(crate) struct Source {
    pub roots: Roots,
    provider: Option<Provider>,
}

#[cfg(feature = "workers")]
pub(crate) fn source_of(g: *mut c_void) -> Source {
    Source {
        roots: get_roots(g),
        provider: get_content_provider(g),
    }
}

#[cfg(feature = "workers")]
pub(crate) fn set_source(g: *mut c_void, source: &Source) {
    roots()
        .lock()
        .unwrap()
        .insert(g as usize, source.roots.clone());
    match source.provider {
        Some(Provider::Host(read)) => set_content_provider(g, Some(read)),
        #[cfg(feature = "no-jsc")]
        Some(Provider::Package(read)) => set_package_provider(g, read),
        None => set_content_provider(g, None),
    }
}

/// `url` as seen from `base`: the path it names when it is local to `base`'s origin.
fn path_key(base: &::url::Url, url: &str) -> Option<String> {
    let abs = base.join(url).ok()?;
    if !super::util::same_origin(&abs, base) {
        return None;
    }
    let path = abs.path();
    let decoded = percent_decode(path.trim_start_matches('/'));
    String::from_utf8(decoded).ok().filter(|p| !p.is_empty())
}

/// The bytes of an app file by its content key (`dir/file.js`): the provider first, then the roots.
#[cfg(all(feature = "workers", not(feature = "no-jsc")))]
pub(crate) fn read_key(source: &Source, key: &str) -> Option<Vec<u8>> {
    let key = clean_relative(key)?;
    if let Some(provider) = source.provider {
        if let Some(bytes) = provider.read(&key) {
            return Some(bytes);
        }
    }
    let path = resolve_local(&source.roots, &key)?;
    std::fs::read(path).ok()
}

/// The bytes `url` names for a script loaded from `base`: a `data:` URL, or a file of `base`'s
/// origin through `source`.
#[cfg(all(feature = "workers", not(feature = "no-jsc")))]
pub(crate) fn read_script(source: &Source, base: &::url::Url, url: &::url::Url) -> Option<Vec<u8>> {
    if url.scheme() == "data" {
        let f = fetch_data_uri(&url.as_str()["data:".len()..]);
        return f.ok.then_some(f.bytes);
    }
    read_key(source, &path_key(base, url.as_str())?)
}

unsafe extern "C" fn vec_sink(sink_ctx: *mut c_void, ptr: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    let vec = &mut *(sink_ctx as *mut Vec<u8>);
    vec.extend_from_slice(core::slice::from_raw_parts(ptr, len));
}

/// URL → provider key: query/hash stripped, separators normalized, `./` and
/// leading `/` trimmed — the same cleaning `resolve_local` applies before its
/// root join. None for `file:///` and absolute host paths (host-filesystem
/// forms, never content keys).
fn clean_relative(url: &str) -> Option<String> {
    let mut clean = url;
    if let Some(cut) = clean.find(['?', '#']) {
        clean = &clean[..cut];
    }
    if clean.starts_with("file:///") {
        return None;
    }
    let clean = clean.replace('\\', "/");
    let mut clean = clean.as_str();
    while let Some(rest) = clean.strip_prefix("./") {
        clean = rest;
    }
    let clean = clean.trim_start_matches('/');
    if clean.is_empty() || Path::new(clean).is_absolute() {
        return None;
    }
    Some(clean.to_string())
}

/// The `Content-Type` of a local read: the one table `File.type` and `accept`
/// filters use ([`super::mime`]), and `application/octet-stream` for what it
/// does not know — a response always has a type, where a `File` says `""`.
pub fn guess_content_type(path: &str) -> &'static str {
    super::mime::type_for_name(path).unwrap_or("application/octet-stream")
}

/// Strip query/hash + file://, then resolve against scripts dir, assets dir.
pub fn resolve_local(r: &Roots, url: &str) -> Option<PathBuf> {
    let mut clean = url;
    if let Some(cut) = clean.find(['?', '#']) {
        clean = &clean[..cut];
    }
    if let Some(rest) = clean.strip_prefix("file:///") {
        return Some(PathBuf::from(rest.replace("%20", " ")));
    }
    let clean = clean.replace('\\', "/");
    let mut clean = clean.as_str();
    while let Some(rest) = clean.strip_prefix("./") {
        clean = rest;
    }
    let clean = clean.trim_start_matches('/');
    if clean.is_empty() {
        return None;
    }
    let p = Path::new(clean);
    if p.is_absolute() && p.exists() {
        return Some(p.to_path_buf());
    }
    for base in [&r.scripts, &r.assets] {
        if base.as_os_str().is_empty() {
            continue;
        }
        let candidate = base.join(clean);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    Some(r.scripts.join(clean)) // useful 404 path
}

/// The source which supplied a document, for resolving its relative URLs.
pub enum DocumentSource {
    Content(String),
    File(PathBuf),
}

pub struct Fetched {
    pub ok: bool,
    pub status: i32,
    pub status_text: &'static str,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// Local-file / data:-URI fetch. http(s) → status 0 (network error, spec:
/// fetch resolves, response.ok = false handled by the caller shape).
pub fn fetch_url(g: *mut c_void, url: &str) -> Fetched {
    fetch_document(g, url).0
}

pub(super) fn fetch_document(g: *mut c_void, url: &str) -> (Fetched, Option<DocumentSource>) {
    if let Some(rest) = url.strip_prefix("data:") {
        return (fetch_data_uri(rest), None);
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        return (
            Fetched {
                ok: false,
                status: 0,
                status_text: "",
                mime: "text/plain".into(),
                bytes: Vec::new(),
            },
            None,
        );
    }
    let base = bases().lock().unwrap().get(&(g as usize)).cloned();
    let rebased;
    let url = match base {
        Some(base) => match path_key(&base, url) {
            Some(key) => {
                rebased = key;
                rebased.as_str()
            }
            None => {
                return (
                    Fetched {
                        ok: false,
                        status: 0,
                        status_text: "",
                        mime: "text/plain".into(),
                        bytes: Vec::new(),
                    },
                    None,
                );
            }
        },
        None => url,
    };
    let provider = get_content_provider(g);
    let content = provider.and_then(|read| {
        let key = clean_relative(url)?;
        let bytes = read.read(&key)?;
        Some((key, bytes))
    });
    if let Some((key, bytes)) = content {
        return (
            Fetched {
                ok: true,
                status: 200,
                status_text: "OK",
                mime: guess_content_type(&key).to_string(),
                bytes,
            },
            Some(DocumentSource::Content(key)),
        );
    }
    let path = match provider {
        #[cfg(feature = "no-jsc")]
        Some(Provider::Package(_)) => None,
        _ => resolve_local(&get_roots(g), url),
    };
    match path.and_then(|p| std::fs::read(&p).ok().map(|b| (p, b))) {
        Some((path, bytes)) => (
            Fetched {
                ok: true,
                status: 200,
                status_text: "OK",
                mime: guess_content_type(&path.to_string_lossy()).to_string(),
                bytes,
            },
            Some(DocumentSource::File(path)),
        ),
        None => (
            Fetched {
                ok: false,
                status: 404,
                status_text: "Not Found",
                mime: "text/plain".into(),
                bytes: Vec::new(),
            },
            None,
        ),
    }
}

fn fetch_data_uri(rest: &str) -> Fetched {
    let Some(comma) = rest.find(',') else {
        return Fetched {
            ok: false,
            status: 0,
            status_text: "",
            mime: "text/plain".into(),
            bytes: Vec::new(),
        };
    };
    let meta = &rest[..comma];
    let payload = &rest[comma + 1..];
    let is_b64 = meta.to_ascii_lowercase().ends_with(";base64");
    let mime = meta.split(';').next().unwrap_or("").to_string();
    let mime = if mime.is_empty() {
        "text/plain".to_string()
    } else {
        mime
    };
    let bytes = if is_b64 {
        match b64_decode(payload) {
            Some(b) => b,
            None => {
                return Fetched {
                    ok: false,
                    status: 0,
                    status_text: "",
                    mime,
                    bytes: Vec::new(),
                }
            }
        }
    } else {
        percent_decode(payload)
    };
    Fetched {
        ok: true,
        status: 200,
        status_text: "OK",
        mime,
        bytes,
    }
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for &c in s.as_bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        buf = (buf << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

pub fn b64_encode(bytes: &[u8]) -> String {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triplet = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[(triplet >> 18) as usize & 63] as char);
        out.push(B64[(triplet >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(triplet >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[triplet as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h << 4 | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}
