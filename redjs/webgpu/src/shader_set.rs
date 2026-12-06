//! A precompiled shader set: a module with the bind group and pipeline layouts its reflection
//! gives, bind groups made by the names of the shader's fields, and the backend blobs a pipeline
//! of the set's layout runs instead of its WGSL where they fit.
use super::*;
use std::sync::atomic::AtomicU64;

/// The naga release whose translation of WGSL a blob must have been built with: wgpu's own.
pub const NAGA_VERSION: &str = "31.0.1";
/// The version of wgpu-hal's binding maps this wgpu has; a set built with another runs from WGSL.
pub const BINDING_SCHEME: u32 = 1;

/// A shader set as the embedder read it: WGSL and its bind groups, in the order of their indices.
pub struct SetSource {
    pub label: String,
    pub wgsl: String,
    pub groups: Vec<SetGroup>,
    /// The set's blobs; `None` runs every pipeline from the WGSL.
    pub blobs: Option<Blobs>,
}

/// A blob format and the backend that runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Backend {
    Spirv,
    Dxil,
    Metallib,
}

impl Backend {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "spirv" => Some(Self::Spirv),
            "dxil" => Some(Self::Dxil),
            "metallib" => Some(Self::Metallib),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Spirv => "SPIR-V",
            Self::Dxil => "DXIL",
            Self::Metallib => "metallib",
        }
    }
}

/// A fixed property of a backend's translation target, as redslangc reports it.
#[derive(Clone, Debug, PartialEq)]
pub enum Fact {
    Flag(bool),
    Text(String),
    List(Vec<String>),
}

/// What every blob of a set was built with.
#[derive(Clone, Debug, Default)]
pub struct BlobHeader {
    pub naga: String,
    pub binding_scheme: u32,
    /// The naga validator capabilities the WGSL was validated with, by name.
    pub capabilities: Vec<String>,
    pub facts: Vec<(Backend, Vec<(String, Fact)>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
    Compute,
}

/// A value an entry point takes or returns, as its WGSL declares it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Io {
    Location {
        location: u32,
        /// `vec4<f32>`, `u32`, …
        ty: String,
        interpolate: Option<String>,
        blend_src: Option<u32>,
    },
    Builtin {
        name: String,
        ty: String,
    },
}

/// What the WGSL of an entry point takes and returns: what wgpu would check a pipeline against.
#[derive(Clone, Debug)]
pub struct EntryInterface {
    pub name: String,
    pub stage: Stage,
    pub inputs: Vec<Io>,
    pub outputs: Vec<Io>,
    pub workgroup_size: Option<[u32; 3]>,
    /// Bytes of workgroup memory, as wgpu counts them; `None` when the set does not know.
    pub workgroup_storage: Option<u64>,
    /// The `(group, binding)`s the entry point uses; `None` when the set does not say.
    pub bindings: Option<Vec<(u32, u32)>>,
}

/// A vertex buffer as a Metal vertex blob was built for it, its attributes in shader location order.
#[derive(Clone, Debug, PartialEq)]
pub struct VertexBufferKey {
    pub array_stride: u64,
    pub step_mode: wgpu::VertexStepMode,
    pub attributes: Vec<wgpu::VertexAttribute>,
}

/// The pipelines a blob was built for.
#[derive(Clone, Debug, PartialEq)]
pub enum BlobKey {
    /// Any pipeline with the set's layout.
    Any,
    /// A DX12 vertex stage, for a fragment stage reading these locations (`None`: no fragment stage).
    FragmentInputs(Option<Vec<u32>>),
    /// A DX12 fragment stage whose code depends on multisampling.
    Multisampled(bool),
    /// A Metal vertex stage for these vertex buffers (attribute-less ones empty) and topology.
    MetalVertex {
        buffers: Vec<Option<VertexBufferKey>>,
        points: bool,
    },
}

