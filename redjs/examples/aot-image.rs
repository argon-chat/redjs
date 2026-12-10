use redjs::api::{Context, HostArgs, Value};
use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("info") => println!("{{\"target\":\"{}-{}\",\"frontend\":\"{}\",\"engine\":\"{}\",\"tableId\":\"{}\",\"compileOptions\":\"{}\"}}", std::env::consts::ARCH,std::env::consts::OS,redjs::aot::FRONTEND_REVISION,redjs::aot::ENGINE_VERSION,redjs::aot::BUILD_TABLE_ID,redjs::aot::COMPILE_OPTIONS),
        #[cfg(windows)]
        Some("run-two") => return run_two(args.get(2).ok_or("first container required")?, args.get(3).ok_or("second container required")?),
        #[cfg(windows)]
        Some("run-two-teardown") => return run_two_teardown(args.get(2).ok_or("first container required")?, args.get(3).ok_or("second container required")?),
        #[cfg(all(windows, feature = "workers"))]
        Some("run-worker") => return run_worker(args.get(2).ok_or("app container required")?, args.get(3).ok_or("worker container required")?, args.get(4).map(String::as_str)),
        Some("run-verified") => return run_verified(args.get(2).ok_or("image path required")?, selected_profile(args.get(3).map(String::as_str))?),
        Some("probe-source-thread") => return probe_source_thread(args.get(2).ok_or("image path required")?),
        Some("reject-handles") => return reject_handles(args.get(2).ok_or("corrupt image path required")?),
        Some("run-stress") => return run_stress(args.get(2).ok_or("image path required")?, selected_profile(args.get(3).map(String::as_str))?),
        Some("run-web") => return run_web(args.get(2).ok_or("image path required")?, selected_profile(args.get(3).map(String::as_str))?, args.get(4).is_some_and(|x| x=="switch"), false),
        Some("run-web-host-startup") => return run_web(args.get(2).ok_or("image path required")?, selected_profile(args.get(3).map(String::as_str))?, false, true),
        Some("run-web-host-startup-jit") => return run_web_host_startup_jit(args.get(2).ok_or("source path required")?),
        Some("reject-image") => {
            let path=args.get(2).ok_or("image path required")?;
            let identity: [u8;16]=std::fs::read(format!("{path}.identity"))?.try_into().map_err(|_|"invalid identity")?;
            let profile=selected_profile(args.get(3).map(String::as_str))?;
            let error=unsafe{redjs::aot::load_image_with_profile(Path::new(path),identity,profile)}.expect_err("invalid image accepted");
            assert!(!redjs::aot::is_active());assert!(redjs::aot::memory_settings().is_none());
            println!("rejected={error};active=false");
        }
        Some("reject-late-profile") => {
            let path=args.get(2).ok_or("image path required")?;
            let identity: [u8;16]=std::fs::read(format!("{path}.identity"))?.try_into().map_err(|_|"invalid identity")?;
            let _jit=Context::new();
            let error=unsafe{redjs::aot::load_image_with_profile(Path::new(path),identity,redjs::aot::MemoryProfile::Compact)}.expect_err("late profile accepted");
            assert!(!redjs::aot::is_active());assert!(redjs::aot::memory_settings().is_none());
            println!("late_rejected={error};active=false");
        }
        Some("compile") => {
            let input = std::fs::read(args.get(2).ok_or("IR path required")?)?;
            let image = unsafe { redjs::aot::compile_ir(&input) }?;
            let out = args.get(3).ok_or("output path required")?;
            std::fs::write(out, &image.bytes)?;
            std::fs::write(format!("{out}.identity"), image.identity)?;
            std::fs::write(
                format!("{out}.entries"),
                image
                    .entries
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )?;
            println!(
                "image_bytes={} entries={:?} diagnostics={}",
                image.bytes.len(),
                image.entries,
                image.diagnostics
            );
        }
        Some("run") => {
            let path = args.get(2).ok_or("image path required")?;
            let identity: [u8; 16] = std::fs::read(format!("{path}.identity"))?
                .try_into()
                .map_err(|_| "invalid identity")?;
            load_selected(path,identity,selected_profile(args.get(3).map(String::as_str))?,false)?;
            let context = Context::new();
            let host = context.function("__sk_aot_probe", 1, |_global, frame| {
                let args = unsafe { HostArgs::new(frame) };
                Value::number(args.arg(0).as_number().unwrap_or(0.0) * 7.0).0
            })?;
            context.global_set("__sk_aot_probe", host)?;
            let entries = std::fs::read_to_string(format!("{path}.entries"))?;
            let entry: u32 = entries.lines().next().ok_or("no entry")?.parse()?;
            assert!(matches!(context.run_aot_module(0), Err(redjs::api::Error::BadArg)));
    assert!(matches!(context.run_aot_module(u32::MAX), Err(redjs::api::Error::BadArg)));
    let evaluation = context.run_aot_module(entry).map_err(|error| match error {
                redjs::api::Error::Exception(value) => context
                    .to_rust_string(value)
                    .unwrap_or_else(|_| "JS exception".into()),
                other => other.to_string(),
            })?;
            if matches!(evaluation, redjs::aot::ModuleEvaluation::Pending(_)) { return Err("entry still awaits host work".into()); }
            context.gc();
            let result = context.global_get("__sk_aot_answer")?;
            println!(
                "aot_active={} answer={}",
                redjs::aot::is_active(),
                context.to_number(result)?
            );
            if context.to_number(result)? != 42.0 {
                return Err("native callback result did not equal 42".into());
            }
        }
        _ => {
            return Err("usage: aot-image compile INPUT.ir OUTPUT.image | run OUTPUT.image [default|compact] | run-web OUTPUT.image [default|compact] [switch] | run-web-host-startup IMAGE [default|compact] | run-web-host-startup-jit SOURCE.js | run-stress IMAGE [default|compact] | run-verified IMAGE [default|compact] | reject-handles CORRUPT_IMAGE | reject-image IMAGE [default|compact] | reject-late-profile IMAGE".into())
        }
    }
    Ok(())
}

