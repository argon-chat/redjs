use super::*;
use std::cell::RefCell;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, Weak,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Access {
    Read,
    Write,
}
pub enum Origin<'a> {
    Main,
    Probe,
    /// A main file just opened. The policy may record where it really is in `real`; its
    /// sidecars are then expected beside that path.
    Opened {
        file: &'a File,
        real: &'a mut Option<PathBuf>,
    },
    /// A journal or WAL; `expected` is the main file's recorded path plus the sidecar suffix.
    Sidecar {
        file: &'a File,
        expected: Option<&'a Path>,
    },
}
#[derive(Debug)]
pub struct Refusal(pub String);

type Policy = dyn Fn(&Path, Access, Origin<'_>) -> Result<(), Refusal> + Send + Sync;
struct Rules {
    base: Option<PathBuf>,
    temp_files: bool,
    check: Box<Policy>,
    stacks: Mutex<[Weak<Stack>; 2]>,
    id: u64,
}

#[derive(Clone)]
pub struct Scope(Arc<Rules>);
pub(super) struct Stack {
    name: CString,
    pub codec: CString,
    rules: Arc<Rules>,
    mains: Mutex<Vec<Main>>,
}
struct Main {
    name: String,
    write: bool,
    real: Option<PathBuf>,
}
impl Scope {
    pub fn new(
        base: Option<PathBuf>,
        check: impl Fn(&Path, Access, Origin<'_>) -> Result<(), Refusal> + Send + Sync + 'static,
    ) -> Self {
        Self::build(base, true, check)
    }
    /// A scope with no base folder that also refuses unnamed temporary files.
    pub fn isolated(
        check: impl Fn(&Path, Access, Origin<'_>) -> Result<(), Refusal> + Send + Sync + 'static,
    ) -> Self {
        Self::build(None, false, check)
    }
    fn build(
        base: Option<PathBuf>,
        temp_files: bool,
        check: impl Fn(&Path, Access, Origin<'_>) -> Result<(), Refusal> + Send + Sync + 'static,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(Arc::new(Rules {
            base,
            temp_files,
            check: Box::new(check),
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            stacks: Mutex::default(),
        }))
    }

    pub(super) fn stack(&self, keyed: bool) -> Result<Arc<Stack>, Error> {
        let mut stacks = self.0.stacks.lock().unwrap();
        let slot = &mut stacks[keyed as usize];
        if let Some(s) = slot.upgrade() {
            return Ok(s);
        }
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        let id = GENERATION.fetch_add(1, Ordering::Relaxed);
        let name = format!("sk{}_{}{}", self.0.id, id, if keyed { "k" } else { "" });
        let mut stack = Arc::new(Stack {
            name: cstring(&name)?,
            codec: cstring(&format!("multipleciphers-{name}"))?,
            rules: self.0.clone(),
            mains: Mutex::default(),
        });
        // SAFETY: connections retain the stack until after close. The registry borrows its name and policy.
        let rc = unsafe {
            rjs_sql_register(
                stack.name.as_ptr(),
                Arc::as_ptr(&stack).cast_mut().cast(),
                (keyed || !self.0.temp_files).into(),
                check,
            )
        };
        if rc != 0 {
            Arc::get_mut(&mut stack).unwrap().name = CString::default();
            return Err(Error::new(rc, "Could not register the scoped SQLite VFS"));
        }
        *slot = Arc::downgrade(&stack);
        Ok(stack)
    }
}
impl Drop for Stack {
    fn drop(&mut self) {
        if !self.name.as_bytes().is_empty() {
            // SAFETY: no connection still refers to this uniquely named stack.
            unsafe { rjs_sql_unregister(self.name.as_ptr(), self.codec.as_ptr()) }
        }
    }
}

thread_local! {static REFUSAL:RefCell<Option<String>>=const{RefCell::new(None)};}
pub(super) fn take_refusal() -> Option<String> {
    REFUSAL.take()
}

/// The sidecar suffix when `name` is a journal or WAL of `main`.
fn derived<'a>(name: &'a str, main: &str) -> Option<&'a str> {
    name.strip_prefix(main).filter(|suffix| {
        matches!(*suffix, "-wal" | "-journal")
            || suffix
                .strip_prefix("-mj")
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

unsafe extern "C" fn check(
    data: Ptr,
    name: *const c_char,
    write: i32,
    op: i32,
    handle: isize,
    out: *mut u8,
    len: i32,
) -> i32 {
    let result = std::panic::catch_unwind(|| -> Result<i32, Refusal> {
        // SAFETY: scoped_vfs.h passes a live stack and SQLite's terminated filename.
        let (s, name) = unsafe { (&*data.cast::<Stack>(), CStr::from_ptr(name)) };
        let name = name
            .to_str()
            .map_err(|_| Refusal("Use a UTF-8 SQLite filename".into()))?;
        let path = Path::new(name);
        let access = if write != 0 {
            Access::Write
        } else {
            Access::Read
        };
        let policy = &s.rules.check;
        match op {
            0 => {
                let path = if path.is_absolute() {
                    path.to_owned()
                } else {
                    s.rules
                        .base
                        .as_ref()
                        .ok_or_else(|| Refusal("Use an absolute SQLite path in an isolate".into()))?
                        .join(path)
                };
                if !path.is_absolute() {
                    return Err(Refusal("Use an absolute SQLite path".into()));
                }
                let path = path
                    .to_str()
                    .ok_or_else(|| Refusal("Use a UTF-8 SQLite path".into()))?;
                if path.len() >= len as usize {
                    return Ok(14);
                }
                // SAFETY: xFullPathname supplied len writable bytes, including the terminator.
                unsafe {
                    ptr::copy_nonoverlapping(path.as_ptr(), out, path.len());
                    *out.add(path.len()) = 0;
                }
            }
            1 => {
                if let Err(e) = policy(path, access, Origin::Main) {
                    if write != 0 && policy(path, Access::Read, Origin::Main).is_ok() {
                        return Ok(8);
                    }
                    return Err(e);
                }
            }
            2 | 6 => {
                let allowed = s
                    .mains
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|m| (m.write || write == 0) && derived(name, &m.name).is_some());
                if !allowed {
                    if let Some(main) = name.strip_suffix("-wal").filter(|main| {
                        op == 2
                            && write != 0
                            && s.mains.lock().unwrap().iter().any(|m| m.name == *main)
                    }) {
                        return Ok(
                            if policy(Path::new(main), Access::Write, Origin::Probe).is_ok() {
                                0
                            } else {
                                8
                            },
                        );
                    }
                    if op == 2 {
                        return Err(Refusal(format!(
                            "SQLite sidecar {name} has no permitted database"
                        )));
                    }
                    policy(path, access, Origin::Probe)?;
                }
            }
            3 | 5 => {
                #[cfg(unix)]
                use std::os::fd::FromRawFd;
                #[cfg(windows)]
                use std::os::windows::io::FromRawHandle;
                // SAFETY: xOpen lends the live native handle for this callback. SQLite retains ownership.
                let file = std::mem::ManuallyDrop::new(unsafe {
                    #[cfg(windows)]
                    {
                        File::from_raw_handle(handle as *mut _)
                    }
                    #[cfg(unix)]
                    {
                        File::from_raw_fd(handle as i32)
                    }
                });
                if op == 3 {
                    let mut real = None;
                    policy(
                        path,
                        access,
                        Origin::Opened {
                            file: &file,
                            real: &mut real,
                        },
                    )?;
                    s.mains.lock().unwrap().push(Main {
                        name: name.to_owned(),
                        write: write != 0,
                        real,
                    });
                } else {
                    let expected = s.mains.lock().unwrap().iter().find_map(|m| {
                        let suffix = derived(name, &m.name)?;
                        let mut path = m.real.clone()?.into_os_string();
                        path.push(suffix);
                        Some(PathBuf::from(path))
                    });
                    policy(
                        path,
                        access,
                        Origin::Sidecar {
                            file: &file,
                            expected: expected.as_deref(),
                        },
                    )?
                }
            }
            4 => {
                let mut mains = s.mains.lock().unwrap();
                if let Some(i) = mains
                    .iter()
                    .position(|m| m.name == name && m.write == (write != 0))
                {
                    mains.swap_remove(i);
                }
            }
            _ => unreachable!(),
        }
        Ok(0)
    });
    match result {
        Ok(Ok(rc)) => rc,
        Ok(Err(Refusal(message))) => {
            REFUSAL.set(Some(message));
            3
        }
        Err(_) => 3,
    }
}
