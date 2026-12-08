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
fn webgpu_planar_textures_are_2d_with_one_mip_level() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const out = [];
      for (const [format, features] of [['nv12', ['wgpu-texture-format-nv12']], ['p010', ['wgpu-texture-format-p010', 'wgpu-texture-format-16-bit-norm']]]) {
        const fd = await featured(...features);
        if (!fd) { out.push(format + ':unsupported'); continue; }
        const make = extra => () => fd.createTexture({size: [4, 4], format, usage: GPUTextureUsage.TEXTURE_BINDING, ...extra});
        const refused = [make({mipLevelCount: 2}), make({dimension: '3d', size: [4, 4, 2]})].map(typeError);
        out.push(format + ':' + refused.join() + '/' + (await computeValues(fd, [1])).join());
        fd.destroy();
      }
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "planar descriptors",
        &result,
        &["nv12:true,true/10", "p010:true,true/10"],
    );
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
  globalThis.drawTo = async (device, code, {format = 'rgba8unorm', depth = null, size = 4, primitive = undefined, buffers = [], draw = p => p.draw(3)} = {}) => {
    const module = device.createShaderModule({code});
    const target = device.createTexture({size: [size, size], format, usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC});
    device.pushErrorScope('validation');
    const pipeline = device.createRenderPipeline({layout: 'auto', vertex: {module, buffers}, fragment: {module, targets: [{format}]}, primitive,
      depthStencil: depth ? {format: 'depth32float', depthWriteEnabled: true, depthCompare: 'less'} : undefined});
    const depthTexture = depth && device.createTexture({size: [size, size], format: 'depth32float', usage: GPUTextureUsage.RENDER_ATTACHMENT});
    const encoder = device.createCommandEncoder();
    const pass = encoder.beginRenderPass({colorAttachments: [{view: target.createView(), loadOp: 'clear', storeOp: 'store', clearValue: [0, 0, 0, 0]}],
      depthStencilAttachment: depth ? {view: depthTexture.createView(), depthLoadOp: 'clear', depthClearValue: depth, depthStoreOp: 'store'} : undefined});
    pass.setPipeline(pipeline); draw(pass); pass.end();
    device.queue.submit([encoder.finish()]);
    const error = await device.popErrorScope();
    if (error) throw new Error(error.message + (await module.getCompilationInfo()).messages.map(m => m.message).join());
    const out = device.createBuffer({size: 256 * size, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
    const e = device.createCommandEncoder(); e.copyTextureToBuffer({texture: target}, {buffer: out, bytesPerRow: 256}, [size, size]); device.queue.submit([e.finish()]);
    const bytes = await readBuffer(out, 256 * size, device);
    const pixel = (x, y) => Array.from(bytes.slice(y * 256 + x * 4, y * 256 + x * 4 + 4)).join();
    pixel.lit = 0;
    for (let y = 0; y < size; y++) for (let x = 0; x < size; x++) if (bytes[y * 256 + x * 4 + 3]) pixel.lit++;
    return pixel;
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

/// `result` is `;`-separated `name:value` parts; each is `expected` or `name:unsupported`.
fn each_ran_or_skipped(test: &str, result: &str, expected: &[&str]) {
    let parts: Vec<_> = result.split(';').collect();
    assert_eq!(parts.len(), expected.len(), "{test}: {result}");
    for (part, ran) in parts.iter().zip(expected) {
        assert!(
            part == ran || part.ends_with(":unsupported"),
            "{test}: {result}"
        );
    }
    eprintln!("{test}: {result}");
}

#[test]
fn webgpu_polygon_mode_line_and_conservative_rasterization_change_coverage() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = drawing(
        &c,
        r#"
      const shader = vertices => `@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
          var p = array<vec2f, 3>(${vertices}); return vec4f(p[i], 0.5, 1); }
        @fragment fn fs() -> @location(0) vec4f { return vec4f(1); }`;
      const big = shader('vec2f(-0.75, -0.75), vec2f(0.75, -0.75), vec2f(-0.75, 0.75)');
      const tiny = shader('vec2f(-0.24, 0.01), vec2f(-0.2, 0.01), vec2f(-0.24, 0.05)');
      const pipeline = (primitive) => d.createRenderPipeline({layout: 'auto', primitive,
        vertex: {module: d.createShaderModule({code: big})}, fragment: {module: d.createShaderModule({code: big}), targets: [{format: 'rgba8unorm'}]}});
      const out = ['gated:' + (typeError(() => pipeline({polygonMode: 'line'})) && typeError(() => pipeline({conservative: true})))];
      const lines = await featured('wgpu-polygon-mode-line');
      if (lines) {
        const filled = await drawTo(lines, big, {size: 32});
        const outline = await drawTo(lines, big, {size: 32, primitive: {polygonMode: 'line'}});
        out.push('line:' + [filled(10, 20), outline(10, 20), outline.lit > 0 && outline.lit < filled.lit].join('/'));
        lines.destroy();
      } else out.push('line:unsupported');
      const conservative = await featured('wgpu-conservative-rasterization');
      if (conservative) {
        const plain = await drawTo(conservative, tiny, {size: 8});
        const covered = await drawTo(conservative, tiny, {size: 8, primitive: {conservative: true}});
        out.push('conservative:' + [plain.lit, covered(3, 3)].join('/'));
        conservative.destroy();
      } else out.push('conservative:unsupported');
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "rasterization",
        &result,
        &[
            "gated:true",
            "line:255,255,255,255/0,0,0,0/true",
            "conservative:0/255,255,255,255",
        ],
    );
}

#[test]
fn webgpu_clamp_to_border_samples_the_border_colour() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const out = ['gated:' + (typeError(() => d.createSampler({addressModeU: 'clamp-to-border'})) && typeError(() => d.createSampler({borderColor: 'opaque-white'})))];
      const fd = await featured('wgpu-address-mode-clamp-to-border', 'wgpu-address-mode-clamp-to-zero');
      if (!fd) return out.concat('border:unsupported').join(';');
      const t = fd.createTexture({size: [1, 1], format: 'rgba8unorm', usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST});
      fd.queue.writeTexture({texture: t}, new Uint8Array([255, 0, 0, 255]), {bytesPerRow: 4}, [1, 1]);
      const sample = async descriptor => {
        const o = storage(fd, new Float32Array(4));
        await dispatch(fd, `@group(0) @binding(0) var t: texture_2d<f32>; @group(0) @binding(1) var s: sampler;
          @group(0) @binding(2) var<storage, read_write> o: vec4f;
          @compute @workgroup_size(1) fn main() { o = textureSampleLevel(t, s, vec2f(2.5, 2.5), 0); }`,
          [t.createView(), fd.createSampler(descriptor), {buffer: o}]);
        return (await words(fd, o, Float32Array)).join(',');
      };
      const border = mode => ({addressModeU: mode, addressModeV: mode});
      out.push('border:' + [await sample(border('clamp-to-edge')),
        await sample({...border('clamp-to-border'), borderColor: 'opaque-white'}),
        await sample({...border('clamp-to-border'), borderColor: 'zero'})].join('/'));
      fd.destroy();
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "clamp-to-border",
        &result,
        &["gated:true", "border:1,0,0,1/1,1,1,1/0,0,0,0"],
    );
}

