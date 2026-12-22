/* SQLite3 Multiple Ciphers is private to this object. IndexedDB and
   general connections share the same engine, including its VFS registry. */
#define SQLITE3MC_USE_DISPATCH_TABLE 1
#define SQLITE3MC_API_TABLE_PREFIX redjs_sqlite3mc
#define SQLITE3MC_DISPATCH_API /* not __declspec(dllexport): nothing to export */

#define SQLITE_THREADSAFE 2
#define SQLITE_DQS 0
#define SQLITE_DEFAULT_MEMSTATUS 0
#define SQLITE_DEFAULT_WAL_SYNCHRONOUS 1 /* NORMAL in WAL; `strict` asks for FULL per transaction */
#define SQLITE_LIKE_DOESNT_MATCH_BLOBS 1
#define SQLITE_USE_ALLOCA 1
#ifdef RJS_SQL_GENERAL
#define SQLITE_MAX_EXPR_DEPTH 1000
#define SQLITE_TEMP_STORE 2
#define SQLITE_ENABLE_MATH_FUNCTIONS 1
#define SQLITE_ENABLE_FTS5 1
#else
#define SQLITE_MAX_EXPR_DEPTH 0
#define SQLITE_TEMP_STORE 3
#endif

#ifndef RJS_SQL_UNTRIMMED
#define HAVE_CIPHER_AES_128_CBC 0
#define HAVE_CIPHER_AES_256_CBC 0
#define HAVE_CIPHER_CHACHA20 1
#define HAVE_CIPHER_SQLCIPHER 0
#define HAVE_CIPHER_RC4 0
#define HAVE_CIPHER_ASCON128 0
#define HAVE_CIPHER_AEGIS 0
#define SQLITE_OMIT_DEPRECATED 1
#define SQLITE_OMIT_SHARED_CACHE 1
#define SQLITE_OMIT_LOAD_EXTENSION 1
/* ...whose routine table the dispatch-table mode still names (378504 in
   2.6.1): with no loadable extensions there is no table, so its pointer is
   null. Nothing calls through it. */
#define sqlite3Apis (*(const sqlite3_api_routines *)0)
#ifndef RJS_SQL_GENERAL
#define SQLITE_OMIT_DECLTYPE 1
#define SQLITE_OMIT_JSON 1
#define SQLITE_OMIT_TRACE 1
#define SQLITE_OMIT_DATETIME_FUNCS 1
#define SQLITE_OMIT_DESERIALIZE 1
#define SQLITE_OMIT_AUTOMATIC_INDEX 1
#define SQLITE_OMIT_AUTOVACUUM 1
#endif
#define SQLITE_OMIT_UTF16 1
#define SQLITE_OMIT_COMPLETE 1
#define SQLITE_OMIT_GET_TABLE 1
#define SQLITE_OMIT_AUTHORIZATION 1
/* Incremental Blob reads bound inspector value prefixes. */
#define SQLITE_OMIT_COMPILEOPTION_DIAGS 1
#define SQLITE_OMIT_INTROSPECTION_PRAGMAS 1
#define SQLITE_OMIT_TCL_VARIABLE 1
#define SQLITE_UNTESTABLE 1
#endif

/* The bundled libsodium ChaCha20/Poly1305 code keeps libsodium's own public
   names, which an embedder linking the real libsodium would collide with. */
#define crypto_onetimeauth_poly1305_donna_implementation redjs_mc_poly1305_donna_implementation
#define crypto_onetimeauth_poly1305_sse2_implementation redjs_mc_poly1305_sse2_implementation
#define crypto_stream_chacha20_dolbeau_avx2_implementation redjs_mc_chacha20_dolbeau_avx2_implementation
#define crypto_stream_chacha20_dolbeau_avx512_implementation redjs_mc_chacha20_dolbeau_avx512_implementation
#define crypto_stream_chacha20_dolbeau_neon_implementation redjs_mc_chacha20_dolbeau_neon_implementation
#define crypto_stream_chacha20_dolbeau_ssse3_implementation redjs_mc_chacha20_dolbeau_ssse3_implementation
#define crypto_stream_chacha20_ref_implementation redjs_mc_chacha20_ref_implementation
#define crypto_stream_chacha20_ietf_ext_xor_ic redjs_mc_chacha20_ietf_ext_xor_ic
#define crypto_stream_chacha20_ietf_xor_ic redjs_mc_chacha20_ietf_xor_ic
#define crypto_stream_chacha20_xor_ic redjs_mc_chacha20_xor_ic
#define crypto_stream_chacha20_pick_best_implementation redjs_mc_chacha20_pick_best_implementation
#define sqlite3mcChaCha20HwAccelerated redjs_mc_chacha20_hw_accelerated
#define sqlite3mcChaCha20HwConfig redjs_mc_chacha20_hw_config

