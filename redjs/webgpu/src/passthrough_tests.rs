use super::*;

fn any_model(backend: Backend) -> Fit {
    Fit {
        backend,
        shader_model: None,
    }
}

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
        bindings: Some(vec![]),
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
    assert!(spirv_fits(&facts("1.0", &["RayQueryKHR"]), none, all).is_err());
    let ray = wgpu::Features::EXPERIMENTAL_RAY_QUERY;
    assert!(spirv_fits(&facts("1.0", &["RayQueryKHR"]), ray, all).is_ok());
    assert!(spirv_fits(
        &facts("1.0", &["RayTracingKHR"]),
        wgpu::Features::all(),
        all
    )
    .is_err());
    let all_facts = facts("1.0", &[]);
    assert!(spirv_fits(&all_facts[..all_facts.len() - 1], none, all).is_err());
    let mut unchecked = facts("1.0", &["Shader"]);
    unchecked[1].1 = Fact::Text("unchecked".into());
    assert!(spirv_fits(&unchecked, none, all).is_err());
}

/// DXIL facts as redslangc reports them for wgpu-hal's options.
fn dxil_facts() -> Vec<(String, Fact)> {
    let flag = |k: &str, v: bool| (k.to_string(), Fact::Flag(v));
    vec![
        ("shader-model".into(), Fact::Text("6.0".into())),
        flag("16-bit-types", false),
        (
            "arguments".into(),
            Fact::List(DXC_ARGUMENTS.iter().map(|a| a.to_string()).collect()),
        ),
        flag("restrict-indexing", true),
        flag("zero-initialize-workgroup-memory", true),
        flag("force-loop-bounding", true),
        ("dxc".into(), Fact::Text("1.9".into())),
    ]
}

#[test]
fn dxil_blobs_need_the_shader_model_and_the_runtime_checks_of_the_wgsl_path() {
    let facts = dxil_facts();
    let six = [Some((6, 0))];
    assert!(dxil_fits(&facts, &[], &six, Some((6, 0))).is_ok());
    assert!(dxil_fits(&facts, &[], &six, Some((6, 9))).is_ok());
    assert!(dxil_fits(&facts, &[], &six, Some((5, 1))).is_err());
    assert!(dxil_fits(&facts, &[], &six, None).is_err());
    assert!(dxil_fits(&facts, &[], &[Some((6, 6))], Some((6, 5))).is_err());
    assert!(dxil_fits(&facts, &[], &[Some((6, 6))], Some((6, 6))).is_ok());
    assert!(dxil_fits(&facts, &[], &[Some((6, 0)), None], Some((6, 9))).is_err());

    // DXBC for 5.1 runs on every D3D12 device, compiled with wgpu-hal's FXC flags.
    let variants = [Some((5, 1)), Some((6, 0)), Some((6, 5))];
    assert!(dxil_fits(&facts, &[], &variants, Some((5, 1))).is_err());
    let mut fxc = dxil_facts();
    fxc.push((
        "fxc-flags".into(),
        Fact::List(FXC_FLAGS.iter().map(|a| a.to_string()).collect()),
    ));
    assert!(dxil_fits(&fxc, &[], &variants, Some((5, 1))).is_ok());
    fxc.retain(|(n, _)| n != "arguments");
    assert!(dxil_fits(&fxc, &[], &[Some((5, 1))], Some((6, 9))).is_ok());
    assert!(dxil_fits(&fxc, &[], &variants, Some((6, 9))).is_err());

    let with = |k: &str, f: Option<Fact>| {
        let mut facts = dxil_facts();
        match f {
            Some(f) => facts.iter_mut().find(|(n, _)| n == k).unwrap().1 = f,
            None => facts.retain(|(n, _)| n != k),
        }
        dxil_fits(&facts, &[], &six, Some((6, 9)))
    };
    for check in [
        "restrict-indexing",
        "zero-initialize-workgroup-memory",
        "force-loop-bounding",
    ] {
        assert!(with(check, Some(Fact::Flag(false))).is_err(), "{check}");
        assert!(with(check, None).is_err(), "{check}");
    }
    assert!(with("16-bit-types", Some(Fact::Flag(true))).is_err());
    let mut debug: Vec<String> = DXC_ARGUMENTS.iter().map(|a| a.to_string()).collect();
    debug.push("-Zi".into());
    assert!(with("arguments", Some(Fact::List(debug))).is_err());
    assert!(dxil_fits(&facts, &["SHADER_FLOAT16".into()], &six, Some((6, 9))).is_err());
}

