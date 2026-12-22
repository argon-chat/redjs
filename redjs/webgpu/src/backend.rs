//! Native GPU ownership, shared-device injection and per-client isolation.
//!
//! This layer contains no JSC values. An embedder can supply its renderer's
//! device through `GpuHost`; a JavaScript client's `destroy()` never destroys
//! that physical device or replaces the embedder's error/loss callbacks.

use redjs::context::ContextId;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

#[derive(Clone, Copy, Debug, Default)]
pub struct AdapterOptions {
    pub power_preference: wgpu::PowerPreference,
    pub force_fallback_adapter: bool,
}

#[derive(Clone)]
pub struct Adapter {
    pub raw: Arc<wgpu::Adapter>,
    pub shared: Option<Arc<Context>>,
}

/// A loss notification owned by the host rather than by any one JS client.
#[derive(Clone, Debug)]
pub struct DeviceLoss {
    pub reason: &'static str,
    pub message: String,
}

/// The physical device and queue, potentially also owned by GPUI.
///
/// Construct with `from_shared` when importing a renderer's existing device.
/// That constructor does not change either of wgpu's process/device callbacks.
/// Forward a renderer-owned loss callback into `notify_lost` so all logical
/// clients observe the same device generation becoming unusable.
pub struct Context {
    pub device: Arc<wgpu::Device>,
    pub queue: Arc<wgpu::Queue>,
    pub adapter: Arc<wgpu::Adapter>,
    loss: Arc<Mutex<Option<DeviceLoss>>>,
    // The JS contexts holding a client of this device, its children's included.
    watchers: Arc<Mutex<Vec<ContextId>>>,
    // An independently negotiated device still belongs to its host generation.
    parent: Option<Arc<Context>>,
    pipeline_cache: crate::pipeline_cache::Slot,
    // Declared last so a host generation outlives the wgpu wrappers above.
    _owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl Context {
    pub fn from_shared(
        adapter: Arc<wgpu::Adapter>,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
    ) -> Self {
        Self {
            pipeline_cache: crate::pipeline_cache::Slot::new(&adapter, &device),
            adapter,
            device,
            queue,
            loss: Arc::new(Mutex::new(None)),
            watchers: Arc::default(),
            parent: None,
            _owner: None,
        }
    }

    /// Retains the renderer generation whose physical device backs these
    /// wrappers. Logical clients may outlive the window which requested them.
    pub fn from_shared_with_owner(
        adapter: Arc<wgpu::Adapter>,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        owner: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        let mut context = Self::from_shared(adapter, device, queue);
        context.pipeline_cache.keep = Some(owner.clone());
        context._owner = Some(owner);
        context
    }

    pub fn notify_lost(&self, reason: &'static str, message: impl Into<String>) {
        if record_loss(&self.loss, reason, message.into()) {
            wake_watchers(&self.watchers);
        }
    }

    /// JS context `id` holds a client of this device: its loss, or its parent's, wakes it.
    pub(crate) fn watch(&self, id: ContextId) {
        {
            let mut watchers = self.watchers.lock().unwrap();
            if !watchers.contains(&id) {
                watchers.retain(|&w| redjs::context::is_live(w));
                watchers.push(id);
            }
        }
        if let Some(parent) = &self.parent {
            parent.watch(id);
        }
    }

    pub fn loss(&self) -> Option<DeviceLoss> {
        self.loss
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.parent.as_ref()?.loss())
    }

    /// The device's pipeline cache: on Vulkan, when the host named a folder for them.
    pub(crate) fn pipeline_cache(&self) -> Option<&Arc<crate::pipeline_cache::DeviceCache>> {
        self.pipeline_cache.get()
    }

    /// Reads the device's pipeline cache from disk, once; off the JS thread.
    fn prepare_pipeline_cache(&self) {
        self.pipeline_cache.prepare(&self.adapter, &self.device);
    }
}

/// The first loss sticks; true when this one was it.
fn record_loss(loss: &Mutex<Option<DeviceLoss>>, reason: &'static str, message: String) -> bool {
    let mut loss = loss.lock().unwrap();
    if loss.is_some() {
        return false;
    }
    *loss = Some(DeviceLoss { reason, message });
    true
}

