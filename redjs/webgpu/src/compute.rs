//! Native shader, binding, command and compute interfaces.
use super::*;
use std::num::NonZeroU64;
use std::sync::mpsc;
use std::time::Duration;

/// Which module a pipeline of an entry point runs: the entry point, and the pipeline facts a module
/// built for it depends on, as an opaque string (empty for none).
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct ModuleKey {
    pub entry: String,
    pub facts: String,
}

/// A GPUShaderModule. A shader set makes a passthrough module per blob on first use, and its WGSL
/// module only when a pipeline runs from the WGSL.
#[derive(Clone)]
pub(super) struct Shader {
    wgsl: Arc<OnceLock<wgpu::ShaderModule>>,
    label: Arc<str>,
    features: wgpu::Features,
    pub source: Arc<str>,
    pub entries: Arc<Mutex<HashMap<ModuleKey, wgpu::ShaderModule>>>,
    pub from_set: bool,
    pub set: Option<Arc<passthrough::SetBlobs>>,
}

impl Shader {
    pub fn new(raw: wgpu::ShaderModule, source: Arc<str>) -> Self {
        Self {
            wgsl: Arc::new(OnceLock::from(raw)),
            label: Arc::from(""),
            features: wgpu::Features::empty(),
            source,
            entries: Arc::default(),
            from_set: false,
            set: None,
        }
    }

    /// A shader set's module, whose WGSL `wgpu` sees only once a pipeline needs it.
    pub fn deferred(
        label: &str,
        source: Arc<str>,
        features: wgpu::Features,
        set: Option<Arc<passthrough::SetBlobs>>,
    ) -> Self {
        Self {
            wgsl: Arc::default(),
            label: Arc::from(label),
            features,
            source,
            entries: Arc::default(),
            from_set: true,
            set,
        }
    }

    pub fn created(&self) -> Option<wgpu::ShaderModule> {
        self.wgsl.get().cloned()
    }

    pub fn wgsl(&self, device: &wgpu::Device) -> wgpu::ShaderModule {
        self.wgsl
            .get_or_init(|| {
                device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(&self.label),
                    source: wgpu::ShaderSource::Wgsl(wgsl::for_device(&self.source, self.features)),
                })
            })
            .clone()
    }
}

/// A GPUBindGroupLayout, with its entries when it was described from JS or a shader set.
#[derive(Clone)]
pub(super) struct GroupLayout {
    pub raw: wgpu::BindGroupLayout,
    pub entries: Option<Arc<[wgpu::BindGroupLayoutEntry]>>,
}

impl GroupLayout {
    pub fn described(raw: wgpu::BindGroupLayout, entries: &[wgpu::BindGroupLayoutEntry]) -> Self {
        let mut entries = entries.to_vec();
        entries.sort_by_key(|e| e.binding);
        Self {
            raw,
            entries: Some(entries.into()),
        }
    }

    pub fn derived(raw: wgpu::BindGroupLayout) -> Self {
        Self { raw, entries: None }
    }
}

/// A GPUPipelineLayout, and what it is made of when every group of it is known.
#[derive(Clone)]
pub(super) struct PipelineLayout {
    pub raw: wgpu::PipelineLayout,
    pub shape: Option<Arc<passthrough::LayoutShape>>,
}

/// Retains resource ownership while native wgpu handles are stored in commands.
pub(super) struct Encoder {
    pub raw: Option<wgpu::CommandEncoder>,
    /// What was recorded since a pipeline that was not ready; everything after it waits too.
    pub later: deferred::Later,
    pub active: bool,
    pub resources: Vec<Resource>,
}

pub(super) struct CommandBuffer {
    pub raw: Option<deferred::Commands>,
    pub resources: Vec<Resource>,
}

#[derive(Clone)]
pub(super) struct BindGroup {
    pub raw: wgpu::BindGroup,
    pub _resources: Arc<Vec<Resource>>,
}

pub(super) fn retain_encoder(encoder: &Arc<Mutex<Encoder>>, resources: &[Resource]) {
    let mut encoder = encoder.lock().unwrap();
    if encoder.raw.is_some() {
        encoder.resources.extend_from_slice(resources);
    }
}

pub(super) type ComputePass = deferred::Pass<wgpu::ComputePass<'static>>;

/// Throws unless the encoder takes commands.
pub(super) unsafe fn recordable(g: *mut c_void, encoder: &Arc<Mutex<Encoder>>) -> Result<(), ()> {
    let taken = {
        let e = encoder.lock().unwrap();
        e.active || e.raw.is_none()
    };
    if taken {
        return invalid(g, "GPUCommandEncoder is finished or has an active pass");
    }
    Ok(())
}

pub(super) unsafe fn with_encoder(
    g: *mut c_void,
    c: &Arc<Client>,
    encoder: &Arc<Mutex<Encoder>>,
    f: impl FnOnce(&mut wgpu::CommandEncoder) + Send + 'static,
) -> Result<(), ()> {
    recordable(g, encoder)?;
    {
        let mut e = encoder.lock().unwrap();
        if !e.later.is_empty() {
            e.later.push(Box::new(f));
            return Ok(());
        }
    }
    with_encoder_now(g, c, encoder, f)
}

/// For a command that borrows what it records: whatever the encoder kept is encoded before it.
pub(super) unsafe fn with_encoder_now(
    g: *mut c_void,
    c: &Arc<Client>,
    encoder: &Arc<Mutex<Encoder>>,
    f: impl FnOnce(&mut wgpu::CommandEncoder),
) -> Result<(), ()> {
    recordable(g, encoder)?;
    checked(g, c, || {
        let mut e = encoder.lock().unwrap();
        let mut later = std::mem::take(&mut e.later);
        let raw = e.raw.as_mut().unwrap();
        later.encode(raw);
        f(raw)
    });
    Ok(())
}

pub(super) fn retain_pass(pass: &Arc<Mutex<ComputePass>>, resources: &[Resource]) {
    let owner = pass.lock().unwrap().owner.clone();
    retain_encoder(&owner, resources);
}