#[test]
fn a_dx12_pipeline_runs_the_highest_shader_model_every_stage_has_a_blob_of() {
    let named = |name: &str, e: EntryInterface| EntryInterface {
        name: name.into(),
        ..e
    };
    let render = |models: &[(&str, (u8, u8))], device: (u8, u8)| {
        let blobs = models
            .iter()
            .map(|&(entry, model)| shader_set::Blob {
                entry_point: entry.into(),
                backend: Backend::Dxil,
                key: BlobKey::Any,
                function: entry.into(),
                file: format!("set.{entry}.sm{}{}.dxil", model.0, model.1),
                shader_model: Some(model),
            })
            .collect();
        let layout = Arc::new(LayoutShape {
            groups: vec![],
            immediate_size: 0,
        });
        let set = SetBlobs::new(
            "set",
            Blobs {
                header: compute_blobs(Backend::Dxil, vec![]).header,
                entry_points: vec![
                    named("vs", entry(Stage::Vertex, vec![], vec![])),
                    named("fs", entry(Stage::Fragment, vec![], vec![])),
                ],
                blobs,
                read: Arc::new(|_| None),
            },
            layout.clone(),
        )
        .unwrap();
        let shader = compute::Shader::deferred(
            "set",
            Arc::from(RENDER_WGSL),
            wgpu::Features::empty(),
            Some(Arc::new(set)),
        );
        let facts = Facts {
            fragment_inputs: Some(vec![]),
            multisampled: false,
            buffers: &[],
            points: false,
        };
        let stage = |entry| StageRef {
            shader: &shader,
            entry: Some(entry),
            constants: false,
        };
        let fit = Fit {
            backend: Backend::Dxil,
            shader_model: Some(device),
        };
        let plan = plan(
            Some(&*layout),
            |_| Ok(fit),
            &[(stage("vs"), Stage::Vertex), (stage("fs"), Stage::Fragment)],
            &facts,
            |_| Ok(()),
        );
        plan.ok().map(|p| p.key())
    };
    let all = [
        ("vs", (5, 1)),
        ("vs", (6, 0)),
        ("vs", (6, 5)),
        ("fs", (5, 1)),
        ("fs", (6, 0)),
        ("fs", (6, 5)),
    ];
    let key = |m: &str| Some(format!("set.vs.{m}.dxil\nset.fs.{m}.dxil"));
    assert_eq!(render(&all, (6, 8)), key("sm65"));
    assert_eq!(render(&all, (6, 4)), key("sm60"));
    assert_eq!(render(&all, (5, 1)), key("sm51"));
    assert_eq!(render(&all[..5], (6, 8)), key("sm60"));
    // FXC's DXBC and DXIL never meet in one pipeline.
    assert_eq!(render(&[("vs", (5, 1)), ("fs", (6, 0))], (6, 8)), None);
}

/// A set whose vertex stage writes locations 0, 1 and 2, with DXIL blobs for a fragment stage
/// reading location 0, and one file for a fragment stage reading all of them and for none.
fn vertex_blobs() -> SetBlobs {
    let mut vs = vs();
    vs.name = "vs".into();
    vs.outputs.push(loc(1, "vec2<f32>"));
    let blob = |key: BlobKey, file: &str| shader_set::Blob {
        file: file.into(),
        entry_point: "vs".into(),
        backend: Backend::Dxil,
        key,
        function: "vs".into(),
        shader_model: Some((6, 0)),
    };
    let blobs = Blobs {
        header: BlobHeader::default(),
        entry_points: vec![vs],
        blobs: vec![
            blob(BlobKey::FragmentInputs(Some(vec![0])), "set.vs.dxil"),
            blob(
                BlobKey::FragmentInputs(Some(vec![0, 1, 2])),
                "set.vs.1.dxil",
            ),
            blob(BlobKey::FragmentInputs(None), "set.vs.1.dxil"),
        ],
        read: Arc::new(|_| None),
    };
    SetBlobs {
        label: "set".into(),
        blobs,
        layout: Arc::new(shape(storage(Some(4), wgpu::ShaderStages::VERTEX), 0)),
        fit: OnceLock::new(),
        refused: Mutex::default(),
        refused_files: Mutex::default(),
    }
}