#[test]
fn webgpu_clear_texture_zeroes_the_given_range() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const fill = device => {
        const t = device.createTexture({size: [1, 1, 2], format: 'r32uint', usage: GPUTextureUsage.COPY_SRC | GPUTextureUsage.COPY_DST});
        device.queue.writeTexture({texture: t}, new Uint32Array([7, 9]), {bytesPerRow: 4, rowsPerImage: 1}, [1, 1, 2]);
        return t;
      };
      const read = async (device, t) => {
        const b = device.createBuffer({size: 512, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
        const e = device.createCommandEncoder(); e.copyTextureToBuffer({texture: t}, {buffer: b, bytesPerRow: 256, rowsPerImage: 1}, [1, 1, 2]); device.queue.submit([e.finish()]);
        const w = await words(device, b); return [w[0], w[64]].join(',');
      };
      const out = ['gated:' + typeError(() => d.createCommandEncoder().clearTexture(fill(d)))];
      const fd = await featured('wgpu-clear-texture');
      if (!fd) return out.concat('clear:unsupported').join(';');
      const layer = fill(fd), all = fill(fd);
      const e = fd.createCommandEncoder(); e.clearTexture(layer, {baseArrayLayer: 1, arrayLayerCount: 1}); e.clearTexture(all); fd.queue.submit([e.finish()]);
      out.push('clear:' + await read(fd, layer) + '/' + await read(fd, all));
      fd.destroy();
      return out.join(';');
    "#,
    );
    each_ran_or_skipped("clearTexture", &result, &["gated:true", "clear:7,0/0,0"]);
}

#[test]
fn webgpu_timestamps_written_inside_encoders_and_passes_are_ordered() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const resolve = async (device, set, count) => {
        const resolved = device.createBuffer({size: 8 * count, usage: GPUBufferUsage.QUERY_RESOLVE | GPUBufferUsage.COPY_SRC});
        const e = device.createCommandEncoder(); e.resolveQuerySet(set, 0, count, resolved, 0); device.queue.submit([e.finish()]);
        return await words(device, resolved, BigUint64Array);
      };
      const out = [];
      if (adapter.features.has('timestamp-query')) {
        const plain = await adapter.requestDevice({requiredFeatures: ['timestamp-query']});
        const set = plain.createQuerySet({type: 'timestamp', count: 1});
        const target = plain.createTexture({size: [1, 1], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT});
        const e = () => plain.createCommandEncoder();
        const refused = [() => e().writeTimestamp(set, 0), () => e().beginComputePass().writeTimestamp(set, 0),
          () => e().beginRenderPass({colorAttachments: [{view: target.createView(), loadOp: 'clear', storeOp: 'store'}]}).writeTimestamp(set, 0)];
        out.push('gated:' + refused.every(typeError));
        plain.destroy();
      } else out.push('gated:unsupported');
      const fd = await featured('wgpu-timestamp-query-inside-encoders', 'wgpu-timestamp-query-inside-passes');
      if (!fd) return out.concat('ordered:unsupported').join(';');
      const set = fd.createQuerySet({type: 'timestamp', count: 4});
      const target = fd.createTexture({size: [1, 1], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT});
      const error = await scope(() => {
        const e = fd.createCommandEncoder();
        e.writeTimestamp(set, 0);
        const c = e.beginComputePass(); c.writeTimestamp(set, 1); c.end();
        const r = e.beginRenderPass({colorAttachments: [{view: target.createView(), loadOp: 'clear', storeOp: 'store'}]}); r.writeTimestamp(set, 2); r.end();
        e.writeTimestamp(set, 3);
        fd.queue.submit([e.finish()]);
      }, fd);
      const t = await resolve(fd, set, 4);
      out.push('ordered:' + (error ? error.message : t[0] > 0n && t.every((v, i) => i === 0 || v >= t[i - 1])));
      fd.destroy();
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "timestamps inside",
        &result,
        &["gated:true", "ordered:true"],
    );
}

#[test]
fn webgpu_multi_draw_indirect_count_draws_what_the_count_buffer_says() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = drawing(
        &c,
        r#"
      // Positions come from a vertex buffer: on DX12 vertex_index restarts at 0 in every counted draw.
      const code = `@vertex fn vs(@location(0) p: vec2f) -> @builtin(position) vec4f { return vec4f(p, 0.5, 1); }
        @fragment fn fs() -> @location(0) vec4f { return vec4f(1); }`;
      const layout = [{arrayStride: 8, attributes: [{shaderLocation: 0, offset: 0, format: 'float32x2'}]}];
      const buffers = (device, count) => {
        const usage = GPUBufferUsage.INDIRECT | GPUBufferUsage.COPY_DST;
        const vertices = device.createBuffer({size: 48, usage: GPUBufferUsage.VERTEX | GPUBufferUsage.COPY_DST});
        device.queue.writeBuffer(vertices, 0, new Float32Array([-1, -1, 0, -1, -1, 1, 0, -1, 1, -1, 0, 1]));
        const args = device.createBuffer({size: 40, usage}); device.queue.writeBuffer(args, 0, new Uint32Array([3, 1, 0, 0, 3, 1, 3, 0, 0, 0]));
        const indexed = device.createBuffer({size: 40, usage}); device.queue.writeBuffer(indexed, 0, new Uint32Array([3, 1, 0, 0, 0, 3, 1, 3, 0, 0]));
        const counter = device.createBuffer({size: 4, usage}); device.queue.writeBuffer(counter, 0, new Uint32Array([count]));
        const index = device.createBuffer({size: 12, usage: GPUBufferUsage.INDEX | GPUBufferUsage.COPY_DST}); device.queue.writeBuffer(index, 0, new Uint16Array([0, 1, 2, 0, 0, 0]));
        return {args, indexed, counter, index, vertices};
      };
      const plain = buffers(d, 2);
      const t = d.createTexture({size: [1, 1], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT});
      const pass = () => d.createCommandEncoder().beginRenderPass({colorAttachments: [{view: t.createView(), loadOp: 'clear', storeOp: 'store'}]});
      const refused = [() => pass().multiDrawIndirectCount(plain.args, 0, plain.counter, 0, 2),
        () => pass().multiDrawIndexedIndirectCount(plain.indexed, 0, plain.counter, 0, 2)];
      const out = ['gated:' + refused.every(typeError)];
      const fd = await featured('wgpu-multi-draw-indirect-count');
      if (!fd) return out.concat('count:unsupported').join(';');
      const one = buffers(fd, 1), two = buffers(fd, 2);
      const lit = async (b, draw) => (await drawTo(fd, code, {size: 8, buffers: layout, draw: p => { p.setVertexBuffer(0, b.vertices); draw(p); }})).lit;
      const counted = await lit(one, p => p.multiDrawIndirectCount(one.args, 0, one.counter, 0, 2));
      const capped = await lit(two, p => p.multiDrawIndirectCount(two.args, 0, two.counter, 0, 1));
      const both = await lit(two, p => p.multiDrawIndirectCount(two.args, 0, two.counter, 0, 2));
      const indexed = await lit(two, p => { p.setIndexBuffer(two.index, 'uint16'); p.multiDrawIndexedIndirectCount(two.indexed, 0, one.counter, 0, 2); });
      out.push('count:' + [counted > 0, capped === counted, both > counted, indexed === counted].join('/'));
      fd.destroy();
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "multiDrawIndirectCount",
        &result,
        &["gated:true", "count:true/true/true/true"],
    );
}

