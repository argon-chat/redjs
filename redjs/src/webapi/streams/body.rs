//! The `ReadableStream`s behind `Response.body`.
//!
//! Their high water mark is 0: a chunk leaves the native buffer when script asks for one, so what an
//! app does not read stays bounded by [`crate::webapi::http::stream`].

use std::sync::{Arc, OnceLock};

use super::super::body::{bytes_value, expect_more, failure, package, park, Kind};
use super::super::http::stream::{too_long, Handle, Taken, BUFFER, WHOLE};
use super::super::isolate::{Charge, OVER_BUDGET};
use super::binding::*;
use super::{readable, ReadableState};
use crate::webapi::domexception;

const STREAM: &str = "ReadableStream";

enum Origin {
    Network(Handle),
    /// Bytes at hand, from `usize` on.
    Memory(Arc<Vec<u8>>, usize, #[allow(dead_code)] Option<Arc<Charge>>),
    Done,
}

fn origin_class() -> crate::capi::JSClassRef {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| unsafe { make_host_class::<Origin>("BodyOrigin") as usize })
        as crate::capi::JSClassRef
}

/// `None` in a context that is being ended.
unsafe fn origin<'a>(cx: Env, t: u64) -> Option<&'a mut Origin> {
    host_data(cx.g, origin_class(), cx.field(t, "origin"))
}

unsafe fn create(cx: Env, from: Origin, signal: u64) -> Result<(u64, u64), u64> {
    let t = cx.record();
    cx.put(t, "origin", host_create(cx.g, origin_class(), UNDEF, from));
    cx.put(t, "signal", signal);
    let source = cx.record();
    cx.put(source, "pull", cx.callback(pull, t));
    cx.put(source, "cancel", cx.callback(cancel, t));
    let stream = readable::create(cx, UNDEF, source, UNDEF, 0.)?;
    cx.put(t, "stream", readable::state_of(cx, stream)?);
    Ok((stream, t))
}

/// A stream over a body that is still arriving, and a record to give [`error`] when its request is
/// aborted.
pub(in crate::webapi) unsafe fn network(
    cx: Env,
    body: Handle,
    signal: u64,
) -> Result<(u64, u64), u64> {
    create(cx, Origin::Network(body), signal)
}

pub(in crate::webapi) unsafe fn memory(
    cx: Env,
    bytes: Arc<Vec<u8>>,
    charge: Option<Arc<Charge>>,
) -> JsResult {
    Ok(create(cx, Origin::Memory(bytes, 0, charge), UNDEF)?.0)
}

/// The stream of a body that was read whole without one: closed, locked and disturbed.
pub(in crate::webapi) unsafe fn spent(cx: Env) -> JsResult {
    let stream = create(cx, Origin::Done, UNDEF)?.0;
    let s = readable::state_of(cx, stream)?;
    readable::close(cx, s)?;
    let reader = readable::acquire(cx, UNDEF, s)?;
    readable::read(cx, readable::reader_data(cx, reader)?, true)?;
    Ok(stream)
}

/// Fails the stream of `t` now, with what it has queued.
pub(in crate::webapi) unsafe fn error(cx: Env, t: u64, reason: u64) {
    readable::error(cx, cx.field(t, "stream"), reason);
}

/// Hands the stream its next chunk or its end. False when there is neither yet, and `t` is resumed.
unsafe fn advance(cx: Env, t: u64) -> Result<bool, u64> {
    let s = cx.field(t, "stream");
    let Some(from) = origin(cx, t) else {
        return Ok(false);
    };
    let (bytes, last) = match from {
        Origin::Network(body) => {
            let taken = body.take(|| {
                let resume = park(cx, t, |cx, t, ()| resume(cx, t));
                Box::new(move || resume(()))
            });
            match taken {
                Taken::Data(bytes, last) => (bytes, last),
                Taken::End => (Vec::new(), true),
                Taken::Failed(e) => {
                    *from = Origin::Done;
                    let signal = cx.field(t, "signal");
                    return Err(failure(cx, &e, signal, "The response body broke off"));
                }
                Taken::Pending => {
                    expect_more(cx.g, body.last_taken());
                    return Ok(false);
                }
            }
        }
        Origin::Memory(bytes, at, _) => {
            let end = bytes.len().min(*at + BUFFER);
            let piece = bytes[*at..end].to_vec();
            *at = end;
            (piece, end == bytes.len())
        }
        Origin::Done => (Vec::new(), true),
    };
    if last {
        *from = Origin::Done;
    }
    if !bytes.is_empty() {
        readable::enqueue(cx, s, bytes_value(cx.g, bytes, true)?)?;
    }
    if last {
        readable::close(cx, s)?;
    }
    Ok(true)
}

stream_fn!(pull(cx, cf) throws {
    let t = cx.capture(cf);
    if advance(cx, t)? {
        return Ok(UNDEF);
    }
    let pulling = cx.pending();
    cx.put(t, "pulling", pulling);
    Ok(pulling)
});

unsafe fn resume(cx: Env, t: u64) {
    let result = if readable::status(cx, cx.field(t, "stream")) == ReadableState::Readable {
        advance(cx, t)
    } else {
        Ok(true)
    };
    match result {
        Ok(false) => {}
        Ok(true) => cx.settle(cx.field(t, "pulling"), Ok(UNDEF)),
        Err(e) => cx.settle(cx.field(t, "pulling"), Err(e)),
    }
}