// A context's loop may be asleep: without this, a worker would see the loss only at its next pump.
fn wake_watchers(watchers: &Mutex<Vec<ContextId>>) {
    let ids = watchers.lock().unwrap().clone();
    for id in ids.into_iter().filter(|&id| redjs::context::is_live(id)) {
        redjs::web::wake(id);
    }
}

pub type AdapterFuture =
    Pin<Box<dyn Future<Output = Result<Option<Adapter>, String>> + Send + 'static>>;

pub trait GpuHost: Send + Sync {
    /// A shared adapter must pair `raw` with the adapter used to create its
    /// `shared` context. A host controls feature/limit negotiation on that
    /// physical device before handing it to redjs.
    fn request_adapter(&self, options: AdapterOptions) -> AdapterFuture;
}

fn host_slot() -> &'static RwLock<Option<Arc<dyn GpuHost>>> {
    static HOST: OnceLock<RwLock<Option<Arc<dyn GpuHost>>>> = OnceLock::new();
    HOST.get_or_init(|| RwLock::new(None))
}

/// Changes the provider for future requests. Existing adapters/devices retain
/// their original provider's resources and continue to work.
pub fn set_host(host: Option<Arc<dyn GpuHost>>) {
    *host_slot().write().unwrap() = host;
}

fn standalone_slot() -> &'static RwLock<Option<wgpu::Backends>> {
    static BACKENDS: RwLock<Option<wgpu::Backends>> = RwLock::new(None);
    &BACKENDS
}

/// The backends a device of redjs's own (no host) is looked for on; `None` restores the default.
pub fn set_standalone_backends(backends: Option<wgpu::Backends>) {
    *standalone_slot().write().unwrap() = backends;
}

/// How D3D12 compiles shaders, for redjs's own instances and those [`configure_dx12`] sets up.
#[derive(Clone, Debug, Default)]
pub struct Dx12Shaders {
    /// A `dxcompiler.dll` to compile WGSL with, instead of the one wgpu looks for beside the exe.
    pub dxc: Option<String>,
    /// Without a DXC, run at this shader model all the same (capped by the device), so its
    /// features are offered and precompiled DXIL runs; WGSL compiled at run time then fails.
    pub shader_model: Option<wgpu::DxcShaderModel>,
}

/// The shader models a host may force, by the name sk.config.json gives them.
pub const SHADER_MODELS: [(&str, wgpu::DxcShaderModel); 10] = [
    ("6.0", wgpu::DxcShaderModel::V6_0),
    ("6.1", wgpu::DxcShaderModel::V6_1),
    ("6.2", wgpu::DxcShaderModel::V6_2),
    ("6.3", wgpu::DxcShaderModel::V6_3),
    ("6.4", wgpu::DxcShaderModel::V6_4),
    ("6.5", wgpu::DxcShaderModel::V6_5),
    ("6.6", wgpu::DxcShaderModel::V6_6),
    ("6.7", wgpu::DxcShaderModel::V6_7),
    ("6.8", wgpu::DxcShaderModel::V6_8),
    ("6.9", wgpu::DxcShaderModel::V6_9),
];

/// The [`SHADER_MODELS`] entry named `name`.
pub fn shader_model(name: &str) -> Option<wgpu::DxcShaderModel> {
    SHADER_MODELS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|&(_, model)| model)
}

fn dx12_slot() -> &'static RwLock<Dx12Shaders> {
    static SHADERS: OnceLock<RwLock<Dx12Shaders>> = OnceLock::new();
    SHADERS.get_or_init(RwLock::default)
}

static FORCED_SHADER_MODEL: AtomicBool = AtomicBool::new(false);

/// Applies to instances created after it.
pub fn set_dx12_shaders(shaders: Dx12Shaders) {
    *dx12_slot().write().unwrap() = shaders;
}

impl Dx12Shaders {
    fn dxc_path(&self) -> Option<&str> {
        self.dxc
            .as_deref()
            .filter(|p| std::path::Path::new(p).is_file())
    }