#[test]
fn webgpu_multiview_renders_each_selected_layer() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const out = ['gated:' + typeError(() => d.createRenderBundleEncoder({colorFormats: ['rgba8unorm'], multiviewMask: 3}))];
      const fd = await featured('wgpu-multiview', 'wgpu-selective-multiview');
      if (!fd) return out.concat('views:unsupported', 'bounded:unsupported').join(';');
      const module = fd.createShaderModule({code: `
        @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
          var p = array<vec2f, 3>(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3)); return vec4f(p[i], 0.5, 1); }
        @fragment fn fs(@builtin(view_index) v: u32) -> @location(0) vec4f { return vec4f(f32(v) * 0.2, 1, 0, 1); }`});
      const render = async (mask) => {
        const target = fd.createTexture({size: [1, 1, 3], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC});
        const error = await scope(() => {
          const pipeline = fd.createRenderPipeline({layout: 'auto', multiviewMask: mask, vertex: {module}, fragment: {module, targets: [{format: 'rgba8unorm'}]}});
          const e = fd.createCommandEncoder();
          const p = e.beginRenderPass({multiviewMask: mask, colorAttachments: [{view: target.createView({dimension: '2d-array'}), loadOp: 'clear', storeOp: 'store'}]});
          p.setPipeline(pipeline); p.draw(3); p.end(); fd.queue.submit([e.finish()]);
        }, fd);
        if (error) return error.message;
        const b = fd.createBuffer({size: 768, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
        const e = fd.createCommandEncoder(); e.copyTextureToBuffer({texture: target}, {buffer: b, bytesPerRow: 256, rowsPerImage: 1}, [1, 1, 3]); fd.queue.submit([e.finish()]);
        const bytes = await readBuffer(b, 768, fd);
        return [0, 1, 2].map(l => bytes[l * 256] + ':' + bytes[l * 256 + 1]).join(' ');
      };
      out.push('views:' + await render(3) + '/' + await render(4));
      const layers = fd.createTexture({size: [1, 1, 2], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT});
      const bounded = [0xFFFFFFFF, 2 ** fd.limits.maxMultiviewViewCount].flatMap(mask => [
        () => fd.createRenderPipeline({layout: 'auto', multiviewMask: mask, vertex: {module}, fragment: {module, targets: [{format: 'rgba8unorm'}]}}),
        () => fd.createCommandEncoder().beginRenderPass({multiviewMask: mask, colorAttachments: [{view: layers.createView({dimension: '2d-array'}), loadOp: 'clear', storeOp: 'store'}]}),
        () => fd.createRenderBundleEncoder({colorFormats: ['rgba8unorm'], multiviewMask: mask})]);
      out.push('bounded:' + bounded.map(typeError).join() + '/' + (await computeValues(fd, [1])).join());
      fd.destroy();
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "multiview",
        &result,
        &[
            "gated:true",
            "views:0:255 51:255 0:0/0:0 0:0 102:255",
            "bounded:true,true,true,true,true,true/10",
        ],
    );
}

#[test]
fn webgpu_binding_arrays_bind_and_index_arrays_of_textures_and_samplers() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const texturesLayout = (device, count, extra = []) => device.createBindGroupLayout({entries: [
        {binding: 0, visibility: GPUShaderStage.COMPUTE, texture: {sampleType: 'unfilterable-float'}, count},
        {binding: 1, visibility: GPUShaderStage.COMPUTE, sampler: {type: 'non-filtering'}, count: 2},
        {binding: 2, visibility: GPUShaderStage.COMPUTE, buffer: {type: 'storage'}}, ...extra]});
      const texels = (device, values) => values.map(v => {
        const t = device.createTexture({size: [1, 1], format: 'r32float', usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST});
        device.queue.writeTexture({texture: t}, new Float32Array([v]), {bytesPerRow: 4}, [1, 1]); return t.createView();
      });
      const gated = typeError(() => texturesLayout(d, 3)) && typeError(() => d.createBindGroup({layout: d.createBindGroupLayout({entries: [
        {binding: 0, visibility: GPUShaderStage.COMPUTE, texture: {}}]}), entries: [{binding: 0, resource: texels(d, [1])}]}));
      const out = ['gated:' + gated];
      const fd = await featured('wgpu-texture-binding-array', 'wgpu-sampled-texture-and-storage-buffer-array-non-uniform-indexing', 'wgpu-partially-bound-binding-array');
      if (!fd) return out.concat('uniform:unsupported', 'non-uniform:unsupported', 'partial:unsupported').join(';');
      const samplers = [fd.createSampler(), fd.createSampler({addressModeU: 'repeat'})];
      const uniform = storage(fd, new Float32Array(3));
      await dispatch(fd, `enable wgpu_binding_array;
        @group(0) @binding(0) var t: binding_array<texture_2d<f32>, 3>;
        @group(0) @binding(1) var s: binding_array<sampler, 2>;
        @group(0) @binding(2) var<storage, read_write> o: array<f32, 3>;
        @compute @workgroup_size(1) fn main() {
          for (var i = 0u; i < 3u; i++) { o[i] = textureSampleLevel(t[i], s[i % 2u], vec2f(0.5), 0).r; }
        }`, [texels(fd, [1, 2, 3]), samplers, {buffer: uniform}], texturesLayout(fd, 3));
      out.push('uniform:' + (await words(fd, uniform, Float32Array)).join());
      const nonUniform = storage(fd, new Float32Array(3));
      await dispatch(fd, `enable wgpu_binding_array;
        @group(0) @binding(0) var t: binding_array<texture_2d<f32>, 3>;
        @group(0) @binding(1) var s: binding_array<sampler, 2>;
        @group(0) @binding(2) var<storage, read_write> o: array<f32, 3>;
        @compute @workgroup_size(3) fn main(@builtin(local_invocation_index) i: u32) {
          o[i] = textureLoad(t[2u - i], vec2i(0), 0).r;
        }`, [texels(fd, [4, 5, 6]), samplers, {buffer: nonUniform}], texturesLayout(fd, 3));
      out.push('non-uniform:' + (await words(fd, nonUniform, Float32Array)).join());
      const partial = storage(fd, new Float32Array(3));
      await dispatch(fd, `enable wgpu_binding_array;
        @group(0) @binding(0) var t: binding_array<texture_2d<f32>, 8>;
        @group(0) @binding(1) var s: binding_array<sampler, 2>;
        @group(0) @binding(2) var<storage, read_write> o: array<f32, 3>;
        @compute @workgroup_size(1) fn main() { o[0] = textureLoad(t[1], vec2i(0), 0).r; }`,
        [texels(fd, [7, 8]), samplers, {buffer: partial}], texturesLayout(fd, 8));
      out.push('partial:' + (await words(fd, partial, Float32Array))[0]);
      fd.destroy();
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "binding arrays",
        &result,
        &[
            "gated:true",
            "uniform:1,2,3",
            "non-uniform:6,5,4",
            "partial:8",
        ],
    );
}

#[test]
fn webgpu_storage_texture_binding_arrays_take_non_uniform_writes() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const fd = await featured('wgpu-texture-binding-array', 'wgpu-storage-resource-binding-array', 'wgpu-storage-texture-array-non-uniform-indexing');
      if (!fd) return 'storage:unsupported';
      const textures = [0, 1, 2].map(() => fd.createTexture({size: [3, 1], format: 'r32uint', usage: GPUTextureUsage.STORAGE_BINDING | GPUTextureUsage.COPY_SRC}));
      const layout = fd.createBindGroupLayout({entries: [{binding: 0, visibility: GPUShaderStage.COMPUTE, storageTexture: {format: 'r32uint'}, count: 3}]});
      await dispatch(fd, `enable wgpu_binding_array;
        @group(0) @binding(0) var t: binding_array<texture_storage_2d<r32uint, write>, 3>;
        @compute @workgroup_size(3) fn main(@builtin(local_invocation_index) i: u32) { textureStore(t[i], vec2i(i32(i), 0), vec4u(i * 10u + 1u)); }`,
        [textures.map(t => t.createView())], layout);
      const b = fd.createBuffer({size: 768, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
      const e = fd.createCommandEncoder();
      textures.forEach((texture, i) => e.copyTextureToBuffer({texture}, {buffer: b, offset: 256 * i, bytesPerRow: 256}, [3, 1]));
      fd.queue.submit([e.finish()]);
      const w = await words(fd, b);
      fd.destroy();
      return 'storage:' + [w[0], w[65], w[130]].join();
    "#,
    );
    each_ran_or_skipped("storage binding arrays", &result, &["storage:1,11,21"]);
}

