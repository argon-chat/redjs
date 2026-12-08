//! Texture resources, render pipelines/passes, and texel-copy commands.
//! Canvas presentation and external image conversion live in separate modules.
use super::*;
#[path = "external.rs"]
pub(crate) mod external;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Texture {
    pub raw: Arc<wgpu::Texture>,
    pub size: wgpu::Extent3d,
    pub usage: wgpu::TextureUsages,
    pub destroyed: AtomicBool,
    pub(super) mip_levels: u32,
    pub(super) samples: u32,
    pub(super) dimension: String,
    pub(super) format_name: String,
    pub(super) canvas: bool,
}

/// The native view retains its texture internally, and this owner preserves
/// the outer resource handle used by logical device destruction.
#[derive(Clone)]
pub(super) struct TextureView {
    pub raw: wgpu::TextureView,
    pub _owner: Arc<Texture>,
}

pub(super) struct RenderPass {
    pub raw: Option<wgpu::RenderPass<'static>>,
    pub owner: Arc<Mutex<compute::Encoder>>,
    pub client: Arc<Client>,
}
impl Drop for RenderPass {
    fn drop(&mut self) {
        if let Some(raw) = self.raw.take() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.client.checked(|| drop(raw))
            }));
            self.owner.lock().unwrap_or_else(|e| e.into_inner()).active = false;
        }
    }
}

macro_rules! enum_parser {
    ($vis:vis $name:ident, $ty:ty, $default:literal; $($key:literal => $value:expr),+ $(,)?) => {
        $vis unsafe fn $name(g: *mut c_void, v: u64) -> Result<$ty, ()> {
            let name = text(g, v, $default)?;
            match name.as_str() {
                $($key => Ok($value),)+
                _ => { invalid(g, &format!("Invalid {}: {name}", stringify!($ty)))?; unreachable!() }
            }
        }
    };
}
macro_rules! formats {
    ($m:ident) => { $m! {
        "r8unorm"=>R8Unorm,"r8snorm"=>R8Snorm,"r8uint"=>R8Uint,"r8sint"=>R8Sint,
        "r16uint"=>R16Uint,"r16sint"=>R16Sint,"r16float"=>R16Float,
        "rg8unorm"=>Rg8Unorm,"rg8snorm"=>Rg8Snorm,"rg8uint"=>Rg8Uint,"rg8sint"=>Rg8Sint,
        "r32uint"=>R32Uint,"r32sint"=>R32Sint,"r32float"=>R32Float,
        "rg16uint"=>Rg16Uint,"rg16sint"=>Rg16Sint,"rg16float"=>Rg16Float,
        "rgba8unorm"=>Rgba8Unorm,"rgba8unorm-srgb"=>Rgba8UnormSrgb,"rgba8snorm"=>Rgba8Snorm,"rgba8uint"=>Rgba8Uint,"rgba8sint"=>Rgba8Sint,
        "bgra8unorm"=>Bgra8Unorm,"bgra8unorm-srgb"=>Bgra8UnormSrgb,
        "rgb9e5ufloat"=>Rgb9e5Ufloat,"rgb10a2uint"=>Rgb10a2Uint,"rgb10a2unorm"=>Rgb10a2Unorm,"rg11b10ufloat"=>Rg11b10Ufloat,
        "rg32uint"=>Rg32Uint,"rg32sint"=>Rg32Sint,"rg32float"=>Rg32Float,
        "rgba16uint"=>Rgba16Uint,"rgba16sint"=>Rgba16Sint,"rgba16float"=>Rgba16Float,
        "rgba32uint"=>Rgba32Uint,"rgba32sint"=>Rgba32Sint,"rgba32float"=>Rgba32Float,
        "r16unorm"=>R16Unorm,"r16snorm"=>R16Snorm,"rg16unorm"=>Rg16Unorm,"rg16snorm"=>Rg16Snorm,"rgba16unorm"=>Rgba16Unorm,"rgba16snorm"=>Rgba16Snorm,
        "r64uint"=>R64Uint,"nv12"=>NV12,"p010"=>P010,
        "stencil8"=>Stencil8,"depth16unorm"=>Depth16Unorm,"depth24plus"=>Depth24Plus,"depth24plus-stencil8"=>Depth24PlusStencil8,"depth32float"=>Depth32Float,"depth32float-stencil8"=>Depth32FloatStencil8,
        "bc1-rgba-unorm"=>Bc1RgbaUnorm,
        "bc1-rgba-unorm-srgb"=>Bc1RgbaUnormSrgb,
        "bc2-rgba-unorm"=>Bc2RgbaUnorm,
        "bc2-rgba-unorm-srgb"=>Bc2RgbaUnormSrgb,
        "bc3-rgba-unorm"=>Bc3RgbaUnorm,
        "bc3-rgba-unorm-srgb"=>Bc3RgbaUnormSrgb,
        "bc4-r-unorm"=>Bc4RUnorm,
        "bc4-r-snorm"=>Bc4RSnorm,
        "bc5-rg-unorm"=>Bc5RgUnorm,
        "bc5-rg-snorm"=>Bc5RgSnorm,
        "bc6h-rgb-ufloat"=>Bc6hRgbUfloat,
        "bc6h-rgb-float"=>Bc6hRgbFloat,
        "bc7-rgba-unorm"=>Bc7RgbaUnorm,
        "bc7-rgba-unorm-srgb"=>Bc7RgbaUnormSrgb,
        "etc2-rgb8unorm"=>Etc2Rgb8Unorm,
        "etc2-rgb8unorm-srgb"=>Etc2Rgb8UnormSrgb,
        "etc2-rgb8a1unorm"=>Etc2Rgb8A1Unorm,
        "etc2-rgb8a1unorm-srgb"=>Etc2Rgb8A1UnormSrgb,
        "etc2-rgba8unorm"=>Etc2Rgba8Unorm,
        "etc2-rgba8unorm-srgb"=>Etc2Rgba8UnormSrgb,
        "eac-r11unorm"=>EacR11Unorm,
        "eac-r11snorm"=>EacR11Snorm,
        "eac-rg11unorm"=>EacRg11Unorm,
        "eac-rg11snorm"=>EacRg11Snorm
    }};
}
macro_rules! parse_formats {
    ($($key:literal=>$variant:ident),*) => {
        fn format_by_name(name: &str) -> Option<wgpu::TextureFormat> {
            match name {$($key => Some(wgpu::TextureFormat::$variant),)* _ => astc_format(name)}
        }
    };
}
formats!(parse_formats);

fn astc_format(name: &str) -> Option<wgpu::TextureFormat> {
    use wgpu::{AstcBlock, AstcChannel};
    let (block, channel) = name.strip_prefix("astc-")?.split_once('-')?;
    let block = match block {
        "4x4" => AstcBlock::B4x4,
        "5x4" => AstcBlock::B5x4,
        "5x5" => AstcBlock::B5x5,
        "6x5" => AstcBlock::B6x5,
        "6x6" => AstcBlock::B6x6,
        "8x5" => AstcBlock::B8x5,
        "8x6" => AstcBlock::B8x6,
        "8x8" => AstcBlock::B8x8,
        "10x5" => AstcBlock::B10x5,
        "10x6" => AstcBlock::B10x6,
        "10x8" => AstcBlock::B10x8,
        "10x10" => AstcBlock::B10x10,
        "12x10" => AstcBlock::B12x10,
        "12x12" => AstcBlock::B12x12,
        _ => return None,
    };
    let channel = match channel {
        "unorm" => AstcChannel::Unorm,
        "unorm-srgb" => AstcChannel::UnormSrgb,
        _ => return None,
    };
    Some(wgpu::TextureFormat::Astc { block, channel })
}

unsafe fn named_format(g: *mut c_void, name: &str) -> Result<wgpu::TextureFormat, ()> {
    format_by_name(name).ok_or_else(|| {
        throw_type_error(g, &format!("Unsupported GPUTextureFormat: {name}"));
    })
}

/// What `format` allows on this device: the adapter's own capabilities when
/// `wgpu-texture-adapter-specific-format-features` is enabled, else the WebGPU guarantees.
fn format_features(c: &Client, format: wgpu::TextureFormat) -> wgpu::TextureFormatFeatures {
    if c.features
        .contains(wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES)
    {
        c.context.adapter.get_texture_format_features(format)
    } else {
        format.guaranteed_format_features(c.features)
    }
}

/// A format `c` may name: one that needs a feature the device lacks is a TypeError.
unsafe fn device_format(g: *mut c_void, name: &str, c: &Client) -> Result<wgpu::TextureFormat, ()> {
    let format = named_format(g, name)?;
    if !c.features.contains(format.required_features()) {
        invalid(
            g,
            &format!("GPUTextureFormat {name} needs a feature not enabled on this device"),
        )?;
    }
    Ok(format)
}
pub(super) unsafe fn parse_format(
    g: *mut c_void,
    v: u64,
    c: &Client,
) -> Result<wgpu::TextureFormat, ()> {
    device_format(g, &text(g, v, "")?, c)
}
enum_parser!(parse_dimension,wgpu::TextureDimension,"2d";"1d"=>wgpu::TextureDimension::D1,"2d"=>wgpu::TextureDimension::D2,"3d"=>wgpu::TextureDimension::D3);
enum_parser!(parse_view_dimension,wgpu::TextureViewDimension,"2d";"1d"=>wgpu::TextureViewDimension::D1,"2d"=>wgpu::TextureViewDimension::D2,"2d-array"=>wgpu::TextureViewDimension::D2Array,"cube"=>wgpu::TextureViewDimension::Cube,"cube-array"=>wgpu::TextureViewDimension::CubeArray,"3d"=>wgpu::TextureViewDimension::D3);
enum_parser!(parse_web_aspect,wgpu::TextureAspect,"all";"all"=>wgpu::TextureAspect::All,"depth-only"=>wgpu::TextureAspect::DepthOnly,"stencil-only"=>wgpu::TextureAspect::StencilOnly,"plane-0"=>wgpu::TextureAspect::Plane0,"plane-1"=>wgpu::TextureAspect::Plane1);
const PLANAR_FORMATS: wgpu::Features =
    wgpu::Features::TEXTURE_FORMAT_NV12.union(wgpu::Features::TEXTURE_FORMAT_P010);
