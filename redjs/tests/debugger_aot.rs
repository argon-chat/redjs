//! The debugger in a program that is partly native code.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use redjs::api::Context;
use redjs::debugger::*;

struct Host {
    lines: Rc<RefCell<Vec<Option<u32>>>>,
    steps: Rc<RefCell<Vec<Resume>>>,
    names: Rc<RefCell<Vec<String>>>,
}

impl Handler for Host {
    fn paused(&self, pause: &Pause) -> Resume {
        let frames = pause.frames(0, 10).unwrap().list;
        let line = frames.first().map(|frame| frame.line);
        self.lines.borrow_mut().push(line);
        let names = frames.into_iter().map(|frame| frame.function);
        *self.names.borrow_mut() = names.collect();
        let mut steps = self.steps.borrow_mut();
        if steps.is_empty() {
            Resume::Continue
        } else {
            steps.remove(0)
        }
    }
}

const SOURCE: &str = "\
globalThis.source = function source(v) {
  const k = v * 2;
  return k;
};
globalThis.outer = function outer(v) {
  const r = compiledCaller(source, v);
  return r;
};";

/// The image is of a module that defines `compiledCaller = (f, x) => f(x) + 1` and a
/// `compiledThrow()` on the global, with its entry in `<image>.entries`.
#[test]
#[ignore = "requires an image built for the target in REDJS_TEST_DEBUGGER_IMAGE"]
fn steps_leave_native_callers() {
    let path = std::env::var("REDJS_TEST_DEBUGGER_IMAGE").unwrap();
    let identity = std::fs::read(format!("{path}.identity")).unwrap();
    // SAFETY: the only test of its process, before any VM exists, with an image of the tests' own.
    unsafe {
        redjs::aot::load_image(std::path::Path::new(&path), identity.try_into().unwrap()).unwrap()
    };
    let context = Context::new();
    let entries = std::fs::read_to_string(format!("{path}.entries")).unwrap();
    let entry = entries.lines().next().unwrap().parse().unwrap();
    assert!(context.run_aot_module(entry).is_ok());

    let lines = Rc::<RefCell<Vec<_>>>::default();
    let steps = Rc::<RefCell<Vec<_>>>::default();
    let names = Rc::<RefCell<Vec<_>>>::default();
    let host = Host {
        lines: lines.clone(),
        steps: steps.clone(),
        names: names.clone(),
    };
    let debugger = Debugger::attach(&context, host).unwrap();
    context.eval_named(SOURCE, "src.js").unwrap();
    let source = Breakpoint::new(Scripts::Url("src.js".into()), 1, 0);
    let (id, _) = debugger.set_breakpoint(source).unwrap();
    let number = |source: &str| context.eval(source).unwrap().as_number();
    let runs = Cell::new(0);
    let stops = |answers: &[Resume], code: &str, result: f64| {
        runs.set(runs.get() + 1);
        *steps.borrow_mut() = answers.to_vec();
        assert_eq!(number(code), Some(result), "run {}", runs.get());
        lines.take()
    };

    let out = stops(&[Resume::Out], "outer(5)", 11.0);
    assert_eq!(out, [Some(1), Some(6)]);
    assert_eq!(names.borrow()[0], "outer");
    // The brace is a stop of its own, before the return.
    let over = stops(&[Resume::Over; 4], "outer(5)", 11.0);
    assert_eq!(over[..4], [Some(1), Some(2), Some(3), Some(6)]);
    // Nothing but native code to return to: the step ends with the task.
    let ended = stops(&[Resume::Out], "compiledCaller(source, 1)", 3.0);
    assert_eq!(ended[0], Some(1));
    assert_eq!(stops(&[], "source(4)", 8.0), [Some(1)]);
    assert_eq!(*names.borrow(), ["source", "global code"]);

    debugger.remove_breakpoint(id);
    debugger.set_pause_on_exceptions(Exceptions::All);
    context.eval("try { compiledThrow() } catch {}").unwrap();
    assert_eq!(lines.take().len(), 1);
    debugger.detach();
    assert_eq!(number("outer(5)"), Some(11.0));
}
