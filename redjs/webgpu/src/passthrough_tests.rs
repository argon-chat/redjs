use super::*;

fn loc(location: u32, ty: &str) -> Io {
    Io::Location {
        location,
        ty: ty.into(),
        interpolate: None,
        blend_src: None,
    }
}

fn builtin(name: &str, ty: &str) -> Io {
    Io::Builtin {
        name: name.into(),
        ty: ty.into(),
    }
}

fn entry(stage: Stage, inputs: Vec<Io>, outputs: Vec<Io>) -> EntryInterface {
    EntryInterface {
        name: "main".into(),
        stage,
        inputs,
        outputs,
        workgroup_size: None,
        workgroup_storage: None,
    }
}

fn target(format: wgpu::TextureFormat) -> Option<wgpu::ColorTargetState> {
    Some(wgpu::ColorTargetState {
        format,
        blend: None,
        write_mask: wgpu::ColorWrites::ALL,
    })
}

const ATTRIBUTES: [wgpu::VertexAttribute; 2] = [
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x2,
        offset: 0,
        shader_location: 0,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Uint32,
        offset: 8,
        shader_location: 1,
    },
];

fn buffers() -> Vec<Option<wgpu::VertexBufferLayout<'static>>> {
    vec![Some(wgpu::VertexBufferLayout {
        array_stride: 12,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &ATTRIBUTES,
    })]
}

fn vs() -> EntryInterface {
    entry(
        Stage::Vertex,
        vec![
            loc(0, "vec2<f32>"),
            loc(1, "u32"),
            builtin("vertex_index", "u32"),
        ],
        vec![
            builtin("position", "vec4<f32>"),
            loc(0, "vec4<f32>"),
            loc(2, "f32"),
        ],
    )
}

fn fs() -> EntryInterface {
    entry(
        Stage::Fragment,
        vec![builtin("position", "vec4<f32>"), loc(0, "vec4<f32>")],
        vec![loc(0, "vec4<f32>")],
    )
}

fn check(
    vs: &EntryInterface,
    fs: Option<&EntryInterface>,
    buffers: &[Option<wgpu::VertexBufferLayout>],
    targets: &[Option<wgpu::ColorTargetState>],
) -> Result<(), String> {
    check_render(
        vs,
        fs,
        &RenderCheck {
            buffers,
            targets,
            topology: wgpu::PrimitiveTopology::TriangleList,
            depth_stencil: None,
            alpha_to_coverage: false,
        },
        &wgpu::Limits::default(),
    )
}

#[test]
fn a_matching_render_pipeline_passes() {
    let targets = [target(wgpu::TextureFormat::Rgba8Unorm)];
    assert_eq!(check(&vs(), Some(&fs()), &buffers(), &targets), Ok(()));
    assert_eq!(check(&vs(), None, &buffers(), &[]), Ok(()));
}

#[test]
fn vertex_attributes_must_feed_exactly_the_inputs() {
    let targets = [target(wgpu::TextureFormat::Rgba8Unorm)];
    assert!(check(&vs(), Some(&fs()), &[], &targets).is_err());
    let wrong_kind = [
        ATTRIBUTES[0],
        wgpu::VertexAttribute {
            format: wgpu::VertexFormat::Float32,
            ..ATTRIBUTES[1]
        },
    ];
    let b = [Some(wgpu::VertexBufferLayout {
        array_stride: 12,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wrong_kind,
    })];
    assert!(check(&vs(), Some(&fs()), &b, &targets).is_err());
    let twice = [ATTRIBUTES[0], ATTRIBUTES[1], ATTRIBUTES[1]];
    let b = [Some(wgpu::VertexBufferLayout {
        array_stride: 12,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &twice,
    })];
    assert!(check(&vs(), Some(&fs()), &b, &targets).is_err());
}

#[test]
fn the_fragment_stage_must_read_what_the_vertex_stage_writes() {
    let targets = [target(wgpu::TextureFormat::Rgba8Unorm)];
    let mut f = fs();
    f.inputs.push(loc(1, "vec4<f32>"));
    assert!(check(&vs(), Some(&f), &buffers(), &targets).is_err());
    let mut f = fs();
    f.inputs[1] = loc(2, "vec2<f32>");
    assert!(check(&vs(), Some(&f), &buffers(), &targets).is_err());
    let mut f = fs();
    f.inputs[1] = Io::Location {
        location: 0,
        ty: "vec4<f32>".into(),
        interpolate: Some("flat".into()),
        blend_src: None,
    };
    assert!(check(&vs(), Some(&f), &buffers(), &targets).is_err());
}

