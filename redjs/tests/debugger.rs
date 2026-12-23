//! The debugger against real script. `without_the_jit` runs all of it again in the interpreter.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use redjs::api::{Context, HostArgs, Value};
use redjs::debugger::*;
use redjs::{agent, glue, web};

#[derive(Default)]
struct Log {
    scripts: Vec<Script>,
    resolved: Vec<(BreakpointId, u32)>,
    logged: Vec<String>,
    failed: Vec<String>,
    stops: Vec<(Reason, u32)>,
}

struct Host {
    log: Rc<RefCell<Log>>,
    on_pause: Box<dyn Fn(&Pause) -> Resume>,
}

impl Handler for Host {
    fn script_parsed(&self, _: &Debugger, script: &Script) {
        self.log.borrow_mut().scripts.push(script.clone());
    }
    fn breakpoint_resolved(&self, _: &Debugger, id: BreakpointId, place: Place) {
        self.log.borrow_mut().resolved.push((id, place.line));
    }
    fn logged(&self, context: &Context, _: BreakpointId, value: Value) {
        let text = context.to_rust_string(value).unwrap();
        self.log.borrow_mut().logged.push(text);
    }
    fn breakpoint_failed(&self, context: &Context, _: BreakpointId, error: Value) {
        let text = context.error_info(error).0;
        self.log.borrow_mut().failed.push(text);
    }
    fn paused(&self, pause: &Pause) -> Resume {
        let line = pause.frames(0, 1).unwrap().list.first().map(|at| at.line);
        let stop = (pause.reason(), line.unwrap_or(u32::MAX));
        self.log.borrow_mut().stops.push(stop);
        (self.on_pause)(pause)
    }
}

struct Session {
    context: Context,
    debugger: Debugger,
    log: Rc<RefCell<Log>>,
}

fn context() -> Context {
    let context = Context::new();
    // SAFETY: a live context of this thread.
    unsafe { web::install(context.raw()) };
    context
}

fn attach(context: &Context, on_pause: impl Fn(&Pause) -> Resume + 'static) -> Session {
    let log = Rc::new(RefCell::new(Log::default()));
    let host = Host {
        log: log.clone(),
        on_pause: Box::new(on_pause),
    };
    Session {
        // SAFETY: the contexts of these tests live as long as their thread.
        context: unsafe { Context::from_raw(context.raw()) },
        debugger: Debugger::attach(context, host).unwrap(),
        log,
    }
}

fn session(on_pause: impl Fn(&Pause) -> Resume + 'static) -> Session {
    attach(&context(), on_pause)
}

