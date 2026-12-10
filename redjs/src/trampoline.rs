//! Host-function trampolines adapt JSC's native calling convention to the C ABI.

use core::cell::RefCell;
use core::ffi::c_void;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::Mutex;

include!(concat!(env!("OUT_DIR"), "/trampolines.rs"));

const ENC_UNDEFINED: u64 = 0x0a;
pub const KIND_VACANT: u32 = 0;
pub const KIND_BARE: u32 = 1;
pub const KIND_DATA: u32 = 2;

pub type HostClosure = Box<dyn FnMut(*mut c_void, *mut c_void) -> u64 + 'static>;

type SharedClosure = Box<dyn FnMut(*mut c_void, *mut c_void) -> u64 + Send>;

type BareFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u64;
type DataFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u64;

#[derive(Clone, Copy)]
pub(crate) enum Callback {
    Bare(BareFn),
    Data(DataFn, usize),
    Rust,
    Shared(&'static Mutex<SharedClosure>),
}

struct Published {
    callee: AtomicU64,
    kind: AtomicU32,
    function: AtomicUsize,
    data: AtomicUsize,
}

const UNBOUND: u64 = 1;
const RUST: u32 = 3;
const SHARED: u32 = 4;
static DISPATCH: [Published; TRAMPOLINE_COUNT] = [const {
    Published {
        callee: AtomicU64::new(0),
        kind: AtomicU32::new(0),
        function: AtomicUsize::new(0),
        data: AtomicUsize::new(0),
    }
}; TRAMPOLINE_COUNT];
static OWNERS: Mutex<[Option<usize>; TRAMPOLINE_COUNT]> = Mutex::new([None; TRAMPOLINE_COUNT]);
thread_local! {
    static CLOSING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static CLOSURES: RefCell<HashMap<usize, Rc<RefCell<HostClosure>>>> = RefCell::new(HashMap::new());
}

fn reserve(owner: usize) -> Option<usize> {
    let mut owners = OWNERS.lock().unwrap();
    let index = owners.iter().position(Option::is_none)?;
    owners[index] = Some(owner);
    Some(index)
}

fn publish(index: usize, callee: u64, callback: Callback) {
    let (kind, function, data) = match callback {
        Callback::Bare(call) => (KIND_BARE, call as usize, 0),
        Callback::Data(call, data) => (KIND_DATA, call as usize, data),
        Callback::Rust => (RUST, 0, 0),
        Callback::Shared(closure) => (SHARED, 0, closure as *const _ as usize),
    };
    let slot = &DISPATCH[index];
    slot.kind.store(kind, SeqCst);
    slot.function.store(function, SeqCst);
    slot.data.store(data, SeqCst);
    slot.callee.store(callee, SeqCst);
}

fn set_closure(index: usize, callback: HostClosure) {
    CLOSURES.with(|closures| {
        closures
            .borrow_mut()
            .insert(index, Rc::new(RefCell::new(callback)))
    });
}

/// A process-lifetime native entry callable on any VM thread. Context-bound functions can also capture thread-local data.
pub fn acquire_closure(
    callback: impl FnMut(*mut c_void, *mut c_void) -> u64 + Send + 'static,
) -> Option<*const c_void> {
    let index = reserve(0)?;
    let callback: SharedClosure = Box::new(callback);
    publish(
        index,
        UNBOUND,
        Callback::Shared(Box::leak(Box::new(Mutex::new(callback)))),
    );
    Some(TRAMPOLINES[index] as *const c_void)
}

pub(crate) unsafe fn create(
    g: *mut c_void,
    name: *const u16,
    len: usize,
    arity: u32,
    callback: Callback,
    closure: Option<HostClosure>,
    out: *mut u64,
) -> i32 {
    if CLOSING.with(|contexts| contexts.borrow().contains(&(g as usize))) {
        return crate::ffi::REDJS_EXHAUSTED;
    }
    crate::context::ensure(g);
    let Some(index) = reserve(g as usize) else {
        return crate::ffi::REDJS_EXHAUSTED;
    };
    let status = crate::glue::rjs_function_create(
        g,
        name,
        len,
        arity,
        TRAMPOLINES[index] as *const c_void,
        out,
    );
    if status != 0 {
        OWNERS.lock().unwrap()[index] = None;
        return status;
    }
    if let Some(closure) = closure {
        set_closure(index, closure);
    }
    publish(index, *out, callback);
    0
}

pub(crate) struct Closing(usize);

impl Drop for Closing {
    fn drop(&mut self) {
        CLOSING.with(|contexts| {
            assert_eq!(contexts.borrow_mut().pop(), Some(self.0));
        });
    }
}

pub(crate) fn release_context(g: *mut c_void) -> Closing {
    CLOSING.with(|contexts| contexts.borrow_mut().push(g as usize));
    let closing = Closing(g as usize);
    let mut removed = Vec::new();
    {
        let mut owners = OWNERS.lock().unwrap();
        for (index, owner) in owners.iter_mut().enumerate() {
            if *owner == Some(g as usize) && !g.is_null() {
                DISPATCH[index].callee.store(0, SeqCst);
                *owner = None;
                if DISPATCH[index].kind.load(SeqCst) == RUST {
                    removed.push(CLOSURES.with(|closures| closures.borrow_mut().remove(&index)));
                }
            }
        }
    }
    // A capture's destructor may register or call another native function.
    drop(removed);
    closing
}

pub fn slots_used() -> u32 {
    OWNERS.lock().unwrap().iter().flatten().count() as u32
}

pub fn slots_total() -> u32 {
    TRAMPOLINE_COUNT as u32
}

pub(crate) unsafe fn dispatch(i: usize, g: *mut c_void, cf: *mut c_void) -> u64 {
    let slot = &DISPATCH[i];
    let callee = slot.callee.load(SeqCst);
    if callee == 0 || (callee != UNBOUND && callee != crate::api::HostArgs::new(cf).callee().0) {
        return ENC_UNDEFINED;
    }
    let kind = slot.kind.load(SeqCst);
    let function = slot.function.load(SeqCst);
    let data = slot.data.load(SeqCst);
    // A stale function can race slot reuse. Its live callee cannot be recycled at the same address.
    if callee != slot.callee.load(SeqCst) {
        return ENC_UNDEFINED;
    }
    match kind {
        KIND_BARE => core::mem::transmute::<usize, BareFn>(function)(g, cf),
        KIND_DATA => core::mem::transmute::<usize, DataFn>(function)(g, cf, data as *mut c_void),
        SHARED => {
            // SAFETY: unbound functions publish a process-lifetime mutex.
            let closure = &*(data as *const Mutex<SharedClosure>);
            let Ok(mut call) = closure.try_lock() else {
                return busy(g);
            };
            call(g, cf)
        }
        RUST => {
            let Some(closure) = CLOSURES.with(|closures| closures.borrow().get(&i).cloned()) else {
                return throw(
                    g,
                    "A context-bound native callback must run on its registering thread",
                );
            };
            let Ok(mut call) = closure.try_borrow_mut() else {
                return busy(g);
            };
            call(g, cf)
        }
        _ => ENC_UNDEFINED,
    }
}

unsafe fn busy(g: *mut c_void) -> u64 {
    throw(g, "a mutable native callback cannot be called recursively")
}

unsafe fn throw(g: *mut c_void, message: &str) -> u64 {
    let message: Vec<u16> = message.encode_utf16().collect();
    let mut error = ENC_UNDEFINED;
    if crate::glue::rjs_error_create(g, 1, message.as_ptr(), message.len(), &mut error) == 0 {
        crate::glue::rjs_throw(g, error);
    }
    ENC_UNDEFINED
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Context, Value};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn native_dispatch_progresses_while_registration_is_locked() {
        unsafe extern "C" fn bare(_: *mut c_void, _: *mut c_void) -> u64 {
            Value::int32(1).0
        }
        unsafe extern "C" fn data(_: *mut c_void, _: *mut c_void, ptr: *mut c_void) -> u64 {
            Value::int32(ptr as usize as i32).0
        }
        let c = Context::new();
        for (name, callback) in [
            ("bare", Callback::Bare(bare)),
            ("data", Callback::Data(data, 2)),
        ] {
            let utf16: Vec<_> = name.encode_utf16().collect();
            let mut out = 0;
            unsafe {
                assert_eq!(
                    create(
                        c.raw(),
                        utf16.as_ptr(),
                        utf16.len(),
                        0,
                        callback,
                        None,
                        &mut out
                    ),
                    0
                );
            }
            c.global_set(name, Value(out)).unwrap();
        }
        let (ready, locked) = mpsc::channel();
        let (done, completed) = mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _registry = OWNERS.lock().unwrap();
            ready.send(()).unwrap();
            completed.recv_timeout(Duration::from_secs(10)).is_ok()
        });
        locked.recv().unwrap();
        let start = Instant::now();
        let sum = c
            .eval("(() => { let n=0; for(let i=0;i<50000;i++) n+=bare()+data(); return n })()")
            .unwrap();
        let elapsed = start.elapsed();
        let _ = done.send(());
        assert!(
            holder.join().unwrap(),
            "dispatch waited for the registration lock"
        );
        assert_eq!(sum.as_number(), Some(150000.0));
        println!("100000 native calls with the registry locked: {elapsed:?}");
        unsafe {
            crate::agent::destroy(c.raw(), None).unwrap();
        }
    }
}
