//! Pipelines that compile off the JS thread, and the commands recorded behind one that is not
//! ready: they are kept, and encoded for the GPU when they are submitted.
use super::*;
use std::sync::atomic::AtomicU64;

/// A pipeline made on a background thread. Whoever needs it first waits for it, or makes it when
/// no thread has started on it.
pub(super) struct Pipeline<T>(Arc<Making<T>>);

struct Making<T> {
    made: OnceLock<T>,
    make: Mutex<Option<Box<dyn FnOnce() -> T + Send>>>,
}

impl<T> Clone for Pipeline<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Send + Sync + 'static> Pipeline<T> {
    pub fn ready(value: T) -> Self {
        Self(Arc::new(Making {
            made: OnceLock::from(value),
            make: Mutex::new(None),
        }))
    }

    pub fn is_ready(&self) -> bool {
        self.0.made.get().is_some()
    }

    pub fn get(&self) -> &T {
        self.0.made.get_or_init(|| {
            let make = self.0.make.lock().unwrap().take();
            make.expect("the pipeline could not be made")()
        })
    }
}

/// Something an error scope waits for before it can say what it caught.
pub(super) trait Work: Send + Sync {
    fn done(&self) -> bool;
    fn finish(&self);
}

impl<T: Send + Sync + 'static> Work for Pipeline<T> {
    fn done(&self) -> bool {
        self.is_ready()
    }
    fn finish(&self) {
        self.get();
    }
}

/// Where the errors of a call go: the error scopes open when it was made.
pub(super) struct Origin {
    global: usize,
    context: Option<redjs::context::ContextId>,
    client: u64,
    scopes: Vec<Arc<Scope>>,
    order: u64,
}

impl Origin {
    pub unsafe fn here(g: *mut c_void, client: u64) -> Self {
        static ORDER: AtomicU64 = AtomicU64::new(0);
        Self {
            global: g as usize,
            context: redjs::context::id_of(g),
            client,
            scopes: states().lock().unwrap()[&(g as usize)]
                .scopes
                .get(&client)
                .cloned()
                .unwrap_or_default(),
            order: ORDER.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Gives each error to the innermost of the scopes that filters for it, or to the device as
    /// an uncaptured one. `wake: false` inside a drain, which delivers what it routes itself.
    pub fn deliver(&self, errors: Vec<backend::GpuError>, wake: bool) {
        for e in errors {
            match self.scopes.iter().rev().find(|s| s.filter == e.kind) {
                Some(scope) => scope.catch(self.order, e),
                None => self.uncaptured(e, wake),
            }
        }
    }

    fn uncaptured(&self, e: backend::GpuError, wake: bool) {
        let id = self.client;
        let first = {
            let mut ss = states().lock().unwrap();
            // The realm can be gone, and its address another's, by the time a pipeline is made.
            if redjs::context::id_of(self.global as *mut c_void) != self.context {
                return;
            }
            let Some(state) = ss.get_mut(&self.global) else {
                return;
            };
            let first = state.ready.is_empty();
            state
                .ready
                .push_back(Box::new(move |g| unsafe { dispatch_uncaptured(g, id, e) }));
            first
        };
        // A worker's loop sleeps until woken: an error raised after this pump's drain would
        // otherwise wait out its whole idle wait.
        if let Some(context) = self.context.filter(|_| first && wake) {
            redjs::web::wake(context);
        }
    }
}

pub(super) struct Scope {
    pub filter: String,
    state: Mutex<Caught>,
}

#[derive(Default)]
struct Caught {
    /// The earliest call's error: pipelines can fail in another order than they were asked for.
    error: Option<(u64, backend::GpuError)>,
    work: Vec<Arc<dyn Work>>,
}

impl Scope {
    pub fn new(filter: String) -> Self {
        Self {
            filter,
            state: Mutex::default(),
        }
    }

    fn catch(&self, order: u64, e: backend::GpuError) {
        let mut state = self.state.lock().unwrap();
        if state.error.as_ref().is_none_or(|(first, _)| order < *first) {
            state.error = Some((order, e));
        }
    }

    fn expect(&self, work: Arc<dyn Work>) {
        let mut state = self.state.lock().unwrap();
        state.work.retain(|w| !w.done());
        state.work.push(work);
    }

    /// The work whose errors may still come.
    pub fn unfinished(&self) -> Vec<Arc<dyn Work>> {
        let mut work = std::mem::take(&mut self.state.lock().unwrap().work);
        work.retain(|w| !w.done());
        work
    }

    pub fn error(&self) -> Option<backend::GpuError> {
        self.state.lock().unwrap().error.take().map(|(_, e)| e)
    }
}

/// Starts making a pipeline off the JS thread. Its errors go where they would have gone had the
/// call made it.
pub(super) unsafe fn pipeline<T: Send + Sync + 'static>(
    g: *mut c_void,
    c: &Arc<Client>,
    make: impl FnOnce(&backend::Context) -> (T, Option<passthrough::Fallback>) + Send + 'static,
) -> Pipeline<T> {
    let origin = Arc::new(Origin::here(g, c.id));
    let context = c.context.clone();
    let from = origin.clone();
    let pipeline = Pipeline(Arc::new(Making {
        made: OnceLock::new(),
        make: Mutex::new(Some(Box::new(move || {
            let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                context.checked(|| make(&context))
            }));
            let ((value, fallback), errors) = match made {
                Ok(made) => made,
                Err(payload) => {
                    from.deliver(
                        vec![backend::GpuError {
                            kind: "internal",
                            message: format!("Making a pipeline failed: {}", reason(&*payload)),
                        }],
                        true,
                    );
                    std::panic::resume_unwind(payload)
                }
            };
            if errors.is_empty() {
                passthrough::settle(fallback);
                compute::cached(&context);
            }
            from.deliver(errors, true);
            value
        }))),
    }));
    for scope in &origin.scopes {
        scope.expect(Arc::new(pipeline.clone()));
    }
    let job = pipeline.clone();
    pool::run(Box::new(move || {
        job.get();
    }));
    pipeline
}

