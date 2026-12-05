//! A context's origin as the engine holds it: set when its global is installed and never read
//! back from script. An opaque origin is same-origin with nothing but itself.

use core::ffi::c_void;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// `scheme://host[:port]`.
    Tuple(String),
    Opaque(u64),
}

impl Origin {
    pub(crate) fn opaque() -> Origin {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Origin::Opaque(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// The origin a serialization names; `""` and `"null"` name a new opaque one.
    pub(crate) fn parse(serialized: &str) -> Origin {
        match serialized {
            "" | "null" => Origin::opaque(),
            s => Origin::Tuple(s.to_string()),
        }
    }

    pub(crate) fn serialized(&self) -> &str {
        match self {
            Origin::Tuple(s) => s,
            Origin::Opaque(_) => "null",
        }
    }

    /// `url` is of this origin.
    #[cfg(feature = "workers")]
    pub(crate) fn has(&self, url: &::url::Url) -> bool {
        match self {
            Origin::Tuple(s) => *s == serialize(url),
            Origin::Opaque(_) => false,
        }
    }
}

/// The URL whose origin `url` has: a `blob:` URL's inner one, else `url`.
#[cfg(feature = "workers")]
pub(crate) fn inner_url(url: &::url::Url) -> ::url::Url {
    if url.scheme() == "blob" {
        if let Ok(inner) = ::url::Url::parse(url.path()) {
            return inner;
        }
    }
    url.clone()
}

/// The serialized origin of `url`; `null` when it is opaque (`data:`).
#[cfg(feature = "workers")]
pub(crate) fn serialize(url: &::url::Url) -> String {
    let url = inner_url(url);
    match url.host_str() {
        Some(host) if url.scheme() != "data" => match url.port() {
            Some(port) => format!("{}://{host}:{port}", url.scheme()),
            None => format!("{}://{host}", url.scheme()),
        },
        _ => "null".to_string(),
    }
}

fn origins() -> &'static Mutex<HashMap<usize, Origin>> {
    static O: OnceLock<Mutex<HashMap<usize, Origin>>> = OnceLock::new();
    O.get_or_init(Default::default)
}

#[cfg(any(feature = "workers", test))]
pub(crate) fn set(g: *mut c_void, origin: Origin) {
    origins().lock().unwrap().insert(g as usize, origin);
}

/// Gives `g` the origin `make` returns unless it already has one.
pub(crate) fn set_once(g: *mut c_void, make: impl FnOnce() -> Origin) {
    if origins().lock().unwrap().contains_key(&(g as usize)) {
        return;
    }
    let origin = make();
    origins()
        .lock()
        .unwrap()
        .entry(g as usize)
        .or_insert(origin);
}

/// The origin of `g`; a context that was given none has an opaque one of its own. Runs no script.
pub(crate) fn of(g: *mut c_void) -> Origin {
    let mut origins = origins().lock().unwrap();
    if let Some(origin) = origins.get(&(g as usize)) {
        return origin.clone();
    }
    let origin = Origin::opaque();
    if crate::context::id_of(g).is_some() {
        origins.insert(g as usize, origin.clone());
    }
    origin
}

pub(crate) fn forget(gone: crate::context::Gone) {
    origins().lock().unwrap().remove(&gone.key);
}
