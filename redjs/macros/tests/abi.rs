use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};

static CHECKED: AtomicUsize = AtomicUsize::new(0);

// The macro crate tests its ABI without linking JavaScriptCore.
#[no_mangle]
extern "C" fn rjs_check_termination(global: *mut c_void) {
    CHECKED.store(global as usize, Ordering::Relaxed);
}

// This must type-check against the *target* ABI even when the proc macro
// itself runs on another architecture (for example Linux -> Apple Silicon).
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
type HostFn = unsafe extern "sysv64" fn(*mut c_void, *mut c_void) -> u64;
#[cfg(not(all(target_os = "windows", target_arch = "x86_64")))]
type HostFn = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u64;

#[redjs_macros::host_fn]
#[inline(never)]
unsafe fn callback(global: *mut c_void, frame: *mut c_void) -> u64 {
    if frame.is_null() {
        return 0;
    }
    (global as usize).wrapping_add(frame as usize) as u64
}

#[test]
fn target_host_callback_passes_arguments_and_returns_a_value() {
    let function: HostFn = callback;
    let function = std::hint::black_box(function);
    assert_eq!(
        unsafe { function(17usize as *mut c_void, 25usize as *mut c_void) },
        42
    );
    assert_eq!(CHECKED.load(Ordering::Relaxed), 17);
    assert_eq!(
        unsafe { function(23usize as *mut c_void, core::ptr::null_mut()) },
        0
    );
    assert_eq!(CHECKED.load(Ordering::Relaxed), 23);
    let native: HostFn = native;
    assert_eq!(unsafe { native(core::ptr::null_mut(), 42usize as _) }, 42);
    assert_eq!(CHECKED.load(Ordering::Relaxed), 23);
}

#[redjs_macros::native_host_fn]
unsafe fn native(_: *mut c_void, frame: *mut c_void) -> u64 {
    frame as usize as u64
}
