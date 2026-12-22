//! The JavaScript debugger (feature `debugger`): breakpoints, stepping, and a look at script that
//! is stopped.
//!
//! One [`Debugger`] serves one VM, on its thread, and any number of its contexts. A pause is a call
//! to [`Handler::paused`]: script stays on the stack below it, the embedder runs whatever loop it
//! likes, reads the paused program through [`Pause`], and returns how to go on.
//!
//! While a VM is paused nothing else of it runs: [`crate::web::pump`] and every microtask drain do
//! nothing for its contexts, so no timer, event source or promise job reaches a program that is
//! stopped in the middle of a function. An embedder that calls into a context by itself (input
//! events, IPC) asks [`is_paused`] first.
//!
//! Attached and with nothing to stop for, script runs as compiled as ever, but JSC does more for
//! each promise job and each exception, caught ones too: code that is mostly `await` takes several
//! times as long. Attach when someone debugs, not in advance. A breakpoint, a pause on exceptions or
//! on `debugger` statements, a pause request or a step makes the VM compile its code again with a
//! hook at every statement, and much slower; the last of them gone, it goes back.
//!
//! Lines and columns count from 0.

use core::ffi::c_void;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::api::{Context, Value};

#[repr(C)]
#[derive(Clone, Copy)]
struct Text {
    data: *const c_void,
    len: u32,
    is_8bit: u32,
}

impl Text {
    /// # Safety
    /// The characters are alive: during the call that hands the text over.
    unsafe fn read(&self) -> String {
        if self.len == 0 {
            return String::new();
        }
        if self.is_8bit != 0 {
            let latin1 = core::slice::from_raw_parts(self.data.cast::<u8>(), self.len as usize);
            latin1.iter().map(|&c| c as char).collect()
        } else {
            let units = core::slice::from_raw_parts(self.data.cast::<u16>(), self.len as usize);
            String::from_utf16_lossy(units)
        }
    }
}

#[repr(C)]
struct ScriptInfo {
    id: u32,
    is_module: u32,
    start_line: i32,
    start_column: i32,
    end_line: i32,
    end_column: i32,
    url: Text,
    source_url: Text,
    source_map_url: Text,
}

#[repr(C)]
struct Hooks {
    parsed: unsafe extern "C" fn(*mut c_void, *mut c_void, *const ScriptInfo),
    dropped: unsafe extern "C" fn(*mut c_void, u32),
    paused: unsafe extern "C" fn(*mut c_void, *mut c_void, u64, u32, u64) -> u32,
    logged: unsafe extern "C" fn(*mut c_void, *mut c_void, u64, u64),
    failed: unsafe extern "C" fn(*mut c_void, *mut c_void, u64, u64),
}

#[repr(C)]
struct PreviewInfo {
    size: u64,
    handle: u32,
    kind: u32,
    class_name: Text,
    text: Text,
}

#[repr(C)]
struct FrameInfo {
    index: u32,
    script: u32,
    line: i32,
    column: i32,
    function: Text,
    url: Text,
}

#[repr(C)]
struct ScopeInfo {
    kind: u32,
    is_local: u32,
    object: u32,
    script: u32,
    line: i32,
    column: i32,
    name: Text,
}

#[repr(C)]
struct VariableInfo {
    name: Text,
    is_read_only: u32,
    is_initialized: u32,
    value: PreviewInfo,
}

#[repr(C)]
struct PropertyInfo {
    name: Text,
    flags: u32,
    getter: u32,
    setter: u32,
    reserved: u32,
    value: PreviewInfo,
}

type Out = *mut c_void;
type TakePreview = unsafe extern "C" fn(Out, *const PreviewInfo);

extern "C" {
    fn rjs_debugger_create(g: *mut c_void, data: *mut c_void, hooks: *const Hooks) -> *mut c_void;
    fn rjs_debugger_close(debugger: *mut c_void);
    fn rjs_debugger_add(debugger: *mut c_void, g: *mut c_void) -> i32;
    fn rjs_debugger_remove(debugger: *mut c_void, g: *mut c_void);
    fn rjs_debugger_modes(debugger: *mut c_void, modes: u32);
    fn rjs_debugger_pause(debugger: *mut c_void, on: i32);
    fn rjs_debugger_post(debugger: *mut c_void, pause: i32);
    fn rjs_debugger_break_here(debugger: *mut c_void) -> i32;
    fn rjs_debugger_bind(
        debugger: *mut c_void,
        id: u32,
        script: u32,
        line: u32,
        column: u32,
        condition: *const u8,
        condition_len: usize,
        log: *const u8,
        log_len: usize,
        at: *mut u32,
    ) -> i32;
    fn rjs_debugger_unbind(debugger: *mut c_void, id: u32);
    fn rjs_debugger_places(
        debugger: *mut c_void,
        script: u32,
        range: *const u32,
        out: Out,
        add: unsafe extern "C" fn(Out, u32, u32),
    ) -> i32;
    fn rjs_debugger_source(
        debugger: *mut c_void,
        script: u32,
        out: Out,
        take: unsafe extern "C" fn(Out, *const Text),
    ) -> i32;
    fn rjs_debugger_pause_number(debugger: *mut c_void) -> u64;
    fn rjs_debugger_is_paused(g: *mut c_void) -> i32;
    fn rjs_debugger_at_rest(g: *mut c_void);
    fn rjs_debugger_frames(
        debugger: *mut c_void,
        pause: u64,
        from: u32,
        limit: u32,
        total: *mut u32,
        out: Out,
        add: unsafe extern "C" fn(Out, *const FrameInfo),
    ) -> i32;
    fn rjs_debugger_async_frames(
        debugger: *mut c_void,
        pause: u64,
        limit: u32,
        out: Out,
        add: unsafe extern "C" fn(Out, *const FrameInfo),
    ) -> i32;
    fn rjs_debugger_this(
        debugger: *mut c_void,
        pause: u64,
        frame: u32,
        out: Out,
        take: TakePreview,
    ) -> i32;
    fn rjs_debugger_scopes(
        debugger: *mut c_void,
        pause: u64,
        frame: u32,
        out: Out,
        add: unsafe extern "C" fn(Out, *const ScopeInfo),
    ) -> i32;
    fn rjs_debugger_variables(
        debugger: *mut c_void,
        pause: u64,
        frame: u32,
        scope: u32,
        limit: u32,
        total: *mut u32,
        out: Out,
        add: unsafe extern "C" fn(Out, *const VariableInfo),
    ) -> i32;
    fn rjs_debugger_set_variable(
        debugger: *mut c_void,
        pause: u64,
        frame: u32,
        scope: u32,
        name: *const u8,
        name_len: usize,
        value: u32,
        error: *mut u64,
    ) -> i32;
    fn rjs_debugger_evaluate(
        debugger: *mut c_void,
        pause: u64,
        frame: u32,
        code: *const u8,
        code_len: usize,
        threw: *mut u32,
        out: Out,
        take: TakePreview,
    ) -> i32;
    fn rjs_debugger_properties(
        debugger: *mut c_void,
        pause: u64,
        value: u32,
        limit: u32,
        total: *mut u32,
        out: Out,
        add: unsafe extern "C" fn(Out, *const PropertyInfo),
        prototype: TakePreview,
    ) -> i32;
    fn rjs_debugger_exception(
        debugger: *mut c_void,
        pause: u64,
        out: Out,
        take: TakePreview,
    ) -> i32;
    fn rjs_debugger_hold(
        debugger: *mut c_void,
        pause: u64,
        value: u64,
        out: Out,
        take: TakePreview,
    ) -> i32;
    fn rjs_debugger_held(debugger: *mut c_void, pause: u64, value: u32, out: *mut u64) -> i32;
}