#[test]
fn webgpu_mesh_pipelines_draw_what_task_and_mesh_shaders_emit() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const code = `enable wgpu_mesh_shader;
        struct Payload { blue: f32 }
        var<task_payload> payload: Payload;
        struct V { @builtin(position) p: vec4f }
        struct P { @builtin(triangle_indices) i: vec3u, @per_primitive @location(0) colour: vec4f }
        struct Out { @builtin(vertices) v: array<V, 4>, @builtin(primitives) p: array<P, 2>, @builtin(vertex_count) vc: u32, @builtin(primitive_count) pc: u32 }
        var<workgroup> out: Out;
        fn half(x: f32, colour: vec4f) {
          out.vc = 4; out.pc = 2;
          out.v[0].p = vec4f(x, -1, 0.5, 1); out.v[1].p = vec4f(x + 1, -1, 0.5, 1);
          out.v[2].p = vec4f(x, 1, 0.5, 1); out.v[3].p = vec4f(x + 1, 1, 0.5, 1);
          out.p[0].i = vec3u(0, 1, 2); out.p[1].i = vec3u(1, 3, 2);
          out.p[0].colour = colour; out.p[1].colour = colour;
        }
        @task @payload(payload) @workgroup_size(1)
        fn ts() -> @builtin(mesh_task_size) vec3u { payload.blue = 1.0; return vec3u(2, 1, 1); }
        @mesh(out) @payload(payload) @workgroup_size(1)
        fn tasked(@builtin(workgroup_id) w: vec3u) { half(f32(w.x) - 1, vec4f(0, 0, payload.blue, 1)); }
        @mesh(out) @workgroup_size(1)
        fn direct(@builtin(workgroup_id) w: vec3u) { half(f32(w.x) - 1, vec4f(f32(w.x), 1, 0, 1)); }
        struct F { @per_primitive @location(0) colour: vec4f }
        @fragment fn fs(f: F) -> @location(0) vec4f { return f.colour; }`;
      const describe = (device, module, entry, task, extra = {}) => ({layout: 'auto', mesh: {module, entryPoint: entry},
        task: task ? {module, entryPoint: 'ts'} : undefined, fragment: {module, entryPoint: 'fs', targets: [{format: 'rgba8unorm'}]}, ...extra});
      const render = async (device, descriptor, draw, layers = 1) => {
        const target = device.createTexture({size: [4, 4, layers], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC});
        const error = await scope(async () => {
          const pipeline = await device.createMeshPipelineAsync(descriptor);
          const e = device.createCommandEncoder();
          const p = e.beginRenderPass({multiviewMask: descriptor.multiviewMask, colorAttachments: [{
            view: target.createView({dimension: layers > 1 ? '2d-array' : '2d'}), loadOp: 'clear', storeOp: 'store', clearValue: [0, 0, 0, 0]}]});
          p.setPipeline(pipeline); draw(p); p.end(); device.queue.submit([e.finish()]);
        }, device);
        if (error) return error.message;
        const b = device.createBuffer({size: 1024 * layers, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.COPY_SRC});
        const e = device.createCommandEncoder(); e.copyTextureToBuffer({texture: target}, {buffer: b, bytesPerRow: 256, rowsPerImage: 4}, [4, 4, layers]); device.queue.submit([e.finish()]);
        const bytes = await readBuffer(b, 1024 * layers, device);
        const px = (layer, x) => Array.from(bytes.slice(layer * 1024 + 256 + x * 4, layer * 1024 + 256 + x * 4 + 4)).join();
        return Array.from({length: layers}, (_, l) => px(l, 0) + '|' + px(l, 3)).join(' ');
      };
      const args = (device, values) => {
        const b = device.createBuffer({size: values.length * 4, usage: GPUBufferUsage.INDIRECT | GPUBufferUsage.COPY_DST});
        device.queue.writeBuffer(b, 0, new Uint32Array(values)); return b;
      };
      const out = ['gated:' + typeError(() => d.createMeshPipeline({layout: 'auto', mesh: {module: d.createShaderModule({code: '@compute @workgroup_size(1) fn main() {}'})}}))];
      const fd = await featured('wgpu-mesh-shader');
      if (!fd) return out.concat(['task:unsupported', 'indirect:unsupported', 'count:unsupported', 'multiview-gated:unsupported', 'multiview:unsupported']).join(';');
      const module = fd.createShaderModule({code});
      out.push('task:' + await render(fd, describe(fd, module, 'tasked', true), p => p.drawMeshTasks(1)));
      const indirect = await render(fd, describe(fd, module, 'direct'), p => p.drawMeshTasksIndirect(args(fd, [2, 1, 1]), 0));
      const multi = await render(fd, describe(fd, module, 'direct'), p => p.multiDrawMeshTasksIndirect(args(fd, [0, 1, 1, 2, 1, 1]), 0, 2));
      let countGated = false;
      await render(fd, describe(fd, module, 'direct'), p => { countGated = typeError(() => p.multiDrawMeshTasksIndirectCount(args(fd, [1, 1, 1]), 0, args(fd, [1]), 0, 1)); });
      out.push('indirect:' + indirect + '/' + multi + '/' + countGated);
      fd.destroy();
      const cd = await featured('wgpu-mesh-shader', 'wgpu-multi-draw-indirect-count');
      if (cd) {
        const cm = cd.createShaderModule({code});
        const counted = await render(cd, describe(cd, cm, 'direct'), p => p.multiDrawMeshTasksIndirectCount(args(cd, [1, 1, 1, 2, 1, 1]), 0, args(cd, [1]), 0, 2));
        const misaligned = await render(cd, describe(cd, cm, 'direct'), p => p.multiDrawMeshTasksIndirectCount(args(cd, [1, 1, 1]), 0, args(cd, [1, 1]), 2, 1));
        out.push('count:' + counted + '/' + misaligned);
        cd.destroy();
      } else out.push('count:unsupported');
      const md = await featured('wgpu-mesh-shader', 'wgpu-multiview');
      if (md) {
        const mm = md.createShaderModule({code});
        out.push('multiview-gated:' + typeError(() => md.createMeshPipeline(describe(md, mm, 'direct', false, {multiviewMask: 3}))));
        md.destroy();
      } else out.push('multiview-gated:unsupported');
      const vd = await featured('wgpu-mesh-shader-multiview');
      if (vd) {
        const vm = vd.createShaderModule({code: code + `@mesh(out) @workgroup_size(1) fn viewed(@builtin(workgroup_id) w: vec3u, @builtin(view_index) v: u32) { half(f32(w.x) - 1, vec4f(f32(v), 1, 0, 1)); }`});
        const descriptor = describe(vd, vm, 'viewed', false, {multiviewMask: 3});
        out.push('multiview:' + await render(vd, descriptor, p => p.drawMeshTasks(2), 2));
        vd.destroy();
      } else out.push('multiview:unsupported');
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "mesh shaders",
        &result,
        &[
            "gated:true",
            "task:0,0,255,255|0,0,255,255",
            "indirect:0,255,0,255|255,255,0,255/0,255,0,255|255,255,0,255/true",
            "count:0,255,0,255|0,0,0,0/countOffset must be a multiple of 4",
            "multiview-gated:true",
            "multiview:0,255,0,255|0,255,0,255 255,255,0,255|255,255,0,255",
        ],
    );
}