/* Two upstream quirks under clang-cl (2.6.1), neither of which touches a path
   we execute differently:
   - libsodium's poly1305-donna64 defines its 128-bit helpers only for
     `!_MSC_VER` (native __int128) or for MSVC WITHOUT __int128 (a struct).
     clang-cl is MSVC-flavoured AND has __int128, so it got neither; these are
     the `!_MSC_VER` definitions, which is exactly the type clang-cl picked.
   - the dispatch table lists sqlite3_win32_set_directory8/16 in swapped
     slots. It is a table we never call through (the wrappers below call the
     functions directly); MSVC warns about it, clang 20 errors by default. */
#if defined(__clang__) && defined(_MSC_VER) && defined(__SIZEOF_INT128__)
#define SODIUM_MUL(out, x, y) out = ((uint128_t)x * y)
#define SODIUM_ADD(out, in) out += in
#define SODIUM_ADDLO(out, in) out += in
#define SODIUM_SHR(in, shift) (unsigned long long)(in >> (shift))
#define SODIUM_LO(in) (unsigned long long)(in)
#endif
#if defined(__clang__)
#pragma clang diagnostic ignored "-Wincompatible-function-pointer-types"
#endif

#if defined(_MSC_VER) && defined(RJS_SQL_GENERAL)
/* Let the CRT provide stdio symbols instead of exporting its inline copies. */
#define _NO_CRT_STDIO_INLINE
#pragma comment(lib, "legacy_stdio_definitions.lib")
#endif
#ifdef RJS_SQL_GENERAL
/* build.rs routes these two amalgamation call sites through the gates below. */
struct sqlite3;
struct sqlite3_value;
static int rjs_sql_pragma(struct sqlite3 *db, const char *zDb, int op, void *arg);
static int rjs_sql_attach_key(struct sqlite3 *db, const char *zName, const char *zPath,
                              struct sqlite3_value *pKey, char **zErrDyn);
#endif
#include "sqlite3mc_amalgamation.c"

/* The pager and its dirty list belong to the IndexedDB thread. Only growing
   transactions defer spills, so their WAL fits before the first frame lands. */
static int rjs_full_cache(void *pager, PgHdr *page) {
    (void)pager;
    (void)page;
    return SQLITE_FULL;
}

void rjs_sql_partition_write(sqlite3 *db, int limit_kib) {
    Pager *pager = sqlite3BtreePager(db->aDb[0].pBt);
    PCache *cache = pager->pPCache;
    cache->xStress = limit_kib ? rjs_full_cache : pagerStress;
    sqlite3PcacheSetCachesize(cache, limit_kib ? -limit_kib : -512);
    if (!limit_kib) sqlite3_db_release_memory(db);
}

unsigned int rjs_sql_dirty_pages(sqlite3 *db) {
    Pager *pager = sqlite3BtreePager(db->aDb[0].pBt);
    unsigned int n = 0;
    for (PgHdr *p = pager->pPCache->pDirty; p; p = p->pDirtyNext) n++;
    return n;
}

#ifdef SQLITE_OMIT_LOAD_EXTENSION
/* sqlite3mc's core dispatch table names this one unconditionally; with the
   loader compiled out, it is the refusal SQLite itself would give. */
static int sqlite3_enable_load_extension(sqlite3 *db, int onoff) {
  (void)db;
  (void)onoff;
  return SQLITE_ERROR;
}
#endif

/* --- the surface Rust sees ------------------------------------------------- */

typedef long long rjs_i64;
#ifdef RJS_SQL_GENERAL
#include "scoped_vfs.h"
#endif