#[test]
fn color_targets_must_take_the_outputs() {
    let ok = |targets: &[Option<wgpu::ColorTargetState>], out: &str| {
        let mut f = fs();
        f.outputs = vec![loc(0, out)];
        check(&vs(), Some(&f), &buffers(), targets).is_ok()
    };
    assert!(!ok(&[target(wgpu::TextureFormat::Rgba8Uint)], "vec4<f32>"));
    assert!(!ok(&[target(wgpu::TextureFormat::Rgba8Unorm)], "vec2<f32>"));
    assert!(ok(&[target(wgpu::TextureFormat::R8Unorm)], "f32"));
    assert!(ok(&[target(wgpu::TextureFormat::Rg8Unorm)], "vec4<f32>"));
    assert!(!ok(
        &[None, target(wgpu::TextureFormat::Rgba8Unorm)],
        "vec4<f32>"
    ));
    let masked = Some(wgpu::ColorTargetState {
        write_mask: wgpu::ColorWrites::empty(),
        ..target(wgpu::TextureFormat::Rgba8Unorm).unwrap()
    });
    assert!(ok(
        &[target(wgpu::TextureFormat::Rgba8Unorm), masked],
        "vec4<f32>"
    ));
    let alpha = [Some(wgpu::ColorTargetState {
        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
        ..target(wgpu::TextureFormat::Rg8Unorm).unwrap()
    })];
    assert!(!ok(&alpha, "vec2<f32>"));
    assert!(ok(&alpha, "vec4<f32>"));
}

#[test]
fn what_the_checks_do_not_cover_goes_to_wgsl() {
    let targets = [target(wgpu::TextureFormat::Rgba8Unorm)];
    let mut f = fs();
    f.outputs.push(builtin("frag_depth", "f32"));
    assert!(check(&vs(), Some(&f), &buffers(), &targets).is_err());
    let mut v = vs();
    v.outputs.push(builtin("clip_distances", "array<f32, 1>"));
    assert!(check(&v, Some(&fs()), &buffers(), &targets).is_err());
    assert!(check(&fs(), Some(&fs()), &buffers(), &targets).is_err());
    let dual = [Some(wgpu::ColorTargetState {
        blend: Some(wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Src1,
                dst_factor: wgpu::BlendFactor::Zero,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent::REPLACE,
        }),
        ..target(wgpu::TextureFormat::Rgba8Unorm).unwrap()
    })];
    assert!(check(&vs(), Some(&fs()), &buffers(), &dual).is_err());
    let coverage = check_render(
        &vs(),
        Some(&fs()),
        &RenderCheck {
            buffers: &buffers(),
            targets: &targets,
            topology: wgpu::PrimitiveTopology::TriangleList,
            depth_stencil: None,
            alpha_to_coverage: true,
        },
        &wgpu::Limits::default(),
    );
    assert!(coverage.is_err());
}

#[test]
fn point_lists_take_one_inter_stage_variable() {
    let limits = wgpu::Limits {
        max_inter_stage_shader_variables: 3,
        ..Default::default()
    };
    let run = |topology| {
        check_render(
            &vs(),
            None,
            &RenderCheck {
                buffers: &buffers(),
                targets: &[],
                topology,
                depth_stencil: None,
                alpha_to_coverage: false,
            },
            &limits,
        )
    };
    assert!(run(wgpu::PrimitiveTopology::TriangleList).is_ok());
    assert!(run(wgpu::PrimitiveTopology::PointList).is_err());
}

