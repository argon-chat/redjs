//! Pipelines of shader sets made from their blobs: which pipelines may be, the stage checks that
//! wgpu-core skips for a passthrough module, and the retry from WGSL when the device refuses a blob.
//!
//! A pipeline either runs every stage from blobs or every stage from WGSL. Anything the checks
//! here cannot vouch for goes the WGSL way, where wgpu validates it and raises the same errors a
//! WGSL module would.
use super::shader_set::{
    log, Backend, BlobHeader, BlobKey, Blobs, EntryInterface, Fact, Io, Stage, BINDING_SCHEME,
    BLOB_PIPELINES, FALLBACKS, NAGA_VERSION, WGSL_PIPELINES,
};
use super::*;
use std::borrow::Cow;
use std::collections::HashSet;

/// A pipeline layout as a blob depends on it: each group's entries by binding, a null group
/// empty, and the immediate size.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LayoutShape {
    groups: Vec<Arc<[wgpu::BindGroupLayoutEntry]>>,
    immediate_size: u32,
}

impl LayoutShape {
    /// `None` when a group came from a pipeline's derived layout, whose entries are not known.
    pub fn of(groups: &[Option<compute::GroupLayout>], immediate_size: u32) -> Option<Arc<Self>> {
        let groups = groups
            .iter()
            .map(|g| match g {
                None => Some(Arc::from(Vec::new())),
                Some(g) => g.entries.clone(),
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Arc::new(Self {
            groups,
            immediate_size,
        }))
    }
}

/// A set's blobs on one device.
pub(super) struct SetBlobs {
    label: String,
    blobs: Blobs,
    layout: Arc<LayoutShape>,
    fit: OnceLock<Result<Fit, String>>,
    /// The blob combinations the device refused: their pipelines go straight to WGSL.
    refused: Mutex<HashSet<String>>,
    /// The blob files the device made no module of: every pipeline with one goes to WGSL.
    refused_files: Mutex<HashSet<String>>,
}

impl SetBlobs {
    /// `None` when there are no blobs, or they follow another naga or other binding maps than
    /// this wgpu's; the set then runs from its WGSL.
    pub fn new(label: &str, blobs: Blobs, layout: Arc<LayoutShape>) -> Option<Self> {
        if blobs.blobs.is_empty() {
            return None;
        }
        let header = &blobs.header;
        if header.naga != NAGA_VERSION || header.binding_scheme != BINDING_SCHEME {
            log(
                "warn",
                &format!(
                    "window.gpu shader {label} runs from its WGSL: its blobs were translated by naga {} with \
                     binding scheme {}, and this host runs naga {NAGA_VERSION} with binding scheme \
                     {BINDING_SCHEME}; rebuild the app with the sk of this host's release to use them",
                    header.naga, header.binding_scheme
                ),
            );
            return None;
        }
        // A blob reads past a buffer bound smaller than its struct: wgpu checks bound sizes against
        // the shader only for WGSL, so a blob needs the layout to give every minimum.
        let sizeless = layout.groups.iter().flat_map(|g| g.iter()).any(|e| {
            matches!(
                e.ty,
                wgpu::BindingType::Buffer {
                    min_binding_size: None,
                    ..
                }
            )
        });
        if sizeless {
            log(
                "debug",
                &format!("window.gpu shader {label} runs from its WGSL: a buffer of its layout has no minimum size"),
            );
            return None;
        }
        Some(Self {
            label: label.to_string(),
            blobs,
            layout,
            fit: OnceLock::new(),
            refused: Mutex::default(),
            refused_files: Mutex::default(),
        })
    }

    fn backend(&self, c: &Client) -> Result<Fit, String> {
        self.fit
            .get_or_init(|| fit(&self.blobs, &c.context, c.features))
            .clone()
    }

    fn shader_model(&self, b: &shader_set::Blob) -> Option<(u8, u8)> {
        blob_shader_model(&self.blobs.header, b)
    }

    /// The shader models of the set's DXIL blobs that the device runs, highest first.
    fn shader_models(&self, fit: Fit) -> Vec<(u8, u8)> {
        let mut models: Vec<_> = self
            .blobs
            .blobs
            .iter()
            .filter(|b| b.backend == Backend::Dxil)
            .filter_map(|b| self.shader_model(b))
            .filter(|m| fit.shader_model.is_some_and(|device| *m <= device))
            .collect();
        models.sort_unstable_by(|a, b| b.cmp(a));
        models.dedup();
        models
    }

    /// The entry point a stage names, or the set's only one of that stage when it names none.
    fn entry(&self, name: Option<&str>, stage: Stage) -> Option<&EntryInterface> {
        let mut of_stage = self.blobs.entry_points.iter().filter(|e| e.stage == stage);
        match name {
            Some(name) => of_stage.find(|e| e.name == name),
            None => {
                let first = of_stage.next()?;
                of_stage.next().is_none().then_some(first)
            }
        }
    }

    /// The blob of `entry` built for exactly this pipeline's facts, and for DX12 at `shader_model`.
    /// A DX12 vertex stage's is keyed by the locations the fragment stage reads, the set wgpu-hal
    /// trims its HLSL to.
    fn blob(
        &self,
        backend: Backend,
        entry: &str,
        facts: &Facts,
        shader_model: Option<(u8, u8)>,
    ) -> Option<usize> {
        self.blobs.blobs.iter().position(|b| {
            b.backend == backend
                && b.entry_point == entry
                && key_matches(&b.key, facts)
                && (backend != Backend::Dxil || self.shader_model(b) == shader_model)
        })
    }
}

/// The backend a set's blobs run on for a client, and the device's shader model on DX12.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fit {
    pub backend: Backend,
    pub shader_model: Option<(u8, u8)>,
}