pub(super) unsafe fn with_pass(
    g: *mut c_void,
    c: &Arc<Client>,
    pass: &Arc<Mutex<ComputePass>>,
    f: impl FnOnce(&mut wgpu::ComputePass<'static>) + Send + 'static,
) -> Result<(), ()> {
    if !checked(g, c, || pass.lock().unwrap().record(f)) {
        return invalid(g, "GPUComputePassEncoder has ended");
    }
    Ok(())
}

pub(super) unsafe fn parse_pipeline_layout(
    g: *mut c_void,
    descriptor: u64,
    c: &Arc<Client>,
) -> Result<Option<PipelineLayout>, ()> {
    let layout = field(g, descriptor, "layout")?;
    if glue::rjs_kind(g, layout.v) == 5 {
        if text(g, layout.v, "")? == "auto" {
            return Ok(None);
        }
        invalid(g, "GPUPipelineLayout must be a layout or 'auto'")?;
    }
    let h = owned(g, layout.v, Kind::PipelineLayout, c)?;
    let Resource::PipelineLayout(layout) = h.resource else {
        unreachable!()
    };
    Ok(Some(layout))
}

/// The Uint32Array overload indexes elements, not its byte backing store.
/// Convert all arguments before locking the pass: getters may reenter JS.
pub(super) unsafe fn dynamic_offsets(
    g: *mut c_void,
    cf: *mut c_void,
    startarg: u32,
) -> Result<Vec<u32>, ()> {
    let value = cf_arg(cf, startarg);
    if value == UNDEF {
        return Ok(Vec::new());
    }
    let values = seq(g, value)?;
    let mut offsets = Vec::with_capacity(values.len());
    for value in values {
        offsets.push(uint(g, value.v, 0)?);
    }
    if cf_argc(cf) > startarg + 1 {
        let mut info = redjs::ffi::RjsTaInfo::default();
        if glue::rjs_typedarray_info(g, value, &mut info) != 0
            || info.kind != 7
            || info.detached != 0
        {
            invalid(g, "Dynamic offset range overload requires a Uint32Array")?;
        }
        let start = num(g, cf_arg(cf, startarg + 1), 0)?;
        let length = num(
            g,
            cf_arg(cf, startarg + 2),
            offsets.len() as u64 - start.min(offsets.len() as u64),
        )?;
        let Some(end) = start.checked_add(length) else {
            invalid(g, "Dynamic offset range exceeds the array")?;
            unreachable!()
        };
        if end > offsets.len() as u64 {
            invalid(g, "Dynamic offset range exceeds the array")?;
        }
        offsets = offsets[start as usize..end as usize].to_vec();
    }
    Ok(offsets)
}

pub(super) unsafe fn stage_constants(g: *mut c_void, stage: u64) -> Result<Vec<(String, f64)>, ()> {
    let constants = field(g, stage, "constants")?;
    if constants.v == UNDEF {
        return Ok(Vec::new());
    }
    let mut keys = UNDEF;
    if glue::rjs_own_keys(g, constants.v, &mut keys) != 0 {
        glue::rjs_throw(g, keys);
        return Err(());
    }
    let keys = Val::new(g, keys);
    let mut out = Vec::new();
    for key in seq(g, keys.v)? {
        let key = text(g, key.v, "")?;
        let value = field(g, constants.v, &key)?;
        let number = to_number(g, value.v)?;
        if !number.is_finite() {
            invalid(g, "Pipeline constants must be finite numbers")?;
        }
        out.push((key, number));
    }
    Ok(out)
}

#[redjs::host_fn]
unsafe fn create_shader(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        let descriptor = Val::new(g, cf_arg(cf, 0));
        let source = field(g, descriptor.v, "code")?;
        if source.v == UNDEF {
            invalid(g, "GPUShaderModuleDescriptor.code is required")?;
        }
        let source: Arc<str> = Arc::from(text(g, source.v, "")?);
        let label = text(g, field(g, descriptor.v, "label")?.v, "")?;
        let raw = checked(g, &c, || {
            c.context
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(&label),
                    source: wgpu::ShaderSource::Wgsl(wgsl::for_device(&source, c.features)),
                })
        });
        Ok(wrap_labeled(
            g,
            Kind::Shader,
            Some(c),
            Resource::Shader(Shader::new(raw, source)),
            &label,
        ))
    })
}

fn utf16_location(source: &str, location: wgpu::SourceLocation) -> (u64, u64, u64, u64) {
    // Slang/WGSL diagnostics from wgpu use UTF-8 byte spans; WebGPU reports
    // UTF-16 code units. Clamp malformed driver spans without slicing a codepoint.
    let boundary = |offset: usize| {
        let mut n = offset.min(source.len());
        while !source.is_char_boundary(n) {
            n -= 1;
        }
        n
    };
    let start = boundary(location.offset as usize);
    let end = boundary((location.offset as usize).saturating_add(location.length as usize));
    let prefix = &source[..start];
    let line_start = prefix.rfind('\n').map_or(0, |p| p + 1);
    (
        1 + prefix.bytes().filter(|&b| b == b'\n').count() as u64,
        1 + source[line_start..start].encode_utf16().count() as u64,
        prefix.encode_utf16().count() as u64,
        source[start..end.max(start)].encode_utf16().count() as u64,
    )
}

unsafe fn compilation_info(g: *mut c_void, info: wgpu::CompilationInfo, source: &str) -> u64 {
    let messages = Val::new(g, new_array(g));
    for (index, message) in info.messages.into_iter().enumerate() {
        let object = Val::new(g, new_object(g, UNDEF));
        define(
            g,
            object.v,
            "message",
            js_string(g, &message.message),
            1 | 2,
        );
        let kind = match message.message_type {
            wgpu::CompilationMessageType::Error => "error",
            wgpu::CompilationMessageType::Warning => "warning",
            wgpu::CompilationMessageType::Info => "info",
        };
        define(g, object.v, "type", js_string(g, kind), 1 | 2);
        let (line, column, offset, length) = message
            .location
            .map_or((0, 0, 0, 0), |l| utf16_location(source, l));
        for (key, value) in [
            ("lineNum", line),
            ("linePos", column),
            ("offset", offset),
            ("length", length),
        ] {
            define(g, object.v, key, enc_f64(value as f64), 1 | 2);
        }
        set_i(g, messages.v, index as u32, object.v);
    }
    let object = Val::new(g, new_object(g, UNDEF));
    define(g, object.v, "messages", messages.v, 1 | 2);
    object.v
}

#[redjs::host_fn]
unsafe fn get_compilation_info(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Shader)?;
        let Resource::Shader(shader) = &h.resource else {
            unreachable!()
        };
        let source = shader.source.clone();
        let raw = match shader.created() {
            Some(raw) => raw,
            None => {
                let c = client(g, &h)?;
                checked(g, &c, || shader.wgsl(&c.context.device))
            }
        };
        Ok(async_op(
            g,
            vec![cf_this(cf)],
            async move { Ok(raw.get_compilation_info().await) },
            move |g, info| compilation_info(g, info, &source),
        ))
    })
}

unsafe fn view_dimension(g: *mut c_void, value: u64) -> Result<wgpu::TextureViewDimension, ()> {
    Ok(match text(g, value, "2d")?.as_str() {
        "1d" => wgpu::TextureViewDimension::D1,
        "2d" => wgpu::TextureViewDimension::D2,
        "2d-array" => wgpu::TextureViewDimension::D2Array,
        "cube" => wgpu::TextureViewDimension::Cube,
        "cube-array" => wgpu::TextureViewDimension::CubeArray,
        "3d" => wgpu::TextureViewDimension::D3,
        _ => {
            invalid(g, "Invalid GPUTextureViewDimension")?;
            unreachable!()
        }
    })
}

pub(super) unsafe fn required(g: *mut c_void, object: u64, name: &str) -> Result<Val, ()> {
    let value = field(g, object, name)?;
    if value.v == UNDEF {
        invalid(
            g,
            &format!("Required WebGPU descriptor field '{name}' is missing"),
        )?;
    }
    Ok(value)
}

