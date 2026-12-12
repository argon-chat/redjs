//! Native `Blob` (W3C File API): an immutable window onto bytes that live in
//! memory OR in a file on disk, with spec-shaped `slice`, the promise reads
//! (`arrayBuffer` / `bytes` / `text`), `stream()`, `size` / `type`, and the
//! constructor from BlobParts. `File` (a Blob with a name) is [`super::file`].
//!
//! # Three sources
//!
//! - [`Source::Memory`] — an `Arc<Vec<u8>>`: script-made Blobs, response
//!   bodies, values read back from IndexedDB. Reads resolve at once.
//! - [`Source::Disk`] — a path plus the size and mtime the host stat'ed when it
//!   made the `File` (a picker, a drop, `appFs.openFile`). Nothing is read
//!   until a consumer asks; then the read runs on a [read thread](read_async)
//!   (at most [`MAX_READS_IN_FLIGHT`], the rest queue) and settles from the
//!   pump. **Chromium's snapshot rule:** if the file's size or mtime is no
//!   longer what it was, the read fails with `NotReadableError` and Chromium's
//!   own message, rather than handing over bytes the user never picked.
//! - [`Source::Unreadable`] — a Blob assembled from a File that could not be
//!   read any more when it was built: every read is that failure, which is
//!   what a browser's lazy composite blob gives the same code later.
//!
//! `slice()` stays lazy on all three — it is a new window onto the same source,
//! never a copy.
//!
//! # The synchronous consumers (A-F2)
//!
//! A fetch/Request/Response body, FormData's multipart encoding,
//! `WebSocket.send`, a value serialized for storage (IndexedDB) and a
//! multi-part `new Blob([file, …])` take the bytes NOW, through
//! [`bytes_of`]. On a path-backed Blob that is a read on the UI thread;
//! past 16 MiB it says so once per consumer, naming `stream()`. Making the
//! fetch body async is phase 2 of the design. (`createImageBitmap` and an
//! `Image`'s `src` read a path-backed Blob asynchronously, like `text()`.)

use core::ffi::c_void;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use super::util::*;
use crate::glue;

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

/// A file on disk as it was when its `File` was made — what every later read
/// is checked against (Chromium: "snapshot state").
#[derive(Debug, PartialEq, Eq)]
pub struct DiskFile {
    pub path: PathBuf,
    pub size: u64,
    /// `None` only on a filesystem that keeps no modification time.
    pub mtime: Option<SystemTime>,
}

/// Why a read failed — the two File API errors a read can end in, plus the
/// one that is really neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The file is gone.
    NotFound,
    /// It changed since the `File` was made, or cannot be opened or read.
    NotReadable,
    /// The buffer for the bytes could not be allocated. A READ reports it as
    /// `NotReadableError`, which is what Chromium's FileReaderLoader does
    /// when its ArrayBuffer cannot be made; a consumer with a better word
    /// for it says that instead (the serializer: DataCloneError, out of
    /// memory).
    OutOfMemory,
}

impl ReadError {
    pub fn name(self) -> &'static str {
        match self {
            ReadError::NotFound => "NotFoundError",
            ReadError::NotReadable | ReadError::OutOfMemory => "NotReadableError",
        }
    }

    /// Chromium's messages (`file_error::CreateDOMException`), verbatim.
    pub fn message(self) -> &'static str {
        match self {
            ReadError::NotFound => "A requested file or directory could not be found at the time an operation was processed.",
            ReadError::NotReadable | ReadError::OutOfMemory => {
                "The requested file could not be read, typically due to permission problems that have occurred after a reference to a file was acquired."
            }
        }
    }

    /// The DOMException a promise rejects with.
    ///
    /// # Safety
    /// `g` must be a live context, on its thread.
    pub unsafe fn to_js(self, g: *mut c_void) -> u64 {
        super::domexception::create(g, self.name(), self.message())
    }
}

pub type FileOpener =
    Arc<dyn Fn() -> std::io::Result<std::fs::File> + Send + Sync + std::panic::RefUnwindSafe>;

pub struct ScopedFile {
    pub snapshot: DiskFile,
    pub open: FileOpener,
}

impl std::fmt::Debug for ScopedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.snapshot.fmt(f)
    }
}

/// Where a Blob's bytes are.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Source {
    Memory(Arc<Vec<u8>>),
    Disk(Arc<DiskFile>),
    Scoped(Arc<ScopedFile>),
    Unreadable(ReadError),
}

/// What a `File` adds to a Blob.
#[derive(Clone, Debug, PartialEq)]
pub struct FileMeta {
    pub name: String,
    /// Milliseconds since the epoch, integral (`long long`).
    pub last_modified: f64,
    /// `webkitRelativePath`: `""` unless the File came from a directory pick.
    pub relative_path: String,
    /// Made by the host from a file on disk ([`super::file::create_file`]),
    /// not by script — what `getPathForFile` answers for.
    pub backed: bool,
}

/// A Blob instance's data. A `File` is the same host class with `file` set —
/// so every Blob method's brand check accepts a File, as the IDL inheritance
/// says it must.
pub struct BlobData {
    pub source: Source,
    pub offset: u64,
    pub len: u64,
    pub mime: String,
    pub file: Option<FileMeta>,
    /// In-memory bytes made in an isolate, counted against its byte budget.
    pub(crate) charge: Option<Arc<super::isolate::Charge>>,
}

impl BlobData {
    pub fn range(&self) -> Range {
        Range {
            source: self.source.clone(),
            offset: self.offset,
            len: self.len,
        }
    }
}

/// A source and a window onto it, with no JS anywhere: `Send`. What a read
/// thread, the blob URL store and the serializer's attachments carry.
#[derive(Clone, Debug)]
pub struct Range {
    pub source: Source,
    pub offset: u64,
    pub len: u64,
}

impl Range {
    /// The bytes, when they are already in memory (no read needed).
    pub fn in_memory(&self) -> Option<&[u8]> {
        match &self.source {
            Source::Memory(b) => {
                let (o, n) = (self.offset as usize, self.len as usize);
                b.get(o..o.checked_add(n)?)
            }
            _ => None,
        }
    }

    /// The bytes of a memory window, where they are (no copy); the failure
    /// of an Unreadable one. A Disk range is not in memory: read it.
    pub fn read_in_place(&self) -> Result<&[u8], ReadError> {
        match &self.source {
            Source::Unreadable(e) => Err(*e),
            _ => self.in_memory().ok_or(ReadError::NotReadable),
        }
    }

    /// Does the window fit inside its source? (The serializer's decode check.)
    pub fn fits(&self) -> bool {
        let Some(end) = self.offset.checked_add(self.len) else {
            return false;
        };
        match &self.source {
            Source::Memory(b) => end <= b.len() as u64,
            Source::Disk(f) => end <= f.size,
            Source::Scoped(f) => end <= f.snapshot.size,
            Source::Unreadable(_) => true,
        }
    }

    /// Reads the bytes on THIS thread: a copy of a memory window, or the
    /// snapshot check and the read of a file range.
    pub fn read(&self) -> Result<Vec<u8>, ReadError> {
        let mut out = Vec::new();
        self.read_into(&mut out)?;
        Ok(out)
    }

    /// [`Range::read`], appending to `out` (the serializer writes a stored
    /// File straight into its buffer, with no second copy). A buffer that
    /// cannot grow is [`ReadError::OutOfMemory`], never an abort; on any
    /// error `out` may hold part of the bytes.
    pub fn read_into(&self, out: &mut Vec<u8>) -> Result<(), ReadError> {
        match &self.source {
            Source::Memory(_) => {
                let b = self.in_memory().ok_or(ReadError::NotReadable)?;
                out.try_reserve_exact(b.len())
                    .map_err(|_| ReadError::OutOfMemory)?;
                out.extend_from_slice(b);
                Ok(())
            }
            Source::Disk(f) => {
                read_disk(f, std::fs::File::open(&f.path), self.offset, self.len, out)
            }
            Source::Scoped(f) => read_disk(&f.snapshot, (f.open)(), self.offset, self.len, out),
            Source::Unreadable(e) => Err(*e),
        }
    }

    /// Writes the bytes into `out` on THIS thread without holding them all
    /// in memory: a memory window in one write, a file range streamed in
    /// pieces under the same snapshot check [`Range::read`] makes. A host
    /// that copies a picked file somewhere (skathi's
    /// `FileSystemWritableFileStream.write(file)`, `<a download>`) uses it
    /// on its own worker, so a large file is neither read on the UI thread
    /// nor loaded whole. On any error `out` may hold part of the bytes.
    pub fn copy_into(&self, out: &mut dyn std::io::Write) -> Result<(), CopyError> {
        match &self.source {
            Source::Memory(_) => {
                let b = self
                    .in_memory()
                    .ok_or(CopyError::Read(ReadError::NotReadable))?;
                out.write_all(b).map_err(CopyError::Write)
            }
            Source::Disk(f) => {
                copy_disk(f, std::fs::File::open(&f.path), self.offset, self.len, out)
            }
            Source::Scoped(f) => copy_disk(&f.snapshot, (f.open)(), self.offset, self.len, out),
            Source::Unreadable(e) => Err(CopyError::Read(*e)),
        }
    }
}

