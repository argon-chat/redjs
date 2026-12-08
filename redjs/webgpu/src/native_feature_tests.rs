//! wgpu's native features: requested by name, gated per device, and working on a real GPU.
//! Each test skips when this machine's adapter lacks the feature.
use super::*;

const HELPERS: &str = r#"
  globalThis.scope = async (f, device = d, filter = 'validation') => { device.pushErrorScope(filter); await f(); return await device.popErrorScope(); };
  globalThis.featured = async (...names) => names.every(n => adapter.features.has(n)) ? await adapter.requestDevice({requiredFeatures: names}) : null;
  globalThis.typeError = f => { try { f(); } catch (e) { return e instanceof TypeError; } return false; };
  globalThis.storage = (device, data, usage = 0) => {
    const b = device.createBuffer({size: data.byteLength, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC | GPUBufferUsage.COPY_DST | usage});
    device.queue.writeBuffer(b, 0, data); return b;
  };
  globalThis.dispatch = async (device, code, resources, layout = 'auto') => {
    device.pushErrorScope('validation');
    const module = device.createShaderModule({code});
    const pipeline = device.createComputePipeline({layout: layout === 'auto' ? 'auto' : device.createPipelineLayout({bindGroupLayouts: [layout]}), compute: {module}});
    const group = device.createBindGroup({layout: layout === 'auto' ? pipeline.getBindGroupLayout(0) : layout,
      entries: resources.map((resource, binding) => ({binding, resource}))});
    const encoder = device.createCommandEncoder();
    const pass = encoder.beginComputePass(); pass.setPipeline(pipeline); pass.setBindGroup(0, group); pass.dispatchWorkgroups(1); pass.end();
    device.queue.submit([encoder.finish()]);
    const error = await device.popErrorScope();
    if (error) throw new Error(error.message + (await module.getCompilationInfo()).messages.map(m => m.message).join());
  };
  globalThis.words = async (device, buffer, Type = Uint32Array) => Array.from(new Type((await readBuffer(buffer, buffer.size, device)).buffer));
"#;

fn native(c: &Context, body: &str) -> String {
    run_gpu(c, &format!("{HELPERS}\n{body}"))
}

fn expect(test: &str, result: &str, ran: &str) {
    assert!(
        result == ran || result.starts_with("unsupported"),
        "{test}: {result}"
    );
    eprintln!("{test}: {result}");
}

#[test]
fn webgpu_every_adapter_feature_can_be_requested_with_what_it_implies() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const names = Array.from(adapter.features);
      const all = await adapter.requestDevice({requiredFeatures: names});
      const missing = names.filter(n => !all.features.has(n));
      const implied = [['wgpu-shader-int64-atomic-all-ops', 'wgpu-shader-int64'], ['wgpu-texture-int64-atomic', 'wgpu-texture-atomic']]
        .filter(([f]) => adapter.features.has(f));
      const impliedOk = [];
      for (const [feature, needed] of implied) {
        const one = await adapter.requestDevice({requiredFeatures: [feature]});
        impliedOk.push(one.features.has(needed)); one.destroy();
      }
      let unknown = null;
      try { await adapter.requestDevice({requiredFeatures: ['wgpu-not-a-feature']}); } catch (e) { unknown = e.name; }
      const works = await computeValues(all, [1, 2]);
      all.destroy();
      return [missing.join() || 'none', impliedOk.every(Boolean), unknown, works.join()].join(';');
    "#,
    );
    assert_eq!(result, "none;true;NotSupportedError;10,17", "{result}");
}

