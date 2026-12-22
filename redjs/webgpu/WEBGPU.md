# Native WebGPU

The `redjs-webgpu` crate installs native JavaScriptCore classes backed by
`wgpu`, without a browser or a TypeScript implementation. `redjs_webgpu::register()`
makes every context installed after it carry `navigator.gpu`; a context installed
without it has no WebGPU.
The native backends are DirectX 12 on Windows, Metal on macOS and Vulkan on Linux.

## Run

From `redjs/` (after `setup.ps1`):

```powershell
cargo run -p redjs-webgpu --example webgpu
cargo test -p redjs-webgpu -- --test-threads=1
```

Initialize the ordinary redjs scheduler and Web API layer and keep pumping
`redjs_pump` on the VM thread, as for fetch and timers. No adapter/device is
created during installation. The example requests a standalone native adapter,
executes WGSL, copies GPU output to a readback buffer, and validates the result.
It does not open a window or access an application profile.

## Implemented

- `navigator.gpu.requestAdapter()` and `getPreferredCanvasFormat()`;
  `GPUAdapter.requestDevice()`, adapter info, readonly supported features/limits.
  An adapter below the WebGPU core limits, standalone or from a host, is not exposed: `requestAdapter()` resolves `null`.
- `GPUDevice`, `GPUQueue`, logical destruction, `lost`, validation/internal/OOM
  error scopes, asynchronous trusted `GPUUncapturedErrorEvent` delivery.
- Buffers: mapped-at-creation, asynchronous read/write maps, non-overlapping
  mapped ranges, detachment on unmap/destroy, buffer uploads and copies.
  `writeBuffer` offsets/sizes are elements for typed arrays, bytes for
  ArrayBuffer/DataView. Mappings use JSC-owned shadow memory; no GPU mapping
  pointer crosses a JS allocation or survives in a JS ArrayBuffer.
- Validated WGSL modules and compilation diagnostics with UTF-16 locations;
  explicit/automatic pipeline layouts, bind group layouts/groups, constants,
  compute pipelines and passes, dispatch and indirect dispatch.
- `createComputePipeline` and `createRenderPipeline` return before the pipeline is
  made: a bounded pool of threads makes it, and its errors go to the error scopes
  open at the call. Commands recorded with an unfinished pipeline are kept and
  encoded at `submit()`, which waits for it, as `getBindGroupLayout`, a bundle's
  `finish()` and an encoder's `finish()` inside an error scope do.
- Textures/views/samplers, render pipelines, vertex/index buffers,
  blend/depth/stencil/MSAA state, draw/drawIndexed, viewport/scissor, render
  passes, texture uploads and buffer/texture copy commands.
- Single-use command buffers, queue submission and asynchronous work completion.
- Render bundles, `drawIndirect`/`drawIndexedIndirect`, occlusion and timestamp
  query sets with pass `timestampWrites` and `resolveQuerySet`, debug groups and
  markers, `setImmediates` (wgpu immediates; `maxImmediateSize` defaults to 64),
  readable/writable `label` on every object, `createComputePipelineAsync` and
  `createRenderPipelineAsync` (rejecting with `GPUPipelineError`),
  `onuncapturederror`, `device.adapterInfo` and `navigator.gpu.wgslLanguageFeatures`.
  Bundles record owned commands and replay them into a wgpu bundle at `finish()`.
  'timestamp-query' is advertised only when the device reports nanosecond
  timestamps. naga's HLSL backend accepts struct-typed `var<immediate>` only, so
  a scalar or vector immediate fails pipeline creation on DirectX 12 with an
  internal error.
- `copyExternalImageToTexture` for video elements, VideoFrame, native/mirror images, ImageData, ImageBitmap,
  2D and WebGPU canvases, with crop/flipY, alpha conversion, mip/layer selection
  and renderable unorm/float destination formats.
- `GPUCanvasContext`: configure/unconfigure/getConfiguration/getCurrentTexture,
  SameObject drawing buffers, exclusive 2D/WebGPU context selection, resize and
  frame expiry. Native `OffscreenCanvas` requires the `canvas` feature; embedders
  can connect HTML canvas through the native element entry points.
- Canvas snapshots for 2D drawImage, ImageBitmap and PNG/JPEG/WebP export, with
  opaque/premultiplied alpha and RGBA/BGRA conversion.
- Shader sets an embedder loads from its app's own files with `shader_set::load`: WGSL with
  its reflected bind group and pipeline layouts, and precompiled SPIR-V, DXIL or metallib blobs
  that a pipeline runs instead of the WGSL on a device with `PASSTHROUGH_SHADERS`, falling back
  to the WGSL when the device refuses them. `createShaderModule` from JS takes WGSL only.
- A Vulkan pipeline cache per device, kept between launches in the folder named with
  `pipeline_cache::set_dir`.