fn selected_profile(
    value: Option<&str>,
) -> Result<redjs::aot::MemoryProfile, Box<dyn std::error::Error>> {
    match value {
        None | Some("default") => Ok(redjs::aot::MemoryProfile::Default),
        Some("compact") => Ok(redjs::aot::MemoryProfile::Compact),
        _ => Err("memory profile must be default or compact".into()),
    }
}
fn probe_source_thread(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    let identity = std::fs::read(format!("{path}.identity"))?
        .try_into()
        .map_err(|_| "invalid identity")?;
    load_selected(path, identity, redjs::aot::MemoryProfile::Default, false)?;
    let main = Context::new();
    let policy = "(function(){try{return eval('6*7')}catch(e){return e.name}})()";
    let main_result = main.to_rust_string(main.eval(policy)?)?;
    println!("image realm: {main_result}");
    if main_result != "EvalError" {
        return Err("Supply a closed image to verify its source policy".into());
    }
    let thread =
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(move || -> Result<(), String> {
                redjs::aot::use_no_image_on_thread();
                let context = Context::new();
                let result = context
                    .eval(policy)
                    .and_then(|v| context.to_rust_string(v))
                    .map_err(|e| e.to_string())?;
                unsafe {
                    redjs::agent::destroy(context.raw(), None)
                        .map_err(|_| "The VM is still entered")?
                };
                println!("image-free realm: {result}");
                if result == "42" {
                    Ok(())
                } else {
                    Err(result)
                }
            })?;
    thread
        .join()
        .map_err(|_| "The image-free thread panicked")??;
    Ok(())
}

fn load_selected(
    path: &str,
    identity: [u8; 16],
    profile: redjs::aot::MemoryProfile,
    check_switch: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use redjs::aot::{self, MemoryProfile};
    if profile == MemoryProfile::Default {
        unsafe { aot::load_image(Path::new(path), identity) }?;
    } else {
        unsafe { aot::load_image_with_profile(Path::new(path), identity, profile) }?;
    }
    let settings = aot::memory_settings().ok_or("accepted image lacks settings")?;
    assert_eq!(settings.profile, profile);
    assert!(
        settings.initial_image_read_only,
        "initial image mapping must be read-only"
    );
    if profile == MemoryProfile::Compact {
        assert_eq!(settings.structure_heap_size_kb, 262144);
        assert_eq!(settings.marked_block_cage_size_mb, 1024);
    }
    println!("memory={settings:?}");
    if check_switch {
        let other = if profile == MemoryProfile::Default {
            MemoryProfile::Compact
        } else {
            MemoryProfile::Default
        };
        let error = unsafe { aot::load_image_with_profile(Path::new(path), identity, other) }
            .expect_err("profile switch accepted");
        assert_eq!(aot::memory_settings(), Some(settings));
        assert!(aot::is_active());
        println!("switch_rejected={error};original_profile_preserved=true");
    }
    Ok(())
}