/// Why [`Range::copy_into`] stopped: the source could not be read (the File
/// API's errors), or the destination refused the bytes (the caller's own
/// I/O error, untouched, so it can map a full disk to its own name).
#[derive(Debug)]
pub enum CopyError {
    Read(ReadError),
    Write(std::io::Error),
}

/// [`read_disk`]'s snapshot check, then the range in 64 KiB pieces. A file
/// that ends before the range does is `NotReadable`, as a short read is.
fn copy_disk(
    f: &DiskFile,
    opened: std::io::Result<std::fs::File>,
    offset: u64,
    len: u64,
    out: &mut dyn std::io::Write,
) -> Result<(), CopyError> {
    use std::io::{Read, Seek, SeekFrom};
    let read = |e: std::io::Error| CopyError::Read(io_error(e));
    let mut file = opened.map_err(read)?;
    let meta = file.metadata().map_err(read)?;
    if meta.is_dir() || meta.len() != f.size || meta.modified().ok() != f.mtime {
        return Err(CopyError::Read(ReadError::NotReadable));
    }
    if offset.checked_add(len).is_none_or(|end| end > f.size) {
        return Err(CopyError::Read(ReadError::NotReadable));
    }
    file.seek(SeekFrom::Start(offset)).map_err(read)?;
    let mut left = len;
    let mut buf = vec![0u8; 64 << 10];
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let n = file.read(&mut buf[..want]).map_err(read)?;
        if n == 0 {
            return Err(CopyError::Read(ReadError::NotReadable));
        }
        out.write_all(&buf[..n]).map_err(CopyError::Write)?;
        left -= n as u64;
    }
    Ok(())
}

fn io_error(e: std::io::Error) -> ReadError {
    match e.kind() {
        std::io::ErrorKind::NotFound => ReadError::NotFound,
        _ => ReadError::NotReadable,
    }
}

/// The snapshot check, then the read. The open shares read, write and delete
/// (std's default on Windows), so a reader never blocks the app that owns the
/// file.
fn read_disk(
    f: &DiskFile,
    opened: std::io::Result<std::fs::File>,
    offset: u64,
    len: u64,
    out: &mut Vec<u8>,
) -> Result<(), ReadError> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = opened.map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    if meta.is_dir() || meta.len() != f.size || meta.modified().ok() != f.mtime {
        return Err(ReadError::NotReadable);
    }
    if offset.checked_add(len).is_none_or(|end| end > f.size) {
        return Err(ReadError::NotReadable);
    }
    let len = usize::try_from(len).map_err(|_| ReadError::OutOfMemory)?;
    out.try_reserve_exact(len)
        .map_err(|_| ReadError::OutOfMemory)?;
    let at = out.len();
    file.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    file.take(len as u64).read_to_end(out).map_err(io_error)?;
    if out.len() - at != len {
        return Err(ReadError::NotReadable);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Read threads
// ---------------------------------------------------------------------------

/// Path-backed reads running at once. More than this QUEUE rather than fail:
/// a browser never refuses a read. (This is not fetch's cap: fetch allows 64
/// network requests and REJECTS past that.)
///
/// The pool is one per process. Eight reads that block for a long time, such
/// as a file on an offline network share or a OneDrive placeholder being
/// downloaded, therefore hold up every other path-backed read in every
/// context until one of them returns. Nothing is lost; the rest queue.
pub const MAX_READS_IN_FLIGHT: usize = 8;

type Job = Box<dyn FnOnce() + Send>;

struct Pool {
    jobs: VecDeque<Job>,
    running: usize,
    /// The most that ever ran at once (tests hold the cap to it).
    peak: usize,
}

fn pool() -> &'static Mutex<Pool> {
    static P: OnceLock<Mutex<Pool>> = OnceLock::new();
    P.get_or_init(|| {
        Mutex::new(Pool {
            jobs: VecDeque::new(),
            running: 0,
            peak: 0,
        })
    })
}

/// Runs one job. A job that panics loses its own result, never the thread:
/// otherwise each panic would retire a slot for good, and after eight of them
/// no path-backed read in the process would ever run again. (The read jobs
/// also catch their own panic, so their caller still gets an answer.)
fn run_job(job: Job) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
}

/// A read thread: runs jobs until the queue is empty, then leaves. The exit
/// decision and the decrement happen under the same lock a submitter takes,
/// so a job is never left behind by a thread that was on its way out.
fn worker(first: Arc<Mutex<Option<Job>>>) {
    if let Some(job) = first.lock().unwrap().take() {
        run_job(job);
    }
    loop {
        let job = {
            let mut p = pool().lock().unwrap();
            match p.jobs.pop_front() {
                Some(j) => j,
                None => {
                    p.running -= 1;
                    return;
                }
            }
        };
        run_job(job);
    }
}

fn submit(job: Job) {
    {
        let mut p = pool().lock().unwrap();
        if p.running >= MAX_READS_IN_FLIGHT {
            p.jobs.push_back(job);
            return; // a running thread takes it next
        }
        p.running += 1;
        p.peak = p.peak.max(p.running);
    }
    // The new thread's first job travels beside it rather than through the
    // queue, so that a failed spawn can take back exactly this job.
    let first = Arc::new(Mutex::new(Some(job)));
    let theirs = Arc::clone(&first);
    if std::thread::Builder::new()
        .name("redjs-blob-read".into())
        .spawn(move || worker(theirs))
        .is_err()
    {
        pool().lock().unwrap().running -= 1;
        // No thread to be had: run THIS job here, and only it. Other contexts'
        // reads stay queued for the threads that exist (a job is queued only
        // while all MAX_READS_IN_FLIGHT of them run). The result is still
        // delivered from the pump, so the caller still sees an asynchronous
        // read.
        let job = first.lock().unwrap().take();
        if let Some(job) = job {
            run_job(job);
        }
    }
}

#[cfg(test)]
pub(crate) fn peak_reads_in_flight() -> usize {
    pool().lock().unwrap().peak
}

/// The context key crosses to the read thread only to name the queue the
/// result goes back to — never dereferenced there (fetch's `Ctx`).
#[derive(Clone, Copy)]
struct Ctx(*mut c_void);
unsafe impl Send for Ctx {}

impl Ctx {
    fn ptr(self) -> *mut c_void {
        self.0
    }
}

/// What a read thread hands back to the JS thread.
pub type ReadDone = Box<dyn FnOnce(*mut c_void, Result<Vec<u8>, ReadError>) + Send>;

/// Reads `range` off the JS thread and runs `done` ON it, from the pump,
/// through the context's [inbox](Inbox): inside the pump's delivery budget,
/// so an awaited chain of reads does not wait a pump (a frame) per read.
///
/// A read can outlive its context, and the address can be handed to a new
/// one in the meantime; `done` carries values protected in the OLD heap, so
/// it is dropped unrun, and its bytes freed, once that context is gone.
pub(crate) fn read_async(g: *mut c_void, range: Range, done: ReadDone) {
    let ctx = Ctx(g);
    let inbox = inbox(g);
    if let Some(i) = &inbox {
        i.expect();
    }
    submit(Box::new(move || {
        // A read that panics is a failed read, and its caller still hears so.
        let r = std::panic::catch_unwind(|| range.read()).unwrap_or(Err(ReadError::NotReadable));
        match inbox {
            Some(i) => i.push(Box::new(move |g| done(g, r))),
            // A context that was never registered has no id to guard with:
            // the plain native queue, and only while it is still unregistered.
            None => crate::web::schedule_native(
                ctx.ptr(),
                0.0,
                Box::new(move |g| {
                    if crate::context::id_of(g).is_none() {
                        done(g, r);
                    }
                }),
            ),
        }
    }));
}

/// Runs `task` on the JS thread as a task of its own (never synchronously),
/// through the same inbox: in this pump's delivery phase if that has not run
/// yet, else in the next pump's. `getAsString`'s callback and an `<img>`
/// load of in-memory bytes go this way.
pub(crate) fn queue_task(g: *mut c_void, task: Task) {
    match inbox(g) {
        Some(i) => {
            i.expect();
            i.push(task);
        }
        None => crate::web::schedule_native(g, 0.0, task),
    }
}

