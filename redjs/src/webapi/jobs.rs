use core::ffi::c_void;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

pub const MAX_READS_IN_FLIGHT: usize = 8;
type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Lane {
    jobs: VecDeque<Job>,
    running: usize,
    peak: usize,
}

struct Pool {
    regular: Mutex<Lane>,
    derivations: Mutex<Lane>,
    threads: usize,
}

static POOL: LazyLock<Pool> = LazyLock::new(|| Pool {
    regular: Mutex::default(),
    derivations: Mutex::default(),
    threads: std::thread::available_parallelism()
        .map_or(2, usize::from)
        .max(2),
});

fn run_job(job: Job) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
}

fn worker(lane: &'static Mutex<Lane>) {
    loop {
        let job = {
            let mut queue = lane.lock().unwrap();
            let Some(job) = queue.jobs.pop_front() else {
                queue.running -= 1;
                return;
            };
            job
        };
        run_job(job);
    }
}

fn submit_to(derivation: bool, job: Job) {
    let (lane, limit) = if derivation {
        (&POOL.derivations, POOL.threads / 2)
    } else {
        (
            &POOL.regular,
            POOL.threads.div_ceil(2).min(MAX_READS_IN_FLIGHT),
        )
    };
    let mut queue = lane.lock().unwrap();
    queue.jobs.push_back(job);
    if queue.running >= limit {
        return;
    }
    // Publish a worker slot only after spawn succeeds. No other submitter can
    // queue behind a failed spawn, so its caller only runs its own job.
    if std::thread::Builder::new()
        .name(if derivation { "redjs-kdf" } else { "redjs-job" }.into())
        .spawn(move || worker(lane))
        .is_ok()
    {
        queue.running += 1;
        queue.peak = queue.peak.max(queue.running);
    } else {
        let own = queue.jobs.pop_back().unwrap();
        drop(queue);
        run_job(own);
    }
}

#[cfg(test)]
pub(crate) fn submit(job: Job) {
    submit_to(false, job)
}

#[cfg(test)]
pub(crate) fn peak_reads_in_flight() -> usize {
    POOL.regular.lock().unwrap().peak
}

pub(super) fn run<T: Send + 'static>(
    g: *mut c_void,
    derivation: bool,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(*mut c_void, T) + Send + 'static,
) {
    let address = g as usize;
    let inbox = inbox(g);
    if inbox.as_ref().is_some_and(|i| !i.expect()) {
        return;
    }
    submit_to(
        derivation,
        Box::new(move || {
            if inbox
                .as_ref()
                .is_some_and(|i| i.gone.load(Ordering::Acquire))
            {
                return;
            }
            let result = work();
            let task: Task = Box::new(move |g| done(g, result));
            match inbox {
                Some(i) => i.push(task),
                None => crate::web::schedule_native(
                    address as *mut c_void,
                    0.0,
                    Box::new(move |g| {
                        if crate::context::id_of(g).is_none() {
                            task(g);
                        }
                    }),
                ),
            }
        }),
    );
}

pub(crate) fn queue_task(g: *mut c_void, task: Task) {
    match inbox(g) {
        Some(i) => {
            if i.expect() {
                i.push(task);
            }
        }
        None => crate::web::schedule_native(g, 0.0, task),
    }
}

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
    fn expect(&self) -> bool {
        let _guard = self.q.lock().unwrap();
        if self.gone.load(Ordering::Acquire) {
            return false;
        }
        self.pending.fetch_add(1, Ordering::AcqRel);
        PENDING.fetch_add(1, Ordering::AcqRel);
        true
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

pub(super) fn install() {
    crate::web::register_pump_source(crate::web::PumpSource {
        inflight: src_inflight,
        ready: src_ready,
        drain: src_drain,
    });
}

pub(super) fn forget(gone: crate::context::Gone) {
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

#[cfg(all(test, feature = "webcrypto", feature = "workers"))]
pub(super) fn queued(g: *mut c_void) -> usize {
    lookup(g).map_or(0, |i| i.queued.load(Ordering::Acquire))
}