pub(super) mod pool {
    use std::collections::VecDeque;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::Mutex;

    type Job = Box<dyn FnOnce() + Send>;

    struct Pool {
        jobs: VecDeque<Job>,
        threads: usize,
    }

    static POOL: Mutex<Pool> = Mutex::new(Pool {
        jobs: VecDeque::new(),
        threads: 0,
    });

    /// Leaves a core for the JS thread. A compile can take 100 MB in DXC, hence the upper bound.
    fn most() -> usize {
        std::thread::available_parallelism().map_or(1, |n| (n.get() - 1).clamp(1, 16))
    }

    /// A job no thread could be started for stays queued: whoever needs its pipeline makes it.
    pub fn run(job: Job) {
        let mut pool = POOL.lock().unwrap();
        pool.jobs.push_back(job);
        if pool.threads < most() {
            let spawned = std::thread::Builder::new()
                .name("redjs-webgpu-pipeline".into())
                .stack_size(super::COMPILER_STACK)
                .spawn(work);
            pool.threads += usize::from(spawned.is_ok());
        }
    }

    fn work() {
        loop {
            let job = {
                let mut pool = POOL.lock().unwrap();
                match pool.jobs.pop_front() {
                    Some(job) => job,
                    None => {
                        pool.threads -= 1;
                        return;
                    }
                }
            };
            let _ = catch_unwind(AssertUnwindSafe(job));
        }
    }

    /// Keeps every thread busy until dropped, so a pipeline is made only by whoever needs it.
    #[cfg(test)]
    pub fn hold() -> std::sync::mpsc::Sender<()> {
        let (held, released) = std::sync::mpsc::channel::<()>();
        let released = std::sync::Arc::new(Mutex::new(released));
        for _ in 0..most() {
            let released = released.clone();
            run(Box::new(move || {
                let _ = released.lock().unwrap().recv();
            }));
        }
        held
    }
}

type Op<T> = Box<dyn FnOnce(&mut T) + Send>;