// ---------------------------------------------------------------------------
// Delivery: back on the JS thread, inside the pump's budget
// ---------------------------------------------------------------------------
//
// A read's result goes into its context's inbox, and the read thread wakes
// the context (`web::wake`). The inbox is a PUMP SOURCE (`web::PumpSource`),
// the seam IndexedDB delivers through. While a read is outstanding the pump
// keeps delivering, and waits on the waker, within its one bounded budget.
// Measured by `awaited_path_backed_reads_do_not_cost_a_pump_each`: 200
// awaited slice reads took 201 pumps through `web::schedule_native`, which a
// pump drains only once, at its start.
//
// The price is IndexedDB's too: while a long read is in flight, each pump
// spends up to its budget waiting for it.

/// One task for the JS thread.
pub type Task = Box<dyn FnOnce(*mut c_void) + Send>;

/// A context's deliveries. Keyed by address in [`inboxes`], made with the
/// context's id, and retired at its teardown; a read thread holds its own
/// `Arc`, so a late result lands in a retired inbox and is dropped, never in
/// a newer context that took the address.
struct Inbox {
    id: crate::context::ContextId,
    /// Tasks promised and not yet run: reads in flight plus queued results.
    pending: AtomicUsize,
    /// Of those, the ones in `q`.
    queued: AtomicUsize,
    q: Mutex<VecDeque<Task>>,
    /// Set under `q`'s lock by [`retire`].
    gone: AtomicBool,
}

/// Every inbox's `pending`, summed: with nothing outstanding anywhere, the
/// pump source costs one atomic load.
static PENDING: AtomicUsize = AtomicUsize::new(0);

impl Inbox {
    /// One more task will come.
    fn expect(&self) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        PENDING.fetch_add(1, Ordering::AcqRel);
    }

    /// Hands a promised task over, from any thread. Dropped unrun when the
    /// context is gone.
    fn push(&self, task: Task) {
        let mut q = self.q.lock().unwrap();
        if self.gone.load(Ordering::Acquire) {
            drop(q);
            drop(task);
            return;
        }
        q.push_back(task);
        self.queued.fetch_add(1, Ordering::AcqRel);
        drop(q);
        crate::web::wake(self.id);
    }
}

fn inboxes() -> &'static Mutex<HashMap<usize, Arc<Inbox>>> {
    static I: OnceLock<Mutex<HashMap<usize, Arc<Inbox>>>> = OnceLock::new();
    I.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `g`'s inbox, made on first use; `None` for a context nobody registered.
fn inbox(g: *mut c_void) -> Option<Arc<Inbox>> {
    let id = crate::context::id_of(g)?;
    let (inbox, stale) = {
        let mut m = inboxes().lock().unwrap();
        match m.get(&(g as usize)) {
            Some(i) if i.id == id => return Some(Arc::clone(i)),
            _ => {
                let fresh = Arc::new(Inbox {
                    id,
                    pending: AtomicUsize::new(0),
                    queued: AtomicUsize::new(0),
                    q: Mutex::new(VecDeque::new()),
                    gone: AtomicBool::new(false),
                });
                (Arc::clone(&fresh), m.insert(g as usize, fresh))
            }
        }
    };
    if let Some(old) = stale {
        retire(&old);
    }
    Some(inbox)
}

fn lookup(g: *mut c_void) -> Option<Arc<Inbox>> {
    inboxes().lock().unwrap().get(&(g as usize)).cloned()
}

/// The context is gone: what is queued is dropped (and its bytes freed), and
/// what is still in flight will be dropped when it lands.
fn retire(i: &Inbox) {
    let dropped = {
        let mut q = i.q.lock().unwrap();
        i.gone.store(true, Ordering::Release);
        i.queued.store(0, Ordering::Release);
        PENDING.fetch_sub(i.pending.swap(0, Ordering::AcqRel), Ordering::AcqRel);
        std::mem::take(&mut *q)
    };
    drop(dropped);
}

unsafe fn src_inflight(g: *mut c_void) -> bool {
    PENDING.load(Ordering::Acquire) != 0
        && lookup(g).is_some_and(|i| i.pending.load(Ordering::Acquire) != 0)
}

unsafe fn src_ready(g: *mut c_void) -> bool {
    PENDING.load(Ordering::Acquire) != 0
        && lookup(g).is_some_and(|i| i.queued.load(Ordering::Acquire) != 0)
}

/// Runs what is queued, one task each with a checkpoint after it, within the
/// pump's budget (0 = only what was queued when it started).
unsafe fn src_drain(g: *mut c_void) -> usize {
    if PENDING.load(Ordering::Acquire) == 0 {
        return 0;
    }
    let Some(inbox) = lookup(g) else { return 0 };
    if inbox.queued.load(Ordering::Acquire) == 0 {
        return 0;
    }
    if crate::context::id_of(g) != Some(inbox.id) {
        retire(&inbox);
        return 0;
    }
    // Microtasks left by earlier tasks run before this one: HTML's order.
    crate::web::checkpoint(g);
    let budget_us = crate::web::pump_budget_us();
    let cap = if budget_us == 0 {
        inbox.queued.load(Ordering::Acquire)
    } else {
        usize::MAX
    };
    let start = std::time::Instant::now();
    let mut n = 0usize;
    while n < cap {
        let Some(task) = inbox.q.lock().unwrap().pop_front() else {
            break;
        };
        inbox.queued.fetch_sub(1, Ordering::AcqRel);
        inbox.pending.fetch_sub(1, Ordering::AcqRel);
        PENDING.fetch_sub(1, Ordering::AcqRel);
        task(g);
        crate::web::checkpoint(g);
        n += 1;
        if budget_us != 0 && start.elapsed() >= std::time::Duration::from_micros(budget_us as u64) {
            break;
        }
    }
    n
}

// ---------------------------------------------------------------------------
// Advisories — one-shot, on stderr, kept for tests
// ---------------------------------------------------------------------------

/// Above this, a synchronous read of a path-backed Blob says so (A-F2).
pub const SYNC_READ_ADVISORY_BYTES: u64 = 16 << 20;

fn advised() -> &'static Mutex<(HashSet<String>, Vec<String>)> {
    static A: OnceLock<Mutex<(HashSet<String>, Vec<String>)>> = OnceLock::new();
    A.get_or_init(|| Mutex::new((HashSet::new(), Vec::new())))
}

/// Says `msg` once per `key`, for the process.
pub(crate) fn advise(key: &str, msg: String) {
    let mut a = advised().lock().unwrap();
    if !a.0.insert(key.to_string()) {
        return;
    }
    eprintln!("[redjs] {msg}");
    a.1.push(msg);
}

/// Every File-layer advisory said so far, in order.
pub fn advisories() -> Vec<String> {
    advised().lock().unwrap().1.clone()
}

pub(crate) fn advise_sync_read(consumer: &str, bytes: u64) {
    advise(
        &format!("A-F2:{consumer}"),
        format!(
            "File (A-F2): a {} MiB File was read synchronously by {consumer} on the UI thread; \
             use file.stream() / a chunked upload (file.slice()) instead.",
            bytes >> 20
        ),
    );
}

/// A synchronous consumer's read failed: the message its error carries, and
/// — once per consumer — why it surfaced HERE. A browser reads a File body
/// when the request is sent and fails the fetch (or the body read) then; this
/// runtime reads it when the body is taken (A-F2), so the same failure comes
/// out of the constructor or the call that took it.
pub(crate) fn sync_read_failed(consumer: &str, e: ReadError) -> String {
    advise(
        &format!("A-F2-fail:{consumer}"),
        format!(
            "File (A-F2): {consumer} read a File synchronously and it failed ({}); in a browser the same \
             failure surfaces later, when the body is actually read.",
            e.name()
        ),
    );
    format!("{}: {}", e.name(), e.message())
}

// ---------------------------------------------------------------------------
// Per-context ReadableStream constructor, captured before user code can replace it.
// ---------------------------------------------------------------------------

fn stream_constructors() -> &'static Mutex<HashMap<usize, u64>> {
    static R: OnceLock<Mutex<HashMap<usize, u64>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The values here were protected in a heap that no longer exists. The
/// context's inbox is retired too: a read that finishes later drops its
/// result instead of parking it (and its bytes) where nothing will run it.
pub(crate) fn forget(gone: crate::context::Gone) {
    stream_constructors().lock().unwrap().remove(&gone.key);
    let inbox = inboxes().lock().unwrap().remove(&gone.key);
    if let Some(i) = inbox {
        retire(&i);
    }
}

#[cfg(test)]
pub(crate) fn has_inbox_work(g: *mut c_void) -> bool {
    lookup(g).is_some_and(|i| {
        i.pending.load(Ordering::Acquire) != 0 || i.queued.load(Ordering::Acquire) != 0
    })
}