unsafe fn binding_type(g: *mut c_void, entry: u64, c: &Client) -> Result<wgpu::BindingType, ()> {
    let buffer = field(g, entry, "buffer")?;
    let sampler = field(g, entry, "sampler")?;
    let texture = field(g, entry, "texture")?;
    let storage = field(g, entry, "storageTexture")?;
    let external = field(g, entry, "externalTexture")?;
    let structure = field(g, entry, "accelerationStructure")?;
    let count = [
        buffer.v,
        sampler.v,
        texture.v,
        storage.v,
        external.v,
        structure.v,
    ]
    .into_iter()
    .filter(|&v| v != UNDEF)
    .count();
    if count != 1 {
        invalid(
            g,
            "Bind group layout entry requires exactly one supported resource layout",
        )?;
    }
    if external.v != UNDEF {
        return Ok(wgpu::BindingType::ExternalTexture);
    }
    if structure.v != UNDEF {
        ray::require(g, c)?;
        return Ok(wgpu::BindingType::AccelerationStructure {
            vertex_return: false,
        });
    }
    if buffer.v != UNDEF {
        let ty = match text(g, field(g, buffer.v, "type")?.v, "uniform")?.as_str() {
            "uniform" => wgpu::BufferBindingType::Uniform,
            "storage" => wgpu::BufferBindingType::Storage { read_only: false },
            "read-only-storage" => wgpu::BufferBindingType::Storage { read_only: true },
            _ => {
                invalid(g, "Invalid GPUBufferBindingType")?;
                unreachable!()
            }
        };
        let size = num(g, field(g, buffer.v, "minBindingSize")?.v, 0)?;
        return Ok(wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: boolean(g, field(g, buffer.v, "hasDynamicOffset")?.v),
            min_binding_size: NonZeroU64::new(size),
        });
    }
    if sampler.v != UNDEF {
        let ty = match text(g, field(g, sampler.v, "type")?.v, "filtering")?.as_str() {
            "filtering" => wgpu::SamplerBindingType::Filtering,
            "non-filtering" => wgpu::SamplerBindingType::NonFiltering,
            "comparison" => wgpu::SamplerBindingType::Comparison,
            _ => {
                invalid(g, "Invalid GPUSamplerBindingType")?;
                unreachable!()
            }
        };
        return Ok(wgpu::BindingType::Sampler(ty));
    }
    if texture.v != UNDEF {
        let sample_type = match text(g, field(g, texture.v, "sampleType")?.v, "float")?.as_str() {
            "float" => wgpu::TextureSampleType::Float { filterable: true },
            "unfilterable-float" => wgpu::TextureSampleType::Float { filterable: false },
            "depth" => wgpu::TextureSampleType::Depth,
            "sint" => wgpu::TextureSampleType::Sint,
            "uint" => wgpu::TextureSampleType::Uint,
            _ => {
                invalid(g, "Invalid GPUTextureSampleType")?;
                unreachable!()
            }
        };
        return Ok(wgpu::BindingType::Texture {
            sample_type,
            view_dimension: view_dimension(g, field(g, texture.v, "viewDimension")?.v)?,
            multisampled: boolean(g, field(g, texture.v, "multisampled")?.v),
        });
    }
    let access = match text(g, field(g, storage.v, "access")?.v, "write-only")?.as_str() {
        "write-only" => wgpu::StorageTextureAccess::WriteOnly,
        "read-only" => wgpu::StorageTextureAccess::ReadOnly,
        "read-write" => wgpu::StorageTextureAccess::ReadWrite,
        "atomic" if c.features.contains(wgpu::Features::TEXTURE_ATOMIC) => {
            wgpu::StorageTextureAccess::Atomic
        }
        _ => {
            invalid(g, "Invalid GPUStorageTextureAccess")?;
            unreachable!()
        }
    };
    let format = texture::parse_format(g, field(g, storage.v, "format")?.v, c)?;
    Ok(wgpu::BindingType::StorageTexture {
        access,
        format,
        view_dimension: view_dimension(g, field(g, storage.v, "viewDimension")?.v)?,
    })
}

#[redjs::host_fn]
unsafe fn create_bind_group_layout(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        let descriptor = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, descriptor.v, "label")?.v, "")?;
        let mut entries = Vec::new();
        for entry in seq(g, required(g, descriptor.v, "entries")?.v)? {
            let binding = uint(g, required(g, entry.v, "binding")?.v, 0)?;
            let bits = uint(g, required(g, entry.v, "visibility")?.v, 0)?;
            if bits & !7 != 0 {
                invalid(
                    g,
                    "GPUShaderStage only accepts VERTEX, FRAGMENT and COMPUTE",
                )?;
            }
            let Some(visibility) =
                wgpu::wgt::ShaderStagesWebGPU::from_bits(bits).map(wgpu::ShaderStages::from)
            else {
                invalid(g, "Invalid GPUShaderStage flags")?;
                unreachable!()
            };
            let ty = binding_type(g, entry.v, &c)?;
            let count = field(g, entry.v, "count")?;
            let count = if count.v == UNDEF {
                None
            } else {
                use wgpu::Features as F;
                let (needed, name) = match ty {
                    wgpu::BindingType::Texture { .. } | wgpu::BindingType::Sampler(_) => {
                        (F::TEXTURE_BINDING_ARRAY, "'wgpu-texture-binding-array'")
                    }
                    wgpu::BindingType::StorageTexture { .. } => (
                        F::TEXTURE_BINDING_ARRAY | F::STORAGE_RESOURCE_BINDING_ARRAY,
                        "'wgpu-texture-binding-array' and 'wgpu-storage-resource-binding-array'",
                    ),
                    wgpu::BindingType::AccelerationStructure { .. } => (
                        F::ACCELERATION_STRUCTURE_BINDING_ARRAY,
                        "'wgpu-acceleration-structure-binding-array'",
                    ),
                    _ => {
                        invalid(
                            g,
                            "count is only for textures, samplers, storage textures and acceleration structures",
                        )?;
                        unreachable!()
                    }
                };
                if !c.features.contains(needed) {
                    invalid(g, &format!("count here needs {name}"))?;
                }
                let Some(count) = std::num::NonZeroU32::new(uint(g, count.v, 0)?) else {
                    invalid(g, "GPUBindGroupLayoutEntry.count must be positive")?;
                    unreachable!()
                };
                Some(count)
            };
            entries.push(wgpu::BindGroupLayoutEntry {
                binding,
                visibility,
                ty,
                count,
            });
        }
        let raw = checked(g, &c, || {
            c.context
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some(&label),
                    entries: &entries,
                })
        });
        Ok(wrap_labeled(
            g,
            Kind::BindGroupLayout,
            Some(c),
            Resource::BindGroupLayout(GroupLayout::described(raw, &entries)),
            &label,
        ))
    })
}