fn blob_shader_model(header: &BlobHeader, b: &shader_set::Blob) -> Option<(u8, u8)> {
    b.shader_model.or_else(|| {
        let (_, facts) = header.facts.iter().find(|(b, _)| *b == Backend::Dxil)?;
        match fact(facts, "shader-model") {
            Some(Fact::Text(v)) => shader_model(v),
            _ => None,
        }
    })
}

/// Whether a client can run the set's blobs, and on which backend: the physical device must take
/// passthrough modules, and the client must have asked for what the blobs may use.
fn fit(blobs: &Blobs, context: &backend::Context, features: wgpu::Features) -> Result<Fit, String> {
    let header = &blobs.header;
    if !context
        .device
        .features()
        .contains(wgpu::Features::PASSTHROUGH_SHADERS)
    {
        return Err("the device was created without PASSTHROUGH_SHADERS".into());
    }
    let backend = match context.adapter.get_info().backend {
        wgpu::Backend::Vulkan => Backend::Spirv,
        wgpu::Backend::Dx12 => Backend::Dxil,
        wgpu::Backend::Metal => Backend::Metallib,
        other => return Err(format!("the {other:?} backend runs no blobs")),
    };
    let Some((_, facts)) = header.facts.iter().find(|(b, _)| *b == backend) else {
        return Err(format!("the set has no {} blobs", backend.name()));
    };
    let downlevel = context.adapter.get_downlevel_capabilities().flags;
    for name in &header.capabilities {
        if !capability_fits(name, features, downlevel) {
            return Err(format!("the device lacks the naga capability {name}"));
        }
    }
    let mut shader_model = None;
    match backend {
        Backend::Spirv => spirv_fits(facts, features, downlevel)?,
        Backend::Dxil => {
            let models: Vec<_> = blobs
                .blobs
                .iter()
                .filter(|b| b.backend == Backend::Dxil)
                .map(|b| blob_shader_model(header, b))
                .collect();
            let device = dx12_shader_model(&context.device);
            dxil_fits(facts, &header.capabilities, &models, device)?;
            shader_model = device;
        }
        Backend::Metallib => metallib_fits(facts, macos_version())?,
    }
    Ok(Fit {
        backend,
        shader_model,
    })
}

/// A metallib for a macOS no newer than this one, built with the compile options and the runtime
/// checks wgpu-hal gives the WGSL path.
fn metallib_fits(facts: &[(String, Fact)], os: Option<(u32, u32)>) -> Result<(), String> {
    let os = os.ok_or("the macOS version is not known")?;
    let text = |name| match fact(facts, name) {
        Some(Fact::Text(v)) => Some(v.as_str()),
        _ => None,
    };
    let (Some(msl_text), Some(macos_text)) = (text("msl"), text("macos")) else {
        return Err("the MSL version or the macOS of the blobs is not known".into());
    };
    let (Some(_), Some(macos)) = (version(msl_text), version(macos_text)) else {
        return Err("the MSL version or the macOS of the blobs is not known".into());
    };
    if os < macos {
        return Err(format!(
            "macOS {}.{} is older than the {macos_text} the blobs need",
            os.0, os.1
        ));
    }
    // wgpu-hal compiles with `preserveInvariance` from macOS 11 on.
    let arguments = [
        "-sdk".to_string(),
        "macosx".into(),
        "metal".into(),
        format!("-std=macos-metal{msl_text}"),
        format!("-mmacosx-version-min={macos_text}"),
        "-fpreserve-invariance".into(),
    ];
    if !matches!(fact(facts, "arguments"), Some(Fact::List(a)) if *a == arguments) {
        return Err("the blobs were compiled with other metal arguments".into());
    }
    for (check, policy) in [
        ("index-bounds-checks", "restrict"),
        ("buffer-bounds-checks", "restrict"),
        ("image-load-bounds-checks", "restrict"),
        ("binding-array-bounds-checks", "unchecked"),
    ] {
        if text(check) != Some(policy) {
            return Err(format!("the blobs were not built with {check} {policy}"));
        }
    }
    for check in [
        "zero-initialize-workgroup-memory",
        "force-loop-bounding",
        "int-div-checks",
        "vertex-pulling",
    ] {
        if fact(facts, check) != Some(&Fact::Flag(true)) {
            return Err(format!("the blobs were built without {check}"));
        }
    }
    Ok(())
}

/// `major.minor` of a version such as `2.4`, `12` or `26.4.1`.
fn version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map_or(Some(0), |m| m.parse().ok())?;
    Some((major, minor))
}

#[cfg(target_os = "macos")]
fn macos_version() -> Option<(u32, u32)> {
    static VERSION: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    *VERSION.get_or_init(|| {
        extern "C" {
            fn sysctlbyname(
                name: *const std::ffi::c_char,
                old: *mut std::ffi::c_void,
                old_len: *mut usize,
                new: *mut std::ffi::c_void,
                new_len: usize,
            ) -> std::ffi::c_int;
        }
        let mut buf = [0u8; 32];
        let mut len = buf.len();
        // SAFETY: the name ends in NUL, and `len` is the size of `buf`, which the call fills.
        let status = unsafe {
            sysctlbyname(
                c"kern.osproductversion".as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return None;
        }
        let text = std::str::from_utf8(buf.get(..len)?).ok()?;
        version(text.trim_end_matches('\0'))
    })
}

#[cfg(not(target_os = "macos"))]
fn macos_version() -> Option<(u32, u32)> {
    None
}

fn is_storage(entry: &wgpu::BindGroupLayoutEntry) -> bool {
    matches!(
        entry.ty,
        wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { .. },
            ..
        }
    )
}