/// One blob of a set: an entry point compiled for one backend and the pipelines its key names.
#[derive(Clone, Debug)]
pub struct Blob {
    pub entry_point: String,
    pub backend: Backend,
    pub key: BlobKey,
    /// The entry point's name inside the blob.
    pub function: String,
    pub file: String,
}

/// Reads a blob's bytes; `None` when it cannot be read or is not the blob the set lists.
pub type BlobReader = Arc<dyn Fn(&Blob) -> Option<Vec<u8>> + Send + Sync>;

/// The blobs of a set and what a pipeline must be like to run them.
pub struct Blobs {
    pub header: BlobHeader,
    pub entry_points: Vec<EntryInterface>,
    pub blobs: Vec<Blob>,
    pub read: BlobReader,
}

/// The `GPUVertexFormat` of this name.
pub fn vertex_format(name: &str) -> Option<wgpu::VertexFormat> {
    use wgpu::VertexFormat as F;
    Some(match name {
        "uint8" => F::Uint8,
        "uint8x2" => F::Uint8x2,
        "uint8x4" => F::Uint8x4,
        "sint8" => F::Sint8,
        "sint8x2" => F::Sint8x2,
        "sint8x4" => F::Sint8x4,
        "unorm8" => F::Unorm8,
        "unorm8x2" => F::Unorm8x2,
        "unorm8x4" => F::Unorm8x4,
        "snorm8" => F::Snorm8,
        "snorm8x2" => F::Snorm8x2,
        "snorm8x4" => F::Snorm8x4,
        "uint16" => F::Uint16,
        "uint16x2" => F::Uint16x2,
        "uint16x4" => F::Uint16x4,
        "sint16" => F::Sint16,
        "sint16x2" => F::Sint16x2,
        "sint16x4" => F::Sint16x4,
        "unorm16" => F::Unorm16,
        "unorm16x2" => F::Unorm16x2,
        "unorm16x4" => F::Unorm16x4,
        "snorm16" => F::Snorm16,
        "snorm16x2" => F::Snorm16x2,
        "snorm16x4" => F::Snorm16x4,
        "float16" => F::Float16,
        "float16x2" => F::Float16x2,
        "float16x4" => F::Float16x4,
        "float32" => F::Float32,
        "float32x2" => F::Float32x2,
        "float32x3" => F::Float32x3,
        "float32x4" => F::Float32x4,
        "uint32" => F::Uint32,
        "uint32x2" => F::Uint32x2,
        "uint32x3" => F::Uint32x3,
        "uint32x4" => F::Uint32x4,
        "sint32" => F::Sint32,
        "sint32x2" => F::Sint32x2,
        "sint32x3" => F::Sint32x3,
        "sint32x4" => F::Sint32x4,
        "unorm10-10-10-2" => F::Unorm10_10_10_2,
        "unorm8x4-bgra" => F::Unorm8x4Bgra,
        _ => return None,
    })
}