#[redjs::host_fn]
unsafe fn create_pipeline_layout(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        let descriptor = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, descriptor.v, "label")?.v, "")?;
        let mut layouts: Vec<Option<GroupLayout>> = Vec::new();
        for value in seq(g, required(g, descriptor.v, "bindGroupLayouts")?.v)? {
            if value.v == NULL {
                layouts.push(None);
                continue;
            }
            let h = owned(g, value.v, Kind::BindGroupLayout, &c)?;
            let Resource::BindGroupLayout(layout) = h.resource else {
                unreachable!()
            };
            layouts.push(Some(layout));
        }
        let mut immediate_size = uint(g, field(g, descriptor.v, "immediateSize")?.v, 0)?;
        if immediate_size % 4 != 0 || immediate_size > c.limits.max_immediate_size {
            validation(
                g,
                &c,
                "immediateSize must be a multiple of 4 within maxImmediateSize",
            );
            immediate_size = 0;
        }
        let refs: Vec<_> = layouts.iter().map(|l| l.as_ref().map(|l| &l.raw)).collect();
        let raw = checked(g, &c, || {
            c.context
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some(&label),
                    bind_group_layouts: &refs,
                    immediate_size,
                })
        });
        let shape = passthrough::LayoutShape::of(&layouts, immediate_size);
        Ok(wrap_labeled(
            g,
            Kind::PipelineLayout,
            Some(c),
            Resource::PipelineLayout(PipelineLayout { raw, shape }),
            &label,
        ))
    })
}

pub(super) enum Binding {
    External(Arc<video::Imported>),
    Buffer(Arc<buffer::Buffer>, u64, Option<NonZeroU64>),
    Texture(texture::TextureView),
    Sampler(wgpu::Sampler),
    Textures(Vec<texture::TextureView>),
    Samplers(Vec<wgpu::Sampler>),
    Tlas(Arc<ray::Tlas>),
    Tlases(Vec<Arc<ray::Tlas>>),
}
impl Binding {
    fn retain(&self, out: &mut Vec<Resource>) {
        match self {
            Self::External(t) => out.push(Resource::ExternalTexture(t.clone())),
            Self::Buffer(buffer, _, _) => out.push(Resource::Buffer(buffer.clone())),
            Self::Texture(view) => out.push(Resource::TextureView(view.clone())),
            Self::Sampler(sampler) => out.push(Resource::Sampler(sampler.clone())),
            Self::Textures(views) => out.extend(views.iter().cloned().map(Resource::TextureView)),
            Self::Samplers(samplers) => out.extend(samplers.iter().cloned().map(Resource::Sampler)),
            Self::Tlas(t) => out.push(Resource::Tlas(t.clone())),
            Self::Tlases(list) => out.extend(list.iter().cloned().map(Resource::Tlas)),
        }
    }
    fn tlases(&self) -> &[Arc<ray::Tlas>] {
        match self {
            Self::Tlas(t) => std::slice::from_ref(t),
            Self::Tlases(list) => list,
            _ => &[],
        }
    }
}

/// The native references an entry's resource borrows, arrays included.
enum Refs<'a> {
    One(wgpu::BindingResource<'a>),
    Views(Vec<&'a wgpu::TextureView>),
    Samplers(Vec<&'a wgpu::Sampler>),
    Tlases(&'a [&'a wgpu::Tlas]),
}
impl<'a> Refs<'a> {
    fn of(binding: &'a Binding, tlases: &'a [&'a wgpu::Tlas]) -> Self {
        match binding {
            Binding::External(t) => Self::One(wgpu::BindingResource::ExternalTexture(&t.raw)),
            Binding::Buffer(b, offset, size) => {
                Self::One(wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &b.raw,
                    offset: *offset,
                    size: *size,
                }))
            }
            Binding::Texture(v) => Self::One(wgpu::BindingResource::TextureView(&v.raw)),
            Binding::Sampler(s) => Self::One(wgpu::BindingResource::Sampler(s)),
            Binding::Textures(views) => Self::Views(views.iter().map(|v| &v.raw).collect()),
            Binding::Samplers(samplers) => Self::Samplers(samplers.iter().collect()),
            Binding::Tlas(_) => Self::One(wgpu::BindingResource::AccelerationStructure(tlases[0])),
            Binding::Tlases(_) => Self::Tlases(tlases),
        }
    }
    fn resource(&self) -> wgpu::BindingResource<'_> {
        match self {
            Self::One(r) => r.clone(),
            Self::Views(views) => wgpu::BindingResource::TextureViewArray(views),
            Self::Samplers(samplers) => wgpu::BindingResource::SamplerArray(samplers),
            Self::Tlases(tlases) => wgpu::BindingResource::AccelerationStructureArray(tlases),
        }
    }
}

/// Creates a bind group of `values`, retaining every resource it binds.
pub(super) unsafe fn bind_group(
    g: *mut c_void,
    c: &Arc<Client>,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    values: &[(u32, Binding)],
) -> BindGroup {
    let mut tlases: Vec<&Arc<ray::Tlas>> = Vec::new();
    for t in values.iter().flat_map(|(_, b)| b.tlases()) {
        if !tlases.iter().any(|x| Arc::ptr_eq(x, t)) {
            tlases.push(t);
        }
    }
    let guards: Vec<_> = tlases.iter().map(|t| t.raw.lock().unwrap()).collect();
    if guards.iter().any(|t| t.is_none()) {
        drop(guards);
        validation(g, c, "createBindGroup with a destroyed GPUTlas");
        let (raw, _) = backend::scoped(&c.context.device, || {
            c.context
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(label),
                    layout,
                    entries: &[],
                })
        });
        return BindGroup {
            raw,
            _resources: Arc::new(Vec::new()),
        };
    }
    let raw_tlas = |t: &Arc<ray::Tlas>| {
        let i = tlases.iter().position(|x| Arc::ptr_eq(x, t)).unwrap();
        guards[i].as_ref().unwrap()
    };
    let tlas_refs: Vec<Vec<&wgpu::Tlas>> = values
        .iter()
        .map(|(_, b)| b.tlases().iter().map(raw_tlas).collect())
        .collect();
    let refs: Vec<_> = values
        .iter()
        .zip(&tlas_refs)
        .map(|((_, b), t)| Refs::of(b, t))
        .collect();
    let entries: Vec<_> = values
        .iter()
        .zip(&refs)
        .map(|((binding, _), r)| wgpu::BindGroupEntry {
            binding: *binding,
            resource: r.resource(),
        })
        .collect();
    let raw = checked(g, c, || {
        c.context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout,
                entries: &entries,
            })
    });
    let mut resources = Vec::new();
    for (_, b) in values {
        b.retain(&mut resources);
    }
    BindGroup {
        raw,
        _resources: Arc::new(resources),
    }
}