fn run_web(
    path: &str,
    profile: redjs::aot::MemoryProfile,
    check_switch: bool,
    verify_host_startup: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let identity: [u8; 16] = std::fs::read(format!("{path}.identity"))?
        .try_into()
        .map_err(|_| "invalid identity")?;
    load_selected(path, identity, profile, check_switch)?;
    run_web_loaded(path, verify_host_startup)
}
fn run_web_loaded(path: &str, verify_host_startup: bool) -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};
    let context = Context::new();
    unsafe {
        assert_eq!(redjs::ffi::redjs_web_install(context.raw()), 0);
        assert_eq!(
            redjs::ffi::redjs_webshim_install(
                context.raw(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                0
            ),
            0
        );
    }
    println!("web_bootstrap_before_native_entry=ok");
    context.global_set("__SK_AOT_HOST__", context.global())?;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let host = context.function("__sk_aot_probe", 1, move |global, frame| {
        count.fetch_add(1, Ordering::SeqCst);
        let args = unsafe { HostArgs::new(frame) };
        let value = args.arg(0).as_number().unwrap_or(0.0);
        unsafe { redjs::ffi::redjs_gc(global, 0) };
        Value::number(value * 7.0).0
    })?;
    context.global_set("__sk_aot_probe", host)?;
    let entry: u32 = std::fs::read_to_string(format!("{path}.entries"))?
        .lines()
        .next()
        .ok_or("no entry")?
        .parse()?;
    let evaluation = context.run_aot_module(entry).map_err(|error| match error {
        redjs::api::Error::Exception(value) => context
            .to_rust_string(value)
            .unwrap_or_else(|_| "JS exception".into()),
        other => other.to_string(),
    })?;
    println!("initial={evaluation:?}");
    if verify_host_startup {
        assert_eq!(
            context.to_rust_string(context.global_get("__sk_aot_math_guard")?)?,
            "native-locked",
            "compiled Math.abs write was accepted or did not preserve the original"
        );
        let refusal = context.to_rust_string(context.global_get("__sk_aot_math_refusal")?)?;
        assert!(
            refusal.contains("Math.abs"),
            "unexpected mutation refusal: {refusal}"
        );
        println!("compiled_math_abs_after_host_startup=native-locked;{refusal}");
        let result = context.eval_named("20 + 22", "host-eval-probe.js")?;
        assert_eq!(context.to_number(result)?, 42.0);
        let policy = context.eval_named("JSON.stringify([(() => {try {(0,eval)('42');return 'allowed';}catch(e){return e.name;}})(), (() => {try {new Function('return 42');return 'allowed';}catch(e){return e.name;}})()])", "image-policy-probe.js")?;
        assert_eq!(
            context.to_rust_string(policy)?,
            "[\"EvalError\",\"EvalError\"]",
            "closed fixture must retain its image's evaluation policy"
        );
        println!("closed_image_js_eval_and_function=refused;trusted_host_program=42");
    }
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        unsafe { redjs::ffi::redjs_pump(context.raw(), 7, std::ptr::null_mut()) };
        if context
            .to_number(context.global_get("__sk_aot_answer")?)
            .unwrap_or(0.0)
            == 42.0
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    context.gc();
    assert!(matches!(
        context.run_aot_module(0),
        Err(redjs::api::Error::BadArg)
    ));
    assert!(matches!(
        context.run_aot_module(u32::MAX),
        Err(redjs::api::Error::BadArg)
    ));
    for (name, expected) in [
        ("__sk_aot_clone", "ok"),
        ("__sk_aot_url", "example.invalid"),
        ("__sk_aot_event", "1"),
        ("__sk_aot_async", "42"),
        (
            "__sk_aot_builtins",
            "[true,\"ok\",42,2,true,\"abc\",1234,6]",
        ),
    ] {
        assert_eq!(
            context.to_rust_string(context.global_get(name)?)?,
            expected,
            "{name}"
        );
    }
    for name in [
        "__sk_aot_clone",
        "__sk_aot_url",
        "__sk_aot_event",
        "__sk_aot_async",
        "__sk_aot_builtins",
    ] {
        println!(
            "{name}={}",
            context.to_rust_string(context.global_get(name)?)?
        );
    }
    for name in [
        "__sk_aot_plain",
        "__sk_aot_array",
        "__sk_aot_callback",
        "__sk_aot_map",
        "__sk_aot_date",
        "__sk_aot_error",
    ] {
        let value = context.global_get(name)?;
        let mut info = redjs::glue::RjsBrandInfo::default();
        let brand = unsafe { redjs::glue::rjs_brand(context.raw(), value.0, &mut info) };
        println!("brand:{name}={brand} flags={}", info.flags);
    }
    let answer = context.to_number(context.global_get("__sk_aot_answer")?)?;
    println!(
        "native={};answer={answer};rust_calls={}",
        redjs::aot::is_active(),
        calls.load(Ordering::SeqCst)
    );
    assert_eq!(answer, 42.0);
    assert!(calls.load(Ordering::SeqCst) >= 2);
    Ok(())
}

