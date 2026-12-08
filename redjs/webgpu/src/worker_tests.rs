use super::{ctx, pump, run_gpu, s, HostGuard, SharedHost, SETUP};
use crate::{backend, shader_set};
use redjs::api::Context;
use std::ffi::c_void;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// The worker of a test. A test context is never released, so a failed test terminates its worker
/// here, or the next test would wait for it.
#[must_use]
struct Running<'a>(&'a Context);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.0.eval("w.terminate()");
        }
    }
}

/// Starts a worker running `body` in an async function; what it posts lands in `got`, a failure as
/// `{ error }`.
fn spawn<'a>(c: &'a Context, body: &str) -> Running<'a> {
    install_test_shader_loader();
    let deadline = Instant::now() + Duration::from_secs(20);
    while worker_states() > 0 {
        assert!(
            Instant::now() < deadline,
            "an earlier test's worker kept running"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let script = format!(
        "(async () => {{ {body}\n }})().catch(e => postMessage({{ error: String((e && e.stack) || e) }}));"
    );
    s(
        c,
        &format!(
            "globalThis.got = []; \
             globalThis.w = new Worker(URL.createObjectURL(new Blob([{script:?}], {{ type: 'text/javascript' }}))); \
             w.onmessage = e => got.push(e.data); \
             w.onerror = e => got.push({{ error: String(e.message) }}); 0"
        ),
    );
    Running(c)
}

fn until(c: &Context, expr: &str, ms: u64) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    loop {
        unsafe { pump(c) };
        if s(c, expr) == "true" {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The worker's `index`th message, as a string.
fn reply(c: &Context, index: usize) -> String {
    assert!(
        until(
            c,
            &format!("got.length > {index} || got.some(m => m && m.error)"),
            20_000
        ),
        "the worker posted nothing"
    );
    let error = s(c, "(got.find(m => m && m.error) || { error: '' }).error");
    assert!(error.is_empty(), "the worker failed: {error}");
    s(c, &format!("String(got[{index}])"))
}

fn parent_id(c: &Context) -> u64 {
    redjs::context::id_of(c.raw()).unwrap().0
}

/// Terminates the worker and waits for its thread to end.
fn end(c: &Context) {
    s(c, "w.terminate(); 0");
    let parent = parent_id(c);
    let deadline = Instant::now() + Duration::from_secs(20);
    while redjs::webapi::worker::live_workers()
        .iter()
        .any(|w| w.parent == parent)
    {
        assert!(Instant::now() < deadline, "a worker kept running");
        unsafe { pump(c) };
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn clients(worker: bool, g: Option<*mut c_void>) -> Vec<Arc<backend::Client>> {
    crate::states()
        .lock()
        .unwrap()
        .iter()
        .filter(|(&key, st)| st.worker == worker && g.is_none_or(|g| key == g as usize))
        .flat_map(|(_, st)| {
            st.clients
                .values()
                .filter_map(|r| r.client.upgrade())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn devices(worker: bool, g: Option<*mut c_void>) -> Vec<Arc<backend::Context>> {
    clients(worker, g)
        .into_iter()
        .map(|c| c.context.clone())
        .collect()
}

fn worker_states() -> usize {
    crate::states()
        .lock()
        .unwrap()
        .values()
        .filter(|st| st.worker)
        .count()
}

/// Promises of the worker's still waiting for native work.
fn worker_promises() -> usize {
    crate::states()
        .lock()
        .unwrap()
        .values()
        .filter(|st| st.worker)
        .map(|st| st.pending.len())
        .sum()
}

/// Waits for the worker's `index`th message and how long it took from `start`.
fn timed_reply(c: &Context, index: usize, start: Instant) -> (String, Duration) {
    let reply = reply(c, index);
    (reply, start.elapsed())
}

fn released(devices: &[Weak<backend::Context>]) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while devices.iter().any(|d| d.strong_count() > 0) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

#[redjs::host_fn]
unsafe fn load_test_shader(g: *mut c_void, cf: *mut c_void) -> u64 {
    let storage = wgpu::BindingType::Buffer {
        ty: wgpu::BufferBindingType::Storage { read_only: false },
        has_dynamic_offset: false,
        min_binding_size: None,
    };
    shader_set::load(
        g,
        redjs::webapi::util::cf_arg(cf, 0),
        shader_set::SetSource {
            label: "worker kernel".into(),
            wgsl: "@group(0) @binding(0) var<storage, read_write> out: array<u32>;\n\
                   @compute @workgroup_size(4) fn main(@builtin(global_invocation_id) id: vec3u) \
                   { out[id.x] = id.x * 3u + 1u; }"
                .into(),
            groups: vec![shader_set::SetGroup {
                name: "data".into(),
                index: 0,
                entries: vec![shader_set::SetEntry {
                    name: "out".into(),
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: storage,
                    count: None,
                }],
            }],
            blobs: None,
            pass: Some(shader_set::SetPass::Kernel {
                entry_point: "main".into(),
                workgroup_size: [4, 1, 1],
            }),
            features: Vec::new(),
        },
    )
}

/// What an embedder's worker init does for `loadShader`: a native function on the worker's global.
fn install_test_shader_loader() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        redjs::webapi::worker::set_worker_init(|_, g| unsafe {
            let name = "__loadTestShader";
            let f = redjs::webapi::util::make_fn(g, name, 1, load_test_shader);
            redjs::webapi::util::define(g, redjs::glue::rjs_global(g), name, f, 2);
        });
    });
}

#[test]
fn a_worker_runs_a_compute_shader_and_posts_the_result() {
    let _host = HostGuard::new();
    let c = ctx();
    let _worker = spawn(
        &c,
        &format!("{SETUP}\npostMessage((await computeValues(d, [0, 1, 2, 31, 65535])).join(','));"),
    );
    assert_eq!(reply(&c, 0), "3,10,17,220,458748");
    end(&c);
}

#[test]
fn a_worker_runs_a_loaded_shader_set() {
    let _host = HostGuard::new();
    let c = ctx();
    let _worker = spawn(
        &c,
        &format!(
            "{SETUP}
            const shader = __loadTestShader(d);
            const out = d.createBuffer({{size: 32, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC}});
            const pipeline = d.createComputePipeline({{layout: shader.pipelineLayout, compute: shader.compute}});
            const encoder = d.createCommandEncoder();
            const pass = encoder.beginComputePass();
            pass.setPipeline(pipeline);
            pass.setBindGroup(0, shader.bindGroup('data', {{out}}));
            pass.dispatchWorkgroups(...shader.dispatchSize(8));
            pass.end();
            d.queue.submit([encoder.finish()]);
            postMessage(Array.from(new Uint32Array((await readBuffer(out, 32)).buffer)).join(','));"
        ),
    );
    assert_eq!(reply(&c, 0), "1,4,7,10,13,16,19,22");
    end(&c);
}

#[test]
fn a_workers_device_is_its_own_on_the_hosts_adapter() {
    let host = HostGuard::new();
    let c = ctx();
    assert_eq!(run_gpu(&c, "globalThis.mainDevice = d; return 'ok';"), "ok");
    let _worker = spawn(
        &c,
        &format!("{SETUP}\nglobalThis.kept = d; postMessage('ready');"),
    );
    assert_eq!(reply(&c, 0), "ready");
    let main = devices(false, Some(c.raw()));
    assert!(!main.is_empty() && main.iter().all(|m| Arc::ptr_eq(m, &host.gpu)));
    let worker = devices(true, None);
    assert_eq!(worker.len(), 1);
    assert!(!Arc::ptr_eq(&worker[0], &host.gpu));
    assert!(!Arc::ptr_eq(&worker[0].device, &host.gpu.device));
    assert!(*worker[0].adapter == *host.gpu.adapter);
    drop(worker);
    end(&c);
}

#[test]
fn terminating_a_worker_with_gpu_work_pending_releases_its_device() {
    let _host = HostGuard::new();
    let c = ctx();
    let _worker = spawn(
        &c,
        &format!(
            "{SETUP}
            const n = d.createBuffer({{size: 4, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST}});
            d.queue.writeBuffer(n, 0, new Uint32Array([1 << 25]));
            const out = d.createBuffer({{size: 16384, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC}});
            const read = d.createBuffer({{size: 16384, usage: GPUBufferUsage.MAP_READ | GPUBufferUsage.COPY_DST}});
            const module = d.createShaderModule({{code: `
              @group(0) @binding(0) var<storage, read> n: array<u32>;
              @group(0) @binding(1) var<storage, read_write> out: array<u32>;
              @compute @workgroup_size(64) fn main(@builtin(global_invocation_id) id: vec3u) {{
                var x = id.x;
                for (var i = 0u; i < n[0]; i++) {{ x = x * 1664525u + 1013904223u; }}
                out[id.x] = x;
              }}`}});
            const pipeline = d.createComputePipeline({{layout: 'auto', compute: {{module, entryPoint: 'main'}}}});
            const group = d.createBindGroup({{layout: pipeline.getBindGroupLayout(0), entries: [
              {{binding: 0, resource: {{buffer: n}}}}, {{binding: 1, resource: {{buffer: out}}}}]}});
            const e = d.createCommandEncoder();
            const pass = e.beginComputePass();
            pass.setPipeline(pipeline); pass.setBindGroup(0, group); pass.dispatchWorkgroups(64); pass.end();
            e.copyBufferToBuffer(out, 0, read, 0, 16384);
            d.queue.submit([e.finish()]);
            read.mapAsync(GPUMapMode.READ).then(() => postMessage('late'), () => {{}});
            d.queue.onSubmittedWorkDone().then(() => postMessage('late'), () => {{}});
            // Compiling may well finish before the terminate: only the GPU work is sure to be pending.
            d.createComputePipelineAsync({{layout: 'auto', compute: {{module, entryPoint: 'main'}}}})
              .then(() => postMessage('pipeline'), () => {{}});
            postMessage('pending');"
        ),
    );
    assert_eq!(reply(&c, 0), "pending");
    let in_flight = worker_promises();
    let owned: Vec<_> = devices(true, None).iter().map(Arc::downgrade).collect();
    end(&c);
    assert!(
        in_flight >= 2,
        "the dispatch ended before the worker was terminated ({in_flight} promises waiting)"
    );
    assert_eq!(owned.len(), 1);
    assert_eq!(worker_states(), 0, "the worker's WebGPU state outlived it");
    assert!(released(&owned), "the worker's device outlived it");
    until(&c, "false", 300);
    assert_eq!(s(&c, "String(got.includes('late'))"), "false");
    assert_eq!(
        run_gpu(&c, "return (await computeValues(d, [5])).join(',');"),
        "38"
    );
}

#[test]
fn a_worker_gets_an_uncaptured_error_without_waiting_for_its_loop() {
    let _host = HostGuard::new();
    let c = ctx();
    let _worker = spawn(
        &c,
        &format!(
            "{SETUP}
            const start = performance.now();
            d.onuncapturederror = () => postMessage(performance.now() - start);
            d.createBuffer({{size: 4, usage: GPUBufferUsage.MAP_READ | GPUBufferUsage.MAP_WRITE}});"
        ),
    );
    let uncaptured: f64 = reply(&c, 0).parse().unwrap();
    assert!(uncaptured < 300.0, "uncapturederror took {uncaptured} ms");
    end(&c);
}

/// A worker that has its device and then goes idle, posting `lost:<reason>` and `error` as they come.
fn idle_worker(c: &Context) -> Running<'_> {
    let worker = spawn(
        c,
        &format!(
            "{SETUP}
            d.lost.then(info => postMessage('lost:' + info.reason));
            d.onuncapturederror = () => postMessage('error');
            postMessage('ready');"
        ),
    );
    assert_eq!(reply(c, 0), "ready");
    // Long enough for the worker's loop to be in its idle wait.
    until(c, "false", 50);
    worker
}

#[test]
fn a_native_loss_of_a_workers_device_reaches_it_at_once() {
    let _host = HostGuard::new();
    let c = ctx();
    let _worker = idle_worker(&c);
    let own = devices(true, None).pop().unwrap();
    let start = Instant::now();
    own.device.destroy();
    let _ = own.device.poll(wgpu::PollType::Poll);
    drop(own);
    let (lost, waited) = timed_reply(&c, 1, start);
    assert_eq!(lost, "lost:destroyed");
    assert!(
        waited < Duration::from_millis(500),
        "device.lost took {waited:?}"
    );
    end(&c);
}

#[test]
fn an_error_recorded_off_the_js_thread_reaches_a_sleeping_worker_at_once() {
    let _host = HostGuard::new();
    let c = ctx();
    let _worker = idle_worker(&c);
    let client = clients(true, None).pop().unwrap();
    let start = Instant::now();
    client.record_error("validation", "an error a helper thread recorded");
    drop(client);
    let (error, waited) = timed_reply(&c, 1, start);
    assert_eq!(error, "error");
    assert!(
        waited < Duration::from_millis(500),
        "uncapturederror took {waited:?}"
    );
    end(&c);
}

#[test]
fn a_drain_does_not_wake_its_window_for_what_it_delivers() {
    let _host = HostGuard::new();
    let c = ctx();
    assert_eq!(
        run_gpu(
            &c,
            "globalThis.events = 0; d.onuncapturederror = () => events++; return 'ok';"
        ),
        "ok"
    );
    let client = clients(false, Some(c.raw())).pop().unwrap();
    let waker = redjs::web::waker(redjs::context::id_of(c.raw()).unwrap());
    while waker.wait(Duration::ZERO) {}
    client.record_error("validation", "an error a helper thread recorded");
    unsafe { pump(&c) };
    assert_eq!(s(&c, "String(events)"), "1");
    assert!(
        !waker.wait(Duration::ZERO),
        "the drain woke its window for an event it delivered itself"
    );
}

#[test]
fn a_worker_cannot_get_a_device_once_the_renderer_is_lost() {
    let _host = HostGuard::new();
    let renderer = renderer_device();
    backend::set_host(Some(Arc::new(SharedHost(renderer.clone()))));
    renderer.notify_lost("unknown", "the renderer's device was removed");
    let c = ctx();
    let _worker = spawn(
        &c,
        "const adapter = await navigator.gpu.requestAdapter();
         try { await adapter.requestDevice(); postMessage('device'); }
         catch (e) { postMessage(e.name); }",
    );
    assert_eq!(reply(&c, 0), "OperationError");
    end(&c);
}

/// A device of its own, as a renderer's would be, so losing it touches no other test.
fn renderer_device() -> Arc<backend::Context> {
    let physical = super::physical();
    let adapter = physical.adapter.clone();
    let (features, limits) = backend::shareable_capabilities(&adapter);
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("redjs WebGPU worker loss test"),
        required_features: features,
        required_limits: limits,
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))
    .unwrap();
    Arc::new(backend::Context::from_shared(
        adapter,
        Arc::new(device),
        Arc::new(queue),
    ))
}

#[test]
fn a_renderer_loss_reaches_a_sleeping_worker_at_once() {
    let _host = HostGuard::new();
    let renderer = renderer_device();
    backend::set_host(Some(Arc::new(SharedHost(renderer.clone()))));
    let c = ctx();
    let _worker = spawn(
        &c,
        &format!(
            "{SETUP}
            d.lost.then(info => postMessage('lost:' + info.reason));
            postMessage('ready');"
        ),
    );
    assert_eq!(reply(&c, 0), "ready");
    // Long enough for the worker's loop to be in its idle wait.
    until(&c, "false", 50);
    let start = Instant::now();
    renderer.notify_lost("unknown", "the renderer's device was removed");
    assert_eq!(reply(&c, 1), "lost:unknown");
    let waited = start.elapsed();
    assert!(
        waited < Duration::from_millis(500),
        "device.lost took {waited:?}"
    );
    end(&c);
}

#[test]
fn a_worker_has_no_canvas_or_element_sources() {
    let _host = HostGuard::new();
    let c = ctx();
    let _worker = spawn(
        &c,
        &format!(
            "{SETUP}
            const absent = typeof GPUCanvasContext === 'undefined' && typeof GPUExternalTexture === 'undefined'
              && typeof VideoFrame === 'undefined' && !('importExternalTexture' in d)
              && typeof OffscreenCanvas === 'undefined';
            const usage = GPUTextureUsage.COPY_DST | GPUTextureUsage.COPY_SRC | GPUTextureUsage.RENDER_ATTACHMENT;
            const t = d.createTexture({{size: [2, 1], format: 'rgba8unorm', usage}});
            let refused = 'none';
            try {{ d.queue.copyExternalImageToTexture({{source: {{width: 1, height: 1}}}}, {{texture: t}}, [1, 1]); }}
            catch (e) {{ refused = e.name; }}
            d.queue.copyExternalImageToTexture(
              {{source: new ImageData(new Uint8ClampedArray([7, 8, 9, 255]), 1, 1)}}, {{texture: t}}, [1, 1]);
            const bitmap = await createImageBitmap(new ImageData(new Uint8ClampedArray([1, 2, 3, 255]), 1, 1));
            d.queue.copyExternalImageToTexture({{source: bitmap}}, {{texture: t, origin: [1, 0]}}, [1, 1]);
            const b = d.createBuffer({{size: 256, usage: GPUBufferUsage.MAP_READ | GPUBufferUsage.COPY_DST}});
            const e = d.createCommandEncoder();
            e.copyTextureToBuffer({{texture: t}}, {{buffer: b, bytesPerRow: 256}}, [2, 1]);
            d.queue.submit([e.finish()]);
            await b.mapAsync(GPUMapMode.READ);
            const pixels = Array.from(new Uint8Array(b.getMappedRange()).slice(0, 8)).join(',');
            postMessage([absent, refused, pixels].join(';'));"
        ),
    );
    assert_eq!(reply(&c, 0), "true;TypeError;7,8,9,255,1,2,3,255");
    end(&c);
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
        cb: core::mem::size_of::<Counters>() as u32,
        ..Default::default()
    };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    counters.private_usage
}

/// A measurement, not a check: `cargo test -p redjs-webgpu worker_device_memory -- --ignored --nocapture`.
#[cfg(windows)]
#[test]
#[ignore]
fn worker_device_memory() {
    let _host = HostGuard::new();
    let c = ctx();
    assert_eq!(
        run_gpu(&c, "return (await computeValues(d, [1])).join(',');"),
        "10"
    );
    let mb = |b: usize, a: usize| (a as f64 - b as f64) / (1024.0 * 1024.0);
    for round in 0..2 {
        let before = private_bytes();
        let plain_worker = spawn(&c, "postMessage('ready');");
        assert_eq!(reply(&c, 0), "ready");
        let plain = private_bytes();
        end(&c);
        drop(plain_worker);
        let before_gpu = private_bytes();
        let _gpu_worker = spawn(
            &c,
            &format!("{SETUP}\npostMessage((await computeValues(d, [1])).join(','));"),
        );
        assert_eq!(reply(&c, 0), "10");
        let gpu = private_bytes();
        end(&c);
        std::thread::sleep(Duration::from_millis(500));
        let after = private_bytes();
        println!(
            "round {round}: plain worker {:+.1} MiB, worker with a device {:+.1} MiB, after it ended {:+.1} MiB",
            mb(before, plain),
            mb(before_gpu, gpu),
            mb(before_gpu, after)
        );
    }
}
