//! Ray query acceleration structures: BLAS and TLAS objects, their builds and bindings.
use super::*;

/// wgpu has no destroy for acceleration structures: `destroy()` drops the handle, and the memory
/// goes once nothing recorded or bound still holds it.
pub(super) struct Blas {
    pub raw: Mutex<Option<wgpu::Blas>>,
    sizes: wgpu::BlasGeometrySizeDescriptors,
}

pub(super) struct Tlas {
    pub raw: Mutex<Option<wgpu::Tlas>>,
    max_instances: u32,
    /// Created above the device's limit: an invalid TLAS that keeps the requested size.
    invalid: bool,
}

impl backend::Destroy for Blas {
    fn destroy(&self) {
        self.raw.lock().unwrap().take();
    }
}
impl backend::Destroy for Tlas {
    fn destroy(&self) {
        self.raw.lock().unwrap().take();
    }
}
impl Blas {
    pub(super) fn destroyed(&self) -> bool {
        self.raw.lock().unwrap().is_none()
    }
}
impl Tlas {
    pub(super) fn destroyed(&self) -> bool {
        self.raw.lock().unwrap().is_none()
    }
}

/// Every flag but compaction, which has no API here, and vertex return, which no DX12 device has.
const STRUCTURE_FLAGS: wgpu::AccelerationStructureFlags =
    wgpu::AccelerationStructureFlags::ALLOW_UPDATE
        .union(wgpu::AccelerationStructureFlags::PREFER_FAST_TRACE)
        .union(wgpu::AccelerationStructureFlags::PREFER_FAST_BUILD)
        .union(wgpu::AccelerationStructureFlags::LOW_MEMORY)
        .union(wgpu::AccelerationStructureFlags::USE_TRANSFORM);

pub(super) unsafe fn require(g: *mut c_void, c: &Client) -> Result<(), ()> {
    if !c.features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY) {
        invalid(
            g,
            "Acceleration structures need the 'wgpu-ray-query' feature",
        )?;
    }
    Ok(())
}

unsafe fn bits<T>(
    g: *mut c_void,
    v: u64,
    from: impl FnOnce(u8) -> Option<T>,
    name: &str,
) -> Result<T, ()> {
    let bits = uint(g, v, 0)?;
    match u8::try_from(bits).ok().and_then(from) {
        Some(flags) => Ok(flags),
        None => {
            invalid(g, &format!("Invalid {name} flags"))?;
            unreachable!()
        }
    }
}

unsafe fn structure_flags(g: *mut c_void, v: u64) -> Result<wgpu::AccelerationStructureFlags, ()> {
    bits(
        g,
        v,
        |b| wgpu::AccelerationStructureFlags::from_bits(b).filter(|f| STRUCTURE_FLAGS.contains(*f)),
        "GPUAccelerationStructureFlags",
    )
}

unsafe fn geometry_flags(
    g: *mut c_void,
    v: u64,
) -> Result<wgpu::AccelerationStructureGeometryFlags, ()> {
    bits(
        g,
        v,
        wgpu::AccelerationStructureGeometryFlags::from_bits,
        "GPUAccelerationStructureGeometryFlags",
    )
}

unsafe fn update_mode(g: *mut c_void, v: u64) -> Result<wgpu::AccelerationStructureUpdateMode, ()> {
    Ok(match text(g, v, "build")?.as_str() {
        "build" => wgpu::AccelerationStructureUpdateMode::Build,
        "prefer-update" => wgpu::AccelerationStructureUpdateMode::PreferUpdate,
        _ => {
            invalid(g, "Invalid GPUAccelerationStructureUpdateMode")?;
            unreachable!()
        }
    })
}

unsafe fn optional_uint(g: *mut c_void, obj: u64, name: &str) -> Result<Option<u32>, ()> {
    let v = field(g, obj, name)?;
    if v.v == UNDEF {
        Ok(None)
    } else {
        Ok(Some(uint(g, v.v, 0)?))
    }
}

unsafe fn triangle_size(
    g: *mut c_void,
    v: u64,
) -> Result<wgpu::BlasTriangleGeometrySizeDescriptor, ()> {
    let index_format = field(g, v, "indexFormat")?;
    Ok(wgpu::BlasTriangleGeometrySizeDescriptor {
        vertex_format: texture::parse_vertex_format(g, compute::required(g, v, "vertexFormat")?.v)?,
        vertex_count: uint(g, compute::required(g, v, "vertexCount")?.v, 0)?,
        index_format: if index_format.v == UNDEF {
            None
        } else {
            Some(texture::parse_index(g, index_format.v)?)
        },
        index_count: optional_uint(g, v, "indexCount")?,
        flags: geometry_flags(g, field(g, v, "flags")?.v)?,
    })
}