#[test]
fn compute_needs_a_known_workgroup_within_the_limits() {
    let limits = wgpu::Limits::default();
    let mut cs = entry(Stage::Compute, vec![], vec![]);
    cs.workgroup_size = Some([8, 8, 1]);
    cs.workgroup_storage = Some(1024);
    assert_eq!(check_compute(&cs, &limits), Ok(()));
    cs.workgroup_storage = None;
    assert!(check_compute(&cs, &limits).is_err());
    cs.workgroup_storage = Some(u64::from(limits.max_compute_workgroup_storage_size) + 1);
    assert!(check_compute(&cs, &limits).is_err());
    cs.workgroup_storage = Some(0);
    cs.workgroup_size = Some([32, 32, 1]);
    assert!(check_compute(&cs, &limits).is_err());
    cs.workgroup_size = None;
    assert!(check_compute(&cs, &limits).is_err());
}

#[test]
fn blob_keys_match_the_pipeline_facts() {
    let b = buffers();
    let facts = Facts {
        fragment_inputs: Some(vec![0]),
        multisampled: true,
        buffers: &b,
        points: false,
    };
    assert!(key_matches(&BlobKey::Any, &facts));
    assert!(key_matches(&BlobKey::FragmentInputs(Some(vec![0])), &facts));
    assert!(!key_matches(&BlobKey::FragmentInputs(None), &facts));
    assert!(!key_matches(&BlobKey::Multisampled(false), &facts));
    let mut reversed = ATTRIBUTES.to_vec();
    reversed.reverse();
    let metal = |points| BlobKey::MetalVertex {
        buffers: vec![Some(shader_set::VertexBufferKey {
            array_stride: 12,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: ATTRIBUTES.to_vec(),
        })],
        points,
    };
    assert!(key_matches(&metal(false), &facts));
    assert!(!key_matches(&metal(true), &facts));
    let swapped = [
        Some(wgpu::VertexBufferLayout {
            array_stride: 12,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &reversed,
        }),
        Some(wgpu::VertexBufferLayout {
            array_stride: 0,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[],
        }),
        None,
    ];
    let facts = Facts {
        buffers: &swapped,
        ..facts
    };
    assert!(key_matches(&metal(false), &facts));
}

/// SPIR-V facts as redslangc reports them for wgpu's own options, capabilities last.
fn spirv_facts(v: &str, caps: &[&str]) -> Vec<(String, Fact)> {
    let text = |k: &str, v: &str| (k.to_string(), Fact::Text(v.into()));
    let flag = |k: &str, v: bool| (k.to_string(), Fact::Flag(v));
    vec![
        text("index-bounds-checks", "restrict"),
        text("buffer-bounds-checks", "restrict"),
        text("image-load-bounds-checks", "restrict"),
        text("zero-initialize-workgroup-memory", "polyfill"),
        flag("force-loop-bounding", true),
        flag("int-div-checks", true),
        text("version", v),
        (
            "capabilities".to_string(),
            Fact::List(caps.iter().map(|c| c.to_string()).collect()),
        ),
    ]
}

#[test]
fn spirv_blobs_need_the_runtime_checks_of_the_wgsl_path() {
    let none = wgpu::Features::empty();
    let all = wgpu::DownlevelFlags::all();
    let with = |k: &str, f: Fact| {
        let mut facts = spirv_facts("1.0", &["Shader"]);
        facts.iter_mut().find(|(n, _)| n == k).unwrap().1 = f;
        spirv_fits(&facts, none, all)
    };
    assert!(with(
        "zero-initialize-workgroup-memory",
        Fact::Text("native".into())
    )
    .is_err());
    assert!(with(
        "zero-initialize-workgroup-memory",
        Fact::Text("none".into())
    )
    .is_err());
    assert!(with("force-loop-bounding", Fact::Flag(false)).is_err());
    assert!(with("int-div-checks", Fact::Flag(false)).is_err());
    let mut missing = spirv_facts("1.0", &["Shader"]);
    missing.retain(|(n, _)| n != "int-div-checks");
    assert!(spirv_fits(&missing, none, all).is_err());
}