Bind groups retain their buffer/texture owners. Views retain their texture.
Recorded commands retain these owners through command buffer submission, after
which wgpu keeps native resources alive for in-flight GPU work. JS wrapper GC
therefore cannot remove an in-use resource from logical-device destruction.

Descriptor values are rooted while getters/coercions execute. Private mapped
range edges use direct own properties; application prototype setters cannot
swallow them. Promise workers carry Rust values, return through the VM pump,
and reject delivery to a recycled `ContextId`. Context teardown destroys its
logical clients; native finalizers do not invoke JavaScript.

## Contexts and workers

Every redjs context, a window's or a worker's, has its own WebGPU state on its own
thread; only Rust values cross threads. A worker loop asleep in its idle wait is woken
for what it has to deliver: a finished promise, an uncaptured error raised in a JS call,
an error recorded outside one (a resource dropped by GC, a helper thread), and a device
loss. A loss, native or forwarded with `notify_lost`, wakes every context holding a
client of that device or of a device made under it. A window is woken the same way,
except for errors recorded outside a JS call, which its next pump delivers. No context
is woken for an error a pump routes and delivers itself.

A dedicated worker has `navigator.gpu` on its `WorkerNavigator`, with everything that
needs no window: adapters and devices, error scopes, `uncapturederror` and `lost`,
buffers and mapping, shader modules, compute and render pipelines, render passes to
textures, bundles, query sets and shader sets (`shader_set::load` on the worker's
context, typically from the embedder's worker init hook). A worker has no
`GPUCanvasContext`, `GPUExternalTexture`, `VideoFrame` or `importExternalTexture`;
its `copyExternalImageToTexture` takes `ImageBitmap` and `ImageData` and throws a
`TypeError` for any other source.

A worker's `requestDevice` always gets a wgpu device of its own on the adapter, never
the host's shared context: its own queue, validation, error scopes and loss, as in a
browser. With a host the adapter is still the host's, the device follows the host
generation's loss, and a Vulkan device keeps its own pipeline cache. Once the host's
shared device is lost, or the adapter is not the shared context's, a worker's
`requestDevice` rejects like a window's. When the worker
ends, its pending promises are dropped, its clients destroyed and its device released
with its last object.

`shader_set::set_log`'s function is called on the thread that hits the line: a window's
or a worker's JS thread, or the pipeline-cache writer.

## Embedder-owned device

`redjs_webgpu::backend::set_host(Some(Arc<dyn GpuHost>))` replaces standalone
adapter discovery for future requests. Return an `Adapter` whose `shared`
context was constructed with:

```rust,ignore
let context = Arc::new(Context::from_shared(adapter, device, queue));
// adapter: Arc<wgpu::Adapter>
// device:  Arc<wgpu::Device>
// queue:   Arc<wgpu::Queue>
```

The device and queue are the existing host handles. Import does not replace
host error/lost callbacks; the owner forwards loss via `context.notify_lost`.
`GPUDevice.destroy()` destroys that client's tracked buffers/textures and marks
its logical device lost. It never calls `wgpu::Device::destroy()`. Cross-client
resource use is rejected even when their physical device is identical.

The adapter reports the standard optional features supported by the backend.
Matching clients reuse the host device. Other feature and limit requests, and every
request from a worker, receive a dedicated wgpu device on that adapter, with its own
shader and resource validation.
Both follow the renderer generation's loss. Create the shared device with
`backend::shareable_capabilities(&adapter)` and `InstanceFlags::AUTOMATIC_TIMESTAMP_NORMALIZATION`.
Those include `PASSTHROUGH_SHADERS` and `PIPELINE_CACHE` where the adapter has them: shader
sets run their precompiled blobs only on a device with `PASSTHROUGH_SHADERS`, and neither
feature is offered to JS. This is a shared-device foundation; the SDK supplies its renderer integration.
It does not by itself establish an untrusted activity security boundary.

## Canvas presentation

A presented canvas is registered by its host node key. The host consumes published
frames through `canvas::present`, `present_size` and
`take_presented_changed`. `register_present` / `unregister_present` resume or
pause a retained element without changing its selected context mode.

Without an injected `canvas::NativePresenter`, the bridge performs a GPU
copy into reusable staging buffers, then
asynchronous readback on one lazy worker per physical context. There are at
most three staging leases across queued/in-flight jobs. When these are busy,
each canvas retains only its latest deferred drawing buffer and wakes when a
lease becomes available. Resize/reconfigure/teardown fence late completions
by epoch. No JSC value or callback crosses onto the worker.

Call the normal VM pump through the end of a frame. Presented drawing buffers
expire after the complete rAF batch and its microtasks; submitting commands
that still reference an expired buffer produces a validation error. Headless
OffscreenCanvas retains its buffer until resize, reconfiguration or transfer.
An untouched opaque canvas publishes a constant-black marker, without a CPU
bitmap or GPU drawing-buffer allocation. Explicit pixel/image export can wait
for a GPU snapshot and is capped at 256 MiB; normal presentation never waits
for readback on the UI thread.

At most three drawn frames of a canvas wait for the GPU. While they do, a pump leaves the
context's `requestAnimationFrame` callbacks pending, in all of its windows, and runs everything else, so a page
slows down to the GPU's rate without blocking its thread. `getCurrentTexture()` outside an
animation frame waits for the GPU instead, for two seconds at most. A native frame drawn
while an earlier one is unfinished reaches the host once the GPU has finished it, except the
first after a resize or `configure()`: the canvas is blank until that one.

Canvas formats currently support `rgba8unorm` and `bgra8unorm`, sRGB, standard
tone mapping, and opaque/premultiplied alpha. Other presentation formats,
wide-gamut/HDR and extended tone mapping fail explicitly. This bridge returns
premultiplied RGBA8 CPU pixels by default. A host can install a native
presenter for registered drawing buffers. `PresentedFrame.native` then retains
a platform frame, while `rgba` stays empty. The unsafe `NativeFrame` contract
requires a live, acquired straight-BGRA D3D11 texture throughout its synchronous
copy callback and release/flush cleanup even on unwind. The SDK implements this
on its shared physical D3D12 device using D3D11On12; redjs contains no GPUI code.

Successful native presentation transfers the expired source out of the JS
client's destroy list into the host frame owner. JavaScript still cannot use
that expired texture or its recorded views/commands. Explicit snapshots retain
exact original premultiplied pixels; logical device destruction cannot destroy
a source held by an explicit native owner. Its last owner destroys the physical
texture, including when JS retains the expired wrapper. Resize, withdrawal and
unconfigure preserve the existing generation rules. A presenter rejection
retains the bounded asynchronous fallback. `canvas::presentation_stats` exposes
native display, asynchronous display readback and explicit snapshot counts.
There are GPU conversion/atlas copies in the SDK path; it is not a claim of
literal copy-free sampling or lower process/GPU memory.

## External image uploads

`GPUQueue.copyExternalImageToTexture` snapshots native pixels after all JS
argument getters/conversions, retains temporary wrappers through GC, and
rechecks the destination after the embedder source hook. A later bitmap
close, source mutation or canvas resize cannot change an issued upload.
Native `new Image()` sources support `removeAttribute('src')`: decoded pixels
and natural dimensions are cleared, and superseded requests cannot republish
old pixels or events. This also permits applications to release temporary
export inputs without retaining their decoded bitmap.

ImageBitmap/ImageData preserve straight RGBA; canvas sources preserve
premultiplied RGBA, including RGB channels above alpha. Matching RGBA8 alpha
modes copy rows directly; BGRA swizzles and alpha/float conversions run natively.

Destination textures require `COPY_DST | RENDER_ATTACHMENT`, one sample and
2D dimension. Supported targets are R/RG/RGBA/BGRA 8-bit unorm, RGBA/BGRA sRGB,
R/RG/RGBA float16/float32 and RGB10A2 unorm. Only sRGB color encoding is
implemented; display-p3 fails explicitly. Source crop and destination mip/layer
ranges are validated independently; flipY reverses the selected source region.
Converted upload buffers are capped at 256 MiB.

Origin-unclean host metadata produces `SecurityError`; it is preserved through
mirror-image hooks and 2D canvas snapshots. This consumes the embedding
runtime's existing origin policy, not a complete browser network/CORS boundary.
An embedder registers its video-element resolver with `video::set_element_source`.
The resolver returns an immutable native GPU frame or packed BGRA/RGBA pixels.
DirectX 12 and Metal expose these through `importExternalTexture` and WGSL
`texture_external`. Element imports expire at the end of the task. Imports from
a `VideoFrame` expire at `close()`. Vulkan supports the queue copy path.
A WebGPU canvas source currently uses an explicit GPU readback.

The conversion contract follows [WebGPU external-image copies](https://gpuweb.github.io/gpuweb/#dom-gpuqueue-copyexternalimagetotexture).

## Not implemented yet

- Direct swapchain rendering and copy-free atlas sampling. The SDK qualifies
  a native shared-texture import path with GPU conversion and atlas copies.
- SharedArrayBuffer uploads (rejected until an atomic native copy path exists).
- WebGPU CTS qualification and optional features that lack wgpu backing, including texture format tiers.
- Shared and service workers; WebGPU runs in windows and dedicated workers.
- Full WebIDL/error semantics: e.g. some lifecycle/capability failures currently
  throw a TypeError or InvalidStateError rather than producing an invalid object.

The API is enabled in normal builds. Applications must still check the specific
capabilities they need: adapter presence does not imply video-frame imports,
WebCodecs or every optional WebGPU feature. The SDK qualifies its image-editor
path independently from the remaining video and activity work.

The standard contract is [WebGPU](https://gpuweb.github.io/gpuweb/); the Rust
backend is wgpu 31, matching the GPUI fork used by the embedder. GPU integration tests require a real adapter; they do not silently
pass against a noop backend.