#[test]
fn a_dx12_vertex_blob_is_chosen_by_what_the_fragment_stage_reads() {
    let set = vertex_blobs();
    let chosen = |read: Option<&[u32]>| {
        let facts = Facts {
            fragment_inputs: read.map(<[u32]>::to_vec),
            multisampled: false,
            buffers: &[],
            points: false,
        };
        set.blob(Backend::Dxil, "vs", &facts, Some((6, 0)))
            .map(|i| set.blobs.blobs[i].key.clone())
    };
    let inputs = |l: &[u32]| Some(BlobKey::FragmentInputs(Some(l.to_vec())));
    assert_eq!(chosen(Some(&[0])), inputs(&[0]));
    assert_eq!(chosen(Some(&[0, 1, 2])), inputs(&[0, 1, 2]));
    assert_eq!(chosen(None), Some(BlobKey::FragmentInputs(None)));
    // Only the set the blob was trimmed to: anything else runs from WGSL.
    for read in [&[0, 1][..], &[], &[1], &[0, 2], &[0, 1, 2, 3]] {
        assert_eq!(chosen(Some(read)), None, "{read:?}");
    }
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
        wgpu::Features::SUBGROUP,
        none
    ));
    assert!(capability_fits(
        "RAY_QUERY",
        wgpu::Features::EXPERIMENTAL_RAY_QUERY,
        none
    ));
    assert!(capability_fits(
        "TEXTURE_AND_SAMPLER_BINDING_ARRAY_NON_UNIFORM_INDEXING",
        wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING,
        none
    ));
    assert!(!capability_fits(
        "NOT_A_CAPABILITY",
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
            shader_model: None,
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
        |_| Ok(any_model(Backend::Spirv)),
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

/// Metallib facts as redslangc reports them for MSL 2.4 and macOS 12.
fn metallib_facts() -> Vec<(String, Fact)> {
    let text = |k: &str, v: &str| (k.to_string(), Fact::Text(v.into()));
    let flag = |k: &str, v: bool| (k.to_string(), Fact::Flag(v));
    let arguments = [
        "-sdk",
        "macosx",
        "metal",
        "-std=macos-metal2.4",
        "-mmacosx-version-min=12.0",
        "-fpreserve-invariance",
    ];
    vec![
        text("msl", "2.4"),
        text("macos", "12.0"),
        (
            "arguments".into(),
            Fact::List(arguments.iter().map(|a| a.to_string()).collect()),
        ),
        text("index-bounds-checks", "restrict"),
        text("buffer-bounds-checks", "restrict"),
        text("image-load-bounds-checks", "restrict"),
        text("binding-array-bounds-checks", "unchecked"),
        flag("zero-initialize-workgroup-memory", true),
        flag("force-loop-bounding", true),
        flag("int-div-checks", true),
        flag("vertex-pulling", true),
    ]
}

#[test]
fn metallib_blobs_need_the_macos_they_were_built_for() {
    let facts = metallib_facts();
    assert!(metallib_fits(&facts, Some((12, 0))).is_ok());
    assert!(metallib_fits(&facts, Some((26, 4))).is_ok());
    assert!(metallib_fits(&facts, Some((11, 7))).is_err());
    assert!(metallib_fits(&facts, None).is_err());
    let at = |msl: &str, macos: &str| {
        let mut facts = metallib_facts();
        facts[0].1 = Fact::Text(msl.into());
        facts[1].1 = Fact::Text(macos.into());
        facts[2].1 = Fact::List(
            [
                "-sdk".to_string(),
                "macosx".into(),
                "metal".into(),
                format!("-std=macos-metal{msl}"),
                format!("-mmacosx-version-min={macos}"),
                "-fpreserve-invariance".into(),
            ]
            .into(),
        );
        facts
    };
    assert!(metallib_fits(&at("3.0", "13.0"), Some((12, 7))).is_err());
    assert!(metallib_fits(&at("3.0", "13.0"), Some((13, 0))).is_ok());
    assert!(metallib_fits(&at("two", "12.0"), Some((26, 0))).is_err());
}

#[test]
fn metallib_blobs_need_the_compile_options_and_runtime_checks_of_the_wgsl_path() {
    let with = |k: &str, f: Option<Fact>| {
        let mut facts = metallib_facts();
        match f {
            Some(f) => facts.iter_mut().find(|(n, _)| n == k).unwrap().1 = f,
            None => facts.retain(|(n, _)| n != k),
        }
        metallib_fits(&facts, Some((26, 4)))
    };
    for check in [
        "zero-initialize-workgroup-memory",
        "force-loop-bounding",
        "int-div-checks",
        "vertex-pulling",
    ] {
        assert!(with(check, Some(Fact::Flag(false))).is_err(), "{check}");
        assert!(with(check, None).is_err(), "{check}");
    }
    for check in [
        "index-bounds-checks",
        "buffer-bounds-checks",
        "image-load-bounds-checks",
    ] {
        let other = Some(Fact::Text("read-zero-skip-write".into()));
        assert!(with(check, other).is_err(), "{check}");
        assert!(with(check, None).is_err(), "{check}");
    }
    let restricted = Some(Fact::Text("restrict".into()));
    assert!(with("binding-array-bounds-checks", restricted).is_err());
    let Some((_, Fact::List(arguments))) =
        metallib_facts().into_iter().find(|(n, _)| n == "arguments")
    else {
        unreachable!()
    };
    let variant = |f: &dyn Fn(&mut Vec<String>)| {
        let mut a = arguments.clone();
        f(&mut a);
        with("arguments", Some(Fact::List(a)))
    };
    assert!(variant(&|a| a.retain(|x| x != "-fpreserve-invariance")).is_err());
    assert!(variant(&|a| a.push("-gline-tables-only".into())).is_err());
    assert!(variant(&|a| a[3] = "-std=macos-metal3.0".into()).is_err());
}

/// A set of one vertex and one compute entry point over a uniform buffer at binding 0 and a
/// storage buffer at binding 1, each entry point using `bindings`.
fn metal_set(bindings: Option<Vec<(u32, u32)>>, only_vertex: bool) -> SetBlobs {
    let uniform = wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::all(),
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: std::num::NonZeroU64::new(16),
        },
        count: None,
    };
    let buffer = wgpu::BindGroupLayoutEntry {
        binding: 1,
        ..storage(Some(4), wgpu::ShaderStages::COMPUTE)
    };
    let mut vs = vs();
    vs.bindings = bindings.clone();
    let mut cs = entry(Stage::Compute, vec![], vec![]);
    cs.name = "cs".into();
    cs.workgroup_size = Some([1, 1, 1]);
    cs.workgroup_storage = Some(0);
    cs.bindings = bindings;
    let mut entry_points = vec![vs];
    if !only_vertex {
        entry_points.push(cs);
    }
    SetBlobs {
        label: "set".into(),
        blobs: Blobs {
            header: BlobHeader::default(),
            entry_points,
            blobs: vec![],
            read: Arc::new(|_| None),
        },
        layout: Arc::new(LayoutShape {
            groups: vec![Arc::from(vec![uniform, buffer])],
            immediate_size: 0,
        }),
        fit: OnceLock::new(),
        refused: Mutex::default(),
        refused_files: Mutex::default(),
    }
}