#[test]
fn spirv_versions_and_capabilities_follow_the_device() {
    let facts = spirv_facts;
    let none = wgpu::Features::empty();
    let all = wgpu::DownlevelFlags::all();
    assert!(spirv_fits(&facts("1.0", &["Shader"]), none, all).is_ok());
    assert!(spirv_fits(&facts("1.3", &["Shader"]), none, all).is_err());
    assert!(spirv_fits(&facts("1.3", &["Shader"]), wgpu::Features::SUBGROUP, all).is_ok());
    assert!(spirv_fits(&facts("1.5", &["Shader"]), wgpu::Features::all(), all).is_err());
    assert!(spirv_fits(&facts("1.0", &["SampledCubeArray"]), none, all).is_ok());
    let flat = wgpu::DownlevelFlags::empty();
    assert!(spirv_fits(&facts("1.0", &["SampledCubeArray"]), none, flat).is_err());
    assert!(spirv_fits(&facts("1.0", &["GroupNonUniformBallot"]), none, all).is_err());
    assert!(spirv_fits(&facts("1.0", &["RayQueryKHR"]), wgpu::Features::all(), all).is_err());
    let all_facts = facts("1.0", &[]);
    assert!(spirv_fits(&all_facts[..all_facts.len() - 1], none, all).is_err());
    let mut unchecked = facts("1.0", &["Shader"]);
    unchecked[1].1 = Fact::Text("unchecked".into());
    assert!(spirv_fits(&unchecked, none, all).is_err());
}

#[test]
fn naga_capabilities_need_the_device_to_have_them() {
    let none = wgpu::DownlevelFlags::empty();
    assert!(!capability_fits("SUBGROUP", wgpu::Features::empty(), none));
    assert!(capability_fits("SUBGROUP", wgpu::Features::SUBGROUP, none));
    assert!(capability_fits(
        "CUBE_ARRAY_TEXTURES",
        wgpu::Features::empty(),
        wgpu::DownlevelFlags::CUBE_ARRAY_TEXTURES
    ));
    assert!(!capability_fits(
        "RAY_QUERY",
        wgpu::Features::all(),
        wgpu::DownlevelFlags::all()
    ));
}

#[test]
fn frag_depth_needs_an_attachment_with_a_depth_aspect() {
    let targets = [target(wgpu::TextureFormat::Rgba8Unorm)];
    let mut f = fs();
    f.outputs.push(builtin("frag_depth", "f32"));
    let run = |format| {
        check_render(
            &vs(),
            Some(&f),
            &RenderCheck {
                buffers: &buffers(),
                targets: &targets,
                topology: wgpu::PrimitiveTopology::TriangleList,
                depth_stencil: format,
                alpha_to_coverage: false,
            },
            &wgpu::Limits::default(),
        )
    };
    assert!(run(None).is_err());
    assert!(run(Some(wgpu::TextureFormat::Stencil8)).is_err());
    assert!(run(Some(wgpu::TextureFormat::Depth24PlusStencil8)).is_ok());
    assert!(run(Some(wgpu::TextureFormat::Depth32Float)).is_ok());
}

#[test]
fn types_a_reflection_spells_wrong_are_refused_without_a_panic() {
    for ty in ["vec", "vecé<f32>", "vec4", "vec4<f32", "vec9<f32>", "", "é"] {
        assert_eq!(numeric(ty), None, "{ty}");
    }
    let mut v = vs();
    v.inputs[0] = loc(0, "vec");
    let targets = [target(wgpu::TextureFormat::Rgba8Unorm)];
    assert!(check(&v, Some(&fs()), &buffers(), &targets).is_err());
    let mut f = fs();
    f.outputs = vec![loc(0, "vecé")];
    assert!(check(&vs(), Some(&f), &buffers(), &targets).is_err());
}

fn storage(min: Option<u64>, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: false },
            has_dynamic_offset: false,
            min_binding_size: min.and_then(std::num::NonZeroU64::new),
        },
        count: None,
    }
}

fn shape(entry: wgpu::BindGroupLayoutEntry, immediate_size: u32) -> LayoutShape {
    LayoutShape {
        groups: vec![Arc::from(vec![entry])],
        immediate_size,
    }
}

fn compute_blobs(backend: Backend, code: Vec<u8>) -> Blobs {
    let mut main = entry(Stage::Compute, vec![], vec![]);
    main.workgroup_size = Some([1, 1, 1]);
    main.workgroup_storage = Some(0);
    Blobs {
        header: BlobHeader {
            naga: NAGA_VERSION.into(),
            binding_scheme: BINDING_SCHEME,
            capabilities: vec![],
            facts: vec![],
        },
        entry_points: vec![main],
        blobs: vec![shader_set::Blob {
            entry_point: "main".into(),
            backend,
            key: BlobKey::Any,
            function: "main".into(),
            file: "set.main.blob".into(),
        }],
        read: Arc::new(move |_| Some(code.clone())),
    }
}