int rjs_sql_open(const char *path_utf8, sqlite3 **out) {
  return sqlite3_open_v2(path_utf8, out,
                         SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_NOMUTEX | SQLITE_OPEN_EXRESCODE,
                         0);
}
int rjs_sql_open_readonly(const char *path_utf8, sqlite3 **out) {
  return sqlite3_open_v2(path_utf8, out, SQLITE_OPEN_READONLY | SQLITE_OPEN_NOMUTEX | SQLITE_OPEN_EXRESCODE, 0);
}
static int rjs_sql_inspection_progress(void *state) {
  int *remaining = (int *)state;
  return --(*remaining) <= 0;
}
void rjs_sql_inspection_budget(sqlite3 *db, int *remaining) {
  sqlite3_progress_handler(db, remaining ? 1000 : 0, remaining ? rjs_sql_inspection_progress : 0, remaining);
}
int rjs_sql_blob_open_readonly(sqlite3 *db, rjs_i64 rowid, sqlite3_blob **out) {
  return sqlite3_blob_open(db, "main", "record", "value", rowid, 0, out);
}
int rjs_sql_blob_read(sqlite3_blob *blob, void *bytes, int count) { return sqlite3_blob_read(blob, bytes, count, 0); }
int rjs_sql_blob_close(sqlite3_blob *blob) { return sqlite3_blob_close(blob); }
int rjs_sql_close(sqlite3 *db) { return sqlite3_close(db); }
int rjs_sql_exec(sqlite3 *db, const char *sql) {
#ifdef RJS_SQL_GENERAL
  int previous = scopedKeyed;
  scopedKeyed = rjsAnyCodec(db);
#endif
  int rc = sqlite3_exec(db, sql, 0, 0, 0);
#ifdef RJS_SQL_GENERAL
  scopedKeyed = previous;
#endif
  return rc;
}
const char *rjs_sql_errmsg(sqlite3 *db) { return sqlite3_errmsg(db); }
int rjs_sql_errcode(sqlite3 *db) { return sqlite3_extended_errcode(db); }
const char *rjs_sql_errstr(int rc) { return sqlite3_errstr(rc); }
int rjs_sql_changes(sqlite3 *db) { return sqlite3_changes(db); }
int rjs_sql_autocommit(sqlite3 *db) { return sqlite3_get_autocommit(db); }
const char *rjs_sql_version(void) { return sqlite3_libversion(); }
const char *rjs_sql_mc_version(void) { return sqlite3mc_version(); }

int rjs_sql_prepare(sqlite3 *db, const char *sql, int n, sqlite3_stmt **out) {
  return sqlite3_prepare_v3(db, sql, n, SQLITE_PREPARE_PERSISTENT, out, 0);
}
int rjs_sql_step(sqlite3_stmt *s) {
#ifdef RJS_SQL_GENERAL
  int previous = scopedKeyed;
  scopedKeyed = rjsAnyCodec(sqlite3_db_handle(s));
#endif
  int rc = sqlite3_step(s);
#ifdef RJS_SQL_GENERAL
  scopedKeyed = previous;
#endif
  return rc;
}
int rjs_sql_reset(sqlite3_stmt *s) { return sqlite3_reset(s); }
int rjs_sql_clear_bindings(sqlite3_stmt *s) { return sqlite3_clear_bindings(s); }
int rjs_sql_finalize(sqlite3_stmt *s) { return sqlite3_finalize(s); }

/* SQLITE_STATIC: the caller keeps the bytes alive until the statement is
   reset (sqlite.rs binds, steps and resets in one call). A zero-length
   binding is a zero-length BLOB, never NULL. */
int rjs_sql_bind_blob(sqlite3_stmt *s, int i, const void *p, int n) {
  static const unsigned char empty = 0; /* NULL would bind SQL NULL */
  return sqlite3_bind_blob(s, i, n == 0 ? (const void *)&empty : p, n, SQLITE_STATIC);
}
int rjs_sql_bind_i64(sqlite3_stmt *s, int i, rjs_i64 v) { return sqlite3_bind_int64(s, i, v); }
int rjs_sql_bind_f64(sqlite3_stmt *s, int i, double v) { return sqlite3_bind_double(s, i, v); }