/// Why a Metal blob of `entry` cannot run in a pipeline with `facts`. wgpu-hal gives a passthrough
/// Metal module no workgroup memory and no storage buffer sizes, which naga's bounds checks on a
/// runtime-sized array read; any storage buffer of a set may hold one. A stage pulling vertex
/// buffers reads their sizes after those of the module's runtime-sized globals, and naga skips
/// compaction for a module with one entry point and no overrides, so unused ones still come first.
fn metal_blocker(set: &SetBlobs, entry: &EntryInterface, facts: &Facts) -> Option<&'static str> {
    if entry.stage == Stage::Compute && entry.workgroup_storage != Some(0) {
        return Some("it may use workgroup memory");
    }
    let Some(bindings) = &entry.bindings else {
        return Some("the bindings it uses are not known");
    };
    let groups = &set.layout.groups;
    let uses_storage = bindings.iter().any(|&(group, binding)| {
        groups
            .get(group as usize)
            .is_some_and(|g| g.iter().any(|e| e.binding == binding && is_storage(e)))
    });
    if uses_storage {
        return Some("it uses a storage buffer, which may hold a runtime-sized array");
    }
    let pulls = entry.stage == Stage::Vertex
        && facts
            .buffers
            .iter()
            .flatten()
            .any(|b| !b.attributes.is_empty());
    if pulls
        && set.blobs.entry_points.len() <= 1
        && groups.iter().flat_map(|g| g.iter()).any(is_storage)
    {
        return Some("its vertex buffer sizes would follow those of the storage buffers");
    }
    None
}

/// wgpu-hal's DXC arguments, without debug information.
const DXC_ARGUMENTS: [&str; 4] = ["-HV", "2018", "-no-warnings", "-Ges"];
/// wgpu-hal's FXC flags, for shader model 5.1.
const FXC_FLAGS: [&str; 1] = ["D3DCOMPILE_ENABLE_STRICTNESS"];

/// DXIL (or FXC's DXBC below shader model 6) of `models`, the lowest of which the device runs,
/// compiled the way wgpu-hal compiles naga's HLSL and with the runtime checks it writes into it.
/// naga's HLSL checks integer division on its own.
fn dxil_fits(
    facts: &[(String, Fact)],
    capabilities: &[String],
    models: &[Option<(u8, u8)>],
    device: Option<(u8, u8)>,
) -> Result<(), String> {
    let models: Vec<(u8, u8)> = models
        .iter()
        .copied()
        .collect::<Option<_>>()
        .filter(|m: &Vec<_>| !m.is_empty())
        .ok_or("the shader model of the blobs is not known")?;
    let lowest = *models.iter().min().unwrap();
    let device = device.ok_or("the shader model of the device is not known")?;
    if device < lowest {
        return Err(format!(
            "the device runs shader model {}.{}, below the blobs' {}.{}",
            device.0, device.1, lowest.0, lowest.1
        ));
    }
    // wgpu-hal compiles with 16-bit types on a device with SHADER_F16, which a shader with
    // 16-bit values needs; then `half` is no longer a 32-bit float.
    if fact(facts, "16-bit-types") != Some(&Fact::Flag(false))
        || capabilities
            .iter()
            .any(|c| c == "SHADER_FLOAT16" || c == "SHADER_INT16")
    {
        return Err("the shader has 16-bit values".into());
    }
    let compiled_with = |name, expected: &[&str]| match fact(facts, name) {
        Some(Fact::List(a)) => a.iter().map(String::as_str).eq(expected.iter().copied()),
        _ => false,
    };
    if models.iter().any(|m| m.0 >= 6) && !compiled_with("arguments", &DXC_ARGUMENTS) {
        return Err("the blobs were compiled with other DXC arguments".into());
    }
    if models.iter().any(|m| m.0 < 6) && !compiled_with("fxc-flags", &FXC_FLAGS) {
        return Err("the blobs were compiled with other FXC flags".into());
    }
    for check in [
        "restrict-indexing",
        "zero-initialize-workgroup-memory",
        "force-loop-bounding",
    ] {
        if fact(facts, check) != Some(&Fact::Flag(true)) {
            return Err(format!("the blobs were built without {check}"));
        }
    }
    Ok(())
}

fn shader_model(text: &str) -> Option<(u8, u8)> {
    let (major, minor) = text.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// The highest shader model the D3D12 device runs. wgpu-hal's own is capped by its compiler: 5.1
/// with FXC, on a device that runs DXIL.
#[cfg(windows)]
pub(crate) fn dx12_shader_model(device: &wgpu::Device) -> Option<(u8, u8)> {
    use windows::Win32::Graphics::Direct3D12 as d3d;
    // SAFETY: the raw device is only queried, and the guard keeps it alive meanwhile.
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }?;
    let raw = hal.raw_device();
    // A runtime that does not know the model asked about refuses the query; then ask lower.
    [
        d3d::D3D_SHADER_MODEL_6_9,
        d3d::D3D_SHADER_MODEL_6_8,
        d3d::D3D_SHADER_MODEL_6_7,
        d3d::D3D_SHADER_MODEL_6_6,
        d3d::D3D_SHADER_MODEL_6_5,
        d3d::D3D_SHADER_MODEL_6_4,
        d3d::D3D_SHADER_MODEL_6_3,
        d3d::D3D_SHADER_MODEL_6_2,
        d3d::D3D_SHADER_MODEL_6_1,
        d3d::D3D_SHADER_MODEL_6_0,
    ]
    .into_iter()
    .find_map(|highest| {
        let mut data = d3d::D3D12_FEATURE_DATA_SHADER_MODEL {
            HighestShaderModel: highest,
        };
        // SAFETY: `data` is the struct D3D12_FEATURE_SHADER_MODEL takes, with its size.
        unsafe {
            raw.CheckFeatureSupport(
                d3d::D3D12_FEATURE_SHADER_MODEL,
                std::ptr::from_mut(&mut data).cast(),
                std::mem::size_of_val(&data) as u32,
            )
        }
        .ok()?;
        let model = data.HighestShaderModel.0 as u32;
        Some(((model >> 4) as u8, (model & 0xf) as u8))
    })
}