impl Session {
    fn run(&self, source: &str) -> Value {
        self.context.eval_named(source, "app.js").unwrap()
    }
    fn number(&self, source: &str) -> f64 {
        self.context.eval(source).unwrap().as_number().unwrap()
    }
    fn text(&self, source: &str) -> String {
        let value = self.context.eval(source).unwrap();
        self.context.to_rust_string(value).unwrap()
    }
    fn stop_at(&self, line: u32) -> BreakpointId {
        let scripts = Scripts::Url("app.js".into());
        let breakpoint = Breakpoint::new(scripts, line, 0);
        self.debugger.set_breakpoint(breakpoint).unwrap().0
    }
    fn stops(&self) -> Vec<(Reason, u32)> {
        self.log.borrow().stops.clone()
    }
    fn lines(&self) -> Vec<u32> {
        self.log.borrow().stops.iter().map(|stop| stop.1).collect()
    }
    /// Runs the program as an embedder does, until `done` holds.
    fn pump_until(&self, done: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < end, "the program did not get there");
            pump(&self.context);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn pump(context: &Context) {
    let flags = web::PUMP_TIMERS | web::PUMP_MICROTASKS;
    // SAFETY: a live context of this thread.
    unsafe {
        web::pump(context.raw(), flags, core::ptr::null_mut());
        glue::rjs_run_loop_cycle();
    }
}

fn go(_: &Pause) -> Resume {
    Resume::Continue
}

/// Answers each pause with the next of `steps`, then continues.
fn steps(steps: &[Resume]) -> impl Fn(&Pause) -> Resume {
    let steps = steps.to_vec();
    let next = Cell::new(0);
    move |_| {
        let at = next.replace(next.get() + 1);
        steps.get(at).copied().unwrap_or(Resume::Continue)
    }
}

fn top(pause: &Pause) -> FrameId {
    pause.frames(0, 1).unwrap().list[0].id
}

fn evaluate(pause: &Pause, code: &str) -> String {
    pause.evaluate(top(pause), code).unwrap().value.text
}

/// Every variable the top frame's own scopes have, as `name=text`.
fn locals(pause: &Pause) -> Vec<String> {
    let scopes = pause.scopes(top(pause)).unwrap();
    let own = scopes.iter().filter(|scope| scope.is_local);
    own.flat_map(|scope| pause.variables(scope.id, 100).unwrap().list)
        .map(|variable| {
            let value = variable.value.map_or("?".into(), |value| value.text);
            format!("{}={value}", variable.name)
        })
        .collect()
}

// -- scripts ----------------------------------------------------------------------------------------

#[test]
fn scripts_have_their_urls_and_source() {
    let context = context();
    context
        .eval_named("globalThis.early = () => 1", "early.js")
        .unwrap();
    let session = attach(&context, go);
    let source = "let x = 1;\nx\n//# sourceMappingURL=app.js.map";
    session.run(source);
    context.eval("2\n//# sourceURL=named.js").unwrap();
    context
        .provide_module("mod.js", "export const m = 1")
        .unwrap();
    context.import_module("mod.js").unwrap();
    context.drain_microtasks();

    let scripts = session.debugger.scripts();
    let urls: Vec<_> = scripts.iter().map(|script| &script.url).collect();
    let find = |url: &str| {
        let found = scripts.iter().find(|script| script.url == url);
        found.unwrap_or_else(|| panic!("no {url} in {urls:?}"))
    };
    assert_eq!(find("app.js").source_map_url, "app.js.map");
    assert_eq!(session.debugger.source(find("app.js").id).unwrap(), source);
    assert_eq!(find("app.js").context, context.raw() as usize);
    assert!(!find("named.js").is_module);
    assert!(find("mod.js").is_module);
    find("early.js");
    assert_eq!(
        session.debugger.source(ScriptId(u32::MAX - 1)),
        Err(Error::NoScript)
    );
}

// -- breakpoints --------------------------------------------------------------------------------------

#[test]
fn a_breakpoint_stops_in_the_first_run_of_a_script_and_of_its_next_version() {
    let session = session(go);
    let id = session.stop_at(1);
    session.run("var a = 1;\na = a + 1;\na");
    session.run("var a = 1;\n\na = a + 2;\na");
    let at = Reason::Breakpoint(id);
    assert_eq!(session.stops(), [(at, 1), (at, 2)]);
    assert_eq!(session.log.borrow().resolved, [(id, 1), (id, 2)]);
    assert_eq!(session.debugger.breakpoint_places(id).len(), 2);

    assert!(session.debugger.remove_breakpoint(id));
    assert!(!session.debugger.remove_breakpoint(id));
    session.run("var a = 1;\na = a + 1;");
    assert_eq!(session.stops().len(), 2);
}

#[test]
fn a_breakpoint_reaches_code_that_was_compiled_before_it() {
    let session = session(go);
    session.run("function hot(n) {\n  return n + 1;\n}\nfor (let i = 0; i < 200000; i++) hot(i);");
    session.stop_at(1);
    assert_eq!(session.number("hot(1)"), 2.0);
    assert_eq!(session.lines(), [1]);
}

#[test]
fn a_breakpoint_reaches_a_module_whose_functions_nobody_has_read() {
    let context = context();
    let functions = "export function f() {\n  return 1;\n}";
    let main = "import * as lib from 'lib.js';\nglobalThis.call = () => lib.f();";
    context.provide_module("lib.js", functions).unwrap();
    context.provide_module("main.js", main).unwrap();
    context.load_module("main.js").unwrap();
    pump(&context);
    let session = attach(&context, go);
    let breakpoint = Breakpoint::new(Scripts::Url("lib.js".into()), 1, 0);
    let (_, places) = session.debugger.set_breakpoint(breakpoint).unwrap();
    assert_eq!(places.len(), 1);
    assert_eq!(session.number("call()"), 1.0);
    assert_eq!(session.lines(), [1]);
}

#[test]
fn a_breakpoint_by_rule_and_by_script() {
    let session = session(go);
    let rule = |script: &Script| script.url.starts_with("app.js?");
    let breakpoint = Breakpoint::new(Scripts::Matching(Rc::new(rule)), 0, 0);
    session.debugger.set_breakpoint(breakpoint).unwrap();
    session.context.eval_named("1", "app.js?t=1").unwrap();
    session.context.eval_named("1", "other.js").unwrap();
    assert_eq!(session.stops().len(), 1);

    session.run("function f() {\n  return 1;\n}");
    let script = session.debugger.scripts().last().unwrap().id;
    let one = |script, line| Breakpoint::new(Scripts::One(script), line, 0);
    let (_, places) = session.debugger.set_breakpoint(one(script, 1)).unwrap();
    assert_eq!((places[0].line, places[0].column), (1, 2));
    let missing = session.debugger.set_breakpoint(one(script, 99));
    assert_eq!(missing.unwrap_err(), Error::NoPlace);
    let missing = session.debugger.set_breakpoint(one(ScriptId(1 << 30), 0));
    assert_eq!(missing.unwrap_err(), Error::NoScript);
}

#[test]
fn places_are_in_order_and_in_range() {
    let session = session(go);
    session.run("let a = 1;\nlet b = 2; let c = 3;\nlet d = 4;");
    let script = session.debugger.scripts().last().unwrap().id;
    let places = session.debugger.places(script, (1, 0), (2, 0)).unwrap();
    assert!(places.len() >= 2);
    assert!(places.iter().all(|place| place.line == 1));
    assert!(places.is_sorted_by_key(|place| (place.line, place.column)));
}

#[test]
fn two_breakpoints_in_one_place() {
    let session = session(go);
    let first = session.stop_at(1);
    let second = session.stop_at(1);
    let source = "var a = Math.abs(1);\na = Math.abs(2);";
    session.run(source);
    session.debugger.remove_breakpoint(first);
    session.context.eval_named(source, "app.js").unwrap();
    assert_eq!(
        session.stops(),
        [
            (Reason::Breakpoint(first), 1),
            (Reason::Breakpoint(second), 1)
        ]
    );
}

#[test]
fn a_breakpoint_that_waited_for_a_place_takes_it() {
    let session = session(go);
    session.run("function f() {\n  return 1;\n}");
    let first = session.stop_at(1);
    let second = session.stop_at(1);
    session.number("f()");
    session.debugger.remove_breakpoint(first);
    session.number("f()");
    assert_eq!(session.stops()[1].0, Reason::Breakpoint(second));
}

#[test]
fn breakpoints_go_off_and_on_again() {
    let session = session(go);
    session.stop_at(1);
    session.run("function f() {\n  return 1;\n}");
    session.debugger.set_breakpoints_enabled(false);
    session.number("f()");
    assert!(session.stops().is_empty());
    session.debugger.set_breakpoints_enabled(true);
    session.number("f()");
    assert_eq!(session.lines(), [1]);
}

#[test]
fn conditions_and_logpoints() {
    let session = session(go);
    let at = |line| Breakpoint::new(Scripts::Url("app.js".into()), line, 0);
    let set = |breakpoint| session.debugger.set_breakpoint(breakpoint).unwrap();
    set(Breakpoint {
        condition: Some("i === 3".into()),
        ..at(1)
    });
    set(Breakpoint {
        log: Some("`i is ${i}`".into()),
        condition: Some("i % 2".into()),
        ..at(2)
    });
    set(Breakpoint {
        condition: Some("missing.x".into()),
        ..at(4)
    });
    set(Breakpoint {
        log: Some(String::new()),
        ..at(6)
    });
    set(Breakpoint {
        log: Some("(() => { throw new TypeError('no') })()".into()),
        ..at(5)
    });
    session.run(
        "for (let i = 0; i < 5; i++) {\n  Math.abs(1);\n  Math.abs(2);\n}\nMath.abs(3);\nMath.abs(4);\nMath.abs(5);",
    );
    let log = session.log.borrow();
    assert_eq!(log.stops.len(), 1);
    assert_eq!(log.logged, ["i is 1", "i is 3", "undefined"]);
    assert_eq!(log.failed.len(), 2);
    assert!(log.failed[0].contains("missing"), "{:?}", log.failed);
    assert_eq!(log.failed[1], "no");
}

// -- other reasons ------------------------------------------------------------------------------------

#[test]
fn exceptions_by_mode() {
    let caught = "try {\n  throw new Error('caught');\n} catch {}";
    let uncaught = "\n\n\nthrow new Error('uncaught');";
    for (mode, lines) in [
        (Exceptions::None, vec![]),
        (Exceptions::Uncaught, vec![3]),
        (Exceptions::All, vec![1, 3]),
    ] {
        let thrown = Rc::new(Cell::new(0));
        let seen = thrown.clone();
        let session = session(move |pause| {
            let exception = pause.exception().unwrap().unwrap();
            assert_eq!(exception.class_name, "Error");
            assert!(exception.text.ends_with("caught"));
            seen.set(seen.get() + 1);
            Resume::Continue
        });
        session.debugger.set_pause_on_exceptions(mode);
        session.context.eval_named(caught, "app.js").unwrap();
        session.context.eval_named(uncaught, "app.js").unwrap_err();
        assert_eq!(session.lines(), lines, "{mode:?}");
        assert_eq!(thrown.get(), lines.len());
    }
}

#[test]
fn a_rejection_nobody_handles_is_uncaught() {
    let session = session(go);
    session
        .debugger
        .set_pause_on_exceptions(Exceptions::Uncaught);
    session.run(
        "async function f() {\n  await 1;\n  throw new Error('late');\n}\nf().catch(() => {});",
    );
    session.context.drain_microtasks();
    assert!(session.stops().is_empty(), "{:?}", session.stops());
    session.run("f();");
    session.context.drain_microtasks();
    assert_eq!(session.stops(), [(Reason::Exception, 2)]);
}

#[test]
fn debugger_statements_and_suppressed_pauses() {
    let session = session(go);
    let source = "var a;\ndebugger;";
    session.run(source);
    assert!(session.stops().is_empty());
    session.debugger.set_pause_on_debugger_statements(true);
    session.run(source);
    assert_eq!(session.stops(), [(Reason::DebuggerStatement, 1)]);
    session.debugger.set_pauses_suppressed(true);
    session.stop_at(0);
    session.run(source);
    assert_eq!(session.stops().len(), 1);
    session.debugger.set_pauses_suppressed(false);
    session.run(source);
    assert_eq!(session.stops().len(), 3);
}

#[test]
fn a_pause_request_waits_for_the_next_script() {
    let session = session(go);
    session.debugger.pause();
    session.debugger.cancel_pause();
    session.run("1");
    assert!(session.stops().is_empty());
    session.debugger.pause();
    session.run("\nvar a = 1;\na");
    assert_eq!(session.stops(), [(Reason::Requested, 1)]);
}

#[test]
fn a_pause_request_reaches_an_endless_loop_from_another_thread() {
    let session = session(|pause| {
        assert_eq!(evaluate(pause, "going = false"), "false");
        Resume::Continue
    });
    session.debugger.set_keep_active(true);
    let remote = session.debugger.remote();
    let asker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        assert!(remote.pause());
    });
    session.run("var going = true;\nwhile (going) {\n  Math.abs(1);\n}");
    asker.join().unwrap();
    assert_eq!(session.stops()[0].0, Reason::Requested);
}