static LOG: OnceLock<fn(&'static str, &str)> = OnceLock::new();

/// Where lines about a set's blobs go, with their level: `"warn"` when a pipeline falls back from its
/// blobs to its WGSL, `"debug"` for why a pipeline did not try them. Called on the JS thread.
pub fn set_log(log: fn(&'static str, &str)) {
    let _ = LOG.set(log);
}

pub(super) fn log(level: &'static str, line: &str) {
    if let Some(log) = LOG.get() {
        log(level, line);
    }
}

pub(super) static BLOB_PIPELINES: AtomicU64 = AtomicU64::new(0);
pub(super) static WGSL_PIPELINES: AtomicU64 = AtomicU64::new(0);
pub(super) static FALLBACKS: AtomicU64 = AtomicU64::new(0);

/// Pipelines of shader sets made in this process.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// Made from blobs.
    pub blob_pipelines: u64,
    /// Made from the WGSL, fallbacks included.
    pub wgsl_pipelines: u64,
    /// Made from the WGSL after the device refused their blobs.
    pub fallbacks: u64,
}

pub fn stats() -> Stats {
    Stats {
        blob_pipelines: BLOB_PIPELINES.load(Ordering::Relaxed),
        wgsl_pipelines: WGSL_PIPELINES.load(Ordering::Relaxed),
        fallbacks: FALLBACKS.load(Ordering::Relaxed),
    }
}

pub struct SetGroup {
    pub name: String,
    pub index: u32,
    pub entries: Vec<SetEntry>,
}

pub struct SetEntry {
    pub name: String,
    pub binding: u32,
    pub visibility: wgpu::ShaderStages,
    pub ty: wgpu::BindingType,
}

pub(super) struct LoadedSet {
    groups: Vec<LoadedGroup>,
}

struct LoadedGroup {
    name: String,
    layout: wgpu::BindGroupLayout,
    entries: Vec<SetEntry>,
}

/// The JS object `loadShader` returns for `set` on `device`: `module`, `pipelineLayout`,
/// `bindGroupLayouts` by group name, and `bindGroup(name, resources, label?)`.
///
/// # Safety
/// `g` is a live redjs context with WebGPU installed, on its JS thread.
pub unsafe fn load(g: *mut c_void, device: u64, set: SetSource) -> u64 {
    run(g, || {
        let h = handle(g, device, Kind::Device)?;
        let c = client(g, &h)?;
        let source: Arc<str> = Arc::from(set.wgsl);
        if let Some(s) = set
            .groups
            .iter()
            .find(|s| s.index >= c.limits.max_bind_groups)
        {
            invalid(
                g,
                &format!(
                    "The shader {} binds group {} at index {}, and this device has {} bind groups: rebuild the app",
                    set.label, s.name, s.index, c.limits.max_bind_groups
                ),
            )?;
        }
        let count = set.groups.iter().map(|s| s.index + 1).max().unwrap_or(0);
        let mut layouts = Vec::with_capacity(count as usize);
        for index in 0..count {
            let group = set.groups.iter().find(|s| s.index == index);
            let entries: Vec<_> = group
                .map(|s| {
                    s.entries
                        .iter()
                        .map(|e| wgpu::BindGroupLayoutEntry {
                            binding: e.binding,
                            visibility: e.visibility,
                            ty: e.ty,
                            count: None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let label = group.map_or_else(String::new, |s| format!("{} {}", set.label, s.name));
            let raw = checked(g, &c, || {
                c.context
                    .device
                    .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some(&label),
                        entries: &entries,
                    })
            });
            layouts.push(Some(compute::GroupLayout::described(raw, &entries)));
        }
        let refs: Vec<_> = layouts.iter().flatten().map(|l| Some(&l.raw)).collect();
        let pipeline = checked(g, &c, || {
            c.context
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some(&set.label),
                    bind_group_layouts: &refs,
                    immediate_size: 0,
                })
        });
        let shape = passthrough::LayoutShape::of(&layouts, 0);
        let blobs = set.blobs.and_then(|blobs| {
            let shape = shape.clone()?;
            passthrough::SetBlobs::new(&set.label, blobs, shape)
        });
        let module = Val::new(
            g,
            wrap_labeled(
                g,
                Kind::Shader,
                Some(c.clone()),
                Resource::Shader(compute::Shader::deferred(
                    &set.label,
                    source,
                    c.features,
                    blobs.map(Arc::new),
                )),
                &set.label,
            ),
        );
        let by_name = Val::new(g, new_object(g, UNDEF));
        let mut loaded = Vec::with_capacity(set.groups.len());
        for group in set.groups {
            let layout = layouts[group.index as usize].clone().unwrap();
            let object = Val::new(
                g,
                wrap(
                    g,
                    Kind::BindGroupLayout,
                    Some(c.clone()),
                    Resource::BindGroupLayout(layout.clone()),
                ),
            );
            define(g, by_name.v, &group.name, object.v, 1 | 4);
            loaded.push(LoadedGroup {
                name: group.name,
                layout: layout.raw,
                entries: group.entries,
            });
        }
        let pipeline = Val::new(
            g,
            wrap_labeled(
                g,
                Kind::PipelineLayout,
                Some(c.clone()),
                Resource::PipelineLayout(compute::PipelineLayout {
                    raw: pipeline,
                    shape,
                }),
                &set.label,
            ),
        );
        let out = Val::new(
            g,
            wrap(
                g,
                Kind::ShaderSet,
                Some(c),
                Resource::ShaderSet(Arc::new(LoadedSet { groups: loaded })),
            ),
        );
        define(g, out.v, "module", module.v, 1 | 4);
        define(g, out.v, "pipelineLayout", pipeline.v, 1 | 4);
        define(g, out.v, "bindGroupLayouts", by_name.v, 1 | 4);
        Ok(out.v)
    })
}

#[redjs::host_fn]
unsafe fn bind_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::ShaderSet)?;
        let c = client(g, &h)?;
        let Resource::ShaderSet(set) = h.resource else {
            unreachable!()
        };
        let name = text(g, cf_arg(cf, 0), "")?;
        let Some(group) = set.groups.iter().find(|s| s.name == name) else {
            let names: Vec<_> = set
                .groups
                .iter()
                .map(|s| format!("\"{}\"", s.name))
                .collect();
            invalid(
                g,
                &format!(
                    "The shader has no bind group \"{name}\"; its groups are {}",
                    names.join(", ")
                ),
            )?;
            unreachable!()
        };
        let resources = Val::new(g, cf_arg(cf, 1));
        if !is_cell(resources.v) || glue::rjs_kind(g, resources.v) < 8 {
            invalid(
                g,
                &format!("bindGroup(\"{name}\") takes an object of its resources by field name"),
            )?;
        }
        let label = text(g, cf_arg(cf, 2), &name)?;
        let mut values = Vec::with_capacity(group.entries.len());
        for entry in &group.entries {
            let value = field(g, resources.v, &entry.name)?;
            if value.v == UNDEF {
                invalid(
                    g,
                    &format!(
                        "bindGroup(\"{name}\") needs a resource for `{}`",
                        entry.name
                    ),
                )?;
            }
            let resource = match try_handle(g, value.v, Kind::Buffer) {
                Some(b) => {
                    if b.client.as_ref().map(|x| x.id) != Some(c.id) {
                        invalid(g, "Bind group resource belongs to a different device")?;
                    }
                    let Resource::Buffer(buffer) = b.resource else {
                        unreachable!()
                    };
                    // A dynamic offset moves the binding along the buffer, so it cannot span all of it.
                    let size = match entry.ty {
                        wgpu::BindingType::Buffer {
                            has_dynamic_offset: true,
                            min_binding_size,
                            ..
                        } => min_binding_size,
                        _ => None,
                    };
                    compute::Binding::Buffer(buffer, 0, size)
                }
                None => compute::binding(g, value.v, &c)?,
            };
            values.push((entry.binding, resource));
        }
        let entries: Vec<_> = values
            .iter()
            .map(|(binding, value)| wgpu::BindGroupEntry {
                binding: *binding,
                resource: value.resource(),
            })
            .collect();
        let raw = checked(g, &c, || {
            c.context
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some(&label),
                    layout: &group.layout,
                    entries: &entries,
                })
        });
        let resources = Arc::new(values.iter().map(|(_, b)| b.retained()).collect());
        Ok(wrap_labeled(
            g,
            Kind::BindGroup,
            Some(c),
            Resource::BindGroup(compute::BindGroup {
                raw,
                _resources: resources,
            }),
            &label,
        ))
    })
}

pub(super) unsafe fn install(g: *mut c_void) {
    class(
        g,
        Kind::ShaderSet,
        "LoadedShader",
        &[("bindGroup", 2, bind_group)],
        &[],
    );
    let a = atom(g, "LoadedShader");
    glue::rjs_delete(g, glue::rjs_global(g), a);
    glue::rjs_atom_free(g, a);
}
