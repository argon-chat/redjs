//! Pipelines still compiling when they are used, with every compiler thread held busy.
use super::super::{deferred, try_handle, Kind, Resource};
use super::*;

const SETUP: &str = r#"
  globalThis.shade = (r, g, b) => d.createShaderModule({code: `
    @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
      return vec4f(f32(i % 2u) * 4 - 1, f32(i / 2u) * 4 - 1, 0, 1);
    }
    @fragment fn fs() -> @location(0) vec4f { return vec4f(${r}, ${g}, ${b}, 1); }`});
  globalThis.render = (module, label = '') => d.createRenderPipeline({label, layout: 'auto',
    vertex: {module}, fragment: {module, targets: [{format: 'rgba8unorm'}]}});
  globalThis.storage = values => {
    const b = d.createBuffer({size: values.length * 4, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC | GPUBufferUsage.COPY_DST});
    d.queue.writeBuffer(b, 0, new Uint32Array(values)); return b;
  };
  globalThis.words = async (buffer, count) => Array.from(new Uint32Array((await readBuffer(buffer, count * 4)).buffer));
  globalThis.bad = label => render(d.createShaderModule({code: `
    @vertex fn vs() -> @builtin(position) vec4f { return vec4f(0); }
    @fragment fn fs() -> @location(0) vec4u { return vec4u(1); }`}), label);
"#;

fn unfinished(c: &Context, name: &str) -> bool {
    let v = c.eval(&format!("globalThis.{name}")).unwrap();
    let resource = |kind| unsafe { try_handle(c.raw(), v.0, kind) }.map(|h| h.resource);
    match resource(Kind::RenderPipeline).or_else(|| resource(Kind::ComputePipeline)) {
        Some(Resource::RenderPipeline(p)) => !p.is_ready(),
        Some(Resource::ComputePipeline(p)) => !p.is_ready(),
        _ => panic!("{name} is not a pipeline"),
    }
}