#[test]
fn a_host_function_stops_where_it_is_called() {
    let session = session(steps(&[Resume::Over]));
    let debugger = Rc::new(session.debugger.clone());
    session.debugger.set_keep_active(true);
    assert!(!debugger.break_here());
    let stop = session
        .context
        .function("stop", 0, move |_, _| {
            assert!(debugger.break_here());
            Value::undefined().0
        })
        .unwrap();
    session.context.global_set("stop", stop).unwrap();
    session.run("var a = 1;\nstop();\na = 2;");
    assert_eq!(session.stops()[0], (Reason::Here, 1));
    assert_eq!(session.stops()[1].0, Reason::Step);
}

// -- steps ----------------------------------------------------------------------------------------------

const CALLS: &str = "\
function inner() {
  let i = 1;
  return i;
}
function outer() {
  let o = inner();
  return o;
}
outer();
Math.abs(1);";

#[test]
fn steps_into_over_and_out() {
    use Resume::*;
    for (actions, lines) in [
        (vec![Over], vec![5, 6]),
        (vec![Into, Over], vec![5, 1, 2]),
        (vec![Into, Out], vec![5, 1, 6]),
        (vec![Out], vec![5, 9]),
    ] {
        let session = session(steps(&actions));
        session.stop_at(5);
        session.run(CALLS);
        assert_eq!(session.lines(), lines, "{actions:?}");
    }
}

#[test]
fn a_step_ends_with_its_task() {
    let session = session(steps(&[Resume::Over, Resume::Over, Resume::Over]));
    let id = session.stop_at(1);
    session.run("function f() {\n  return 1;\n}\nf();");
    session.debugger.remove_breakpoint(id);
    let stops = session.stops().len();
    session.run("var later = 1;\nlater++;");
    assert_eq!(session.stops().len(), stops);
}