/// A script of the process: every parse has its own, a file loaded again too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScriptId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BreakpointId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Place {
    pub script: ScriptId,
    pub line: u32,
    pub column: u32,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Script {
    pub id: ScriptId,
    /// The address of the context that parsed it ([`Context::raw`]).
    pub context: usize,
    /// Its `//# sourceURL`, else the URL it was loaded with; empty for script without either.
    pub url: String,
    /// Its `//# sourceMappingURL`, or empty.
    pub source_map_url: String,
    pub is_module: bool,
    pub start: (u32, u32),
    pub end: (u32, u32),
}

/// The scripts a breakpoint is for.
#[derive(Clone)]
pub enum Scripts {
    One(ScriptId),
    /// Every script with this URL: those there are, and each one that is still to load, where the
    /// breakpoint is in place before its first statement runs.
    Url(String),
    /// [`Scripts::Url`] by a rule, for URLs that change with each load.
    Matching(Rc<dyn Fn(&Script) -> bool>),
}

#[derive(Clone)]
pub struct Breakpoint {
    pub scripts: Scripts,
    pub line: u32,
    pub column: u32,
    /// Stops only where this expression is true. One that throws is false, and
    /// [`Handler::breakpoint_failed`] gets the error.
    pub condition: Option<String>,
    /// Makes it a logpoint: never stops, and [`Handler::logged`] gets this expression's value.
    pub log: Option<String>,
}

impl Breakpoint {
    pub fn new(scripts: Scripts, line: u32, column: u32) -> Breakpoint {
        Breakpoint {
            scripts,
            line,
            column,
            condition: None,
            log: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Exceptions {
    #[default]
    None,
    /// Those no script handles. One thrown inside a `new Promise` executor counts as handled, as the
    /// promise takes it.
    Uncaught,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reason {
    Breakpoint(BreakpointId),
    /// [`Pause::exception`] has it.
    Exception,
    DebuggerStatement,
    /// [`Debugger::pause`] or [`Remote::pause`].
    Requested,
    /// [`Debugger::break_here`].
    Here,
    Step,
}

/// How script goes on after a pause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resume {
    Continue,
    Into,
    Over,
    Out,
}

/// What the debugger tells its embedder, on the VM's thread. The methods take `&self`, since a pause
/// lasts as long as the embedder wants and the others can come during it.
pub trait Handler {
    /// A script was parsed and has not run yet. Also called for those already there while a context
    /// is added, as far as a live function is left of them. A breakpoint set from here stops on the
    /// first run if the debugger is active by then ([`Debugger::set_keep_active`]).
    fn script_parsed(&self, _debugger: &Debugger, _script: &Script) {}
    /// A breakpoint found its place in a script that loaded after it was set.
    fn breakpoint_resolved(&self, _debugger: &Debugger, _id: BreakpointId, _place: Place) {}
    /// The value of a logpoint's expression. It is alive for the call.
    fn logged(&self, _context: &Context, _id: BreakpointId, _value: Value) {}
    /// The condition of a breakpoint, or a logpoint's expression, threw this.
    fn breakpoint_failed(&self, _context: &Context, _id: BreakpointId, _error: Value) {}
    /// Script is stopped until this returns. When [`Pause::is_ending`] turns true, return: whatever
    /// the answer, the script then ends or runs on without the debugger.
    fn paused(&self, pause: &Pause) -> Resume;
}

#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Error {
    /// The VM or the context has a debugger already.
    AlreadyAttached,
    /// The debugger was detached, or its VM is gone.
    Detached,
    /// The context belongs to another VM than the debugger's.
    OtherVm,
    /// The pause this belongs to is over.
    Stale,
    /// No such script, or its source is gone.
    NoScript,
    /// Nothing in the script can stop at or after that place.
    NoPlace,
    /// No such frame, scope or value in this pause, or not of a kind that has what was asked.
    BadHandle,
    NoVariable,
    /// A `const`, an import or a function's own name.
    ReadOnly,
    /// The declaration of the variable has not run yet.
    Uninitialized,
    /// Script that ran for the call threw this. It is alive only until script runs again.
    Threw(Value),
    /// [`Remote::stop_evaluation`] or the end of the VM stopped the script.
    Stopped,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Error::AlreadyAttached => "this VM already has a debugger; detach it first",
            Error::Detached => "the debugger is detached; attach a new one",
            Error::OtherVm => {
                "this context runs in another VM; attach a debugger of its own to that one"
            }
            Error::Stale => "script has resumed since; ask again at the current pause",
            Error::NoScript => "there is no such script any more",
            Error::NoPlace => "no statement at or after this place can hold a breakpoint",
            Error::BadHandle => "there is no such frame, scope or object in this pause",
            Error::NoVariable => "the scope has no variable with this name",
            Error::ReadOnly => "the variable is a constant or an import and cannot be set",
            Error::Uninitialized => {
                "the variable is not initialized yet; step past its declaration"
            }
            Error::Threw(_) => "the script threw an exception",
            Error::Stopped => "the script was stopped before it finished",
        })
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

fn check(status: i32) -> Result<()> {
    Err(match status {
        0 => return Ok(()),
        3 => Error::Stale,
        4 => Error::NoPlace,
        5 => Error::AlreadyAttached,
        6 => Error::NoVariable,
        7 => Error::ReadOnly,
        8 => Error::Uninitialized,
        9 => Error::Stopped,
        _ => Error::BadHandle,
    })
}

mod mode {
    pub const WANTED: u32 = 1;
    pub const ALL_EXCEPTIONS: u32 = 2;
    pub const UNCAUGHT_EXCEPTIONS: u32 = 4;
    pub const STATEMENTS: u32 = 8;
    pub const SUPPRESSED: u32 = 16;
}

/// Ids up to here are the engine's special breakpoints.
const LAST_SPECIAL: u32 = 15;
const OCCUPIED: i32 = 5;

/// A breakpoint in one script.
struct Location {
    /// What the engine knows it by.
    id: u32,
    breakpoint: BreakpointId,
    place: Place,
    /// False while the breakpoints are off, or another breakpoint has the place.
    bound: Cell<bool>,
}

#[derive(Default)]
struct State {
    scripts: BTreeMap<ScriptId, Rc<Script>>,
    breakpoints: BTreeMap<BreakpointId, Rc<Breakpoint>>,
    locations: Vec<Rc<Location>>,
    contexts: Vec<usize>,
    last_id: u32,
}

struct Inner {
    /// Null once closed.
    raw: Cell<*mut c_void>,
    vm: *mut c_void,
    remote: Arc<Mutex<usize>>,
    handler: Box<dyn Handler>,
    state: RefCell<State>,
    exceptions: Cell<Exceptions>,
    statements: Cell<bool>,
    keep_active: Cell<bool>,
    suppressed: Cell<bool>,
    breakpoints_off: Cell<bool>,
}

thread_local! {
    static DEBUGGERS: RefCell<Vec<Weak<Inner>>> = const { RefCell::new(Vec::new()) };
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.close();
    }
}

