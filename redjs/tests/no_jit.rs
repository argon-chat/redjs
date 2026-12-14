#![cfg(not(feature = "no-interpreter"))]

use redjs::{api::Context, ffi, glue};

#[test]
fn invalid_calls_throw_in_the_interpreter() {
    // SAFETY: this test has its own process and initializes JSC before creating a VM.
    assert_eq!(unsafe { ffi::redjs_init(c"useJIT=false".as_ptr()) }, 0);
    let ctx = Context::new();
    assert_eq!(unsafe { glue::rjs_source_features() } & 1, 0);
    for source in [
        "({}).f()",
        "({ a: null }).a()",
        "new (() => 1)()",
        "(1)(2)",
        "undefined()",
        "Math()",
        "new 5",
        "({}).t`x`",
        "(5)(...[1])",
        "for (const item of { [Symbol.iterator]() { return { next: 1 } } }) {}",
        "null.f()",
        "null.f",
        "class A {} A()",
        "[1].map(5)",
        "const [a] = 5",
    ] {
        let result = ctx.eval(&format!(
            "(() => {{ try {{ {source}; }} catch (e) {{ return e instanceof TypeError }} return false }})()"
        )).unwrap();
        assert_eq!(result.as_bool(), Some(true), "{source}");
    }
    let missing = ctx
        .eval("try { missingName } catch (e) { e instanceof ReferenceError }")
        .unwrap();
    assert_eq!(missing.as_bool(), Some(true));
    assert_eq!(ctx.eval("6 * 7").unwrap().as_number(), Some(42.0));
}