    /// The shader model instances are forced to with no compiler for it. WGSL fails to compile
    /// then; a host's own shaders run from [`crate::precompiled`] DXIL.
    pub fn forced_shader_model(&self) -> Option<wgpu::DxcShaderModel> {
        self.shader_model
            .filter(|_| cfg!(windows) && self.dxc_path().is_none() && !dxc_found())
    }

    pub fn forces_shader_model(&self) -> bool {
        self.forced_shader_model().is_some()
    }
}

/// What [`set_dx12_shaders`] chose.
pub fn dx12_shaders() -> Dx12Shaders {
    dx12_slot().read().unwrap().clone()
}

/// Sets the D3D12 shader compiler of an instance about to be created, as [`set_dx12_shaders`]
/// chose.
pub fn configure_dx12(descriptor: &mut wgpu::InstanceDescriptor) {
    configure_dx12_with(descriptor, &dx12_shaders());
}

/// Forcing a shader model without a DXC also turns off wgpu's validation of indirect calls and its
/// timestamp normalization: each compiles WGSL of its own when the device is created. Set the
/// instance's other flags first.
pub fn configure_dx12_with(descriptor: &mut wgpu::InstanceDescriptor, shaders: &Dx12Shaders) {
    let dx12 = &mut descriptor.backend_options.dx12;
    if let Some(path) = shaders.dxc_path() {
        dx12.shader_compiler = wgpu::Dx12Compiler::DynamicDxc {
            dxc_path: path.to_string(),
        };
    } else if let Some(model) = shaders.forced_shader_model() {
        force_shader_model(descriptor, model);
    }
}

pub(crate) fn force_shader_model(
    descriptor: &mut wgpu::InstanceDescriptor,
    model: wgpu::DxcShaderModel,
) {
    let dx12 = &mut descriptor.backend_options.dx12;
    dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
    // SAFETY: the device's own highest model still caps it, and precompiled DXIL is checked
    // against that before it runs. FXC cannot compile for it, which `explain` reports.
    dx12.force_shader_model = unsafe { wgpu::ForceShaderModelToken::with_shader_model(model) };
    descriptor.flags.remove(
        wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL
            | wgpu::InstanceFlags::AUTOMATIC_TIMESTAMP_NORMALIZATION,
    );
    FORCED_SHADER_MODEL.store(true, Ordering::Release);
}

/// For tests that force a shader model: puts back, when dropped, whether one was forced for the
/// process before.
#[doc(hidden)]
pub struct ForcedShaderModelReset(bool);

impl ForcedShaderModelReset {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(FORCED_SHADER_MODEL.load(Ordering::Acquire))
    }
}

impl Drop for ForcedShaderModelReset {
    fn drop(&mut self) {
        FORCED_SHADER_MODEL.store(self.0, Ordering::Release);
    }
}

/// Whether wgpu's `Auto` compiler would find a `dxcompiler.dll`, as it looks for one.
#[cfg(windows)]
fn dxc_found() -> bool {
    use windows::Win32::{Foundation::FreeLibrary, System::LibraryLoader::LoadLibraryW};
    // SAFETY: the library is loaded only to see that it can be, and freed at once.
    unsafe {
        match LoadLibraryW(windows::core::w!("dxcompiler.dll")) {
            Ok(module) => {
                let _ = FreeLibrary(module);
                true
            }
            Err(_) => false,
        }
    }
}

#[cfg(not(windows))]
fn dxc_found() -> bool {
    false
}

/// A native error, with the way out when WGSL failed to compile only because a shader model was
/// forced without a DXC.
pub(crate) fn explain(message: String) -> String {
    if FORCED_SHADER_MODEL.load(Ordering::Acquire)
        && message.contains("unrecognized compiler target")
    {
        format!(
            "WGSL cannot be compiled at run time here: this app forces a shader model for WebGPU \
             without a DirectX shader compiler. Ship the shader precompiled in a shader set, or \
             put dxcompiler.dll beside the executable.\n{message}"
        )
    } else {
        message
    }
}