#[test]
fn a_step_over_an_await_lands_after_it_however_long_it_takes() {
    let session = session(steps(&[Resume::Over]));
    session.stop_at(1);
    session.run(
        "async function f() {
  await new Promise(done => setTimeout(done, 1300));
  globalThis.landed = 1;
}
setInterval(() => { globalThis.ticks = (globalThis.ticks ?? 0) + 1; }, 20);
f();",
    );
    session.pump_until(|| {
        session
            .context
            .eval("globalThis.landed")
            .unwrap()
            .is_number()
    });
    assert_eq!(session.stops()[1], (Reason::Step, 2));
    assert_eq!(session.stops().len(), 2);
    assert!(session.number("ticks") > 1.0);
}

#[test]
fn a_step_over_a_rejected_await_lands_in_the_handler() {
    let who: Rc<RefCell<Vec<String>>> = Rc::default();
    let seen = who.clone();
    let session = session(move |pause| {
        seen.borrow_mut().push(evaluate(pause, "me"));
        if seen.borrow().len() == 1 {
            Resume::Over
        } else {
            Resume::Continue
        }
    });
    let breakpoint = Breakpoint {
        condition: Some("me === 1".into()),
        ..Breakpoint::new(Scripts::Url("app.js".into()), 2, 0)
    };
    session.debugger.set_breakpoint(breakpoint).unwrap();
    session.run(
        "async function f(me, ms) {
  try {
    await new Promise((_, fail) => setTimeout(() => fail(1), ms));
  } catch (error) {
    globalThis.landed = me;
  }
}
f(1, 60);
f(2, 20);",
    );
    session.pump_until(|| {
        session
            .context
            .eval("globalThis.landed === 1")
            .unwrap()
            .as_bool()
            == Some(true)
    });
    assert_eq!(session.stops().len(), 2);
    assert!(session.lines()[1] >= 3, "{:?}", session.stops());
    // The other call, which gets there first, is not the one stepped in.
    assert_eq!(*who.borrow(), ["1", "1"]);
}

#[test]
fn a_step_over_an_await_in_an_async_generator_and_a_module() {
    let session = session(steps(&[Resume::Over]));
    session.stop_at(1);
    session.run(
        "async function* f() {
  await new Promise(done => setTimeout(done, 20));
  yield 1;
}
(async () => { for await (const n of f()) globalThis.landed = n; })();",
    );
    session.pump_until(|| {
        session
            .context
            .eval("globalThis.landed")
            .unwrap()
            .is_number()
    });
    assert_eq!(session.lines(), [1, 2]);

    let session = self::session(steps(&[Resume::Over]));
    let scripts = Scripts::Url("mod.js".into());
    let breakpoint = Breakpoint::new(scripts, 0, 0);
    session.debugger.set_breakpoint(breakpoint).unwrap();
    let source = "await new Promise(done => setTimeout(done, 20));\nglobalThis.landed = 1;";
    session.context.provide_module("mod.js", source).unwrap();
    session.context.load_module("mod.js").unwrap();
    session.pump_until(|| {
        session
            .context
            .eval("globalThis.landed")
            .unwrap()
            .is_number()
    });
    assert_eq!(session.lines(), [0, 1]);
}

// -- the paused program -----------------------------------------------------------------------------------

#[test]
fn frames_scopes_and_variables() {
    let looked = Rc::new(Cell::new(false));
    let seen = looked.clone();
    let session = session(move |pause| {
        seen.set(true);
        let frames = pause.frames(0, 10).unwrap();
        let names: Vec<_> = frames.list.iter().map(|at| at.function.as_str()).collect();
        assert_eq!(names[..2], ["add", "outer"]);
        assert_eq!(frames.total as usize, frames.list.len());
        assert_eq!(pause.frames(1, 1).unwrap().list[0].function, "outer");
        let locals = locals(pause);
        for expected in ["a=1", "b=two", "sum=?"] {
            assert!(locals.iter().any(|at| at == expected), "{locals:?}");
        }
        let scopes = pause.scopes(frames.list[0].id).unwrap();
        let outer = scopes
            .iter()
            .filter(|scope| scope.object.is_none())
            .find_map(|scope| {
                let variables = pause.variables(scope.id, 100).unwrap().list;
                variables.into_iter().find(|at| at.name == "captured")
            });
        assert_eq!(outer.unwrap().value.unwrap().text, "7");
        assert_eq!(scopes.last().unwrap().kind, ScopeKind::Global);
        assert!(scopes.last().unwrap().object.is_some());
        assert_eq!(
            pause.this(frames.list[1].id).unwrap().class_name,
            "Calculator"
        );
        Resume::Continue
    });
    session.stop_at(5);
    session.run(
        "class Calculator {
  outer() {
    let captured = 7;
    const add = (a, b) => {
      captured;
      const sum = a + b;
      return sum;
    };
    return add(1, 'two');
  }
}
new Calculator().outer();",
    );
    assert!(looked.get());
}

#[test]
fn variables_are_set_in_the_running_program() {
    let session = session(|pause| {
        let new = pause.evaluate(top(pause), "({ n: 40 })").unwrap().value;
        let scopes = pause.scopes(top(pause)).unwrap();
        let set = |name: &str| {
            let found = scopes.iter().filter(|scope| scope.object.is_none());
            let mut results = found.map(|scope| pause.set_variable(scope.id, name, new.id));
            results.find(|result| *result != Err(Error::NoVariable))
        };
        assert_eq!(set("point"), Some(Ok(())));
        assert_eq!(set("fixed"), Some(Err(Error::ReadOnly)));
        assert_eq!(set("later"), Some(Err(Error::Uninitialized)));
        assert_eq!(set("nothing"), None);
        assert_eq!(evaluate(pause, "point.n"), "40");
        Resume::Continue
    });
    session.stop_at(3);
    let sum = session.run(
        "(function () {
  let point = { n: 1 };
  const fixed = 2;
  const sum = point.n + fixed;
  let later = sum;
  return later;
})()",
    );
    assert_eq!(sum.as_number(), Some(42.0));
    assert_eq!(session.stops().len(), 1);
}