impl Inner {
    fn close(&self) {
        let raw = self.raw.replace(core::ptr::null_mut());
        if raw.is_null() {
            return;
        }
        *lock(&self.remote) = 0;
        // SAFETY: made by `rjs_debugger_create`, closed once, and its VM is alive: `forget` closes
        // it before the VM's last context goes.
        unsafe { rjs_debugger_close(raw) };
    }

    fn raw(&self) -> Result<*mut c_void> {
        let raw = self.raw.get();
        if raw.is_null() {
            Err(Error::Detached)
        } else {
            Ok(raw)
        }
    }
}

fn lock(remote: &Mutex<usize>) -> MutexGuard<'_, usize> {
    remote
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Attached to a VM until [`Debugger::detach`], or until the last clone is dropped.
#[derive(Clone)]
pub struct Debugger {
    inner: Rc<Inner>,
}

impl Debugger {
    /// Attaches to the VM of `context` and to `context`, whose scripts `handler` hears of before this
    /// returns.
    pub fn attach(context: &Context, handler: impl Handler + 'static) -> Result<Debugger> {
        let inner = Rc::new(Inner {
            raw: Cell::new(core::ptr::null_mut()),
            // SAFETY: a live context of this thread.
            vm: unsafe { crate::capi::JSContextGetGroup(context.raw()) },
            remote: Arc::new(Mutex::new(0)),
            handler: Box::new(handler),
            state: RefCell::default(),
            exceptions: Cell::default(),
            statements: Cell::default(),
            keep_active: Cell::default(),
            suppressed: Cell::default(),
            breakpoints_off: Cell::default(),
        });
        inner.state.borrow_mut().last_id = LAST_SPECIAL;
        const HOOKS: Hooks = Hooks {
            parsed,
            dropped,
            paused,
            logged,
            failed,
        };
        // SAFETY: a live context of this thread. `Inner` closes the debugger before it goes away, so
        // the pointer the hooks get is good.
        let raw = unsafe {
            rjs_debugger_create(context.raw(), Rc::as_ptr(&inner) as *mut c_void, &HOOKS)
        };
        if raw.is_null() {
            return Err(Error::AlreadyAttached);
        }
        inner.raw.set(raw);
        *lock(&inner.remote) = raw as usize;
        DEBUGGERS.with_borrow_mut(|all| {
            all.retain(|known| known.strong_count() > 0);
            all.push(Rc::downgrade(&inner));
        });
        let debugger = Debugger { inner };
        debugger.add_context(context)?;
        Ok(debugger)
    }

    /// Another context of the same VM: a realm, or one that shares the heap.
    pub fn add_context(&self, context: &Context) -> Result<()> {
        let g = context.raw();
        let raw = self.inner.raw()?;
        self.inner.state.borrow_mut().contexts.push(g as usize);
        // SAFETY: a live debugger and a live context, both of this thread.
        let status = unsafe { rjs_debugger_add(raw, g) };
        if status != 0 {
            let mut state = self.inner.state.borrow_mut();
            let last = state
                .contexts
                .iter()
                .rposition(|&known| known == g as usize);
            last.map(|at| state.contexts.remove(at));
        }
        match status {
            0 => Ok(()),
            OCCUPIED => Err(Error::AlreadyAttached),
            _ => Err(Error::OtherVm),
        }
    }

    /// Lets go of one context. Its scripts keep their ids, but nothing stops in them.
    pub fn remove_context(&self, context: &Context) -> Result<()> {
        let raw = self.inner.raw()?;
        let g = context.raw();
        let mut state = self.inner.state.borrow_mut();
        let Some(at) = state.contexts.iter().position(|&known| known == g as usize) else {
            return Ok(());
        };
        state.contexts.remove(at);
        drop(state);
        // SAFETY: as in `add_context`.
        unsafe { rjs_debugger_remove(raw, g) };
        Ok(())
    }

    /// Ends debugging: a pause under way continues, and every handle and clone answers
    /// [`Error::Detached`] or [`Error::Stale`] from here on.
    pub fn detach(&self) {
        self.inner.close();
    }

    pub fn is_attached(&self) -> bool {
        !self.inner.raw.get().is_null()
    }

    /// For other threads.
    pub fn remote(&self) -> Remote {
        Remote(self.inner.remote.clone())
    }

    /// The pause the VM is stopped at.
    pub fn current_pause(&self) -> Option<Pause> {
        let raw = self.inner.raw().ok()?;
        // SAFETY: a live debugger of this thread.
        let number = unsafe { rjs_debugger_pause_number(raw) };
        (number != 0).then(|| Pause {
            debugger: self.clone(),
            number,
            reason: PAUSE.get().1,
            context: PAUSE.get().0,
        })
    }

    // -- scripts ------------------------------------------------------------------------------

    pub fn scripts(&self) -> Vec<Rc<Script>> {
        self.inner
            .state
            .borrow()
            .scripts
            .values()
            .cloned()
            .collect()
    }

    pub fn script(&self, id: ScriptId) -> Option<Rc<Script>> {
        self.inner.state.borrow().scripts.get(&id).cloned()
    }

    pub fn source(&self, id: ScriptId) -> Result<String> {
        unsafe extern "C" fn take(out: Out, text: *const Text) {
            *out.cast::<String>() = (*text).read();
        }
        let mut source = String::new();
        // SAFETY: `take` writes the string during the call.
        let known =
            unsafe { rjs_debugger_source(self.inner.raw()?, id.0, (&raw mut source).cast(), take) };
        if known != 0 {
            Ok(source)
        } else {
            Err(Error::NoScript)
        }
    }

