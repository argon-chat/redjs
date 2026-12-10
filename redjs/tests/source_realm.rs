#![cfg(all(feature = "native-aot", not(feature = "no-interpreter")))]

#[test]
#[ignore = "requires a closed image built for the target in REDJS_TEST_CLOSED_IMAGE"]
fn closed_image_allows_source_in_a_dedicated_vm() {
    use redjs::{
        agent, aot,
        api::Context,
        module_loader::{self, Fetch, ModuleLoader},
    };
    let path = std::env::var("REDJS_TEST_CLOSED_IMAGE").unwrap();
    let identity = std::fs::read(format!("{path}.identity"))
        .unwrap()
        .try_into()
        .unwrap();
    // SAFETY: this integration test is the only test in a fresh process, before any VM exists.
    unsafe { aot::load_image(std::path::Path::new(&path), identity) }.unwrap();
    let main = Context::new();
    let result = main
        .eval("(() => { try { return eval('6*7') } catch(e) { return e.name } })()")
        .unwrap();
    assert_eq!(main.to_rust_string(result).unwrap(), "EvalError");
    struct Loader;
    impl ModuleLoader for Loader {
        fn resolve(&self, key: &str, _: &str) -> Result<String, String> {
            Ok(key.into())
        }
        fn fetch(&self, _: &str, _: &str, request: Fetch) {
            request.source("export default 42", "plugin:test");
        }
    }
    let source = agent::spawn("closed-source-test".into(), || {
        let c = module_loader::context(std::rc::Rc::new(Loader)).unwrap();
        let value = c.eval("eval('6*7')").unwrap().as_number();
        let loaded = c.eval("import('plugin:test').then(m=>m.default)").unwrap();
        c.drain_microtasks();
        let (state, result) = c.promise_info(loaded).unwrap();
        assert_eq!(state, 1);
        assert_eq!(result.as_number(), value);
        unsafe { agent::destroy(c.raw(), None) }.unwrap();
        value
    })
    .unwrap()
    .join()
    .unwrap();
    assert_eq!(source, Some(42.0));
    assert_eq!(module_loader::source_available(), source.is_some());
}