#[test]
fn a_metal_blob_never_runs_a_stage_wgpu_gives_no_sizes_or_workgroup_memory() {
    fn facts<'a>(buffers: &'a [Option<wgpu::VertexBufferLayout<'a>>]) -> Facts<'a> {
        Facts {
            fragment_inputs: None,
            multisampled: false,
            buffers,
            points: false,
        }
    }
    let b = buffers();
    let (pulled, none) = (facts(&b), facts(&[]));
    let blocked = |set: &SetBlobs, entry: usize, facts: &Facts| {
        metal_blocker(set, &set.blobs.entry_points[entry], facts).is_some()
    };

    let uniform_only = metal_set(Some(vec![(0, 0)]), false);
    assert!(!blocked(&uniform_only, 0, &pulled));
    assert!(!blocked(&uniform_only, 1, &none));
    let storage = metal_set(Some(vec![(0, 0), (0, 1)]), false);
    assert!(blocked(&storage, 0, &pulled));
    assert!(blocked(&storage, 1, &none));
    let unknown = metal_set(None, false);
    assert!(blocked(&unknown, 0, &pulled));
    assert!(blocked(&unknown, 1, &none));

    let mut workgroup = metal_set(Some(vec![]), false);
    workgroup.blobs.entry_points[1].workgroup_storage = Some(16);
    assert!(blocked(&workgroup, 1, &none));
    workgroup.blobs.entry_points[1].workgroup_storage = None;
    assert!(blocked(&workgroup, 1, &none));

    // The only entry point keeps every runtime-sized array of the module, used or not, and
    // pulling puts the vertex buffer sizes after theirs.
    let alone = metal_set(Some(vec![(0, 0)]), true);
    assert!(blocked(&alone, 0, &pulled));
    assert!(!blocked(&alone, 0, &none));
}

#[test]
fn a_metal_plan_refuses_a_stage_that_uses_a_storage_buffer() {
    let layout = || shape(storage(Some(4), wgpu::ShaderStages::COMPUTE), 0);
    let planned = |bindings: Vec<(u32, u32)>| {
        let mut blobs = compute_blobs(Backend::Metallib, vec![]);
        blobs.entry_points[0].bindings = Some(bindings);
        let set = SetBlobs::new("set", blobs, Arc::new(layout())).unwrap();
        let shader = compute::Shader::deferred(
            "set",
            Arc::from(WGSL),
            wgpu::Features::empty(),
            Some(Arc::new(set)),
        );
        let facts = Facts {
            fragment_inputs: None,
            multisampled: false,
            buffers: &[],
            points: false,
        };
        let stage = StageRef {
            shader: &shader,
            entry: Some("main"),
            constants: false,
        };
        plan(
            Some(&layout()),
            |_| Ok(any_model(Backend::Metallib)),
            &[(stage, Stage::Compute)],
            &facts,
            |e| check_compute(e[0], &wgpu::Limits::default()),
        )
        .is_ok()
    };
    assert!(!planned(vec![(0, 0)]));
    assert!(planned(vec![]));
}

#[cfg(target_os = "macos")]
#[test]
fn this_macos_runs_metallib_blobs() {
    let os = macos_version().expect("kern.osproductversion");
    assert!(os >= (12, 0), "{os:?}");
    assert!(metallib_fits(&metallib_facts(), Some(os)).is_ok());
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

/// What became of a compute pipeline planned from one `backend` blob holding `code`: the fallback,
/// an error that left the attempt, whether the pipeline made is valid, and the plan's key.
struct Attempt {
    fallback: Option<Fallback>,
    outer: Option<wgpu::Error>,
    invalid: Option<wgpu::Error>,
    shader: compute::Shader,
    key: String,
}

fn attempt(device: &wgpu::Device, backend: Backend, code: Vec<u8>) -> Attempt {
    let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[storage(Some(4), wgpu::ShaderStages::COMPUTE)],
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[Some(&bgl)],
        immediate_size: 0,
    });
    let set = SetBlobs::new(
        "blob",
        compute_blobs(backend, code),
        Arc::new(shape(storage(Some(4), wgpu::ShaderStages::COMPUTE), 0)),
    )
    .unwrap();
    let shader = compute::Shader::deferred(
        "blob",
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
    let ((pipeline, fallback), outer) = backend::scoped(device, || {
        make(
            device,
            Some(plan),
            true,
            |m| build(&m[0].module, &m[0].function),
            || build(&shader.wgsl(device), "main"),
        )
    });
    let (_, invalid) = backend::scoped(device, || pipeline.get_bind_group_layout(0));
    Attempt {
        fallback,
        outer,
        invalid,
        shader,
        key,
    }
}

/// Whether the one-stage plan `key`, or its one file, is never tried again.
fn refused(shader: &compute::Shader, key: &str) -> bool {
    let set = shader.set.as_ref().unwrap();
    set.refused.lock().unwrap().contains(key) || set.refused_files.lock().unwrap().contains(key)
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
    // A container header with a hash and nothing a driver can run: the runtime refuses it at
    // pipeline creation.
    let garbage = b"DXBC\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f\x10\x01\0\0\0\x20\0\0\0\0\0\0\0";
    let fallbacks = shader_set::stats().fallbacks;
    let a = attempt(&device, backend, garbage.to_vec());
    assert!(
        a.outer.is_none(),
        "an error left the blob attempt: {:?}",
        a.outer
    );
    let fallback = a.fallback.expect("the device took a garbage blob");
    assert!(
        fallback.refuse.is_some() && !fallback.quiet,
        "{}",
        fallback.line
    );
    settle(Some(fallback));
    assert!(shader_set::stats().fallbacks > fallbacks);
    assert!(refused(&a.shader, &a.key));
    // Metal refuses the library when the module is made: an invalid module is never kept.
    if backend == Backend::Metallib {
        assert!(a.shader.entries.lock().unwrap().is_empty());
    }
    assert!(
        a.invalid.is_none(),
        "the WGSL pipeline is not valid: {:?}",
        a.invalid
    );
}

const RENDER_WGSL: &str =
    "@vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> \
    { return vec4<f32>(f32(i), 0.0, 0.0, 1.0); }\n\
    @fragment fn red() -> @location(0) vec4<f32> { return vec4<f32>(1.0, 0.0, 0.0, 1.0); }\n\
    @fragment fn green() -> @location(0) vec4<f32> { return vec4<f32>(0.0, 1.0, 0.0, 1.0); }";

#[test]
fn a_vertex_blob_that_failed_sends_every_pipeline_with_it_to_wgsl_once_warned() {
    let host = crate::tests::HostGuard::new();
    let device = host.gpu.device.clone();
    let named = |name: &str, e: EntryInterface| EntryInterface {
        name: name.into(),
        ..e
    };
    let color = || vec![loc(0, "vec4<f32>")];
    let entry_points = vec![
        named(
            "vs",
            entry(
                Stage::Vertex,
                vec![builtin("vertex_index", "u32")],
                vec![builtin("position", "vec4<f32>")],
            ),
        ),
        named("red", entry(Stage::Fragment, vec![], color())),
        named("green", entry(Stage::Fragment, vec![], color())),
    ];
    let blob = |name: &str| shader_set::Blob {
        entry_point: name.into(),
        backend: Backend::Spirv,
        key: BlobKey::Any,
        function: name.into(),
        file: format!("set.{name}.spv"),
        shader_model: None,
    };
    let layout = Arc::new(LayoutShape {
        groups: vec![],
        immediate_size: 0,
    });
    let set = SetBlobs::new(
        "set",
        Blobs {
            header: compute_blobs(Backend::Spirv, vec![]).header,
            entry_points,
            blobs: vec![blob("vs"), blob("red"), blob("green")],
            // The vertex blob is unreadable: the device never gets to see the fragment ones.
            read: Arc::new(|b: &shader_set::Blob| (b.entry_point != "vs").then(Vec::new)),
        },
        layout.clone(),
    )
    .unwrap();
    let shader = compute::Shader::deferred(
        "set",
        Arc::from(RENDER_WGSL),
        wgpu::Features::empty(),
        Some(Arc::new(set)),
    );
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[],
        immediate_size: 0,
    });
    let targets = [target(wgpu::TextureFormat::Rgba8Unorm)];
    let build = |vs: &wgpu::ShaderModule, v: &str, fs: &wgpu::ShaderModule, f: &str| {
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: vs,
                entry_point: Some(v),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: fs,
                entry_point: Some(f),
                compilation_options: Default::default(),
                targets: &targets,
            }),
            multiview_mask: None,
            cache: None,
        })
    };
    let facts = Facts {
        fragment_inputs: Some(vec![]),
        multisampled: false,
        buffers: &[],
        points: false,
    };
    let pipeline = |fragment: &'static str| {
        let stages = [
            (
                StageRef {
                    shader: &shader,
                    entry: Some("vs"),
                    constants: false,
                },
                Stage::Vertex,
            ),
            (
                StageRef {
                    shader: &shader,
                    entry: Some(fragment),
                    constants: false,
                },
                Stage::Fragment,
            ),
        ];
        let plan = plan(
            Some(&*layout),
            |_| Ok(any_model(Backend::Spirv)),
            &stages,
            &facts,
            |_| Ok(()),
        );
        let planned = plan.is_ok();
        let ((_pipeline, fallback), error) = backend::scoped(&device, || {
            make(
                &device,
                plan.ok(),
                true,
                |m| build(&m[0].module, &m[0].function, &m[1].module, &m[1].function),
                || {
                    let wgsl = shader.wgsl(&device);
                    build(&wgsl, "vs", &wgsl, fragment)
                },
            )
        });
        assert!(error.is_none(), "the WGSL pipeline is not valid: {error:?}");
        (planned, fallback)
    };

    let fallbacks = shader_set::stats().fallbacks;
    let (planned, fallback) = pipeline("red");
    assert!(planned);
    let fallback = fallback.expect("an unreadable blob was made into a module");
    assert!(!fallback.quiet, "{}", fallback.line);
    settle(Some(fallback));
    let (planned, fallback) = pipeline("green");
    assert!(!planned);
    assert!(fallback.is_none());
    assert_eq!(shader_set::stats().fallbacks, fallbacks + 1);
}

