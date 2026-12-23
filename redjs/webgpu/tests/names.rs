//! The names WebGPU adds to a context are the ones `WEB_GPU.names` lists. Its own process: a context
//! without the extension must come first. Needs no GPU.

use redjs::api::Context;
use redjs::trim::WEB_GPU;
use std::collections::BTreeSet;

fn context() -> Context {
    let c = Context::new();
    // SAFETY: the context is live and this thread made it.
    let rc = unsafe {
        assert_eq!(redjs::ffi::redjs_web_install(c.raw()), 0);
        redjs::ffi::redjs_webshim_install(c.raw(), core::ptr::null(), 0, core::ptr::null(), 0)
    };
    assert_eq!(rc, 0);
    c
}

fn names(ctx: &Context) -> BTreeSet<String> {
    let list = ctx
        .eval(
            "[globalThis, navigator, Object.getPrototypeOf(navigator)]
                .flatMap((o) => Object.getOwnPropertyNames(o)).join()",
        )
        .unwrap();
    let list = ctx.to_rust_string(list).unwrap();
    list.split(',').map(str::to_string).collect()
}

fn known(name: &str) -> bool {
    WEB_GPU.names.iter().any(|n| match n.strip_suffix('*') {
        Some(start) => name.starts_with(start),
        None => name == *n,
    })
}

#[test]
fn the_part_lists_every_name_webgpu_adds() {
    let without = names(&context());
    redjs_webgpu::register();
    let with = names(&context());
    let added: Vec<_> = with.difference(&without).collect();
    assert!(added.len() > 30, "{added:?}");
    let unknown: Vec<_> = added.into_iter().filter(|n| !known(n)).collect();
    assert!(
        unknown.is_empty(),
        "add these to WEB_GPU.names: {unknown:?}"
    );
}