#[cfg(not(windows))]
pub(crate) fn dx12_shader_model(_device: &wgpu::Device) -> Option<(u8, u8)> {
    None
}

/// Whether the device grants a naga capability, as wgpu grants it to WGSL from the features.
fn capability_fits(name: &str, features: wgpu::Features, downlevel: wgpu::DownlevelFlags) -> bool {
    let granted = wgpu_naga_bridge::features_to_naga_capabilities(features, downlevel);
    naga::valid::Capabilities::from_name(name).is_some_and(|c| granted.contains(c))
}

fn fact<'a>(facts: &'a [(String, Fact)], name: &str) -> Option<&'a Fact> {
    facts.iter().find(|(n, _)| n == name).map(|(_, f)| f)
}

/// SPIR-V 1.0 runs on every Vulkan device; 1.3, which subgroup operations need, on Vulkan 1.1,
/// which wgpu requires before it offers subgroups.
fn spirv_fits(
    facts: &[(String, Fact)],
    features: wgpu::Features,
    downlevel: wgpu::DownlevelFlags,
) -> Result<(), String> {
    match fact(facts, "version") {
        Some(Fact::Text(v)) if v == "1.0" => {}
        Some(Fact::Text(v)) if v == "1.3" && features.contains(wgpu::Features::SUBGROUP) => {}
        other => return Err(format!("SPIR-V version {other:?} does not fit the device")),
    }
    for check in [
        "index-bounds-checks",
        "buffer-bounds-checks",
        "image-load-bounds-checks",
    ] {
        if !matches!(fact(facts, check), Some(Fact::Text(p)) if p == "restrict" || p == "read-zero-skip-write")
        {
            return Err(format!("the blobs were built without {check}"));
        }
    }
    // wgpu-hal's Vulkan runtime checks: zeroed workgroup memory (natively only where the device
    // has it, which a blob cannot know), bounded loops and checked integer division.
    if !matches!(fact(facts, "zero-initialize-workgroup-memory"), Some(Fact::Text(m)) if m == "polyfill")
        || fact(facts, "force-loop-bounding") != Some(&Fact::Flag(true))
        || fact(facts, "int-div-checks") != Some(&Fact::Flag(true))
    {
        return Err("the blobs were built without the runtime checks of the WGSL path".into());
    }
    let Some(Fact::List(capabilities)) = fact(facts, "capabilities") else {
        return Err("the SPIR-V capabilities are not known".into());
    };
    for name in capabilities {
        let fits = match name.as_str() {
            "Shader"
            | "Matrix"
            | "Sampled1D"
            | "Image1D"
            | "ImageQuery"
            | "DerivativeControl"
            | "StorageImageExtendedFormats" => true,
            "SampledCubeArray" => downlevel.contains(wgpu::DownlevelFlags::CUBE_ARRAY_TEXTURES),
            "SampleRateShading" => downlevel.contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING),
            n if n.starts_with("GroupNonUniform") => features.contains(wgpu::Features::SUBGROUP),
            "RayQueryKHR" => features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY),
            "ShaderNonUniform" => features.intersects(
                wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING
                    | wgpu::Features::STORAGE_TEXTURE_ARRAY_NON_UNIFORM_INDEXING
                    | wgpu::Features::UNIFORM_BUFFER_BINDING_ARRAYS,
            ),
            _ => false,
        };
        if !fits {
            return Err(format!("the device lacks the SPIR-V capability {name}"));
        }
    }
    Ok(())
}

/// The facts of a pipeline that a blob's key depends on.
pub(super) struct Facts<'a> {
    /// The locations the fragment stage reads; `None` without a fragment stage.
    pub fragment_inputs: Option<Vec<u32>>,
    pub multisampled: bool,
    pub buffers: &'a [Option<wgpu::VertexBufferLayout<'a>>],
    pub points: bool,
}

fn key_matches(key: &BlobKey, facts: &Facts) -> bool {
    match key {
        BlobKey::Any => true,
        BlobKey::FragmentInputs(inputs) => *inputs == facts.fragment_inputs,
        BlobKey::Multisampled(m) => *m == facts.multisampled,
        BlobKey::MetalVertex { buffers, points } => {
            *points == facts.points && metal_buffers_match(buffers, facts.buffers)
        }
    }
}

/// As wgpu-hal hands them to Metal: an attribute-less buffer is an empty slot, trailing empty
/// slots are dropped. Attributes compare in shader location order: naga's vertex pulling unpacks
/// each into its own input, so their order changes nothing.
fn metal_buffers_match(
    key: &[Option<shader_set::VertexBufferKey>],
    buffers: &[Option<wgpu::VertexBufferLayout>],
) -> bool {
    let mut have: Vec<Option<shader_set::VertexBufferKey>> = buffers
        .iter()
        .map(|b| {
            b.as_ref().filter(|b| !b.attributes.is_empty()).map(|b| {
                let mut attributes = b.attributes.to_vec();
                attributes.sort_by_key(|a| a.shader_location);
                shader_set::VertexBufferKey {
                    array_stride: b.array_stride,
                    step_mode: b.step_mode,
                    attributes,
                }
            })
        })
        .collect();
    while have.last().is_some_and(Option::is_none) {
        have.pop();
    }
    have == key
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Float,
    Sint,
    Uint,
}