unsafe fn parse_aspect(g: *mut c_void, v: u64, c: &Client) -> Result<wgpu::TextureAspect, ()> {
    let aspect = parse_web_aspect(g, v)?;
    if matches!(
        aspect,
        wgpu::TextureAspect::Plane0 | wgpu::TextureAspect::Plane1
    ) && !c.features.intersects(PLANAR_FORMATS)
    {
        invalid(
            g,
            "Plane aspects need 'wgpu-texture-format-nv12' or 'wgpu-texture-format-p010'",
        )?;
    }
    Ok(aspect)
}
enum_parser!(parse_filter,wgpu::FilterMode,"nearest";"nearest"=>wgpu::FilterMode::Nearest,"linear"=>wgpu::FilterMode::Linear);
enum_parser!(parse_mipmap,wgpu::MipmapFilterMode,"nearest";"nearest"=>wgpu::MipmapFilterMode::Nearest,"linear"=>wgpu::MipmapFilterMode::Linear);
enum_parser!(parse_compare,wgpu::CompareFunction,"always";"never"=>wgpu::CompareFunction::Never,"less"=>wgpu::CompareFunction::Less,"equal"=>wgpu::CompareFunction::Equal,"less-equal"=>wgpu::CompareFunction::LessEqual,"greater"=>wgpu::CompareFunction::Greater,"not-equal"=>wgpu::CompareFunction::NotEqual,"greater-equal"=>wgpu::CompareFunction::GreaterEqual,"always"=>wgpu::CompareFunction::Always);
enum_parser!(parse_topology,wgpu::PrimitiveTopology,"triangle-list";"point-list"=>wgpu::PrimitiveTopology::PointList,"line-list"=>wgpu::PrimitiveTopology::LineList,"line-strip"=>wgpu::PrimitiveTopology::LineStrip,"triangle-list"=>wgpu::PrimitiveTopology::TriangleList,"triangle-strip"=>wgpu::PrimitiveTopology::TriangleStrip);
enum_parser!(parse_front,wgpu::FrontFace,"ccw";"ccw"=>wgpu::FrontFace::Ccw,"cw"=>wgpu::FrontFace::Cw);
enum_parser!(pub(super) parse_index,wgpu::IndexFormat,"";"uint16"=>wgpu::IndexFormat::Uint16,"uint32"=>wgpu::IndexFormat::Uint32);
enum_parser!(parse_step,wgpu::VertexStepMode,"vertex";"vertex"=>wgpu::VertexStepMode::Vertex,"instance"=>wgpu::VertexStepMode::Instance);
enum_parser!(pub(super) parse_vertex_format,wgpu::VertexFormat,"";
"uint8x2"=>wgpu::VertexFormat::Uint8x2,"uint8x4"=>wgpu::VertexFormat::Uint8x4,"sint8x2"=>wgpu::VertexFormat::Sint8x2,"sint8x4"=>wgpu::VertexFormat::Sint8x4,"unorm8x2"=>wgpu::VertexFormat::Unorm8x2,"unorm8x4"=>wgpu::VertexFormat::Unorm8x4,"snorm8x2"=>wgpu::VertexFormat::Snorm8x2,"snorm8x4"=>wgpu::VertexFormat::Snorm8x4,
"uint16x2"=>wgpu::VertexFormat::Uint16x2,"uint16x4"=>wgpu::VertexFormat::Uint16x4,"sint16x2"=>wgpu::VertexFormat::Sint16x2,"sint16x4"=>wgpu::VertexFormat::Sint16x4,"unorm16x2"=>wgpu::VertexFormat::Unorm16x2,"unorm16x4"=>wgpu::VertexFormat::Unorm16x4,"snorm16x2"=>wgpu::VertexFormat::Snorm16x2,"snorm16x4"=>wgpu::VertexFormat::Snorm16x4,"float16x2"=>wgpu::VertexFormat::Float16x2,"float16x4"=>wgpu::VertexFormat::Float16x4,
"float32"=>wgpu::VertexFormat::Float32,"float32x2"=>wgpu::VertexFormat::Float32x2,"float32x3"=>wgpu::VertexFormat::Float32x3,"float32x4"=>wgpu::VertexFormat::Float32x4,
"uint32"=>wgpu::VertexFormat::Uint32,"uint32x2"=>wgpu::VertexFormat::Uint32x2,"uint32x3"=>wgpu::VertexFormat::Uint32x3,"uint32x4"=>wgpu::VertexFormat::Uint32x4,
"sint32"=>wgpu::VertexFormat::Sint32,"sint32x2"=>wgpu::VertexFormat::Sint32x2,"sint32x3"=>wgpu::VertexFormat::Sint32x3,"sint32x4"=>wgpu::VertexFormat::Sint32x4,"unorm10-10-10-2"=>wgpu::VertexFormat::Unorm10_10_10_2);
enum_parser!(parse_blend_factor,wgpu::BlendFactor,"one";"zero"=>wgpu::BlendFactor::Zero,"one"=>wgpu::BlendFactor::One,"src"=>wgpu::BlendFactor::Src,"one-minus-src"=>wgpu::BlendFactor::OneMinusSrc,"src-alpha"=>wgpu::BlendFactor::SrcAlpha,"one-minus-src-alpha"=>wgpu::BlendFactor::OneMinusSrcAlpha,"dst"=>wgpu::BlendFactor::Dst,"one-minus-dst"=>wgpu::BlendFactor::OneMinusDst,"dst-alpha"=>wgpu::BlendFactor::DstAlpha,"one-minus-dst-alpha"=>wgpu::BlendFactor::OneMinusDstAlpha,"src-alpha-saturated"=>wgpu::BlendFactor::SrcAlphaSaturated,"constant"=>wgpu::BlendFactor::Constant,"one-minus-constant"=>wgpu::BlendFactor::OneMinusConstant,"src1"=>wgpu::BlendFactor::Src1,"one-minus-src1"=>wgpu::BlendFactor::OneMinusSrc1,"src1-alpha"=>wgpu::BlendFactor::Src1Alpha,"one-minus-src1-alpha"=>wgpu::BlendFactor::OneMinusSrc1Alpha);
enum_parser!(parse_blend_op,wgpu::BlendOperation,"add";"add"=>wgpu::BlendOperation::Add,"subtract"=>wgpu::BlendOperation::Subtract,"reverse-subtract"=>wgpu::BlendOperation::ReverseSubtract,"min"=>wgpu::BlendOperation::Min,"max"=>wgpu::BlendOperation::Max);
enum_parser!(parse_stencil_op,wgpu::StencilOperation,"keep";"keep"=>wgpu::StencilOperation::Keep,"zero"=>wgpu::StencilOperation::Zero,"replace"=>wgpu::StencilOperation::Replace,"invert"=>wgpu::StencilOperation::Invert,"increment-clamp"=>wgpu::StencilOperation::IncrementClamp,"decrement-clamp"=>wgpu::StencilOperation::DecrementClamp,"increment-wrap"=>wgpu::StencilOperation::IncrementWrap,"decrement-wrap"=>wgpu::StencilOperation::DecrementWrap);
enum_parser!(parse_store,wgpu::StoreOp,"";"store"=>wgpu::StoreOp::Store,"discard"=>wgpu::StoreOp::Discard);

unsafe fn finite(g: *mut c_void, v: u64, default: f64) -> Result<f64, ()> {
    let n = if v == UNDEF {
        default
    } else {
        to_number(g, v)?
    };
    if !n.is_finite() {
        invalid(g, "WebGPU number must be finite")?;
    }
    Ok(n)
}
unsafe fn float(g: *mut c_void, v: u64, default: f32) -> Result<f32, ()> {
    let n = finite(g, v, default as f64)?;
    let value = n as f32;
    if !value.is_finite() {
        invalid(g, "WebGPU float exceeds finite f32 range")?;
    }
    Ok(value)
}
pub(super) unsafe fn signed(g: *mut c_void, v: u64, default: i32) -> Result<i32, ()> {
    let n = finite(g, v, default as f64)?.trunc();
    if n < i32::MIN as f64 || n > i32::MAX as f64 {
        invalid(g, "WebGPU signed integer out of range")?;
    }
    Ok(n as i32)
}
pub(super) unsafe fn optional_u32(g: *mut c_void, v: u64) -> Result<Option<u32>, ()> {
    if v == UNDEF {
        Ok(None)
    } else {
        Ok(Some(uint(g, v, 0)?))
    }
}
unsafe fn optional_format(
    g: *mut c_void,
    v: u64,
    c: &Client,
) -> Result<Option<wgpu::TextureFormat>, ()> {
    if v == UNDEF {
        Ok(None)
    } else {
        Ok(Some(parse_format(g, v, c)?))
    }
}
unsafe fn required(g: *mut c_void, obj: u64, name: &str) -> Result<Val, ()> {
    let v = field(g, obj, name)?;
    if v.v == UNDEF {
        invalid(g, &format!("Missing required WebGPU member: {name}"))?;
    }
    Ok(v)
}
pub(super) unsafe fn is_sequence(g: *mut c_void, v: u64) -> Result<bool, ()> {
    let a = glue::rjs_atom_wellknown(g, 0);
    let mut out = UNDEF;
    let rc = glue::rjs_get(g, v, a, &mut out);
    glue::rjs_atom_free(g, a);
    if rc != 0 {
        glue::rjs_throw(g, out);
        return Err(());
    }
    Ok(out != UNDEF && out != NULL)
}
unsafe fn extent(g: *mut c_void, v: u64) -> Result<wgpu::Extent3d, ()> {
    let v = Val::new(g, v);
    let parts = if is_sequence(g, v.v)? {
        let s = seq(g, v.v)?;
        if s.is_empty() || s.len() > 3 {
            invalid(g, "GPUExtent3D needs one to three entries")?;
        }
        (
            uint(g, s[0].v, 0)?,
            if s.len() > 1 { uint(g, s[1].v, 1)? } else { 1 },
            if s.len() > 2 { uint(g, s[2].v, 1)? } else { 1 },
        )
    } else {
        (
            uint(g, required(g, v.v, "width")?.v, 0)?,
            uint(g, field(g, v.v, "height")?.v, 1)?,
            uint(g, field(g, v.v, "depthOrArrayLayers")?.v, 1)?,
        )
    };
    Ok(wgpu::Extent3d {
        width: parts.0,
        height: parts.1,
        depth_or_array_layers: parts.2,
    })
}
unsafe fn origin(g: *mut c_void, v: u64) -> Result<wgpu::Origin3d, ()> {
    if v == UNDEF {
        return Ok(Default::default());
    }
    let v = Val::new(g, v);
    let (x, y, z) = if is_sequence(g, v.v)? {
        let s = seq(g, v.v)?;
        if s.len() > 3 {
            invalid(g, "GPUOrigin3D needs at most three entries")?;
        }
        (
            if !s.is_empty() {
                uint(g, s[0].v, 0)?
            } else {
                0
            },
            if s.len() > 1 { uint(g, s[1].v, 0)? } else { 0 },
            if s.len() > 2 { uint(g, s[2].v, 0)? } else { 0 },
        )
    } else {
        (
            uint(g, field(g, v.v, "x")?.v, 0)?,
            uint(g, field(g, v.v, "y")?.v, 0)?,
            uint(g, field(g, v.v, "z")?.v, 0)?,
        )
    };
    Ok(wgpu::Origin3d { x, y, z })
}
unsafe fn color(g: *mut c_void, v: u64) -> Result<wgpu::Color, ()> {
    if v == UNDEF {
        return Ok(wgpu::Color::TRANSPARENT);
    }
    let v = Val::new(g, v);
    let [r, green, b, a] = if is_sequence(g, v.v)? {
        let s = seq(g, v.v)?;
        if s.len() != 4 {
            invalid(g, "GPUColor needs four entries")?;
        }
        [
            finite(g, s[0].v, 0.)?,
            finite(g, s[1].v, 0.)?,
            finite(g, s[2].v, 0.)?,
            finite(g, s[3].v, 0.)?,
        ]
    } else {
        [
            finite(g, required(g, v.v, "r")?.v, 0.)?,
            finite(g, required(g, v.v, "g")?.v, 0.)?,
            finite(g, required(g, v.v, "b")?.v, 0.)?,
            finite(g, required(g, v.v, "a")?.v, 0.)?,
        ]
    };
    Ok(wgpu::Color { r, g: green, b, a })
}