#[test]
fn webgpu_commands_behind_an_unfinished_pipeline_run_in_order() {
    let _host = HostGuard::new();
    let c = ctx();
    run_gpu(&c, SETUP);
    let held = deferred::pool::hold();
    assert_eq!(
        run(
            &c,
            r#"
          globalThis.red = render(shade(1, 0, 0)); globalThis.green = render(shade(0, 1, 0));
          const layout = d.createBindGroupLayout({entries: [{binding: 0, visibility: GPUShaderStage.COMPUTE, buffer: {type: 'storage'}}]});
          globalThis.double = d.createComputePipeline({layout: d.createPipelineLayout({bindGroupLayouts: [layout]}),
            compute: {module: d.createShaderModule({code: `
              @group(0) @binding(0) var<storage, read_write> v: array<u32>;
              @compute @workgroup_size(1) fn main(@builtin(global_invocation_id) i: vec3u) { v[i.x] = v[i.x] * 2 + 1; }`})}});
          globalThis.values = storage([1, 2, 3, 4]); globalThis.copied = storage([0, 0, 0, 0]);
          globalThis.target = d.createTexture({size: [8, 8], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC});
          globalThis.pixels = d.createBuffer({size: 256 * 8, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
          const encoder = d.createCommandEncoder();
          const draw = (loadOp, record) => {
            const pass = encoder.beginRenderPass({colorAttachments: [{view: target.createView(), loadOp, storeOp: 'store', clearValue: [0, 0, 1, 1]}]});
            record(pass); pass.end();
          };
          draw('clear', p => { p.setScissorRect(0, 0, 4, 8); p.setPipeline(red); p.draw(3); });
          draw('load', p => { p.setPipeline(green); p.setScissorRect(0, 0, 8, 2); p.draw(3); });
          const compute = encoder.beginComputePass();
          compute.setPipeline(double);
          compute.setBindGroup(0, d.createBindGroup({layout, entries: [{binding: 0, resource: {buffer: values}}]}));
          compute.dispatchWorkgroups(3); compute.end();
          encoder.copyBufferToBuffer(values, 0, copied, 0, 16);
          encoder.clearBuffer(values, 0, 8);
          encoder.copyTextureToBuffer({texture: target}, {buffer: pixels, bytesPerRow: 256}, [8, 8]);
          globalThis.recorded = encoder.finish();
          return 'recorded';
        "#
        ),
        "recorded"
    );
    for name in ["red", "green", "double"] {
        assert!(unfinished(&c, name), "recording waited for {name}");
    }
    assert_eq!(
        run(
            &c,
            r#"
          d.queue.submit([recorded]);
          const p = await readBuffer(pixels, 256 * 8);
          const at = (x, y) => Array.from(p.slice(y * 256 + x * 4, y * 256 + x * 4 + 3)).join('.');
          return [at(0, 0), at(7, 1), at(3, 7), at(4, 7), await words(copied, 4), await words(values, 4)].join(' ');
        "#
        ),
        "0.255.0 0.255.0 255.0.0 0.0.255 3,5,7,4 0,0,7,4"
    );
    drop(held);
}

#[test]
fn webgpu_errors_of_an_unfinished_pipeline_keep_their_scope_and_order() {
    let _host = HostGuard::new();
    let c = ctx();
    run_gpu(&c, SETUP);
    let held = deferred::pool::hold();
    assert_eq!(
        run(
            &c,
            r#"
          d.pushErrorScope('validation');
          d.pushErrorScope('validation');
          bad('first'); globalThis.second = bad('second');
          const inner = d.popErrorScope();
          globalThis.good = render(shade(1, 1, 1));
          const outer = d.popErrorScope();
          const error = await inner;
          return [error instanceof GPUValidationError, error.message.includes('first'), await outer].join(' ');
        "#
        ),
        "true true "
    );
    // Unscoped: the errors of the commands follow the scope they were finished in, and the
    // pipeline's own goes to the device although a scope is open once it is made.
    assert_eq!(
        run(
            &c,
            r#"
          const events = []; d.addEventListener('uncapturederror', e => { e.preventDefault(); events.push(e.error.message.includes('stray')); });
          const stray = bad('stray');
          const target = d.createTexture({size: [8, 8], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT});
          const encoder = d.createCommandEncoder();
          const pass = encoder.beginRenderPass({colorAttachments: [{view: target.createView(), loadOp: 'clear', storeOp: 'store'}]});
          pass.setPipeline(stray); pass.draw(3); pass.end();
          d.pushErrorScope('validation');
          encoder.finish();
          const finished = await d.popErrorScope();
          while (!events.length) await new Promise(r => setTimeout(r, 1));
          return [finished instanceof GPUValidationError, events.join()].join(' ');
        "#
        ),
        "true true"
    );
    drop(held);
}

#[test]
fn webgpu_a_pass_left_open_behind_an_unfinished_pipeline_releases_its_encoder() {
    let _host = HostGuard::new();
    let c = ctx();
    run_gpu(&c, SETUP);
    let held = deferred::pool::hold();
    assert_eq!(
        run(
            &c,
            r#"
          globalThis.enc = d.createCommandEncoder();
          const target = d.createTexture({size: [8, 8], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT});
          const pass = enc.beginRenderPass({colorAttachments: [{view: target.createView(), loadOp: 'clear', storeOp: 'store'}]});
          pass.setPipeline(render(shade(1, 0, 0)));
          try { enc.finish(); return 'finished'; } catch (e) { return e.name; }
        "#
        ),
        "TypeError"
    );
    drop(held);
    let released = (0..200).any(|_| {
        unsafe { redjs::ffi::redjs_gc(c.raw(), 0) };
        run(
            &c,
            "try { d.queue.submit([enc.finish()]); return 'yes'; } catch { return 'no'; }",
        ) == "yes"
    });
    assert!(released, "the encoder stayed locked");
}

/// Compilers recurse over an expression, and need the stack a host gives the JS thread.
#[test]
fn webgpu_a_deeply_nested_shader_compiles_off_the_js_thread() {
    let work = || {
        let _host = HostGuard::new();
        let c = ctx();
        run_gpu(
            &c,
            r#"
          let e = "v[0]"; for (let i = 0; i < 110; i++) e = `(${e} * 3u + v[${i % 4}])`;
          globalThis.nested = {layout: "auto", compute: {module: d.createShaderModule({code: `
            @group(0) @binding(0) var<storage, read_write> v: array<u32>;
            @compute @workgroup_size(1) fn main() { v[0] = ${e}; }`})}};
          d.pushErrorScope("validation"); d.pushErrorScope("internal");
          globalThis.deep = d.createComputePipeline(nested); return true;
        "#,
        );
        while unfinished(&c, "deep") {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let made = "await d.createComputePipelineAsync(nested);
            return await d.popErrorScope() === null && await d.popErrorScope() === null;";
        assert_eq!(run(&c, made), "true");
    };
    let js = std::thread::Builder::new().stack_size(8 << 20);
    js.spawn(work).unwrap().join().unwrap();
}