#[test]
fn evaluation_in_a_frame() {
    let session = session(|pause| {
        let frames = pause.frames(0, 2).unwrap().list;
        let run = |frame: usize, code: &str| pause.evaluate(frames[frame].id, code);
        assert_eq!(run(0, "a + this.n").unwrap().value.text, "11");
        assert_eq!(run(1, "a").unwrap().value.text, "outer");
        let thrown = run(0, "throw new RangeError('far')").unwrap();
        assert!(thrown.threw);
        assert_eq!(thrown.value.text, "far");
        assert!(run(0, "a +").unwrap().threw);
        // A breakpoint does not stop in what an evaluation calls.
        assert_eq!(run(0, "f.call({ n: 5 }, 1)").unwrap().value.text, "6");
        Resume::Continue
    });
    session.stop_at(1);
    session.run(
        "function f(a) {\n  return a + this.n;\n}\n{ let a = 'outer'; f.call({ n: 10 }, 1); }",
    );
    assert_eq!(session.stops().len(), 1);
}

#[test]
fn a_preview_runs_no_script() {
    let session = session(|pause| {
        let shape = pause.evaluate(top(pause), "shape").unwrap().value;
        let found = pause.properties(shape.id, 100).unwrap();
        let property = |name: &str| found.list.iter().find(|at| at.name == name).unwrap();
        let PropertyValue::Accessor { getter, setter } = &property("computed").value else {
            panic!("{:?}", property("computed"));
        };
        assert!(getter.is_some() && setter.is_none());
        let PropertyValue::Data(proxy) = &property("proxy").value else {
            panic!("{:?}", property("proxy"));
        };
        assert_eq!(proxy.class_name, "Proxy");
        let inside = pause.properties(proxy.id, 100).unwrap();
        assert!(inside.list.iter().all(|at| at.is_internal));
        assert_eq!(inside.list.len(), 2);
        assert!(found.list.iter().any(|at| at.is_symbol));
        assert!(!property("hidden").is_enumerable);

        let many = pause.evaluate(top(pause), "many").unwrap().value;
        assert_eq!(many.size, 100_000);
        let some = pause.properties(many.id, 10).unwrap();
        assert_eq!((some.list.len(), some.total >= 100_000), (10, true));
        assert_eq!(some.list[9].name, "9");
        assert_eq!(evaluate(pause, "ran"), "0");
        Resume::Continue
    });
    session.stop_at(12);
    session.run(
        "var ran = 0;
const trap = new Proxy({}, { get() { return () => { ran++; } } });
class Shape {
  get [Symbol.toStringTag]() { ran++; return 'Fake'; }
}
const shape = Object.defineProperties(new Shape(), {
  computed: { get() { ran++; }, enumerable: true },
  proxy: { value: new Proxy({}, trap) },
  [Symbol('s')]: { value: 1 },
  hidden: { value: 1 },
});
const many = Array.from({ length: 100_000 }, (_, i) => i);
ran;",
    );
    assert_eq!(session.stops().len(), 1);
    assert_eq!(session.number("ran"), 0.0);
}

#[test]
fn handles_end_with_their_pause() {
    type Kept = Option<(Pause, FrameId, ScopeId, ValueId)>;
    let kept: Rc<RefCell<Kept>> = Rc::default();
    let check = |kept: &Kept| {
        let (pause, frame, scope, value) = kept.as_ref().unwrap();
        assert_eq!(pause.frames(0, 1).unwrap_err(), Error::Stale);
        assert_eq!(pause.this(*frame).unwrap_err(), Error::Stale);
        assert_eq!(pause.evaluate(*frame, "1").unwrap_err(), Error::Stale);
        assert_eq!(pause.variables(*scope, 1).unwrap_err(), Error::Stale);
        assert_eq!(pause.properties(*value, 1).unwrap_err(), Error::Stale);
        assert_eq!(pause.value(*value).unwrap_err(), Error::Stale);
        assert_eq!(pause.exception().unwrap_err(), Error::Stale);
    };
    let keep = kept.clone();
    let session = session(move |pause| {
        let mut kept = keep.borrow_mut();
        if kept.is_some() {
            check(&kept);
            let (_, frame, _, value) = kept.as_ref().unwrap();
            assert_eq!(pause.this(*frame).unwrap_err(), Error::Stale);
            assert_eq!(pause.value(*value).unwrap_err(), Error::Stale);
            let made_up = FrameId::from_parts(pause.number(), 999);
            assert_eq!(pause.this(made_up).unwrap_err(), Error::BadHandle);
            let made_up = ValueId::from_parts(pause.number(), 999);
            assert_eq!(pause.value(made_up).unwrap_err(), Error::BadHandle);
        } else {
            let frame = top(pause);
            let value = pause.evaluate(frame, "({})").unwrap().value.id;
            assert!(pause.value(value).is_ok());
            *kept = Some((pause.clone(), frame, frame.scope(0), value));
        }
        Resume::Continue
    });
    session.stop_at(0);
    session.run("Math.abs(1);");
    check(&kept.borrow());
    session.run("Math.abs(1);");
    assert_eq!(session.stops().len(), 2);
}

#[test]
fn no_job_runs_during_a_pause() {
    let session = session(|pause| {
        let context = pause.context() as *mut _;
        // SAFETY: the paused context, on its thread.
        let context = unsafe { Context::from_raw(context) };
        assert!(is_paused(&context));
        evaluate(
            pause,
            "Promise.resolve().then(() => log.push('evaluated')); 1",
        );
        let end = Instant::now() + Duration::from_millis(30);
        while Instant::now() < end {
            pump(&context);
            context.drain_microtasks();
            // SAFETY: as above.
            unsafe { web::checkpoint(context.raw()) };
        }
        assert_eq!(evaluate(pause, "log.join()"), "start");
        Resume::Continue
    });
    session.stop_at(4);
    session.run(
        "globalThis.log = ['start'];
setTimeout(() => log.push('timer'), 0);
queueMicrotask(() => log.push('job'));
Promise.reject(1).catch(() => log.push('handler'));
log.push('end');",
    );
    assert!(!is_paused(&session.context));
    session.pump_until(|| session.text("log.join()").contains("timer"));
    assert_eq!(
        session.text("log.join()"),
        "start,end,job,handler,evaluated,timer"
    );
}