#[test]
fn webgpu_ray_queries_hit_the_instances_of_built_acceleration_structures() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const sizes = format => ({triangles: [{vertexFormat: format, vertexCount: 3, indexFormat: 'uint16', indexCount: 3, flags: GPUAccelerationStructureGeometryFlags.OPAQUE}]});
      const refused = [
        () => d.createBlas(sizes('float32x3')), () => d.createTlas({maxInstances: 1}),
        () => d.createBuffer({size: 16, usage: GPUBufferUsage.BLAS_INPUT}),
        () => d.createBindGroupLayout({entries: [{binding: 0, visibility: GPUShaderStage.COMPUTE, accelerationStructure: {}}]}),
      ].every(typeError);
      const input = (device, data) => {
        const b = device.createBuffer({size: data.byteLength, usage: GPUBufferUsage.BLAS_INPUT | GPUBufferUsage.COPY_DST});
        device.queue.writeBuffer(b, 0, data); return b;
      };
      const scene = (device, format, vertices, instances) => {
        const vertexBuffer = input(device, new Float32Array(vertices)), indexBuffer = input(device, new Uint16Array([0, 1, 2, 0]));
        const blas = device.createBlas(sizes(format));
        const tlas = device.createTlas({maxInstances: instances.length});
        instances.forEach((instance, i) => tlas.setInstance(i, {blas, ...instance}));
        const e = device.createCommandEncoder();
        e.buildAccelerationStructures([{blas, triangles: [{vertexBuffer, indexBuffer}]}], [tlas]);
        device.queue.submit([e.finish()]);
        return {blas, tlas};
      };
      const cast = (acc, x, i) => `{ var rq: ray_query;
        rayQueryInitialize(&rq, ${acc}, RayDesc(RAY_FLAG_NONE, 0xFFu, 0.0, 100.0, vec3f(${x}, 0.25, -1.0), vec3f(0.0, 0.0, 1.0)));
        rayQueryProceed(&rq); let hit = rayQueryGetCommittedIntersection(&rq);
        o[${i}] = hit.kind; o[${i} + 1u] = hit.instance_custom_data; o[${i} + 2u] = u32(round(hit.t * 1000.0)); }`;
      const triangle = [0, 0, 0, 1, 0, 0, 0, 1, 0];
      const parts = ['refused:' + refused];
      const fd = await featured('wgpu-ray-query');
      if (!fd) return parts.concat(['ray:unsupported', 'aabb:unsupported', 'extended:unsupported', 'array:unsupported']).join(';');
      const {tlas} = scene(fd, 'float32x3', triangle, [{customData: 7}, {customData: 9, transform: [1, 0, 0, 10, 0, 1, 0, 0, 0, 0, 1, 0]}]);
      const out = storage(fd, new Uint32Array(9));
      await dispatch(fd, `enable wgpu_ray_query;
        @group(0) @binding(0) var acc: acceleration_structure;
        @group(0) @binding(1) var<storage, read_write> o: array<u32, 9>;
        @compute @workgroup_size(1) fn main() { ${cast('acc', '0.25', 0)} ${cast('acc', '10.25', 3)} ${cast('acc', '5.0', 6)} }`,
        [tlas, {buffer: out}]);
      const w = await words(fd, out);
      const outside = typeError(() => tlas.setInstance(2, null));
      const narrow = await scope(() => fd.createBlas(sizes('float32x2')), fd);
      parts.push('ray:' + w.slice(0, 7).join() + ',' + outside);
      const box = fd.createBlas({aabbs: [{primitiveCount: 1}]});
      const boxes = fd.createTlas({maxInstances: 1});
      boxes.setInstance(0, {blas: box, customData: 5});
      const be = fd.createCommandEncoder();
      be.buildAccelerationStructures([{blas: box, aabbs: [{aabbBuffer: input(fd, new Float32Array([0, 0, 0, 1, 1, 1]))}]}], [boxes]);
      fd.queue.submit([be.finish()]);
      const hits = storage(fd, new Uint32Array(3));
      await dispatch(fd, `enable wgpu_ray_query;
        @group(0) @binding(0) var acc: acceleration_structure;
        @group(0) @binding(1) var<storage, read_write> o: array<u32, 3>;
        @compute @workgroup_size(1) fn main() {
          var rq: ray_query;
          rayQueryInitialize(&rq, acc, RayDesc(RAY_FLAG_NONE, 0xFFu, 0.0, 100.0, vec3f(0.5, 0.5, -1.0), vec3f(0.0, 0.0, 1.0)));
          while (rayQueryProceed(&rq)) {
            if (rayQueryGetCandidateIntersection(&rq).kind == RAY_QUERY_INTERSECTION_AABB) { rayQueryGenerateIntersection(&rq, 1.5); }
          }
          let hit = rayQueryGetCommittedIntersection(&rq);
          o[0] = hit.kind; o[1] = hit.instance_custom_data; o[2] = u32(round(hit.t * 1000.0));
        }`, [boxes, {buffer: hits}]);
      parts.push('aabb:' + (await words(fd, hits)).join());
      fd.destroy();
      const ed = await featured('wgpu-extended-acceleration-structure-vertex-formats');
      if (ed) {
        const {tlas} = scene(ed, 'float32x2', [0, 0, 1, 0, 0, 1], [{customData: 3}]);
        const out = storage(ed, new Uint32Array(3));
        await dispatch(ed, `enable wgpu_ray_query;
          @group(0) @binding(0) var acc: acceleration_structure;
          @group(0) @binding(1) var<storage, read_write> o: array<u32, 3>;
          @compute @workgroup_size(1) fn main() ${cast('acc', '0.25', 0)}`, [tlas, {buffer: out}]);
        parts.push('extended:' + (narrow !== null) + ',' + (await words(ed, out)).slice(0, 2).join());
        ed.destroy();
      } else parts.push('extended:unsupported');
      const ad = await featured('wgpu-acceleration-structure-binding-array');
      if (ad) {
        const {blas, tlas} = scene(ad, 'float32x3', triangle, [{customData: 7}]);
        const second = ad.createTlas({maxInstances: 1});
        second.setInstance(0, {blas, customData: 9});
        const e = ad.createCommandEncoder(); e.buildAccelerationStructures([], [second]); ad.queue.submit([e.finish()]);
        const layout = ad.createBindGroupLayout({entries: [
          {binding: 0, visibility: GPUShaderStage.COMPUTE, accelerationStructure: {}, count: 2},
          {binding: 1, visibility: GPUShaderStage.COMPUTE, buffer: {type: 'storage'}}]});
        const out = storage(ad, new Uint32Array(6));
        await dispatch(ad, `enable wgpu_ray_query; enable wgpu_binding_array;
          @group(0) @binding(0) var accs: binding_array<acceleration_structure, 2>;
          @group(0) @binding(1) var<storage, read_write> o: array<u32, 6>;
          @compute @workgroup_size(1) fn main() { ${cast('accs[0]', '0.25', 0)} ${cast('accs[1]', '0.25', 3)} }`,
          [[tlas, second], {buffer: out}], layout);
        const w = await words(ad, out);
        parts.push('array:' + [w[1], w[4]].join());
        ad.destroy();
      } else parts.push('array:unsupported');
      return parts.join(';');
    "#,
    );
    each_ran_or_skipped(
        "ray query",
        &result,
        &[
            "refused:true",
            "ray:1,7,1000,1,9,1000,0,true",
            "aabb:2,5,1500",
            "extended:true,1,3",
            "array:7,9",
        ],
    );
}

