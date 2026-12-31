//! Raw externs into `cpp/glue.cpp` (JSC internal API layer). See that file
//! for semantics. All fallible functions return an `i32` status:
//! `0` ok, `1` JS exception (out param receives the exception value),
//! `2` invalid argument.

#[cfg(not(feature = "no-jsc"))]
use core::ffi::c_char;
use core::ffi::c_void;

// The repr(C) ABI structs are defined in ffi.rs (the csbindgen input file);
// re-exported here so internal callers can keep using `glue::RjsLayout` etc.
pub use crate::ffi::{
    RjsAbInfo, RjsGcStats, RjsHeapStats, RjsHeapUsage, RjsHeldBytes, RjsLayout, RjsStr, RjsTaInfo,
};

pub const OK: i32 = 0;
pub const EXCEPTION: i32 = 1;
pub const BAD_ARG: i32 = 2;

#[cfg(not(feature = "no-jsc"))]
/// `rjs_heap_snapshot` output, owned by `owner`. Internal, like [`RjsBrandInfo`].
#[repr(C)]
pub struct RjsHeapSnapshot {
    pub owner: *mut c_void,
    /// Latin-1 when `is_8bit`, else UTF-16.
    pub json: *const c_void,
    pub json_len: usize,
    pub marks: *const RjsHeapMark,
    pub mark_count: usize,
    /// The marks' labels one after the other, in UTF-8.
    pub labels: *const u8,
    pub labels_len: usize,
    pub is_8bit: i32,
}

#[cfg(not(feature = "no-jsc"))]
impl Default for RjsHeapSnapshot {
    fn default() -> Self {
        // SAFETY: pointers and integers, for which zero is valid.
        unsafe { core::mem::zeroed() }
    }
}

#[cfg(not(feature = "no-jsc"))]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RjsHeapMark {
    pub node: u32,
    pub label_len: u32,
    pub value: f64,
}

/// `rjs_brand` output. Internal (not part of the C ABI): only the serializer
/// reads it. Field meanings per brand are in glue.cpp.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RjsBrandInfo {
    pub brand: u32,
    pub flags: u32,
    pub ta_kind: u32,
    pub reserved: u32,
    pub byte_length: u64,
    pub byte_offset: u64,
    pub length: u64,
    pub max_byte_length: u64,
    pub number: f64,
    pub data: *mut c_void,
}

impl Default for RjsBrandInfo {
    fn default() -> Self {
        RjsBrandInfo {
            brand: 0,
            flags: 0,
            ta_kind: 0,
            reserved: 0,
            byte_length: 0,
            byte_offset: 0,
            length: 0,
            max_byte_length: 0,
            number: 0.0,
            data: core::ptr::null_mut(),
        }
    }
}

/// `rjs_json_node` output: a value as JSON.stringify writes it (`json::*` kinds). `value` is the
/// value after toJSON and unboxing, which owns a string's characters (`ptr`, `len` units).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RjsJsonNode {
    pub value: u64,
    pub number: f64,
    pub ptr: *const c_void,
    pub len: u32,
    pub kind: u32,
}

impl Default for RjsJsonNode {
    fn default() -> Self {
        RjsJsonNode {
            value: 0,
            number: 0.0,
            ptr: core::ptr::null(),
            len: 0,
            kind: 0,
        }
    }
}

pub mod json {
    /// undefined, a function or a symbol: left out of an object, null in an array.
    pub const ABSENT: u32 = 0;
    pub const NULL: u32 = 1;
    pub const FALSE: u32 = 2;
    pub const TRUE: u32 = 3;
    pub const NUMBER: u32 = 4;
    pub const STRING8: u32 = 5;
    pub const STRING16: u32 = 6;
    pub const ARRAY: u32 = 7;
    pub const OBJECT: u32 = 8;
    /// A Proxy that is not an array.
    pub const PROXY: u32 = 9;
    /// A BigInt, which JSON.stringify refuses; `value` is the BigInt.
    pub const BIGINT: u32 = 10;
    /// Not made into a node: `rjs_json_node` it.
    pub const UNREAD: u32 = 11;
}

