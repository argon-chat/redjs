//! Thread-owned SQLite connections on a permission-scoped VFS.
mod ffi;
mod functions;
mod scope;
mod statement;
use ffi::*;
pub use functions::{FunctionOptions, Operation, Phase};
pub use scope::{Access, Origin, Refusal, Scope};
pub use statement::{Statement, Value, ValueRef};
use std::borrow::{Borrow, BorrowMut};
use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

#[derive(Debug)]
pub struct Error {
    pub primary: i32,
    pub extended: i32,
    pub message: String,
    pub offset: i32,
}
impl Error {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            primary: code & 255,
            extended: code,
            message: message.into(),
            offset: -1,
        }
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Error {}
fn cstring(s: &str) -> Result<CString, Error> {
    CString::new(s).map_err(|_| Error::new(21, "SQLite names and SQL cannot contain NUL"))
}
unsafe fn text(p: *const c_char) -> Option<String> {
    // SAFETY: the SQLite caller supplies a nullable zero-terminated string valid until the next call.
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
}
unsafe fn bytes(p: *const u8, n: i32) -> Vec<u8> {
    if n <= 0 || p.is_null() {
        return Vec::new();
    }
    // SAFETY: n is the SQLite byte count for p. Copy before any other operation.
    unsafe { std::slice::from_raw_parts(p, n as usize) }.to_vec()
}

/// The SQLite error behind `rc` on `raw`, or the scope's refusal when it caused it.
unsafe fn failure(raw: Ptr, rc: i32) -> Error {
    if let Some(msg) = scope::take_refusal() {
        return Error::new(3, msg);
    }
    if raw.is_null() {
        // SAFETY: errstr returns a static string for any code.
        return Error::new(rc, unsafe { text(rjs_sql_errstr(rc)) }.unwrap_or_default());
    }
    // SAFETY: the caller passes a live connection, even one whose open failed.
    unsafe {
        let extended = rjs_sql_errcode(raw);
        let mut error = Error::new(
            if extended & 255 == rc & 255 {
                extended
            } else {
                rc
            },
            text(rjs_sql_errmsg(raw)).unwrap_or_default(),
        );
        error.offset = rjs_sql_error_offset(raw);
        error
    }
}