// ---------------------------------------------------------------------------
// Constructing: BlobParts and BlobPropertyBag
// ---------------------------------------------------------------------------

/// One converted `BlobPart`.
pub(crate) enum Part {
    Blob(Range),
    Bytes(Vec<u8>),
    Text(String),
}

/// An object in WebIDL's sense (not a primitive that happens to be a cell:
/// strings, symbols and BigInts are cells too).
pub(crate) unsafe fn is_object(g: *mut c_void, v: u64) -> bool {
    is_cell(v) && !matches!(glue::rjs_kind(g, v), 5..=7)
}

/// WebIDL `sequence<BlobPart>`, through the iteration protocol (so a Set or a
/// generator works and an array-like without `@@iterator` does not, as in a
/// browser): each element a Blob (shared, never read here), a BufferSource
/// (copied now — it is mutable) or a USVString. Elements are converted as
/// they come, so no JS value is held where the collector cannot see it.
/// What converted parts hold against an isolate's byte budget.
#[derive(Default)]
pub(crate) struct Held {
    _copies: Option<Arc<super::isolate::Charge>>,
    /// The charge of the last Blob part, which a single shared part keeps.
    shared: Option<Arc<super::isolate::Charge>>,
}

pub(crate) unsafe fn convert_parts(
    g: *mut c_void,
    parts: u64,
    who: &str,
) -> Result<(Vec<Part>, Held), ()> {
    let st = with_state(g, |s| *s);
    let mut out = Vec::new();
    let copies = super::isolate::charge(g);
    let mut shared = None;
    if parts == UNDEF {
        return Ok((
            out,
            Held {
                _copies: copies,
                shared,
            },
        ));
    }
    let fits = |bytes: usize| {
        if copies.as_ref().is_none_or(|c| c.grow(bytes)) {
            return true;
        }
        throw_error(g, 2, super::isolate::OVER_BUDGET);
        false
    };
    let not_a_sequence = || {
        throw_type_error(g, &format!("Failed to construct '{who}': The provided value cannot be converted to a sequence."));
    };
    if !is_object(g, parts) {
        not_a_sequence();
        return Err(());
    }
    let a = glue::rjs_atom_iterator(g);
    let mut method = UNDEF;
    let rc = glue::rjs_get(g, parts, a, &mut method);
    glue::rjs_atom_free(g, a);
    if rc != 0 {
        glue::rjs_throw(g, method);
        return Err(());
    }
    if glue::rjs_kind(g, method) != 9 {
        not_a_sequence();
        return Err(());
    }
    let iter = call(g, method, parts, &[]).map_err(|e| glue::rjs_throw(g, e))?;
    if !is_object(g, iter) {
        throw_type_error(g, "Result of the Symbol.iterator method is not an object");
        return Err(());
    }
    let next = try_get(g, iter, "next")?;
    loop {
        let r = call(g, next, iter, &[]).map_err(|e| glue::rjs_throw(g, e))?;
        if !is_object(g, r) {
            throw_type_error(g, "Iterator result is not an object");
            return Err(());
        }
        if glue::rjs_to_boolean(g, try_get(g, r, "done")?) != 0 {
            break;
        }
        let p = try_get(g, r, "value")?;
        if let Some(b) = host_data::<BlobData>(g, st.blob_class, p) {
            shared = b.charge.clone();
            out.push(Part::Blob(b.range()));
        } else if let Some(b) = bufferish(g, p) {
            if !fits(b.len()) {
                return Err(());
            }
            out.push(Part::Bytes(b.to_vec()));
        } else {
            let s = to_js_string(g, p)?;
            let text = read_string(g, s).unwrap_or_default();
            if !fits(text.len()) {
                return Err(());
            }
            out.push(Part::Text(text));
        }
    }
    Ok((
        out,
        Held {
            _copies: copies,
            shared,
        },
    ))
}

/// [`assemble`], with the joined bytes reserved against the isolate's budget before they are
/// made. A single shared part keeps the charge it already has.
pub(crate) unsafe fn assemble_charged(
    g: *mut c_void,
    (parts, held): (Vec<Part>, Held),
    native: bool,
    consumer: &str,
) -> Result<(Range, Option<Arc<super::isolate::Charge>>), ()> {
    if parts.len() == 1 && matches!(parts[0], Part::Blob(_)) {
        return Ok((assemble(parts, false, consumer), held.shared));
    }
    let parts: Vec<Part> = parts
        .into_iter()
        .map(|p| match p {
            Part::Text(s) if native => Part::Text(native_line_endings(&s)),
            p => p,
        })
        .collect();
    if let [Part::Bytes(_) | Part::Text(_)] = &parts[..] {
        let bytes = match parts.into_iter().next() {
            Some(Part::Bytes(b)) => b,
            Some(Part::Text(s)) => s.into_bytes(),
            _ => unreachable!(),
        };
        let charge = held._copies;
        if charge
            .as_ref()
            .is_some_and(|c| c.resize(bytes.len()).is_err())
        {
            throw_error(g, 2, super::isolate::OVER_BUDGET);
            return Err(());
        }
        let len = bytes.len() as u64;
        let source = Source::Memory(Arc::new(bytes));
        return Ok((
            Range {
                source,
                offset: 0,
                len,
            },
            charge,
        ));
    }
    let total: u64 = parts
        .iter()
        .map(|p| match p {
            Part::Blob(r) => r.len,
            Part::Bytes(b) => b.len() as u64,
            Part::Text(s) => s.len() as u64,
        })
        .sum();
    let Ok(charge) = super::isolate::charged(g, total as usize) else {
        throw_error(g, 2, super::isolate::OVER_BUDGET);
        return Err(());
    };
    let range = assemble(parts, false, consumer);
    drop(held);
    if let Some(c) = &charge {
        c.shrink(total as usize - made_bytes(&range));
    }
    Ok((range, charge))
}

/// `BlobPropertyBag`, members in WebIDL order (`endings`, then `type`):
/// `(type, endings == "native")`. A `type` outside U+0020–U+007E is `""`,
/// otherwise lowercased.
pub(crate) unsafe fn convert_bag(
    g: *mut c_void,
    options: u64,
    who: &str,
) -> Result<(String, bool), ()> {
    let mut mime = String::new();
    let mut native = false;
    if options == UNDEF || options == NULL {
        return Ok((mime, native));
    }
    if !is_object(g, options) {
        let bag = if who == "File" {
            "FilePropertyBag"
        } else {
            "BlobPropertyBag"
        };
        throw_type_error(
            g,
            &format!("Failed to construct '{who}': The provided value is not of type '{bag}'."),
        );
        return Err(());
    }
    let e = try_get(g, options, "endings")?;
    if e != UNDEF {
        let e = to_js_string(g, e)?;
        let s = read_string(g, e).unwrap_or_default();
        match s.as_str() {
            "transparent" => {}
            "native" => native = true,
            _ => {
                throw_type_error(
                    g,
                    &format!("Failed to construct '{who}': Failed to read the 'endings' property from 'BlobPropertyBag': The provided value '{s}' is not a valid enum value of type EndingType."),
                );
                return Err(());
            }
        }
    }
    let t = try_get(g, options, "type")?;
    if t != UNDEF {
        let Ok(s) = to_js_string(g, t) else {
            return Err(());
        };
        let s = read_string(g, s).unwrap_or_default();
        if s.chars().all(|c| ('\u{20}'..='\u{7e}').contains(&c)) {
            mime = s.to_ascii_lowercase();
        }
    }
    Ok((mime, native))
}

/// File API "convert line endings to native": every CR, LF and CRLF becomes
/// the platform's line break.
fn native_line_endings(s: &str) -> String {
    let nl = if cfg!(windows) { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\r' => {
                if it.peek() == Some(&'\n') {
                    it.next();
                }
                out.push_str(nl);
            }
            '\n' => out.push_str(nl),
            c => out.push(c),
        }
    }
    out
}