pub async fn request_adapter(options: AdapterOptions) -> Result<Option<Adapter>, String> {
    let host = host_slot().read().unwrap().clone();
    if let Some(host) = host {
        let adapter = host.request_adapter(options).await?;
        return Ok(adapter
            .filter(|a| meets_webgpu_core(&a.raw.limits(), &a.raw.get_downlevel_capabilities())));
    }
    // No work is done at JS-global installation time. Windows deliberately
    // selects D3D12, the backend that can eventually share GPUI's device;
    // D3D11 is not a wgpu backend.
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends =
        standalone_slot()
            .read()
            .unwrap()
            .unwrap_or(if cfg!(target_os = "windows") {
                wgpu::Backends::DX12
            } else {
                wgpu::Backends::PRIMARY
            });
    descriptor.flags |= wgpu::InstanceFlags::AUTOMATIC_TIMESTAMP_NORMALIZATION;
    configure_dx12(&mut descriptor);
    let instance = wgpu::Instance::new(descriptor);
    match instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: options.power_preference,
            force_fallback_adapter: options.force_fallback_adapter,
            compatible_surface: None,
            ..Default::default()
        })
        .await
    {
        Ok(raw) if meets_webgpu_core(&raw.limits(), &raw.get_downlevel_capabilities()) => {
            Ok(Some(Adapter {
                raw: Arc::new(raw),
                shared: None,
            }))
        }
        // The WebGPU result for an unavailable matching adapter is null.
        _ => Ok(None),
    }
}

/// Like browsers in core mode, an adapter that cannot grant a default
/// `requestDevice()` is not offered at all.
fn meets_webgpu_core(limits: &wgpu::Limits, downlevel: &wgpu::DownlevelCapabilities) -> bool {
    downlevel.is_webgpu_compliant() && wgpu::Limits::default().check_limits(limits)
}

/// Physical capabilities a shared client may lack: redjs validates every JS
/// path to them against the client's own features and limits.
pub const VIRTUALIZED_FEATURES: wgpu::Features = wgpu::Features::TIMESTAMP_QUERY
    .union(wgpu::Features::IMMEDIATES)
    .union(wgpu::Features::EXTERNAL_TEXTURE);

/// Native features redjs uses for an embedder's shader sets, never named to JS.
pub const HOST_FEATURES: wgpu::Features =
    wgpu::Features::PASSTHROUGH_SHADERS.union(wgpu::Features::PIPELINE_CACHE);

/// Capabilities the renderer can share with default JS clients. Hosts creating a shared device
/// should request these, on an instance with
/// `InstanceFlags::AUTOMATIC_TIMESTAMP_NORMALIZATION`.
pub fn shareable_capabilities(adapter: &wgpu::Adapter) -> (wgpu::Features, wgpu::Limits) {
    let features = adapter.features() & (VIRTUALIZED_FEATURES | HOST_FEATURES);
    let mut limits = wgpu::Limits::default();
    if features.contains(wgpu::Features::IMMEDIATES) {
        limits.max_immediate_size = adapter.limits().max_immediate_size;
    }
    (features, limits)
}

impl Adapter {
    pub fn features(&self) -> wgpu::Features {
        // WebGPU resolves timestamps in nanoseconds; an unnormalized device period cannot honour
        // that. A forced shader model leaves an instance of redjs's own unnormalized, whatever
        // the period of its devices.
        let unnormalized = match &self.shared {
            Some(c) => c.queue.get_timestamp_period() != 1.0,
            None => {
                FORCED_SHADER_MODEL.load(Ordering::Acquire)
                    && self.raw.get_info().backend == wgpu::Backend::Dx12
            }
        };
        if unnormalized {
            self.raw.features()
                - wgpu::Features::TIMESTAMP_QUERY
                - wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS
                - wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES
        } else {
            self.raw.features()
        }
    }

    pub fn limits(&self) -> wgpu::Limits {
        self.raw.limits()
    }

    pub async fn request_device(
        &self,
        features: wgpu::Features,
        limits: wgpu::Limits,
    ) -> Result<Arc<Context>, String> {
        self.request(features, limits, true).await
    }

    /// Never the shared context: a device of its own on this adapter, with its own queue, errors
    /// and loss, still following the shared context's loss.
    pub async fn request_own_device(
        &self,
        features: wgpu::Features,
        limits: wgpu::Limits,
    ) -> Result<Arc<Context>, String> {
        self.request(features, limits, false).await
    }