const WGSL: &str = "@group(0) @binding(0) var<storage, read_write> out: array<u32>;\n\
    @compute @workgroup_size(1) fn main() { out[0] = 7u; }";

fn set_shader(layout: LayoutShape) -> compute::Shader {
    let set = SetBlobs::new(
        "set",
        compute_blobs(Backend::Spirv, vec![]),
        Arc::new(layout),
    )
    .expect("the set takes its blobs");
    compute::Shader::deferred(
        "set",
        Arc::from(WGSL),
        wgpu::Features::empty(),
        Some(Arc::new(set)),
    )
}

/// The plan of a compute pipeline on a device that runs SPIR-V blobs.
fn plan_compute(
    shader: &compute::Shader,
    layout: Option<&LayoutShape>,
    constants: bool,
) -> Result<Plan, Option<String>> {
    let facts = Facts {
        fragment_inputs: None,
        multisampled: false,
        buffers: &[],
        points: false,
    };
    let stage = StageRef {
        shader,
        entry: Some("main"),
        constants,
    };
    plan(
        layout,
        |_| Ok(Backend::Spirv),
        &[(stage, Stage::Compute)],
        &facts,
        |e| check_compute(e[0], &wgpu::Limits::default()),
    )
}

#[test]
fn only_the_sets_own_layout_without_constants_runs_blobs() {
    let own = || shape(storage(Some(4), wgpu::ShaderStages::COMPUTE), 0);
    let shader = set_shader(own());
    assert!(plan_compute(&shader, Some(&own()), false).is_ok());
    let other_visibility = shape(storage(Some(4), wgpu::ShaderStages::all()), 0);
    let other_size = shape(storage(Some(8), wgpu::ShaderStages::COMPUTE), 0);
    let immediates = shape(storage(Some(4), wgpu::ShaderStages::COMPUTE), 16);
    for layout in [&other_visibility, &other_size, &immediates] {
        assert!(matches!(
            plan_compute(&shader, Some(layout), false),
            Err(Some(_))
        ));
    }
    assert!(matches!(plan_compute(&shader, None, false), Err(Some(_))));
    assert!(matches!(
        plan_compute(&shader, Some(&own()), true),
        Err(Some(_))
    ));
    let plain = compute::Shader::deferred("plain", Arc::from(WGSL), wgpu::Features::empty(), None);
    assert!(matches!(
        plan_compute(&plain, Some(&own()), false),
        Err(None)
    ));

    let plan = plan_compute(&shader, Some(&own()), false).unwrap_or_else(|_| unreachable!());
    shader
        .set
        .as_ref()
        .unwrap()
        .refused
        .lock()
        .unwrap()
        .insert(plan.key());
    assert!(matches!(
        plan_compute(&shader, Some(&own()), false),
        Err(Some(_))
    ));
}

#[test]
fn a_layout_with_an_unsized_buffer_runs_its_wgsl() {
    let blobs = compute_blobs(Backend::Spirv, vec![]);
    let layout = shape(storage(None, wgpu::ShaderStages::COMPUTE), 0);
    assert!(SetBlobs::new("set", blobs, Arc::new(layout)).is_none());
}

