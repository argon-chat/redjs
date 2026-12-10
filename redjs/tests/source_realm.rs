#![cfg(all(feature = "native-aot", not(feature = "no-interpreter")))]

#[test]
#[ignore = "requires a closed image built for the target in REDJS_TEST_CLOSED_IMAGE"]
fn closed_image_allows_source_in_a_dedicated_vm() {
    use redjs::{agent, aot, api::Context};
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
    assert!(agent::source_realm_available());
}