/// The parts, joined. One Blob part is SHARED (`new File([file], "renamed")`,
/// `new Blob([file], { type })` stay path-backed and lazy); anything else is
/// assembled in memory, reading path-backed parts now — and a part that can
/// no longer be read makes the whole Blob [`Source::Unreadable`], with the
/// size it would have had.
pub(crate) fn assemble(parts: Vec<Part>, native: bool, consumer: &str) -> Range {
    if parts.len() == 1 && matches!(parts[0], Part::Blob(_)) {
        let Some(Part::Blob(r)) = parts.into_iter().next() else {
            unreachable!()
        };
        return r;
    }
    let parts: Vec<Part> = parts
        .into_iter()
        .map(|p| match p {
            Part::Text(s) if native => Part::Text(native_line_endings(&s)),
            p => p,
        })
        .collect();
    let total: u64 = parts
        .iter()
        .map(|p| match p {
            Part::Blob(r) => r.len,
            Part::Bytes(b) => b.len() as u64,
            Part::Text(s) => s.len() as u64,
        })
        .sum();
    let disk: u64 = parts
        .iter()
        .map(|p| match p {
            Part::Blob(r) if matches!(r.source, Source::Disk(_) | Source::Scoped(_)) => r.len,
            _ => 0,
        })
        .sum();
    if disk > SYNC_READ_ADVISORY_BYTES {
        advise_sync_read(consumer, disk);
    }
    let mut bytes: Vec<u8> = Vec::new();
    if bytes.try_reserve_exact(total as usize).is_err() {
        return Range {
            source: Source::Unreadable(ReadError::NotReadable),
            offset: 0,
            len: total,
        };
    }
    for p in parts {
        match p {
            Part::Blob(r) => match r.in_memory() {
                Some(b) => bytes.extend_from_slice(b),
                None => match r.read() {
                    Ok(b) => bytes.extend_from_slice(&b),
                    // `size` is the sum of the parts whether or not they can
                    // still be read; only the reads fail.
                    Err(e) => {
                        return Range {
                            source: Source::Unreadable(e),
                            offset: 0,
                            len: total,
                        }
                    }
                },
            },
            Part::Bytes(b) => bytes.extend_from_slice(&b),
            Part::Text(s) => bytes.extend_from_slice(s.as_bytes()),
        }
    }
    let len = bytes.len() as u64;
    Range {
        source: Source::Memory(Arc::new(bytes)),
        offset: 0,
        len,
    }
}

// ---------------------------------------------------------------------------
// The class
// ---------------------------------------------------------------------------

unsafe fn this_blob<'a>(g: *mut c_void, cf: *mut c_void) -> Option<&'a mut BlobData> {
    let st = with_state(g, |s| *s);
    host_data::<BlobData>(g, st.blob_class, cf_this(cf))
}

/// A memory Blob over `bytes` (fetch/Response internals, IndexedDB reads).
pub unsafe fn create(g: *mut c_void, proto: u64, bytes: Vec<u8>, mime: String) -> u64 {
    match try_create(g, proto, bytes, mime) {
        Ok(blob) => blob,
        Err(error) => {
            glue::rjs_throw(g, error);
            UNDEF
        }
    }
}

/// [`create`], with the RangeError of an isolate over its byte budget returned, not thrown.
pub(crate) unsafe fn try_create(
    g: *mut c_void,
    proto: u64,
    bytes: Vec<u8>,
    mime: String,
) -> Result<u64, u64> {
    let st = with_state(g, |s| *s);
    let proto = if is_cell(proto) { proto } else { st.blob.proto };
    let len = bytes.len() as u64;
    let Ok(charge) = super::isolate::charged(g, bytes.len()) else {
        return Err(error_value(g, 2, super::isolate::OVER_BUDGET));
    };
    Ok(host_create(
        g,
        st.blob_class,
        proto,
        BlobData {
            source: Source::Memory(Arc::new(bytes)),
            offset: 0,
            len,
            mime,
            file: None,
            charge,
        },
    ))
}

#[crate::host_fn]
unsafe fn construct(g: *mut c_void, cf: *mut c_void) -> u64 {
    let st = with_state(g, |s| *s);
    let Ok(parts) = convert_parts(g, cf_arg(cf, 0), "Blob") else {
        return UNDEF;
    };
    let Ok((mime, native)) = convert_bag(g, cf_arg(cf, 1), "Blob") else {
        return UNDEF;
    };
    let Ok((range, charge)) = assemble_charged(g, parts, native, "the Blob constructor") else {
        return UNDEF;
    };
    let proto = {
        let nt = cf_new_target(cf);
        let p = if is_cell(nt) {
            get(g, nt, "prototype")
        } else {
            UNDEF
        };
        if is_cell(p) {
            p
        } else {
            st.blob.proto
        }
    };
    host_create(
        g,
        st.blob_class,
        proto,
        BlobData {
            source: range.source,
            offset: range.offset,
            len: range.len,
            mime,
            file: None,
            charge,
        },
    )
}

/// What [`assemble`] put in memory; a Blob over a file holds none of its bytes.
pub(crate) fn made_bytes(range: &Range) -> usize {
    match &range.source {
        Source::Memory(bytes) => bytes.len(),
        _ => 0,
    }
}

#[crate::host_fn]
unsafe fn get_size(g: *mut c_void, cf: *mut c_void) -> u64 {
    match this_blob(g, cf) {
        Some(b) => enc_f64(b.len as f64),
        None => throw_type_error(g, "Blob.prototype.size called on a non-Blob"),
    }
}

#[crate::host_fn]
unsafe fn get_type(g: *mut c_void, cf: *mut c_void) -> u64 {
    match this_blob(g, cf) {
        Some(b) => {
            let mime = b.mime.clone();
            js_string(g, &mime)
        }
        None => throw_type_error(g, "Blob.prototype.type called on a non-Blob"),
    }
}

#[derive(Clone, Copy)]
enum As {
    ArrayBuffer,
    Bytes,
    Text,
}

/// The bytes as the JS value a read resolves with; `Err` is the exception.
unsafe fn convert(g: *mut c_void, as_: As, bytes: &[u8]) -> Result<u64, u64> {
    match as_ {
        As::Text => {
            // "UTF-8 decode": a leading BOM goes, bad sequences become U+FFFD
            // (Rust's lossy decode substitutes maximal subparts, as WHATWG's).
            let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
            let s = String::from_utf8_lossy(body);
            Ok(js_string(g, &s))
        }
        As::ArrayBuffer | As::Bytes => {
            let u8v = make_u8(g, bytes);
            if !is_cell(u8v) {
                let m: Vec<u16> = "Array buffer allocation failed".encode_utf16().collect();
                let mut err = UNDEF;
                glue::rjs_error_create(g, 2, m.as_ptr(), m.len(), &mut err);
                return Err(err);
            }
            Ok(if matches!(as_, As::Bytes) {
                u8v
            } else {
                get(g, u8v, "buffer")
            })
        }
    }
}

/// Protected promise capabilities, carried to the read thread and back.
struct Settle {
    resolve: u64,
    reject: u64,
}
unsafe impl Send for Settle {}

impl Settle {
    unsafe fn finish(self, g: *mut c_void, r: Result<u64, u64>) {
        let _ = match r {
            Ok(v) => call(g, self.resolve, UNDEF, &[v]),
            Err(e) => call(g, self.reject, UNDEF, &[e]),
        };
        crate::ffi::redjs_unprotect(g, self.resolve);
        crate::ffi::redjs_unprotect(g, self.reject);
    }
}

/// A promise for `range` read as `as_`: settled now for memory, from the pump
/// for a path-backed range.
unsafe fn read_promise(g: *mut c_void, range: Range, as_: As) -> u64 {
    if let Some(bytes) = range.in_memory() {
        return match convert(g, as_, bytes) {
            Ok(v) => resolved_promise(g, v),
            Err(e) => super::domexception::rejected_with(g, e),
        };
    }
    if let Source::Unreadable(e) = range.source {
        return super::domexception::rejected(g, e.name(), e.message());
    }
    let (mut res, mut rej, mut p) = (0u64, 0u64, 0u64);
    if crate::ffi::redjs_promise_create(g, &mut res, &mut rej, &mut p) != 0 {
        return UNDEF;
    }
    crate::ffi::redjs_protect(g, res);
    crate::ffi::redjs_protect(g, rej);
    let settle = Settle {
        resolve: res,
        reject: rej,
    };
    read_async(
        g,
        range,
        Box::new(move |g, r| unsafe {
            let v = match r {
                Ok(bytes) => convert(g, as_, &bytes),
                Err(e) => Err(e.to_js(g)),
            };
            settle.finish(g, v);
        }),
    );
    p
}

unsafe fn read_method(g: *mut c_void, cf: *mut c_void, as_: As, name: &str) -> u64 {
    match this_blob(g, cf) {
        Some(b) => {
            let r = b.range();
            read_promise(g, r, as_)
        }
        None => rejected_promise(g, 1, &format!("Blob.prototype.{name} called on a non-Blob")),
    }
}

#[crate::host_fn]
unsafe fn array_buffer(g: *mut c_void, cf: *mut c_void) -> u64 {
    read_method(g, cf, As::ArrayBuffer, "arrayBuffer")
}

#[crate::host_fn]
unsafe fn bytes_fn(g: *mut c_void, cf: *mut c_void) -> u64 {
    read_method(g, cf, As::Bytes, "bytes")
}

#[crate::host_fn]
unsafe fn text(g: *mut c_void, cf: *mut c_void) -> u64 {
    read_method(g, cf, As::Text, "text")
}