fn run_web_host_startup_jit(source_path: &str) -> Result<(), Box<dyn std::error::Error>> {
    assert!(
        !redjs::aot::is_active(),
        "JIT contrast requires a fresh process without an image"
    );
    let context = Context::new();
    unsafe {
        assert_eq!(redjs::ffi::redjs_web_install(context.raw()), 0);
        assert_eq!(
            redjs::ffi::redjs_webshim_install(
                context.raw(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                0
            ),
            0
        );
    }
    context.global_set("__SK_AOT_HOST__", context.global())?;
    let callback = context.function("__sk_aot_probe", 1, |_global, frame| {
        let arguments = unsafe { HostArgs::new(frame) };
        Value::number(arguments.arg(0).as_number().unwrap_or(0.0) * 7.0).0
    })?;
    context.global_set("__sk_aot_probe", callback)?;
    let source = std::fs::read_to_string(source_path)?;
    // Direct embedding API, not the JS indirect eval disabled by native images.
    context.eval_named(&source, "aot-host-startup-jit.js")?;
    assert_eq!(
        context.to_rust_string(context.global_get("__sk_aot_math_guard")?)?,
        "jit-writable",
        "JIT contrast did not restore its accepted write"
    );
    assert_eq!(
        context.to_rust_string(context.global_get("__sk_aot_math_refusal")?)?,
        ""
    );
    println!("same_source_math_abs=jit-writable;original_restored=true");
    Ok(())
}
fn run_stress(
    path: &str,
    profile: redjs::aot::MemoryProfile,
) -> Result<(), Box<dyn std::error::Error>> {
    use redjs::{ffi, glue, webapi::util as u};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let identity: [u8; 16] = std::fs::read(format!("{path}.identity"))?
        .try_into()
        .map_err(|_| "invalid identity")?;
    load_selected(path, identity, profile, true)?;
    let context = Context::new();
    context.global_set("__SK_AOT_HOST__", context.global())?;
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let host = context.function("__sk_aot_stress_gc", 1, move |global, frame| unsafe {
        let args = HostArgs::new(frame);
        let token = args.arg(0).as_number().unwrap_or(f64::NAN);
        if !token.is_finite() || token < 0.0 || token.fract() != 0.0 {
            return u::throw_type_error(global, "invalid stress GC token");
        }
        counter.fetch_add(1, Ordering::SeqCst);
        ffi::redjs_gc(global, 0);
        // Reenter the compiled JS callback while the allocating compiled loop
        // and its Rust callback are live. That callback never calls this host.
        let reenter = u::get(global, glue::rjs_global(global), "__sk_aot_stress_reenter");
        match u::call(global, reenter, u::UNDEF, &[Value::number(token).0]) {
            Ok(value) if u::dec_f64(value) == Some(((token as u32) ^ 0x5A5A) as f64) => {
                Value::number(token + 1.0).0
            }
            Ok(_) => u::throw_type_error(global, "compiled reentry result corrupted"),
            Err(error) => {
                glue::rjs_throw(global, error);
                u::UNDEF
            }
        }
    })?;
    context.global_set("__sk_aot_stress_gc", host)?;
    let entry: u32 = std::fs::read_to_string(format!("{path}.entries"))?
        .lines()
        .next()
        .ok_or("no entry")?
        .parse()?;
    let evaluation = context.run_aot_module(entry).map_err(|error| match error {
        redjs::api::Error::Exception(value) => context
            .to_rust_string(value)
            .unwrap_or_else(|_| "JS exception".into()),
        other => other.to_string(),
    })?;
    if matches!(evaluation, redjs::aot::ModuleEvaluation::Pending(_)) {
        return Err("stress unexpectedly awaits host work".into());
    }
    context.gc();
    let verified = context.call(
        context.global_get("__sk_aot_stress_verify")?,
        Value::undefined(),
        &[],
    )?;
    assert_eq!(
        context.to_number(verified)?,
        128.0,
        "retained samples after final GC"
    );
    assert_eq!(
        context.to_rust_string(context.global_get("__sk_aot_stress_result")?)?,
        "ok"
    );
    let stats = context.to_rust_string(context.global_get("__sk_aot_stress_stats")?)?;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        61,
        "explicit GC/reentry callback count"
    );
    println!("stress={stats}");
    println!(
        "native={};stress=ok;rust_gc_reentries={}",
        redjs::aot::is_active(),
        calls.load(Ordering::SeqCst)
    );
    Ok(())
}

