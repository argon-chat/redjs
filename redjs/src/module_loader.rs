//! A private VM whose ES module graph is supplied by its embedder.

use crate::api::{Context, Value};
use crate::context::{ContextId, Gone};
use crate::{ffi, glue};
use core::ffi::c_void;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

pub trait ModuleLoader {
    fn resolve(&self, specifier: &str, referrer: &str) -> Result<String, String>;
    /// Recognizes an internal key when JSC revisits the fetched root during linking.
    fn is_resolved_key(&self, _key: &str) -> bool {
        false
    }
    fn fetch(&self, key: &str, referrer: &str, request: Fetch);
    fn import_meta(&self, _context: &Context, _key: &str, _meta: Value) {}
    fn error(&self, context: &Context, message: &str) -> Value {
        context.error(1, message)
    }
}

thread_local! {
    static LOADERS: RefCell<HashMap<usize, Rc<dyn ModuleLoader>>> = RefCell::new(HashMap::new());
}

pub(crate) fn forget(gone: Gone) {
    let loader = LOADERS.with(|loaders| loaders.borrow_mut().remove(&gone.key));
    crate::context::run_cleanup(move || drop(loader));
}

/// A fresh loader thread selects no AOT image and can run source on builds with an interpreter.
pub const fn source_available() -> bool {
    !cfg!(feature = "no-interpreter")
}

/// Creates a new source VM with private resolve and fetch hooks.
pub fn context(loader: Rc<dyn ModuleLoader>) -> Result<Context, &'static str> {
    if !source_available() {
        return Err("This host has no interpreter for module source");
    }
    unsafe {
        #[cfg(feature = "native-aot")]
        {
            if crate::aot::is_active() {
                return Err("Create the source VM on a fresh thread");
            }
            crate::aot::use_no_image_on_thread();
        }
        glue::init(std::ptr::null());
        let g = glue::rjs_create_loader_context(
            redjs_loader_resolve,
            redjs_loader_fetch,
            loader_meta,
            loader_report,
        );
        if g.is_null() {
            return Err("The module VM could not be created");
        }
        ffi::register_context(g);
        LOADERS.with(|loaders| loaders.borrow_mut().insert(g as usize, loader));
        Ok(Context::from_raw(g))
    }
}

pub(crate) struct Hooks {
    pub resolve: unsafe extern "C" fn(*mut c_void, u64, u64, bool) -> u64,
    pub fetch: unsafe extern "C" fn(*mut c_void, u64, u64, u64),
    pub meta: unsafe extern "C" fn(*mut c_void, u64, u64),
    pub report: unsafe extern "C" fn(*mut c_void, u64),
}

/// Creates a realm in `host`'s VM with private resolve and fetch hooks: see [`crate::realm`].
pub fn realm(
    host: &Context,
    loader: Rc<dyn ModuleLoader>,
    options: crate::realm::Options,
) -> Result<crate::realm::RealmContext, &'static str> {
    if !source_available() {
        return Err("This host has no interpreter for module source");
    }
    let hooks = Hooks {
        resolve: redjs_loader_resolve,
        fetch: redjs_loader_fetch,
        meta: loader_meta,
        report: loader_report,
    };
    let c = unsafe { crate::realm::create(host, hooks, options)? };
    LOADERS.with(|loaders| loaders.borrow_mut().insert(c.raw() as usize, loader));
    Ok(c)
}

/// One pending fetch. Settle it on the owning VM's thread.
pub struct Fetch {
    context: Context,
    id: ContextId,
    promise: Value,
}

impl Fetch {
    pub fn source(self, text: &str, url: &str) {
        if crate::context::is_live(self.id) {
            unsafe {
                glue::rjs_resolve_module_source(
                    self.context.raw(),
                    self.promise.0,
                    text.as_ptr(),
                    text.len(),
                    url.as_ptr(),
                    url.len(),
                );
            }
        }
    }

    pub fn reject(self, reason: &str) {
        if crate::context::is_live(self.id) {
            let error = loader_error(&self.context, reason);
            unsafe { glue::rjs_promise_settle(self.context.raw(), self.promise.0, error.0, true) };
        }
    }
}

impl Drop for Fetch {
    fn drop(&mut self) {
        if crate::context::is_live(self.id) {
            self.context.unprotect(self.promise);
        }
    }
}