unsafe fn aabb_size(g: *mut c_void, v: u64) -> Result<wgpu::BlasAABBGeometrySizeDescriptor, ()> {
    Ok(wgpu::BlasAABBGeometrySizeDescriptor {
        primitive_count: uint(g, compute::required(g, v, "primitiveCount")?.v, 0)?,
        flags: geometry_flags(g, field(g, v, "flags")?.v)?,
    })
}

/// The `triangles` or `aabbs` sequence of a descriptor: exactly one of them.
unsafe fn geometries(g: *mut c_void, d: u64) -> Result<(bool, Vec<Val>), ()> {
    let triangles = field(g, d, "triangles")?;
    let aabbs = field(g, d, "aabbs")?;
    match (triangles.v == UNDEF, aabbs.v == UNDEF) {
        (false, true) => Ok((true, seq(g, triangles.v)?)),
        (true, false) => Ok((false, seq(g, aabbs.v)?)),
        _ => {
            invalid(g, "Exactly one of 'triangles' and 'aabbs' is required")?;
            unreachable!()
        }
    }
}

#[redjs::host_fn]
unsafe fn create_blas(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        require(g, &c)?;
        let d = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, d.v, "label")?.v, "")?;
        let flags = structure_flags(g, field(g, d.v, "flags")?.v)?;
        let update_mode = update_mode(g, field(g, d.v, "updateMode")?.v)?;
        let sizes = match geometries(g, d.v)? {
            (true, items) => wgpu::BlasGeometrySizeDescriptors::Triangles {
                descriptors: items
                    .iter()
                    .map(|v| triangle_size(g, v.v))
                    .collect::<Result<_, _>>()?,
            },
            (false, items) => wgpu::BlasGeometrySizeDescriptors::AABBs {
                descriptors: items
                    .iter()
                    .map(|v| aabb_size(g, v.v))
                    .collect::<Result<_, _>>()?,
            },
        };
        let raw = checked(g, &c, || {
            c.context.device.create_blas(
                &wgpu::CreateBlasDescriptor {
                    label: Some(&label),
                    flags,
                    update_mode,
                },
                sizes.clone(),
            )
        });
        let blas = Arc::new(Blas {
            raw: Mutex::new(Some(raw)),
            sizes,
        });
        c.track_destroyable(blas.clone());
        Ok(wrap_labeled(
            g,
            Kind::Blas,
            Some(c),
            Resource::Blas(blas),
            &label,
        ))
    })
}

#[redjs::host_fn]
unsafe fn create_tlas(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        require(g, &c)?;
        let d = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, d.v, "label")?.v, "")?;
        let max_instances = uint(g, compute::required(g, d.v, "maxInstances")?.v, 0)?;
        let flags = structure_flags(g, field(g, d.v, "flags")?.v)?;
        let update_mode = update_mode(g, field(g, d.v, "updateMode")?.v)?;
        let invalid = max_instances > c.limits.max_tlas_instance_count;
        let raw = if invalid {
            validation(g, &c, "maxInstances exceeds maxTlasInstanceCount");
            // wgpu-core refuses USE_TRANSFORM on a TLAS: an invalid one, without allocating
            // wgpu's instance list for the requested size.
            backend::scoped(&c.context.device, || {
                c.context.device.create_tlas(&wgpu::CreateTlasDescriptor {
                    label: Some(&label),
                    max_instances: 0,
                    flags: wgpu::AccelerationStructureFlags::USE_TRANSFORM,
                    update_mode,
                })
            })
            .0
        } else {
            checked(g, &c, || {
                c.context.device.create_tlas(&wgpu::CreateTlasDescriptor {
                    label: Some(&label),
                    max_instances,
                    flags,
                    update_mode,
                })
            })
        };
        let tlas = Arc::new(Tlas {
            raw: Mutex::new(Some(raw)),
            max_instances,
            invalid,
        });
        c.track_destroyable(tlas.clone());
        Ok(wrap_labeled(
            g,
            Kind::Tlas,
            Some(c),
            Resource::Tlas(tlas),
            &label,
        ))
    })
}