/// The scalar kind and width of a WGSL scalar or vector type.
fn numeric(ty: &str) -> Option<(Kind, u8)> {
    let (width, scalar) = match ty.strip_prefix("vec") {
        Some(rest) => {
            let mut chars = rest.chars();
            let n = chars.next()?.to_digit(10).filter(|n| (2..=4).contains(n))?;
            let scalar = chars.as_str().strip_prefix('<')?.strip_suffix('>')?;
            (n as u8, scalar)
        }
        None => (1, ty),
    };
    let kind = match scalar {
        "f32" | "f16" => Kind::Float,
        "i32" => Kind::Sint,
        "u32" => Kind::Uint,
        _ => return None,
    };
    Some((kind, width))
}

fn vertex_kind(format: wgpu::VertexFormat) -> Kind {
    use wgpu::VertexFormat as F;
    match format {
        F::Uint8
        | F::Uint8x2
        | F::Uint8x4
        | F::Uint16
        | F::Uint16x2
        | F::Uint16x4
        | F::Uint32
        | F::Uint32x2
        | F::Uint32x3
        | F::Uint32x4 => Kind::Uint,
        F::Sint8
        | F::Sint8x2
        | F::Sint8x4
        | F::Sint16
        | F::Sint16x2
        | F::Sint16x4
        | F::Sint32
        | F::Sint32x2
        | F::Sint32x3
        | F::Sint32x4 => Kind::Sint,
        _ => Kind::Float,
    }
}

fn target_kind(format: wgpu::TextureFormat) -> Option<Kind> {
    match format.sample_type(None, None)? {
        wgpu::TextureSampleType::Float { .. } => Some(Kind::Float),
        wgpu::TextureSampleType::Sint => Some(Kind::Sint),
        wgpu::TextureSampleType::Uint => Some(Kind::Uint),
        wgpu::TextureSampleType::Depth => None,
    }
}

fn locations(io: &[Io]) -> impl Iterator<Item = (u32, &Io)> {
    io.iter().filter_map(|v| match v {
        Io::Location { location, .. } => Some((*location, v)),
        Io::Builtin { .. } => None,
    })
}

fn builtins(io: &[Io]) -> impl Iterator<Item = &str> {
    io.iter().filter_map(|v| match v {
        Io::Builtin { name, .. } => Some(name.as_str()),
        Io::Location { .. } => None,
    })
}

/// What wgpu would check of a render pipeline's stages against their modules.
pub(super) struct RenderCheck<'a> {
    pub buffers: &'a [Option<wgpu::VertexBufferLayout<'a>>],
    pub targets: &'a [Option<wgpu::ColorTargetState>],
    pub topology: wgpu::PrimitiveTopology,
    pub depth_stencil: Option<wgpu::TextureFormat>,
    pub alpha_to_coverage: bool,
}

/// The stage checks wgpu-core makes of WGSL stages and skips for passthrough ones. `Err` says
/// which one the pipeline does not clearly pass; it then goes the WGSL way.
pub(super) fn check_render(
    vs: &EntryInterface,
    fs: Option<&EntryInterface>,
    p: &RenderCheck,
    limits: &wgpu::Limits,
) -> Result<(), String> {
    if vs.stage != Stage::Vertex || fs.is_some_and(|f| f.stage != Stage::Fragment) {
        return Err("an entry point of the wrong stage".into());
    }
    let mut attributes = std::collections::HashMap::new();
    for a in p.buffers.iter().flatten().flat_map(|b| b.attributes) {
        if attributes.insert(a.shader_location, a.format).is_some() {
            return Err(format!("location {} is given twice", a.shader_location));
        }
    }
    let inputs: Vec<_> = locations(&vs.inputs).collect();
    if inputs.len() != attributes.len() {
        return Err("the vertex buffers do not give exactly the vertex inputs".into());
    }
    for (location, io) in &inputs {
        let Io::Location { ty, .. } = io else {
            unreachable!()
        };
        let format = attributes
            .get(location)
            .ok_or_else(|| format!("no vertex attribute for location {location}"))?;
        if numeric(ty).map(|n| n.0) != Some(vertex_kind(*format)) {
            return Err(format!(
                "{format:?} does not feed {ty} at location {location}"
            ));
        }
    }
    if builtins(&vs.outputs).any(|b| b != "position") {
        return Err("a vertex output builtin other than position".into());
    }
    let points = u32::from(p.topology == wgpu::PrimitiveTopology::PointList);
    let budget = limits
        .max_inter_stage_shader_variables
        .saturating_sub(points);
    let outputs: Vec<_> = locations(&vs.outputs).collect();
    if outputs.len() as u32 > budget || outputs.iter().any(|(l, _)| *l >= budget) {
        return Err("more vertex outputs than the device allows".into());
    }
    let Some(fs) = fs else {
        return Ok(());
    };
    if builtins(&fs.inputs).any(|b| {
        !matches!(
            b,
            "position" | "front_facing" | "sample_index" | "sample_mask"
        )
    }) {
        return Err("a fragment input builtin the checks do not cover".into());
    }
    let read: Vec<_> = locations(&fs.inputs).collect();
    let extra = builtins(&fs.inputs).filter(|b| *b != "position").count() as u32;
    if read.len() as u32 + extra > limits.max_inter_stage_shader_variables
        || read
            .iter()
            .any(|(l, _)| *l >= limits.max_inter_stage_shader_variables)
    {
        return Err("more fragment inputs than the device allows".into());
    }
    for (location, io) in &read {
        if outputs.iter().find(|(l, _)| l == location).map(|(_, v)| *v) != Some(*io) {
            return Err(format!(
                "the vertex stage does not output what the fragment stage reads at location {location}"
            ));
        }
    }
    if p.alpha_to_coverage {
        return Err("alpha to coverage".into());
    }
    let depth = p.depth_stencil.is_some_and(|f| f.has_depth_aspect());
    for b in builtins(&fs.outputs) {
        match b {
            "frag_depth" if depth => {}
            "sample_mask" => {}
            other => return Err(format!("the fragment output builtin {other}")),
        }
    }
    let written: Vec<_> = locations(&fs.outputs).collect();
    for (location, io) in &written {
        let Io::Location { blend_src, .. } = io else {
            unreachable!()
        };
        if *location >= limits.max_color_attachments || blend_src.is_some() {
            return Err(format!("the fragment output at location {location}"));
        }
    }
    for (i, target) in p.targets.iter().enumerate() {
        let Some(target) = target else { continue };
        if let Some(blend) = target.blend {
            let factors = [
                blend.color.src_factor,
                blend.color.dst_factor,
                blend.alpha.src_factor,
                blend.alpha.dst_factor,
            ];
            if factors.iter().any(|f| f.uses_second_blend_source()) {
                return Err("dual-source blending".into());
            }
        }
        let output = written.iter().find(|(l, _)| *l == i as u32);
        let Some((_, Io::Location { ty, .. })) = output else {
            if target.write_mask.is_empty() {
                continue;
            }
            return Err(format!("no fragment output for color target {i}"));
        };
        let (kind, width) = numeric(ty).ok_or_else(|| format!("output type {ty}"))?;
        let format_width = target.format.components();
        let fits = target_kind(target.format) == Some(kind)
            && (format_width == 1 || (width > 1 && format_width <= width));
        let alpha = target.blend.is_some_and(|b| {
            b.color.src_factor.uses_source_alpha() || b.color.dst_factor.uses_source_alpha()
        });
        if !fits || (alpha && width != 4) {
            return Err(format!("color target {i} does not take {ty}"));
        }
    }
    Ok(())
}