int rjs_sql_column_type(sqlite3_stmt *s, int i) { return sqlite3_column_type(s, i); }
const void *rjs_sql_column_blob(sqlite3_stmt *s, int i) { return sqlite3_column_blob(s, i); }
int rjs_sql_column_bytes(sqlite3_stmt *s, int i) { return sqlite3_column_bytes(s, i); }
rjs_i64 rjs_sql_column_i64(sqlite3_stmt *s, int i) { return sqlite3_column_int64(s, i); }
double rjs_sql_column_f64(sqlite3_stmt *s, int i) { return sqlite3_column_double(s, i); }

/* IDB_CIPHER_V1 (design §5.5) — part of the on-disk format. ChaCha20-Poly1305
   with sqlite3mc's current (non-legacy) page layout, no plaintext header, and
   a RAW 256-bit key (`raw:` + 64 hex digits bypasses the KDF: the key is 32
   uniformly random bytes, so PBKDF2 stretching would buy nothing and cost
   every open ~64 k rounds). Set on the connection before keying. */
static int rjs_sql_cipher_v1(sqlite3 *db) {
  int idx = sqlite3mc_cipher_index("chacha20");
  if (idx <= 0) return SQLITE_ERROR;
  if (sqlite3mc_config(db, "cipher", idx) != idx) return SQLITE_ERROR;
  if (sqlite3mc_config_cipher(db, "chacha20", "legacy", 0) != 0) return SQLITE_ERROR;
  if (sqlite3mc_config_cipher(db, "chacha20", "plaintext_header_size", 0) != 0) return SQLITE_ERROR;
  return SQLITE_OK;
}

static void rjs_sql_raw_key(const unsigned char key[32], char out[4 + 64]) {
  static const char hex[] = "0123456789abcdef";
  memcpy(out, "raw:", 4);
  for (int i = 0; i < 32; i++) {
    out[4 + 2 * i] = hex[key[i] >> 4];
    out[4 + 2 * i + 1] = hex[key[i] & 15];
  }
}

/* Opens the codec with `key` (32 bytes). */
int rjs_sql_key(sqlite3 *db, const unsigned char *key) {
  char raw[4 + 64];
  int rc = rjs_sql_cipher_v1(db);
  if (rc != SQLITE_OK) return rc;
  rjs_sql_raw_key(key, raw);
  rc = sqlite3_key_v2(db, "main", raw, (int)sizeof raw);
  sqlite3mcSecureZeroMemory(raw, sizeof raw);
  return rc;
}

/* Re-encrypts the whole file under `key`, or decrypts it (key == NULL).
   sqlite3mc rewrites every page; plaintext -> encrypted is refused in WAL
   mode, so the caller switches the journal mode around this. */
int rjs_sql_rekey(sqlite3 *db, const unsigned char *key) {
  char raw[4 + 64];
  int rc;
  if (key == 0) return sqlite3_rekey_v2(db, "main", 0, 0);
  rc = rjs_sql_cipher_v1(db);
  if (rc != SQLITE_OK) return rc;
  rjs_sql_raw_key(key, raw);
  rc = sqlite3_rekey_v2(db, "main", raw, (int)sizeof raw);
  sqlite3mcSecureZeroMemory(raw, sizeof raw);
  return rc;
}

#ifdef RJS_SQL_GENERAL