#[redjs::host_fn]
unsafe fn create_texture(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        let d = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, d.v, "label")?.v, "")?;
        let size = extent(g, required(g, d.v, "size")?.v)?;
        let mip_levels = uint(g, field(g, d.v, "mipLevelCount")?.v, 1)?;
        let samples = uint(g, field(g, d.v, "sampleCount")?.v, 1)?;
        let dimension_value = field(g, d.v, "dimension")?;
        let dimension = parse_dimension(g, dimension_value.v)?;
        let dimension_name = text(g, dimension_value.v, "2d")?;
        let format_value = required(g, d.v, "format")?;
        let format_name = text(g, format_value.v, "")?;
        let format = device_format(g, &format_name, &c)?;
        let usage_value = uint(g, required(g, d.v, "usage")?.v, 0)?;
        let Some(usage) = wgpu::TextureUsages::from_bits(usage_value) else {
            invalid(g, "Invalid GPUTextureUsage flags")?;
            unreachable!()
        };
        let views = seq(g, field(g, d.v, "viewFormats")?.v)?
            .into_iter()
            .map(|v| parse_format(g, v.v, &c))
            .collect::<Result<Vec<_>, _>>()?;
        let bv = field(g, d.v, "textureBindingViewDimension")?;
        let texture_binding_view_dimension = if bv.v == UNDEF {
            None
        } else {
            Some(parse_view_dimension(g, bv.v)?)
        };
        let dimensional_limit = match dimension {
            wgpu::TextureDimension::D1 => size.width <= c.limits.max_texture_dimension_1d,
            wgpu::TextureDimension::D2 => {
                size.width <= c.limits.max_texture_dimension_2d
                    && size.height <= c.limits.max_texture_dimension_2d
                    && size.depth_or_array_layers <= c.limits.max_texture_array_layers
            }
            wgpu::TextureDimension::D3 => {
                size.width <= c.limits.max_texture_dimension_3d
                    && size.height <= c.limits.max_texture_dimension_3d
                    && size.depth_or_array_layers <= c.limits.max_texture_dimension_3d
            }
        };
        if !dimensional_limit {
            invalid(g, "GPUTexture exceeds logical device limits")?;
        }
        // D3D12 loses the device on a planar texture with mips or a 3d one.
        if format.is_multi_planar_format()
            && (mip_levels != 1 || dimension != wgpu::TextureDimension::D2)
        {
            invalid(g, "nv12 and p010 textures are 2d with one mip level")?;
        }
        let guaranteed = format_features(&c, format);
        if !guaranteed.allowed_usages.contains(usage) {
            invalid(g, "GPUTexture usage is not allowed for this format")?;
        }
        if !guaranteed.flags.sample_count_supported(samples) {
            invalid(
                g,
                "GPUTexture sample count is unavailable on the logical device",
            )?;
        }
        let raw = Arc::new(checked(g, &c, || {
            c.context.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(&label),
                size,
                mip_level_count: mip_levels,
                sample_count: samples,
                dimension,
                format,
                usage,
                view_formats: &views,
                texture_binding_view_dimension,
            })
        }));
        c.track_texture(&raw);
        let texture = Texture {
            raw,
            size,
            usage,
            destroyed: AtomicBool::new(false),
            mip_levels,
            samples,
            dimension: dimension_name,
            format_name,
            canvas: false,
        };
        Ok(wrap_labeled(
            g,
            Kind::Texture,
            Some(c),
            Resource::Texture(Arc::new(texture)),
            &label,
        ))
    })
}
#[redjs::host_fn]
unsafe fn create_view(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Texture)?;
        let c = client(g, &h)?;
        let Resource::Texture(t) = h.resource else {
            unreachable!()
        };
        if t.destroyed.load(Ordering::Acquire) {
            invalid(g, "GPUTexture has been destroyed")?;
        }
        let d = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, d.v, "label")?.v, "")?;
        let format = optional_format(g, field(g, d.v, "format")?.v, &c)?;
        let dv = field(g, d.v, "dimension")?;
        let dimension = if dv.v == UNDEF {
            None
        } else {
            Some(parse_view_dimension(g, dv.v)?)
        };
        let uv = field(g, d.v, "usage")?;
        let usage = if uv.v == UNDEF {
            None
        } else {
            let n = uint(g, uv.v, 0)?;
            Some(wgpu::TextureUsages::from_bits(n).ok_or_else(|| {
                throw_type_error(g, "Invalid GPUTextureUsage flags");
            })?)
        };
        let aspect = parse_aspect(g, field(g, d.v, "aspect")?.v, &c)?;
        let base_mip_level = uint(g, field(g, d.v, "baseMipLevel")?.v, 0)?;
        let mip_level_count = optional_u32(g, field(g, d.v, "mipLevelCount")?.v)?;
        let base_array_layer = uint(g, field(g, d.v, "baseArrayLayer")?.v, 0)?;
        let array_layer_count = optional_u32(g, field(g, d.v, "arrayLayerCount")?.v)?;
        let swizzle = parse_swizzle(g, field(g, d.v, "swizzle")?.v)?;
        let raw = checked(g, &c, || {
            t.raw.create_view(&wgpu::TextureViewDescriptor {
                label: Some(&label),
                format,
                dimension,
                usage,
                aspect,
                base_mip_level,
                mip_level_count,
                base_array_layer,
                array_layer_count,
                swizzle,
            })
        });
        Ok(wrap_labeled(
            g,
            Kind::TextureView,
            Some(c),
            Resource::TextureView(TextureView { raw, _owner: t }),
            &label,
        ))
    })
}
#[redjs::host_fn]
unsafe fn destroy_texture(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Texture)?;
        let Resource::Texture(t) = h.resource else {
            unreachable!()
        };
        if !t.destroyed.swap(true, Ordering::AcqRel) && !t.canvas {
            t.raw.destroy();
        }
        Ok(UNDEF)
    })
}
macro_rules! texture_getter {
    ($fn:ident,$expr:expr) => {
        #[redjs::host_fn]
        unsafe fn $fn(g: *mut c_void, cf: *mut c_void) -> u64 {
            run(g, || {
                let h = this(g, cf, Kind::Texture)?;
                let Resource::Texture(t) = h.resource else {
                    unreachable!()
                };
                Ok(($expr)(g, &t))
            })
        }
    };
}
texture_getter!(texture_width, |_g, t: &Texture| enc_f64(
    t.size.width as f64
));
texture_getter!(texture_height, |_g, t: &Texture| enc_f64(
    t.size.height as f64
));
texture_getter!(texture_depth, |_g, t: &Texture| enc_f64(
    t.size.depth_or_array_layers as f64
));
texture_getter!(texture_mips, |_g, t: &Texture| enc_f64(t.mip_levels as f64));
texture_getter!(texture_samples, |_g, t: &Texture| enc_f64(t.samples as f64));
texture_getter!(texture_dimension, |g, t: &Texture| js_string(
    g,
    &t.dimension
));
texture_getter!(texture_format, |g, t: &Texture| js_string(
    g,
    &t.format_name
));
texture_getter!(texture_usage, |_g, t: &Texture| enc_f64(
    t.usage.bits() as f64
));
texture_getter!(texture_binding_view_dimension, |g, t: &Texture| {
    use wgpu::TextureViewDimension as D;
    match t.raw.texture_binding_view_dimension() {
        None => UNDEF,
        Some(d) => js_string(
            g,
            match d {
                D::D1 => "1d",
                D::D2 => "2d",
                D::D2Array => "2d-array",
                D::Cube => "cube",
                D::CubeArray => "cube-array",
                D::D3 => "3d",
            },
        ),
    }
});

unsafe fn parse_swizzle(g: *mut c_void, v: u64) -> Result<wgpu::TextureComponentSwizzle, ()> {
    use wgpu::ComponentSwizzle as C;
    let s = text(g, v, "rgba")?;
    let mut parts = [C::R; 4];
    if s.len() != 4 {
        throw_type_error(
            g,
            "GPUTextureViewDescriptor.swizzle must match ^[rgba01]{4}$",
        );
        return Err(());
    }
    for (part, c) in parts.iter_mut().zip(s.bytes()) {
        *part = match c {
            b'r' => C::R,
            b'g' => C::G,
            b'b' => C::B,
            b'a' => C::A,
            b'0' => C::Zero,
            b'1' => C::One,
            _ => {
                throw_type_error(
                    g,
                    "GPUTextureViewDescriptor.swizzle must match ^[rgba01]{4}$",
                );
                return Err(());
            }
        };
    }
    let [r, green, b, a] = parts;
    Ok(wgpu::TextureComponentSwizzle { r, g: green, b, a })
}

