use std::ffi::{c_char, c_void};
pub type Ptr = *mut c_void;
pub type Call = unsafe extern "C" fn(Ptr, i32, *const Ptr);
pub type Final = unsafe extern "C" fn(Ptr);
pub type Hook = unsafe extern "C" fn(Ptr, i32, *const c_char, *const c_char, i64);
pub type Check = unsafe extern "C" fn(Ptr, *const c_char, i32, i32, isize, *mut u8, i32) -> i32;

unsafe extern "C" {
    pub fn rjs_sql_register(name: *const c_char, data: Ptr, notemp: i32, check: Check) -> i32;
    pub fn rjs_sql_unregister(name: *const c_char, codec: *const c_char);
    pub fn rjs_sql_open_v2(
        name: *const c_char,
        db: *mut Ptr,
        flags: i32,
        vfs: *const c_char,
        immutable: i32,
        created: *mut i32,
    ) -> i32;
    pub fn rjs_sql_progress_handler(db: Ptr, stop: unsafe extern "C" fn(Ptr) -> i32, data: Ptr);
    pub fn rjs_sql_update_hook(db: Ptr, hook: Option<Hook>, data: Ptr);
    pub fn rjs_sql_function(
        db: Ptr,
        name: *const c_char,
        argc: i32,
        flags: i32,
        data: Ptr,
        call: Call,
        final_fn: Option<Final>,
        value: Option<Final>,
        inverse: Option<Call>,
        del: Final,
    ) -> i32;
    pub fn rjs_sql_close(db: Ptr) -> i32;
    pub fn rjs_sql_exec(db: Ptr, sql: *const c_char) -> i32;
    pub fn rjs_sql_errmsg(db: Ptr) -> *const c_char;
    pub fn rjs_sql_errcode(db: Ptr) -> i32;
    pub fn rjs_sql_autocommit(db: Ptr) -> i32;
    pub fn rjs_sql_prepare(db: Ptr, sql: *const c_char, n: i32, out: *mut Ptr) -> i32;
    pub fn rjs_sql_step(s: Ptr) -> i32;
    pub fn rjs_sql_reset(s: Ptr) -> i32;
    pub fn rjs_sql_clear_bindings(s: Ptr) -> i32;
    pub fn rjs_sql_finalize(s: Ptr) -> i32;
    pub fn rjs_sql_bind_i64(s: Ptr, i: i32, v: i64) -> i32;
    pub fn rjs_sql_bind_f64(s: Ptr, i: i32, v: f64) -> i32;
    pub fn rjs_sql_column_type(s: Ptr, i: i32) -> i32;
    pub fn rjs_sql_column_blob(s: Ptr, i: i32) -> *const c_void;
    pub fn rjs_sql_column_bytes(s: Ptr, i: i32) -> i32;
    pub fn rjs_sql_column_i64(s: Ptr, i: i32) -> i64;
    pub fn rjs_sql_column_f64(s: Ptr, i: i32) -> f64;
    pub fn rjs_sql_key(db: Ptr, key: *const u8) -> i32;
    pub fn rjs_sql_rekey(db: Ptr, key: *const u8) -> i32;
    pub fn rjs_sql_bind_text64(s: Ptr, i: i32, p: *mut c_char, n: u64, del: Final) -> i32;
    pub fn rjs_sql_bind_blob64(s: Ptr, i: i32, p: Ptr, n: u64, del: Final) -> i32;
    pub fn rjs_sql_bind_null(s: Ptr, i: i32) -> i32;
    pub fn rjs_sql_bind_parameter_count(s: Ptr) -> i32;
    pub fn rjs_sql_bind_parameter_name(s: Ptr, i: i32) -> *const c_char;
    pub fn rjs_sql_column_count(s: Ptr) -> i32;
    pub fn rjs_sql_column_name(s: Ptr, i: i32) -> *const c_char;
    pub fn rjs_sql_column_decltype(s: Ptr, i: i32) -> *const c_char;
    pub fn rjs_sql_column_text(s: Ptr, i: i32) -> *const u8;
    pub fn rjs_sql_stmt_readonly(s: Ptr) -> i32;
    pub fn rjs_sql_expanded_sql(s: Ptr) -> *mut c_char;
    pub fn rjs_sql_malloc(n: u64) -> Ptr;
    pub fn rjs_sql_free(p: Ptr);
    pub fn rjs_sql_changes64(db: Ptr) -> i64;
    pub fn rjs_sql_last_insert_rowid(db: Ptr) -> i64;
    pub fn rjs_sql_error_offset(db: Ptr) -> i32;
    pub fn rjs_sql_interrupt(db: Ptr);
    pub fn rjs_sql_prepare_tail(
        db: Ptr,
        sql: *const c_char,
        n: i32,
        out: *mut Ptr,
        tail: *mut *const c_char,
    ) -> i32;
    pub fn rjs_sql_is_interrupted(db: Ptr) -> i32;
    pub fn rjs_sql_busy_handler(
        db: Ptr,
        retry: unsafe extern "C" fn(Ptr, i32) -> i32,
        data: Ptr,
    ) -> i32;
    pub fn rjs_sql_busy_timeout(db: Ptr, ms: i32) -> i32;
    pub fn rjs_sql_limit(db: Ptr, n: i32) -> i32;
    pub fn rjs_sql_db_filename(db: Ptr) -> *const c_char;
    pub fn rjs_sql_db_readonly(db: Ptr) -> i32;
    pub fn rjs_sql_user_data(c: Ptr) -> Ptr;
    pub fn rjs_sql_aggregate_context(c: Ptr, n: i32) -> Ptr;
    pub fn rjs_sql_value_type(v: Ptr) -> i32;
    pub fn rjs_sql_value_i64(v: Ptr) -> i64;
    pub fn rjs_sql_value_f64(v: Ptr) -> f64;
    pub fn rjs_sql_value_blob(v: Ptr) -> *const u8;
    pub fn rjs_sql_value_text(v: Ptr) -> *const u8;
    pub fn rjs_sql_value_bytes(v: Ptr) -> i32;
    pub fn rjs_sql_result_null(c: Ptr);
    pub fn rjs_sql_result_i64(c: Ptr, v: i64);
    pub fn rjs_sql_result_f64(c: Ptr, v: f64);
    pub fn rjs_sql_result_text(c: Ptr, p: *const c_char, n: u64);
    pub fn rjs_sql_result_blob(c: Ptr, p: *const u8, n: u64);
    pub fn rjs_sql_result_error(c: Ptr, p: *const c_char, n: i32);
    pub fn rjs_sql_serialize(db: Ptr, schema: *const c_char, size: *mut i64) -> *mut u8;
    pub fn rjs_sql_deserialize(db: Ptr, src: *const u8, n: i64, ro: i32) -> i32;
    pub fn rjs_sql_memdb_init() -> i32;
    pub fn rjs_sql_backup_init(
        dst: Ptr,
        src: Ptr,
        stage: *mut Ptr,
        out: *mut Ptr,
        side: *mut i32,
    ) -> i32;
    pub fn rjs_sql_errstr(rc: i32) -> *const c_char;
    pub fn rjs_sql_size_limit(db: Ptr, n: i64) -> i32;
    pub fn rjs_sql_memory_used(db: Ptr) -> i64;
    pub fn rjs_sql_lock_limits(db: Ptr);
    pub fn rjs_sql_backup_step(b: Ptr, n: i32) -> i32;
    pub fn rjs_sql_backup_remaining(b: Ptr) -> i32;
    pub fn rjs_sql_backup_pagecount(b: Ptr) -> i32;
    pub fn rjs_sql_backup_finish(b: Ptr) -> i32;
}