/// A host object usable as a bind group resource, or `None` for anything else.
unsafe fn resource_object(
    g: *mut c_void,
    value: u64,
    c: &Arc<Client>,
) -> Result<Option<Binding>, ()> {
    // Check host brands without invoking user-visible getters or relying on
    // instanceof (whose prototype is writable by application code).
    let hosts: Vec<_> = {
        let s = states().lock().unwrap();
        let c = s[&(g as usize)].classes.as_ref().unwrap();
        // A worker has no GPUExternalTexture class.
        [
            Kind::TextureView,
            Kind::Sampler,
            Kind::ExternalTexture,
            Kind::Tlas,
        ]
        .iter()
        .filter_map(|k| c.hosts.get(k).map(|&h| h as capi::JSClassRef))
        .collect()
    };
    let resource = hosts
        .into_iter()
        .find_map(|host| host_data::<Handle>(g, host, value).cloned());
    let Some(h) = resource else {
        return Ok(None);
    };
    if h.client.as_ref().map(|x| x.id) != Some(c.id) {
        invalid(g, "Bind group resource belongs to a different device")?;
    }
    Ok(Some(match h.resource {
        Resource::ExternalTexture(t) => Binding::External(t),
        Resource::TextureView(v) => Binding::Texture(v),
        Resource::Sampler(s) => Binding::Sampler(s),
        Resource::Tlas(t) => Binding::Tlas(t),
        _ => {
            invalid(g, "Unsupported bind group resource interface")?;
            unreachable!()
        }
    }))
}

/// A sequence of texture views or samplers bound to one binding array entry.
unsafe fn binding_array(g: *mut c_void, value: u64, c: &Arc<Client>) -> Result<Binding, ()> {
    if !c.features.intersects(BINDING_ARRAYS) {
        invalid(g, "An array of resources requires a binding array feature")?;
    }
    let mut views = Vec::new();
    let mut samplers = Vec::new();
    let mut tlases = Vec::new();
    let most = c
        .limits
        .max_binding_array_elements_per_shader_stage
        .max(c.limits.max_binding_array_sampler_elements_per_shader_stage)
        .max(65536);
    for item in seq_up_to(g, value, most)? {
        let one_kind = |n: usize| views.len() + samplers.len() + tlases.len() == n;
        match resource_object(g, item.v, c)? {
            Some(Binding::Texture(v)) if one_kind(views.len()) => views.push(v),
            Some(Binding::Sampler(s)) if one_kind(samplers.len()) => samplers.push(s),
            Some(Binding::Tlas(t)) if one_kind(tlases.len()) => tlases.push(t),
            _ => {
                invalid(
                    g,
                    "A binding array holds texture views, samplers or TLASes, one kind only",
                )?;
            }
        }
    }
    Ok(if !views.is_empty() {
        Binding::Textures(views)
    } else if !samplers.is_empty() {
        Binding::Samplers(samplers)
    } else if !tlases.is_empty() {
        Binding::Tlases(tlases)
    } else {
        invalid(g, "A binding array needs at least one resource")?;
        unreachable!()
    })
}

pub(super) unsafe fn binding(g: *mut c_void, value: u64, c: &Arc<Client>) -> Result<Binding, ()> {
    if let Some(b) = resource_object(g, value, c)? {
        return Ok(b);
    }
    if is_cell(value) && texture::is_sequence(g, value)? {
        return binding_array(g, value, c);
    }
    let b = field(g, value, "buffer")?;
    let h = owned(g, b.v, Kind::Buffer, c)?;
    let Resource::Buffer(buffer) = h.resource else {
        unreachable!()
    };
    let offset = num(g, field(g, value, "offset")?.v, 0)?;
    let size_value = field(g, value, "size")?;
    let size = if size_value.v == UNDEF {
        None
    } else {
        let number = num(g, size_value.v, 0)?;
        let Some(size) = NonZeroU64::new(number) else {
            invalid(g, "GPUBufferBinding.size must be positive")?;
            unreachable!()
        };
        Some(size)
    };
    Ok(Binding::Buffer(buffer, offset, size))
}

#[redjs::host_fn]
unsafe fn create_bind_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        let descriptor = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, descriptor.v, "label")?.v, "")?;
        let layout = required(g, descriptor.v, "layout")?;
        let h = owned(g, layout.v, Kind::BindGroupLayout, &c)?;
        let Resource::BindGroupLayout(GroupLayout { raw: layout, .. }) = h.resource else {
            unreachable!()
        };
        let mut values = Vec::new();
        for value in seq(g, required(g, descriptor.v, "entries")?.v)? {
            let index = uint(g, required(g, value.v, "binding")?.v, 0)?;
            let res = required(g, value.v, "resource")?;
            values.push((index, binding(g, res.v, &c)?));
        }
        let group = bind_group(g, &c, &label, &layout, &values);
        Ok(wrap_labeled(
            g,
            Kind::BindGroup,
            Some(c),
            Resource::BindGroup(group),
            &label,
        ))
    })
}

struct ComputeSpec {
    label: String,
    layout: Option<PipelineLayout>,
    shader: Shader,
    entry: Option<String>,
    constants: Vec<(String, f64)>,
    plan: Option<passthrough::Plan>,
}
impl ComputeSpec {
    fn build(
        &self,
        context: &backend::Context,
        blob: Option<&passthrough::Module>,
    ) -> wgpu::ComputePipeline {
        let device = &context.device;
        let constants: Vec<_> = self
            .constants
            .iter()
            .map(|(n, v)| (n.as_str(), *v))
            .collect();
        let wgsl;
        let (module, entry) = match blob {
            Some(b) => (&b.module, Some(b.function.as_str())),
            None => {
                wgsl = self.shader.wgsl(device);
                (&wgsl, self.entry.as_deref())
            }
        };
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(&self.label),
            layout: self.layout.as_ref().map(|l| &l.raw),
            module,
            entry_point: entry,
            compilation_options: wgpu::PipelineCompilationOptions {
                constants: &constants,
                zero_initialize_workgroup_memory: true,
            },
            cache: context.pipeline_cache().map(|c| &c.cache),
        })
    }

    fn make(
        mut self,
        context: &backend::Context,
    ) -> (wgpu::ComputePipeline, Option<passthrough::Fallback>) {
        let plan = self.plan.take();
        passthrough::make(
            &context.device,
            plan,
            passthrough::any_set(&[&self.shader]),
            |m| self.build(context, m.first()),
            || self.build(context, None),
        )
    }
}

/// After a pipeline was made, valid, with the device's pipeline cache.
pub(super) fn cached(context: &backend::Context) {
    if let Some(cache) = context.pipeline_cache() {
        cache.made();
    }
}

unsafe fn compute_spec(g: *mut c_void, cf: *mut c_void) -> Result<(Arc<Client>, ComputeSpec), ()> {
    let h = this(g, cf, Kind::Device)?;
    let c = client(g, &h)?;
    let descriptor = Val::new(g, cf_arg(cf, 0));
    let label = text(g, field(g, descriptor.v, "label")?.v, "")?;
    let layout = parse_pipeline_layout(g, descriptor.v, &c)?;
    let stage = required(g, descriptor.v, "compute")?;
    let module = field(g, stage.v, "module")?;
    let h = owned(g, module.v, Kind::Shader, &c)?;
    let Resource::Shader(shader) = h.resource else {
        unreachable!()
    };
    let entry_value = field(g, stage.v, "entryPoint")?;
    let entry = if entry_value.v == UNDEF {
        None
    } else {
        Some(text(g, entry_value.v, "")?)
    };
    let constants = stage_constants(g, stage.v)?;
    let plan = passthrough::compute_plan(
        &c,
        layout.as_ref(),
        passthrough::StageRef {
            shader: &shader,
            entry: entry.as_deref(),
            constants: !constants.is_empty(),
        },
    );
    Ok((
        c,
        ComputeSpec {
            label,
            layout,
            shader,
            entry,
            constants,
            plan,
        },
    ))
}