fn open_image(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .access_mode(0xA0000000)
            .share_mode(1 | 4)
            .open(path)
    }
    #[cfg(unix)]
    {
        std::fs::File::open(path)
    }
}
fn run_verified(
    path: &str,
    profile: redjs::aot::MemoryProfile,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{Seek, SeekFrom};
    #[cfg(unix)]
    use std::os::unix::fs::symlink as symlink_file;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file;
    let original = std::fs::canonicalize(path)?;
    let fixture = original
        .parent()
        .ok_or("image parent required")?
        .join(format!("verified-file-{}", std::process::id()));
    std::fs::create_dir(&fixture)?;
    let replacement = fixture.join("replacement.image");
    let alias = fixture.join("selected.image");
    let mut corrupt = std::fs::read(&original)?;
    corrupt[..16].fill(0);
    std::fs::write(&replacement, corrupt)?;
    symlink_file(&original, &alias)?;
    let identity: [u8; 16] = std::fs::read(format!("{path}.identity"))?
        .try_into()
        .map_err(|_| "invalid identity")?;
    let mut file = open_image(&alias)?;
    let verified_sha = redjs::aot::digest_reader(&file)?;
    std::fs::remove_file(&alias)?;
    symlink_file(&replacement, &alias)?;
    let reopened = open_image(&alias)?;
    assert_ne!(
        redjs::aot::digest_reader(reopened)?,
        verified_sha,
        "symlink was not retargeted"
    );
    file.seek(SeekFrom::Start(0))?;
    assert_eq!(
        redjs::aot::digest_reader(&file)?,
        verified_sha,
        "pinned file changed"
    );
    unsafe { redjs::aot::load_image_file_with_profile(&file, identity, profile) }?;
    assert!(file.metadata()?.len() > 0, "loader consumed caller handle");
    let settings = redjs::aot::memory_settings().ok_or("missing verified-file settings")?;
    assert_eq!(settings.profile, profile);
    assert!(settings.initial_image_read_only);
    drop(file); // Engine must keep its own duplicate, including executable mappings.
    println!("memory={settings:?}");
    println!("retargeted=true;verified_file_sha={verified_sha};reopened_path_differs=true;caller_file_dropped=true;fixture={}",fixture.display());
    run_web_loaded(path, false)
}
fn reject_handles(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    unsafe extern "C" {
        fn rjs_aot_load_handle_with_profile(file: isize, identity: *const u8, profile: u32) -> u32;
    }
    #[cfg(windows)]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessHandleCount(process: isize, count: *mut u32) -> i32;
    }
    use std::io::{Seek, SeekFrom};
    #[cfg(unix)]
    use std::os::fd::AsRawFd;
    #[cfg(windows)]
    use std::os::windows::io::AsRawHandle;
    let mut file = open_image(Path::new(path))?;
    let expected = redjs::aot::digest_reader(&file)?;
    let identity: [u8; 16] = std::fs::read(format!("{path}.identity"))?
        .try_into()
        .map_err(|_| "invalid identity")?;
    #[cfg(windows)]
    let handle = file.as_raw_handle() as isize;
    #[cfg(unix)]
    let handle = file.as_raw_fd() as isize;
    // Warm the engine before counting so one-time initialization is excluded.
    assert_eq!(
        unsafe { rjs_aot_load_handle_with_profile(handle, identity.as_ptr(), 0) },
        3
    );
    #[cfg(windows)]
    let count = || {
        let mut value = 0;
        assert_ne!(
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut value) },
            0
        );
        value
    };
    #[cfg(unix)]
    let count = || {
        std::fs::read_dir(if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        })
        .unwrap()
        .count()
    };
    let before = count();
    for _ in 0..1000 {
        // Descriptor zero is a valid Unix file; only Windows treats a null
        // HANDLE as invalid before reading it.
        #[cfg(windows)]
        assert_eq!(
            unsafe { rjs_aot_load_handle_with_profile(0, identity.as_ptr(), 0) },
            17
        );
        assert_eq!(
            unsafe { rjs_aot_load_handle_with_profile(-1, identity.as_ptr(), 0) },
            17
        );
        assert_eq!(
            unsafe { rjs_aot_load_handle_with_profile(handle, identity.as_ptr(), u32::MAX) },
            11
        );
        assert_eq!(
            unsafe { rjs_aot_load_handle_with_profile(handle, identity.as_ptr(), 0) },
            3
        );
    }
    let after = count();
    assert_eq!(after, before, "failed loads leaked kernel handles");
    file.seek(SeekFrom::Start(0))?;
    assert_eq!(
        redjs::aot::digest_reader(&file)?,
        expected,
        "caller handle invalidated"
    );
    assert!(!redjs::aot::is_active());
    assert!(redjs::aot::memory_settings().is_none());
    println!("rejected_iterations=1000;handles_before={before};handles_after={after};caller_file_usable=true;active=false");
    Ok(())
}

#[cfg(windows)]
unsafe fn image_in_container(path: &str) -> Result<&'static [u8], Box<dyn std::error::Error>> {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> *const u8;
    }
    let wide: Vec<u16> = std::path::Path::new(path)
        .canonicalize()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let base = LoadLibraryW(wide.as_ptr());
    if base.is_null() {
        return Err(format!("cannot load {path}").into());
    }
    let le32 = |at: usize| u32::from_le_bytes(*(base.add(at) as *const [u8; 4])) as usize;
    let le16 = |at: usize| u16::from_le_bytes(*(base.add(at) as *const [u8; 2])) as usize;
    let pe = le32(0x3c);
    let table = pe + 24 + le16(pe + 20);
    for index in 0..le16(pe + 6) {
        let at = table + index * 40;
        if std::slice::from_raw_parts(base.add(at), 8) == b".skapp\0\0" {
            let start = le32(at + 12);
            let size = u64::from_le_bytes(*(base.add(start + 32) as *const [u8; 8])) as usize;
            return Ok(std::slice::from_raw_parts(base.add(start), size));
        }
    }
    Err(format!("{path} holds no image").into())
}