unsafe fn tlas_this(g: *mut c_void, cf: *mut c_void) -> Result<(Arc<Client>, Arc<Tlas>), ()> {
    let h = this(g, cf, Kind::Tlas)?;
    let c = client(g, &h)?;
    let Resource::Tlas(t) = h.resource else {
        unreachable!()
    };
    Ok((c, t))
}

#[redjs::host_fn]
unsafe fn max_instances(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Tlas)?;
        let Resource::Tlas(t) = h.resource else {
            unreachable!()
        };
        Ok(enc_f64(t.max_instances as f64))
    })
}

const IDENTITY: [f32; 12] = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0];

unsafe fn instance(
    g: *mut c_void,
    v: u64,
    c: &Arc<Client>,
) -> Result<Option<wgpu::TlasInstance>, ()> {
    let blas = owned(g, compute::required(g, v, "blas")?.v, Kind::Blas, c)?;
    let Resource::Blas(blas) = blas.resource else {
        unreachable!()
    };
    let transform_value = field(g, v, "transform")?;
    let mut transform = IDENTITY;
    if transform_value.v != UNDEF {
        let items = seq(g, transform_value.v)?;
        if items.len() != 12 {
            invalid(g, "transform is a 3x4 row-major matrix of 12 numbers")?;
        }
        for (out, item) in transform.iter_mut().zip(&items) {
            let n = to_number(g, item.v)?;
            if !n.is_finite() {
                invalid(g, "transform holds a non-finite number")?;
            }
            *out = n as f32;
        }
    }
    let mask = uint(g, field(g, v, "mask")?.v, 0xff)?;
    let Ok(mask) = u8::try_from(mask) else {
        invalid(g, "mask is an 8-bit value")?;
        unreachable!()
    };
    let flags = bits(
        g,
        field(g, v, "flags")?.v,
        wgpu::AccelerationStructureInstanceFlags::from_bits,
        "GPUAccelerationStructureInstanceFlags",
    )?;
    let custom_data = uint(g, field(g, v, "customData")?.v, 0)?;
    let raw = blas.raw.lock().unwrap();
    Ok(raw
        .as_ref()
        .map(|raw| wgpu::TlasInstance::new(raw, transform, custom_data, mask, 0, flags)))
}

#[redjs::host_fn]
unsafe fn set_instance(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, tlas) = tlas_this(g, cf)?;
        let index = uint(g, cf_arg(cf, 0), 0)?;
        let value = cf_arg(cf, 1);
        if index >= tlas.max_instances {
            return invalid(g, "Instance index is outside the TLAS").map(|_| UNDEF);
        }
        let new = if value == NULL || value == UNDEF {
            None
        } else {
            match instance(g, value, &c)? {
                Some(raw) => Some(raw),
                None => {
                    validation(g, &c, "setInstance with a destroyed GPUBlas");
                    return Ok(UNDEF);
                }
            }
        };
        let mut raw = tlas.raw.lock().unwrap();
        let slot = match raw.as_mut() {
            Some(raw) if !tlas.invalid => raw.get_mut_single(index as usize),
            _ => None,
        };
        let Some(slot) = slot else {
            drop(raw);
            validation(g, &c, "setInstance on a destroyed or invalid GPUTlas");
            return Ok(UNDEF);
        };
        *slot = new;
        Ok(UNDEF)
    })
}

struct TriangleInput {
    size: wgpu::BlasTriangleGeometrySizeDescriptor,
    vertex: Arc<buffer::Buffer>,
    first_vertex: u32,
    stride: u64,
    index: Option<(Arc<buffer::Buffer>, u32)>,
    transform: Option<(Arc<buffer::Buffer>, u64)>,
}

struct AabbInput {
    size: wgpu::BlasAABBGeometrySizeDescriptor,
    buffer: Arc<buffer::Buffer>,
    stride: u64,
    primitive_offset: u32,
}

enum Inputs {
    Triangles(Vec<TriangleInput>),
    Aabbs(Vec<AabbInput>),
}

unsafe fn buffer_of(
    g: *mut c_void,
    v: u64,
    c: &Arc<Client>,
    out: &mut Vec<Resource>,
) -> Result<Arc<buffer::Buffer>, ()> {
    let h = owned(g, v, Kind::Buffer, c)?;
    let Resource::Buffer(b) = h.resource else {
        unreachable!()
    };
    out.push(Resource::Buffer(b.clone()));
    Ok(b)
}

