//! Rust embedding layer for JavaScriptCore or an embedder-supplied engine (`no-jsc`).
//! See [`backend`] for the shared contract.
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
//! JSC scans the native stack conservatively. An embedder-supplied engine can use
//! precise roots instead. Protect values retained across safepoints with
//! [`api::Context::protect`] and release them with [`api::Context::unprotect`].

#[cfg(all(feature = "native-aot", feature = "no-jsc"))]
compile_error!("native-aot loads JavaScriptCore images. Disable native-aot when the embedder supplies the engine with no-jsc.");

/// Declare a host callback using the target ABI and the engine's termination policy.
#[cfg(not(feature = "no-jsc"))]
pub use redjs_macros::host_fn;
#[cfg(feature = "no-jsc")]
pub use redjs_macros::native_host_fn as host_fn;

pub mod agent;
pub mod api;
pub mod backend;
#[cfg(not(feature = "no-jsc"))]
pub mod bytecode;
pub mod capi;
pub mod context;
#[cfg(all(feature = "debugger", not(feature = "no-jsc")))]
pub mod debugger;
pub mod errors;
pub mod ffi;
pub mod glue;
#[cfg(not(feature = "no-jsc"))]
pub mod heap_snapshot;
pub mod icu;
#[cfg(not(feature = "no-jsc"))]
pub mod module_loader;
pub mod profiling;
#[cfg(not(feature = "no-jsc"))]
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