fn set_entry(
    name: &str,
    binding: u32,
    ty: wgpu::BindingType,
    count: u32,
) -> crate::shader_set::SetEntry {
    let storage = matches!(ty, wgpu::BindingType::Buffer { .. });
    crate::shader_set::SetEntry {
        name: name.into(),
        binding,
        visibility: if storage {
            wgpu::ShaderStages::FRAGMENT | wgpu::ShaderStages::COMPUTE
        } else {
            wgpu::ShaderStages::VERTEX_FRAGMENT | wgpu::ShaderStages::COMPUTE
        },
        ty,
        count: std::num::NonZeroU32::new(count),
    }
}

/// The sets sk builds from `testdata/rays.wgsl` and `testdata/atlas.wgsl`, as their reflection describes them.
fn native_set(name: &str) -> crate::shader_set::SetSource {
    let buffer = wgpu::BindingType::Buffer {
        ty: wgpu::BufferBindingType::Storage { read_only: false },
        has_dynamic_offset: false,
        min_binding_size: std::num::NonZeroU64::new(4),
    };
    let (wgsl, group, entries, entry_point, size, features) = match name {
        "rays" => (
            include_str!("../testdata/rays.wgsl"),
            "scene",
            vec![
                set_entry(
                    "world",
                    0,
                    wgpu::BindingType::AccelerationStructure {
                        vertex_return: false,
                    },
                    0,
                ),
                set_entry("hits", 1, buffer, 0),
            ],
            "trace",
            1,
            vec!["wgpu-ray-query"],
        ),
        _ => (
            include_str!("../testdata/atlas.wgsl"),
            "atlas",
            vec![
                set_entry(
                    "pages",
                    0,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    3,
                ),
                set_entry(
                    "samplers",
                    1,
                    wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    2,
                ),
                set_entry("red", 2, buffer, 0),
            ],
            "gather",
            3,
            vec![
                "wgpu-sampled-texture-and-storage-buffer-array-non-uniform-indexing",
                "wgpu-texture-binding-array",
            ],
        ),
    };
    crate::shader_set::SetSource {
        label: name.into(),
        wgsl: wgsl.into(),
        groups: vec![crate::shader_set::SetGroup {
            name: group.into(),
            index: 0,
            entries,
        }],
        blobs: None,
        pass: Some(crate::shader_set::SetPass::Kernel {
            entry_point: entry_point.into(),
            workgroup_size: [size, 1, 1],
        }),
        features: features.into_iter().map(String::from).collect(),
    }
}

#[redjs::host_fn]
unsafe fn load_rays(g: *mut c_void, cf: *mut c_void) -> u64 {
    crate::shader_set::load(g, redjs::webapi::util::cf_arg(cf, 0), native_set("rays"))
}

#[redjs::host_fn]
unsafe fn load_atlas(g: *mut c_void, cf: *mut c_void) -> u64 {
    crate::shader_set::load(g, redjs::webapi::util::cf_arg(cf, 0), native_set("atlas"))
}

#[test]
fn webgpu_shader_sets_bind_acceleration_structures_and_texture_arrays_with_their_features() {
    let _host = HostGuard::new();
    let c = ctx();
    unsafe {
        use redjs::webapi::util::{define, make_fn};
        let global = redjs::glue::rjs_global(c.raw());
        define(
            c.raw(),
            global,
            "__loadRays",
            make_fn(c.raw(), "__loadRays", 1, load_rays),
            2,
        );
        define(
            c.raw(),
            global,
            "__loadAtlas",
            make_fn(c.raw(), "__loadAtlas", 1, load_atlas),
            2,
        );
    }
    let result = native(
        &c,
        r#"
      const run = async (device, shader, resources, groups) => {
        const pipeline = device.createComputePipeline({layout: shader.pipelineLayout, compute: shader.compute});
        const e = device.createCommandEncoder();
        const p = e.beginComputePass(); p.setPipeline(pipeline);
        p.setBindGroup(0, shader.bindGroup(Object.keys(shader.bindGroupLayouts)[0], resources)); p.dispatchWorkgroups(groups); p.end();
        device.queue.submit([e.finish()]);
      };
      const out = ['refused:' + [() => __loadRays(d), () => __loadAtlas(d)].every(typeError)];
      const rd = await featured('wgpu-ray-query');
      if (rd) {
        const input = data => {
          const b = rd.createBuffer({size: data.byteLength, usage: GPUBufferUsage.BLAS_INPUT | GPUBufferUsage.COPY_DST});
          rd.queue.writeBuffer(b, 0, data); return b;
        };
        const blas = rd.createBlas({triangles: [{vertexFormat: 'float32x3', vertexCount: 3, indexFormat: 'uint16', indexCount: 3, flags: GPUAccelerationStructureGeometryFlags.OPAQUE}]});
        const tlas = rd.createTlas({maxInstances: 2});
        tlas.setInstance(0, {blas, customData: 7});
        tlas.setInstance(1, {blas, customData: 9, transform: [1, 0, 0, 10, 0, 1, 0, 0, 0, 0, 1, 0]});
        const e = rd.createCommandEncoder();
        e.buildAccelerationStructures([{blas, triangles: [{vertexBuffer: input(new Float32Array([0, 0, 0, 1, 0, 0, 0, 1, 0])), indexBuffer: input(new Uint16Array([0, 1, 2, 0]))}]}], [tlas]);
        rd.queue.submit([e.finish()]);
        const hits = storage(rd, new Uint32Array(6));
        const error = await scope(() => run(rd, __loadRays(rd), {world: tlas, hits}, 3), rd);
        out.push('rays:' + (error ? error.message : (await words(rd, hits)).join()));
        rd.destroy();
      } else out.push('rays:unsupported');
      const ad = await featured('wgpu-texture-binding-array', 'wgpu-sampled-texture-and-storage-buffer-array-non-uniform-indexing');
      if (ad) {
        const pages = [10, 20, 30].map(v => {
          const t = ad.createTexture({size: [1, 1], format: 'rgba8unorm', usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST});
          ad.queue.writeTexture({texture: t}, new Uint8Array([v, 0, 0, 255]), {bytesPerRow: 4}, [1, 1]); return t.createView();
        });
        const red = storage(ad, new Float32Array(3));
        const error = await scope(() => run(ad, __loadAtlas(ad), {pages, samplers: [ad.createSampler(), ad.createSampler()], red}, 1), ad);
        out.push('atlas:' + (error ? error.message : (await words(ad, red, Float32Array)).map(v => Math.round(v * 255)).join()));
        ad.destroy();
      } else out.push('atlas:unsupported');
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "shader sets",
        &result,
        &["refused:true", "rays:1,7,1,9,0,0", "atlas:30,20,10"],
    );
}

/// `testdata/fill.dxil`: redslangc 0.2.0's shader model 6.0 DXIL of
/// `output[id.x] = id.x * 7 + 3` over `@group(0) @binding(0) var<storage, read_write>`.
#[cfg(windows)]
#[test]
fn webgpu_a_forced_shader_model_without_a_dxc_runs_dxil_and_explains_wgsl() {
    let _host = HostGuard::new();
    let _forced = backend::ForcedShaderModelReset::new();
    for model in [wgpu::DxcShaderModel::V6_0, wgpu::DxcShaderModel::V6_5] {
        run_forced(model);
    }
}

#[cfg(windows)]
fn forced_adapter(model: wgpu::DxcShaderModel) -> wgpu::Adapter {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    backend::force_shader_model(&mut descriptor, model);
    let instance = wgpu::Instance::new(descriptor);
    pollster::block_on(instance.request_adapter(&Default::default())).unwrap()
}