#[cfg(windows)]
fn sidecar(path: &str) -> Result<([u8; 16], u32), Box<dyn std::error::Error>> {
    let identity = std::fs::read(format!("{path}.identity"))?
        .try_into()
        .map_err(|_| "invalid identity")?;
    let entry = std::fs::read_to_string(format!("{path}.entries"))?
        .trim()
        .parse()?;
    Ok((identity, entry))
}

#[cfg(windows)]
fn start_realm(entry: u32) -> Result<Context, String> {
    let context = Context::new();
    context
        .global_set("__SK_AOT_HOST__", context.global())
        .map_err(|e| e.to_string())?;
    context.run_aot_module(entry).map_err(|error| match error {
        redjs::api::Error::Exception(value) => context
            .to_rust_string(value)
            .unwrap_or_else(|_| "JS exception".into()),
        other => other.to_string(),
    })?;
    Ok(context)
}

#[cfg(windows)]
fn tick(context: &Context) -> Result<String, String> {
    let f = context.global_get("__tick").map_err(|e| e.to_string())?;
    let out = context
        .call(f, context.global(), &[])
        .map_err(|e| e.to_string())?;
    context.to_rust_string(out).map_err(|e| e.to_string())
}

/// Two images in one process: the first on this thread, the second on a thread of its own.
#[cfg(windows)]
fn run_two(first: &str, second: &str) -> Result<(), Box<dyn std::error::Error>> {
    let (identity, entry) = sidecar(first)?;
    let bytes = unsafe { image_in_container(first)? };
    unsafe {
        redjs::aot::load_module_image_with_profile(
            bytes,
            identity,
            redjs::aot::MemoryProfile::Default,
        )?
    };
    let further = unsafe { image_in_container(second)? };
    let admitted = unsafe { redjs::aot::admit_further_images(&[further]) };
    println!(
        "admitted: {admitted:?}; {:?}",
        redjs::aot::admission_report()
    );
    if admitted != [true] {
        return Err("the second image was not admitted".into());
    }
    let main = start_realm(entry)?;
    println!("main: {}", tick(&main)?);

    let (identity, entry) = sidecar(second)?;
    let (to_worker, from_main) = std::sync::mpsc::channel::<()>();
    let (to_main, from_worker) = std::sync::mpsc::channel::<String>();
    let worker =
        std::thread::Builder::new()
            .stack_size(8 << 20)
            .spawn(move || -> Result<(), String> {
                unsafe { redjs::aot::load_further_image_on_thread(further, identity)? };
                let context = start_realm(entry)?;
                to_main.send(tick(&context)?).unwrap();
                while from_main.recv().is_ok() {
                    for _ in 0..2000 {
                        tick(&context)?;
                    }
                    context.gc();
                    to_main.send(tick(&context)?).unwrap();
                }
                Ok(())
            })?;
    println!("worker: {}", from_worker.recv()?);
    println!("main after the second image: {}", tick(&main)?);
    for round in 0..5 {
        to_worker.send(())?;
        for _ in 0..2000 {
            tick(&main)?;
        }
        main.gc();
        println!(
            "round {round}: main {} worker {}",
            tick(&main)?,
            from_worker.recv()?
        );
    }
    let again = start_realm(sidecar(first)?.1)?;
    println!("a second realm of the first image: {}", tick(&again)?);
    drop(to_worker);
    worker.join().unwrap()?;

    let plain = std::thread::spawn(|| {
        redjs::aot::use_no_image_on_thread();
        let context = Context::new();
        let out = context
            .eval("[1,2,3].map(x => x * 2).join()")
            .map_err(|e| e.to_string())?;
        context.to_rust_string(out).map_err(|e| e.to_string())
    });
    println!("a thread with no image: {}", plain.join().unwrap()?);
    println!("main at the end: {}", tick(&main)?);
    Ok(())
}

#[cfg(windows)]
fn private_bytes() -> usize {
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_faults: u32,
        sizes: [usize; 8],
        private_usage: usize,
    }
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    }
    let mut counters = Counters {
        cb: std::mem::size_of::<Counters>() as u32,
        ..Default::default()
    };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    counters.private_usage
}

/// Runs `body` on a new 8 MiB thread, which hands its context's termination handle back; this
/// thread keeps ticking `main`, terminates the worker after `after`, and waits for its teardown.
#[cfg(windows)]
fn terminate_worker(
    main: &Context,
    after: std::time::Duration,
    body: impl FnOnce(std::sync::mpsc::Sender<redjs::agent::TerminationHandle>) -> Result<String, String>
        + Send
        + 'static,
) -> Result<(String, std::time::Duration), Box<dyn std::error::Error>> {
    let (to_main, from_worker) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(move || body(to_main))?;
    let handle = from_worker.recv()?;
    let until = std::time::Instant::now() + after;
    while std::time::Instant::now() < until {
        tick(main)?;
    }
    if !handle.terminate() {
        return Err("the worker was gone before its termination".into());
    }
    let requested = std::time::Instant::now();
    while !worker.is_finished() {
        tick(main)?;
    }
    let report = worker.join().unwrap()?;
    Ok((report, requested.elapsed()))
}