#[redjs::host_fn]
unsafe fn create_sampler(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        let d = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, d.v, "label")?.v, "")?;
        let address = |name| -> Result<wgpu::AddressMode, ()> {
            Ok(
                match text(g, field(g, d.v, name)?.v, "clamp-to-edge")?.as_str() {
                    "clamp-to-edge" => wgpu::AddressMode::ClampToEdge,
                    "repeat" => wgpu::AddressMode::Repeat,
                    "mirror-repeat" => wgpu::AddressMode::MirrorRepeat,
                    "clamp-to-border"
                        if c.features
                            .contains(wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER) =>
                    {
                        wgpu::AddressMode::ClampToBorder
                    }
                    _ => {
                        invalid(g, "Invalid or unrequested GPUAddressMode")?;
                        unreachable!()
                    }
                },
            )
        };
        let address_mode_u = address("addressModeU")?;
        let address_mode_v = address("addressModeV")?;
        let address_mode_w = address("addressModeW")?;
        let border = field(g, d.v, "borderColor")?;
        let border_color = if border.v == UNDEF {
            None
        } else {
            let (color, feature) = match text(g, border.v, "")?.as_str() {
                "transparent-black" => (
                    wgpu::SamplerBorderColor::TransparentBlack,
                    wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER,
                ),
                "opaque-black" => (
                    wgpu::SamplerBorderColor::OpaqueBlack,
                    wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER,
                ),
                "opaque-white" => (
                    wgpu::SamplerBorderColor::OpaqueWhite,
                    wgpu::Features::ADDRESS_MODE_CLAMP_TO_BORDER,
                ),
                "zero" => (
                    wgpu::SamplerBorderColor::Zero,
                    wgpu::Features::ADDRESS_MODE_CLAMP_TO_ZERO,
                ),
                _ => {
                    invalid(g, "Invalid GPUSamplerBorderColor")?;
                    unreachable!()
                }
            };
            if !c.features.contains(feature) {
                invalid(g, "borderColor requires wgpu-address-mode-clamp-to-border, or wgpu-address-mode-clamp-to-zero for 'zero'")?;
            }
            Some(color)
        };
        let mag_filter = parse_filter(g, field(g, d.v, "magFilter")?.v)?;
        let min_filter = parse_filter(g, field(g, d.v, "minFilter")?.v)?;
        let mipmap_filter = parse_mipmap(g, field(g, d.v, "mipmapFilter")?.v)?;
        let lod_min_clamp = float(g, field(g, d.v, "lodMinClamp")?.v, 0.)?;
        let lod_max_clamp = float(g, field(g, d.v, "lodMaxClamp")?.v, 32.)?;
        let cmp = field(g, d.v, "compare")?;
        let compare = if cmp.v == UNDEF {
            None
        } else {
            Some(parse_compare(g, cmp.v)?)
        };
        let anisotropy = uint(g, field(g, d.v, "maxAnisotropy")?.v, 1)?;
        let anisotropy_clamp = u16::try_from(anisotropy).map_err(|_| {
            throw_type_error(g, "maxAnisotropy exceeds unsigned short");
        })?;
        let sampler = checked(g, &c, || {
            c.context.device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(&label),
                address_mode_u,
                address_mode_v,
                address_mode_w,
                mag_filter,
                min_filter,
                mipmap_filter,
                lod_min_clamp,
                lod_max_clamp,
                compare,
                anisotropy_clamp,
                border_color,
            })
        });
        Ok(wrap_labeled(
            g,
            Kind::Sampler,
            Some(c),
            Resource::Sampler(sampler),
            &label,
        ))
    })
}
unsafe fn blend_component(g: *mut c_void, v: u64) -> Result<wgpu::BlendComponent, ()> {
    let v = Val::new(g, v);
    let src = field(g, v.v, "srcFactor")?;
    let dst = field(g, v.v, "dstFactor")?;
    let src_factor = parse_blend_factor(g, src.v)?;
    let dst_factor = if dst.v == UNDEF {
        wgpu::BlendFactor::Zero
    } else {
        parse_blend_factor(g, dst.v)?
    };
    let operation = parse_blend_op(g, field(g, v.v, "operation")?.v)?;
    Ok(wgpu::BlendComponent {
        src_factor,
        dst_factor,
        operation,
    })
}
unsafe fn stencil_face(g: *mut c_void, v: u64) -> Result<wgpu::StencilFaceState, ()> {
    let v = Val::new(g, v);
    Ok(wgpu::StencilFaceState {
        compare: parse_compare(g, field(g, v.v, "compare")?.v)?,
        fail_op: parse_stencil_op(g, field(g, v.v, "failOp")?.v)?,
        depth_fail_op: parse_stencil_op(g, field(g, v.v, "depthFailOp")?.v)?,
        pass_op: parse_stencil_op(g, field(g, v.v, "passOp")?.v)?,
    })
}
unsafe fn depth_state(
    g: *mut c_void,
    v: u64,
    c: &Client,
) -> Result<Option<wgpu::DepthStencilState>, ()> {
    if v == UNDEF {
        return Ok(None);
    }
    let v = Val::new(g, v);
    let format = parse_format(g, required(g, v.v, "format")?.v, c)?;
    let dw = field(g, v.v, "depthWriteEnabled")?;
    let dc = field(g, v.v, "depthCompare")?;
    Ok(Some(wgpu::DepthStencilState {
        format,
        depth_write_enabled: if dw.v == UNDEF {
            None
        } else {
            Some(boolean(g, dw.v))
        },
        depth_compare: if dc.v == UNDEF {
            None
        } else {
            Some(parse_compare(g, dc.v)?)
        },
        stencil: wgpu::StencilState {
            front: stencil_face(g, field(g, v.v, "stencilFront")?.v)?,
            back: stencil_face(g, field(g, v.v, "stencilBack")?.v)?,
            read_mask: uint(g, field(g, v.v, "stencilReadMask")?.v, u32::MAX)?,
            write_mask: uint(g, field(g, v.v, "stencilWriteMask")?.v, u32::MAX)?,
        },
        bias: wgpu::DepthBiasState {
            constant: signed(g, field(g, v.v, "depthBias")?.v, 0)?,
            slope_scale: float(g, field(g, v.v, "depthBiasSlopeScale")?.v, 0.)?,
            clamp: float(g, field(g, v.v, "depthBiasClamp")?.v, 0.)?,
        },
    }))
}
struct VertexLayout {
    stride: u64,
    step: wgpu::VertexStepMode,
    attributes: Vec<wgpu::VertexAttribute>,
}
struct FragmentSpec {
    shader: compute::Shader,
    entry: Option<String>,
    constants: Vec<(String, f64)>,
    targets: Vec<Option<wgpu::ColorTargetState>>,
}
struct TaskSpec {
    shader: compute::Shader,
    entry: Option<String>,
    constants: Vec<(String, f64)>,
}
/// A render pipeline's: for a mesh pipeline, `vertex_*` is its mesh stage.
struct RenderSpec {
    label: String,
    layout: Option<compute::PipelineLayout>,
    vertex_shader: compute::Shader,
    vertex_entry: Option<String>,
    vertex_constants: Vec<(String, f64)>,
    mesh: Option<Option<TaskSpec>>,
    buffers: Vec<Option<VertexLayout>>,
    fragment: Option<FragmentSpec>,
    primitive: wgpu::PrimitiveState,
    depth_stencil: Option<wgpu::DepthStencilState>,
    multisample: wgpu::MultisampleState,
    multiview_mask: Option<std::num::NonZeroU32>,
    plan: Option<passthrough::Plan>,
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Views {
    Pipeline,
    MeshPipeline,
    /// A pass or bundle, which may draw with either kind of pipeline.
    Pass,
}
/// `multiviewMask`: the views a pass, pipeline or bundle renders, one bit per array layer.
pub(super) unsafe fn multiview_mask(
    g: *mut c_void,
    descriptor: u64,
    c: &Client,
    of: Views,
) -> Result<Option<std::num::NonZeroU32>, ()> {
    let v = field(g, descriptor, "multiviewMask")?;
    if v.v == UNDEF {
        return Ok(None);
    }
    if !c.features.contains(wgpu::Features::MULTIVIEW) {
        invalid(g, "multiviewMask requires wgpu-multiview")?;
    }
    if of == Views::MeshPipeline
        && !c
            .features
            .contains(wgpu::Features::EXPERIMENTAL_MESH_SHADER_MULTIVIEW)
    {
        invalid(
            g,
            "multiviewMask on a mesh pipeline requires wgpu-mesh-shader-multiview",
        )?;
    }
    let Some(mask) = std::num::NonZeroU32::new(uint(g, v.v, 0)?) else {
        invalid(g, "multiviewMask must name at least one view")?;
        unreachable!()
    };
    let views = match of {
        Views::Pipeline => c.limits.max_multiview_view_count,
        Views::MeshPipeline => c.limits.max_mesh_multiview_view_count,
        Views::Pass => c
            .limits
            .max_multiview_view_count
            .max(c.limits.max_mesh_multiview_view_count),
    };
    if 32 - mask.leading_zeros() > views {
        invalid(
            g,
            &format!("multiviewMask names a view at or above the device's {views} views"),
        )?;
    }
    Ok(Some(mask))
}
impl RenderSpec {
    fn buffers(&self) -> Vec<Option<wgpu::VertexBufferLayout<'_>>> {
        self.buffers
            .iter()
            .map(|v| {
                v.as_ref().map(|v| wgpu::VertexBufferLayout {
                    array_stride: v.stride,
                    step_mode: v.step,
                    attributes: &v.attributes,
                })
            })
            .collect()
    }