    /// The places in `from..to` of a script where a breakpoint can be, in order.
    pub fn places(&self, id: ScriptId, from: (u32, u32), to: (u32, u32)) -> Result<Vec<Place>> {
        unsafe extern "C" fn add(out: Out, line: u32, column: u32) {
            (*out.cast::<Vec<(u32, u32)>>()).push((line, column));
        }
        let mut places: Vec<(u32, u32)> = Vec::new();
        let limit = |n: u32| n.min(i32::MAX as u32);
        let range = [limit(from.0), limit(from.1), limit(to.0), limit(to.1)];
        // SAFETY: `add` fills the vector during the call; the range has the four numbers it reads.
        let status = unsafe {
            rjs_debugger_places(
                self.inner.raw()?,
                id.0,
                range.as_ptr(),
                (&raw mut places).cast(),
                add,
            )
        };
        if status != 0 {
            return Err(Error::NoScript);
        }
        let place = |(line, column)| Place {
            script: id,
            line,
            column,
        };
        Ok(places.into_iter().map(place).collect())
    }

    // -- breakpoints ----------------------------------------------------------------------------

    /// Sets a breakpoint and says where it is in the scripts there are: at the first place at or
    /// after the one asked for where the engine can stop. Where another breakpoint already has that
    /// place, the older one counts until it is removed.
    ///
    /// Only for [`Scripts::One`] is it an error that there is no such script or place.
    pub fn set_breakpoint(&self, breakpoint: Breakpoint) -> Result<(BreakpointId, Vec<Place>)> {
        self.inner.raw()?;
        let one = matches!(breakpoint.scripts, Scripts::One(_));
        let breakpoint = Rc::new(breakpoint);
        let id = {
            let mut state = self.inner.state.borrow_mut();
            state.last_id += 1;
            let id = BreakpointId(state.last_id);
            state.breakpoints.insert(id, breakpoint.clone());
            id
        };
        let mut places = Vec::new();
        let mut failure = one.then_some(Error::NoScript);
        for script in self.scripts() {
            if !matches(&breakpoint, &script) {
                continue;
            }
            match self.locate(id, &breakpoint, script.id) {
                Ok(place) => {
                    failure = None;
                    places.push(place);
                }
                Err(error) if one => failure = Some(error),
                Err(_) => {}
            }
        }
        if let Some(error) = failure {
            self.inner.state.borrow_mut().breakpoints.remove(&id);
            return Err(error);
        }
        self.apply_modes();
        Ok((id, places))
    }

    /// False if there is no such breakpoint.
    pub fn remove_breakpoint(&self, id: BreakpointId) -> bool {
        let gone: Vec<Rc<Location>> = {
            let mut state = self.inner.state.borrow_mut();
            if state.breakpoints.remove(&id).is_none() {
                return false;
            }
            let (gone, kept) = std::mem::take(&mut state.locations)
                .into_iter()
                .partition(|location| location.breakpoint == id);
            state.locations = kept;
            gone
        };
        for location in &gone {
            self.unbind(location);
        }
        self.bind_waiting();
        self.apply_modes();
        true
    }

    /// Where a breakpoint is, in every script that has it.
    pub fn breakpoint_places(&self, id: BreakpointId) -> Vec<Place> {
        let state = self.inner.state.borrow();
        let mine = state.locations.iter().filter(|at| at.breakpoint == id);
        mine.map(|at| at.place).collect()
    }

    /// Off, breakpoints keep their places and do not stop; exceptions, `debugger` statements and
    /// requests do.
    pub fn set_breakpoints_enabled(&self, enabled: bool) {
        if self.inner.breakpoints_off.replace(!enabled) != enabled {
            return;
        }
        if enabled {
            self.bind_waiting();
        } else {
            let all = self.inner.state.borrow().locations.clone();
            for location in &all {
                self.unbind(location);
            }
        }
        self.apply_modes();
    }

    fn locate(
        &self,
        breakpoint: BreakpointId,
        details: &Breakpoint,
        script: ScriptId,
    ) -> Result<Place> {
        let raw = self.inner.raw()?;
        let id = {
            let mut state = self.inner.state.borrow_mut();
            state.last_id += 1;
            state.last_id
        };
        let mut place = Place {
            script,
            line: details.line,
            column: details.column,
        };
        let status = bind(raw, id, details, &mut place);
        if status != 0 && status != OCCUPIED {
            return Err(match check(status) {
                Err(Error::NoVariable) => Error::NoScript,
                other => other.err().unwrap_or(Error::NoPlace),
            });
        }
        let location = Rc::new(Location {
            id,
            breakpoint,
            place,
            bound: Cell::new(status == 0),
        });
        if self.inner.breakpoints_off.get() {
            self.unbind(&location);
        }
        self.inner.state.borrow_mut().locations.push(location);
        Ok(place)
    }

    fn unbind(&self, location: &Location) {
        if location.bound.replace(false) {
            if let Ok(raw) = self.inner.raw() {
                // SAFETY: a live debugger of this thread.
                unsafe { rjs_debugger_unbind(raw, location.id) };
            }
        }
    }

    fn bind_waiting(&self) {
        let (Ok(raw), false) = (self.inner.raw(), self.inner.breakpoints_off.get()) else {
            return;
        };
        let state = self.inner.state.borrow();
        let waiting: Vec<_> = state
            .locations
            .iter()
            .filter(|location| !location.bound.get())
            .filter_map(|location| {
                let details = state.breakpoints.get(&location.breakpoint)?;
                Some((location.clone(), details.clone()))
            })
            .collect();
        drop(state);
        for (location, details) in waiting {
            let mut place = location.place;
            location
                .bound
                .set(bind(raw, location.id, &details, &mut place) == 0);
        }
    }

    // -- what to stop for -------------------------------------------------------------------------

    /// Running out of memory or of stack never stops.
    pub fn set_pause_on_exceptions(&self, exceptions: Exceptions) {
        self.inner.exceptions.set(exceptions);
        self.apply_modes();
    }

    /// Off when attached.
    pub fn set_pause_on_debugger_statements(&self, on: bool) {
        self.inner.statements.set(on);
        self.apply_modes();
    }

    /// Nothing stops while this is on: the program runs as if every breakpoint were off.
    pub fn set_pauses_suppressed(&self, suppressed: bool) {
        self.inner.suppressed.set(suppressed);
        self.apply_modes();
    }

    /// Keeps the VM compiling with hooks, at their cost, though there is nothing to stop for yet: for
    /// breakpoints that [`Handler::script_parsed`] sets, for steps after [`Debugger::break_here`], and
    /// for a pause request that must reach code already running.
    pub fn set_keep_active(&self, keep: bool) {
        self.inner.keep_active.set(keep);
        self.apply_modes();
    }