#[test]
fn an_unsigned_dxil_blob_runs_from_wgsl_and_is_not_tried_again() {
    let host = crate::tests::HostGuard::new();
    let device = host.gpu.device.clone();
    // A DXBC container whose hash DXC left zero, as it does when it does not sign.
    let mut unsigned = b"DXBC".to_vec();
    unsigned.extend([0; 16]);
    unsigned.extend([1, 0, 0, 0, 0x20, 0, 0, 0, 0, 0, 0, 0]);
    let a = attempt(&device, Backend::Dxil, unsigned);
    assert!(
        a.outer.is_none(),
        "an error left the blob attempt: {:?}",
        a.outer
    );
    let fallback = a.fallback.expect("an unsigned blob was made into a module");
    assert!(fallback.quiet, "{}", fallback.line);
    settle(Some(fallback));
    assert!(refused(&a.shader, &a.key));
    assert!(
        a.invalid.is_none(),
        "the WGSL pipeline is not valid: {:?}",
        a.invalid
    );
}

/// `testdata/store.sm51.dxbc`: FXC's shader model 5.1 DXBC of [`WGSL`], from redslangc's codegen.
#[test]
fn a_dx12_device_runs_fxc_dxbc_from_a_set() {
    let host = crate::tests::HostGuard::new();
    let device = host.gpu.device.clone();
    if host.gpu.adapter.get_info().backend != wgpu::Backend::Dx12
        || !device
            .features()
            .contains(wgpu::Features::PASSTHROUGH_SHADERS)
    {
        return;
    }
    let a = attempt(
        &device,
        Backend::Dxil,
        include_bytes!("../testdata/store.sm51.dxbc").to_vec(),
    );
    assert!(a.outer.is_none(), "{:?}", a.outer);
    assert!(a.fallback.is_none(), "{}", a.fallback.unwrap().line);
    assert!(a.invalid.is_none(), "{:?}", a.invalid);
}

#[test]
fn a_dx12_device_tells_its_shader_model() {
    let host = crate::tests::HostGuard::new();
    if host.gpu.adapter.get_info().backend == wgpu::Backend::Dx12 {
        let model = dx12_shader_model(&host.gpu.device);
        assert!(model.is_some_and(|m| m >= (6, 0)), "{model:?}");
    }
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
