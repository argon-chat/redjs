use redjs::{agent, api::Context, trampoline};
use std::rc::Rc;

#[test]
fn destroying_contexts_returns_their_callback_slots_and_captures() {
    struct OnDrop(Context);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            assert!(self
                .0
                .function("late", 0, |_, _| redjs::api::Value::undefined().0)
                .is_err());
        }
    }
    let main = Context::new();
    let survivor = main
        .function("live", 0, |_, _| redjs::api::Value::int32(7).0)
        .unwrap();
    main.global_set("live", survivor).unwrap();
    unsafe {
        let group = redjs::capi::JSContextGetGroup(main.raw());
        let other = redjs::capi::JSGlobalContextCreateInGroup(group, std::ptr::null_mut());
        let realm = Context::from_raw(other);
        let old = realm
            .function("original", 0, |_, _| redjs::api::Value::int32(3).0)
            .unwrap();
        main.global_set("retained", old).unwrap();
        assert_eq!(main.eval("retained()").unwrap().as_number(), Some(3.0));
        redjs::ffi::redjs_context_release(other);
        let replacement = main
            .function("replacement", 0, |_, _| redjs::api::Value::int32(9).0)
            .unwrap();
        main.global_set("replacement", replacement).unwrap();
        assert!(main
            .eval("retained() === undefined && replacement() === 9")
            .unwrap()
            .as_bool()
            .unwrap());
    }
    let raw = main.raw() as usize;
    let message = agent::spawn("callback-affinity-test".into(), move || {
        // SAFETY: the owner is waiting and the C API serializes VM entry.
        let other = unsafe { Context::from_raw(raw as _) };
        let rejected = other
            .eval("try { live(); 'called' } catch (e) { e.message }")
            .unwrap();
        other.to_rust_string(rejected).unwrap()
    })
    .unwrap()
    .join()
    .unwrap();
    assert!(message.contains("registering thread"), "{message}");
    let entry = std::thread::spawn(|| {
        trampoline::acquire_closure(|_, _| redjs::api::Value::int32(23).0).unwrap() as usize
    })
    .join()
    .unwrap();
    let name = "shared".encode_utf16().collect::<Vec<_>>();
    let mut shared = 0;
    unsafe {
        assert_eq!(
            redjs::glue::rjs_function_create(
                main.raw(),
                name.as_ptr(),
                name.len(),
                0,
                entry as *const _,
                &mut shared
            ),
            0
        );
    }
    main.global_set("shared", redjs::api::Value(shared))
        .unwrap();
    assert_eq!(main.eval("shared()").unwrap().as_number(), Some(23.0));
    let before = trampoline::slots_used();
    for _ in 0..1000 {
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(|| {
                let context = Context::new();
                let guard = OnDrop(unsafe { Context::from_raw(context.raw()) });
                let capture = Rc::new([42_u8; 1024]);
                let probe = Rc::downgrade(&capture);
                let function = context
                    .function("read", 0, move |_, _| {
                        let _ = &guard;
                        redjs::api::Value::int32(i32::from(capture[0])).0
                    })
                    .unwrap();
                context.global_set("read", function).unwrap();
                assert_eq!(context.eval("read()").unwrap().as_number(), Some(42.0));
                unsafe { agent::destroy(context.raw(), None).unwrap() };
                assert!(probe.upgrade().is_none());
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(trampoline::slots_used(), before);
    }
    assert_eq!(main.eval("live()").unwrap().as_number(), Some(7.0));
}