int rjs_sql_bind_text64(sqlite3_stmt *s, int i, char *p, sqlite3_uint64 n, void (*del)(void *)) {
  return sqlite3_bind_text64(s, i, p, n, del, SQLITE_UTF8);
}
int rjs_sql_bind_blob64(sqlite3_stmt *s, int i, void *p, sqlite3_uint64 n, void (*del)(void *)) {
  return sqlite3_bind_blob64(s, i, p, n, del);
}
int rjs_sql_bind_null(sqlite3_stmt *s, int i) { return sqlite3_bind_null(s, i); }
int rjs_sql_bind_parameter_count(sqlite3_stmt *s) { return sqlite3_bind_parameter_count(s); }
const char *rjs_sql_bind_parameter_name(sqlite3_stmt *s, int i) { return sqlite3_bind_parameter_name(s, i); }
int rjs_sql_column_count(sqlite3_stmt *s) { return sqlite3_column_count(s); }
const char *rjs_sql_column_name(sqlite3_stmt *s, int i) { return sqlite3_column_name(s, i); }
const char *rjs_sql_column_decltype(sqlite3_stmt *s, int i) { return sqlite3_column_decltype(s, i); }
const unsigned char *rjs_sql_column_text(sqlite3_stmt *s, int i) { return sqlite3_column_text(s, i); }
int rjs_sql_stmt_readonly(sqlite3_stmt *s) { return sqlite3_stmt_readonly(s); }
char *rjs_sql_expanded_sql(sqlite3_stmt *s) { return sqlite3_expanded_sql(s); }
void *rjs_sql_malloc(sqlite3_uint64 n) { return sqlite3_malloc64(n); }
void rjs_sql_free(void *p) { sqlite3_free(p); }
rjs_i64 rjs_sql_changes64(sqlite3 *db) { return sqlite3_changes64(db); }
rjs_i64 rjs_sql_last_insert_rowid(sqlite3 *db) { return sqlite3_last_insert_rowid(db); }
int rjs_sql_error_offset(sqlite3 *db) { return sqlite3_error_offset(db); }
int rjs_sql_prepare_tail(sqlite3 *db, const char *sql, int n, sqlite3_stmt **out, const char **tail) {
  return sqlite3_prepare_v3(db, sql, n, SQLITE_PREPARE_PERSISTENT, out, tail);
}
int rjs_sql_busy_handler(sqlite3 *db, int (*retry)(void *, int), void *data) {
  int rc = sqlite3_set_clientdata(db, "rjs-busy", (void *)1, 0);
  return rc ? rc : sqlite3_busy_handler(db, retry, data);
}
int rjs_sql_is_interrupted(sqlite3 *db) { return sqlite3_is_interrupted(db); }
int rjs_sql_busy_timeout(sqlite3 *db, int ms) { return sqlite3_busy_timeout(db, ms); }
void rjs_sql_interrupt(sqlite3 *db) { sqlite3_interrupt(db); }
void rjs_sql_progress_handler(sqlite3 *db, int (*stop)(void *), void *data) {
  sqlite3_progress_handler(db, 10000, stop, data);
}
int rjs_sql_limit(sqlite3 *db, int n) { return sqlite3_limit(db, SQLITE_LIMIT_LENGTH, n); }
int rjs_sql_txn_state(sqlite3 *db) { return sqlite3_txn_state(db, 0); }
const char *rjs_sql_db_filename(sqlite3 *db) { return sqlite3_db_filename(db, "main"); }
int rjs_sql_db_readonly(sqlite3 *db) { return sqlite3_db_readonly(db, "main"); }

typedef void (*SqlCall)(sqlite3_context *, int, sqlite3_value **);
typedef void (*SqlFinal)(sqlite3_context *);
int rjs_sql_function(sqlite3 *db, const char *name, int argc, int flags, void *data,
                     SqlCall call, SqlFinal final, SqlFinal value, SqlCall inverse, void (*del)(void *)) {
  if (value) return sqlite3_create_window_function(db, name, argc, flags | SQLITE_UTF8,
    data, call, final, value, inverse, del);
  return sqlite3_create_function_v2(db, name, argc, flags | SQLITE_UTF8, data,
    final ? 0 : call, final ? call : 0, final, del);
}
void rjs_sql_update_hook(sqlite3 *db, void (*hook)(void *, int, const char *, const char *, rjs_i64), void *data) {
  sqlite3_update_hook(db, hook, data);
}
void *rjs_sql_user_data(sqlite3_context *c) { return sqlite3_user_data(c); }
void *rjs_sql_aggregate_context(sqlite3_context *c, int n) { return sqlite3_aggregate_context(c, n); }
int rjs_sql_value_type(sqlite3_value *v) { return sqlite3_value_type(v); }
rjs_i64 rjs_sql_value_i64(sqlite3_value *v) { return sqlite3_value_int64(v); }
double rjs_sql_value_f64(sqlite3_value *v) { return sqlite3_value_double(v); }
const void *rjs_sql_value_blob(sqlite3_value *v) { return sqlite3_value_blob(v); }
const unsigned char *rjs_sql_value_text(sqlite3_value *v) { return sqlite3_value_text(v); }
int rjs_sql_value_bytes(sqlite3_value *v) { return sqlite3_value_bytes(v); }
void rjs_sql_result_null(sqlite3_context *c) { sqlite3_result_null(c); }
void rjs_sql_result_i64(sqlite3_context *c, rjs_i64 v) { sqlite3_result_int64(c, v); }
void rjs_sql_result_f64(sqlite3_context *c, double v) { sqlite3_result_double(c, v); }
void rjs_sql_result_text(sqlite3_context *c, const char *p, sqlite3_uint64 n) {
  sqlite3_result_text64(c, p, n, SQLITE_TRANSIENT, SQLITE_UTF8);
}
void rjs_sql_result_blob(sqlite3_context *c, const void *p, sqlite3_uint64 n) {
  sqlite3_result_blob64(c, p, n, SQLITE_TRANSIENT);
}
void rjs_sql_result_error(sqlite3_context *c, const char *p, int n) { sqlite3_result_error(c, p, n); }