#[redjs::host_fn]
unsafe fn create_compute_pipeline(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, spec) = compute_spec(g, cf)?;
        let label = spec.label.clone();
        let raw = deferred::pipeline(g, &c, move |context| spec.make(context));
        Ok(wrap_labeled(
            g,
            Kind::ComputePipeline,
            Some(c),
            Resource::ComputePipeline(raw),
            &label,
        ))
    })
}

#[redjs::host_fn]
unsafe fn create_compute_pipeline_async(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let Ok((c, spec)) = compute_spec(g, cf) else {
            return Ok(rejected_from_exception(g));
        };
        let label = spec.label.clone();
        Ok(pipeline_async(
            g,
            cf,
            c,
            label,
            move |context| spec.make(context),
            |raw| {
                (
                    Kind::ComputePipeline,
                    Resource::ComputePipeline(deferred::Pipeline::ready(raw)),
                )
            },
        ))
    })
}

/// `build` returns the pipeline and its blob fallback, settled once the pipeline
/// settles without an error.
pub(super) unsafe fn pipeline_async<T: Send + 'static>(
    g: *mut c_void,
    cf: *mut c_void,
    c: Arc<Client>,
    label: String,
    build: impl FnOnce(&backend::Context) -> (T, Option<passthrough::Fallback>) + Send + 'static,
    resource: fn(T) -> (Kind, Resource),
) -> u64 {
    let context = c.context.clone();
    async_settle(
        g,
        vec![cf_this(cf)],
        async move { Ok(backend::scoped(&context.device, || build(&context))) },
        move |g, ((value, fallback), error)| match error {
            Some(error) => {
                let reason = match error {
                    wgpu::Error::Validation { .. } => "validation",
                    _ => "internal",
                };
                Err(pipeline_error(
                    g,
                    reason,
                    &backend::explain(error.to_string()),
                ))
            }
            None => {
                passthrough::settle(fallback);
                cached(&c.context);
                let (kind, resource) = resource(value);
                Ok(wrap_labeled(g, kind, Some(c), resource, &label))
            }
        },
    )
}

#[redjs::host_fn]
unsafe fn compute_bind_group_layout(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::ComputePipeline)?;
        let c = client(g, &h)?;
        let Resource::ComputePipeline(pipeline) = h.resource else {
            unreachable!()
        };
        let index = uint(g, cf_arg(cf, 0), 0)?;
        let layout = checked(g, &c, || pipeline.get().get_bind_group_layout(index));
        Ok(wrap(
            g,
            Kind::BindGroupLayout,
            Some(c),
            Resource::BindGroupLayout(GroupLayout::derived(layout)),
        ))
    })
}

#[redjs::host_fn]
unsafe fn create_encoder(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        let descriptor = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, descriptor.v, "label")?.v, "")?;
        let raw = checked(g, &c, || {
            c.context
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some(&label),
                })
        });
        Ok(wrap_labeled(
            g,
            Kind::Encoder,
            Some(c),
            Resource::Encoder(Arc::new(Mutex::new(Encoder {
                raw: Some(raw),
                later: Default::default(),
                active: false,
                resources: Vec::new(),
            }))),
            &label,
        ))
    })
}

unsafe fn encoder_this(
    g: *mut c_void,
    cf: *mut c_void,
) -> Result<(Arc<Client>, Arc<Mutex<Encoder>>), ()> {
    let h = this(g, cf, Kind::Encoder)?;
    let c = client(g, &h)?;
    let Resource::Encoder(encoder) = h.resource else {
        unreachable!()
    };
    Ok((c, encoder))
}

#[redjs::host_fn]
unsafe fn encoder_push_debug_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, encoder) = encoder_this(g, cf)?;
        let label = text(g, cf_arg(cf, 0), "undefined")?;
        with_encoder(g, &c, &encoder, move |e| e.push_debug_group(&label))?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn encoder_pop_debug_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, encoder) = encoder_this(g, cf)?;
        with_encoder(g, &c, &encoder, move |e| e.pop_debug_group())?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn encoder_insert_debug_marker(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, encoder) = encoder_this(g, cf)?;
        let label = text(g, cf_arg(cf, 0), "undefined")?;
        with_encoder(g, &c, &encoder, move |e| e.insert_debug_marker(&label))?;
        Ok(UNDEF)
    })
}

pub(super) unsafe fn immediates(
    g: *mut c_void,
    cf: *mut c_void,
    c: &Arc<Client>,
) -> Result<Option<(u32, Vec<u8>)>, ()> {
    let offset = uint(g, cf_arg(cf, 0), 0)?;
    let data = Val::new(g, cf_arg(cf, 1));
    let start = num(g, cf_arg(cf, 2), 0)?;
    let size = if cf_arg(cf, 3) == UNDEF {
        None
    } else {
        Some(num(g, cf_arg(cf, 3), 0)?)
    };
    let bytes = buffer::copy_source(g, data.v, start, size)?;
    if offset % 4 != 0
        || bytes.len() % 4 != 0
        || offset as u64 + bytes.len() as u64 > c.limits.max_immediate_size as u64
    {
        validation(
            g,
            c,
            "setImmediates needs a 4-byte aligned range within maxImmediateSize",
        );
        return Ok(None);
    }
    Ok((!bytes.is_empty()).then_some((offset, bytes)))
}

#[redjs::host_fn]
unsafe fn begin_compute_pass(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(owner) = h.resource else {
            unreachable!()
        };
        let descriptor = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, descriptor.v, "label")?.v, "")?;
        let timestamps = query::timestamp_writes(g, descriptor.v, &c)?;
        if let Some(t) = &timestamps {
            retain_encoder(&owner, &[Resource::QuerySet(t.set.clone())]);
        }
        let name = label.clone();
        let pass = ComputePass::begin(g, &c, owner, move |encoder| {
            encoder
                .begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some(&name),
                    timestamp_writes: timestamps.as_ref().map(|t| {
                        wgpu::ComputePassTimestampWrites {
                            query_set: &t.set.raw,
                            beginning_of_pass_write_index: t.beginning,
                            end_of_pass_write_index: t.end,
                        }
                    }),
                })
                .forget_lifetime()
        })?;
        Ok(wrap_labeled(
            g,
            Kind::ComputePass,
            Some(c),
            Resource::ComputePass(Arc::new(Mutex::new(pass))),
            &label,
        ))
    })
}