/// Expects `outcome` to be the termination of the script of `context`, then destroys it.
#[cfg(windows)]
fn end_terminated(
    context: Context,
    handle: &redjs::agent::TerminationHandle,
    outcome: redjs::api::Result<Value>,
) -> Result<(), String> {
    let g = context.raw();
    let terminated = match outcome {
        Err(redjs::api::Error::Exception(v)) => unsafe { redjs::agent::is_termination(g, v.0) },
        _ => false,
    };
    if !terminated || !unsafe { redjs::agent::terminating(g) } {
        return Err(format!(
            "the script ended without a termination: {outcome:?}"
        ));
    }
    if context.eval("globalThis.__after = 1").is_ok()
        || !context
            .global_get("__after")
            .is_ok_and(|v| v.is_undefined())
    {
        return Err("a terminated context ran script".into());
    }
    unsafe { redjs::agent::destroy(g, Some(handle)) }.map_err(|_| "script on the stack".to_string())
}

/// The second image on worker threads, each terminated mid-loop and destroyed before the next
/// loads it again, while the first image keeps running here; then threads that run no image.
#[cfg(windows)]
fn run_two_teardown(first: &str, second: &str) -> Result<(), Box<dyn std::error::Error>> {
    const ROUNDS: usize = 60;
    const WARM: usize = 10;
    let (identity, entry) = sidecar(first)?;
    let bytes = unsafe { image_in_container(first)? };
    unsafe {
        redjs::aot::load_module_image_with_profile(
            bytes,
            identity,
            redjs::aot::MemoryProfile::Default,
        )?
    };
    let further = unsafe { image_in_container(second)? };
    if unsafe { redjs::aot::admit_further_images(&[further]) } != [true] {
        return Err("the second image was not admitted".into());
    }
    let main = start_realm(entry)?;
    println!("main: {}", tick(&main)?);

    let (identity, entry) = sidecar(second)?;
    let mut before = 0;
    for round in 0..ROUNDS {
        if round == WARM {
            main.gc();
            before = private_bytes();
        }
        let spin = ["__spin", "__spinEmpty", "__spinNative"][round % 3];
        let (report, stopped) = terminate_worker(
            &main,
            std::time::Duration::from_millis(40),
            move |to_main| {
                unsafe { redjs::aot::load_further_image_on_thread(further, identity)? };
                let context = start_realm(entry)?;
                let handle = unsafe { redjs::agent::prepare(context.raw()) };
                let ticked = tick(&context)?;
                to_main.send(handle.clone()).unwrap();
                let f = context.global_get(spin).map_err(|e| e.to_string())?;
                let outcome = context.call(f, context.global(), &[]);
                let spun = context
                    .global_get("__spun")
                    .and_then(|v| context.to_number(v))
                    .unwrap_or(-1.0);
                end_terminated(context, &handle, outcome)?;
                Ok(format!("{ticked}, {spin} ran {spun} times"))
            },
        )?;
        if round % 10 == 0 || round == ROUNDS - 1 {
            println!(
                "round {round}: worker {report}, stopped and destroyed in {stopped:?}; main {}",
                tick(&main)?
            );
        }
    }
    main.gc();
    let grown = private_bytes() as f64 - before as f64;
    println!(
        "image workers: {:.0} bytes of private memory per round after {WARM} warm rounds",
        grown / (ROUNDS - WARM) as f64
    );

    for round in 0..10 {
        let (report, stopped) =
            terminate_worker(&main, std::time::Duration::from_millis(40), |to_main| {
                redjs::aot::use_no_image_on_thread();
                let context = Context::new();
                let handle = unsafe { redjs::agent::prepare(context.raw()) };
                let mapped = context
                    .eval("[1, 2, 3].map((x) => x * 2).join()")
                    .and_then(|v| context.to_rust_string(v))
                    .map_err(|e| e.to_string())?;
                to_main.send(handle.clone()).unwrap();
                let outcome = context.eval("globalThis.n = 0; for (;;) { n++; }");
                end_terminated(context, &handle, outcome)?;
                Ok(mapped)
            })?;
        if round % 5 == 0 {
            println!(
                "a thread with no image, round {round}: {report}, stopped and destroyed in {stopped:?}"
            );
        }
    }
    println!("main at the end: {}", tick(&main)?);
    Ok(())
}