/// `slice(start, end, contentType)`: a window onto the same source — never a
/// read, whichever source it is.
#[crate::host_fn]
unsafe fn slice(g: *mut c_void, cf: *mut c_void) -> u64 {
    let st = with_state(g, |s| *s);
    let Some(b) = this_blob(g, cf) else {
        return throw_type_error(g, "Blob.prototype.slice called on a non-Blob");
    };
    let size = b.len as f64;
    // `[Clamp] long long`: NaN is 0, the rest is clamped and rounded half to
    // even (WebIDL), then made relative to the size (File API slice steps).
    // The conversions run script (`valueOf`), and what that throws propagates.
    let rel = |v: u64, def: f64| -> Result<f64, ()> {
        if v == UNDEF {
            return Ok(def);
        }
        let d = to_number(g, v)?;
        let d = if d.is_nan() {
            0.0
        } else {
            d.clamp(-9.223_372_036_854_776e18, 9.223_372_036_854_776e18)
                .round_ties_even()
        };
        Ok(if d < 0.0 {
            (size + d).max(0.0)
        } else {
            d.min(size)
        })
    };
    let Ok(start) = rel(cf_arg(cf, 0), 0.0) else {
        return UNDEF;
    };
    let Ok(end) = rel(cf_arg(cf, 1), size) else {
        return UNDEF;
    };
    let span = (end - start).max(0.0) as u64;
    let ct = cf_arg(cf, 2);
    let mime = if ct == UNDEF {
        String::new()
    } else {
        let Ok(ct) = to_js_string(g, ct) else {
            return UNDEF;
        };
        let s = read_string(g, ct).unwrap_or_default();
        if s.chars().all(|c| ('\u{20}'..='\u{7e}').contains(&c)) {
            s.to_ascii_lowercase()
        } else {
            String::new()
        }
    };
    let Some(b) = this_blob(g, cf) else {
        return throw_type_error(g, "Blob.prototype.slice called on a non-Blob");
    };
    // A slice of a File is a Blob (no name): the IDL returns `Blob`.
    let data = BlobData {
        source: b.source.clone(),
        offset: b.offset + start as u64,
        len: span,
        mime,
        file: None,
        charge: b.charge.clone(),
    };
    host_create(g, st.blob_class, st.blob.proto, data)
}

const STREAM_CHUNK: u64 = 64 << 10;
const STREAM_DISK_BLOCK: u64 = 1 << 20;

struct StreamSource {
    // Unread bytes of the Blob's original range. None means cancelled or closed.
    remaining: Option<Range>,
    // At most one disk read per reader. Keep the last block only while serving its chunks.
    buffered: Option<Range>,
    // The Blob's charge, held while the stream can still reach its bytes.
    charge: Option<Arc<super::isolate::Charge>>,
    // The charge for `buffered`.
    block: Option<Arc<super::isolate::Charge>>,
}

fn stream_source_class() -> crate::capi::JSClassRef {
    static CLASS: OnceLock<usize> = OnceLock::new();
    *CLASS.get_or_init(|| unsafe { make_host_class::<StreamSource>("BlobStreamSource") as usize })
        as crate::capi::JSClassRef
}

unsafe fn controller_method(
    g: *mut c_void,
    controller: u64,
    name: &str,
    args: &[u64],
) -> Result<u64, u64> {
    let mut method = UNDEF;
    if glue::rjs_get(g, controller, key(g, name), &mut method) != 0 {
        return Err(method);
    }
    call(g, method, controller, args)
}

unsafe fn deliver_chunk(g: *mut c_void, source: u64, controller: u64) -> Result<u64, u64> {
    let state = host_data::<StreamSource>(g, stream_source_class(), source).unwrap();
    let Some(remaining) = &mut state.remaining else {
        return Ok(UNDEF);
    }; // cancelled during the read
    let range = state.buffered.as_mut().unwrap_or(remaining);
    if range.len != 0 {
        let mut chunk = range.clone();
        chunk.len = chunk.len.min(STREAM_CHUNK);
        range.offset += chunk.len;
        range.len -= chunk.len;
        if range.len == 0 {
            state.buffered = None;
            state.block = None;
        }
        let last = state.buffered.is_none() && state.remaining.as_ref().unwrap().len == 0;
        if last {
            state.remaining = None;
            state.charge = None;
        }
        let bytes = chunk.read_in_place().map_err(|e| e.to_js(g))?;
        let value = convert(g, As::Bytes, bytes)?;
        controller_method(g, controller, "enqueue", &[value])?;
        if !last {
            return Ok(UNDEF);
        }
    } else {
        state.remaining = None;
        state.charge = None;
    }
    controller_method(g, controller, "close", &[])?;
    Ok(UNDEF)
}

#[crate::host_fn]
unsafe fn finish_pull(g: *mut c_void, cf: *mut c_void) -> u64 {
    let job = crate::api::HostArgs::new(cf).callee().0;
    let source = get(g, job, "source");
    let controller = get(g, job, "controller");
    let (settle, value) = match deliver_chunk(g, source, controller) {
        Ok(v) => (get(g, job, "resolve"), v),
        Err(e) => (get(g, job, "reject"), e),
    };
    let _ = call(g, settle, UNDEF, &[value]);
    UNDEF
}

#[crate::host_fn]
unsafe fn stream_pull(g: *mut c_void, cf: *mut c_void) -> u64 {
    let source = cf_this(cf);
    let controller = cf_arg(cf, 0);
    let Some(cursor) = host_data::<StreamSource>(g, stream_source_class(), source) else {
        return throw_type_error(g, "Illegal invocation of Blob stream pull");
    };
    let Some(mut range) = cursor.remaining.clone() else {
        return resolved_promise(g, UNDEF);
    };
    if range.len == 0 || cursor.buffered.is_some() {
        return match deliver_chunk(g, source, controller) {
            Ok(v) => resolved_promise(g, v),
            Err(e) => super::domexception::rejected_with(g, e),
        };
    }

    let (mut resolve, mut reject, mut promise) = (UNDEF, UNDEF, UNDEF);
    if crate::ffi::redjs_promise_create(g, &mut resolve, &mut reject, &mut promise) != 0 {
        return UNDEF;
    }
    // The job is internal to the microtask queue. Its own properties keep the JS
    // objects alive through the asynchronous read and the subsequent checkpoint.
    let job = make_fn(g, "", 0, finish_pull);
    define_many(
        g,
        job,
        &["source", "controller", "resolve", "reject"],
        &[source, controller, resolve, reject],
        0,
    );
    if matches!(range.source, Source::Disk(_) | Source::Scoped(_)) {
        range.len = range.len.min(STREAM_DISK_BLOCK);
        let Ok(block) = super::isolate::charged(g, range.len as usize) else {
            let error = error_value(g, 2, super::isolate::OVER_BUDGET);
            let _ = call(g, reject, UNDEF, &[error]);
            return promise;
        };
        cursor.block = block;
        crate::ffi::redjs_protect(g, job);
        read_async(
            g,
            range,
            Box::new(move |g, result| unsafe {
                let source = get(g, job, "source");
                let cursor = host_data::<StreamSource>(g, stream_source_class(), source).unwrap();
                if let Some(remaining) = &mut cursor.remaining {
                    match result {
                        Ok(bytes) => {
                            let len = bytes.len() as u64;
                            remaining.offset += len;
                            remaining.len -= len;
                            cursor.buffered = Some(Range {
                                offset: 0,
                                len,
                                source: Source::Memory(Arc::new(bytes)),
                            });
                        }
                        Err(e) => {
                            remaining.source = Source::Unreadable(e);
                            cursor.block = None;
                        }
                    }
                }
                glue::rjs_queue_microtask(g, job);
                crate::ffi::redjs_unprotect(g, job);
            }),
        );
    } else {
        // Awaiting a memory read still yields once before delivering the chunk.
        glue::rjs_queue_microtask(g, job);
    }
    promise
}

#[crate::host_fn]
unsafe fn stream_cancel(g: *mut c_void, cf: *mut c_void) -> u64 {
    if let Some(cursor) = host_data::<StreamSource>(g, stream_source_class(), cf_this(cf)) {
        cursor.remaining = None;
        cursor.buffered = None;
        cursor.charge = None;
        cursor.block = None;
    }
    UNDEF
}