#[redjs::host_fn]
unsafe fn copy_buffer(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(encoder) = h.resource else {
            unreachable!()
        };
        let source = owned(g, cf_arg(cf, 0), Kind::Buffer, &c)?;
        let source_offset = num(g, cf_arg(cf, 1), 0)?;
        let destination = owned(g, cf_arg(cf, 2), Kind::Buffer, &c)?;
        let destination_offset = num(g, cf_arg(cf, 3), 0)?;
        let size = num(g, cf_arg(cf, 4), 0)?;
        let Resource::Buffer(source) = source.resource else {
            unreachable!()
        };
        let Resource::Buffer(destination) = destination.resource else {
            unreachable!()
        };
        retain_encoder(
            &encoder,
            &[
                Resource::Buffer(source.clone()),
                Resource::Buffer(destination.clone()),
            ],
        );
        with_encoder(g, &c, &encoder, move |e| {
            e.copy_buffer_to_buffer(
                &source.raw,
                source_offset,
                &destination.raw,
                destination_offset,
                size,
            )
        })?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn clear_buffer(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(encoder) = h.resource else {
            unreachable!()
        };
        let buffer = owned(g, cf_arg(cf, 0), Kind::Buffer, &c)?;
        let Resource::Buffer(buffer) = buffer.resource else {
            unreachable!()
        };
        let offset = num(g, cf_arg(cf, 1), 0)?;
        let size = if cf_arg(cf, 2) == UNDEF {
            None
        } else {
            Some(num(g, cf_arg(cf, 2), 0)?)
        };
        retain_encoder(&encoder, &[Resource::Buffer(buffer.clone())]);
        with_encoder(g, &c, &encoder, move |e| {
            e.clear_buffer(&buffer.raw, offset, size)
        })?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn finish(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(encoder) = h.resource else {
            unreachable!()
        };
        // The descriptor only contains a label; still run conversion before
        // consuming the encoder, so an accessor exception leaves it usable.
        let descriptor = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, descriptor.v, "label")?.v, "")?;
        let (raw, later, resources) = {
            let mut e = encoder.lock().unwrap();
            if e.active || e.raw.is_none() {
                drop(e);
                invalid(
                    g,
                    "GPUCommandEncoder cannot finish while a pass is active or after finish",
                )?;
                unreachable!()
            }
            (
                e.raw.take().unwrap(),
                std::mem::take(&mut e.later),
                std::mem::take(&mut e.resources),
            )
        };
        // An error of the commands belongs to the error scopes open here, not to those at submit.
        let wait = later.is_empty() || in_error_scope(g, &c);
        let mut raw = deferred::Commands::Kept(raw, later);
        if wait {
            raw = deferred::Commands::Encoded(checked(g, &c, || raw.encode()));
        }
        Ok(wrap_labeled(
            g,
            Kind::CommandBuffer,
            Some(c),
            Resource::CommandBuffer(Arc::new(Mutex::new(CommandBuffer {
                raw: Some(raw),
                resources,
            }))),
            &label,
        ))
    })
}

#[redjs::host_fn]
unsafe fn pass_set_pipeline(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::ComputePass)?;
        let c = client(g, &h)?;
        let Resource::ComputePass(pass) = h.resource else {
            unreachable!()
        };
        let h = owned(g, cf_arg(cf, 0), Kind::ComputePipeline, &c)?;
        let Resource::ComputePipeline(pipeline) = h.resource else {
            unreachable!()
        };
        if !pipeline.is_ready() {
            pass.lock().unwrap().defer();
        }
        with_pass(g, &c, &pass, move |p| p.set_pipeline(pipeline.get()))?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn pass_set_bind_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::ComputePass)?;
        let c = client(g, &h)?;
        let Resource::ComputePass(pass) = h.resource else {
            unreachable!()
        };
        let index = uint(g, cf_arg(cf, 0), 0)?;
        let group = if cf_arg(cf, 1) == NULL {
            None
        } else {
            let h = owned(g, cf_arg(cf, 1), Kind::BindGroup, &c)?;
            let Resource::BindGroup(raw) = h.resource else {
                unreachable!()
            };
            Some(raw)
        };
        let offsets = dynamic_offsets(g, cf, 2)?;
        if let Some(group) = &group {
            let owner = pass.lock().unwrap().owner.clone();
            retain_encoder(&owner, &[Resource::BindGroup(group.clone())]);
        }
        with_pass(g, &c, &pass, move |p| {
            p.set_bind_group(index, group.as_ref().map(|group| &group.raw), &offsets)
        })?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn dispatch(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::ComputePass)?;
        let c = client(g, &h)?;
        let Resource::ComputePass(pass) = h.resource else {
            unreachable!()
        };
        let x = uint(g, cf_arg(cf, 0), 0)?;
        if x > c.limits.max_compute_workgroups_per_dimension {
            validation(g, &c, "dispatchWorkgroups exceeds the logical device limit");
            return Ok(UNDEF);
        }
        let y = uint(g, cf_arg(cf, 1), 1)?;
        let z = uint(g, cf_arg(cf, 2), 1)?;
        if y > c.limits.max_compute_workgroups_per_dimension
            || z > c.limits.max_compute_workgroups_per_dimension
        {
            validation(g, &c, "dispatchWorkgroups exceeds the logical device limit");
            return Ok(UNDEF);
        }
        with_pass(g, &c, &pass, move |p| p.dispatch_workgroups(x, y, z))?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn dispatch_indirect(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::ComputePass)?;
        let c = client(g, &h)?;
        let Resource::ComputePass(pass) = h.resource else {
            unreachable!()
        };
        let h = owned(g, cf_arg(cf, 0), Kind::Buffer, &c)?;
        let Resource::Buffer(buffer) = h.resource else {
            unreachable!()
        };
        let offset = num(g, cf_arg(cf, 1), 0)?;
        let owner = pass.lock().unwrap().owner.clone();
        retain_encoder(&owner, &[Resource::Buffer(buffer.clone())]);
        with_pass(g, &c, &pass, move |p| {
            p.dispatch_workgroups_indirect(&buffer.raw, offset)
        })?;
        Ok(UNDEF)
    })
}

unsafe fn compute_pass_this(
    g: *mut c_void,
    cf: *mut c_void,
) -> Result<(Arc<Client>, Arc<Mutex<ComputePass>>), ()> {
    let h = this(g, cf, Kind::ComputePass)?;
    let c = client(g, &h)?;
    let Resource::ComputePass(pass) = h.resource else {
        unreachable!()
    };
    Ok((c, pass))
}