#[derive(Clone, Debug)]
pub struct OpenOptions {
    pub readonly: bool,
    pub create: bool,
    pub immutable: bool,
    pub busy_timeout: i32,
    pub key: Option<[u8; 32]>,
    /// A file this open creates starts in WAL mode. A backup destination turns it off, since WAL
    /// fixes the page size before the copy can set it.
    pub wal: bool,
}
impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            readonly: false,
            create: true,
            immutable: false,
            busy_timeout: 0,
            key: None,
            wal: true,
        }
    }
}
type Progress = Box<dyn Fn() -> bool + Send>;
struct Busy {
    db: Ptr,
    retry: Box<dyn Fn(i32) -> bool + Send>,
}
struct Watch {
    db: Ptr,
    budget: Option<u64>,
    stop: Progress,
}
/// Interrupts a running operation, or does nothing after the connection closes.
#[derive(Clone)]
pub struct Interrupt(Arc<Mutex<Option<usize>>>);
impl Interrupt {
    pub fn interrupt(&self) {
        let handle = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(raw) = *handle {
            // SAFETY: sqlite3_interrupt permits concurrent use. The lock excludes close.
            unsafe { rjs_sql_interrupt(raw as Ptr) }
        }
    }
    fn detach(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}
pub struct Connection {
    interrupt: Interrupt,
    raw: Ptr,
    _stack: Arc<scope::Stack>,
    progress: Option<Box<Watch>>,
    busy: Option<Box<Busy>>,
    hook: Option<Box<functions::HookFn>>,
    readonly: bool,
    created: bool,
    image: bool,
}
// SAFETY: SQLite is in multi-thread mode. Moving an unshared connection transfers
// all access, and statements retain it through a non-Send Rc.
unsafe impl Send for Connection {}

impl Connection {
    pub fn open(scope: &Scope, path: &str, options: &OpenOptions) -> Result<Self, Error> {
        let stack = scope.stack(options.key.is_some())?;
        let path = cstring(if path.is_empty() { ":memory:" } else { path })?;
        let flags = if options.readonly || options.immutable {
            1
        } else if options.create {
            6
        } else {
            2
        };
        let mut raw = ptr::null_mut();
        let mut created = 0;
        scope::take_refusal();
        // SAFETY: all input strings live through open and the stack outlives the returned handle.
        unsafe {
            let rc = rjs_sql_open_v2(
                path.as_ptr(),
                &mut raw,
                flags,
                stack.codec.as_ptr(),
                options.immutable.into(),
                &mut created,
            );
            if raw.is_null() {
                return Err(Error::new(rc, "Could not allocate the SQLite connection"));
            }
            let db = Self {
                interrupt: Interrupt(Arc::new(Mutex::new(Some(raw as usize)))),
                raw,
                _stack: stack,
                progress: None,
                busy: None,
                hook: None,
                readonly: flags == 1,
                created: created != 0,
                image: false,
            };
            db.check(rc)?;
            db.check(rjs_sql_busy_timeout(raw, options.busy_timeout))?;
            if let Some(key) = &options.key {
                db.check(rjs_sql_key(raw, key.as_ptr()))?;
                db.exec("SELECT count(*) FROM sqlite_schema")?;
            }
            if db.created && options.wal && !db.readonly() {
                db.exec("PRAGMA journal_mode=WAL")?
            }
            Ok(db)
        }
    }
    fn check(&self, rc: i32) -> Result<(), Error> {
        if rc == 0 {
            return Ok(());
        }
        // SAFETY: the connection is live even when open returns an error with a non-null handle.
        Err(unsafe { failure(self.raw, rc) })
    }
    /// Whether this open made the file.
    pub fn created(&self) -> bool {
        self.created
    }
    pub fn exec(&self, sql: &str) -> Result<(), Error> {
        let sql = cstring(sql)?;
        scope::take_refusal();
        // SAFETY: SQLite consumes the SQL synchronously.
        self.check(unsafe { rjs_sql_exec(self.raw, sql.as_ptr()) })
    }
    pub fn filename(&self) -> String {
        // SAFETY: copied while the main schema is open.
        unsafe { text(rjs_sql_db_filename(self.raw)) }.unwrap_or_default()
    }
    pub fn readonly(&self) -> bool {
        // SAFETY: a live connection with a main schema.
        self.readonly || unsafe { rjs_sql_db_readonly(self.raw) != 0 }
    }
    pub fn in_transaction(&self) -> bool {
        // SAFETY: only the owning thread can observe the connection.
        unsafe { rjs_sql_autocommit(self.raw) == 0 }
    }
    pub fn changes(&self) -> (i64, i64) {
        // SAFETY: read both fields from the same live connection.
        unsafe {
            (
                rjs_sql_changes64(self.raw),
                rjs_sql_last_insert_rowid(self.raw),
            )
        }
    }
    fn pragma_count(&self, sql: &CStr) -> Result<u64, Error> {
        let mut stmt = ptr::null_mut();
        // SAFETY: this fixed query has one integer row. Finalize before returning its value.
        unsafe {
            self.check(rjs_sql_prepare(self.raw, sql.as_ptr(), -1, &mut stmt))?;
            let rc = rjs_sql_step(stmt);
            let n = if rc == 100 {
                rjs_sql_column_i64(stmt, 0)
            } else {
                -1
            };
            rjs_sql_finalize(stmt);
            u64::try_from(n).map_err(|_| Error::new(1, "Cannot read the SQLite database size"))
        }
    }
    pub fn page_size(&self) -> Result<u64, Error> {
        self.pragma_count(c"PRAGMA page_size")
    }
    /// The main database's size in bytes.
    pub fn size(&self) -> Result<u64, Error> {
        Ok(self.pragma_count(c"PRAGMA page_count")? * self.page_size()?)
    }
    pub fn limit_length(&self, n: i32) {
        // SAFETY: SQLite clamps the limit to its compiled maximum.
        unsafe {
            rjs_sql_limit(self.raw, n);
        }
    }
    /// Caps an in-memory image (`deserialize`d, or `as_image`) at `bytes`; past it, writes fail
    /// with `SQLITE_FULL`.
    pub fn size_limit(&self, bytes: i64) -> Result<(), Error> {
        // SAFETY: a file control on the live main schema.
        self.check(unsafe { rjs_sql_size_limit(self.raw, bytes) })
    }
    /// Turns an empty in-memory database into an image, which `size_limit` can bound.
    pub fn as_image(&mut self) -> Result<(), Error> {
        if self.image || !self.filename().is_empty() {
            return Ok(());
        }
        let readonly = self.readonly;
        self.deserialize(&[], readonly)
    }
    /// From now on SQL cannot set `cache_size`, `max_page_count` or `mmap_size`.
    pub fn lock_limits(&self) {
        // SAFETY: client data on the live connection.
        unsafe { rjs_sql_lock_limits(self.raw) }
    }
    /// Replaces the timeout with a retry decision for each lock conflict. Interrupt always stops retries.
    pub fn busy_handler(
        &mut self,
        retry: impl Fn(i32) -> bool + Send + 'static,
    ) -> Result<(), Error> {
        unsafe extern "C" fn busy(data: Ptr, count: i32) -> i32 {
            // SAFETY: the live connection owns the boxed callback and SQLite permits checking its interrupt flag.
            let watch = unsafe { &*data.cast::<Busy>() };
            // SAFETY: SQLite calls us synchronously while attempting to acquire the lock.
            let interrupted = || unsafe { rjs_sql_is_interrupted(watch.db) != 0 };
            catch_unwind(AssertUnwindSafe(|| {
                !interrupted() && (watch.retry)(count) && !interrupted()
            }))
            .unwrap_or(false)
            .into()
        }
        let mut state = Box::new(Busy {
            db: self.raw,
            retry: Box::new(retry),
        });
        // SAFETY: the allocation stays at the same address until replacement or close.
        self.check(unsafe {
            rjs_sql_busy_handler(self.raw, busy, ptr::from_mut(&mut *state).cast())
        })?;
        self.busy = Some(state);
        Ok(())
    }
    /// `stop` runs every ~10,000 VM steps; returning true interrupts the statement. With a
    /// `budget`, so does this connection's page caches, schemas and statements growing past it.
    pub fn progress_handler(
        &mut self,
        budget: Option<u64>,
        stop: impl Fn() -> bool + Send + 'static,
    ) {
        unsafe extern "C" fn progress(data: Ptr) -> i32 {
            // SAFETY: the connection owns the watch until the handler is replaced or closed.
            let watch = unsafe { &*data.cast::<Watch>() };
            catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: called by SQLite on the thread stepping this connection.
                watch
                    .budget
                    .is_some_and(|b| unsafe { rjs_sql_memory_used(watch.db) } as u64 > b)
                    || (watch.stop)()
            }))
            .unwrap_or(true)
            .into()
        }
        let mut data = Box::new(Watch {
            db: self.raw,
            budget,
            stop: Box::new(stop),
        });
        // SAFETY: the box has a stable address and is retained below.
        unsafe { rjs_sql_progress_handler(self.raw, progress, ptr::from_mut(&mut *data).cast()) }
        self.progress = Some(data)
    }
    pub fn serialize(&self, schema: &str) -> Result<Vec<u8>, Error> {
        let schema = cstring(schema)?;
        let mut n = 0;
        // SAFETY: without NOCOPY the image is ours until sqlite3_free.
        unsafe {
            let p = rjs_sql_serialize(self.raw, schema.as_ptr(), &mut n);
            if p.is_null() {
                return if n == 0 {
                    Ok(Vec::new())
                } else {
                    Err(Error::new(1, "Could not serialize this schema"))
                };
            }
            let out = std::slice::from_raw_parts(p, n as usize).to_vec();
            rjs_sql_free(p.cast());
            Ok(out)
        }
    }
    pub fn deserialize(&mut self, data: &[u8], readonly: bool) -> Result<(), Error> {
        // SAFETY: exclusive access excludes statements and backups. C copies the input.
        self.check(unsafe {
            rjs_sql_deserialize(self.raw, data.as_ptr(), data.len() as i64, readonly.into())
        })?;
        self.readonly = readonly;
        self.image = true;
        Ok(())
    }
    pub fn rekey(self: &Rc<Self>, key: Option<&[u8; 32]>) -> Result<(), Error> {
        let pragma = |sql| -> Result<bool, Error> {
            let st = self.prepare(sql)?;
            Ok(st.step()? && st.column(0) == Value::Text("wal".into()))
        };
        let wal = pragma("PRAGMA journal_mode")?;
        if wal && pragma("PRAGMA journal_mode=DELETE")? {
            return Err(Error::new(5, "Close other connections before rekeying"));
        }
        // SAFETY: a null key decrypts, otherwise SQLite reads exactly 32 bytes during the call.
        let result =
            self.check(unsafe { rjs_sql_rekey(self.raw, key.map_or(ptr::null(), |k| k.as_ptr())) });
        let restored = if wal {
            self.exec("PRAGMA journal_mode=WAL")
        } else {
            Ok(())
        };
        result.and(restored)
    }
    pub fn interrupt_handle(&self) -> Interrupt {
        self.interrupt.clone()
    }
    pub fn close(mut self) -> Result<(), Error> {
        self.interrupt.detach();
        // SAFETY: unique ownership precludes a live statement or backup.
        let rc = unsafe { rjs_sql_close(self.raw) };
        if rc == 0 {
            self.raw = ptr::null_mut();
            Ok(())
        } else {
            self.check(rc)
        }
    }
}
impl Drop for Connection {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            self.interrupt.detach();
            // SAFETY: statements own a connection reference, so all have finalized.
            unsafe {
                rjs_sql_close(self.raw);
            }
        }
    }
}
/// A copy from `source` into `destination`, which it borrows or owns. Dropped unfinished, it rolls
/// the destination back.
pub struct Backup<S: Borrow<Connection>, D: BorrowMut<Connection>> {
    stage: Ptr,
    raw: Ptr,
    destination: Option<D>,
    _source: S,
}
// SAFETY: the backup and both connections move together; SQLite's multi-thread mode allows one
// thread at a time on them.
unsafe impl<S: Borrow<Connection> + Send, D: BorrowMut<Connection> + Send> Send for Backup<S, D> {}
impl<S: Borrow<Connection>, D: BorrowMut<Connection>> Backup<S, D> {
    pub fn new(source: S, destination: D) -> Result<Self, Error> {
        static MEMDB: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
        // SAFETY: the codec for the built-in memdb VFS is registered once per process.
        destination
            .borrow()
            .check(*MEMDB.get_or_init(|| unsafe { rjs_sql_memdb_init() }))?;
        let mut copy = Self {
            raw: ptr::null_mut(),
            stage: ptr::null_mut(),
            destination: Some(destination),
            _source: source,
        };
        let (dst, src) = (copy.target().raw, copy._source.borrow().raw);
        let mut side = 0;
        scope::take_refusal();
        // SAFETY: both connections outlive the backup. Drop also closes a partial stage on error.
        let rc =
            unsafe { rjs_sql_backup_init(dst, src, &mut copy.stage, &mut copy.raw, &mut side) };
        if rc != 0 {
            // SAFETY: each side is live or null; the stage is closed by drop afterwards.
            return Err(unsafe {
                failure(
                    match side {
                        0 => dst,
                        1 => src,
                        _ => copy.stage,
                    },
                    rc,
                )
            });
        }
        Ok(copy)
    }
    fn target(&self) -> &Connection {
        self.destination.as_ref().unwrap().borrow()
    }
    pub fn step(&mut self, pages: i32) -> Result<(bool, i32, i32), Error> {
        scope::take_refusal();
        // SAFETY: finish has not run. Counts are read after the step on the same thread.
        unsafe {
            let rc = rjs_sql_backup_step(self.raw, if pages == 0 { -1 } else { pages });
            if rc != 101 {
                self.target().check(rc)?
            }
            Ok((
                rc == 101,
                rjs_sql_backup_remaining(self.raw),
                rjs_sql_backup_pagecount(self.raw),
            ))
        }
    }
    fn end(&mut self) {
        // SAFETY: finish consumes the unique handle and rolls back an unfinished copy.
        unsafe {
            if !self.raw.is_null() {
                rjs_sql_backup_finish(self.raw);
            }
            if !self.stage.is_null() {
                rjs_sql_close(self.stage);
            }
        }
        self.raw = ptr::null_mut();
        self.stage = ptr::null_mut();
    }
    /// Ends the copy, rolling back an unfinished one, and hands back the destination.
    pub fn into_destination(mut self) -> D {
        self.end();
        self.destination.take().unwrap()
    }
}
impl<S: Borrow<Connection>, D: BorrowMut<Connection>> Drop for Backup<S, D> {
    fn drop(&mut self) {
        self.end()
    }
}