int rjs_sql_size_limit(sqlite3 *db, rjs_i64 n) {
  return sqlite3_file_control(db, "main", SQLITE_FCNTL_SIZE_LIMIT, &n);
}
/* Page caches, schemas and statements of this connection. */
rjs_i64 rjs_sql_memory_used(sqlite3 *db) {
  static const int ops[] = {SQLITE_DBSTATUS_CACHE_USED, SQLITE_DBSTATUS_SCHEMA_USED, SQLITE_DBSTATUS_STMT_USED};
  rjs_i64 total = 0;
  for (int i = 0; i < 3; i++) {
    int now = 0, high = 0;
    if (sqlite3_db_status(db, ops[i], &now, &high, 0) == SQLITE_OK) total += now;
  }
  return total;
}
void rjs_sql_lock_limits(sqlite3 *db) { sqlite3_set_clientdata(db, "rjs-limits", (void *)1, 0); }

static int rjsNamed(const char *name, const char *const *list) {
  for (; *list; list++)
    if (sqlite3StrICmp(name, *list) == 0) return 1;
  return 0;
}
static int rjs_sql_pragma(sqlite3 *db, const char *zDb, int op, void *arg) {
  static const char *const keys[] = {"key", "hexkey", "textkey", "rekey", "hexrekey", "textrekey", 0};
  static const char *const process[] = {"hard_heap_limit", "soft_heap_limit", 0};
  static const char *const limits[] = {"cache_size", "max_page_count", "mmap_size", 0};
  char **a = (char **)arg;
  const char *why = 0;
  if (rjsNamed(a[1], keys))
    why = "PRAGMA %s is not available: set the key with the key option or rekey()";
  else if (a[2] && rjsNamed(a[1], process))
    why = "PRAGMA %s would change every connection in the process";
  else if (a[2] && sqlite3StrICmp(a[1], "busy_timeout") == 0 && sqlite3_get_clientdata(db, "rjs-busy"))
    why = "PRAGMA %s would replace the busy handler. Set busyTimeout when opening the connection";
  else if (a[2] && rjsNamed(a[1], limits) && sqlite3_get_clientdata(db, "rjs-limits"))
    why = "PRAGMA %s is set by the isolate's memory limit";
  if (!why) return sqlite3mcFileControlPragma(db, zDb, op, arg);
  a[0] = sqlite3_mprintf(why, a[1]);
  return SQLITE_ERROR;
}
static int rjs_sql_attach_key(sqlite3 *db, const char *zName, const char *zPath, sqlite3_value *pKey,
                              char **zErrDyn) {
  if (sqlite3_value_type(pKey) != SQLITE_NULL) {
    *zErrDyn = sqlite3DbStrDup(db, "ATTACH with KEY is not supported: an attached database uses the main database's key");
    return SQLITE_ERROR;
  }
  return sqlite3mcHandleAttachKey(db, zName, zPath, pKey, zErrDyn);
}

