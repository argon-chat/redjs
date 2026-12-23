//! Parts an embedder may cut out of a finished executable. All code of a part is entered through
//! [`with`] or [`when`]: whoever cuts finds those edges by the name of [`part_body`], removes what
//! only they reach and sets the part's byte in the engine's table of removed features.

use crate::webapi::util::*;
use core::ffi::c_void;
use std::sync::Mutex;

pub struct Part {
    /// Its byte in the table. The engine's own features are below 128.
    pub id: u16,
    /// What a configuration calls it.
    pub name: &'static str,
    /// What a message calls it.
    pub shown: &'static str,
    /// Every name of the part that JavaScript can reach it by; `GPU*` stands for all that start so.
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

/// `RemovableFeatureState` of the engine's AOTRemovableFeature.h.
#[repr(C)]
struct State {
    magic: [u8; 8],
    is_trimmed: u32,
    removed_ranges: u32,
    removed_ranges_offset: i64,
    removal: [u8; 512],
}

extern "C" {
    static Bun__removableFeatureState: State;
}

/// Whether part `ID` is in this executable.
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

#[crate::host_fn]
unsafe fn read_absent(g: *mut c_void, cf: *mut c_void) -> u64 {
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let text = read_string(g, cf_arg(cf, 0)).unwrap_or_default();
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.contains(&text) {
        said.push(text.clone());
        drop(said);
        let console = get(g, crate::glue::rjs_global(g), "console");
        if is_cell(console) {
            let error = get(g, console, "error");
            let _ = call(g, error, console, &[js_string(g, &text)]);
        }
    }
    UNDEF
}

#[crate::host_fn]
unsafe fn replace_absent(g: *mut c_void, cf: *mut c_void) -> u64 {
    if let Some(name) = read_string(g, cf_arg(cf, 1)) {
        define(g, cf_arg(cf, 0), &name, cf_arg(cf, 2), 0);
    }
    UNDEF
}

/// `owner[name]` of a part that was cut out: `undefined`, as where the feature does not exist, and
/// the first read says why, calling it `path` and its name. It can be assigned.
///
/// # Safety
/// `g` is a live context of the calling thread, `owner` one of its objects.
pub unsafe fn absent(g: *mut c_void, owner: u64, path: &str, part: &Part, names: &[&str]) {
    let bound = |name: &str, f: HostFn, args: &[u64]| {
        let f = make_fn(g, name, 0, f);
        call(g, get(g, f, "bind"), f, args)
    };
    for name in names {
        let text = js_string(g, &message(&format!("{path}{name}"), part));
        let getter = bound(name, read_absent, &[UNDEF, text]);
        let setter = bound(name, replace_absent, &[UNDEF, owner, js_string(g, name)]);
        if let (Ok(getter), Ok(setter)) = (getter, setter) {
            let key = atom(g, name);
            crate::glue::rjs_define_accessor(g, owner, key, getter, setter, 2);
            crate::glue::rjs_atom_free(g, key);
        }
    }
}
