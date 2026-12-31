//! Contexts that own their thread (workers): stopped from any thread, destroyed on their own, and
//! ArrayBuffer contents that move between them without a copy.

use core::ffi::c_void;
use core::ptr::NonNull;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::glue;

/// The embedder's thread-local owner of a worker or worklet image.
///
/// # Safety
/// The registered context must stay live and pinned until the owner is dropped on this thread.
#[cfg(feature = "no-jsc")]
pub unsafe trait ScriptRuntime {
    fn context(&mut self) -> *mut c_void;
    fn evaluate(&mut self) -> Result<(), String>;
    fn after_wave(&mut self);
}

pub fn spawn<T: Send + 'static>(
    name: String,
    run: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<T>> {
    std::thread::Builder::new()
        .name(name.replace('\0', ""))
        .stack_size(8 << 20)
        .spawn(run)
}

/// The VM's lock, let go however the scope ends, a panic included.
#[cfg(any(feature = "workers", feature = "audio"))]
pub(crate) struct Locked(*mut c_void);

#[cfg(any(feature = "workers", feature = "audio"))]
impl Locked {
    pub(crate) unsafe fn take(g: *mut c_void) -> Locked {
        glue::rjs_lock(g);
        Locked(g)
    }
}

#[cfg(any(feature = "workers", feature = "audio"))]
impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: taken by `take` on this thread, on a context that outlives the guard.
        unsafe { glue::rjs_unlock(self.0) };
    }
}

/// Pumps a dedicated VM until its owner stops it. The hook brackets execution and excludes waits.
///
/// # Safety
/// The caller owns the live context on this thread.
#[cfg(feature = "workers")]
pub unsafe fn run_loop(
    g: *mut c_void,
    waker: &crate::web::Waker,
    max_wait_ms: f64,
    done: impl Fn() -> bool,
    mut running: impl FnMut(bool),
) {
    use crate::web;
    let flags = web::PUMP_TIMERS | web::PUMP_MICROTASKS | web::PUMP_CHECKPOINT_PER_TASK;
    while !done() && !terminating(g) {
        running(true);
        glue::rjs_lock(g);
        web::pump(g, flags, core::ptr::null_mut());
        glue::rjs_unlock(g);
        running(false);
        if done() || terminating(g) || crate::webapi::messaging::has_tasks(g) {
            continue;
        }
        let wait = web::next_work_ms(g).map_or(max_wait_ms, |at| {
            (at - web::now_ms()).clamp(0.0, max_wait_ms)
        });
        if wait > 0.0 {
            waker.wait(std::time::Duration::from_secs_f64(wait / 1000.0));
        }
    }
}

/// Stops an agent's script from any thread. Inert once the agent is destroyed.
#[derive(Clone)]
pub struct TerminationHandle(Arc<Mutex<Option<usize>>>);

impl TerminationHandle {
    fn vm(&self) -> MutexGuard<'_, Option<usize>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Throws an uncatchable termination in the agent at its next safepoint, inside any loop.
    /// False once the agent is destroyed. Wakes nothing: a thread waiting for work is the caller's.
    pub fn terminate(&self) -> bool {
        let vm = self.vm();
        match *vm {
            Some(vm) => {
                // SAFETY: `destroy` unpublishes under this lock before the VM goes, so it is alive
                // while the guard is held.
                unsafe { glue::rjs_agent_request_termination(vm as *mut c_void) };
                true
            }
            None => false,
        }
    }
}

/// The one handle of each prepared context, so that destroying it leaves none that reaches its VM.
fn handles() -> MutexGuard<'static, HashMap<usize, TerminationHandle>> {
    static H: OnceLock<Mutex<HashMap<usize, TerminationHandle>>> = OnceLock::new();
    H.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(not(feature = "no-jsc"))]
pub(crate) unsafe fn wake_on_deferred<F: Fn() + Send + Sync + 'static>(g: *mut c_void, wake: F) {
    unsafe extern "C" fn call<F: Fn()>(data: *mut c_void) {
        // SAFETY: the timer holds the closure through the call, including during teardown.
        unsafe { (*data.cast::<F>())() };
    }
    unsafe extern "C" fn release<F>(data: *mut c_void) {
        // SAFETY: the last owner releases the box exactly once.
        unsafe { drop(Box::from_raw(data.cast::<F>())) };
    }
    glue::rjs_agent_waker(
        g,
        Box::into_raw(Box::new(wake)).cast(),
        call::<F>,
        release::<F>,
    );
}

/// Makes `g` an agent: a termination ends its script for good. Call before it runs any. Called
/// again, it returns the same handle.
///
/// # Safety
/// `g` is a live context created on this thread, which is the only one that enters it.
pub unsafe fn prepare(g: *mut c_void) -> TerminationHandle {
    let vm = glue::rjs_agent_prepare(g) as usize;
    #[cfg(not(feature = "no-jsc"))]
    if let Some(id) = crate::context::id_of(g) {
        let waker = crate::web::waker(id);
        wake_on_deferred(g, move || waker.wake());
    }
    let mut handles = handles();
    if let Some(known) = handles.get(&(g as usize)) {
        let mut slot = known.vm();
        if *slot == Some(vm) {
            return known.clone();
        }
        // A context that went without `destroy` had this address.
        *slot = None;
    }
    let handle = TerminationHandle(Arc::new(Mutex::new(Some(vm))));
    handles.insert(g as usize, handle.clone());
    handle
}