unsigned char *rjs_sql_serialize(sqlite3 *db, const char *schema, rjs_i64 *size) {
  return sqlite3_serialize(db, schema, size, 0);
}
static int sqlImage(sqlite3 *db, unsigned char *p, rjs_i64 n, int ro) {
  /* A standalone image has no WAL. The pager must use rollback mode. */
  if (n >= 100 && !memcmp(p, "SQLite format 3", 16) && p[18] == 2 && p[19] == 2)
    p[18] = p[19] = 1;
  return sqlite3_deserialize(db, "main", p, n, n, SQLITE_DESERIALIZE_FREEONCLOSE |
    (ro ? SQLITE_DESERIALIZE_READONLY : SQLITE_DESERIALIZE_RESIZEABLE));
}
int rjs_sql_deserialize(sqlite3 *db, const unsigned char *src, rjs_i64 n, int ro) {
  unsigned char *p = sqlite3_malloc64(n ? n : 1);
  if (!p) return SQLITE_NOMEM;
  if (n) memcpy(p, src, n);
  return sqlImage(db, p, n, ro);
}

/* sqlite3mc only backs up between matching page layouts. Stage a change
   of codec in private memory so the final copy can still roll back. */
int rjs_sql_memdb_init(void) { return sqlite3mc_vfs_create("memdb", 0); }
static int sqlEncryptImage(sqlite3 *image, sqlite3 **stage, rjs_i64 size) {
  /* A memdb name without a leading slash is private to this handle. */
  int rc = sqlite3_open_v2("copy", stage, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
                           "multipleciphers-memdb");
  if (rc) return rc;
  /* memdb stops at 1 GiB unless told otherwise; the copy is the image plus cipher overhead. */
  rjs_i64 limit = size * 2 + (1 << 20);
  sqlite3_file_control(*stage, "main", SQLITE_FCNTL_SIZE_LIMIT, &limit);
  rc = sqlite3_exec(*stage, "PRAGMA temp_store=MEMORY; PRAGMA journal_mode=MEMORY", 0, 0, 0);
  if (rc) return rc;
  sqlite3_backup *copy = sqlite3_backup_init(*stage, "main", image, "main");
  if (!copy) return sqlite3_errcode(*stage);
  int step = sqlite3_backup_step(copy, -1);
  rc = sqlite3_backup_finish(copy);
  if (step != SQLITE_DONE) return step;
  if (rc) return rc;
  unsigned char key[32];
  sqlite3_randomness(sizeof key, key);
  rc = rjs_sql_rekey(*stage, key);
  sqlite3mcSecureZeroMemory(key, sizeof key);
  return rc;
}
/* `side` says whose error a failure left: 0 the destination, 1 the source, 2 the stage. */
int rjs_sql_backup_init(sqlite3 *dst, sqlite3 *src, sqlite3 **stage, sqlite3_backup **out, int *side) {
  int encrypt = sqlite3mcGetCodec(dst, "main") != 0;
  *side = 2;
  if (encrypt != (sqlite3mcGetCodec(src, "main") != 0)) {
    int rc = sqlite3_open_v2(":memory:", stage, SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE, 0);
    if (rc) return rc;
    /* Never copy a WAL header directly to the codec's memdb. That VFS
       has no shared-memory methods for the pager to call during rekey. */
    sqlite3_int64 n = 0;
    unsigned char *image = sqlite3_serialize(src, "main", &n, 0);
    if (!image && n) {
      *side = 1;
      return sqlite3_errcode(src) ? sqlite3_errcode(src) : SQLITE_NOMEM;
    }
    if (image) rc = sqlImage(*stage, image, n, 1);
    if (rc) return rc;
    if (encrypt) {
      sqlite3 *plain = *stage;
      *stage = 0;
      rc = sqlEncryptImage(plain, stage, n);
      sqlite3_close(plain);
      if (rc) return rc;
    }
    src = *stage;
  }
  *side = 0;
  *out = sqlite3_backup_init(dst, "main", src, "main");
  return *out ? SQLITE_OK : sqlite3_errcode(dst);
}
int rjs_sql_backup_step(sqlite3_backup *b, int n) { return sqlite3_backup_step(b, n); }
int rjs_sql_backup_remaining(sqlite3_backup *b) { return sqlite3_backup_remaining(b); }
int rjs_sql_backup_pagecount(sqlite3_backup *b) { return sqlite3_backup_pagecount(b); }
int rjs_sql_backup_finish(sqlite3_backup *b) { return sqlite3_backup_finish(b); }
#endif