/// A pull-driven stream of at most 64 KiB per chunk. A path-backed Blob reads
/// one bounded block off the JS thread only once the previous block is exhausted.
#[crate::host_fn]
unsafe fn stream(g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(b) = this_blob(g, cf) else {
        return throw_type_error(g, "Blob.prototype.stream called on a non-Blob");
    };
    let range = b.range();
    let ctor = stream_constructors()
        .lock()
        .unwrap()
        .get(&(g as usize))
        .copied();
    let Some(ctor) = ctor else {
        return throw_type_error(
            g,
            "Blob.prototype.stream: this context has no ReadableStream",
        );
    };
    let source = host_create(
        g,
        stream_source_class(),
        UNDEF,
        StreamSource {
            remaining: Some(range),
            buffered: None,
            charge: b.charge.clone(),
            block: None,
        },
    );
    define(g, source, "pull", make_fn(g, "pull", 1, stream_pull), 0);
    define(
        g,
        source,
        "cancel",
        make_fn(g, "cancel", 0, stream_cancel),
        0,
    );
    let strategy = new_object(g, UNDEF);
    define(g, strategy, "highWaterMark", enc_i32(0), 0);
    let args = [source, strategy];
    let mut stream = UNDEF;
    if glue::rjs_construct(g, ctor, args.as_ptr(), 2, &mut stream) != 0 {
        glue::rjs_throw(g, stream);
        return UNDEF;
    }
    stream
}

pub unsafe fn install(g: *mut c_void) -> (crate::capi::JSClassRef, Class) {
    let cls = context_host_class::<BlobData>(g, "Blob");
    let class = define_class(
        g,
        &ClassSpec {
            name: "Blob",
            arity: 0,
            construct: Some(construct),
            parent_proto: 0,
            methods: &[
                ("arrayBuffer", 0, array_buffer),
                ("bytes", 0, bytes_fn),
                ("text", 0, text),
                ("slice", 0, slice),
                ("stream", 0, stream),
            ],
            getters: &[("size", get_size), ("type", get_type)],
            accessors: &[],
        },
    );
    crate::web::register_pump_source(crate::web::PumpSource {
        inflight: src_inflight,
        ready: src_ready,
        drain: src_drain,
    });
    (cls, class)
}

/// Capture the realm's ReadableStream after its installation and before user code.
pub(crate) unsafe fn install_stream(g: *mut c_void) {
    let ctor = get(g, glue::rjs_global(g), "ReadableStream");
    if is_cell(ctor) {
        crate::ffi::redjs_protect(g, ctor);
        stream_constructors()
            .lock()
            .unwrap()
            .insert(g as usize, ctor);
    }
}

/// The Blob (or File) behind `v`, if it is one.
pub(crate) unsafe fn data_of<'a>(g: *mut c_void, v: u64) -> Option<&'a BlobData> {
    let st = with_state(g, |s| *s);
    host_data::<BlobData>(g, st.blob_class, v).map(|b| &*b)
}

/// A Blob (or File, when `data.file` is set) over existing data — shared, not
/// copied (the serializer's attachments land here).
pub(crate) unsafe fn from_data(g: *mut c_void, data: BlobData) -> u64 {
    let st = with_state(g, |s| *s);
    host_create(g, st.blob_class, st.blob.proto, data)
}

/// The bytes of a Blob value, read NOW on this thread, for a consumer that
/// cannot wait (see the module docs). `None` = not a Blob. A path-backed
/// range past 16 MiB says so once per `consumer` (A-F2).
pub unsafe fn bytes_of(
    g: *mut c_void,
    v: u64,
    consumer: &str,
) -> Option<Result<Vec<u8>, ReadError>> {
    let st = with_state(g, |s| *s);
    let b = host_data::<BlobData>(g, st.blob_class, v)?;
    let r = b.range();
    if matches!(r.source, Source::Disk(_) | Source::Scoped(_)) && r.len > SYNC_READ_ADVISORY_BYTES {
        advise_sync_read(consumer, r.len);
    }
    Some(r.read())
}

