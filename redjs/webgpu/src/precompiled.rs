//! WGSL that redjs and its hosts compile at run time, with DXIL built ahead of time from it by
//! `bun run runtime-shaders` in Skathi. D3D12 runs the DXIL when the device takes it, so the shader
//! needs no compiler: a forced shader model without a DXC cannot compile WGSL. Any other device,
//! and DXIL built from other WGSL, by another naga or with other binding maps than this wgpu's,
//! runs the WGSL.
//!
//! The `.dxil` file is a header of text lines, an empty line, then each entry point's blob:
//!
//! ```text
//! sk-dxil 2
//! wgsl-sha256 <hex of the WGSL it was built from, with LF line ends>
//! naga <version>
//! binding-scheme <number>
//! shader-model 6.0
//! entry <entry point> <HLSL function> <bytes>
//! ```
use sha2::{Digest, Sha256};

/// A shader as its source and the DXIL file built from it.
pub struct Precompiled {
    pub label: &'static str,
    pub wgsl: &'static str,
    pub dxil: &'static [u8],
    /// The entry points the shader's pipelines take: the DXIL runs only when it has every one.
    pub entries: &'static [&'static str],
}

impl Precompiled {
    /// Whether the DXIL file parses, holds signed DXIL of every entry point, and was built from
    /// this WGSL by this wgpu's naga with its binding maps.
    pub fn is_current(&self) -> bool {
        parse(self.dxil).is_some_and(|blobs| self.matches(&blobs))
    }

    fn matches(&self, blobs: &Blobs) -> bool {
        blobs.wgsl_sha256 == sha256_hex(self.wgsl)
            && blobs.naga == crate::shader_set::NAGA_VERSION
            && blobs.binding_scheme == crate::shader_set::BINDING_SCHEME
            && self
                .entries
                .iter()
                .all(|e| blobs.entries.iter().any(|(name, ..)| name == e))
            && blobs
                .entries
                .iter()
                .all(|(.., code)| crate::passthrough::signed_dxil(code))
    }
}

/// The modules a pipeline's stages take: the WGSL module, or one DXIL module per entry point.
pub enum Modules {
    Wgsl(wgpu::ShaderModule),
    Dxil(Vec<(String, String, wgpu::ShaderModule)>),
}

impl Modules {
    /// The module and function of `entry`, one of the shader's [`Precompiled::entries`].
    pub fn stage<'a>(&'a self, entry: &'a str) -> (&'a wgpu::ShaderModule, &'a str) {
        match self {
            Modules::Wgsl(module) => (module, entry),
            Modules::Dxil(modules) => modules
                .iter()
                .find(|(name, ..)| name == entry)
                .map(|(_, function, module)| (module, function.as_str()))
                .unwrap_or_else(|| panic!("{entry} is not in the shader's `entries`")),
        }
    }

    pub fn is_dxil(&self) -> bool {
        matches!(self, Modules::Dxil(_))
    }
}

pub(crate) struct Blobs<'a> {
    pub wgsl_sha256: &'a str,
    pub naga: &'a str,
    pub binding_scheme: u32,
    pub shader_model: (u8, u8),
    pub entries: Vec<(&'a str, &'a str, &'a [u8])>,
}

pub(crate) fn parse(file: &[u8]) -> Option<Blobs<'_>> {
    let end = file.windows(2).position(|w| w == b"\n\n")?;
    let header = std::str::from_utf8(&file[..end]).ok()?;
    let mut lines = header.lines();
    if lines.next()? != "sk-dxil 2" {
        return None;
    }
    let mut wgsl_sha256 = None;
    let mut naga = None;
    let mut binding_scheme = None;
    let mut shader_model = None;
    let mut entries = Vec::new();
    let mut at = end + 2;
    for line in lines {
        let words: Vec<&str> = line.split(' ').collect();
        match words.as_slice() {
            ["wgsl-sha256", hash] => wgsl_sha256 = Some(*hash),
            ["naga", version] => naga = Some(*version),
            ["binding-scheme", scheme] => binding_scheme = Some(scheme.parse().ok()?),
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
        naga: naga?,
        binding_scheme: binding_scheme?,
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
/// shaders at the shader model of the blobs, and blobs [`Precompiled::is_current`] accepts.
fn dxil(device: &wgpu::Device, shader: &Precompiled) -> Option<Modules> {
    if !device
        .features()
        .contains(wgpu::Features::PASSTHROUGH_SHADERS)
    {
        return None;
    }
    let blobs = parse(shader.dxil)?;
    if crate::passthrough::dx12_shader_model(device)? < blobs.shader_model
        || !shader.matches(&blobs)
    {
        return None;
    }
    let mut modules = Vec::new();
    for (name, function, code) in blobs.entries {
        // SAFETY: the blob is signed, the device runs its shader model, and its file says it was
        // built from `shader.wgsl` by this wgpu's naga with its binding scheme. The compile options
        // and runtime checks are wgpu-hal's: `runtime-shaders` refuses to write the file otherwise.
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
    use super::Precompiled;
    use crate::texture::external::video_blit::VIDEO_COPY;

    #[test]
    fn the_shipped_dxil_was_built_from_the_shipped_wgsl() {
        // Otherwise: bun run runtime-shaders, in Skathi.
        assert!(VIDEO_COPY.is_current());
    }

    #[test]
    fn dxil_of_another_naga_binding_scheme_or_without_an_entry_point_is_not_run() {
        let edited = |from: &str, to: &str| {
            let end = VIDEO_COPY
                .dxil
                .windows(2)
                .position(|w| w == b"\n\n")
                .unwrap();
            let header = std::str::from_utf8(&VIDEO_COPY.dxil[..end]).unwrap();
            assert!(header.contains(from), "{from}");
            let mut file = header.replace(from, to).into_bytes();
            file.extend_from_slice(&VIDEO_COPY.dxil[end..]);
            Precompiled {
                dxil: Vec::leak(file),
                ..VIDEO_COPY
            }
        };
        let naga = format!("naga {}", crate::shader_set::NAGA_VERSION);
        let scheme = format!("binding-scheme {}", crate::shader_set::BINDING_SCHEME);
        assert!(edited(&naga, &naga).is_current());
        assert!(!edited(&naga, "naga 30.0.0").is_current());
        assert!(!edited(&scheme, "binding-scheme 0").is_current());
        let more = Precompiled {
            entries: &["vs", "fs", "other"],
            ..VIDEO_COPY
        };
        assert!(!more.is_current());
    }
}