/// The app's image on this thread; a real `Worker` whose script the embedder's provider runs from a
/// second image, exchanging messages and a transferred buffer, terminated and started again. With a
/// third container, an audio worklet's first module runs from it.
#[cfg(all(windows, feature = "workers"))]
fn run_worker(
    app: &str,
    worker: &str,
    worklet: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    use redjs::webapi::worker::{self, ScriptImage, ScriptKind};
    use std::time::{Duration, Instant};

    let (identity, entry) = sidecar(app)?;
    let bytes = unsafe { image_in_container(app)? };
    unsafe {
        redjs::aot::load_module_image_with_profile(
            bytes,
            identity,
            redjs::aot::MemoryProfile::Default,
        )?
    };
    let mut further = vec![unsafe { image_in_container(worker)? }];
    if let Some(worklet) = worklet {
        further.push(unsafe { image_in_container(worklet)? });
    }
    let admitted = unsafe { redjs::aot::admit_further_images(&further) };
    println!(
        "admitted: {admitted:?}; {:?}",
        redjs::aot::admission_report()
    );
    if admitted.contains(&false) {
        return Err("a further image was not admitted".into());
    }
    let (worker_identity, worker_entry) = sidecar(worker)?;
    let worker_image = ScriptImage {
        bytes: further[0],
        identity: worker_identity,
        entry: worker_entry,
    };
    let worklet_image = match worklet {
        Some(path) => {
            let (identity, entry) = sidecar(path)?;
            Some(ScriptImage {
                bytes: further[1],
                identity,
                entry,
            })
        }
        None => None,
    };
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = std::sync::Arc::clone(&asked);
    worker::set_script_images(move |request| {
        seen.lock().unwrap().push(format!(
            "{:?} {} {} ({} bytes of source)",
            request.kind,
            request.url,
            request.path,
            request.source.len()
        ));
        match request.kind {
            ScriptKind::Worker if request.path == "worker.js" => Some(worker_image),
            ScriptKind::Worklet if request.path == "processor.js" => worklet_image,
            _ => None,
        }
    });

    let root = std::env::temp_dir().join(format!("redjs-aot-worker-{}", std::process::id()));
    std::fs::create_dir_all(&root)?;
    std::fs::write(
        root.join("worker.js"),
        "postMessage('hello from the source');",
    )?;
    std::fs::write(
        root.join("processor.js"),
        "registerProcessor('from-source', class extends AudioWorkletProcessor { process() { return false; } });",
    )?;
    let scripts: Vec<u16> = root.to_string_lossy().encode_utf16().collect();
    let context = Context::new();
    let g = context.raw();
    unsafe {
        assert_eq!(redjs::ffi::redjs_web_install(g), 0);
        assert_eq!(
            redjs::ffi::redjs_webshim_install(
                g,
                scripts.as_ptr(),
                scripts.len(),
                std::ptr::null(),
                0
            ),
            0
        );
    }
    context.global_set("__SK_AOT_HOST__", context.global())?;
    let js_error = |error: redjs::api::Error| match error {
        redjs::api::Error::Exception(value) => context
            .to_rust_string(value)
            .unwrap_or_else(|_| "JS exception".into()),
        other => other.to_string(),
    };
    context.run_aot_module(entry).map_err(js_error)?;
    let call = |name: &str| -> Result<String, String> {
        let f = context.global_get(name).map_err(|e| e.to_string())?;
        let out = context
            .call(f, context.global(), &[])
            .map_err(|e| e.to_string())?;
        context.to_rust_string(out).map_err(|e| e.to_string())
    };
    let pump_until = |what: &str, limit: Duration| -> Result<String, String> {
        let until = Instant::now() + limit;
        loop {
            unsafe { redjs::ffi::redjs_pump(g, 7, std::ptr::null_mut()) };
            let log = call("__log")?;
            if log.contains(what) {
                return Ok(log);
            }
            if Instant::now() >= until {
                return Err(format!("waited for {what:?}; the log is {log:?}"));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    for round in 0..3 {
        let started = Instant::now();
        println!("round {round}: {}", call("__start")?);
        pump_until("hello", Duration::from_secs(10))?;
        let first = started.elapsed();
        println!("round {round}: {}", call("__send")?);
        let log = pump_until("after:", Duration::from_secs(10))?;
        println!("round {round}: first message after {first:?}; log {log}");
        if !log.starts_with("hello from the image|sum:3145728|buffer:1048576:9|after:0") {
            return Err(format!("unexpected exchange: {log}").into());
        }
        println!("round {round}: {}", call("__stop")?);
        let until = Instant::now() + Duration::from_secs(10);
        while !worker::live_workers().is_empty() {
            if Instant::now() >= until {
                return Err("the terminated worker did not exit".into());
            }
            unsafe { redjs::ffi::redjs_pump(g, 7, std::ptr::null_mut()) };
            std::thread::sleep(Duration::from_millis(1));
        }
        println!("round {round}: the worker exited");
    }

    if worklet.is_some() {
        println!("worklet: {}", call("__worklet")?);
        let log = pump_until("worklet:", Duration::from_secs(10))?;
        println!("worklet log: {log}");
        if !log.contains("worklet:from-image") {
            return Err(format!("the worklet did not run its image: {log}").into());
        }
    }
    for line in asked.lock().unwrap().iter() {
        println!("provider asked: {line}");
    }
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}