/// Termination was requested or has run. Then every entry into the agent returns at once.
///
/// # Safety
/// `g` is a live context of this thread.
pub unsafe fn terminating(g: *mut c_void) -> bool {
    glue::rjs_agent_terminating(g) != 0
}

/// Requests termination after a collection exceeds the live heap budget. Zero disables the limit.
///
/// # Safety
/// `g` belongs to this thread and has been prepared as an agent.
#[cfg(not(feature = "no-jsc"))]
pub unsafe fn set_heap_limit(g: *mut c_void, bytes: u64) -> bool {
    glue::rjs_agent_set_heap_limit(g, bytes) == 0
}

/// Whether a collection exceeded this agent's heap budget.
///
/// # Safety
/// `g` is a live agent belonging to this thread.
#[cfg(not(feature = "no-jsc"))]
pub unsafe fn exceeded_heap_limit(g: *mut c_void) -> bool {
    glue::rjs_agent_exceeded_heap_limit(g) != 0
}

/// `exception` (an eval's or a call's) is a termination: the agent exits, nothing is reported.
///
/// # Safety
/// `g` is a live context of this thread.
pub unsafe fn is_termination(g: *mut c_void, exception: u64) -> bool {
    glue::rjs_is_termination(g, exception) != 0
}

/// Script of `g` is on this thread's stack: the agent cannot be destroyed from here.
#[derive(Debug)]
pub struct Entered;

/// Unpublishes termination handles and releases the agent's registrations.
/// JSC destroys its VM here. A native VM remains owned by its script runtime.
///
/// # Safety
/// The caller owns an isolated context on this thread and will never enter it again.
pub unsafe fn destroy(g: *mut c_void, handle: Option<&TerminationHandle>) -> Result<(), Entered> {
    if glue::rjs_agent_forbid_execution(g) != 0 {
        return Err(Entered);
    }
    let prepared = handles().remove(&(g as usize));
    for handle in prepared.iter().chain(handle) {
        *handle.vm() = None;
    }
    #[cfg(feature = "native-aot")]
    crate::aot::forget_context(g);
    let _closing = crate::trampoline::release_context(g);
    crate::context::release_live(g);
    #[cfg(not(feature = "no-jsc"))]
    if glue::rjs_agent_destroy(g) != 0 {
        return Err(Entered);
    }
    Ok(())
}

/// An ArrayBuffer's bytes, owned by no VM: taken from one context without a copy and adopted by
/// another on any thread. Dropping it frees them.
pub struct BufferContents {
    raw: NonNull<c_void>,
    data: *mut u8,
    len: usize,
}

// SAFETY: the contents are refcounted thread-safely by the engine and freed by a thread-safe
// allocator; no VM owns them.
unsafe impl Send for BufferContents {}
// SAFETY: a shared reference only reads the bytes; nothing mutates them until `adopt` takes it by value.
unsafe impl Sync for BufferContents {}

impl BufferContents {
    /// Detaches `buffer` and takes its bytes. `None` unless it is an attached ArrayBuffer whose
    /// bytes the engine allocated: not shared, resizable, host memory or a WebAssembly memory's.
    ///
    /// # Safety
    /// `g` is a live context of this thread and `buffer` a value of it.
    pub unsafe fn take(g: *mut c_void, buffer: u64) -> Option<BufferContents> {
        let mut data = core::ptr::null_mut();
        let mut len = 0u64;
        let raw = NonNull::new(glue::rjs_arraybuffer_take(g, buffer, &mut data, &mut len))?;
        Some(BufferContents {
            raw,
            data: data.cast(),
            len: len as usize,
        })
    }

    pub fn as_ptr(&self) -> *const u8 {
        self.data
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: owned and attached to no buffer until adopted.
        unsafe { core::slice::from_raw_parts(self.data, self.len) }
    }

    /// A new ArrayBuffer of `g` over these bytes, at the same address.
    ///
    /// # Safety
    /// `g` is a live context of this thread.
    pub unsafe fn adopt(self, g: *mut c_void) -> u64 {
        let raw = core::mem::ManuallyDrop::new(self).raw;
        let mut out = 0u64;
        let status = glue::rjs_arraybuffer_adopt(g, raw.as_ptr(), &mut out);
        debug_assert_eq!(status, 0);
        out
    }
}

impl core::fmt::Debug for BufferContents {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BufferContents")
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for BufferContents {
    fn drop(&mut self) {
        // SAFETY: owned, never adopted.
        unsafe { glue::rjs_arraybuffer_contents_free(self.raw.as_ptr()) }
    }
}

#[cfg(test)]
mod tests;
