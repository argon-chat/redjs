//! redjs — full-control Rust embedding layer over Bun's JavaScriptCore
//! prebuilt, for Rust hosts and — through a C ABI — any other embedder.
//!
//! Layers:
//! - [`glue`]: raw externs into our C++ glue (`cpp/glue.cpp`, JSC internal API).
//! - [`capi`]: raw externs into JSC's stable C API (the subset we use).
//! - [`trampoline`]: the platform host-function trampoline pool (C# entry).
//! - [`errors`]: the one funnel for exceptions no JS code will ever see —
//!   pumped-callback throws, listener throws and unhandled promise rejections.
//! - [`context`]: a monotonic, never-reused id per context, and the one list
//!   of per-context registries cleared when an address stops meaning its
//!   context.
//! - [`ffi`]: the exported `redjs_*` C ABI for C# (csbindgen input).
//! - [`api`]: safe-ish Rust API over the same machinery (tests, tools, and
//!   any Rust-side host logic).
//!
//! Values across every boundary are JSC `EncodedJSValue` bits (`u64`,
//! JSVALUE64 NaN-boxing). Numbers/bools/undefined/null en/decode without FFI
//! using the constants from [`ffi::RjsLayout`].
//!
//! # Lifetime & GC contract
//! A `u64` value held on the native stack while the thread is inside the VM
//! is protected by JSC's conservative stack scan. Anything stored on the heap
//! (C# fields, Rust collections) must be pinned with `redjs_protect` /
//! [`api::Context::protect`] and released with `redjs_unprotect`.

/// Declare a JSC host callback using the ABI of the compilation target.
pub use redjs_macros::host_fn;

pub mod agent;
pub mod api;
pub mod bytecode;
pub mod capi;
pub mod context;
#[cfg(feature = "debugger")]
pub mod debugger;
pub mod errors;
pub mod ffi;
pub mod glue;
pub mod heap_snapshot;
pub mod icu;
pub mod module_loader;
pub mod profiling;
pub mod realm;
#[cfg(feature = "sqlite")]
pub mod sqlite;
pub mod trampoline;
pub mod trim;
pub mod unicode;
pub mod web;
pub mod webapi;

#[cfg(feature = "native-aot")]
pub mod aot;