#[cfg(windows)]
#[test]
fn webgpu_a_forced_shader_model_offers_what_dxc_would_up_to_that_model() {
    let _host = HostGuard::new();
    let _forced = backend::ForcedShaderModelReset::new();
    let gated = wgpu::Features::EXPERIMENTAL_RAY_QUERY | wgpu::Features::EXPERIMENTAL_MESH_SHADER;
    assert!((forced_adapter(wgpu::DxcShaderModel::V6_0).features() & gated).is_empty());
    let forced = forced_adapter(wgpu::DxcShaderModel::V6_5).features() & gated;
    eprintln!(
        "forced shader model 6.5: ray query {}, mesh shader {}",
        forced.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY),
        forced.contains(wgpu::Features::EXPERIMENTAL_MESH_SHADER)
    );
    let Some(dxc_path) = test_dxc() else {
        eprintln!("forced shader model: no dxcompiler.dll to compare with");
        return;
    };
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    descriptor.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::DynamicDxc { dxc_path };
    let instance = wgpu::Instance::new(descriptor);
    let dxc = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
    assert_eq!(forced, dxc.features() & gated);
}

#[cfg(windows)]
fn run_forced(model: wgpu::DxcShaderModel) {
    let adapter = forced_adapter(model);
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: adapter.features()
            & (wgpu::Features::PASSTHROUGH_SHADERS | wgpu::Features::TIMESTAMP_QUERY),
        ..Default::default()
    }))
    .expect("a device at a forced shader model");
    let wgsl = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl("@compute @workgroup_size(1) fn main() {}".into()),
    });
    let (_, error) = backend::scoped(&device, || {
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &wgsl,
            entry_point: None,
            compilation_options: Default::default(),
            cache: None,
        })
    });
    let explained = backend::explain(
        error
            .expect("WGSL compiled at a forced shader model by FXC")
            .to_string(),
    );
    assert!(
        explained.contains("put dxcompiler.dll beside the executable"),
        "{explained}"
    );
    if !device
        .features()
        .contains(wgpu::Features::PASSTHROUGH_SHADERS)
    {
        eprintln!("forced {model:?}: DXIL skipped, the adapter takes no passthrough shaders");
        return;
    }
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: false },
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        }],
    });
    // SAFETY: DXC built and signed the blob for this layout.
    let module = unsafe {
        device.create_shader_module_passthrough(wgpu::ShaderModuleDescriptorPassthrough {
            entry_points: vec![wgpu::PassthroughShaderEntryPoint {
                name: "main".into(),
                workgroup_size: (4, 1, 1),
            }]
            .into(),
            dxil: Some(include_bytes!("../testdata/fill.dxil").as_slice().into()),
            ..Default::default()
        })
    };
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: Some(
            &device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            }),
        ),
        module: &module,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    });
    let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC;
    let output = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 16,
        usage,
        mapped_at_creation: false,
    });
    let read = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 16,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: output.as_entire_binding(),
        }],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&output, 0, &read, 0, 16);
    queue.submit([encoder.finish()]);
    read.slice(..)
        .map_async(wgpu::MapMode::Read, |r| r.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let words: Vec<u32> = read
        .slice(..)
        .get_mapped_range()
        .unwrap()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    assert_eq!(words, [3, 10, 17, 24], "forced {model:?}");
    assert_eq!(
        forced_video_copy(&device, &queue),
        [100, 50, 25, 128],
        "forced {model:?}: the video copy"
    );
    eprintln!(
        "forced {model:?}: DXIL ran, WGSL explained; subgroups {}, int64 {}",
        adapter.features().contains(wgpu::Features::SUBGROUP),
        adapter.features().contains(wgpu::Features::SHADER_INT64)
    );
}

/// wgpu-core compiles WGSL to normalize the timestamps of a device whose period is not 1 ns, as
/// WARP's is: at a forced shader model that would fail the device, so the instance leaves them
/// unnormalized.
#[cfg(windows)]
#[test]
fn webgpu_a_forced_shader_model_creates_a_warp_device_with_unnormalized_timestamps() {
    let _host = HostGuard::new();
    let _forced = backend::ForcedShaderModelReset::new();
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    descriptor.flags |= wgpu::InstanceFlags::AUTOMATIC_TIMESTAMP_NORMALIZATION;
    backend::force_shader_model(&mut descriptor, wgpu::DxcShaderModel::V6_0);
    let instance = wgpu::Instance::new(descriptor);
    let Ok(warp) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        force_fallback_adapter: true,
        ..Default::default()
    })) else {
        eprintln!("forced shader model: no WARP adapter");
        return;
    };
    let (_, queue) = pollster::block_on(warp.request_device(&Default::default()))
        .expect("a device at a forced shader model");
    assert_ne!(queue.get_timestamp_period(), 1.0);
}

/// A premultiplying copy of a plane of (200, 100, 50, 128), through the precompiled video copy.
#[cfg(windows)]
fn forced_video_copy(device: &wgpu::Device, queue: &wgpu::Queue) -> [u8; 4] {
    use wgpu::util::DeviceExt;
    let texture = |usage| wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 4,
            height: 4,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    };
    let plane = device.create_texture_with_data(
        queue,
        &texture(wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST),
        Default::default(),
        &[200, 100, 50, 128].repeat(16),
    );
    let target = device.create_texture(&texture(
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
    ));
    let pipeline = crate::texture::external::video_blit::pipeline(
        device,
        wgpu::TextureFormat::Rgba8Unorm,
        None,
    );
    let params: Vec<u8> = [0u32, 0, 0, 0, 4, 0, 1, 0]
        .into_iter()
        .flat_map(u32::to_ne_bytes)
        .collect();
    let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: None,
        contents: &params,
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let plane_view = plane.create_view(&Default::default());
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&plane_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: uniform.as_entire_binding(),
            },
        ],
    });
    let view = target.create_view(&Default::default());
    let read = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 256 * 4,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
    }
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &read,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: None,
            },
        },
        target.size(),
    );
    queue.submit([encoder.finish()]);
    read.slice(..)
        .map_async(wgpu::MapMode::Read, |r| r.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    let pixels = read.slice(..).get_mapped_range().unwrap();
    [pixels[0], pixels[1], pixels[2], pixels[3]]
}

#[test]
fn webgpu_clear_texture_refuses_a_range_outside_the_texture() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const fd = await featured('wgpu-clear-texture');
      if (!fd) return 'range:unsupported';
      const t = fd.createTexture({size: [1, 1, 2], format: 'r32uint', usage: GPUTextureUsage.COPY_DST});
      const refused = [];
      for (const range of [{baseMipLevel: 5}, {baseArrayLayer: 3}, {baseArrayLayer: 1, arrayLayerCount: 2}, {mipLevelCount: 2}]) {
        const error = await scope(() => { const e = fd.createCommandEncoder(); e.clearTexture(t, range); fd.queue.submit([e.finish()]); }, fd);
        refused.push(error instanceof GPUValidationError);
      }
      const works = (await computeValues(fd, [1])).join();
      fd.destroy();
      return 'range:' + refused.join() + '/' + works;
    "#,
    );
    each_ran_or_skipped(
        "clearTexture range",
        &result,
        &["range:true,true,true,true/10"],
    );
}