#[test]
fn an_endless_evaluation_is_stopped_and_the_pause_goes_on() {
    let session = session(|pause| {
        let remote = pause.debugger().remote();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            remote.stop_evaluation()
        });
        let endless = pause.evaluate(top(pause), "for (;;) {}");
        assert_eq!(endless.unwrap_err(), Error::Stopped);
        assert!(stopper.join().unwrap());
        assert_eq!(evaluate(pause, "a + 1"), "2");
        Resume::Continue
    });
    session.stop_at(1);
    assert_eq!(session.run("var a = 1;\na + 5").as_number(), Some(6.0));
    assert_eq!(session.stops().len(), 1);
}

/// Stops what a paused VM evaluates, a moment after it began.
fn stop_soon(remote: Remote) -> std::thread::JoinHandle<bool> {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        remote.stop_evaluation()
    })
}

#[test]
fn a_worker_outlives_a_stopped_evaluation() {
    agent::spawn("stopped".into(), || {
        let context = context();
        // SAFETY: made on this thread, which alone uses it.
        unsafe { agent::prepare(context.raw()) };
        let session = attach(&context, |pause| {
            let stopper = stop_soon(pause.debugger().remote());
            let endless = pause.evaluate(top(pause), "for (;;) {}");
            assert_eq!(endless.unwrap_err(), Error::Stopped);
            stopper.join().unwrap();
            assert!(!pause.is_ending());
            assert_eq!(evaluate(pause, "1 + 1"), "2");
            Resume::Continue
        });
        session.stop_at(0);
        assert_eq!(session.run("Math.abs(-6) * 7").as_number(), Some(42.0));
        assert_eq!(session.number("6 * 7"), 42.0);
        // SAFETY: no script runs, and nothing below uses the context.
        unsafe { agent::destroy(context.raw(), None) }.unwrap();
    })
    .unwrap()
    .join()
    .unwrap();
}

#[test]
fn a_stop_ends_a_condition_and_a_setter() {
    let session = session(|pause| {
        let scopes = pause.scopes(top(pause)).unwrap();
        let value = pause.evaluate(top(pause), "1").unwrap().value.id;
        let stopper = stop_soon(pause.debugger().remote());
        let set = pause.set_variable(scopes.last().unwrap().id, "endless", value);
        assert_eq!(set, Err(Error::Stopped));
        stopper.join().unwrap();
        assert_eq!(evaluate(pause, "1 + 1"), "2");
        Resume::Continue
    });
    let breakpoint = Breakpoint {
        condition: Some("(() => { for (;;) {} })()".into()),
        ..Breakpoint::new(Scripts::Url("app.js".into()), 1, 0)
    };
    session.debugger.set_breakpoint(breakpoint).unwrap();
    session.stop_at(2);
    let stopper = stop_soon(session.debugger.remote());
    session.run(
        "Object.defineProperty(globalThis, 'endless', { set() { for (;;) {} } });
Math.abs(1);
Math.abs(2);",
    );
    stopper.join().unwrap();
    assert_eq!(session.lines(), [2]);
}

#[test]
fn a_late_stop_leaves_the_next_read_alone() {
    let session = session(|pause| {
        let remote = pause.debugger().remote();
        let object = pause.evaluate(top(pause), "({ a: 1, b: 2 })").unwrap();
        let scopes = pause.scopes(top(pause)).unwrap();
        remote.stop_evaluation();
        let found = pause.properties(object.value.id, 10).unwrap();
        assert_eq!(found.list.len(), 2);
        remote.stop_evaluation();
        let global = scopes.last().unwrap().id;
        assert_eq!(pause.set_variable(global, "kept", object.value.id), Ok(()));
        remote.stop_evaluation();
        assert_eq!(evaluate(pause, "kept.b"), "2");
        Resume::Continue
    });
    session.stop_at(1);
    session.run("globalThis.kept = 0;\nMath.abs(1);");
    assert_eq!(session.stops().len(), 1);
}

#[test]
fn a_host_function_cannot_swallow_the_stop() {
    let session = session(|pause| {
        let stopper = stop_soon(pause.debugger().remote());
        let code = "swallow(() => { for (;;) {} }); went = 'on'";
        let ended = pause.evaluate(top(pause), code);
        assert_eq!(ended.unwrap_err(), Error::Stopped);
        stopper.join().unwrap();
        assert_eq!(evaluate(pause, "went"), "nowhere");
        assert_eq!(evaluate(pause, "swallow(() => 1); 'fine'"), "fine");
        Resume::Continue
    });
    let g = session.context.raw();
    let swallow = session.context.function("swallow", 1, move |_, frame| {
        // SAFETY: the call's own frame, and the context that made the function.
        let (args, context) = unsafe { (HostArgs::new(frame), Context::from_raw(g)) };
        let _ = context.call(args.arg(0), Value::undefined(), &[]);
        Value::undefined().0
    });
    session
        .context
        .global_set("swallow", swallow.unwrap())
        .unwrap();
    session.stop_at(1);
    session.run("globalThis.went = 'nowhere';\nMath.abs(1);");
    assert_eq!(session.stops().len(), 1);
}

#[test]
fn a_pause_request_gets_past_conditions_and_logpoints() {
    let at = || Breakpoint::new(Scripts::Url("app.js".into()), 2, 0);
    let condition = Breakpoint {
        condition: Some("i === -1".into()),
        ..at()
    };
    let log = Breakpoint {
        log: Some("i".into()),
        ..at()
    };
    for breakpoint in [condition, log] {
        let session = session(|pause| {
            evaluate(pause, "going = false");
            Resume::Continue
        });
        session.debugger.set_breakpoint(breakpoint).unwrap();
        for round in 1..=8 {
            let remote = session.debugger.remote();
            let asker = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                assert!(remote.pause());
            });
            session.run(
                "var going = true, i = 0, start = Date.now();
while (going && Date.now() - start < 2000) {
  i = Math.abs(i) + 1;
}",
            );
            asker.join().unwrap();
            assert_eq!(session.stops().len(), round);
            assert_eq!(session.stops()[round - 1].0, Reason::Requested);
        }
    }
}