    fn build(
        &self,
        context: &backend::Context,
        blobs: Option<&[passthrough::Module]>,
    ) -> wgpu::RenderPipeline {
        let device = &context.device;
        fn refs(c: &[(String, f64)]) -> Vec<(&str, f64)> {
            c.iter().map(|(n, v)| (n.as_str(), *v)).collect()
        }
        let vertex_constants = refs(&self.vertex_constants);
        let fragment_constants = self
            .fragment
            .as_ref()
            .map_or_else(Vec::new, |f| refs(&f.constants));
        let buffers = self.buffers();
        let wgsl_vertex;
        let (vertex_module, vertex_entry) = match blobs {
            Some(m) => (&m[0].module, Some(m[0].function.as_str())),
            None => {
                wgsl_vertex = self.vertex_shader.wgsl(device);
                (&wgsl_vertex, self.vertex_entry.as_deref())
            }
        };
        let wgsl_fragment = match (blobs, &self.fragment) {
            (None, Some(f)) => Some(f.shader.wgsl(device)),
            _ => None,
        };
        let fragment = self.fragment.as_ref().map(|f| {
            let (module, entry) = match (blobs, &wgsl_fragment) {
                (Some(m), _) => (&m[1].module, Some(m[1].function.as_str())),
                (None, wgsl) => (wgsl.as_ref().unwrap(), f.entry.as_deref()),
            };
            wgpu::FragmentState {
                module,
                entry_point: entry,
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: &fragment_constants,
                    ..Default::default()
                },
                targets: &f.targets,
            }
        });
        if let Some(task) = &self.mesh {
            let task_constants = task.as_ref().map_or_else(Vec::new, |t| refs(&t.constants));
            let task_module = task.as_ref().map(|t| t.shader.wgsl(device));
            return device.create_mesh_pipeline(&wgpu::MeshPipelineDescriptor {
                label: Some(&self.label),
                layout: self.layout.as_ref().map(|l| &l.raw),
                task: task
                    .as_ref()
                    .zip(task_module.as_ref())
                    .map(|(t, module)| wgpu::TaskState {
                        module,
                        entry_point: t.entry.as_deref(),
                        compilation_options: wgpu::PipelineCompilationOptions {
                            constants: &task_constants,
                            ..Default::default()
                        },
                    }),
                mesh: wgpu::MeshState {
                    module: vertex_module,
                    entry_point: vertex_entry,
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants: &vertex_constants,
                        ..Default::default()
                    },
                },
                primitive: self.primitive,
                depth_stencil: self.depth_stencil.clone(),
                multisample: self.multisample,
                fragment,
                multiview: self.multiview_mask,
                cache: context.pipeline_cache().map(|c| &c.cache),
            });
        }
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(&self.label),
            layout: self.layout.as_ref().map(|l| &l.raw),
            vertex: wgpu::VertexState {
                module: vertex_module,
                entry_point: vertex_entry,
                compilation_options: wgpu::PipelineCompilationOptions {
                    constants: &vertex_constants,
                    ..Default::default()
                },
                buffers: &buffers,
            },
            primitive: self.primitive,
            depth_stencil: self.depth_stencil.clone(),
            multisample: self.multisample,
            fragment,
            multiview_mask: self.multiview_mask,
            cache: context.pipeline_cache().map(|c| &c.cache),
        })
    }

    fn plan(&self, c: &Client) -> Option<passthrough::Plan> {
        if self.mesh.is_some() {
            return None;
        }
        let buffers = self.buffers();
        let no_targets = [];
        let check = passthrough::RenderCheck {
            buffers: &buffers,
            targets: self
                .fragment
                .as_ref()
                .map_or(&no_targets[..], |f| &f.targets),
            topology: self.primitive.topology,
            depth_stencil: self.depth_stencil.as_ref().map(|d| d.format),
            alpha_to_coverage: self.multisample.alpha_to_coverage_enabled,
        };
        passthrough::render_plan(
            c,
            self.layout.as_ref(),
            passthrough::StageRef {
                shader: &self.vertex_shader,
                entry: self.vertex_entry.as_deref(),
                constants: !self.vertex_constants.is_empty(),
            },
            self.fragment.as_ref().map(|f| passthrough::StageRef {
                shader: &f.shader,
                entry: f.entry.as_deref(),
                constants: !f.constants.is_empty(),
            }),
            &check,
            self.multisample.count > 1,
        )
    }

    fn make(
        mut self,
        context: &backend::Context,
    ) -> (wgpu::RenderPipeline, Option<passthrough::Fallback>) {
        let plan = self.plan.take();
        let mut shaders = vec![&self.vertex_shader];
        shaders.extend(self.fragment.as_ref().map(|f| &f.shader));
        passthrough::make(
            &context.device,
            plan,
            passthrough::any_set(&shaders),
            |m| self.build(context, Some(m)),
            || self.build(context, None),
        )
    }
}
unsafe fn create_pipeline(g: *mut c_void, cf: *mut c_void, mesh: bool) -> Result<u64, ()> {
    let (c, spec) = render_spec(g, cf, mesh)?;
    let label = spec.label.clone();
    let pipeline = compute::made(g, &c, || spec.make(&c.context));
    Ok(wrap_labeled(
        g,
        Kind::RenderPipeline,
        Some(c),
        Resource::RenderPipeline(pipeline),
        &label,
    ))
}
unsafe fn create_pipeline_async(g: *mut c_void, cf: *mut c_void, mesh: bool) -> Result<u64, ()> {
    let Ok((c, spec)) = render_spec(g, cf, mesh) else {
        return Ok(rejected_from_exception(g));
    };
    let label = spec.label.clone();
    Ok(compute::pipeline_async(
        g,
        cf,
        c,
        label,
        move |context| spec.make(context),
        |raw| (Kind::RenderPipeline, Resource::RenderPipeline(raw)),
    ))
}
#[redjs::host_fn]
unsafe fn create_render_pipeline(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || create_pipeline(g, cf, false))
}
#[redjs::host_fn]
unsafe fn create_render_pipeline_async(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || create_pipeline_async(g, cf, false))
}
#[redjs::host_fn]
unsafe fn create_mesh_pipeline(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || create_pipeline(g, cf, true))
}
#[redjs::host_fn]
unsafe fn create_mesh_pipeline_async(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || create_pipeline_async(g, cf, true))
}
/// A `GPUProgrammableStage`: its module, entry point and constants.
unsafe fn stage(g: *mut c_void, stage: u64, c: &Arc<Client>) -> Result<TaskSpec, ()> {
    let shader = owned(g, required(g, stage, "module")?.v, Kind::Shader, c)?;
    let Resource::Shader(shader) = shader.resource else {
        unreachable!()
    };
    let entry = field(g, stage, "entryPoint")?;
    Ok(TaskSpec {
        shader,
        entry: if entry.v == UNDEF {
            None
        } else {
            Some(text(g, entry.v, "")?)
        },
        constants: compute::stage_constants(g, stage)?,
    })
}
/// `mesh`: parses a `GPUMeshPipelineDescriptor`, with `task` and `mesh` stages in place of `vertex`.
unsafe fn render_spec(
    g: *mut c_void,
    cf: *mut c_void,
    mesh: bool,
) -> Result<(Arc<Client>, RenderSpec), ()> {
    {
        let h = this(g, cf, Kind::Device)?;
        let c = client(g, &h)?;
        if mesh
            && !c
                .features
                .contains(wgpu::Features::EXPERIMENTAL_MESH_SHADER)
        {
            invalid(g, "Mesh pipelines need the 'wgpu-mesh-shader' feature")?;
        }
        let d = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, d.v, "label")?.v, "")?;
        let layout = compute::parse_pipeline_layout(g, d.v, &c)?;
        let vertex = required(g, d.v, if mesh { "mesh" } else { "vertex" })?;
        let TaskSpec {
            shader: vs,
            entry: vs_entry,
            constants: vs_constants,
        } = stage(g, vertex.v, &c)?;
        let task = if mesh {
            let task = field(g, d.v, "task")?;
            Some(if task.v == UNDEF {
                None
            } else {
                Some(stage(g, task.v, &c)?)
            })
        } else {
            None
        };
        let mut vertex_owned = Vec::new();
        let mut attribute_count = 0usize;
        let buffers = if mesh {
            None
        } else {
            Some(field(g, vertex.v, "buffers")?)
        };
        for v in seq(g, buffers.as_ref().map_or(UNDEF, |b| b.v))? {
            if v.v == NULL {
                vertex_owned.push(None);
                continue;
            }
            let stride = num(g, required(g, v.v, "arrayStride")?.v, 0)?;
            let step = parse_step(g, field(g, v.v, "stepMode")?.v)?;
            let mut attributes = Vec::new();
            for a in seq(g, required(g, v.v, "attributes")?.v)? {
                let location = uint(g, required(g, a.v, "shaderLocation")?.v, 0)?;
                if location >= c.limits.max_vertex_attributes {
                    invalid(g, "shaderLocation exceeds logical device limits")?;
                }
                attributes.push(wgpu::VertexAttribute {
                    format: parse_vertex_format(g, required(g, a.v, "format")?.v)?,
                    offset: num(g, required(g, a.v, "offset")?.v, 0)?,
                    shader_location: location,
                });
            }
            attribute_count += attributes.len();
            if stride > c.limits.max_vertex_buffer_array_stride as u64 {
                invalid(g, "arrayStride exceeds logical device limits")?;
            }
            vertex_owned.push(Some(VertexLayout {
                stride,
                step,
                attributes,
            }));
        }
        if vertex_owned.len() > c.limits.max_vertex_buffers as usize
            || attribute_count > c.limits.max_vertex_attributes as usize
        {
            invalid(g, "Vertex buffers exceed logical device limits")?;
        }
        let fragment = field(g, d.v, "fragment")?;
        let mut fs_module = None;
        let mut fs_entry = None;
        let mut targets = Vec::new();
        let mut fs_constants = Vec::new();
        if fragment.v != UNDEF {
            let shader = owned(g, required(g, fragment.v, "module")?.v, Kind::Shader, &c)?;
            let Resource::Shader(shader) = shader.resource else {
                unreachable!()
            };
            fs_module = Some(shader);
            let ep = field(g, fragment.v, "entryPoint")?;
            if ep.v != UNDEF {
                fs_entry = Some(text(g, ep.v, "")?);
            }
            fs_constants = compute::stage_constants(g, fragment.v)?;
            for t in seq(g, required(g, fragment.v, "targets")?.v)? {
                if t.v == NULL {
                    targets.push(None);
                    continue;
                }
                let format = parse_format(g, required(g, t.v, "format")?.v, &c)?;
                let b = field(g, t.v, "blend")?;
                let blend = if b.v == UNDEF {
                    None
                } else {
                    Some(wgpu::BlendState {
                        color: blend_component(g, required(g, b.v, "color")?.v)?,
                        alpha: blend_component(g, required(g, b.v, "alpha")?.v)?,
                    })
                };
                if blend.as_ref().is_some_and(|b| {
                    b.color.src_factor.uses_second_blend_source()
                        || b.color.dst_factor.uses_second_blend_source()
                        || b.alpha.src_factor.uses_second_blend_source()
                        || b.alpha.dst_factor.uses_second_blend_source()
                }) && !c.features.contains(wgpu::Features::DUAL_SOURCE_BLENDING)
                {
                    invalid(
                        g,
                        "Dual source blending was not enabled on the logical device",
                    )?;
                }
                let mask = uint(g, field(g, t.v, "writeMask")?.v, 15)?;
                let write_mask = wgpu::ColorWrites::from_bits(mask).ok_or_else(|| {
                    throw_type_error(g, "Invalid GPUColorWrite flags");
                })?;
                targets.push(Some(wgpu::ColorTargetState {
                    format,
                    blend,
                    write_mask,
                }));
            }
        }
        if targets.len() > c.limits.max_color_attachments as usize {
            invalid(g, "Color target count exceeds logical device limits")?;
        }
        let target_bytes: u32 = targets
            .iter()
            .flatten()
            .filter_map(|t| t.format.target_pixel_byte_cost())
            .sum();
        if target_bytes > c.limits.max_color_attachment_bytes_per_sample {
            invalid(
                g,
                "Color target bytes per sample exceed logical device limits",
            )?;
        }
        let p = field(g, d.v, "primitive")?;
        let strip = field(g, p.v, "stripIndexFormat")?;
        let cull = text(g, field(g, p.v, "cullMode")?.v, "none")?;
        let cull_mode = match cull.as_str() {
            "none" => None,
            "front" => Some(wgpu::Face::Front),
            "back" => Some(wgpu::Face::Back),
            _ => {
                invalid(g, "Invalid GPUCullMode")?;
                unreachable!()
            }
        };
        let primitive = wgpu::PrimitiveState {
            topology: parse_topology(g, field(g, p.v, "topology")?.v)?,
            strip_index_format: if strip.v == UNDEF {
                None
            } else {
                Some(parse_index(g, strip.v)?)
            },
            front_face: parse_front(g, field(g, p.v, "frontFace")?.v)?,
            cull_mode,
            unclipped_depth: boolean(g, field(g, p.v, "unclippedDepth")?.v),
            polygon_mode: match text(g, field(g, p.v, "polygonMode")?.v, "fill")?.as_str() {
                "fill" => wgpu::PolygonMode::Fill,
                "line" if c.features.contains(wgpu::Features::POLYGON_MODE_LINE) => {
                    wgpu::PolygonMode::Line
                }
                _ => {
                    invalid(g, "Invalid or unrequested GPUPrimitiveState.polygonMode")?;
                    unreachable!()
                }
            },
            conservative: boolean(g, field(g, p.v, "conservative")?.v),
        };
        if primitive.unclipped_depth && !c.features.contains(wgpu::Features::DEPTH_CLIP_CONTROL) {
            invalid(g, "unclippedDepth requires depth-clip-control")?;
        }
        if primitive.conservative
            && !c
                .features
                .contains(wgpu::Features::CONSERVATIVE_RASTERIZATION)
        {
            invalid(g, "conservative requires wgpu-conservative-rasterization")?;
        }
        let depth_stencil = depth_state(g, field(g, d.v, "depthStencil")?.v, &c)?;
        if depth_stencil
            .as_ref()
            .is_some_and(|d| !c.features.contains(d.format.required_features()))
        {
            invalid(g, "Depth format requires an unrequested feature")?;
        }
        let ms = field(g, d.v, "multisample")?;
        let multisample = wgpu::MultisampleState {
            count: uint(g, field(g, ms.v, "count")?.v, 1)?,
            mask: uint(g, field(g, ms.v, "mask")?.v, u32::MAX)? as u64,
            alpha_to_coverage_enabled: boolean(g, field(g, ms.v, "alphaToCoverageEnabled")?.v),
        };
        for target in targets.iter().flatten() {
            let caps = format_features(&c, target.format);
            if !caps
                .allowed_usages
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
                || !caps.flags.sample_count_supported(multisample.count)
                || (target.blend.is_some()
                    && !caps
                        .flags
                        .contains(wgpu::TextureFormatFeatureFlags::BLENDABLE))
            {
                invalid(
                    g,
                    "Color target requires unsupported logical device capabilities",
                )?;
            }
        }
        let fragment = fs_module.map(|shader| FragmentSpec {
            shader,
            entry: fs_entry,
            constants: fs_constants,
            targets,
        });
        let mut spec = RenderSpec {
            label,
            layout,
            vertex_shader: vs,
            vertex_entry: vs_entry,
            vertex_constants: vs_constants,
            mesh: task,
            buffers: vertex_owned,
            fragment,
            primitive,
            depth_stencil,
            multisample,
            multiview_mask: multiview_mask(
                g,
                d.v,
                &c,
                if mesh {
                    Views::MeshPipeline
                } else {
                    Views::Pipeline
                },
            )?,
            plan: None,
        };
        spec.plan = spec.plan(&c);
        Ok((c, spec))
    }
}
#[redjs::host_fn]
unsafe fn render_layout(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::RenderPipeline)?;
        let c = client(g, &h)?;
        let Resource::RenderPipeline(p) = h.resource else {
            unreachable!()
        };
        let index = uint(g, cf_arg(cf, 0), 0)?;
        let layout = checked(g, &c, || p.get_bind_group_layout(index));
        Ok(wrap(
            g,
            Kind::BindGroupLayout,
            Some(c),
            Resource::BindGroupLayout(compute::GroupLayout::derived(layout)),
        ))
    })
}