pub(super) fn check_compute(cs: &EntryInterface, limits: &wgpu::Limits) -> Result<(), String> {
    if cs.stage != Stage::Compute {
        return Err("an entry point of the wrong stage".into());
    }
    let [x, y, z] = cs.workgroup_size.ok_or("no workgroup size")?;
    let total = u64::from(x) * u64::from(y) * u64::from(z);
    if total == 0
        || x > limits.max_compute_workgroup_size_x
        || y > limits.max_compute_workgroup_size_y
        || z > limits.max_compute_workgroup_size_z
        || total > u64::from(limits.max_compute_invocations_per_workgroup)
    {
        return Err("a workgroup size the device does not allow".into());
    }
    match cs.workgroup_storage {
        Some(n) if n <= u64::from(limits.max_compute_workgroup_storage_size) => Ok(()),
        _ => Err("workgroup memory the device does not allow, or of unknown size".into()),
    }
}

/// A stage of a pipeline that runs from a blob.
pub(super) struct Planned {
    shader: compute::Shader,
    blob: usize,
}

/// The blobs a pipeline runs, one per stage.
pub(super) struct Plan {
    stages: Vec<Planned>,
}

/// A stage module ready for a pipeline: the blob's module and the entry point's name in it.
pub(super) struct Module {
    pub module: wgpu::ShaderModule,
    pub function: String,
}

impl Plan {
    fn key(&self) -> String {
        let files: Vec<_> = self
            .stages
            .iter()
            .map(|s| {
                s.shader.set.as_ref().unwrap().blobs.blobs[s.blob]
                    .file
                    .as_str()
            })
            .collect();
        files.join("\n")
    }

    /// The set of the first stage, which keeps the plans its device refused.
    fn set(&self) -> &Arc<SetBlobs> {
        self.stages[0].shader.set.as_ref().unwrap()
    }

    fn describe(&self) -> (String, String) {
        let set = self.set();
        let names: Vec<_> = self
            .stages
            .iter()
            .map(|s| {
                s.shader.set.as_ref().unwrap().blobs.blobs[s.blob]
                    .entry_point
                    .as_str()
            })
            .collect();
        (set.label.clone(), names.join(" + "))
    }

    fn modules(&self, device: &wgpu::Device) -> Result<Vec<Module>, Unusable> {
        self.stages
            .iter()
            .map(|s| {
                let set = s.shader.set.as_ref().unwrap();
                let blob = &set.blobs.blobs[s.blob];
                let key = compute::ModuleKey {
                    entry: blob.entry_point.clone(),
                    facts: blob.file.clone(),
                };
                let refuse = |why: String, quiet: bool| Unusable {
                    why,
                    quiet,
                    file: Some((set.clone(), blob.file.clone())),
                };
                if blob.function.contains('\0') {
                    return Err(refuse(
                        format!("the blob {} names its function with a NUL", blob.file),
                        false,
                    ));
                }
                if let Some(module) = s.shader.entries.lock().unwrap().get(&key) {
                    return Ok(Module {
                        module: module.clone(),
                        function: blob.function.clone(),
                    });
                }
                let code = (set.blobs.read)(blob).ok_or_else(|| {
                    refuse(
                        format!(
                            "the blob {} cannot be read, or is not the one the set lists",
                            blob.file
                        ),
                        false,
                    )
                })?;
                let workgroup = set
                    .blobs
                    .entry_points
                    .iter()
                    .find(|e| e.name == blob.entry_point)
                    .and_then(|e| e.workgroup_size)
                    .map_or((0, 0, 0), |[x, y, z]| (x, y, z));
                let mut descriptor = wgpu::ShaderModuleDescriptorPassthrough {
                    label: Some(&set.label),
                    entry_points: Cow::Owned(vec![wgpu::PassthroughShaderEntryPoint {
                        name: Cow::Borrowed(&blob.function),
                        workgroup_size: workgroup,
                    }]),
                    ..Default::default()
                };
                match blob.backend {
                    Backend::Spirv => {
                        if code.len() % 4 != 0 {
                            return Err(refuse(
                                format!("the blob {} is not SPIR-V", blob.file),
                                false,
                            ));
                        }
                        let words = code
                            .chunks_exact(4)
                            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
                            .collect();
                        descriptor.spirv = Some(Cow::Owned(words));
                    }
                    Backend::Dxil if !signed_dxil(&code) => {
                        return Err(refuse(
                            format!("the blob {} is not signed DXIL", blob.file),
                            true,
                        ));
                    }
                    Backend::Dxil => descriptor.dxil = Some(Cow::Borrowed(&code)),
                    Backend::Metallib => descriptor.metallib = Some(Cow::Borrowed(&code)),
                }
                // SAFETY: a set's blobs come only from the app's own files, each translated by
                // the build from the set's WGSL after naga validated it, with bounds checks in
                // and the binding maps of the pipeline layout every plan requires.
                let (module, error) = backend::scoped(device, || unsafe {
                    device.create_shader_module_passthrough(descriptor)
                });
                // A module the device raised an error for is invalid: it is never kept. Running
                // out of memory may pass; anything else the device says of these bytes it says
                // again (Metal refuses a library as an internal error).
                if let Some(error) = error {
                    let why = format!("the device did not take the blob {}: {error}", blob.file);
                    return Err(match error {
                        wgpu::Error::OutOfMemory { .. } => Unusable {
                            why,
                            quiet: false,
                            file: None,
                        },
                        _ => refuse(why, false),
                    });
                }
                let module = s
                    .shader
                    .entries
                    .lock()
                    .unwrap()
                    .entry(key)
                    .or_insert(module)
                    .clone();
                Ok(Module {
                    module,
                    function: blob.function.clone(),
                })
            })
            .collect()
    }
}

