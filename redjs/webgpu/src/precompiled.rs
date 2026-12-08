//! WGSL that redjs and its hosts compile at run time, with DXIL built ahead of time from it by
//! `bun run runtime-shaders` in Skathi. D3D12 runs the DXIL when the device takes it, so the shader
//! needs no compiler: a forced shader model without a DXC cannot compile WGSL. Any other device,
//! and DXIL built from other WGSL than the one shipped, runs the WGSL.
//!
//! The `.dxil` file is a header of text lines, an empty line, then each entry point's blob:
//!
//! ```text
//! sk-dxil 1
//! wgsl-sha256 <hex of the WGSL it was built from, with LF line ends>
//! shader-model 6.0
//! entry <entry point> <HLSL function> <bytes>
//! ```
use sha2::{Digest, Sha256};

/// A shader as its source and the DXIL file built from it.
pub struct Precompiled {
    pub label: &'static str,
    pub wgsl: &'static str,
    pub dxil: &'static [u8],
}

impl Precompiled {
    /// Whether the DXIL file parses, holds signed DXIL, and was built from this WGSL.
    pub fn is_current(&self) -> bool {
        parse(self.dxil).is_some_and(|blobs| {
            blobs.wgsl_sha256 == sha256_hex(self.wgsl)
                && blobs
                    .entries
                    .iter()
                    .all(|(.., code)| crate::passthrough::signed_dxil(code))
        })
    }
}

/// The modules a pipeline's stages take: the WGSL module, or one DXIL module per entry point.
pub enum Modules {
    Wgsl(wgpu::ShaderModule),
    Dxil(Vec<(String, String, wgpu::ShaderModule)>),
}

impl Modules {
    /// The module and function of `entry`, for a stage of a pipeline descriptor.
    pub fn stage<'a>(&'a self, entry: &'a str) -> (&'a wgpu::ShaderModule, &'a str) {
        match self {
            Modules::Wgsl(module) => (module, entry),
            Modules::Dxil(modules) => modules
                .iter()
                .find(|(name, ..)| name == entry)
                .map(|(_, function, module)| (module, function.as_str()))
                .unwrap_or_else(|| panic!("the DXIL has no entry point {entry}")),
        }
    }

    pub fn is_dxil(&self) -> bool {
        matches!(self, Modules::Dxil(_))
    }
}

pub(crate) struct Blobs<'a> {
    pub wgsl_sha256: &'a str,
    pub shader_model: (u8, u8),
    pub entries: Vec<(&'a str, &'a str, &'a [u8])>,
}

pub(crate) fn parse(file: &[u8]) -> Option<Blobs<'_>> {
    let end = file.windows(2).position(|w| w == b"\n\n")?;
    let header = std::str::from_utf8(&file[..end]).ok()?;
    let mut lines = header.lines();
    if lines.next()? != "sk-dxil 1" {
        return None;
    }
    let mut wgsl_sha256 = None;
    let mut shader_model = None;
    let mut entries = Vec::new();
    let mut at = end + 2;
    for line in lines {
        let words: Vec<&str> = line.split(' ').collect();
        match words.as_slice() {
            ["wgsl-sha256", hash] => wgsl_sha256 = Some(*hash),
            ["shader-model", model] => {
                let (major, minor) = model.split_once('.')?;
                shader_model = Some((major.parse().ok()?, minor.parse().ok()?));
            }
            ["entry", name, function, size] => {
                let size: usize = size.parse().ok()?;
                entries.push((*name, *function, file.get(at..at.checked_add(size)?)?));
                at += size;
            }
            _ => return None,
        }
    }
    (at == file.len() && !entries.is_empty()).then_some(Blobs {
        wgsl_sha256: wgsl_sha256?,
        shader_model: shader_model?,
        entries,
    })
}

/// Of the text with LF line ends, whichever a checkout gave it.
fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.replace("\r\n", "\n").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The DXIL modules of `shader`, when the device runs them: a D3D12 device that takes passthrough
/// shaders at the shader model of the blobs, and blobs built from the WGSL shipped with them.
fn dxil(device: &wgpu::Device, shader: &Precompiled) -> Option<Modules> {
    if !device
        .features()
        .contains(wgpu::Features::PASSTHROUGH_SHADERS)
    {
        return None;
    }
    let blobs = parse(shader.dxil)?;
    if crate::passthrough::dx12_shader_model(device)? < blobs.shader_model || !shader.is_current() {
        return None;
    }
    let mut modules = Vec::new();
    for (name, function, code) in blobs.entries {
        // SAFETY: DXC built and signed each blob from `shader.wgsl`, which naga validated, with the
        // runtime checks wgpu-hal writes and the binding map of the layout its pipelines use.
        let (module, error) = crate::backend::scoped(device, || unsafe {
            device.create_shader_module_passthrough(wgpu::ShaderModuleDescriptorPassthrough {
                label: Some(shader.label),
                entry_points: vec![wgpu::PassthroughShaderEntryPoint {
                    name: function.into(),
                    workgroup_size: (0, 0, 0),
                }]
                .into(),
                dxil: Some(code.into()),
                ..Default::default()
            })
        });
        if error.is_some() {
            return None;
        }
        modules.push((name.to_string(), function.to_string(), module));
    }
    Some(Modules::Dxil(modules))
}

/// Builds what `make` makes of the shader's modules: from its DXIL where the device runs it, and
/// from its WGSL when it does not or `make` raised an error with the DXIL.
pub fn build<T>(device: &wgpu::Device, shader: &Precompiled, make: impl Fn(&Modules) -> T) -> T {
    if let Some(modules) = dxil(device, shader) {
        let (made, error) = crate::backend::scoped(device, || make(&modules));
        if error.is_none() {
            return made;
        }
    }
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(shader.label),
        source: wgpu::ShaderSource::Wgsl(shader.wgsl.into()),
    });
    make(&Modules::Wgsl(module))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_shipped_dxil_was_built_from_the_shipped_wgsl() {
        // Otherwise: bun run runtime-shaders, in Skathi.
        assert!(crate::texture::external::video_blit::VIDEO_COPY.is_current());
    }
}