struct ColorAttachment {
    view: TextureView,
    resolve: Option<TextureView>,
    depth_slice: Option<u32>,
    ops: wgpu::Operations<wgpu::Color>,
}
unsafe fn load_color(g: *mut c_void, v: u64) -> Result<wgpu::Operations<wgpu::Color>, ()> {
    let v = Val::new(g, v);
    let op = text(g, required(g, v.v, "loadOp")?.v, "")?;
    let load = match op.as_str() {
        "load" => wgpu::LoadOp::Load,
        "clear" => wgpu::LoadOp::Clear(color(g, field(g, v.v, "clearValue")?.v)?),
        _ => {
            invalid(g, "Invalid GPULoadOp")?;
            unreachable!()
        }
    };
    let store = parse_store(g, required(g, v.v, "storeOp")?.v)?;
    Ok(wgpu::Operations { load, store })
}
unsafe fn depth_ops(g: *mut c_void, v: u64) -> Result<Option<wgpu::Operations<f32>>, ()> {
    if boolean(g, field(g, v, "depthReadOnly")?.v) {
        return Ok(None);
    }
    let op = field(g, v, "depthLoadOp")?;
    if op.v == UNDEF {
        return Ok(None);
    }
    let op = text(g, op.v, "")?;
    let load = match op.as_str() {
        "load" => wgpu::LoadOp::Load,
        "clear" => wgpu::LoadOp::Clear(float(g, required(g, v, "depthClearValue")?.v, 0.)?),
        _ => {
            invalid(g, "Invalid depthLoadOp")?;
            unreachable!()
        }
    };
    Ok(Some(wgpu::Operations {
        load,
        store: parse_store(g, required(g, v, "depthStoreOp")?.v)?,
    }))
}
unsafe fn stencil_ops(g: *mut c_void, v: u64) -> Result<Option<wgpu::Operations<u32>>, ()> {
    if boolean(g, field(g, v, "stencilReadOnly")?.v) {
        return Ok(None);
    }
    let op = field(g, v, "stencilLoadOp")?;
    if op.v == UNDEF {
        return Ok(None);
    }
    let op = text(g, op.v, "")?;
    let load = match op.as_str() {
        "load" => wgpu::LoadOp::Load,
        "clear" => wgpu::LoadOp::Clear(uint(g, field(g, v, "stencilClearValue")?.v, 0)?),
        _ => {
            invalid(g, "Invalid stencilLoadOp")?;
            unreachable!()
        }
    };
    Ok(Some(wgpu::Operations {
        load,
        store: parse_store(g, required(g, v, "stencilStoreOp")?.v)?,
    }))
}
#[redjs::host_fn]
unsafe fn begin_render_pass(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(owner) = h.resource else {
            unreachable!()
        };
        let d = Val::new(g, cf_arg(cf, 0));
        let label = text(g, field(g, d.v, "label")?.v, "")?;
        let occlusion = query::occlusion_set(g, d.v, &c)?;
        let timestamps = query::timestamp_writes(g, d.v, &c)?;
        let multiview = multiview_mask(g, d.v, &c, Views::Pass)?;
        let mut colors = Vec::new();
        for a in seq(g, required(g, d.v, "colorAttachments")?.v)? {
            if a.v == NULL {
                colors.push(None);
                continue;
            }
            let view = owned(g, required(g, a.v, "view")?.v, Kind::TextureView, &c)?;
            let Resource::TextureView(view) = view.resource else {
                unreachable!()
            };
            let resolve = field(g, a.v, "resolveTarget")?;
            let resolve = if resolve.v == UNDEF {
                None
            } else {
                let h = owned(g, resolve.v, Kind::TextureView, &c)?;
                let Resource::TextureView(view) = h.resource else {
                    unreachable!()
                };
                Some(view)
            };
            colors.push(Some(ColorAttachment {
                view,
                resolve,
                depth_slice: optional_u32(g, field(g, a.v, "depthSlice")?.v)?,
                ops: load_color(g, a.v)?,
            }));
        }
        if colors.len() > c.limits.max_color_attachments as usize {
            invalid(
                g,
                "Render pass exceeds logical device color attachment limit",
            )?;
        }
        let ds = field(g, d.v, "depthStencilAttachment")?;
        let mut depth_view = None;
        let mut dops = None;
        let mut sops = None;
        if ds.v != UNDEF {
            let h = owned(g, required(g, ds.v, "view")?.v, Kind::TextureView, &c)?;
            let Resource::TextureView(view) = h.resource else {
                unreachable!()
            };
            depth_view = Some(view);
            dops = depth_ops(g, ds.v)?;
            sops = stencil_ops(g, ds.v)?;
        }
        let color_refs = colors
            .iter()
            .map(|a| {
                a.as_ref().map(|a| wgpu::RenderPassColorAttachment {
                    view: &a.view.raw,
                    depth_slice: a.depth_slice,
                    resolve_target: a.resolve.as_ref().map(|v| &v.raw),
                    ops: a.ops,
                })
            })
            .collect::<Vec<_>>();
        let mut resources = Vec::new();
        for color in colors.iter().flatten() {
            resources.push(Resource::TextureView(color.view.clone()));
            if let Some(resolve) = &color.resolve {
                resources.push(Resource::TextureView(resolve.clone()));
            }
        }
        if let Some(depth) = &depth_view {
            resources.push(Resource::TextureView(depth.clone()));
        }
        for set in occlusion.iter().chain(timestamps.as_ref().map(|t| &t.set)) {
            resources.push(Resource::QuerySet(set.clone()));
        }
        compute::retain_encoder(&owner, &resources);
        let pass = compute::with_encoder(g, &c, &owner, |encoder| {
            encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some(&label),
                    color_attachments: &color_refs,
                    depth_stencil_attachment: depth_view.as_ref().map(|view| {
                        wgpu::RenderPassDepthStencilAttachment {
                            view: &view.raw,
                            depth_ops: dops,
                            stencil_ops: sops,
                        }
                    }),
                    timestamp_writes: timestamps.as_ref().map(|t| {
                        wgpu::RenderPassTimestampWrites {
                            query_set: &t.set.raw,
                            beginning_of_pass_write_index: t.beginning,
                            end_of_pass_write_index: t.end,
                        }
                    }),
                    occlusion_query_set: occlusion.as_ref().map(|set| &set.raw),
                    multiview_mask: multiview,
                })
                .forget_lifetime()
        })?;
        owner.lock().unwrap().active = true;
        Ok(wrap_labeled(
            g,
            Kind::RenderPass,
            Some(c.clone()),
            Resource::RenderPass(Arc::new(Mutex::new(RenderPass {
                raw: Some(pass),
                owner,
                client: c,
            }))),
            &label,
        ))
    })
}
pub(super) unsafe fn with_pass<T>(
    g: *mut c_void,
    c: &Arc<Client>,
    pass: &Arc<Mutex<RenderPass>>,
    f: impl FnOnce(&mut wgpu::RenderPass<'static>) -> T,
) -> Result<T, ()> {
    let mut pass = pass.lock().unwrap();
    let Some(raw) = pass.raw.as_mut() else {
        drop(pass);
        invalid(g, "Render pass has ended")?;
        unreachable!()
    };
    // wgpu-core records errors on an open render pass for CommandEncoder::finish.
    // Its only immediate recording error is an ended pass, rejected above.
    let result = f(raw);
    drop(pass);
    route_errors(g, c.id, c.take_errors());
    Ok(result)
}
pub(super) unsafe fn retain_pass(
    g: *mut c_void,
    pass: &Arc<Mutex<RenderPass>>,
    resources: &[Resource],
) -> Result<(), ()> {
    let owner = {
        let pass = pass.lock().unwrap();
        if pass.raw.is_none() {
            drop(pass);
            return invalid(g, "Render pass has ended");
        }
        pass.owner.clone()
    };
    compute::retain_encoder(&owner, resources);
    Ok(())
}

pub(super) unsafe fn pass_this(
    g: *mut c_void,
    cf: *mut c_void,
) -> Result<(Arc<Client>, Arc<Mutex<RenderPass>>), ()> {
    let h = this(g, cf, Kind::RenderPass)?;
    let c = client(g, &h)?;
    let Resource::RenderPass(pass) = h.resource else {
        unreachable!()
    };
    Ok((c, pass))
}
#[redjs::host_fn]
unsafe fn pass_pipeline(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let h = owned(g, cf_arg(cf, 0), Kind::RenderPipeline, &c)?;
        let Resource::RenderPipeline(p) = h.resource else {
            unreachable!()
        };
        with_pass(g, &c, &pass, |raw| raw.set_pipeline(&p))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_bind_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let index = uint(g, cf_arg(cf, 0), 0)?;
        if index >= c.limits.max_bind_groups {
            invalid(g, "Bind group index exceeds logical device limit")?;
        }
        let group = if cf_arg(cf, 1) == NULL {
            None
        } else {
            let h = owned(g, cf_arg(cf, 1), Kind::BindGroup, &c)?;
            let Resource::BindGroup(b) = h.resource else {
                unreachable!()
            };
            Some(b)
        };
        let offsets = compute::dynamic_offsets(g, cf, 2)?;
        if let Some(group) = &group {
            retain_pass(g, &pass, &[Resource::BindGroup(group.clone())])?;
        }
        with_pass(g, &c, &pass, |raw| {
            raw.set_bind_group(index, group.as_ref().map(|b| &b.raw), &offsets)
        })?;
        Ok(UNDEF)
    })
}
pub(super) unsafe fn buffer_range(
    g: *mut c_void,
    cf: *mut c_void,
    c: &Arc<Client>,
    buffer_arg: u32,
    offset_arg: u32,
    size_arg: u32,
) -> Result<(Arc<buffer::Buffer>, std::ops::Range<u64>), ()> {
    let h = owned(g, cf_arg(cf, buffer_arg), Kind::Buffer, c)?;
    let Resource::Buffer(b) = h.resource else {
        unreachable!()
    };
    let offset = num(g, cf_arg(cf, offset_arg), 0)?;
    let size = num(g, cf_arg(cf, size_arg), b.size.saturating_sub(offset))?;
    let Some(end) = offset.checked_add(size) else {
        invalid(g, "GPU buffer range overflow")?;
        unreachable!()
    };
    if !b.valid || offset >= end || end > b.raw.size() {
        invalid(g, "GPU buffer range is empty or out of bounds")?;
    }
    Ok((b, offset..end))
}
#[redjs::host_fn]
unsafe fn pass_vertex_buffer(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let slot = uint(g, cf_arg(cf, 0), 0)?;
        if slot >= c.limits.max_vertex_buffers {
            invalid(g, "Vertex slot exceeds logical device limit")?;
        }
        if cf_arg(cf, 1) == NULL {
            with_pass(g, &c, &pass, |raw| raw.set_vertex_buffer(slot, None))?;
            return Ok(UNDEF);
        }
        let (b, range) = buffer_range(g, cf, &c, 1, 2, 3)?;
        retain_pass(g, &pass, &[Resource::Buffer(b.clone())])?;
        with_pass(g, &c, &pass, |raw| {
            raw.set_vertex_buffer(slot, b.raw.slice(range))
        })?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_index_buffer(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let format = parse_index(g, cf_arg(cf, 1))?;
        let (b, range) = buffer_range(g, cf, &c, 0, 2, 3)?;
        retain_pass(g, &pass, &[Resource::Buffer(b.clone())])?;
        with_pass(g, &c, &pass, |raw| {
            raw.set_index_buffer(b.raw.slice(range), format)
        })?;
        Ok(UNDEF)
    })
}
pub(super) unsafe fn draw_range(
    g: *mut c_void,
    start: u32,
    count: u32,
) -> Result<std::ops::Range<u32>, ()> {
    let Some(end) = start.checked_add(count) else {
        invalid(g, "GPU draw range overflows unsigned long")?;
        unreachable!()
    };
    Ok(start..end)
}
#[redjs::host_fn]
unsafe fn pass_draw(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let count = uint(g, cf_arg(cf, 0), 0)?;
        let instances = uint(g, cf_arg(cf, 1), 1)?;
        let first = uint(g, cf_arg(cf, 2), 0)?;
        let first_instance = uint(g, cf_arg(cf, 3), 0)?;
        let vertices = draw_range(g, first, count)?;
        let instances = draw_range(g, first_instance, instances)?;
        with_pass(g, &c, &pass, |raw| raw.draw(vertices, instances))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_draw_indexed(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let count = uint(g, cf_arg(cf, 0), 0)?;
        let instances = uint(g, cf_arg(cf, 1), 1)?;
        let first = uint(g, cf_arg(cf, 2), 0)?;
        let base = signed(g, cf_arg(cf, 3), 0)?;
        let first_instance = uint(g, cf_arg(cf, 4), 0)?;
        let indices = draw_range(g, first, count)?;
        let instances = draw_range(g, first_instance, instances)?;
        with_pass(g, &c, &pass, |raw| {
            raw.draw_indexed(indices, base, instances)
        })?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_viewport(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let x = float(g, cf_arg(cf, 0), 0.)?;
        let y = float(g, cf_arg(cf, 1), 0.)?;
        let w = float(g, cf_arg(cf, 2), 0.)?;
        let h = float(g, cf_arg(cf, 3), 0.)?;
        let min = float(g, cf_arg(cf, 4), 0.)?;
        let max = float(g, cf_arg(cf, 5), 1.)?;
        with_pass(g, &c, &pass, |raw| raw.set_viewport(x, y, w, h, min, max))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_scissor(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let x = uint(g, cf_arg(cf, 0), 0)?;
        let y = uint(g, cf_arg(cf, 1), 0)?;
        let w = uint(g, cf_arg(cf, 2), 0)?;
        let h = uint(g, cf_arg(cf, 3), 0)?;
        with_pass(g, &c, &pass, |raw| raw.set_scissor_rect(x, y, w, h))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_blend(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let color = color(g, cf_arg(cf, 0))?;
        with_pass(g, &c, &pass, |raw| raw.set_blend_constant(color))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_stencil(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let reference = uint(g, cf_arg(cf, 0), 0)?;
        with_pass(g, &c, &pass, |raw| raw.set_stencil_reference(reference))?;
        Ok(UNDEF)
    })
}
pub(super) unsafe fn indirect_buffer(
    g: *mut c_void,
    cf: *mut c_void,
    c: &Arc<Client>,
) -> Result<(Arc<buffer::Buffer>, u64), ()> {
    let h = owned(g, cf_arg(cf, 0), Kind::Buffer, c)?;
    let Resource::Buffer(b) = h.resource else {
        unreachable!()
    };
    Ok((b, num(g, cf_arg(cf, 1), 0)?))
}
#[redjs::host_fn]
unsafe fn pass_draw_indirect(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let (b, offset) = indirect_buffer(g, cf, &c)?;
        retain_pass(g, &pass, &[Resource::Buffer(b.clone())])?;
        with_pass(g, &c, &pass, |raw| raw.draw_indirect(&b.raw, offset))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_draw_indexed_indirect(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let (b, offset) = indirect_buffer(g, cf, &c)?;
        retain_pass(g, &pass, &[Resource::Buffer(b.clone())])?;
        with_pass(g, &c, &pass, |raw| {
            raw.draw_indexed_indirect(&b.raw, offset)
        })?;
        Ok(UNDEF)
    })
}
/// A count draw's `countOffset`. wgpu does not check its alignment and D3D12 loses the device on
/// a misaligned one, so that is a validation error here, and `u64::MAX` past it makes wgpu-core
/// fail the pass as it would for any other invalid draw.
unsafe fn count_offset(g: *mut c_void, cf: *mut c_void, c: &Arc<Client>) -> Result<u64, ()> {
    let offset = num(g, cf_arg(cf, 3), 0)?;
    if offset % 4 != 0 {
        validation(g, c, "countOffset must be a multiple of 4");
        return Ok(u64::MAX);
    }
    Ok(offset)
}
/// `multiDrawIndirectCount(indirectBuffer, indirectOffset, countBuffer, countOffset, maxCount)`.
unsafe fn multi_draw_count(g: *mut c_void, cf: *mut c_void, indexed: bool) -> Result<u64, ()> {
    let (c, pass) = pass_this(g, cf)?;
    if !c
        .features
        .contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT)
    {
        invalid(
            g,
            "Count draws need the 'wgpu-multi-draw-indirect-count' feature",
        )?;
    }
    let (b, offset) = indirect_buffer(g, cf, &c)?;
    let h = owned(g, cf_arg(cf, 2), Kind::Buffer, &c)?;
    let Resource::Buffer(count) = h.resource else {
        unreachable!()
    };
    let count_offset = count_offset(g, cf, &c)?;
    let max = uint(g, cf_arg(cf, 4), 0)?;
    retain_pass(
        g,
        &pass,
        &[Resource::Buffer(b.clone()), Resource::Buffer(count.clone())],
    )?;
    with_pass(g, &c, &pass, |raw| {
        if indexed {
            raw.multi_draw_indexed_indirect_count(&b.raw, offset, &count.raw, count_offset, max)
        } else {
            raw.multi_draw_indirect_count(&b.raw, offset, &count.raw, count_offset, max)
        }
    })?;
    Ok(UNDEF)
}
#[redjs::host_fn]
unsafe fn pass_multi_draw_count(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || multi_draw_count(g, cf, false))
}
#[redjs::host_fn]
unsafe fn pass_multi_draw_indexed_count(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || multi_draw_count(g, cf, true))
}
unsafe fn mesh_pass(
    g: *mut c_void,
    cf: *mut c_void,
) -> Result<(Arc<Client>, Arc<Mutex<RenderPass>>), ()> {
    let (c, pass) = pass_this(g, cf)?;
    if !c
        .features
        .contains(wgpu::Features::EXPERIMENTAL_MESH_SHADER)
    {
        invalid(g, "Mesh draws need the 'wgpu-mesh-shader' feature")?;
    }
    Ok((c, pass))
}
#[redjs::host_fn]
unsafe fn pass_draw_mesh_tasks(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = mesh_pass(g, cf)?;
        let x = uint(g, cf_arg(cf, 0), 0)?;
        let y = uint(g, cf_arg(cf, 1), 1)?;
        let z = uint(g, cf_arg(cf, 2), 1)?;
        with_pass(g, &c, &pass, |raw| raw.draw_mesh_tasks(x, y, z))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_draw_mesh_tasks_indirect(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = mesh_pass(g, cf)?;
        let (b, offset) = indirect_buffer(g, cf, &c)?;
        retain_pass(g, &pass, &[Resource::Buffer(b.clone())])?;
        with_pass(g, &c, &pass, |raw| {
            raw.draw_mesh_tasks_indirect(&b.raw, offset)
        })?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_multi_draw_mesh_tasks_indirect(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = mesh_pass(g, cf)?;
        let (b, offset) = indirect_buffer(g, cf, &c)?;
        let count = uint(g, cf_arg(cf, 2), 0)?;
        retain_pass(g, &pass, &[Resource::Buffer(b.clone())])?;
        with_pass(g, &c, &pass, |raw| {
            raw.multi_draw_mesh_tasks_indirect(&b.raw, offset, count)
        })?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_multi_draw_mesh_tasks_indirect_count(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = mesh_pass(g, cf)?;
        if !c
            .features
            .contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT)
        {
            invalid(
                g,
                "Count draws need the 'wgpu-multi-draw-indirect-count' feature",
            )?;
        }
        let (b, offset) = indirect_buffer(g, cf, &c)?;
        let h = owned(g, cf_arg(cf, 2), Kind::Buffer, &c)?;
        let Resource::Buffer(count) = h.resource else {
            unreachable!()
        };
        let count_offset = count_offset(g, cf, &c)?;
        let max = uint(g, cf_arg(cf, 4), 0)?;
        retain_pass(
            g,
            &pass,
            &[Resource::Buffer(b.clone()), Resource::Buffer(count.clone())],
        )?;
        with_pass(g, &c, &pass, |raw| {
            raw.multi_draw_mesh_tasks_indirect_count(&b.raw, offset, &count.raw, count_offset, max)
        })?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_write_timestamp(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let (set, index) = query::timestamp_target(g, cf, &c, true)?;
        retain_pass(g, &pass, &[Resource::QuerySet(set.clone())])?;
        with_pass(g, &c, &pass, |raw| raw.write_timestamp(&set.raw, index))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_begin_occlusion(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let index = uint(g, cf_arg(cf, 0), 0)?;
        with_pass(g, &c, &pass, |raw| raw.begin_occlusion_query(index))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_end_occlusion(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        with_pass(g, &c, &pass, |raw| raw.end_occlusion_query())?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_immediates(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        if let Some((offset, bytes)) = compute::immediates(g, cf, &c)? {
            with_pass(g, &c, &pass, |raw| raw.set_immediates(offset, &bytes))?;
        }
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_push_debug_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let label = text(g, cf_arg(cf, 0), "undefined")?;
        with_pass(g, &c, &pass, |raw| raw.push_debug_group(&label))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_pop_debug_group(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        with_pass(g, &c, &pass, |raw| raw.pop_debug_group())?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn pass_insert_debug_marker(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let label = text(g, cf_arg(cf, 0), "undefined")?;
        with_pass(g, &c, &pass, |raw| raw.insert_debug_marker(&label))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn end_pass(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let (c, pass) = pass_this(g, cf)?;
        let (mut raw, owner) = {
            let mut p = pass.lock().unwrap();
            (p.raw.take(), p.owner.clone())
        };
        let Some(raw) = raw.take() else {
            invalid(g, "Render pass has already ended")?;
            unreachable!()
        };
        checked(g, &c, || drop(raw));
        owner.lock().unwrap().active = false;
        Ok(UNDEF)
    })
}

struct CopyTexture {
    texture: Arc<Texture>,
    mip: u32,
    origin: wgpu::Origin3d,
    aspect: wgpu::TextureAspect,
}
impl CopyTexture {
    fn descriptor(&self) -> wgpu::TexelCopyTextureInfo<'_> {
        wgpu::TexelCopyTextureInfo {
            texture: &self.texture.raw,
            mip_level: self.mip,
            origin: self.origin,
            aspect: self.aspect,
        }
    }
}
unsafe fn copy_texture(g: *mut c_void, v: u64, c: &Arc<Client>) -> Result<CopyTexture, ()> {
    let v = Val::new(g, v);
    let h = owned(g, required(g, v.v, "texture")?.v, Kind::Texture, c)?;
    let Resource::Texture(texture) = h.resource else {
        unreachable!()
    };
    Ok(CopyTexture {
        texture,
        mip: uint(g, field(g, v.v, "mipLevel")?.v, 0)?,
        origin: origin(g, field(g, v.v, "origin")?.v)?,
        aspect: parse_aspect(g, field(g, v.v, "aspect")?.v, c)?,
    })
}
unsafe fn copy_layout(g: *mut c_void, v: u64) -> Result<wgpu::TexelCopyBufferLayout, ()> {
    let v = Val::new(g, v);
    Ok(wgpu::TexelCopyBufferLayout {
        offset: num(g, field(g, v.v, "offset")?.v, 0)?,
        bytes_per_row: optional_u32(g, field(g, v.v, "bytesPerRow")?.v)?,
        rows_per_image: optional_u32(g, field(g, v.v, "rowsPerImage")?.v)?,
    })
}
unsafe fn copy_buffer(
    g: *mut c_void,
    v: u64,
    c: &Arc<Client>,
) -> Result<(Arc<buffer::Buffer>, wgpu::TexelCopyBufferLayout), ()> {
    let v = Val::new(g, v);
    let h = owned(g, required(g, v.v, "buffer")?.v, Kind::Buffer, c)?;
    let Resource::Buffer(buffer) = h.resource else {
        unreachable!()
    };
    Ok((buffer, copy_layout(g, v.v)?))
}
#[redjs::host_fn]
unsafe fn copy_texture_buffer(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(encoder) = h.resource else {
            unreachable!()
        };
        let source = copy_texture(g, cf_arg(cf, 0), &c)?;
        let (dest, layout) = copy_buffer(g, cf_arg(cf, 1), &c)?;
        let size = extent(g, cf_arg(cf, 2))?;
        if source.texture.destroyed.load(Ordering::Acquire)
            || !source.texture.usage.contains(wgpu::TextureUsages::COPY_SRC)
        {
            validation(g, &c, "Texture is destroyed or missing COPY_SRC usage");
            return Ok(UNDEF);
        }
        compute::retain_encoder(
            &encoder,
            &[
                Resource::Texture(source.texture.clone()),
                Resource::Buffer(dest.clone()),
            ],
        );
        compute::with_encoder(g, &c, &encoder, |e| {
            e.copy_texture_to_buffer(
                source.descriptor(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &dest.raw,
                    layout,
                },
                size,
            )
        })?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn copy_buffer_texture(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(encoder) = h.resource else {
            unreachable!()
        };
        let (source, layout) = copy_buffer(g, cf_arg(cf, 0), &c)?;
        let dest = copy_texture(g, cf_arg(cf, 1), &c)?;
        let size = extent(g, cf_arg(cf, 2))?;
        if dest.texture.destroyed.load(Ordering::Acquire)
            || !dest.texture.usage.contains(wgpu::TextureUsages::COPY_DST)
        {
            validation(g, &c, "Texture is destroyed or missing COPY_DST usage");
            return Ok(UNDEF);
        }
        compute::retain_encoder(
            &encoder,
            &[
                Resource::Buffer(source.clone()),
                Resource::Texture(dest.texture.clone()),
            ],
        );
        compute::with_encoder(g, &c, &encoder, |e| {
            e.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &source.raw,
                    layout,
                },
                dest.descriptor(),
                size,
            )
        })?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn copy_texture_texture(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(encoder) = h.resource else {
            unreachable!()
        };
        let source = copy_texture(g, cf_arg(cf, 0), &c)?;
        let dest = copy_texture(g, cf_arg(cf, 1), &c)?;
        let size = extent(g, cf_arg(cf, 2))?;
        if source.texture.destroyed.load(Ordering::Acquire)
            || !source.texture.usage.contains(wgpu::TextureUsages::COPY_SRC)
        {
            validation(g, &c, "Texture is destroyed or missing COPY_SRC usage");
            return Ok(UNDEF);
        }
        if dest.texture.destroyed.load(Ordering::Acquire)
            || !dest.texture.usage.contains(wgpu::TextureUsages::COPY_DST)
        {
            validation(g, &c, "Texture is destroyed or missing COPY_DST usage");
            return Ok(UNDEF);
        }
        compute::retain_encoder(
            &encoder,
            &[
                Resource::Texture(source.texture.clone()),
                Resource::Texture(dest.texture.clone()),
            ],
        );
        compute::with_encoder(g, &c, &encoder, |e| {
            e.copy_texture_to_texture(source.descriptor(), dest.descriptor(), size)
        })?;
        Ok(UNDEF)
    })
}
/// `clearTexture(texture, range)` zeroes a subresource range, like wgpu's `clear_texture`.
#[redjs::host_fn]
unsafe fn clear_texture(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Encoder)?;
        let c = client(g, &h)?;
        let Resource::Encoder(encoder) = h.resource else {
            unreachable!()
        };
        if !c.features.contains(wgpu::Features::CLEAR_TEXTURE) {
            invalid(g, "clearTexture needs the 'wgpu-clear-texture' feature")?;
        }
        let h = owned(g, cf_arg(cf, 0), Kind::Texture, &c)?;
        let Resource::Texture(texture) = h.resource else {
            unreachable!()
        };
        let r = Val::new(g, cf_arg(cf, 1));
        let range = wgpu::ImageSubresourceRange {
            aspect: parse_aspect(g, field(g, r.v, "aspect")?.v, &c)?,
            base_mip_level: uint(g, field(g, r.v, "baseMipLevel")?.v, 0)?,
            mip_level_count: optional_u32(g, field(g, r.v, "mipLevelCount")?.v)?,
            base_array_layer: uint(g, field(g, r.v, "baseArrayLayer")?.v, 0)?,
            array_layer_count: optional_u32(g, field(g, r.v, "arrayLayerCount")?.v)?,
        };
        if texture.destroyed.load(Ordering::Acquire) {
            validation(g, &c, "clearTexture on a destroyed texture");
            return Ok(UNDEF);
        }
        let within = |base: u32, count: Option<u32>, total: u32| {
            base < total && count.is_none_or(|n| n > 0 && n <= total - base)
        };
        if !within(
            range.base_mip_level,
            range.mip_level_count,
            texture.raw.mip_level_count(),
        ) || !within(
            range.base_array_layer,
            range.array_layer_count,
            match texture.raw.dimension() {
                wgpu::TextureDimension::D3 => 1,
                _ => texture.raw.size().depth_or_array_layers,
            },
        ) {
            validation(g, &c, "clearTexture range is outside the texture");
            return Ok(UNDEF);
        }
        compute::retain_encoder(&encoder, &[Resource::Texture(texture.clone())]);
        compute::with_encoder(g, &c, &encoder, |e| e.clear_texture(&texture.raw, &range))?;
        Ok(UNDEF)
    })
}
#[redjs::host_fn]
unsafe fn write_texture(g: *mut c_void, cf: *mut c_void) -> u64 {
    run(g, || {
        let h = this(g, cf, Kind::Queue)?;
        let c = client(g, &h)?;
        let source = Val::new(g, cf_arg(cf, 1));
        let dest = copy_texture(g, cf_arg(cf, 0), &c)?;
        let layout = copy_layout(g, cf_arg(cf, 2))?;
        let size = extent(g, cf_arg(cf, 3))?;
        if dest.texture.destroyed.load(Ordering::Acquire)
            || !dest.texture.usage.contains(wgpu::TextureUsages::COPY_DST)
        {
            validation(g, &c, "Texture is destroyed or missing COPY_DST usage");
            return Ok(UNDEF);
        }
        // Descriptor getters/coercions can modify or detach the source. Take
        // the snapshot only after they have all executed.
        let bytes = buffer::copy_source(g, source.v, 0, None)?;
        checked(g, &c, || {
            c.context
                .queue
                .write_texture(dest.descriptor(), &bytes, layout, size)
        });
        Ok(UNDEF)
    })
}

pub(super) unsafe fn install(g: *mut c_void) {
    class(
        g,
        Kind::Texture,
        "GPUTexture",
        &[
            ("createView", 0, create_view),
            ("destroy", 0, destroy_texture),
        ],
        &[
            ("width", texture_width),
            ("height", texture_height),
            ("depthOrArrayLayers", texture_depth),
            ("mipLevelCount", texture_mips),
            ("sampleCount", texture_samples),
            ("dimension", texture_dimension),
            ("format", texture_format),
            ("usage", texture_usage),
            (
                "textureBindingViewDimension",
                texture_binding_view_dimension,
            ),
        ],
    );
    class(g, Kind::TextureView, "GPUTextureView", &[], &[]);
    class(g, Kind::Sampler, "GPUSampler", &[], &[]);
    class(
        g,
        Kind::RenderPipeline,
        "GPURenderPipeline",
        &[("getBindGroupLayout", 1, render_layout)],
        &[],
    );
    class(
        g,
        Kind::RenderPass,
        "GPURenderPassEncoder",
        &[
            ("setPipeline", 1, pass_pipeline),
            ("setBindGroup", 2, pass_bind_group),
            ("setVertexBuffer", 2, pass_vertex_buffer),
            ("setIndexBuffer", 2, pass_index_buffer),
            ("draw", 1, pass_draw),
            ("drawIndexed", 1, pass_draw_indexed),
            ("setViewport", 6, pass_viewport),
            ("setScissorRect", 4, pass_scissor),
            ("setBlendConstant", 1, pass_blend),
            ("setStencilReference", 1, pass_stencil),
            ("setImmediates", 2, pass_immediates),
            ("drawIndirect", 2, pass_draw_indirect),
            ("drawIndexedIndirect", 2, pass_draw_indexed_indirect),
            ("multiDrawIndirectCount", 5, pass_multi_draw_count),
            (
                "multiDrawIndexedIndirectCount",
                5,
                pass_multi_draw_indexed_count,
            ),
            ("drawMeshTasks", 1, pass_draw_mesh_tasks),
            ("drawMeshTasksIndirect", 2, pass_draw_mesh_tasks_indirect),
            (
                "multiDrawMeshTasksIndirect",
                3,
                pass_multi_draw_mesh_tasks_indirect,
            ),
            (
                "multiDrawMeshTasksIndirectCount",
                5,
                pass_multi_draw_mesh_tasks_indirect_count,
            ),
            ("writeTimestamp", 2, pass_write_timestamp),
            ("beginOcclusionQuery", 1, pass_begin_occlusion),
            ("endOcclusionQuery", 0, pass_end_occlusion),
            ("pushDebugGroup", 1, pass_push_debug_group),
            ("popDebugGroup", 0, pass_pop_debug_group),
            ("insertDebugMarker", 1, pass_insert_debug_marker),
            ("end", 0, end_pass),
        ],
        &[],
    );
    method(g, Kind::Device, "createTexture", 1, create_texture);
    method(g, Kind::Device, "createSampler", 0, create_sampler);
    method(
        g,
        Kind::Device,
        "createRenderPipeline",
        1,
        create_render_pipeline,
    );
    method(
        g,
        Kind::Device,
        "createRenderPipelineAsync",
        1,
        create_render_pipeline_async,
    );
    method(
        g,
        Kind::Device,
        "createMeshPipeline",
        1,
        create_mesh_pipeline,
    );
    method(
        g,
        Kind::Device,
        "createMeshPipelineAsync",
        1,
        create_mesh_pipeline_async,
    );
    method(g, Kind::Encoder, "beginRenderPass", 1, begin_render_pass);
    method(
        g,
        Kind::Encoder,
        "copyTextureToBuffer",
        3,
        copy_texture_buffer,
    );
    method(
        g,
        Kind::Encoder,
        "copyBufferToTexture",
        3,
        copy_buffer_texture,
    );
    method(
        g,
        Kind::Encoder,
        "copyTextureToTexture",
        3,
        copy_texture_texture,
    );
    method(g, Kind::Encoder, "clearTexture", 1, clear_texture);
    method(g, Kind::Queue, "writeTexture", 4, write_texture);
    method(
        g,
        Kind::Queue,
        "copyExternalImageToTexture",
        3,
        external::copy,
    );
    constants(
        g,
        "GPUTextureUsage",
        &[
            ("COPY_SRC", 1),
            ("COPY_DST", 2),
            ("TEXTURE_BINDING", 4),
            ("STORAGE_BINDING", 8),
            ("RENDER_ATTACHMENT", 16),
            ("TRANSIENT_ATTACHMENT", 32),
        ],
    );
    constants(
        g,
        "GPUColorWrite",
        &[
            ("RED", 1),
            ("GREEN", 2),
            ("BLUE", 4),
            ("ALPHA", 8),
            ("ALL", 15),
        ],
    );
}