pub mod brand {
    pub const NONE: u32 = 0;
    pub const PLAIN: u32 = 1;
    pub const ARRAY: u32 = 2;
    pub const FUNCTION: u32 = 3;
    pub const PROXY: u32 = 4;
    pub const DATE: u32 = 5;
    pub const REGEXP: u32 = 6;
    pub const MAP: u32 = 7;
    pub const SET: u32 = 8;
    pub const ERROR: u32 = 9;
    pub const BOOLEAN_OBJECT: u32 = 10;
    pub const NUMBER_OBJECT: u32 = 11;
    pub const STRING_OBJECT: u32 = 12;
    pub const BIGINT_OBJECT: u32 = 13;
    pub const SYMBOL_OBJECT: u32 = 14;
    pub const ARRAY_BUFFER: u32 = 15;
    pub const SHARED_ARRAY_BUFFER: u32 = 16;
    pub const VIEW: u32 = 17;
    pub const PROMISE: u32 = 18;
    pub const GLOBAL: u32 = 19;
    pub const OTHER: u32 = 20;

    pub const F_DETACHED: u32 = 1;
    pub const F_RESIZABLE: u32 = 2;
    pub const F_LENGTH_TRACKING: u32 = 4;
    pub const F_REDJS_SLOT: u32 = 8;
    /// ArrayBuffer: cannot be detached (a WebAssembly memory's).
    pub const F_NOT_DETACHABLE: u32 = 16;
    /// ArrayBuffer: its contents can move to another VM without a copy.
    pub const F_MOVABLE: u32 = 32;
}

#[cfg(not(feature = "no-jsc"))]
/// `rjs_init`. With the engine in its own DLL (`REDJS_ENGINE_DLL`, build.rs),
/// the ICU inside it is first handed this crate's data hook, which a static
/// link resolves by name instead (`crate::icu`).
pub unsafe fn init(options: *const c_char) -> i32 {
    #[cfg(redjs_engine_dll)]
    rjs_set_icu_decompress(crate::icu::bun_icu_maybe_decompress);
    crate::icu::mark_initialized();
    rjs_init(options)
}

#[cfg(not(feature = "no-jsc"))]
extern "C" {
    pub fn rjs_init(options: *const c_char) -> i32;
    #[cfg(not(target_os = "macos"))]
    pub fn rjs_icu_set_common_data(data: *const c_void);
    #[cfg(not(target_os = "macos"))]
    pub fn rjs_icu_linked_data() -> *const c_void;
    /// Engine DLL only (cpp/engine_dll.cpp).
    #[cfg(redjs_engine_dll)]
    pub fn rjs_set_icu_decompress(
        hook: unsafe extern "C" fn(*const c_void, *mut i32) -> *const c_void,
    );
    pub fn rjs_set_options(options: *const c_char) -> i32;
}

extern "C" {
    pub fn rjs_layout(out: *mut RjsLayout);
    pub fn rjs_global(g: *mut c_void) -> u64;
    pub fn rjs_global_this(g: *mut c_void) -> u64;
    pub fn rjs_global_reset_prototype(g: *mut c_void, prototype: u64) -> i32;
    pub fn rjs_plain_object(g: *mut c_void, value: u64) -> i32;
    pub fn rjs_row_shape(
        g: *mut c_void,
        proto: u64,
        names: *const *mut c_void,
        n: u32,
        offsets: *mut u32,
    ) -> u64;
    pub fn rjs_row_make(
        g: *mut c_void,
        witness: u64,
        offsets: *const u32,
        values: *const u64,
        n: u32,
    ) -> u64;
    pub fn rjs_lock(g: *mut c_void);
    pub fn rjs_unlock(g: *mut c_void);
    pub fn rjs_drain_microtasks(g: *mut c_void);
    /// 1 while any JS frame of this VM is on the stack, else 0.
    pub fn rjs_in_js(g: *mut c_void) -> i32;
}