#[test]
fn a_pause_ends_with_its_context() {
    let session = session(|pause| {
        // SAFETY: the paused context, on its thread.
        let context = unsafe { Context::from_raw(pause.context() as *mut _) };
        assert!(!pause.is_ending());
        pause.debugger().remove_context(&context).unwrap();
        assert!(pause.is_ending());
        Resume::Over
    });
    session.stop_at(0);
    session.run("Math.abs(1);\nglobalThis.done = 1;");
    assert_eq!(session.stops().len(), 1);
    assert_eq!(session.number("done"), 1.0);
    assert!(session.debugger.is_attached());
}

#[test]
fn a_debugger_without_contexts_ends_with_its_vm() {
    agent::spawn("emptied".into(), || {
        let context = context();
        let session = attach(&context, go);
        session.debugger.remove_context(&context).unwrap();
        let remote = session.debugger.remote();
        // SAFETY: no script runs, and nothing below uses the context.
        unsafe { agent::destroy(context.raw(), None) }.unwrap();
        assert!(!session.debugger.is_attached());
        assert!(!remote.pause());
        session.debugger.detach();
    })
    .unwrap()
    .join()
    .unwrap();
}

#[test]
fn functions_that_wait_for_the_paused_one() {
    let names: Rc<RefCell<Vec<String>>> = Rc::default();
    let seen = names.clone();
    let session = session(move |pause| {
        let waiting = pause.async_frames(10).unwrap();
        *seen.borrow_mut() = waiting.into_iter().map(|at| at.function).collect();
        Resume::Continue
    });
    session.stop_at(2);
    session.run(
        "async function inner() {
  await 1;
  Math.abs(1);
}
async function outer() { await inner(); }
outer();",
    );
    session.context.drain_microtasks();
    assert_eq!(session.lines(), [2]);
    assert!(
        names.borrow().iter().any(|name| name.contains("outer")),
        "{names:?}"
    );
}

#[test]
fn an_async_function_is_one_frame_before_and_after_its_first_await() {
    let names = Rc::new(RefCell::new(Vec::new()));
    let seen = names.clone();
    let session = session(move |pause| {
        let page = pause.frames(0, 10).unwrap();
        assert_eq!(page.total as usize, page.list.len());
        let calls = page.list.iter().map(|at| (at.function.clone(), at.line));
        seen.borrow_mut().push(calls.collect::<Vec<_>>());
        Resume::Continue
    });
    session.stop_at(1);
    session.stop_at(3);
    session.stop_at(6);
    session.run(
        "async function inner() {
  Math.abs(1);
  await 1;
  Math.abs(2);
}
function value() {
  return Math.abs(3);
}
async function outer(at = value()) { await inner(); }
outer();",
    );
    session.context.drain_microtasks();
    let at = |name: &str, line: u32| (name.to_owned(), line);
    let names = names.borrow();
    assert_eq!(names[0][..2], [at("value", 6), at("outer", 8)]);
    assert_eq!(names[1][..2], [at("inner", 1), at("outer", 8)]);
    for calls in names.iter() {
        let outer = calls.iter().filter(|call| call.0 == "outer").count();
        assert!(outer <= 1, "{names:?}");
    }
    assert_eq!(names[2], [at("inner", 3)]);
}

#[test]
fn an_async_function_that_runs_a_generator_is_in_the_stack() {
    let names = Rc::new(RefCell::new(Vec::new()));
    let seen = names.clone();
    let session = session(move |pause| {
        let page = pause.frames(0, 10).unwrap();
        let calls = page.list.iter().map(|at| at.function.clone());
        seen.borrow_mut().push(calls.take(2).collect::<Vec<_>>());
        Resume::Continue
    });
    session.stop_at(1);
    session.run(
        "async function* gen() {
  Math.abs(1);
  yield 1;
}
async function inBody() { gen().next(); }
async function inDefault(at = gen().next()) {}
inBody();
inDefault();",
    );
    assert_eq!(*names.borrow(), [["gen", "inBody"], ["gen", "inDefault"]]);
}

// -- attach, detach, threads ---------------------------------------------------------------------------------

#[test]
fn an_array_with_holes_shows_the_elements_it_has() {
    let session = session(|pause| {
        let names = |code: &str| {
            let array = pause.evaluate(top(pause), code).unwrap().value;
            let found = pause.properties(array.id, 10).unwrap();
            let names: Vec<String> = found.list.into_iter().map(|at| at.name).collect();
            (names.join(","), found.total)
        };
        let late = "Object.assign(new Array(20), { 19: 42 })";
        assert_eq!(names(late), ("19,length".into(), 2));
        let far = "Object.assign([1], { 4000000000: 2, 3000000000: 3 })";
        assert_eq!(names(far), ("0,3000000000,4000000000,length".into(), 4));
        let accessor = "Object.defineProperty([,, 1], 1, { get() {} })";
        assert_eq!(names(accessor), ("1,2,length".into(), 3));
        let many = "Array.from({ length: 50 }, (_, i) => i)";
        assert_eq!(names(many), ("0,1,2,3,4,5,6,7,8,9".into(), 51));
        Resume::Continue
    });
    session.stop_at(1);
    session.run("var a = 1;\nMath.abs(a);");
    assert_eq!(session.stops().len(), 1);
}