    async fn request(
        &self,
        features: wgpu::Features,
        limits: wgpu::Limits,
        share: bool,
    ) -> Result<Arc<Context>, String> {
        let available_features = self.features();
        if !available_features.contains(features) {
            return Err(format!(
                "Unsupported requiredFeatures: {:?}",
                features - available_features
            ));
        }
        let available_limits = self.limits();
        if !limits.check_limits(&available_limits) {
            let mut failures = Vec::new();
            limits.check_limits_with_fail_fn(
                &available_limits,
                false,
                |name, requested, allowed| {
                    failures.push(format!(
                        "{name}: requested {requested}, available {allowed}"
                    ));
                },
            );
            return Err(format!(
                "Unsupported requiredLimits: {}",
                failures.join(", ")
            ));
        }
        let mut native_features =
            features | (available_features & (wgpu::Features::EXTERNAL_TEXTURE | HOST_FEATURES));
        if limits.max_immediate_size > 0 {
            native_features |= wgpu::Features::IMMEDIATES;
        }
        if let Some(context) = &self.shared {
            if context.adapter.as_ref() != self.raw.as_ref() {
                return Err("Shared GPU context belongs to a different adapter".into());
            }
            if let Some(loss) = context.loss() {
                return Err(format!("Shared GPU device is lost: {}", loss.message));
            }
        }
        if let Some(context) = self.shared.as_ref().filter(|_| share) {
            let physical = context.device.limits();
            let comparable = wgpu::Limits {
                max_immediate_size: physical.max_immediate_size,
                ..limits.clone()
            };
            // A different feature set or limit gets its own wgpu validation
            // domain. This also gates WGSL extensions on the requesting device.
            let enabled = context.device.features();
            let optional = VIRTUALIZED_FEATURES | HOST_FEATURES;
            if enabled.contains(native_features - HOST_FEATURES)
                && optional.contains(enabled - native_features)
                && comparable == physical
                && limits.max_immediate_size <= physical.max_immediate_size
            {
                context.prepare_pipeline_cache();
                return Ok(context.clone());
            }
        }
        let (device, queue) = self
            .raw
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("redjs WebGPU"),
                required_features: native_features,
                required_limits: limits,
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                // Ray query and mesh shaders are behind wgpu's experimental opt-in; only a device
                // that asked for one of them gets it.
                experimental_features: if native_features
                    .intersects(wgpu::Features::all_experimental_mask())
                {
                    unsafe { wgpu::ExperimentalFeatures::enabled() }
                } else {
                    wgpu::ExperimentalFeatures::disabled()
                },
                ..Default::default()
            })
            .await
            .map_err(|e| e.to_string())?;
        let mut context = Context::from_shared(self.raw.clone(), Arc::new(device), Arc::new(queue));
        if let Some(parent) = &self.shared {
            context.pipeline_cache.keep = Some(parent.clone());
        }
        context.parent = self.shared.clone();
        context.prepare_pipeline_cache();
        let context = Arc::new(context);
        // This is our standalone device: there is no embedder callback to
        // replace. Shared-device hosts forward their own callback instead.
        let (loss, watchers) = (context.loss.clone(), context.watchers.clone());
        context
            .device
            .set_device_lost_callback(move |reason, message| {
                let reason = if reason == wgpu::DeviceLostReason::Destroyed {
                    "destroyed"
                } else {
                    "unknown"
                };
                if record_loss(&loss, reason, message) {
                    wake_watchers(&watchers);
                }
            });
        Ok(context)
    }
}

impl Context {
    /// Captures an operation's native errors in short-lived, thread-local scopes.
    /// It cannot steal GPUI's errors or another JS client's scope. The native
    /// wgpu-core backend's pop futures are already-ready (no GPU queue wait).
    pub fn checked<T>(&self, operation: impl FnOnce() -> T) -> (T, Vec<GpuError>) {
        let internal = self.device.push_error_scope(wgpu::ErrorFilter::Internal);
        let oom = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let validation = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let result = operation();
        let errors = [
            pollster::block_on(validation.pop()),
            pollster::block_on(oom.pop()),
            pollster::block_on(internal.pop()),
        ]
        .into_iter()
        .flatten()
        .map(|error| GpuError {
            kind: match &error {
                wgpu::Error::Validation { .. } => "validation",
                wgpu::Error::OutOfMemory { .. } => "out-of-memory",
                wgpu::Error::Internal { .. } => "internal",
            },
            message: explain(error.to_string()),
        })
        .collect();
        (result, errors)
    }
}