#[cfg(not(feature = "no-jsc"))]
extern "C" {
    pub fn rjs_bytecode_cache_version() -> u32;
    pub fn rjs_bytecode_cache_options(
        g: *mut c_void,
        destination: *mut u8,
        capacity: usize,
    ) -> usize;
    pub fn rjs_bytecode_generate_for_source(
        g: *mut c_void,
        src: *const u8,
        len: usize,
        url: *const u8,
        url_len: usize,
        module: u32,
        function_depth: u32,
        handle: *mut *mut c_void,
        bytes: *mut *const u8,
        byte_length: *mut usize,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_bytecode_free(handle: *mut c_void);
    pub fn rjs_parses_only_as_module(g: *mut c_void, src: *const u8, len: usize) -> i32;
    #[cfg(feature = "native-aot")]
    pub fn rjs_aot_load_handle_with_profile(file: isize, identity: *const u8, profile: u32) -> u32;
    #[cfg(feature = "native-aot")]
    pub fn rjs_aot_run(context: *mut c_void, module: u32, result: *mut u64) -> i32;
    #[cfg(feature = "native-aot")]
    pub fn rjs_aot_is_active() -> i32;
    /// `bytes` must be a trusted JSC-produced payload, never adversarial input.
    pub fn rjs_eval8_cached_for_source(
        g: *mut c_void,
        src: *const u8,
        len: usize,
        url: *const u8,
        url_len: usize,
        module: u32,
        bytes: *const u8,
        byte_length: usize,
        used: *mut u32,
        out: *mut u64,
    ) -> i32;
}

extern "C" {
    // -- structured serialization support (glue.cpp, same section name) --------
    /// Well-known symbol atom: 0 iterator, 1 toStringTag, 2 asyncIterator, 3 hasInstance.
    pub fn rjs_atom_wellknown(g: *mut c_void, which: u32) -> *mut c_void;
    /// The engine's own type of `v` (`BRAND_*`), plus what the serializer needs.
    pub fn rjs_brand(g: *mut c_void, v: u64, out: *mut RjsBrandInfo) -> u32;
    /// What a Proxy wraps, no trap run; undefined for a revoked one and for anything else.
    pub fn rjs_proxy_target(g: *mut c_void, v: u64) -> u64;
}

#[cfg(not(feature = "no-jsc"))]
extern "C" {
    pub fn rjs_wrapper_value(g: *mut c_void, v: u64, out: *mut u64) -> i32;
    pub fn rjs_regexp_parts(g: *mut c_void, v: u64, pattern: *mut u64, flags: *mut u64) -> i32;
}

extern "C" {
    pub fn rjs_get_v(g: *mut c_void, obj: u64, key: u64, out: *mut u64) -> i32;
    pub fn rjs_has_own_v(g: *mut c_void, obj: u64, key: u64, exc: *mut u64) -> i32;
    pub fn rjs_define_v(g: *mut c_void, obj: u64, key: u64, val: u64) -> i32;
    pub fn rjs_private_slot(g: *mut c_void, obj: u64, atom: *mut c_void) -> u64;
    pub fn rjs_get_own_data(g: *mut c_void, obj: u64, atom: *mut c_void, out: *mut u64) -> i32;
    pub fn rjs_string_latin1(g: *mut c_void, p: *const u8, len: usize, out: *mut u64) -> i32;
    pub fn rjs_view_buffer(g: *mut c_void, v: u64, out: *mut u64) -> i32;
    pub fn rjs_array_dense(g: *mut c_void, v: u64, len: *mut u32) -> i32;
    /// HasOwnProperty + [[Get]] in one own lookup: 1 present, 0 absent, -1 exception.
    pub fn rjs_own_get_v(g: *mut c_void, obj: u64, key: u64, out: *mut u64) -> i32;
    pub fn rjs_own_get_index(g: *mut c_void, obj: u64, index: u32, out: *mut u64) -> i32;
    /// CreateDataProperty with an index key (no prototype-chain setter).
    pub fn rjs_define_index(g: *mut c_void, obj: u64, index: u32, val: u64) -> i32;
    pub fn rjs_stack_soft_limit(g: *mut c_void) -> usize;
    /// `v` as JSON.stringify writes it, toJSON called with `key`, else `key_atom`'s name, else
    /// the string of `index`.
    pub fn rjs_json_node(
        g: *mut c_void,
        v: u64,
        to_json: *mut c_void,
        key: u64,
        key_atom: *mut c_void,
        index: u32,
        out: *mut RjsJsonNode,
    ) -> i32;
    /// Own enumerable properties by atom, getters run; 0 for one that is missing. A string's
    /// node is made too (`nodes[i]`, else `json::UNREAD`). BAD_ARG for a Proxy or a non-object.
    pub fn rjs_json_fields(
        g: *mut c_void,
        obj: u64,
        atoms: *const *mut c_void,
        n: usize,
        out: *mut u64,
        nodes: *mut RjsJsonNode,
    ) -> i32;
    /// Array elements `start..len` as `rjs_json_node` makes them, up to `cap`, stopping after the
    /// first that may have run JS; `count` is how many.
    pub fn rjs_json_items(
        g: *mut c_void,
        array: u64,
        start: u32,
        len: u32,
        to_json: *mut c_void,
        out: *mut RjsJsonNode,
        cap: u32,
        count: *mut u32,
    ) -> i32;
    /// A value built from the flat encoding described in glue.cpp.
    pub fn rjs_json_build(
        g: *mut c_void,
        code: *const u8,
        len: usize,
        blobs: u64,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_gc(g: *mut c_void, mode: i32);
    pub fn rjs_marked_by_last_collection(g: *mut c_void, v: u64) -> i32;
    pub fn rjs_heap_stats(g: *mut c_void, out: *mut RjsHeapStats);
    /// rjs_heap_stats without the global object count; cheap enough to poll.
    pub fn rjs_heap_usage(g: *mut c_void, out: *mut RjsHeapUsage);
}

#[cfg(not(feature = "no-jsc"))]
extern "C" {
    /// Writes a heap snapshot; 0 when `out` was filled. See [`crate::api::Context::heap_snapshot`].
    pub fn rjs_heap_snapshot(
        g: *mut c_void,
        key: *const u8,
        key_len: usize,
        label: *const u8,
        label_len: usize,
        out: *mut RjsHeapSnapshot,
    ) -> i32;
    /// Frees `RjsHeapSnapshot::owner`, on any thread.
    pub fn rjs_heap_snapshot_free(owner: *mut c_void);
    pub fn rjs_heap_snapshots_clear(g: *mut c_void);
    pub fn rjs_release_field_atoms(g: *mut c_void);
}

extern "C" {
    /// Starts (`on` = 1) or stops counting the collections of `g`'s VM.
    pub fn rjs_gc_observe(g: *mut c_void, on: i32);
    pub fn rjs_gc_stats(g: *mut c_void, out: *mut RjsGcStats);
    pub fn rjs_report_extra_memory(g: *mut c_void, bytes: u64);
    /// See [`crate::ffi::redjs_release_memory`].
    pub fn rjs_release_memory(g: *mut c_void);
    #[cfg(not(feature = "no-jsc"))]
    /// One non-blocking turn of this thread's WTF RunLoop: fires the due JSC
    /// timers (incremental sweeper, GC activity callbacks) — see glue.cpp.
    pub fn rjs_run_loop_cycle();
    /// Seconds until the first of `g`'s GC timers fires, -1 when none is armed.
    pub fn rjs_gc_timers_due_s(g: *mut c_void) -> f64;
    #[cfg(not(feature = "no-jsc"))]
    /// Starts a full collection when the heap has doubled since the last one, and by `floor` bytes.
    pub fn rjs_collect_grown(g: *mut c_void, floor: u64);
    /// See [`crate::ffi::redjs_release_memory_and_code`].
    pub fn rjs_release_memory_and_code(g: *mut c_void);

    /// See `crate::agent`.
    pub fn rjs_agent_prepare(g: *mut c_void) -> *mut c_void;
    #[cfg(not(feature = "no-jsc"))]
    pub(crate) fn rjs_agent_waker(
        g: *mut c_void,
        data: *mut c_void,
        wake: unsafe extern "C" fn(*mut c_void),
        release: unsafe extern "C" fn(*mut c_void),
    );
    pub fn rjs_agent_request_termination(vm: *mut c_void);
    #[cfg(not(feature = "no-jsc"))]
    pub fn rjs_check_termination(g: *mut c_void);
    pub fn rjs_agent_terminating(g: *mut c_void) -> i32;
    #[cfg(not(feature = "no-jsc"))]
    pub fn rjs_agent_set_heap_limit(g: *mut c_void, bytes: u64) -> i32;
    #[cfg(not(feature = "no-jsc"))]
    pub fn rjs_source_features() -> u32;
    #[cfg(not(feature = "no-jsc"))]
    pub fn rjs_agent_exceeded_heap_limit(g: *mut c_void) -> i32;
    pub fn rjs_is_termination(g: *mut c_void, v: u64) -> i32;
    pub fn rjs_agent_forbid_execution(g: *mut c_void) -> i32;
    #[cfg(not(feature = "no-jsc"))]
    pub fn rjs_agent_destroy(g: *mut c_void) -> i32;
    pub fn rjs_arraybuffer_take(
        g: *mut c_void,
        v: u64,
        data: *mut *mut c_void,
        length: *mut u64,
    ) -> *mut c_void;
    pub fn rjs_arraybuffer_adopt(g: *mut c_void, contents: *mut c_void, out: *mut u64) -> i32;
    pub fn rjs_arraybuffer_contents_free(contents: *mut c_void);
}

#[cfg(not(feature = "no-jsc"))]
extern "C" {
    pub fn rjs_eval16(
        g: *mut c_void,
        src: *const u16,
        len: usize,
        url: *const u16,
        url_len: usize,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_eval8(
        g: *mut c_void,
        src: *const u8,
        len: usize,
        url: *const u8,
        url_len: usize,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_forget_module(g: *mut c_void, url: *const u8, url_len: usize);
    pub fn rjs_import_module(g: *mut c_void, url: *const u8, url_len: usize, out: *mut u64) -> i32;
    pub fn rjs_load_module(g: *mut c_void, url: *const u8, url_len: usize, out: *mut u64) -> i32;
    pub fn rjs_module_namespace(
        g: *mut c_void,
        url: *const u8,
        url_len: usize,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_create_loader_context(
        resolve: unsafe extern "C" fn(*mut c_void, u64, u64, bool) -> u64,
        fetch: unsafe extern "C" fn(*mut c_void, u64, u64, u64),
        meta: unsafe extern "C" fn(*mut c_void, u64, u64),
        report: unsafe extern "C" fn(*mut c_void, u64),
    ) -> *mut c_void;
    /// See `crate::realm`.
    pub fn rjs_realm_create(
        host: *mut c_void,
        resolve: unsafe extern "C" fn(*mut c_void, u64, u64, bool) -> u64,
        fetch: unsafe extern "C" fn(*mut c_void, u64, u64, u64),
        meta: unsafe extern "C" fn(*mut c_void, u64, u64),
        report: unsafe extern "C" fn(*mut c_void, u64),
        wake: unsafe extern "C" fn(),
    ) -> *mut c_void;
    pub fn rjs_is_realm(g: *mut c_void) -> i32;
    pub fn rjs_realm_drain(g: *mut c_void) -> i32;
    pub(crate) fn rjs_realm_run_deferred(g: *mut c_void) -> i32;
    pub fn rjs_realm_pending(g: *mut c_void) -> i32;
    pub fn rjs_realm_take_rejections(g: *mut c_void) -> u64;
    pub fn rjs_realm_close(g: *mut c_void);
    pub fn rjs_deadline_arm(g: *mut c_void, ms: f64) -> *mut c_void;
    pub fn rjs_deadline_fired(deadline: *mut c_void) -> i32;
    pub fn rjs_deadline_disarm(g: *mut c_void, deadline: *mut c_void) -> i32;
    pub fn rjs_resolve_module_source(
        g: *mut c_void,
        promise: u64,
        text: *const u8,
        len: usize,
        url: *const u8,
        url_len: usize,
    );
    pub fn rjs_provide_module(
        g: *mut c_void,
        src: *const u8,
        len: usize,
        url: *const u8,
        url_len: usize,
        out: *mut u64,
    ) -> i32;
}

extern "C" {
    pub fn rjs_kind(g: *mut c_void, v: u64) -> u32;
    pub fn rjs_to_number(g: *mut c_void, v: u64, out: *mut f64) -> i32;
    /// ToNumber whose exception comes back in `exc` (status 1).
    pub fn rjs_to_number_x(g: *mut c_void, v: u64, out: *mut f64, exc: *mut u64) -> i32;
    pub fn rjs_to_string(g: *mut c_void, v: u64, out: *mut u64) -> i32;
    pub fn rjs_to_boolean(g: *mut c_void, v: u64) -> i32;
    pub fn rjs_strict_equals(g: *mut c_void, a: u64, b: u64) -> i32;

    pub fn rjs_validate_utf8(src: *const u8, len: usize) -> bool;
    pub fn rjs_utf16_length(src: *const u8, len: usize) -> usize;
    pub fn rjs_utf8_to_utf16(src: *const u8, len: usize, dst: *mut u16) -> usize;
    pub fn rjs_utf16_to_utf8(src: *const u16, len: usize, dst: *mut u8) -> usize;

    pub fn rjs_string16(g: *mut c_void, p: *const u16, len: usize, out: *mut u64) -> i32;
    pub fn rjs_string8(g: *mut c_void, p: *const u8, len: usize, out: *mut u64) -> i32;
    pub fn rjs_string_info(g: *mut c_void, v: u64, out: *mut RjsStr) -> i32;

    pub fn rjs_atom16(g: *mut c_void, p: *const u16, len: usize) -> *mut c_void;
    pub fn rjs_atom8(g: *mut c_void, p: *const u8, len: usize) -> *mut c_void;
    /// Private-name atom: properties keyed by it are invisible to all JS —
    /// internal slots for native classes.
    pub fn rjs_atom_private(g: *mut c_void, p: *const u8, len: usize) -> *mut c_void;
    /// The well-known `Symbol.iterator` as an atom (iteration protocol).
    pub fn rjs_atom_iterator(g: *mut c_void) -> *mut c_void;
    /// Enqueues a no-arg call of `fn` on the VM's microtask queue.
    pub fn rjs_queue_microtask(g: *mut c_void, f: u64) -> i32;
    pub fn rjs_atom_free(g: *mut c_void, atom: *mut c_void);

    pub fn rjs_get(g: *mut c_void, base: u64, atom: *mut c_void, out: *mut u64) -> i32;
    pub fn rjs_get_path(
        g: *mut c_void,
        base: u64,
        atoms: *const *mut c_void,
        n: usize,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_get_many(
        g: *mut c_void,
        base: u64,
        atoms: *const *mut c_void,
        n: usize,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_define_many(
        g: *mut c_void,
        obj: u64,
        atoms: *const *mut c_void,
        vals: *const u64,
        n: usize,
        attrs: u32,
    ) -> i32;
    pub fn rjs_set(g: *mut c_void, obj: u64, atom: *mut c_void, val: u64) -> i32;
    pub fn rjs_define(g: *mut c_void, obj: u64, atom: *mut c_void, val: u64, attrs: u32) -> i32;
    pub fn rjs_get_index(g: *mut c_void, base: u64, index: u32, out: *mut u64) -> i32;
    pub fn rjs_set_index(g: *mut c_void, obj: u64, index: u32, val: u64) -> i32;
    pub fn rjs_has(g: *mut c_void, obj: u64, atom: *mut c_void) -> i32;
    pub fn rjs_hide_shared_buffer_constructor(g: *mut c_void) -> i32;
    /// Returns 1 for deletion, 0 for refusal, -1 for a consumed throw, -2 for a non-object.
    pub fn rjs_delete(g: *mut c_void, obj: u64, atom: *mut c_void) -> i32;

    pub fn rjs_object_create(g: *mut c_void, proto: u64, out: *mut u64) -> i32;
    pub fn rjs_array_create(g: *mut c_void, len: u32, out: *mut u64) -> i32;
    pub fn rjs_array_length(g: *mut c_void, v: u64, out: *mut u32) -> i32;
    /// Own enumerable string keys as a JS array of strings.
    pub fn rjs_own_keys(g: *mut c_void, obj: u64, out: *mut u64) -> i32;
    /// The first `max` of [`rjs_own_keys`], and how many there are.
    pub fn rjs_first_own_keys(
        g: *mut c_void,
        obj: u64,
        max: u32,
        total: *mut u32,
        out: *mut u64,
    ) -> i32;
    #[cfg(feature = "audio")]
    pub fn rjs_enumerable_keys(g: *mut c_void, obj: u64, out: *mut u64) -> i32;
    pub fn rjs_function_create(
        g: *mut c_void,
        name: *const u16,
        name_len: usize,
        arity: u32,
        sysv_fn: *const c_void,
        out: *mut u64,
    ) -> i32;
    pub(crate) fn rjs_on_collect(
        g: *mut c_void,
        object: u64,
        index: usize,
        done: unsafe extern "C" fn(usize),
    );
    #[cfg(feature = "audio")]
    pub(crate) fn rjs_global_weak_object_map(
        g: *mut c_void,
        data: *mut c_void,
        destroyed: unsafe extern "C" fn(*mut c_void, *mut c_void),
    ) -> *mut c_void;
    /// Constructable function: `ctor_fn` runs for `new F()`. Inside it the
    /// CallFrame's THIS slot holds new.target (JSC C++-constructor convention).
    pub fn rjs_function_create_full(
        g: *mut c_void,
        name: *const u16,
        name_len: usize,
        arity: u32,
        call_fn: *const c_void,
        ctor_fn: *const c_void,
        out: *mut u64,
    ) -> i32;
    /// Spec accessor property; getter/setter are function values or undefined.
    pub fn rjs_define_accessor(
        g: *mut c_void,
        obj: u64,
        atom: *mut c_void,
        getter: u64,
        setter: u64,
        attrs: u32,
    ) -> i32;
    pub fn rjs_call(
        g: *mut c_void,
        f: u64,
        this_v: u64,
        args: *const u64,
        argc: u32,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_construct(
        g: *mut c_void,
        ctor: u64,
        args: *const u64,
        argc: u32,
        out: *mut u64,
    ) -> i32;

    pub fn rjs_throw(g: *mut c_void, err: u64);
    pub fn rjs_error_create(
        g: *mut c_void,
        kind: u32,
        msg: *const u16,
        len: usize,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_error_info(g: *mut c_void, err: u64, msg_out: *mut u64, stack_out: *mut u64) -> i32;
    pub fn rjs_exception_pending(g: *mut c_void, out: *mut u64) -> i32;

    pub fn rjs_typedarray_info(g: *mut c_void, v: u64, out: *mut RjsTaInfo) -> i32;
    pub fn rjs_arraybuffer_info(g: *mut c_void, v: u64, out: *mut RjsAbInfo) -> i32;
    pub fn rjs_arraybuffer_detach(g: *mut c_void, v: u64) -> i32;
    pub fn rjs_arraybuffer_lease(
        g: *mut c_void,
        bytes: *mut c_void,
        length: u64,
        release: unsafe extern "C" fn(*mut c_void, *mut c_void),
        ctx: *mut c_void,
        out: *mut u64,
    ) -> i32;
    pub fn rjs_arraybuffer_revoke(g: *mut c_void, v: u64) -> i32;
    pub fn rjs_arraybuffer_hold(g: *mut c_void, v: u64, token: *mut *mut c_void);
    pub fn rjs_arraybuffer_unhold(g: *mut c_void, token: *mut c_void);
    pub fn rjs_bytes_hold(g: *mut c_void, v: u64, out: *mut RjsHeldBytes) -> i32;

    pub fn rjs_async_iterator_prototype(g: *mut c_void) -> u64;
    pub fn rjs_promise_pending(g: *mut c_void) -> u64;
    pub fn rjs_promise_settle(g: *mut c_void, promise: u64, value: u64, rejected: bool);
    pub fn rjs_promise_mark_handled(g: *mut c_void, promise: u64);
    pub fn rjs_promise_is_handled(g: *mut c_void, promise: u64) -> bool;
    pub fn rjs_promise_chain(g: *mut c_void, value: u64, fulfilled: u64, rejected: u64) -> u64;
    pub fn rjs_promise_info(
        g: *mut c_void,
        v: u64,
        status_out: *mut u32,
        result_out: *mut u64,
    ) -> i32;
}