#[test]
fn a_stop_ends_the_lookup_of_a_variable() {
    let session = session(|pause| {
        let scopes = pause.scopes(top(pause)).unwrap();
        let with = scopes.iter().find(|at| at.kind == ScopeKind::With).unwrap();
        let new = pause.evaluate(top(pause), "7").unwrap().value;
        pause.evaluate(top(pause), "state.armed = true").unwrap();
        let stopper = stop_soon(pause.debugger().remote());
        let set = pause.set_variable(with.id, "endless", new.id);
        assert_eq!(set, Err(Error::Stopped));
        stopper.join().unwrap();
        let threw = pause.set_variable(with.id, "broken", new.id);
        assert!(matches!(threw, Err(Error::Threw(_))), "{threw:?}");
        Resume::Continue
    });
    session.stop_at(7);
    session.run(
        "var state = { armed: false };
var trap = new Proxy({}, { has(_, name) {
  if (state.armed && name === 'endless') for (;;) {}
  if (state.armed && name === 'broken') throw new Error('no');
  return false;
} });
with (trap) {
  Math.abs(1);
}",
    );
    assert_eq!(session.stops().len(), 1);
}

#[test]
fn a_pause_inside_the_pause_of_another_vm_leaves_that_one_as_it_was() {
    let outer: Rc<RefCell<Option<Debugger>>> = Rc::default();
    let paused = outer.clone();
    let inner = session(move |_| {
        let pause = paused.borrow().as_ref().unwrap().current_pause().unwrap();
        assert!(matches!(pause.reason(), Reason::Breakpoint(_)));
        assert!(!pause.is_ending());
        Resume::Continue
    });
    inner.debugger.set_pause_on_debugger_statements(true);
    let stops = inner.log.clone();
    let session = session(move |_| {
        inner.run("debugger;");
        Resume::Continue
    });
    *outer.borrow_mut() = Some(session.debugger.clone());
    session.stop_at(0);
    session.run("Math.abs(1);");
    assert_eq!(session.stops().len(), 1);
    assert_eq!(stops.borrow().stops.len(), 1);
}

#[test]
fn one_debugger_a_vm_and_another_after_it() {
    let context = context();
    context
        .eval_named("function f() {\n  return 1;\n}", "app.js")
        .unwrap();
    let first = attach(&context, go);
    let again = Host {
        log: Rc::default(),
        on_pause: Box::new(go),
    };
    assert_eq!(
        Debugger::attach(&context, again).err(),
        Some(Error::AlreadyAttached)
    );
    first.stop_at(1);
    first.number("f()");
    let remote = first.debugger.remote();
    first.debugger.detach();
    assert!(!first.debugger.is_attached() && !remote.pause());
    assert_eq!(first.debugger.source(ScriptId(1)), Err(Error::Detached));
    first.number("f()");
    assert_eq!(first.stops().len(), 1);

    let second = attach(&context, go);
    second.stop_at(1);
    second.number("f()");
    assert_eq!(second.lines(), [1]);
    drop(second.debugger);
    assert_eq!(first.number("f()"), 1.0);
    assert_eq!(second.log.borrow().stops.len(), 1);
}

#[test]
fn detached_during_its_pause() {
    let context = context();
    let session = attach(&context, |pause| {
        pause.debugger().detach();
        assert!(pause.is_ending());
        assert_eq!(pause.frames(0, 1).unwrap_err(), Error::Detached);
        Resume::Over
    });
    session.stop_at(1);
    session.run("var a = Math.abs(1);\na = 2;\na = 3;");
    assert_eq!(session.stops().len(), 1);
    assert_eq!(session.number("a"), 3.0);
    attach(&context, go);
}

#[test]
fn a_paused_worker_is_terminated() {
    let (paused, is_paused) = mpsc::channel();
    let (give, take) = mpsc::channel();
    let worker = agent::spawn("debugged".into(), move || {
        let context = context();
        // SAFETY: made on this thread, which alone uses it.
        give.send(unsafe { agent::prepare(context.raw()) }).unwrap();
        let session = attach(&context, move |pause| {
            paused.send(()).unwrap();
            let end = Instant::now() + Duration::from_secs(20);
            while !pause.is_ending() {
                assert!(Instant::now() < end, "the pause never ended");
                std::thread::sleep(Duration::from_millis(2));
            }
            Resume::Over
        });
        session.stop_at(1);
        let source = "var a = 1;\na = 2;\nfor (;;) {}";
        let ended = context.eval_named(source, "app.js");
        assert!(ended.is_err());
        assert_eq!(session.stops().len(), 1);
        // SAFETY: no script runs, and nothing below uses the context.
        unsafe { agent::destroy(context.raw(), None) }.unwrap();
        assert!(!session.debugger.is_attached());
    })
    .unwrap();
    let handle = take.recv().unwrap();
    is_paused.recv().unwrap();
    assert!(handle.terminate());
    worker.join().unwrap();
}

#[test]
fn a_paused_vm_holds_no_other_thread() {
    let (paused, is_paused) = mpsc::channel();
    let (resume, resumed) = mpsc::channel::<()>();
    let worker = agent::spawn("paused".into(), move || {
        let session = session(move |_| {
            paused.send(()).unwrap();
            resumed.recv().unwrap();
            Resume::Continue
        });
        session.stop_at(0);
        session.run("6 * 7").as_number()
    })
    .unwrap();
    is_paused.recv().unwrap();
    let other = session(go);
    other.stop_at(0);
    other.run("1");
    assert_eq!(other.stops().len(), 1);
    other.run("setTimeout(() => { globalThis.done = 1; }, 0)");
    other.pump_until(|| other.context.eval("globalThis.done").unwrap().is_number());
    resume.send(()).unwrap();
    assert_eq!(worker.join().unwrap(), Some(42.0));
}

#[test]
fn without_the_jit() {
    if std::env::var_os("JSC_useJIT").is_some() {
        context();
        // SAFETY: JSC is initialized.
        assert_eq!(unsafe { glue::rjs_source_features() } & 1, 0);
        return;
    }
    let run = std::process::Command::new(std::env::current_exe().unwrap())
        .env("JSC_useJIT", "0")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success(), "{text}");
}