/// A pass being recorded: straight into wgpu, or kept once it uses a pipeline that is not ready.
enum Recording<T> {
    Now(T),
    Later {
        begin: Box<dyn FnOnce(&mut wgpu::CommandEncoder) -> T + Send>,
        ops: Vec<Op<T>>,
    },
}

/// The JS pass owns its encoder through an Arc, but the encoder is unavailable
/// for recording/finish until end() or pass collection. No Rust lifetime is
/// transmuted: wgpu's safe forget_lifetime retains its native runtime lock.
pub(super) struct Pass<T: Send + 'static> {
    recording: Option<Recording<T>>,
    pub owner: Arc<Mutex<compute::Encoder>>,
    client: Arc<Client>,
}

impl<T: Send + 'static> Pass<T> {
    pub unsafe fn begin(
        g: *mut c_void,
        c: &Arc<Client>,
        owner: Arc<Mutex<compute::Encoder>>,
        begin: impl FnOnce(&mut wgpu::CommandEncoder) -> T + Send + 'static,
    ) -> Result<Self, ()> {
        compute::recordable(g, &owner)?;
        let recording = if owner.lock().unwrap().later.is_empty() {
            Recording::Now(checked(g, c, || {
                begin(owner.lock().unwrap().raw.as_mut().unwrap())
            }))
        } else {
            Recording::Later {
                begin: Box::new(begin),
                ops: Vec::new(),
            }
        };
        owner.lock().unwrap().active = true;
        Ok(Self {
            recording: Some(recording),
            owner,
            client: c.clone(),
        })
    }

    pub fn ended(&self) -> bool {
        self.recording.is_none()
    }

    /// Records into the open pass; false once it has ended.
    pub fn record(&mut self, op: impl FnOnce(&mut T) + Send + 'static) -> bool {
        match &mut self.recording {
            Some(Recording::Now(raw)) => op(raw),
            Some(Recording::Later { ops, .. }) => ops.push(Box::new(op)),
            None => return false,
        }
        true
    }

    /// Keeps the rest of the pass, and of its encoder, until the commands are submitted.
    pub fn defer(&mut self) {
        self.recording = self.recording.take().map(|recording| match recording {
            Recording::Now(raw) => Recording::Later {
                begin: Box::new(move |_| raw),
                ops: Vec::new(),
            },
            later => later,
        });
    }

    /// Ends the pass; false when it had ended.
    pub fn end(&mut self) -> bool {
        let Some(recording) = self.recording.take() else {
            return false;
        };
        let mut owner = self.owner.lock().unwrap_or_else(|e| e.into_inner());
        owner.active = false;
        match recording {
            Recording::Now(raw) => {
                drop(owner);
                self.client.checked(|| drop(raw));
            }
            Recording::Later { begin, ops } => owner.later.push(Box::new(move |encoder| {
                let mut raw = begin(encoder);
                for op in ops {
                    op(&mut raw);
                }
            })),
        }
        true
    }
}

impl<T: Send + 'static> Drop for Pass<T> {
    fn drop(&mut self) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.end()));
    }
}

/// Commands kept behind a pipeline that was not ready, in order.
#[derive(Default)]
pub(super) struct Later(Vec<Op<wgpu::CommandEncoder>>);

impl Later {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn push(&mut self, op: Op<wgpu::CommandEncoder>) {
        self.0.push(op);
    }

    /// Encodes them, waiting for each pipeline they use.
    pub fn encode(&mut self, encoder: &mut wgpu::CommandEncoder) {
        for op in std::mem::take(&mut self.0) {
            op(encoder);
        }
    }
}

/// A finished encoder's commands, or the encoder itself while some of them are kept.
pub(super) enum Commands {
    Encoded(wgpu::CommandBuffer),
    Kept(wgpu::CommandEncoder, Later),
}

impl Commands {
    pub fn encode(self) -> wgpu::CommandBuffer {
        match self {
            Self::Encoded(raw) => raw,
            Self::Kept(mut encoder, mut later) => {
                later.encode(&mut encoder);
                encoder.finish()
            }
        }
    }
}
