//! Parts an embedder may cut out of a finished executable. All code of a part is entered through
//! [`with`] or [`when`]: whoever cuts finds those edges by the name of [`part_body`], removes what
//! only they reach and sets the part's byte in the engine's table of removed features.

pub struct Part {
    /// Its byte in the table. The engine's own features are below 128.
    pub id: u16,
    /// What a configuration calls it.
    pub name: &'static str,
    /// What a message calls it.
    pub shown: &'static str,
    /// Every name of the part that JavaScript can reach it by; `GPU*` stands for all that start so,
    /// `<name>` for an element.
    pub names: &'static [&'static str],
}

pub const WEB_GPU: Part = Part {
    id: 128,
    name: "webgpu",
    shown: "WebGPU",
    names: &[
        "gpu",
        "webgpu",
        "GPU*",
        "VideoFrame",
        "WGSLLanguageFeatures",
        "__rjs_webgpu_*",
    ],
};

pub const WEB_AUDIO: Part = Part {
    id: 129,
    name: "webaudio",
    shown: "Web Audio",
    names: &[
        "AnalyserNode",
        "AudioBuffer*",
        "AudioContext",
        "AudioDestinationNode",
        "AudioListener",
        "AudioNode",
        "AudioParam",
        "AudioWorklet*",
        "BiquadFilterNode",
        "ChannelMergerNode",
        "ChannelSplitterNode",
        "ConstantSourceNode",
        "ConvolverNode",
        "DelayNode",
        "DynamicsCompressorNode",
        "GainNode",
        "IIRFilterNode",
        "InputDeviceInfo",
        "MediaDeviceInfo",
        "MediaDevices",
        "MediaElementAudioSourceNode",
        "MediaStream*",
        "NativeAudioWorklet*",
        "OfflineAudioContext",
        "OscillatorNode",
        "OverconstrainedError",
        "PannerNode",
        "PeriodicWave",
        "RedStreamSourceNode",
        "StereoPannerNode",
        "WaveShaperNode",
        "__rjs_mediaTrackId",
        "getUserMedia",
        "mediaDevices",
        "webkitAudioContext",
    ],
};

impl Part {
    pub fn has_name(&self, name: &str) -> bool {
        self.names.iter().any(|n| match n.strip_suffix('*') {
            Some(start) => name.starts_with(start),
            None => name == *n,
        })
    }
}

/// `RemovableFeatureState` of the engine's AOTRemovableFeature.h.
#[cfg(not(any(redjs_engine_dll, feature = "no-jsc")))]
#[repr(C)]
struct State {
    magic: [u8; 8],
    is_trimmed: u32,
    removed_ranges: u32,
    removed_ranges_offset: i64,
    removal: [u8; 512],
}

#[cfg(not(any(redjs_engine_dll, feature = "no-jsc")))]
extern "C" {
    static Bun__removableFeatureState: State;
}

/// Whether part `ID` is in this executable. With the engine in a DLL, which has the table, nothing is cut.
#[cfg(any(redjs_engine_dll, feature = "no-jsc"))]
#[inline(always)]
pub fn present<const ID: u16>() -> bool {
    true
}

/// Whether part `ID` is in this executable.
#[cfg(not(any(redjs_engine_dll, feature = "no-jsc")))]
#[inline(always)]
pub fn present<const ID: u16>() -> bool {
    // SAFETY: the engine glue defines the table. Volatile: the finished file is edited, so the
    // compiler must not read the table's initial value.
    unsafe {
        core::ptr::read_volatile(&raw const Bun__removableFeatureState.removal[ID as usize]) == 0
    }
}

/// Never inlined: its symbol, which carries `ID`, is the edge a cut removes.
#[inline(never)]
pub fn part_body<const ID: u16, R, F: FnOnce() -> R>(body: F) -> R {
    body()
}

#[inline(always)]
pub fn with<const ID: u16, R>(body: impl FnOnce() -> R, removed: impl FnOnce() -> R) -> R {
    if present::<ID>() {
        part_body::<ID, R, _>(body)
    } else {
        removed()
    }
}

#[inline(always)]
pub fn when<const ID: u16>(body: impl FnOnce()) {
    with::<ID, ()>(body, || ());
}

/// What a use of `shown`, which belongs to `part`, says when the part was cut out.
pub fn message(shown: &str, part: &Part) -> String {
    format!(
        "{shown} was left out of this app when it was built, because the build found no use of it \
         or was told to remove it. Add \"{name}\" to \"keep\" in sk.config.json to have it.",
        name = part.name
    )
}