#[test]
fn webgpu_16_bit_norm_formats_store_and_sample() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const refused = typeError(() => d.createTexture({size: [2, 2], format: 'rgba16unorm', usage: GPUTextureUsage.TEXTURE_BINDING}));
      const fd = await featured('wgpu-texture-format-16-bit-norm');
      if (!fd) return 'unsupported:' + refused;
      const make = format => fd.createTexture({size: [1, 1], format, usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST});
      const unorm = make('rgba16unorm'), snorm = make('r16snorm');
      fd.queue.writeTexture({texture: unorm}, new Uint16Array([65535, 32768, 0, 65535]), {bytesPerRow: 8}, [1, 1]);
      fd.queue.writeTexture({texture: snorm}, new Int16Array([-32767]), {bytesPerRow: 2}, [1, 1]);
      const out = storage(fd, new Float32Array(5));
      await dispatch(fd, `
        @group(0) @binding(0) var u: texture_2d<f32>;
        @group(0) @binding(1) var s: texture_2d<f32>;
        @group(0) @binding(2) var<storage, read_write> o: array<f32, 5>;
        @compute @workgroup_size(1) fn main() {
          let a = textureLoad(u, vec2i(0), 0); let b = textureLoad(s, vec2i(0), 0);
          o[0] = a.r; o[1] = a.g; o[2] = a.b; o[3] = a.a; o[4] = b.r;
        }`, [unorm.createView(), snorm.createView(), {buffer: out}]);
      const v = (await words(fd, out, Float32Array)).map(x => x.toFixed(2));
      fd.destroy();
      return [refused, unorm.format, v.join()].join(';');
    "#,
    );
    expect(
        "16-bit norm",
        &result,
        "true;rgba16unorm;1.00,0.50,0.00,1.00,-1.00",
    );
}

#[test]
fn webgpu_nv12_and_p010_planes_are_written_and_read_through_plane_views() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const refused = typeError(() => d.createTexture({size: [4, 4], format: 'nv12', usage: GPUTextureUsage.TEXTURE_BINDING}));
      const shader = `
        @group(0) @binding(0) var y: texture_2d<f32>;
        @group(0) @binding(1) var uv: texture_2d<f32>;
        @group(0) @binding(2) var<storage, read_write> o: array<f32, 3>;
        @compute @workgroup_size(1) fn main() {
          o[0] = textureLoad(y, vec2i(3, 3), 0).r; let c = textureLoad(uv, vec2i(1, 1), 0); o[1] = c.r; o[2] = c.g;
        }`;
      const results = [refused];
      const nv12 = await featured('wgpu-texture-format-nv12');
      if (nv12) {
        const t = nv12.createTexture({size: [4, 4], format: 'nv12', usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST});
        nv12.queue.writeTexture({texture: t, aspect: 'plane-0'}, new Uint8Array(16).fill(255), {bytesPerRow: 4}, [4, 4]);
        nv12.queue.writeTexture({texture: t, aspect: 'plane-1'}, new Uint8Array([0, 255, 0, 255, 0, 255, 0, 255]), {bytesPerRow: 4}, [2, 2]);
        const out = storage(nv12, new Float32Array(3));
        await dispatch(nv12, shader, [t.createView({format: 'r8unorm', aspect: 'plane-0'}), t.createView({format: 'rg8unorm', aspect: 'plane-1'}), {buffer: out}]);
        results.push('nv12:' + (await words(nv12, out, Float32Array)).join());
        nv12.destroy();
      } else results.push('nv12:unsupported');
      const p010 = await featured('wgpu-texture-format-p010', 'wgpu-texture-format-16-bit-norm');
      if (p010) {
        const t = p010.createTexture({size: [4, 4], format: 'p010', usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST});
        p010.queue.writeTexture({texture: t, aspect: 'plane-0'}, new Uint16Array(16).fill(65535), {bytesPerRow: 8}, [4, 4]);
        p010.queue.writeTexture({texture: t, aspect: 'plane-1'}, new Uint16Array([0, 65535, 0, 65535, 0, 65535, 0, 65535]), {bytesPerRow: 8}, [2, 2]);
        const out = storage(p010, new Float32Array(3));
        await dispatch(p010, shader, [t.createView({format: 'r16unorm', aspect: 'plane-0'}), t.createView({format: 'rg16unorm', aspect: 'plane-1'}), {buffer: out}]);
        results.push('p010:' + (await words(p010, out, Float32Array)).join());
        p010.destroy();
      } else results.push('p010:unsupported');
      return results.join(';');
    "#,
    );
    assert!(result.starts_with("true;"), "{result}");
    for part in result.split(';').skip(1) {
        assert!(
            part.ends_with(":1,0,1") || part.ends_with(":unsupported"),
            "{result}"
        );
    }
    eprintln!("nv12/p010: {result}");
}