/// The source and window of a Blob (or File) value, with nothing read: for a
/// host consumer that does the I/O itself, off this thread. The [`Range`] is
/// `Send`; [`Range::copy_into`] and [`Range::read`] apply the snapshot rule
/// to a path-backed one. `None` = not a Blob.
///
/// # Safety
/// `g` must be a live context with the web API installed, on its thread.
pub unsafe fn range_of(g: *mut c_void, v: u64) -> Option<Range> {
    let st = with_state(g, |s| *s);
    host_data::<BlobData>(g, st.blob_class, v).map(|b| b.range())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_streams_a_file_range_under_the_snapshot_rule() {
        let dir = std::env::temp_dir().join(format!("redjs-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("copy.bin");
        // Larger than one 64 KiB piece, so the loop runs more than once.
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&p, &bytes).unwrap();
        let m = std::fs::metadata(&p).unwrap();
        let disk = Arc::new(DiskFile {
            path: p.clone(),
            size: m.len(),
            mtime: m.modified().ok(),
        });
        let r = Range {
            source: Source::Disk(disk.clone()),
            offset: 70_000,
            len: 100_000,
        };
        let mut out = Vec::new();
        r.copy_into(&mut out).unwrap();
        assert_eq!(out, &bytes[70_000..170_000]);
        let mem = Range {
            source: Source::Memory(Arc::new(b"hello".to_vec())),
            offset: 1,
            len: 3,
        };
        let mut out = Vec::new();
        mem.copy_into(&mut out).unwrap();
        assert_eq!(out, b"ell");
        // The file changed since the snapshot: the copy refuses, as a read does.
        std::fs::write(&p, b"changed").unwrap();
        assert!(matches!(
            r.copy_into(&mut Vec::new()),
            Err(CopyError::Read(ReadError::NotReadable))
        ));
        std::fs::remove_file(&p).unwrap();
        assert!(matches!(
            r.copy_into(&mut Vec::new()),
            Err(CopyError::Read(ReadError::NotFound))
        ));
        let _ = std::fs::remove_dir(&dir);
        // A destination that refuses is the caller's own error, untouched.
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(112))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        match mem.copy_into(&mut Full) {
            Err(CopyError::Write(e)) => assert_eq!(e.raw_os_error(), Some(112)),
            other => panic!("expected the write error, got {other:?}"),
        }
    }

    /// More panicking jobs than there are read threads, then an ordinary one:
    /// it still runs. Before, each panic took its thread's slot for good, and
    /// after eight every read in the process waited forever.
    #[test]
    fn a_job_that_panics_does_not_take_its_thread_slot_with_it() {
        for _ in 0..MAX_READS_IN_FLIGHT * 2 {
            submit(Box::new(|| panic!("a read job panics on purpose (test)")));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        submit(Box::new(move || {
            let _ = tx.send(());
        }));
        rx.recv_timeout(std::time::Duration::from_secs(20))
            .expect("the pool still runs jobs after panics");
    }

    #[test]
    fn native_endings_normalise_every_line_break() {
        let nl = if cfg!(windows) { "\r\n" } else { "\n" };
        assert_eq!(
            native_line_endings("a\nb\r\nc\rd"),
            format!("a{nl}b{nl}c{nl}d")
        );
        assert_eq!(native_line_endings("none"), "none");
    }

    #[test]
    fn a_memory_range_reads_its_window_only() {
        let r = Range {
            source: Source::Memory(Arc::new(b"hello".to_vec())),
            offset: 1,
            len: 3,
        };
        assert_eq!(r.in_memory(), Some(&b"ell"[..]));
        assert_eq!(r.read().unwrap(), b"ell");
        assert!(r.fits());
        let bad = Range {
            source: Source::Memory(Arc::new(b"hi".to_vec())),
            offset: 1,
            len: 5,
        };
        assert!(!bad.fits());
        assert_eq!(bad.read(), Err(ReadError::NotReadable));
    }

    #[test]
    fn a_failed_part_makes_an_unreadable_blob_of_the_full_size() {
        let gone = Range {
            source: Source::Disk(Arc::new(DiskFile {
                path: std::env::temp_dir().join("redjs-no-such-file-ever"),
                size: 4,
                mtime: None,
            })),
            offset: 0,
            len: 4,
        };
        let r = assemble(
            vec![Part::Text("ab".into()), Part::Blob(gone)],
            false,
            "test",
        );
        assert_eq!(r.len, 6);
        assert_eq!(r.read(), Err(ReadError::NotFound));
    }

    #[test]
    fn one_blob_part_is_shared_and_many_are_joined() {
        let r = Range {
            source: Source::Memory(Arc::new(b"abc".to_vec())),
            offset: 0,
            len: 3,
        };
        let shared = assemble(vec![Part::Blob(r.clone())], false, "test");
        assert!(
            matches!((&shared.source, &r.source), (Source::Memory(a), Source::Memory(b)) if Arc::ptr_eq(a, b))
        );
        let joined = assemble(
            vec![
                Part::Blob(r),
                Part::Text("d".into()),
                Part::Bytes(vec![b'e']),
            ],
            false,
            "test",
        );
        assert_eq!(joined.read().unwrap(), b"abcde");
    }
}

#[cfg(test)]
mod jsc_tests {
    use crate::webapi::file::testing::*;
    use crate::webapi::testing::*;

    #[test]
    fn disk_streams_defer_the_read_and_forward_errors_through_the_reader() {
        let c = file_ctx();
        let file = TempFile::new("stream-error.bin", b"0123456789");
        file.expose(&c, "picked");
        s(&c, "globalThis.stream = picked.slice(2, 5).stream(); 0");
        drop(file);
        assert_eq!(
            run(
                &c,
                "try { await stream.getReader().read(); } catch (error) { return error.name; }"
            ),
            "NotFoundError"
        );
    }

    #[test]
    fn disk_stream_does_not_read_the_next_block_until_demand() {
        let c = file_ctx();
        let size = super::STREAM_DISK_BLOCK as usize + 1;
        let file = TempFile::new("stream-blocks.bin", &vec![3; size]);
        file.expose(&c, "picked");
        assert_eq!(run(&c, "globalThis.reader = picked.stream().getReader(); return (await reader.read()).value.length;"), "65536");
        drop(file);
        assert_eq!(run(&c, "let bytes = 65536; try { for (;;) { const c = await reader.read(); if (c.done) break; bytes += c.value.length; } } \
            catch (e) { return [bytes, e.name].join(','); }"), format!("{},NotFoundError", super::STREAM_DISK_BLOCK));
    }

    #[test]
    fn cancelling_an_inflight_pull_settles_the_reader_without_delivering_the_chunk() {
        let c = file_ctx();
        let file = TempFile::new("stream-cancel.bin", &[9; 150_000]);
        file.expose(&c, "picked");
        assert_eq!(
            run(
                &c,
                "const reader = picked.stream().getReader(); await Promise.resolve(); \
            const pending = reader.read(); await reader.cancel(); \
            return [(await pending).done, (await reader.read()).done].join(',');"
            ),
            "true,true"
        );
        // Retire the realm while an outstanding file read may still be in its inbox.
    }

    /// `range_of` hands a host the window a Blob value names: a slice of a
    /// picked File is the file's range, a script Blob is its memory, and
    /// anything else is `None`.
    #[test]
    fn range_of_names_the_window_without_reading() {
        let c = file_ctx();
        let t = TempFile::new("range.bin", b"0123456789");
        t.expose(&c, "picked");
        s(
            &c,
            "globalThis.part = picked.slice(2, 6); globalThis.mem = new Blob(['abc']); 0",
        );
        let g = c.raw();
        let global = unsafe { crate::glue::rjs_global(g) };
        let get = |name: &str| unsafe { crate::webapi::util::get(g, global, name) };
        let part = unsafe { super::range_of(g, get("part")) }.expect("a slice is a Blob");
        assert!(matches!(&part.source, super::Source::Disk(f) if f.path == t.0));
        assert_eq!((part.offset, part.len), (2, 4));
        let mut out = Vec::new();
        part.copy_into(&mut out).unwrap();
        assert_eq!(out, b"2345");
        let mem = unsafe { super::range_of(g, get("mem")) }.unwrap();
        assert_eq!(mem.in_memory(), Some(&b"abc"[..]));
        s(&c, "globalThis.notBlob = {}; 0");
        assert!(unsafe { super::range_of(g, get("notBlob")) }.is_none());
    }

    /// A read still running when its context goes away: its result is dropped
    /// (and its buffer freed) when it lands. It used to re-create the dead
    /// context's scheduler entry and park there forever. m25 review, finding 5.
    #[test]
    fn a_read_that_finishes_after_teardown_is_dropped_not_parked() {
        use std::sync::{mpsc, Arc, Mutex};
        let c = file_ctx();
        let t = TempFile::new("late.bin", &[1u8; 1 << 16]);
        t.expose(&c, "f");
        let g = c.raw();
        // Occupy every read thread, so the read below finishes after the teardown.
        let (release, gate) = mpsc::channel::<()>();
        let gate = Arc::new(Mutex::new(gate));
        for _ in 0..super::MAX_READS_IN_FLIGHT {
            let gate = Arc::clone(&gate);
            super::submit(Box::new(move || {
                let _ = gate
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10));
            }));
        }
        s(
            &c,
            "f.arrayBuffer().then(() => { globalThis.late = 1; }); 0",
        );
        assert!(super::has_inbox_work(g), "the read is outstanding");
        // The teardown, as the context registry runs it for a recycled address.
        let before = crate::context::id_of(g).unwrap();
        let after = unsafe { crate::context::register(g) };
        assert_ne!(before, after);
        assert!(!crate::web::has_scheduler(g));
        for _ in 0..super::MAX_READS_IN_FLIGHT {
            let _ = release.send(());
        }
        // Wait for the pool to have run the read: a job queued after it is
        // taken no sooner, and then the read itself has had time to land.
        let (tx, rx) = mpsc::channel();
        super::submit(Box::new(move || {
            let _ = tx.send(());
        }));
        rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            !crate::web::has_scheduler(g),
            "nothing re-created the dead context's queue"
        );
        assert!(
            !super::has_inbox_work(g),
            "nothing is waiting for the new context either"
        );
    }

    #[test]
    fn parts_convert_as_a_webidl_sequence() {
        let c = file_ctx();
        assert_eq!(
            run(&c, "return await new Blob(new Set(['a', 'b'])).text();"),
            "ab"
        );
        assert_eq!(run(&c, "return await new Blob((function* () { yield 'x'; yield new Uint8Array([121]); })()).text();"), "xy");
        assert_eq!(
            run(
                &c,
                "return await new Blob([1, null, { toString() { return 'o'; } }]).text();"
            ),
            "1nullo"
        );
        for bad in [
            "new Blob('abc')",
            "new Blob({ length: 1, 0: 'a' })",
            "new Blob(5)",
        ] {
            assert!(
                throws(&c, bad).contains("cannot be converted to a sequence"),
                "{bad}"
            );
        }
        assert_eq!(
            throws(
                &c,
                "new Blob([{ toString() { throw new Error('mine'); } }])"
            ),
            "mine"
        );
        assert!(throws(&c, "new Blob([], 'text/plain')").contains("BlobPropertyBag"));
    }

    #[test]
    fn the_bag_reads_endings_then_type() {
        let c = file_ctx();
        let nl = if cfg!(windows) { "13,10" } else { "10" };
        assert_eq!(
            run(
                &c,
                "return [...await new Blob(['\\n'], { endings: 'native' }).bytes()].join();"
            ),
            nl
        );
        assert_eq!(run(&c, "return [...await new Blob(['\\r\\n'], { endings: 'transparent' }).bytes()].join();"), "13,10");
        assert!(throws(&c, "new Blob([], { endings: 'unix' })").contains("EndingType"));
        ok(&c, "(() => { const order = []; new Blob([], { get type() { order.push('type'); return 'A/B'; }, get endings() { order.push('endings'); } }); \
                 return order.join() === 'endings,type'; })()");
        ok(&c, "new Blob([], { type: 'A/B' }).type === 'a/b' && new Blob([], { type: 'a\\u00e9' }).type === ''");
    }

    #[test]
    fn slice_clamps_rounds_and_converts_like_webidl() {
        let c = file_ctx();
        assert_eq!(
            run(
                &c,
                "return await new Blob(['0123456789']).slice(1.5, 4.5).text();"
            ),
            "23",
            "[Clamp] rounds half to even"
        );
        assert_eq!(
            run(
                &c,
                "return await new Blob(['0123456789']).slice(-3).text();"
            ),
            "789"
        );
        assert_eq!(
            run(
                &c,
                "return await new Blob(['0123456789']).slice(NaN, Infinity).text();"
            ),
            "0123456789"
        );
        assert_eq!(
            run(
                &c,
                "return await new Blob(['0123456789']).slice(8, 2).text();"
            ),
            ""
        );
        ok(
            &c,
            "Blob.prototype.slice.length === 0 && new Blob(['x']).slice(0, 1, 5).type === '5'",
        );
        assert_eq!(
            throws(
                &c,
                "new Blob(['x']).slice({ valueOf() { throw new Error('vo'); } })"
            ),
            "vo"
        );
        ok(
            &c,
            "Object.prototype.toString.call(new Blob([])) === '[object Blob]'",
        );
    }

    #[test]
    fn reads_of_a_memory_blob_settle_without_the_pump() {
        // No scheduler in this context: a memory read must not need one.
        let c = ctx();
        s(
            &c,
            "globalThis.got = null; new Blob(['abc']).text().then(t => { got = t; }); 0",
        );
        c.drain_microtasks();
        ok(&c, "got === 'abc'");
        assert!(throws(&c, "Blob.prototype.stream.call({})").contains("non-Blob"));
    }
}