/// Runs `operation` inside this thread's own error scopes and returns the
/// first error it raised, instead of recording it on a client.
pub fn scoped<T>(device: &wgpu::Device, operation: impl FnOnce() -> T) -> (T, Option<wgpu::Error>) {
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = operation();
    let error = [
        pollster::block_on(validation.pop()),
        pollster::block_on(oom.pop()),
        pollster::block_on(internal.pop()),
    ]
    .into_iter()
    .flatten()
    .next();
    (result, error)
}

/// One step of waiting for `device`'s callbacks: a pause, growing from none to 1 ms, then a
/// non-blocking poll. Never a timed `PollType::Wait`: wgpu-core panics when such a wait times
/// out and another thread's poll meanwhile retires every submission in flight.
pub(crate) fn pump(
    device: &wgpu::Device,
    pause: &mut std::time::Duration,
) -> Result<wgpu::PollStatus, wgpu::PollError> {
    std::thread::sleep(*pause);
    *pause = (*pause * 2).clamp(
        std::time::Duration::from_micros(50),
        std::time::Duration::from_millis(1),
    );
    device.poll(wgpu::PollType::Poll)
}

#[derive(Clone, Debug)]
pub struct GpuError {
    /// WebGPU filter spelling: validation / out-of-memory / internal.
    pub kind: &'static str,
    pub message: String,
}

/// A resource a device's `destroy()` releases besides buffers and textures.
pub(crate) trait Destroy: Send + Sync {
    fn destroy(&self);
}

#[derive(Default)]
struct Resources {
    buffers: Vec<Weak<wgpu::Buffer>>,
    textures: Vec<Weak<wgpu::Texture>>,
    others: Vec<Weak<dyn Destroy>>,
}

/// One logical JavaScript GPUDevice. Resource brands use this id even when
/// two clients share an identical physical device.
pub struct Client {
    pub context: Arc<Context>,
    pub id: u64,
    pub features: wgpu::Features,
    pub limits: wgpu::Limits,
    pub destroyed: AtomicBool,
    resources: Mutex<Resources>,
    pub(crate) video_blits:
        Mutex<std::collections::HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>>,
    errors: Mutex<Vec<GpuError>>,
    // A window's pump runs every frame anyway; waking it per error would only cost frames.
    wake_worker: OnceLock<ContextId>,
}