    fn apply_modes(&self) {
        let inner = &self.inner;
        let Ok(raw) = inner.raw() else { return };
        let breakpoints =
            !inner.breakpoints_off.get() && !inner.state.borrow().breakpoints.is_empty();
        let mut modes = match inner.exceptions.get() {
            Exceptions::None => 0,
            Exceptions::Uncaught => mode::UNCAUGHT_EXCEPTIONS,
            Exceptions::All => mode::ALL_EXCEPTIONS,
        };
        for (on, bit) in [
            (inner.keep_active.get() || breakpoints, mode::WANTED),
            (inner.statements.get(), mode::STATEMENTS),
            (inner.suppressed.get(), mode::SUPPRESSED),
        ] {
            if on {
                modes |= bit;
            }
        }
        // SAFETY: a live debugger of this thread.
        unsafe { rjs_debugger_modes(raw, modes) };
    }

    /// Stops at the next statement of the VM. With no script running, that is the first one of its
    /// next task. Code that runs while the debugger is not active has no hooks to stop at: the
    /// request then waits for the next task too.
    pub fn pause(&self) {
        if let Ok(raw) = self.inner.raw() {
            // SAFETY: a live debugger of this thread.
            unsafe { rjs_debugger_pause(raw, 1) };
        }
    }

    pub fn cancel_pause(&self) {
        if let Ok(raw) = self.inner.raw() {
            // SAFETY: a live debugger of this thread.
            unsafe { rjs_debugger_pause(raw, 0) };
        }
    }

    /// Stops right here, inside the host function that calls this, and returns when script may go on.
    /// False if it did not stop: no script is running, compiled code called the function, the VM is
    /// paused already or pauses are suppressed.
    pub fn break_here(&self) -> bool {
        // SAFETY: a live debugger of this thread.
        self.inner
            .raw()
            .is_ok_and(|raw| unsafe { rjs_debugger_break_here(raw) != 0 })
    }
}

fn matches(breakpoint: &Breakpoint, script: &Script) -> bool {
    match &breakpoint.scripts {
        Scripts::One(id) => *id == script.id,
        Scripts::Url(url) => !url.is_empty() && *url == script.url,
        Scripts::Matching(rule) => rule(script),
    }
}

fn bind(raw: *mut c_void, id: u32, details: &Breakpoint, place: &mut Place) -> i32 {
    fn parts(text: &Option<String>) -> (*const u8, usize) {
        let text = text.as_deref().filter(|text| !text.is_empty());
        text.map_or((core::ptr::null(), 0), |text| (text.as_ptr(), text.len()))
    }
    let (condition, condition_len) = parts(&details.condition);
    let (log, log_len) = parts(&details.log);
    let mut at = [place.line, place.column];
    // SAFETY: a live debugger of this thread; the strings outlive the call.
    let status = unsafe {
        rjs_debugger_bind(
            raw,
            id,
            place.script.0,
            place.line,
            place.column,
            condition,
            condition_len,
            log,
            log_len,
            at.as_mut_ptr(),
        )
    };
    (place.line, place.column) = (at[0], at[1]);
    status
}

/// Reaches a debugger from any thread. Without effect once it is detached.
#[derive(Clone)]
pub struct Remote(Arc<Mutex<usize>>);

impl Remote {
    fn post(&self, pause: i32) -> bool {
        let debugger = lock(&self.0);
        if *debugger == 0 {
            return false;
        }
        // SAFETY: closing takes this lock first, so the debugger and its VM are alive.
        unsafe { rjs_debugger_post(*debugger as *mut c_void, pause) };
        true
    }

    /// [`Debugger::pause`]. Wakes nothing: a thread that waits for work stops at its next task.
    pub fn pause(&self) -> bool {
        self.post(1)
    }

    /// Ends the script a paused VM is running for [`Pause::evaluate`] or [`Pause::set_variable`],
    /// which then answers [`Error::Stopped`], or a condition or logpoint, which counts as false. The
    /// pause goes on, and with nothing to end this does nothing.
    pub fn stop_evaluation(&self) -> bool {
        self.post(0)
    }
}

/// `context` runs in a VM that is stopped at a pause or evaluates a breakpoint's condition: nothing
/// may call into it but [`Pause`].
pub fn is_paused(context: &Context) -> bool {
    // SAFETY: a live context of this thread.
    unsafe { rjs_debugger_is_paused(context.raw()) != 0 }
}

/// For the pump: true if the VM of `g` is paused. Else picks up what waited for a VM at rest.
///
/// # Safety
/// `g` is a live context of this thread.
pub(crate) unsafe fn blocks_pump(g: *mut c_void) -> bool {
    if rjs_debugger_is_paused(g) != 0 {
        return true;
    }
    rjs_debugger_at_rest(g);
    false
}

/// `g` is about to be released, and its VM is still alive.
pub(crate) fn forget(g: *mut c_void) {
    let all: Vec<Rc<Inner>> =
        DEBUGGERS.with_borrow(|all| all.iter().filter_map(Weak::upgrade).collect());
    // SAFETY: `g` is alive.
    let vm = unsafe { crate::capi::JSContextGetGroup(g) };
    for inner in all {
        let mut state = inner.state.borrow_mut();
        let known = state.contexts.iter().position(|&known| known == g as usize);
        // Without contexts nothing else tells that its VM may go now.
        let emptied = state.contexts.is_empty() && inner.vm == vm;
        if known.is_none() && !emptied {
            continue;
        }
        known.map(|at| state.contexts.remove(at));
        let last = state.contexts.is_empty();
        drop(state);
        if last {
            inner.close();
        } else if let Ok(raw) = inner.raw() {
            // SAFETY: both are alive.
            unsafe { rjs_debugger_remove(raw, g) };
        }
    }
}

// -- the engine's calls -----------------------------------------------------------------------------

thread_local! {
    /// The pause of the hook that runs, for [`Debugger::current_pause`].
    static PAUSE: Cell<(usize, Reason)> = const { Cell::new((0, Reason::Step)) };
}

/// The debugger a hook is for, held through the call: the embedder may let go of its own.
///
/// # Safety
/// `data` is what `rjs_debugger_create` was given, and the debugger is not closed.
unsafe fn debugger_of(data: *mut c_void) -> Debugger {
    let inner = data.cast_const().cast::<Inner>();
    Rc::increment_strong_count(inner);
    Debugger {
        inner: Rc::from_raw(inner),
    }
}

/// A panic must not unwind into the engine.
fn guarded<R>(call: impl FnOnce() -> R) -> R {
    struct Abort;
    impl Drop for Abort {
        fn drop(&mut self) {
            if std::thread::panicking() {
                std::process::abort();
            }
        }
    }
    let _abort = Abort;
    call()
}