/// One `GPUBlasBuildEntry`: its geometries take their sizes from the BLAS's creation, with
/// `vertexCount`, `indexCount` or `primitiveCount` to build fewer.
unsafe fn build_entry(
    g: *mut c_void,
    v: u64,
    c: &Arc<Client>,
    out: &mut Vec<Resource>,
) -> Result<(Arc<Blas>, Inputs), ()> {
    let blas = owned(g, compute::required(g, v, "blas")?.v, Kind::Blas, c)?;
    let Resource::Blas(blas) = blas.resource else {
        unreachable!()
    };
    out.push(Resource::Blas(blas.clone()));
    let (triangles, items) = geometries(g, v)?;
    let inputs = match (&blas.sizes, triangles) {
        (wgpu::BlasGeometrySizeDescriptors::Triangles { descriptors }, true) => {
            if items.len() > descriptors.len() {
                invalid(g, "More geometries than the BLAS was created with")?;
            }
            let mut inputs = Vec::new();
            for (item, created) in items.iter().zip(descriptors) {
                let mut size = created.clone();
                if let Some(count) = optional_uint(g, item.v, "vertexCount")? {
                    size.vertex_count = count;
                }
                if let Some(count) = optional_uint(g, item.v, "indexCount")? {
                    size.index_count = Some(count);
                }
                let vertex = buffer_of(g, compute::required(g, item.v, "vertexBuffer")?.v, c, out)?;
                let stride = field(g, item.v, "vertexStride")?;
                let stride = if stride.v == UNDEF {
                    size.vertex_format.size()
                } else {
                    num(g, stride.v, 0)?
                };
                let index_buffer = field(g, item.v, "indexBuffer")?;
                let index = if index_buffer.v == UNDEF {
                    None
                } else {
                    Some((
                        buffer_of(g, index_buffer.v, c, out)?,
                        uint(g, field(g, item.v, "firstIndex")?.v, 0)?,
                    ))
                };
                let transform_buffer = field(g, item.v, "transformBuffer")?;
                let transform = if transform_buffer.v == UNDEF {
                    None
                } else {
                    Some((
                        buffer_of(g, transform_buffer.v, c, out)?,
                        num(g, field(g, item.v, "transformBufferOffset")?.v, 0)?,
                    ))
                };
                inputs.push(TriangleInput {
                    size,
                    vertex,
                    first_vertex: uint(g, field(g, item.v, "firstVertex")?.v, 0)?,
                    stride,
                    index,
                    transform,
                });
            }
            Inputs::Triangles(inputs)
        }
        (wgpu::BlasGeometrySizeDescriptors::AABBs { descriptors }, false) => {
            if items.len() > descriptors.len() {
                invalid(g, "More geometries than the BLAS was created with")?;
            }
            let mut inputs = Vec::new();
            for (item, created) in items.iter().zip(descriptors) {
                let mut size = created.clone();
                if let Some(count) = optional_uint(g, item.v, "primitiveCount")? {
                    size.primitive_count = count;
                }
                inputs.push(AabbInput {
                    size,
                    buffer: buffer_of(g, compute::required(g, item.v, "aabbBuffer")?.v, c, out)?,
                    stride: num(
                        g,
                        field(g, item.v, "stride")?.v,
                        wgpu::AABB_GEOMETRY_MIN_STRIDE,
                    )?,
                    primitive_offset: uint(g, field(g, item.v, "primitiveOffset")?.v, 0)?,
                });
            }
            Inputs::Aabbs(inputs)
        }
        _ => {
            invalid(
                g,
                "A BLAS is built from the kind of geometry it was created with",
            )?;
            unreachable!()
        }
    };
    Ok((blas, inputs))
}