#[test]
fn webgpu_count_draws_refuse_a_misaligned_count_offset() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const fd = await featured('wgpu-multi-draw-indirect-count');
      if (!fd) return 'misaligned:unsupported';
      const module = fd.createShaderModule({code: `@vertex fn vs() -> @builtin(position) vec4f { return vec4f(0, 0, 0.5, 1); }
        @fragment fn fs() -> @location(0) vec4f { return vec4f(1); }`});
      const pipeline = fd.createRenderPipeline({layout: 'auto', vertex: {module}, fragment: {module, targets: [{format: 'rgba8unorm'}]}, primitive: {topology: 'point-list'}});
      const usage = GPUBufferUsage.INDIRECT | GPUBufferUsage.COPY_DST;
      const args = fd.createBuffer({size: 20, usage}); fd.queue.writeBuffer(args, 0, new Uint32Array([1, 1, 0, 0, 0]));
      const counter = fd.createBuffer({size: 8, usage}); fd.queue.writeBuffer(counter, 0, new Uint32Array([1, 1]));
      const index = fd.createBuffer({size: 4, usage: GPUBufferUsage.INDEX | GPUBufferUsage.COPY_DST});
      const target = fd.createTexture({size: [1, 1], format: 'rgba8unorm', usage: GPUTextureUsage.RENDER_ATTACHMENT});
      const draw = f => scope(() => {
        const e = fd.createCommandEncoder();
        const p = e.beginRenderPass({colorAttachments: [{view: target.createView(), loadOp: 'clear', storeOp: 'store'}]});
        p.setPipeline(pipeline); p.setIndexBuffer(index, 'uint16'); f(p); p.end(); fd.queue.submit([e.finish()]);
      }, fd);
      const errors = [await draw(p => p.multiDrawIndirectCount(args, 0, counter, 2, 1)),
        await draw(p => p.multiDrawIndexedIndirectCount(args, 0, counter, 2, 1))];
      const works = (await computeValues(fd, [1])).join();
      fd.destroy();
      return 'misaligned:' + errors.map(e => e instanceof GPUValidationError).join() + '/' + works;
    "#,
    );
    each_ran_or_skipped(
        "misaligned countOffset",
        &result,
        &["misaligned:true,true/10"],
    );
}

#[test]
fn webgpu_native_values_are_type_errors_on_a_device_without_their_feature() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const t = d.createTexture({size: [4, 4], format: 'rgba8unorm', usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST});
      const plain = [
        () => t.createView({format: 'rgba16unorm'}),
        () => d.createBindGroupLayout({entries: [{binding: 0, visibility: GPUShaderStage.COMPUTE, storageTexture: {format: 'r16unorm'}}]}),
        () => d.createRenderBundleEncoder({colorFormats: ['rgba16unorm']}),
        () => d.createRenderBundleEncoder({colorFormats: [], depthStencilFormat: 'depth32float-stencil8'}),
        () => t.createView({aspect: 'plane-0'}),
        () => d.queue.writeTexture({texture: t, aspect: 'plane-1'}, new Uint8Array(4), {bytesPerRow: 4}, [1, 1]),
      ].map(typeError);
      const out = ['plain:' + plain.join()];
      const ad = await featured('wgpu-texture-binding-array');
      if (ad) {
        const entry = layout => () => ad.createBindGroupLayout({entries: [{binding: 0, visibility: GPUShaderStage.COMPUTE, count: 2, ...layout}]});
        out.push('count:' + [entry({buffer: {}}), entry({storageTexture: {format: 'r32uint'}}), entry({externalTexture: {}})].map(typeError).join());
        ad.destroy();
      } else out.push('count:unsupported');
      const nd = await featured('wgpu-texture-format-nv12');
      if (nd) {
        const planar = nd.createTexture({size: [4, 4], format: 'nv12', usage: GPUTextureUsage.TEXTURE_BINDING});
        out.push('plane-2:' + typeError(() => planar.createView({format: 'r8unorm', aspect: 'plane-2'})));
        nd.destroy();
      } else out.push('plane-2:unsupported');
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "native values",
        &result,
        &[
            "plain:true,true,true,true,true,true",
            "count:true,true,true",
            "plane-2:true",
        ],
    );
}

#[test]
fn webgpu_binding_arrays_take_more_than_65536_resources() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const fd = await featured('wgpu-texture-binding-array');
      if (!fd) return 'large:unsupported';
      const count = 70000;
      if (fd.limits.maxBindingArrayElementsPerShaderStage < count) return 'large:unsupported';
      const layout = fd.createBindGroupLayout({entries: [{binding: 0, visibility: GPUShaderStage.COMPUTE, texture: {}, count}]});
      const view = fd.createTexture({size: [1, 1], format: 'rgba8unorm', usage: GPUTextureUsage.TEXTURE_BINDING}).createView();
      const error = await scope(() => fd.createBindGroup({layout, entries: [{binding: 0, resource: new Array(count).fill(view)}]}), fd);
      fd.destroy();
      return 'large:' + (error === null);
    "#,
    );
    each_ran_or_skipped("large binding array", &result, &["large:true"]);
}

#[test]
fn webgpu_acceleration_structures_destroy_refuse_oversize_and_bind_without_copies() {
    let _host = HostGuard::new();
    let c = ctx();
    let result = native(
        &c,
        r#"
      const fd = await featured('wgpu-ray-query');
      if (!fd) return ['limit', 'oversize', 'destroyed', 'bind'].map(n => n + ':unsupported').join(';');
      const out = ['limit:' + (fd.limits.maxBuffersAndAccelerationStructuresPerShaderStage === adapter.limits.maxBuffersAndAccelerationStructuresPerShaderStage)];
      const layout = fd.createBindGroupLayout({entries: [{binding: 0, visibility: GPUShaderStage.COMPUTE, accelerationStructure: {}}]});
      const bind = tlas => scope(() => fd.createBindGroup({layout, entries: [{binding: 0, resource: tlas}]}), fd);
      const blas = fd.createBlas({triangles: [{vertexFormat: 'float32x3', vertexCount: 3}]});
      const limit = fd.limits.maxTlasInstanceCount;
      let oversize;
      const created = await scope(() => { oversize = fd.createTlas({maxInstances: limit + 1}); }, fd);
      const instance = await scope(() => oversize.setInstance(0, {blas}), fd);
      out.push('oversize:' + [created, instance, await bind(oversize)].map(e => e instanceof GPUValidationError).join() + ',' + (oversize.maxInstances === limit + 1));
      const tlas = fd.createTlas({maxInstances: 1});
      const gone = fd.createBlas({triangles: [{vertexFormat: 'float32x3', vertexCount: 3}]});
      gone.destroy(); tlas.destroy();
      const vertices = fd.createBuffer({size: 36, usage: GPUBufferUsage.BLAS_INPUT});
      const build = await scope(() => { const e = fd.createCommandEncoder(); e.buildAccelerationStructures([{blas: gone, triangles: [{vertexBuffer: vertices}]}], []); fd.queue.submit([e.finish()]); }, fd);
      const live = fd.createTlas({maxInstances: 1});
      out.push('destroyed:' + [await scope(() => live.setInstance(0, {blas: gone}), fd), await scope(() => tlas.setInstance(0, {blas}), fd), build, await bind(tlas)]
        .map(e => e instanceof GPUValidationError).join());
      const big = fd.createTlas({maxInstances: Math.min(limit, 1 << 20)});
      let took = 0;
      const error = await scope(() => {
        const start = Date.now();
        for (let i = 0; i < 16; i++) fd.createBindGroup({layout, entries: [{binding: 0, resource: big}]});
        took = Date.now() - start;
      }, fd);
      out.push('bind:' + (error === null && took < 250));
      console.log('16 bind groups of a ' + big.maxInstances + '-instance TLAS: ' + took + ' ms');
      fd.destroy();
      return out.join(';');
    "#,
    );
    each_ran_or_skipped(
        "acceleration structure lifetime",
        &result,
        &[
            "limit:true",
            "oversize:true,true,true,true",
            "destroyed:true,true,true,true",
            "bind:true",
        ],
    );
}