unsafe extern "C" fn parsed(data: *mut c_void, g: *mut c_void, info: *const ScriptInfo) {
    let debugger = debugger_of(data);
    let info = &*info;
    let named = info.source_url.read();
    let at = |line: i32, column: i32| (line.max(0) as u32, column.max(0) as u32);
    let script = Rc::new(Script {
        id: ScriptId(info.id),
        context: g as usize,
        url: if named.is_empty() {
            info.url.read()
        } else {
            named
        },
        source_map_url: info.source_map_url.read(),
        is_module: info.is_module != 0,
        start: at(info.start_line, info.start_column),
        end: at(info.end_line, info.end_column),
    });
    guarded(|| {
        let known: Vec<_> = {
            let mut state = debugger.inner.state.borrow_mut();
            state.scripts.insert(script.id, script.clone());
            state
                .breakpoints
                .iter()
                .map(|(id, breakpoint)| (*id, breakpoint.clone()))
                .collect()
        };
        debugger.inner.handler.script_parsed(&debugger, &script);
        for (id, breakpoint) in known {
            let still = debugger.inner.state.borrow().breakpoints.contains_key(&id);
            if !still || !matches(&breakpoint, &script) {
                continue;
            }
            if let Ok(place) = debugger.locate(id, &breakpoint, script.id) {
                let handler = &debugger.inner.handler;
                handler.breakpoint_resolved(&debugger, id, place);
            }
        }
    });
}

unsafe extern "C" fn dropped(data: *mut c_void, script: u32) {
    let debugger = debugger_of(data);
    let script = ScriptId(script);
    let gone: Vec<Rc<Location>> = {
        let mut state = debugger.inner.state.borrow_mut();
        state.scripts.remove(&script);
        let (gone, kept) = std::mem::take(&mut state.locations)
            .into_iter()
            .partition(|location| location.place.script == script);
        state.locations = kept;
        gone
    };
    for location in &gone {
        debugger.unbind(location);
    }
}

unsafe extern "C" fn paused(
    data: *mut c_void,
    g: *mut c_void,
    number: u64,
    reason: u32,
    breakpoint: u64,
) -> u32 {
    let debugger = debugger_of(data);
    let reason = match reason {
        1 => debugger
            .breakpoint_of(breakpoint)
            .map_or(Reason::Step, Reason::Breakpoint),
        2 => Reason::Exception,
        3 => Reason::DebuggerStatement,
        4 => Reason::Requested,
        5 => Reason::Here,
        _ => Reason::Step,
    };
    let _clock = crate::realm::hold_deadlines(g);
    let outer = PAUSE.replace((g as usize, reason));
    let pause = Pause {
        debugger: debugger.clone(),
        number,
        reason,
        context: g as usize,
    };
    let resume = guarded(|| debugger.inner.handler.paused(&pause));
    PAUSE.set(outer);
    match resume {
        Resume::Continue => 0,
        Resume::Into => 1,
        Resume::Over => 2,
        Resume::Out => 3,
    }
}

unsafe extern "C" fn logged(data: *mut c_void, g: *mut c_void, id: u64, value: u64) {
    let debugger = debugger_of(data);
    if let Some(id) = debugger.breakpoint_of(id) {
        let context = Context::from_raw(g);
        guarded(|| debugger.inner.handler.logged(&context, id, Value(value)));
    }
}

unsafe extern "C" fn failed(data: *mut c_void, g: *mut c_void, id: u64, error: u64) {
    let debugger = debugger_of(data);
    if let Some(id) = debugger.breakpoint_of(id) {
        let context = Context::from_raw(g);
        let handler = &debugger.inner.handler;
        guarded(|| handler.breakpoint_failed(&context, id, Value(error)));
    }
}

impl Debugger {
    fn breakpoint_of(&self, engine_id: u64) -> Option<BreakpointId> {
        let state = self.inner.state.borrow();
        let location = state
            .locations
            .iter()
            .find(|location| u64::from(location.id) == engine_id)?;
        Some(location.breakpoint)
    }
}

// -- a pause ------------------------------------------------------------------------------------------

/// A frame of one pause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FrameId {
    pause: u64,
    index: u32,
}

/// A scope of one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScopeId {
    frame: FrameId,
    index: u32,
}

/// A value of one pause, kept alive through it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ValueId {
    pause: u64,
    index: u32,
}

macro_rules! numbered {
    ($($name:ident { $($path:ident).+ }),*) => {$(
        impl $name {
            /// The pause it belongs to and its place there, for a protocol that names it by number.
            pub fn to_parts(self) -> (u64, u32) {
                (self.$($path).+, self.index)
            }
        }
    )*};
}
numbered!(FrameId { pause }, ValueId { pause });

impl FrameId {
    /// The frame [`FrameId::to_parts`] came from. One that never was, or no longer is, answers with
    /// an error where it is used.
    pub fn from_parts(pause: u64, index: u32) -> FrameId {
        FrameId { pause, index }
    }

    /// Its `index`th scope, as [`Pause::scopes`] lists them.
    pub fn scope(self, index: u32) -> ScopeId {
        ScopeId { frame: self, index }
    }
}