/// Every module redjs links names the naga of the wgpu it links: blobs from any other run from WGSL.
#[test]
fn naga_version_is_the_one_wgpu_links() {
    let mut dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let lock = loop {
        let candidate = dir.join("Cargo.lock");
        if candidate.exists() {
            break std::fs::read_to_string(candidate).unwrap();
        }
        assert!(dir.pop(), "no Cargo.lock above the crate");
    };
    let packages: Vec<(String, String, Vec<String>)> = lock
        .split("[[package]]")
        .skip(1)
        .map(|p| {
            let field = |k: &str| {
                p.lines()
                    .find_map(|l| l.strip_prefix(&format!("{k} = \"")))
                    .map(|v| v.trim_end_matches('"').to_string())
                    .unwrap_or_default()
            };
            let deps = p
                .split_once("dependencies = [")
                .map(|(_, d)| d.split(']').next().unwrap_or(""))
                .unwrap_or("")
                .lines()
                .map(|l| l.trim().trim_matches(|c| c == '"' || c == ',').to_string())
                .filter(|l| !l.is_empty())
                .collect();
            (field("name"), field("version"), deps)
        })
        .collect();
    let resolve = |dep: &str| {
        let mut parts = dep.split(' ');
        let (name, version) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        packages
            .iter()
            .find(|(n, v, _)| n == name && (version.is_empty() || v == version))
            .unwrap_or_else(|| panic!("{dep} is not in Cargo.lock"))
    };
    let mut package = resolve(env!("CARGO_PKG_NAME"));
    for next in ["wgpu", "wgpu-core", "naga"] {
        let dep = package
            .2
            .iter()
            .find(|d| d.split(' ').next() == Some(next))
            .unwrap_or_else(|| panic!("{} does not depend on {next}", package.0));
        package = resolve(dep);
    }
    assert_eq!(package.1, NAGA_VERSION);
}

#[test]
fn a_blob_the_device_refuses_leaves_a_valid_wgsl_pipeline_and_no_error() {
    let host = crate::tests::HostGuard::new();
    let device = host.gpu.device.clone();
    if !device
        .features()
        .contains(wgpu::Features::PASSTHROUGH_SHADERS)
    {
        return;
    }
    let backend = match host.gpu.adapter.get_info().backend {
        wgpu::Backend::Dx12 => Backend::Dxil,
        wgpu::Backend::Metal => Backend::Metallib,
        _ => return,
    };
    let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[storage(Some(4), wgpu::ShaderStages::COMPUTE)],
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(&bgl)],
        immediate_size: 0,
    });
    // A container header and nothing a driver can run: the runtime refuses it at pipeline creation.
    let garbage = b"DXBC\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x01\0\0\0\x20\0\0\0\0\0\0\0".to_vec();
    let set = SetBlobs::new(
        "garbage",
        compute_blobs(backend, garbage),
        Arc::new(shape(storage(Some(4), wgpu::ShaderStages::COMPUTE), 0)),
    )
    .unwrap();
    let shader = compute::Shader::deferred(
        "garbage",
        Arc::from(WGSL),
        wgpu::Features::empty(),
        Some(Arc::new(set)),
    );
    let plan = Plan {
        stages: vec![Planned {
            shader: shader.clone(),
            blob: 0,
        }],
    };
    let key = plan.key();
    let build = |module: &wgpu::ShaderModule, entry: &str| {
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: Some(&layout),
            module,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache: None,
        })
    };
    let fallbacks = shader_set::stats().fallbacks;
    let ((pipeline, fallback), outer) = backend::scoped(&device, || {
        make(
            &device,
            Some(plan),
            true,
            |m| build(&m[0].module, &m[0].function),
            || build(&shader.wgsl(&device), "main"),
        )
    });
    assert!(outer.is_none(), "an error left the blob attempt: {outer:?}");
    let fallback = fallback.expect("the device took a garbage blob");
    assert!(fallback.refuse.is_some(), "{}", fallback.line);
    settle(Some(fallback));
    assert!(shader_set::stats().fallbacks > fallbacks);
    assert!(shader
        .set
        .as_ref()
        .unwrap()
        .refused
        .lock()
        .unwrap()
        .contains(&key));
    let (_, error) = backend::scoped(&device, || pipeline.get_bind_group_layout(0));
    assert!(error.is_none(), "the WGSL pipeline is not valid: {error:?}");
}

#[test]
fn host_features_never_cost_a_client_the_shared_device() {
    let host = crate::tests::HostGuard::new();
    let adapter = backend::Adapter {
        raw: host.gpu.adapter.clone(),
        shared: Some(host.gpu.clone()),
    };
    // What a default `requestDevice()` asks for.
    let features = wgpu::Features::CORE_FEATURES_AND_LIMITS;
    let context =
        pollster::block_on(adapter.request_device(features, host.gpu.device.limits())).unwrap();
    assert!(Arc::ptr_eq(&context, &host.gpu));
    let have = host.gpu.adapter.features() & backend::HOST_FEATURES;
    assert_eq!(host.gpu.device.features() & backend::HOST_FEATURES, have);
}