/// Why a plan's blobs did not become modules.
pub(super) struct Unusable {
    why: String,
    /// The blob is one the device never takes, which is the build's doing rather than the
    /// device's: no warning, and no fallback counted.
    quiet: bool,
    /// The blob file never to try again; `None` when the failure may pass.
    file: Option<(Arc<SetBlobs>, String)>,
}

/// DXIL the D3D12 runtime runs: a DXBC container whose hash DXC's validator filled in. An
/// unsigned container keeps it zero, and D3D12 refuses it.
pub(crate) fn signed_dxil(code: &[u8]) -> bool {
    code.len() >= 20 && code.starts_with(b"DXBC") && code[4..20].iter().any(|&b| b != 0)
}

/// A stage of a pipeline as the descriptor gives it.
pub(super) struct StageRef<'a> {
    pub shader: &'a compute::Shader,
    pub entry: Option<&'a str>,
    pub constants: bool,
}

/// What the pipeline's stages run, if every one of them can run from a blob. `Err(None)` when
/// no stage has blobs; `Err(Some(why))` when they have and the pipeline cannot run them.
fn plan(
    shape: Option<&LayoutShape>,
    backend: impl Fn(&SetBlobs) -> Result<Fit, String>,
    stages: &[(StageRef, Stage)],
    facts: &Facts,
    check: impl FnOnce(&[&EntryInterface]) -> Result<(), String>,
) -> Result<Plan, Option<String>> {
    if stages.iter().all(|(s, _)| s.shader.set.is_none()) {
        return Err(None);
    }
    let no = |why: &str| Some(why.to_string());
    let shape = shape.ok_or_else(|| {
        no("its layout is \"auto\", or has a group that was not described from JS or a set")
    })?;
    let mut chosen = Vec::with_capacity(stages.len());
    for (stage, kind) in stages {
        let set = stage
            .shader
            .set
            .as_ref()
            .ok_or_else(|| no("one of its stages has no blobs"))?;
        if stage.constants {
            return Err(no("it overrides constants"));
        }
        if *shape != *set.layout {
            return Err(no("its layout is not the set's own"));
        }
        let fit = backend(set).map_err(Some)?;
        let entry = set
            .entry(stage.entry, *kind)
            .ok_or_else(|| no("it names an entry point the set has no blobs of"))?;
        if fit.backend == Backend::Metallib {
            if let Some(why) = metal_blocker(set, entry, facts) {
                return Err(Some(format!("{} runs no metallib: {why}", entry.name)));
            }
        }
        chosen.push((stage, set, fit, entry));
    }
    let interfaces: Vec<_> = chosen.iter().map(|c| c.3).collect();
    check(&interfaces).map_err(Some)?;
    // On DX12 the highest shader model every stage has a blob of: a pipeline never mixes FXC's
    // DXBC with DXIL.
    let models: Vec<Option<(u8, u8)>> = if chosen[0].2.backend == Backend::Dxil {
        let mut models: Vec<_> = chosen
            .iter()
            .flat_map(|(_, set, fit, _)| set.shader_models(*fit))
            .collect();
        models.sort_unstable_by(|a, b| b.cmp(a));
        models.dedup();
        models.into_iter().map(Some).collect()
    } else {
        vec![None]
    };
    let mut why = None;
    'models: for model in models {
        let mut planned = Vec::with_capacity(chosen.len());
        for (stage, set, fit, entry) in &chosen {
            let Some(blob) = set.blob(fit.backend, &entry.name, facts, model) else {
                why.get_or_insert_with(|| format!("{} has no blob for this pipeline", entry.name));
                continue 'models;
            };
            let file = &set.blobs.blobs[blob].file;
            if set.refused_files.lock().unwrap().contains(file) {
                why.get_or_insert_with(|| format!("the device refused the blob {file} before"));
                continue 'models;
            }
            planned.push(Planned {
                shader: stage.shader.clone(),
                blob,
            });
        }
        let plan = Plan { stages: planned };
        if plan.set().refused.lock().unwrap().contains(&plan.key()) {
            why.get_or_insert_with(|| "the device refused these blobs before".into());
            continue;
        }
        return Ok(plan);
    }
    Err(Some(why.unwrap_or_else(|| {
        "it has no blob of a shader model the device runs".into()
    })))
}