#[cfg(test)]
thread_local! {
    pub(super) static CHECKED_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

impl Client {
    pub fn new(context: Arc<Context>) -> Arc<Self> {
        let features = context.device.features();
        let limits = context.device.limits();
        Self::new_with_capabilities(context, features, limits)
    }

    pub fn new_with_capabilities(
        context: Arc<Context>,
        features: wgpu::Features,
        limits: wgpu::Limits,
    ) -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            context,
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            features,
            limits,
            destroyed: AtomicBool::new(false),
            resources: Mutex::new(Resources::default()),
            video_blits: Mutex::default(),
            errors: Mutex::new(Vec::new()),
            wake_worker: OnceLock::new(),
        })
    }

    /// The client belongs to worker `id`: an error recorded outside a JS call wakes its loop.
    pub(crate) fn wake_worker_on_error(&self, id: ContextId) {
        let _ = self.wake_worker.set(id);
    }

    pub fn check(&self) -> Result<(), String> {
        if self.destroyed.load(Ordering::Acquire) {
            return Err("GPUDevice has been destroyed".into());
        }
        if let Some(loss) = self.context.loss() {
            return Err(format!("GPUDevice is lost: {}", loss.message));
        }
        Ok(())
    }

    pub fn track_buffer(&self, buffer: &Arc<wgpu::Buffer>) {
        let mut resources = self.resources.lock().unwrap();
        if self.destroyed.load(Ordering::Acquire) {
            drop(resources);
            buffer.destroy();
        } else {
            resources.buffers.retain(|b| b.strong_count() != 0);
            resources.buffers.push(Arc::downgrade(buffer));
        }
    }

    pub fn track_texture(&self, texture: &Arc<wgpu::Texture>) {
        let mut resources = self.resources.lock().unwrap();
        if self.destroyed.load(Ordering::Acquire) {
            drop(resources);
            texture.destroy();
        } else {
            resources.textures.retain(|t| t.strong_count() != 0);
            resources.textures.push(Arc::downgrade(texture));
        }
    }

    pub(crate) fn track_destroyable(&self, resource: Arc<dyn Destroy>) {
        let mut resources = self.resources.lock().unwrap();
        if self.destroyed.load(Ordering::Acquire) {
            drop(resources);
            resource.destroy();
        } else {
            resources.others.retain(|r| r.strong_count() != 0);
            resources.others.push(Arc::downgrade(&resource));
        }
    }

    /// Transfers an expired canvas buffer to a host presentation owner. Its JS
    /// wrapper is already invalid; physical destruction now follows that owner.
    pub(super) fn release_presented_texture(&self, texture: &Arc<wgpu::Texture>) -> bool {
        let mut resources = self.resources.lock().unwrap();
        if self.destroyed.load(Ordering::Acquire) {
            return false;
        }
        resources.textures.retain(|weak| {
            weak.upgrade()
                .is_some_and(|raw| !Arc::ptr_eq(&raw, texture))
        });
        true
    }

    /// Explicit logical destruction. Never calls wgpu::Device::destroy.
    pub fn destroy(&self) {
        let resources = {
            let mut resources = self.resources.lock().unwrap();
            if self.destroyed.swap(true, Ordering::AcqRel) {
                return;
            }
            std::mem::take(&mut *resources)
        };
        for buffer in resources.buffers.into_iter().filter_map(|b| b.upgrade()) {
            buffer.destroy();
        }
        for texture in resources.textures.into_iter().filter_map(|t| t.upgrade()) {
            texture.destroy();
        }
        for other in resources.others.into_iter().filter_map(|r| r.upgrade()) {
            other.destroy();
        }
    }

    pub fn record_error(&self, kind: &'static str, message: impl Into<String>) {
        let first = {
            let mut errors = self.errors.lock().unwrap();
            errors.push(GpuError {
                kind,
                message: message.into(),
            });
            errors.len() == 1
        };
        if let Some(&id) = self.wake_worker.get().filter(|_| first) {
            redjs::web::wake(id);
        }
    }

    pub fn has_errors(&self) -> bool {
        !self.errors.lock().unwrap().is_empty()
    }

    pub fn take_errors(&self) -> Vec<GpuError> {
        std::mem::take(&mut *self.errors.lock().unwrap())
    }

    /// Runs `operation` and records its native errors on this client.
    /// Logical JS error scopes are managed by the binding above this layer.
    pub fn checked<T>(&self, operation: impl FnOnce() -> T) -> T {
        #[cfg(test)]
        CHECKED_CALLS.set(CHECKED_CALLS.get() + 1);
        let (result, errors) = self.context.checked(operation);
        for e in errors {
            self.record_error(e.kind, e.message);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_adapter_is_offered() {
        let downlevel = wgpu::DownlevelCapabilities::default();
        assert!(meets_webgpu_core(&wgpu::Limits::default(), &downlevel));
        let mut limits = wgpu::Limits::default();
        limits.max_texture_dimension_2d = 16384;
        limits.max_immediate_size = 128;
        assert!(meets_webgpu_core(&limits, &downlevel));
    }

    #[test]
    fn adapter_below_core_limits_is_hidden() {
        let limits = wgpu::Limits {
            max_color_attachments: 3,
            ..Default::default()
        };
        assert!(!meets_webgpu_core(
            &limits,
            &wgpu::DownlevelCapabilities::default()
        ));
    }

    #[test]
    fn downlevel_adapter_is_hidden() {
        let downlevel = wgpu::DownlevelCapabilities {
            flags: wgpu::DownlevelFlags::compliant() - wgpu::DownlevelFlags::COMPUTE_SHADERS,
            ..Default::default()
        };
        assert!(!meets_webgpu_core(&wgpu::Limits::default(), &downlevel));
    }
}