#[test]
fn webgpu_texture_atomics_need_their_feature_and_add_up() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const entry = format => ({entries: [{binding: 0, visibility: GPUShaderStage.COMPUTE, storageTexture: {access: 'atomic', format}}]});
      const refused = typeError(() => d.createBindGroupLayout(entry('r32uint')));
      const fd = await featured('wgpu-texture-atomic');
      if (!fd) return 'unsupported:' + refused;
      const t = fd.createTexture({size: [1, 1], format: 'r32uint', usage: GPUTextureUsage.STORAGE_BINDING | GPUTextureUsage.COPY_SRC | GPUTextureUsage.COPY_DST});
      fd.queue.writeTexture({texture: t}, new Uint32Array([5]), {bytesPerRow: 4}, [1, 1]);
      const layout = fd.createBindGroupLayout(entry('r32uint'));
      await dispatch(fd, `@group(0) @binding(0) var t: texture_storage_2d<r32uint, atomic>;
        @compute @workgroup_size(64) fn main() { textureAtomicAdd(t, vec2i(0), 1u); }`, [t.createView()], layout);
      const out = fd.createBuffer({size: 4, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
      const e = fd.createCommandEncoder(); e.copyTextureToBuffer({texture: t}, {buffer: out, bytesPerRow: 256}, [1, 1]); fd.queue.submit([e.finish()]);
      const sum = (await words(fd, out))[0];
      let wide = 'unsupported';
      if (adapter.features.has('wgpu-texture-int64-atomic')) {
        const wd = await adapter.requestDevice({requiredFeatures: ['wgpu-texture-int64-atomic']});
        const w = wd.createTexture({size: [1, 1], format: 'r64uint', usage: GPUTextureUsage.STORAGE_BINDING | GPUTextureUsage.COPY_SRC});
        await dispatch(wd, `@group(0) @binding(0) var t: texture_storage_2d<r64uint, atomic>;
          @compute @workgroup_size(64) fn main(@builtin(local_invocation_index) i: u32) { textureAtomicMax(t, vec2i(0), u64(i) << 33u); }`,
          [w.createView()], wd.createBindGroupLayout(entry('r64uint')));
        const wo = wd.createBuffer({size: 8, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
        const we = wd.createCommandEncoder(); we.copyTextureToBuffer({texture: w}, {buffer: wo, bytesPerRow: 256}, [1, 1]); wd.queue.submit([we.finish()]);
        wide = String((await words(wd, wo, BigUint64Array))[0] >> 33n);
        wd.destroy();
      }
      fd.destroy();
      return [refused, sum, wide].join(';');
    "#,
    );
    assert!(
        result == "true;69;63"
            || result == "true;69;unsupported"
            || result.starts_with("unsupported"),
        "{result}"
    );
    eprintln!("texture atomics: {result}");
}

#[test]
fn webgpu_shader_i16_int64_and_int64_atomics_compute() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const rejected = await scope(() => d.createShaderModule({code: 'fn f() -> i64 { return 1li; }'}));
      const out = [rejected instanceof GPUValidationError];
      const i16 = await featured('wgpu-shader-i16');
      if (i16) {
        const o = storage(i16, new Int32Array(1));
        await dispatch(i16, `enable wgpu_int16;
          @group(0) @binding(0) var<storage, read_write> o: array<i32, 1>;
          @compute @workgroup_size(1) fn main() { var x: i16 = i16(32767); x = x + i16(1); o[0] = i32(x); }`, [{buffer: o}]);
        out.push('i16:' + (await words(i16, o, Int32Array))[0]);
        i16.destroy();
      } else out.push('i16:unsupported');
      const i64 = await featured('wgpu-shader-int64');
      if (i64) {
        const o = storage(i64, new BigUint64Array(1));
        await dispatch(i64, `@group(0) @binding(0) var<storage, read_write> o: array<u64, 1>;
          @compute @workgroup_size(1) fn main() { o[0] = (1lu << 40u) + 7lu; }`, [{buffer: o}]);
        out.push('i64:' + (await words(i64, o, BigUint64Array))[0]);
        i64.destroy();
      } else out.push('i64:unsupported');
      const atomics = await featured('wgpu-shader-int64-atomic-all-ops');
      if (atomics) {
        const o = storage(atomics, new BigUint64Array(2));
        await dispatch(atomics, `@group(0) @binding(0) var<storage, read_write> o: array<atomic<u64>, 2>;
          @compute @workgroup_size(64) fn main(@builtin(local_invocation_index) i: u32) {
            atomicAdd(&o[0], 1lu << 32u); atomicMax(&o[1], u64(i) << 40u);
          }`, [{buffer: o}]);
        out.push('atomics:' + (await words(atomics, o, BigUint64Array)).map(v => v >> 32n).join('/'));
        atomics.destroy();
      } else out.push('atomics:unsupported');
      return out.join(';');
    "#,
    );
    let parts: Vec<_> = result.split(';').collect();
    assert_eq!(parts[0], "true", "{result}");
    for (part, ran) in
        parts[1..]
            .iter()
            .zip(["i16:-32768", "i64:1099511627783", "atomics:64/16128"])
    {
        assert!(*part == ran || part.ends_with(":unsupported"), "{result}");
    }
    eprintln!("integer types: {result}");
}