stream_fn!(cancel(cx, cf) throws {
    let from = origin(cx, cx.capture(cf)).map(|o| std::mem::replace(o, Origin::Done));
    if let Some(Origin::Network(body)) = from {
        body.cancel();
    }
    Ok(UNDEF)
});

// ---- any stream as a body ---------------------------------------------------

pub(in crate::webapi) unsafe fn is_stream(cx: Env, v: u64) -> bool {
    glue::rjs_kind(cx.g, v) >= 8 && cx.try_data(v, STREAM).is_some()
}

pub(in crate::webapi) unsafe fn disturbed(cx: Env, stream: u64) -> bool {
    readable::state_of(cx, stream).is_ok_and(|s| readable::disturbed(cx, s))
}

/// Whether someone is reading the stream or has.
pub(in crate::webapi) unsafe fn unusable(cx: Env, stream: u64) -> bool {
    readable::state_of(cx, stream)
        .is_ok_and(|s| readable::locked(cx, s) || readable::disturbed(cx, s))
}

/// Fetch "clone a body": both branches, the second with chunks of its own.
pub(in crate::webapi) unsafe fn split(cx: Env, stream: u64) -> Result<(u64, u64), u64> {
    super::tee::split(cx, stream, 0., true)
}

struct Collected {
    kind: Kind,
    mime: String,
    bytes: Vec<u8>,
    charge: Option<Arc<Charge>>,
}

fn collected_class() -> crate::capi::JSClassRef {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| unsafe { make_host_class::<Collected>("BodyBytes") as usize })
        as crate::capi::JSClassRef
}

/// A promise for everything in `stream`.
pub(in crate::webapi) unsafe fn collect(cx: Env, stream: u64, kind: Kind, mime: String) -> u64 {
    let start = || -> JsResult {
        let s = readable::state_of(cx, stream)?;
        let reader = readable::acquire(cx, UNDEF, s)?;
        let state = cx.record();
        let promise = cx.pending();
        let collected = Collected {
            kind,
            mime,
            bytes: Vec::new(),
            charge: super::super::isolate::charge(cx.g),
        };
        cx.put(
            state,
            "collected",
            host_create(cx.g, collected_class(), UNDEF, collected),
        );
        cx.put(state, "stream", s);
        cx.put(state, "reader", readable::reader_data(cx, reader)?);
        cx.put(state, "promise", promise);
        next(cx, state);
        Ok(promise)
    };
    cx.promises(start())
}

unsafe fn next(cx: Env, state: u64) {
    let pending = readable::read(cx, cx.field(state, "reader"), true);
    cx.then(cx.promises(pending), state, Some(took), Some(broke));
}

stream_fn!(took(cx, cf) throws {
    let state = cx.capture(cf);
    let result = cf_arg(cf, 0);
    let promise = cx.field(state, "promise");
    let c = cx.field(state, "collected");
    let Some(c) = host_data::<Collected>(cx.g, collected_class(), c) else {
        return Ok(UNDEF);
    };
    if cx.field(result, "done") == TRUE {
        let (bytes, mime) = (std::mem::take(&mut c.bytes), std::mem::take(&mut c.mime));
        c.charge = None;
        cx.settle(promise, package(cx.g, c.kind, bytes, mime));
        return Ok(UNDEF);
    }
    let chunk = cx.field(result, "value");
    let refused = match bufferish(cx.g, chunk).filter(|_| is_u8(cx.g, chunk)) {
        None => Some(cx.type_error("A body stream may only hold Uint8Array chunks")),
        Some(held) => {
            if c.bytes.len() + held.len() > WHOLE {
                Some(cx.type_error(&too_long()))
            } else if c.charge.as_ref().is_some_and(|c| !c.grow(held.len())) {
                Some(domexception::create(cx.g, "QuotaExceededError", OVER_BUDGET))
            } else {
                c.bytes.extend_from_slice(&held);
                None
            }
        }
    };
    if let Some(error) = refused {
        c.bytes = Vec::new();
        c.charge = None;
        cx.settle(promise, Err(error));
        cx.handled(cx.promises(readable::cancel(cx, cx.field(state, "stream"), error)));
        return Ok(UNDEF);
    }
    next(cx, state);
    Ok(UNDEF)
});

stream_fn!(broke(cx, cf) throws {
    let state = cx.capture(cf);
    cx.settle(cx.field(state, "promise"), Err(cf_arg(cf, 0)));
    Ok(UNDEF)
});

pub(super) unsafe fn is_u8(g: *mut c_void, v: u64) -> bool {
    let mut info = crate::ffi::RjsTaInfo::default();
    is_cell(v) && glue::rjs_typedarray_info(g, v, &mut info) == 0 && info.kind == 2
}

// ---- weak references --------------------------------------------------------

/// A signal can outlive the bodies fetched with it and must not keep them.
pub(in crate::webapi) unsafe fn weak(cx: Env, object: u64) -> JsResult {
    cx.construct(cx.field(cx.interfaces, "WeakRef"), &[object])
}

pub(in crate::webapi) unsafe fn deref(cx: Env, weak: u64) -> u64 {
    cx.invoke(cx.field(cx.interfaces, "deref"), weak, &[])
        .unwrap_or(UNDEF)
}

pub(super) unsafe fn install(cx: Env) {
    let ctor = cx.field(glue::rjs_global(cx.g), "WeakRef");
    cx.put(cx.interfaces, "WeakRef", ctor);
    let deref = cx.field(cx.field(ctor, "prototype"), "deref");
    cx.put(cx.interfaces, "deref", deref);
}
