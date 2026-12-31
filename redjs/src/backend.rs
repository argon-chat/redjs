//! Contract for the engine supplying [`crate::glue`] and [`crate::capi`].
//!
//! A context belongs to its VM thread. Values use [`crate::api::layout`] and belong to that
//! context. Protect retained values across callbacks and safepoints. Native class hooks borrow
//! the name and argument slots for one call. A non-null exception takes precedence over a result.
//! A fallible call transfers a throw once, through its exception status and output slot.
//!
//! Schedule against [`crate::context::ContextId`] with [`crate::web::schedule_for`]. A task
//! checkpoint drains promise reactions before the next task. Post-checkpoint hooks run only
//! outside script. The embedder owns native VMs and services deferred GC at a safepoint.

use core::ffi::c_void;

pub const JSC: bool = !cfg!(feature = "no-jsc");
pub const SOURCE: bool = JSC && !cfg!(feature = "no-interpreter");
pub const DEBUGGER: bool = JSC && cfg!(feature = "debugger");

/// Discriminants are the modes of [`crate::ffi::redjs_gc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum GcMode {
    Full = 0,
    Young = 1,
    AsyncFull = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcDelivery {
    Synchronous,
    Deferred,
}

/// # Safety
/// `g` must be a live context on its VM thread.
pub unsafe fn request_gc(g: *mut c_void, mode: GcMode) -> GcDelivery {
    crate::glue::rjs_gc(g, mode as i32);
    if JSC && mode != GcMode::AsyncFull {
        GcDelivery::Synchronous
    } else {
        GcDelivery::Deferred
    }
}

#[cfg(all(test, not(feature = "no-jsc")))]
mod tests {
    use super::*;
    use crate::api::Context;

    #[test]
    fn jsc_runs_source_and_reports_collection_delivery() {
        let c = Context::new();
        assert_eq!(SOURCE, crate::module_loader::source_available());
        assert_eq!(DEBUGGER, cfg!(feature = "debugger"));
        if SOURCE {
            let code = "21 * 2";
            let url = "test://backend.js";
            let cache = c.compile_bytecode(code, url).unwrap();
            let (value, _) = c.eval_named_with_bytecode(code, url, Some(&cache)).unwrap();
            assert_eq!(value.as_number(), Some(42.0));
            assert!(c.eval("throw 1").is_err());
            assert_eq!(c.eval(code).unwrap().as_number(), Some(42.0));
        }
        let before = c.gc_stats().full_collections;
        assert_eq!(c.request_gc(GcMode::Full), GcDelivery::Synchronous);
        assert!(c.gc_stats().full_collections > before);
        assert_eq!(c.request_gc(GcMode::Young), GcDelivery::Synchronous);
        assert_eq!(c.request_gc(GcMode::AsyncFull), GcDelivery::Deferred);
        let snapshot = c.heap_snapshot(None).unwrap();
        assert!(!snapshot.json().is_empty());
        drop(snapshot);
        c.clear_heap_snapshots();
    }
}
