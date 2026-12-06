//! A precompiled shader set: one validated module with the bind group and pipeline layouts its
//! reflection gives, and bind groups made by the names of the shader's fields.
use super::*;
use std::num::NonZeroU64;

/// A shader set as the embedder read it: WGSL and its bind groups, in the order of their indices.
pub struct SetSource {
    pub label: String,
    pub wgsl: String,
    pub groups: Vec<SetGroup>,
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
        let raw = checked(g, &c, || {
            c.context
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(&set.label),
                    source: wgpu::ShaderSource::Wgsl(wgsl::for_device(&source, c.features)),
                })
        });
        let module = Val::new(
            g,
            wrap_labeled(
                g,
                Kind::Shader,
                Some(c.clone()),
                Resource::Shader(compute::Shader::new(raw, source)),
                &set.label,
            ),
        );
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
            layouts.push(checked(g, &c, || {
                c.context
                    .device
                    .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some(&label),
                        entries: &entries,
                    })
            }));
        }
        let refs: Vec<_> = layouts.iter().map(Some).collect();
        let pipeline = checked(g, &c, || {
            c.context
                .device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some(&set.label),
                    bind_group_layouts: &refs,
                    immediate_size: 0,
                })
        });
        let by_name = Val::new(g, new_object(g, UNDEF));
        let mut loaded = Vec::with_capacity(set.groups.len());
        for group in set.groups {
            let layout = layouts[group.index as usize].clone();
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
                layout,
                entries: group.entries,
            });
        }
        let pipeline = Val::new(
            g,
            wrap_labeled(
                g,
                Kind::PipelineLayout,
                Some(c.clone()),
                Resource::PipelineLayout(pipeline),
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