const FULLSCREEN: &str = r#"
  globalThis.drawTo = async (device, code, {format = 'rgba8unorm', depth = null, before = null} = {}) => {
    const module = device.createShaderModule({code});
    const target = device.createTexture({size: [4, 4], format, usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC});
    device.pushErrorScope('validation');
    const pipeline = device.createRenderPipeline({layout: 'auto', vertex: {module}, fragment: {module, targets: [{format}]},
      depthStencil: depth ? {format: 'depth32float', depthWriteEnabled: true, depthCompare: 'less'} : undefined});
    const depthTexture = depth && device.createTexture({size: [4, 4], format: 'depth32float', usage: GPUTextureUsage.RENDER_ATTACHMENT});
    const encoder = device.createCommandEncoder();
    const pass = encoder.beginRenderPass({colorAttachments: [{view: target.createView(), loadOp: 'clear', storeOp: 'store', clearValue: [0, 0, 0, 0]}],
      depthStencilAttachment: depth ? {view: depthTexture.createView(), depthLoadOp: 'clear', depthClearValue: depth, depthStoreOp: 'store'} : undefined});
    pass.setPipeline(pipeline); if (before) before(pass); pass.draw(3); pass.end();
    device.queue.submit([encoder.finish()]);
    const error = await device.popErrorScope();
    if (error) throw new Error(error.message + (await module.getCompilationInfo()).messages.map(m => m.message).join());
    const out = device.createBuffer({size: 256 * 4, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
    const e = device.createCommandEncoder(); e.copyTextureToBuffer({texture: target}, {buffer: out, bytesPerRow: 256}, [4, 4]); device.queue.submit([e.finish()]);
    const bytes = await readBuffer(out, 256 * 4, device);
    return (x, y) => Array.from(bytes.slice(y * 256 + x * 4, y * 256 + x * 4 + 4)).join();
  };
  globalThis.triangle = `@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    var p = array<vec2f, 3>(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3)); return vec4f(p[i], 0.5, 1); }`;
"#;

fn drawing(c: &Context, body: &str) -> String {
    native(c, &format!("{FULLSCREEN}\n{body}"))
}

#[test]
fn webgpu_shader_barycentrics_per_vertex_and_early_depth_test_render() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = drawing(
        &c,
        r#"
      const out = [];
      const bary = await featured('wgpu-shader-barycentrics');
      if (bary) {
        const pixel = await drawTo(bary, triangle + `@fragment fn fs(@builtin(barycentric) b: vec3f) -> @location(0) vec4f {
          return vec4f(b, 1); }`);
        const [r, g, b] = pixel(0, 3).split(',').map(Number);
        out.push('barycentrics:' + (Math.abs(r + g + b - 255) <= 3));
        bary.destroy();
      } else out.push('barycentrics:unsupported');
      const perVertex = await featured('wgpu-shader-per-vertex');
      if (perVertex) {
        const pixel = await drawTo(perVertex, `enable wgpu_per_vertex;
          struct V { @builtin(position) p: vec4f, @location(0) v: f32 }
          @vertex fn vs(@builtin(vertex_index) i: u32) -> V {
            var p = array<vec2f, 3>(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3)); return V(vec4f(p[i], 0.5, 1), f32(i) * 51.0 / 255.0); }
          @fragment fn fs(@location(0) @interpolate(per_vertex) v: array<f32, 3>) -> @location(0) vec4f {
            return vec4f(v[0], v[1], v[2], 1); }`);
        out.push('per-vertex:' + pixel(1, 1));
        perVertex.destroy();
      } else out.push('per-vertex:unsupported');
      const early = await featured('wgpu-shader-early-depth-test');
      if (early) {
        const pixel = await drawTo(early, triangle + `@fragment @early_depth_test(force) fn fs() -> @location(0) vec4f { return vec4f(0, 1, 0, 1); }`, {depth: 0.25});
        out.push('early-depth:' + pixel(1, 1));
        early.destroy();
      } else out.push('early-depth:unsupported');
      const refused = await scope(() => d.createShaderModule({code: triangle + `@fragment @early_depth_test(force) fn fs() -> @location(0) vec4f { return vec4f(1); }`}));
      out.push('gated:' + (refused instanceof GPUValidationError));
      return out.join(';');
    "#,
    );
    let parts: Vec<_> = result.split(';').collect();
    for (part, ran) in parts.iter().zip([
        "barycentrics:true",
        "per-vertex:0,51,102,255",
        "early-depth:0,0,0,0",
        "gated:true",
    ]) {
        assert!(*part == ran || part.ends_with(":unsupported"), "{result}");
    }
    eprintln!("fragment features: {result}");
}

#[test]
fn webgpu_coherent_storage_vertex_writes_and_mappable_storage_buffers() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = drawing(
        &c,
        r#"
      const out = [];
      const coherent = await featured('wgpu-memory-decoration-coherent');
      if (coherent) {
        const o = storage(coherent, new Uint32Array(1));
        await dispatch(coherent, `@group(0) @binding(0) @coherent var<storage, read_write> o: array<u32, 1>;
          @compute @workgroup_size(1) fn main() { o[0] = 41u; o[0] = o[0] + 1u; }`, [{buffer: o}]);
        out.push('coherent:' + (await words(coherent, o))[0]);
        coherent.destroy();
      } else out.push('coherent:unsupported');
      const layout = device => device.createBindGroupLayout({entries: [{binding: 0, visibility: GPUShaderStage.VERTEX, buffer: {type: 'storage'}}]});
      out.push('vertex-gated:' + ((await scope(() => layout(d))) instanceof GPUValidationError));
      const vertex = await featured('wgpu-vertex-writable-storage');
      if (vertex) {
        const o = storage(vertex, new Uint32Array(3));
        const bgl = layout(vertex);
        const module = vertex.createShaderModule({code: `@group(0) @binding(0) var<storage, read_write> o: array<u32, 3>;
          @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f { o[i] = i + 10u; return vec4f(2, 2, 0, 1); }
          @fragment fn fs() -> @location(0) vec4f { return vec4f(1); }`});
        const target = vertex.createTexture({size: [1, 1], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT});
        vertex.pushErrorScope('validation');
        const pipeline = vertex.createRenderPipeline({layout: vertex.createPipelineLayout({bindGroupLayouts: [bgl]}), vertex: {module}, fragment: {module, targets: [{format: 'rgba8unorm'}]}});
        const e = vertex.createCommandEncoder();
        const p = e.beginRenderPass({colorAttachments: [{view: target.createView(), loadOp: 'clear', storeOp: 'store'}]});
        p.setPipeline(pipeline); p.setBindGroup(0, vertex.createBindGroup({layout: bgl, entries: [{binding: 0, resource: {buffer: o}}]})); p.draw(3); p.end();
        vertex.queue.submit([e.finish()]);
        const error = await vertex.popErrorScope();
        out.push('vertex:' + (error ? error.message : (await words(vertex, o)).join()));
        vertex.destroy();
      } else out.push('vertex:unsupported');
      const usage = GPUBufferUsage.MAP_READ | GPUBufferUsage.STORAGE;
      out.push('mappable-gated:' + ((await scope(() => d.createBuffer({size: 4, usage}))) instanceof GPUValidationError));
      const mappable = await featured('wgpu-mappable-primary-buffers');
      if (mappable) {
        const b = mappable.createBuffer({size: 4, usage});
        await dispatch(mappable, `@group(0) @binding(0) var<storage, read_write> o: array<u32, 1>;
          @compute @workgroup_size(1) fn main() { o[0] = 1234u; }`, [{buffer: b}]);
        await b.mapAsync(GPUMapMode.READ);
        out.push('mappable:' + new Uint32Array(b.getMappedRange())[0]);
        b.unmap(); mappable.destroy();
      } else out.push('mappable:unsupported');
      return out.join(';');
    "#,
    );
    let parts: Vec<_> = result.split(';').collect();
    for (part, ran) in parts.iter().zip([
        "coherent:42",
        "vertex-gated:true",
        "vertex:10,11,12",
        "mappable-gated:true",
        "mappable:1234",
    ]) {
        assert!(*part == ran || part.ends_with(":unsupported"), "{result}");
    }
    eprintln!("storage features: {result}");
}