#[redjs::host_fn]
unsafe fn build(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(encoder) = h.resource else {
            unreachable!()
        };
        require(g, &c)?;
        let mut resources = Vec::new();
        let mut plans = Vec::new();
        for v in seq(g, cf_arg(cf, 0))? {
            plans.push(build_entry(g, v.v, &c, &mut resources)?);
        }
        let mut tlases: Vec<Arc<Tlas>> = Vec::new();
        for v in seq(g, cf_arg(cf, 1))? {
            let t = owned(g, v.v, Kind::Tlas, &c)?;
            let Resource::Tlas(t) = t.resource else {
                unreachable!()
            };
            resources.push(Resource::Tlas(t.clone()));
            if !tlases.iter().any(|x| Arc::ptr_eq(x, &t)) {
                tlases.push(t);
            }
        }
        let mut blases: Vec<&Arc<Blas>> = Vec::new();
        for (blas, _) in &plans {
            if !blases.iter().any(|x| Arc::ptr_eq(x, blas)) {
                blases.push(blas);
            }
        }
        let blas_guards: Vec<_> = blases.iter().map(|b| b.raw.lock().unwrap()).collect();
        let guards: Vec<_> = tlases.iter().map(|t| t.raw.lock().unwrap()).collect();
        if blas_guards.iter().any(|b| b.is_none()) || guards.iter().any(|t| t.is_none()) {
            drop((blas_guards, guards));
            validation(
                g,
                &c,
                "buildAccelerationStructures with a destroyed GPUBlas or GPUTlas",
            );
            return Ok(UNDEF);
        }
        let raw_blas = |blas: &Arc<Blas>| {
            let i = blases.iter().position(|x| Arc::ptr_eq(x, blas)).unwrap();
            blas_guards[i].as_ref().unwrap()
        };
        let entries: Vec<_> = plans
            .iter()
            .map(|(blas, inputs)| wgpu::BlasBuildEntry {
                blas: raw_blas(blas),
                geometry: match inputs {
                    Inputs::Triangles(list) => wgpu::BlasGeometries::TriangleGeometries(
                        list.iter()
                            .map(|t| wgpu::BlasTriangleGeometry {
                                size: &t.size,
                                vertex_buffer: &t.vertex.raw,
                                first_vertex: t.first_vertex,
                                vertex_stride: t.stride,
                                index_buffer: t.index.as_ref().map(|(b, _)| &*b.raw),
                                first_index: t.index.as_ref().map(|(_, first)| *first),
                                transform_buffer: t.transform.as_ref().map(|(b, _)| &*b.raw),
                                transform_buffer_offset: t
                                    .transform
                                    .as_ref()
                                    .map(|(_, offset)| *offset),
                            })
                            .collect(),
                    ),
                    Inputs::Aabbs(list) => wgpu::BlasGeometries::AabbGeometries(
                        list.iter()
                            .map(|a| wgpu::BlasAabbGeometry {
                                size: &a.size,
                                stride: a.stride,
                                aabb_buffer: &a.buffer.raw,
                                primitive_offset: a.primitive_offset,
                            })
                            .collect(),
                    ),
                },
            })
            .collect();
        compute::retain_encoder(&encoder, &resources);
        compute::with_encoder_now(g, &c, &encoder, |e| {
            e.build_acceleration_structures(&entries, guards.iter().flat_map(|t| t.as_ref()))
        })?;
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn destroy_blas(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Blas)?;
        let Resource::Blas(b) = h.resource else {
            unreachable!()
        };
        backend::Destroy::destroy(&*b);
        Ok(UNDEF)
    })
}

#[redjs::host_fn]
unsafe fn destroy_tlas(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Tlas)?;
        let Resource::Tlas(t) = h.resource else {
            unreachable!()
        };
        backend::Destroy::destroy(&*t);
        Ok(UNDEF)
    })
}

pub(super) unsafe fn install(g: *mut c_void) {
    class(
        g,
        Kind::Blas,
        "GPUBlas",
        &[("destroy", 0, destroy_blas)],
        &[],
    );
    class(
        g,
        Kind::Tlas,
        "GPUTlas",
        &[
            ("setInstance", 2, set_instance),
            ("destroy", 0, destroy_tlas),
        ],
        &[("maxInstances", max_instances)],
    );
    method(g, Kind::Device, "createBlas", 1, create_blas);
    method(g, Kind::Device, "createTlas", 1, create_tlas);
    method(g, Kind::Encoder, "buildAccelerationStructures", 2, build);
    constants(
        g,
        "GPUAccelerationStructureFlags",
        &[
            ("ALLOW_UPDATE", 1),
            ("PREFER_FAST_TRACE", 4),
            ("PREFER_FAST_BUILD", 8),
            ("LOW_MEMORY", 16),
            ("USE_TRANSFORM", 32),
        ],
    );
    constants(
        g,
        "GPUAccelerationStructureGeometryFlags",
        &[("OPAQUE", 1), ("NO_DUPLICATE_ANY_HIT_INVOCATION", 2)],
    );
    constants(
        g,
        "GPUAccelerationStructureInstanceFlags",
        &[
            ("FRONT_FACE_CCW", 1),
            ("FORCE_OPAQUE", 2),
            ("FORCE_NO_OPAQUE", 4),
        ],
    );
}
