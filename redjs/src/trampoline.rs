//! Host-function trampolines adapt JSC's native calling convention to the C ABI.

use core::cell::RefCell;
use core::ffi::c_void;
use std::collections::HashMap;
use std::rc::Rc;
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

#[derive(Clone, Copy)]
struct Slot {
    owner: usize,
    callee: Option<u64>,
    callback: Callback,
}

static POOL: Mutex<[Option<Slot>; TRAMPOLINE_COUNT]> = Mutex::new([None; TRAMPOLINE_COUNT]);
thread_local! {
    static CLOSING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static CLOSURES: RefCell<HashMap<usize, Rc<RefCell<HostClosure>>>> = RefCell::new(HashMap::new());
}

fn reserve(owner: usize, callback: impl FnOnce() -> Callback) -> Option<usize> {
    let mut pool = POOL.lock().unwrap();
    let index = pool.iter().position(Option::is_none)?;
    pool[index] = Some(Slot {
        owner,
        callee: None,
        callback: callback(),
    });
    Some(index)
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
    let index = reserve(0, || {
        let callback: SharedClosure = Box::new(callback);
        Callback::Shared(Box::leak(Box::new(Mutex::new(callback))))
    })?;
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
    let Some(index) = reserve(g as usize, || callback) else {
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
        POOL.lock().unwrap()[index] = None;
        return status;
    }
    if let Some(closure) = closure {
        set_closure(index, closure);
    }
    POOL.lock().unwrap()[index].as_mut().unwrap().callee = Some(*out);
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
        let mut pool = POOL.lock().unwrap();
        for (index, slot) in pool.iter_mut().enumerate() {
            if slot.is_some_and(|s| s.owner == g as usize && s.owner != 0) {
                if matches!(slot.take().unwrap().callback, Callback::Rust) {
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
    POOL.lock().unwrap().iter().flatten().count() as u32
}

pub fn slots_total() -> u32 {
    TRAMPOLINE_COUNT as u32
}

pub(crate) unsafe fn dispatch(i: usize, g: *mut c_void, cf: *mut c_void) -> u64 {
    let Some(slot) = POOL.lock().unwrap()[i] else {
        return ENC_UNDEFINED;
    };
    if slot.owner != 0 && slot.callee != Some(crate::api::HostArgs::new(cf).callee().0) {
        return ENC_UNDEFINED;
    }
    match slot.callback {
        Callback::Bare(call) => call(g, cf),
        Callback::Data(call, data) => call(g, cf, data as *mut c_void),
        Callback::Shared(closure) => {
            let Ok(mut call) = closure.try_lock() else {
                return busy(g);
            };
            call(g, cf)
        }
        Callback::Rust => {
            let Some(closure) = CLOSURES.with(|closures| closures.borrow().get(&i).cloned()) else {
                return ENC_UNDEFINED;
            };
            let Ok(mut call) = closure.try_borrow_mut() else {
                return busy(g);
            };
            call(g, cf)
        }
    }
}

unsafe fn busy(g: *mut c_void) -> u64 {
    let message: Vec<u16> = "a mutable native callback cannot be called recursively"
        .encode_utf16()
        .collect();
    let mut error = ENC_UNDEFINED;
    if crate::glue::rjs_error_create(g, 1, message.as_ptr(), message.len(), &mut error) == 0 {
        crate::glue::rjs_throw(g, error);
    }
    ENC_UNDEFINED
}