#[test]
fn webgpu_unrestricted_bytes_per_row_and_adapter_specific_formats() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const copy = async device => {
        const t = device.createTexture({size: [3, 2], format: 'rgba8unorm', usage: GPUTextureUsage.COPY_SRC | GPUTextureUsage.COPY_DST});
        device.queue.writeTexture({texture: t}, new Uint8Array(24).map((_, i) => i), {bytesPerRow: 12}, [3, 2]);
        const b = device.createBuffer({size: 24, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
        const error = await scope(() => { const e = device.createCommandEncoder(); e.copyTextureToBuffer({texture: t}, {buffer: b, bytesPerRow: 12}, [3, 2]); device.queue.submit([e.finish()]); }, device);
        return error ? 'error' : Array.from(await readBuffer(b, 24, device)).slice(12, 16).join();
      };
      const out = ['packed-gated:' + await copy(d)];
      const packed = await featured('wgpu-unrestricted-bytes-per-row');
      if (packed) { out.push('packed:' + await copy(packed)); packed.destroy(); } else out.push('packed:unsupported');
      const storageR8 = device => device.createTexture({size: [1, 1], format: 'r8unorm', usage: GPUTextureUsage.STORAGE_BINDING});
      out.push('format-gated:' + typeError(() => storageR8(d)));
      const specific = await featured('wgpu-texture-adapter-specific-format-features');
      if (specific) {
        const error = await scope(() => storageR8(specific), specific);
        out.push('format:' + (error === null));
        specific.destroy();
      } else out.push('format:unsupported');
      return out.join(';');
    "#,
    );
    let parts: Vec<_> = result.split(';').collect();
    for (part, ran) in parts.iter().zip([
        "packed-gated:error",
        "packed:12,13,14,15",
        "format-gated:true",
        "format:true",
    ]) {
        assert!(*part == ran || part.ends_with(":unsupported"), "{result}");
    }
    eprintln!("copies and formats: {result}");
}
