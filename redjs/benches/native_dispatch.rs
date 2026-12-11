use redjs::{
    api::{Context, Value},
    ffi,
};
use std::ffi::c_void;
use std::time::Instant;
unsafe extern "C" fn bare(_: *mut c_void, _: *mut c_void) -> u64 {
    Value::int32(1).0
}
unsafe extern "C" fn data(_: *mut c_void, _: *mut c_void, p: *mut c_void) -> u64 {
    Value::int32(p as usize as i32).0
}
fn main() {
    let c = Context::new();
    unsafe {
        let mut f = 0;
        let name = [98u16];
        assert_eq!(
            ffi::redjs_function_create(c.raw(), name.as_ptr(), 1, 0, bare as _, &mut f),
            0
        );
        c.global_set("b", Value(f)).unwrap();
        assert_eq!(
            ffi::redjs_function_create_with_data(
                c.raw(),
                name.as_ptr(),
                1,
                0,
                data as _,
                2usize as _,
                &mut f
            ),
            0
        );
        c.global_set("d", Value(f)).unwrap();
    }
    c.eval("globalThis.measure=()=>{let sum=0; for(let n=0;n<500000;n++)sum+=b()+d();return sum}")
        .unwrap();
    for i in 0..8 {
        let at = Instant::now();
        assert_eq!(c.eval("measure()").unwrap().as_number(), Some(1500000.));
        if i >= 2 {
            println!("{}", at.elapsed().as_micros())
        }
    }
}