/// `plan`'s result, a debug line saying why a pipeline of a set with blobs does not run them.
fn chosen(label: Option<&str>, plan: Result<Plan, Option<String>>) -> Option<Plan> {
    match plan {
        Ok(plan) => Some(plan),
        Err(why) => {
            if let (Some(label), Some(why)) = (label, why) {
                log(
                    "debug",
                    &format!("window.gpu shader {label}: a pipeline runs from its WGSL, as {why}"),
                );
            }
            None
        }
    }
}

fn label<'a>(stages: &[&'a StageRef]) -> Option<&'a str> {
    stages
        .iter()
        .find_map(|s| s.shader.set.as_ref().map(|s| s.label.as_str()))
}

pub(super) fn render_plan(
    c: &Client,
    layout: Option<&compute::PipelineLayout>,
    vertex: StageRef,
    fragment: Option<StageRef>,
    check: &RenderCheck,
    multisampled: bool,
) -> Option<Plan> {
    let fragment_inputs = fragment.as_ref().map(|f| {
        let entry = f
            .shader
            .set
            .as_ref()
            .and_then(|set| set.entry(f.entry, Stage::Fragment));
        let mut read: Vec<u32> = entry
            .map(|e| locations(&e.inputs).map(|(l, _)| l).collect())
            .unwrap_or_default();
        read.sort_unstable();
        read
    });
    let facts = Facts {
        fragment_inputs,
        multisampled,
        buffers: check.buffers,
        points: check.topology == wgpu::PrimitiveTopology::PointList,
    };
    let mut refs = vec![&vertex];
    refs.extend(fragment.as_ref());
    let label = label(&refs).map(str::to_string);
    let mut stages = vec![(vertex, Stage::Vertex)];
    stages.extend(fragment.map(|f| (f, Stage::Fragment)));
    let plan = plan(
        layout.and_then(|l| l.shape.as_deref()),
        |set| set.backend(c),
        &stages,
        &facts,
        |e| check_render(e[0], e.get(1).copied(), check, &c.limits),
    );
    chosen(label.as_deref(), plan)
}

pub(super) fn compute_plan(
    c: &Client,
    layout: Option<&compute::PipelineLayout>,
    stage: StageRef,
) -> Option<Plan> {
    let facts = Facts {
        fragment_inputs: None,
        multisampled: false,
        buffers: &[],
        points: false,
    };
    let label = label(&[&stage]).map(str::to_string);
    let plan = plan(
        layout.and_then(|l| l.shape.as_deref()),
        |set| set.backend(c),
        &[(stage, Stage::Compute)],
        &facts,
        |e| check_compute(e[0], &c.limits),
    );
    chosen(label.as_deref(), plan)
}

/// Whether a pipeline's stages come from a shader set, so its WGSL path is counted.
pub(super) fn any_set(shaders: &[&compute::Shader]) -> bool {
    shaders.iter().any(|s| s.from_set)
}

/// A pipeline made from WGSL after its blobs failed. [`settle`] acts on it once the WGSL pipeline
/// turned out valid, which says the blobs were the problem.
pub(super) struct Fallback {
    line: String,
    refuse: Option<Refuse>,
    quiet: bool,
}

/// What to stop trying after a fallback.
enum Refuse {
    /// A blob file the device made no module of, or that was unreadable.
    File(Arc<SetBlobs>, String),
    /// A blob combination the device made no pipeline of.
    Plan(Arc<SetBlobs>, String),
}

/// Makes a pipeline from `plan`'s blobs, or from WGSL without a plan or when the blob attempt
/// fails.
pub(super) fn make<T>(
    device: &wgpu::Device,
    plan: Option<Plan>,
    set: bool,
    blobs: impl FnOnce(&[Module]) -> T,
    wgsl: impl FnOnce() -> T,
) -> (T, Option<Fallback>) {
    let Some(plan) = plan else {
        if set {
            WGSL_PIPELINES.fetch_add(1, Ordering::Relaxed);
        }
        return (wgsl(), None);
    };
    let (made, error) = backend::scoped(device, || plan.modules(device).map(|m| blobs(&m)));
    let (why, refuse, quiet) = match (made, error) {
        (Ok(pipeline), None) => {
            BLOB_PIPELINES.fetch_add(1, Ordering::Relaxed);
            return (pipeline, None);
        }
        (Ok(_), Some(error)) => {
            let refuse = matches!(error, wgpu::Error::Internal { .. })
                .then(|| Refuse::Plan(plan.set().clone(), plan.key()));
            (
                format!("the device did not take them: {error}"),
                refuse,
                false,
            )
        }
        (Err(u), _) => (u.why, u.file.map(|(s, f)| Refuse::File(s, f)), u.quiet),
    };
    WGSL_PIPELINES.fetch_add(1, Ordering::Relaxed);
    let pipeline = wgsl();
    let (label, entries) = plan.describe();
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let fallback = Fallback {
        line: format!(
            "window.gpu shader {label}: the pipeline of {entries} runs from its WGSL, not its blobs: {why}"
        ),
        refuse,
        quiet,
    };
    (pipeline, Some(fallback))
}

pub(super) fn settle(fallback: Option<Fallback>) {
    let Some(fallback) = fallback else { return };
    match fallback.refuse {
        Some(Refuse::File(set, file)) => set.refused_files.lock().unwrap().insert(file),
        Some(Refuse::Plan(set, key)) => set.refused.lock().unwrap().insert(key),
        None => false,
    };
    if fallback.quiet {
        log("debug", &fallback.line);
        return;
    }
    FALLBACKS.fetch_add(1, Ordering::Relaxed);
    log("warn", &fallback.line);
}

#[cfg(test)]
#[path = "passthrough_tests.rs"]
mod tests;