impl ValueId {
    /// As [`FrameId::from_parts`].
    pub fn from_parts(pause: u64, index: u32) -> ValueId {
        ValueId { pause, index }
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Frame {
    pub id: FrameId,
    /// Empty for a function without a name; `global code`, `module code` or `eval code` outside of
    /// functions.
    pub function: String,
    pub script: Option<ScriptId>,
    pub line: u32,
    pub column: u32,
}

/// A function that is suspended at an `await` for the frame before it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AsyncFrame {
    pub function: String,
    pub url: String,
    pub script: Option<ScriptId>,
    /// Where it waits, when the engine still knows.
    pub at: Option<(u32, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScopeKind {
    /// A function's variables, or its parameters.
    Closure,
    Block,
    Catch,
    With,
    /// The name of a function expression.
    FunctionName,
    Module,
    /// Top-level `let`, `const` and `class` of classic scripts.
    Script,
    Global,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Scope {
    pub id: ScopeId,
    pub kind: ScopeKind,
    /// It is one of the frame's own function, not one that function is nested in.
    pub is_local: bool,
    /// The function it belongs to, when the engine knows.
    pub name: String,
    pub at: Option<Place>,
    /// The object behind a [`ScopeKind::With`] or [`ScopeKind::Global`] scope: its variables are
    /// the [`Pause::properties`] of this.
    pub object: Option<ValueId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    Undefined,
    Null,
    Boolean,
    Number,
    String,
    Symbol,
    BigInt,
    Function,
    Object,
}

/// A short description of a value, made without running any script.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Preview {
    pub id: ValueId,
    pub kind: Kind,
    /// An object's class: `Map`, `Proxy`, the name of its constructor.
    pub class_name: String,
    /// A primitive as text, a function's name or an error's message, at most 200 characters. Empty
    /// for a very large BigInt.
    pub text: String,
    /// The length of a string, an array or a typed array.
    pub size: u64,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Variable {
    pub name: String,
    /// `None` before its declaration ran.
    pub value: Option<Preview>,
    pub is_read_only: bool,
}

/// At most as many as asked for, and how many there are.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Page<T> {
    pub list: Vec<T>,
    pub total: u32,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum PropertyValue {
    Data(Preview),
    /// Not called.
    Accessor {
        getter: Option<ValueId>,
        setter: Option<ValueId>,
    },
    /// Computed by the engine or the host when script reads it. Not read.
    Native,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Property {
    pub name: String,
    pub value: PropertyValue,
    pub is_symbol: bool,
    /// Not a property but a slot of the object: a Proxy's target and handler.
    pub is_internal: bool,
    pub is_enumerable: bool,
    pub is_writable: bool,
    pub is_configurable: bool,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Properties {
    pub list: Vec<Property>,
    pub total: u32,
    /// `None` where only script could answer.
    pub prototype: Option<Preview>,
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Evaluated {
    pub value: Preview,
    /// `value` is what the script threw.
    pub threw: bool,
}

/// Script that is stopped. A clone may outlive the pause; it and everything read through it then
/// answer [`Error::Stale`].
#[derive(Clone)]
pub struct Pause {
    debugger: Debugger,
    number: u64,
    reason: Reason,
    context: usize,
}

struct Previews {
    pause: u64,
    list: Vec<Preview>,
}

/// # Safety
/// `out` is a `Previews`, and `info` with its texts is alive for the call.
unsafe extern "C" fn take_preview(out: Out, info: *const PreviewInfo) {
    let out = &mut *out.cast::<Previews>();
    let preview = read_preview(out.pause, &*info);
    out.list.push(preview);
}

unsafe fn read_preview(pause: u64, info: &PreviewInfo) -> Preview {
    Preview {
        id: ValueId {
            pause,
            index: info.handle,
        },
        kind: match info.kind {
            0 => Kind::Undefined,
            1 => Kind::Null,
            2 => Kind::Boolean,
            3 => Kind::Number,
            4 => Kind::String,
            5 => Kind::Symbol,
            6 => Kind::BigInt,
            7 => Kind::Function,
            _ => Kind::Object,
        },
        class_name: info.class_name.read(),
        text: info.text.read(),
        size: info.size,
    }
}

fn at(line: i32, column: i32) -> Option<(u32, u32)> {
    Some((u32::try_from(line).ok()?, u32::try_from(column).ok()?))
}

fn script_id(id: u32) -> Option<ScriptId> {
    (id != 0).then_some(ScriptId(id))
}

impl Pause {
    pub fn debugger(&self) -> &Debugger {
        &self.debugger
    }

    /// Counts up from 1 with every pause of the debugger.
    pub fn number(&self) -> u64 {
        self.number
    }

    pub fn reason(&self) -> Reason {
        self.reason
    }

    /// The address of the context whose script is stopped ([`Context::raw`]).
    pub fn context(&self) -> usize {
        self.context
    }

    /// The VM is being terminated, or the debugger was detached or lost the paused context:
    /// [`Handler::paused`] should return. A thread that waits is woken by whoever does any of it, as
    /// [`crate::agent::TerminationHandle`] says.
    pub fn is_ending(&self) -> bool {
        // SAFETY: script of this context is on the stack below while the pause is current.
        self.raw().is_err()
            || !self
                .debugger
                .inner
                .state
                .borrow()
                .contexts
                .contains(&self.context)
            || unsafe { crate::agent::terminating(self.context as *mut c_void) }
    }

    fn raw(&self) -> Result<*mut c_void> {
        let raw = self.debugger.inner.raw()?;
        // SAFETY: a live debugger of this thread.
        if unsafe { rjs_debugger_pause_number(raw) } != self.number {
            return Err(Error::Stale);
        }
        Ok(raw)
    }

    fn own(&self, pause: u64) -> Result<*mut c_void> {
        if pause != self.number {
            return Err(Error::Stale);
        }
        self.raw()
    }

    fn preview(&self, call: impl FnOnce(Out, TakePreview) -> i32) -> Result<Option<Preview>> {
        let mut out = Previews {
            pause: self.number,
            list: Vec::new(),
        };
        check(call((&raw mut out).cast(), take_preview))?;
        Ok(out.list.pop())
    }

    /// The calls on the stack, the innermost first, `limit` of them from the `from`th. Functions of
    /// the engine, host functions and natively compiled code are left out.
    pub fn frames(&self, from: u32, limit: u32) -> Result<Page<Frame>> {
        struct Frames(u64, Vec<Frame>);
        unsafe extern "C" fn add(out: Out, info: *const FrameInfo) {
            let (out, info) = (&mut *out.cast::<Frames>(), &*info);
            out.1.push(Frame {
                id: FrameId {
                    pause: out.0,
                    index: info.index,
                },
                function: info.function.read(),
                script: script_id(info.script),
                line: info.line.max(0) as u32,
                column: info.column.max(0) as u32,
            });
        }
        let raw = self.raw()?;
        let mut out = Frames(self.number, Vec::new());
        let mut total = 0;
        // SAFETY: a live debugger at this pause; `add` fills `out` during the call.
        check(unsafe {
            rjs_debugger_frames(
                raw,
                self.number,
                from,
                limit,
                &mut total,
                (&raw mut out).cast(),
                add,
            )
        })?;
        Ok(Page { list: out.1, total })
    }

    /// The functions that wait, each for the one before it, for the outermost frame's promise.
    pub fn async_frames(&self, limit: u32) -> Result<Vec<AsyncFrame>> {
        unsafe extern "C" fn add(out: Out, info: *const FrameInfo) {
            let info = &*info;
            (*out.cast::<Vec<AsyncFrame>>()).push(AsyncFrame {
                function: info.function.read(),
                url: info.url.read(),
                script: script_id(info.script),
                at: at(info.line, info.column),
            });
        }
        let raw = self.raw()?;
        let mut out: Vec<AsyncFrame> = Vec::new();
        // SAFETY: as in `frames`.
        check(unsafe {
            rjs_debugger_async_frames(raw, self.number, limit, (&raw mut out).cast(), add)
        })?;
        Ok(out)
    }

    pub fn this(&self, frame: FrameId) -> Result<Preview> {
        let raw = self.own(frame.pause)?;
        // SAFETY: as in `frames`.
        let this = self.preview(|out, take| unsafe {
            rjs_debugger_this(raw, self.number, frame.index, out, take)
        })?;
        this.ok_or(Error::BadHandle)
    }

    /// The scopes a frame sees, the innermost first.
    pub fn scopes(&self, frame: FrameId) -> Result<Vec<Scope>> {
        struct Scopes(FrameId, Vec<Scope>);
        unsafe extern "C" fn add(out: Out, info: *const ScopeInfo) {
            let (out, info) = (&mut *out.cast::<Scopes>(), &*info);
            let pause = out.0.pause;
            let place = script_id(info.script).zip(at(info.line, info.column));
            out.1.push(Scope {
                id: out.0.scope(out.1.len() as u32),
                kind: match info.kind {
                    0 => ScopeKind::Closure,
                    1 => ScopeKind::Block,
                    2 => ScopeKind::Catch,
                    3 => ScopeKind::With,
                    4 => ScopeKind::FunctionName,
                    5 => ScopeKind::Module,
                    6 => ScopeKind::Script,
                    _ => ScopeKind::Global,
                },
                is_local: info.is_local != 0,
                name: info.name.read(),
                at: place.map(|(script, (line, column))| Place {
                    script,
                    line,
                    column,
                }),
                object: (info.object != 0).then_some(ValueId {
                    pause,
                    index: info.object,
                }),
            });
        }
        let raw = self.own(frame.pause)?;
        let mut out = Scopes(frame, Vec::new());
        // SAFETY: as in `frames`.
        check(unsafe {
            rjs_debugger_scopes(raw, self.number, frame.index, (&raw mut out).cast(), add)
        })?;
        Ok(out.1)
    }

    /// The variables of a scope in the order of their declaration, `limit` at most.
    /// [`Error::BadHandle`] for a scope with a [`Scope::object`].
    pub fn variables(&self, scope: ScopeId, limit: u32) -> Result<Page<Variable>> {
        struct Variables(u64, Vec<Variable>);
        unsafe extern "C" fn add(out: Out, info: *const VariableInfo) {
            let (out, info) = (&mut *out.cast::<Variables>(), &*info);
            let value = read_preview(out.0, &info.value);
            out.1.push(Variable {
                name: info.name.read(),
                value: (info.is_initialized != 0).then_some(value),
                is_read_only: info.is_read_only != 0,
            });
        }
        let raw = self.own(scope.frame.pause)?;
        let mut out = Variables(self.number, Vec::new());
        let mut total = 0;
        // SAFETY: as in `frames`.
        check(unsafe {
            rjs_debugger_variables(
                raw,
                self.number,
                scope.frame.index,
                scope.index,
                limit,
                &mut total,
                (&raw mut out).cast(),
                add,
            )
        })?;
        Ok(Page { list: out.1, total })
    }

    /// Sets a variable the scope has. On an object scope this can run a setter.
    pub fn set_variable(&self, scope: ScopeId, name: &str, value: ValueId) -> Result<()> {
        let raw = self.own(scope.frame.pause)?;
        self.own(value.pause)?;
        let mut error = 0;
        // SAFETY: a live debugger at this pause; the name outlives the call.
        let status = unsafe {
            rjs_debugger_set_variable(
                raw,
                self.number,
                scope.frame.index,
                scope.index,
                name.as_ptr(),
                name.len(),
                value.index,
                &mut error,
            )
        };
        match status {
            1 => Err(Error::Threw(Value(error))),
            status => check(status),
        }
    }

    /// Runs `code` as if it stood in the frame, with its variables and its `this`. Breakpoints do not
    /// stop in what it calls, and the promise jobs it queues wait for the end of the pause. It has no
    /// time limit: see [`Remote::stop_evaluation`].
    pub fn evaluate(&self, frame: FrameId, code: &str) -> Result<Evaluated> {
        let raw = self.own(frame.pause)?;
        let mut threw = 0;
        // SAFETY: a live debugger at this pause; the code outlives the call.
        let value = self.preview(|out, take| unsafe {
            rjs_debugger_evaluate(
                raw,
                self.number,
                frame.index,
                code.as_ptr(),
                code.len(),
                &mut threw,
                out,
                take,
            )
        })?;
        Ok(Evaluated {
            value: value.ok_or(Error::BadHandle)?,
            threw: threw != 0,
        })
    }

    /// What was thrown, at a pause for [`Reason::Exception`].
    pub fn exception(&self) -> Result<Option<Preview>> {
        let raw = self.raw()?;
        // SAFETY: as in `frames`.
        self.preview(|out, take| unsafe { rjs_debugger_exception(raw, self.number, out, take) })
    }

    /// Own properties of an object, `limit` at most, the elements of an array first. Runs no script:
    /// getters are shown and not called, a Proxy shows its target and handler.
    pub fn properties(&self, object: ValueId, limit: u32) -> Result<Properties> {
        struct Found {
            // First, so that this is a `Previews` for the prototype.
            prototype: Previews,
            list: Vec<Property>,
        }
        unsafe extern "C" fn prototype(out: Out, info: *const PreviewInfo) {
            take_preview((&raw mut (*out.cast::<Found>()).prototype).cast(), info);
        }
        unsafe extern "C" fn add(out: Out, info: *const PropertyInfo) {
            let (out, info) = (&mut *out.cast::<Found>(), &*info);
            let pause = out.prototype.pause;
            let handle = |index: u32| (index != 0).then_some(ValueId { pause, index });
            let flag = |bit: u32| info.flags & bit != 0;
            out.list.push(Property {
                name: info.name.read(),
                value: if flag(32) {
                    PropertyValue::Accessor {
                        getter: handle(info.getter),
                        setter: handle(info.setter),
                    }
                } else if flag(64) {
                    PropertyValue::Native
                } else {
                    PropertyValue::Data(read_preview(pause, &info.value))
                },
                is_symbol: flag(8),
                is_internal: flag(16),
                is_enumerable: flag(1),
                is_writable: flag(2),
                is_configurable: flag(4),
            });
        }
        let raw = self.own(object.pause)?;
        let mut out = Found {
            prototype: Previews {
                pause: self.number,
                list: Vec::new(),
            },
            list: Vec::new(),
        };
        let mut total = 0;
        // SAFETY: as in `frames`.
        check(unsafe {
            rjs_debugger_properties(
                raw,
                self.number,
                object.index,
                limit,
                &mut total,
                (&raw mut out).cast(),
                add,
                prototype,
            )
        })?;
        Ok(Properties {
            list: out.list,
            total,
            prototype: out.prototype.list.pop(),
        })
    }

    /// The value itself, for the embedder's own inspection. It is alive until the pause ends.
    pub fn value(&self, id: ValueId) -> Result<Value> {
        let raw = self.own(id.pause)?;
        let mut value = 0;
        // SAFETY: a live debugger at this pause.
        check(unsafe { rjs_debugger_held(raw, self.number, id.index, &mut value) })?;
        Ok(Value(value))
    }

    /// Keeps a value of the VM alive until the pause ends, and gives it a handle.
    pub fn hold(&self, value: Value) -> Result<Preview> {
        let raw = self.raw()?;
        // SAFETY: as in `frames`; the value is one of the paused VM.
        let held = self.preview(|out, take| unsafe {
            rjs_debugger_hold(raw, self.number, value.0, out, take)
        })?;
        held.ok_or(Error::BadHandle)
    }
}