#[redjs::host_fn]
unsafe fn pass_set_immediates(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = compute_pass_this(g, cf)?;
        if let Some((offset, bytes)) = immediates(g, cf, &c)? {
            with_pass(g, &c, &pass, move |p| p.set_immediates(offset, &bytes))?;
        }
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn pass_push_debug_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = compute_pass_this(g, cf)?;
        let label = text(g, cf_arg(cf, 0), "undefined")?;
        with_pass(g, &c, &pass, move |p| p.push_debug_group(&label))?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn pass_pop_debug_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = compute_pass_this(g, cf)?;
        with_pass(g, &c, &pass, move |p| p.pop_debug_group())?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn pass_insert_debug_marker(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = compute_pass_this(g, cf)?;
        let label = text(g, cf_arg(cf, 0), "undefined")?;
        with_pass(g, &c, &pass, move |p| p.insert_debug_marker(&label))?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn end(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::ComputePass)?;
        let c = client(g, &h)?;
        let Resource::ComputePass(pass) = h.resource else {
            unreachable!()
        };
        if !pass.lock().unwrap().end() {
            invalid(g, "GPUComputePassEncoder has already ended")?;
        }
        route_errors(g, c.id, c.take_errors());
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn submit(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Queue)?;
        let c = client(g, &h)?;
        let mut commands = Vec::new();
        for value in seq(g, cf_arg(cf, 0))? {
            let h = owned(g, value.v, Kind::CommandBuffer, &c)?;
            let Resource::CommandBuffer(raw) = h.resource else {
                unreachable!()
            };
            // Validate the whole input before consuming any one buffer. A
            // duplicate must not partially submit or consume other entries.
            if commands.iter().any(|other| Arc::ptr_eq(other, &raw))
                || raw.lock().unwrap().raw.is_none()
            {
                validation(g, &c, "A command buffer was submitted twice");
                return Ok(UNDEF);
            }
            commands.push(raw);
        }
        if let Err(e) = c.check() {
            return Ok(redjs::webapi::domexception::throw(
                g,
                "InvalidStateError",
                &e,
            ));
        }
        // Iteration/getters above may reenter submit() or destroy resources.
        // Revalidate the complete batch after all JavaScript has finished.
        if commands.iter().any(|command| {
            let command = command.lock().unwrap();
            command.raw.is_none() || !command.resources.iter().all(resource_alive)
        }) {
            validation(
                g,
                &c,
                "Command buffer was consumed or references a destroyed resource",
            );
            return Ok(UNDEF);
        }
        let mut native_commands = Vec::with_capacity(commands.len());
        let mut resources = Vec::new();
        for command in commands {
            let mut command = command.lock().unwrap();
            native_commands.push(command.raw.take().unwrap());
            resources.append(&mut command.resources);
        }
        checked(g, &c, || {
            c.context
                .queue
                .submit(native_commands.into_iter().map(deferred::Commands::encode))
        });
        // The queue now retains the native resources for work in flight. There
        // is no remaining JS command object capable of exposing these owners.
        drop(resources);
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn on_submitted_work_done(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Queue)?;
        let c = client(g, &h)?;
        let (tx, rx) = mpsc::sync_channel(1);
        checked(g, &c, || {
            c.context.queue.on_submitted_work_done(move || {
                let _ = tx.send(());
            })
        });
        let context = c.context.clone();
        Ok(async_op(
            g,
            vec![cf_this(cf)],
            async move {
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                let mut pause = Duration::ZERO;
                loop {
                    match rx.try_recv() {
                        Ok(()) => return Ok(()),
                        Err(mpsc::TryRecvError::Disconnected) => {
                            return Err("The work-done callback was lost".into())
                        }
                        Err(mpsc::TryRecvError::Empty) => {}
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err("Waiting for submitted work timed out".into());
                    }
                    backend::pump(&context.device, &mut pause).map_err(|e| e.to_string())?;
                }
            },
            |_g, ()| UNDEF,
        ))
    })
}

pub(super) unsafe fn install(g: *mut c_void) {
    class(
        g,
        Kind::Shader,
        "GPUShaderModule",
        &[("getCompilationInfo", 0, get_compilation_info)],
        &[],
    );
    class(g, Kind::BindGroupLayout, "GPUBindGroupLayout", &[], &[]);
    class(g, Kind::PipelineLayout, "GPUPipelineLayout", &[], &[]);
    class(g, Kind::BindGroup, "GPUBindGroup", &[], &[]);
    class(
        g,
        Kind::ComputePipeline,
        "GPUComputePipeline",
        &[("getBindGroupLayout", 1, compute_bind_group_layout)],
        &[],
    );
    class(g, Kind::CommandBuffer, "GPUCommandBuffer", &[], &[]);
    class(
        g,
        Kind::Encoder,
        "GPUCommandEncoder",
        &[
            ("beginComputePass", 0, begin_compute_pass),
            ("copyBufferToBuffer", 5, copy_buffer),
            ("clearBuffer", 1, clear_buffer),
            ("finish", 0, finish),
            ("pushDebugGroup", 1, encoder_push_debug_group),
            ("popDebugGroup", 0, encoder_pop_debug_group),
            ("insertDebugMarker", 1, encoder_insert_debug_marker),
        ],
        &[],
    );
    class(
        g,
        Kind::ComputePass,
        "GPUComputePassEncoder",
        &[
            ("setPipeline", 1, pass_set_pipeline),
            ("setBindGroup", 2, pass_set_bind_group),
            ("setImmediates", 2, pass_set_immediates),
            ("dispatchWorkgroups", 1, dispatch),
            ("dispatchWorkgroupsIndirect", 2, dispatch_indirect),
            ("pushDebugGroup", 1, pass_push_debug_group),
            ("popDebugGroup", 0, pass_pop_debug_group),
            ("insertDebugMarker", 1, pass_insert_debug_marker),
            ("end", 0, end),
        ],
        &[],
    );
    for (name, arity, function) in [
        ("createShaderModule", 1, create_shader as HostFn),
        ("createBindGroupLayout", 1, create_bind_group_layout),
        ("createPipelineLayout", 1, create_pipeline_layout),
        ("createBindGroup", 1, create_bind_group),
        ("createComputePipeline", 1, create_compute_pipeline),
        (
            "createComputePipelineAsync",
            1,
            create_compute_pipeline_async,
        ),
        ("createCommandEncoder", 0, create_encoder),
    ] {
        method(g, Kind::Device, name, arity, function);
    }
    method(g, Kind::Queue, "submit", 1, submit);
    method(
        g,
        Kind::Queue,
        "onSubmittedWorkDone",
        0,
        on_submitted_work_done,
    );
    constants(
        g,
        "GPUShaderStage",
        &[("VERTEX", 1), ("FRAGMENT", 2), ("COMPUTE", 4)],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utf8_diagnostic_spans_become_utf16() {
        let source = "// 🦀\n//é\ninvalid";
        let offset = source.find("invalid").unwrap();
        let mapped = utf16_location(
            source,
            wgpu::SourceLocation {
                line_number: 99,
                line_position: 99,
                offset: offset as u32,
                length: 7,
            },
        );
        assert_eq!(
            mapped,
            (3, 1, source[..offset].encode_utf16().count() as u64, 7)
        );
        // A driver span in the middle of a UTF-8 sequence must not panic.
        let mapped = utf16_location(
            "🦀x",
            wgpu::SourceLocation {
                line_number: 1,
                line_position: 2,
                offset: 1,
                length: 3,
            },
        );
        assert_eq!(mapped, (1, 1, 0, 2));
    }
}