fn loader(g: *mut c_void) -> Option<Rc<dyn ModuleLoader>> {
    LOADERS.with(|loaders| loaders.borrow().get(&(g as usize)).cloned())
}

unsafe extern "C" fn loader_report(g: *mut c_void, exception: u64) {
    crate::errors::report(g, exception, crate::errors::ErrKind::PumpCallback);
}

fn loader_error(c: &Context, message: &str) -> Value {
    loader(c.raw())
        .and_then(|loader| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loader.error(c, message))).ok()
        })
        .unwrap_or_else(|| c.error(1, message))
}

unsafe extern "C" fn loader_meta(g: *mut c_void, key: u64, meta: u64) {
    let c = Context::from_raw(g);
    if let Some(loader) = loader(g) {
        let key = c.read_string(Value(key)).unwrap_or_default();
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            loader.import_meta(&c, &key, Value(meta))
        }))
        .is_err()
        {
            c.throw(c.error(1, "The module metadata handler panicked"));
        }
    }
}

unsafe extern "C" fn redjs_loader_resolve(
    g: *mut c_void,
    name: u64,
    referrer: u64,
    use_import_map: bool,
) -> u64 {
    let c = Context::from_raw(g);
    let key = c.read_string(Value(name)).unwrap_or_default();
    let from = c.read_string(Value(referrer)).unwrap_or_default();
    let resolved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let loader = loader(g).ok_or("The module loader has closed".to_owned())?;
        if !use_import_map && loader.is_resolved_key(&key) {
            Ok(key.clone())
        } else {
            loader.resolve(&key, &from)
        }
    }))
    .unwrap_or_else(|_| Err("The module resolver panicked".into()));
    match resolved {
        Ok(key) => c.string(&key).0,
        Err(message) => {
            c.throw(loader_error(&c, &message));
            Value::undefined().0
        }
    }
}

unsafe extern "C" fn redjs_loader_fetch(g: *mut c_void, name: u64, referrer: u64, promise: u64) {
    let c = Context::from_raw(g);
    let key = c.read_string(Value(name)).unwrap_or_default();
    let from = c.read_string(Value(referrer)).unwrap_or_default();
    c.protect(Value(promise));
    let request = Fetch {
        id: c.id(),
        context: c,
        promise: Value(promise),
    };
    if let Some(loader) = loader(g) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            loader.fetch(&key, &from, request)
        }))
        .is_err()
        {
            let c = Context::from_raw(g);
            glue::rjs_promise_settle(
                g,
                promise,
                c.error(1, "The module fetch handler panicked").0,
                true,
            );
        }
    } else {
        request.reject("The module loader has closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Modules(&'static str);

    impl ModuleLoader for Modules {
        fn resolve(&self, specifier: &str, _: &str) -> Result<String, String> {
            match specifier {
                "./dep" => Ok("plugin:dep".into()),
                "plugin:main" => Ok(specifier.into()),
                _ => Err(format!("Unknown module {specifier}")),
            }
        }

        fn is_resolved_key(&self, key: &str) -> bool {
            key == "plugin:dep"
        }

        fn fetch(&self, key: &str, _: &str, request: Fetch) {
            match key {
                "plugin:dep" => request.source(self.0, key),
                "plugin:main" => request.source("export { value } from './dep'", key),
                _ => request.reject("Unknown module"),
            }
        }
    }

    #[test]
    fn static_and_dynamic_imports_use_their_context_loader() {
        for (src, expected) in [
            ("export const value = 35", 35.),
            ("export const value = 42", 42.),
        ] {
            let c = context(Rc::new(Modules(src))).unwrap();
            let promise = c.eval("import('plugin:main').then(m => m.value)").unwrap();
            c.drain_microtasks();
            let (status, value) = c.promise_info(promise).unwrap();
            assert_eq!(status, 1, "{:?}", c.to_rust_string(value));
            assert_eq!(value.as_number(), Some(expected));
            let promise = c.eval("import('./dep').then(m => m.value)").unwrap();
            c.drain_microtasks();
            let (status, value) = c.promise_info(promise).unwrap();
            assert_eq!(status, 1);
            assert_eq!(value.as_number(), Some(expected));
            unsafe { crate::agent::destroy(c.raw(), None).unwrap() };
        }
    }
}
