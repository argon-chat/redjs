use super::*;

/// Tests that read or write the process's counters, one at a time.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "redjs-pipeline-cache-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// The folder's files without the locks, which stay.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.ends_with(".lock"))
            .collect();
        names.sort();
        names
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn info(device: u32, driver: &str) -> wgpu::AdapterInfo {
    let mut info = wgpu::AdapterInfo::new(wgpu::DeviceType::DiscreteGpu, wgpu::Backend::Vulkan);
    info.vendor = 0x10de;
    info.device = device;
    info.driver_info = driver.into();
    info
}

fn on_disk(path: &Path, identity: u64) -> Vec<u8> {
    decode(identity, &std::fs::read(path).unwrap())
        .unwrap()
        .1
        .to_vec()
}

#[test]
fn a_file_of_another_driver_or_adapter_is_foreign() {
    let mine = identity(&info(1, "1.0"));
    let file = encode(mine, b"cache data");
    assert_eq!(decode(mine, &file).unwrap().1, b"cache data");
    for other in [info(1, "1.1"), info(2, "1.0")] {
        assert_eq!(decode(identity(&other), &file), Err(Unread::Foreign));
    }
}

#[test]
fn a_damaged_file_is_not_read() {
    let id = 7;
    let file = encode(id, &[5; 64]);
    let mut flipped = file.clone();
    flipped[HEADER + 10] ^= 1;
    let mut longer = file.clone();
    longer.push(0);
    for bad in [
        &file[..file.len() - 1],
        &file[..HEADER - 1],
        &flipped,
        &longer,
        b"not a cache at all",
    ] {
        assert_eq!(decode(id, bad), Err(Unread::Damaged));
    }
}

#[test]
fn a_save_replaces_the_file_whole_and_leaves_no_temporary() {
    let _serial = serial();
    let folder = Folder::new("save");
    let path = folder.0.join("a.bin");
    let disk = Disk::of(path.clone(), 1);
    assert_eq!(disk.save(&[1; 100], false), Saved::Written);
    assert_eq!(disk.save(&[1; 100], false), Saved::Kept);
    assert_eq!(disk.save(&[2; 120], false), Saved::Written);
    assert_eq!(folder.files(), ["a.bin"]);
    assert_eq!(on_disk(&path, 1), [2; 120]);
    assert_eq!(stats().saved_bytes, 120);
    assert_eq!(disk.read().as_deref(), Some(&[2; 120][..]));
}

#[test]
fn a_smaller_cache_never_replaces_a_fuller_one_of_the_same_driver() {
    let _serial = serial();
    let folder = Folder::new("writers");
    let path = folder.0.join("a.bin");
    // Two devices of this process share the writer; the second made fewer pipelines.
    let disk = Disk::of(path.clone(), 1);
    assert!(Arc::ptr_eq(&disk, &Disk::of(path.clone(), 1)));
    assert_eq!(disk.save(&[1; 200], false), Saved::Written);
    assert_eq!(disk.save(&[2; 100], false), Saved::Kept);
    assert_eq!(on_disk(&path, 1), [1; 200]);

    // Another process left a fuller one.
    std::fs::write(&path, encode(1, &[3; 400])).unwrap();
    assert_eq!(disk.save(&[4; 300], false), Saved::Kept);
    assert_eq!(on_disk(&path, 1), [3; 400]);
    assert_eq!(disk.save(&[4; 500], false), Saved::Written);

    // Another driver of the same device ids has a writer of its own and replaces it.
    let other = Disk::of(path.clone(), 2);
    assert!(!Arc::ptr_eq(&disk, &other));
    assert_eq!(other.save(&[5; 10], false), Saved::Written);
    assert_eq!(on_disk(&path, 2), [5; 10]);
}

#[test]
fn a_damaged_file_is_replaced_by_the_next_save() {
    let _serial = serial();
    let folder = Folder::new("damaged");
    let path = folder.0.join("a.bin");
    // Its header still names the data the device makes again.
    let mut damaged = encode(1, &[2; 500]);
    damaged[HEADER + 3] ^= 0xff;
    std::fs::write(&path, &damaged).unwrap();
    let disk = Disk::of(path.clone(), 1);
    let rejected = stats().rejected;
    assert_eq!(disk.read(), None);
    assert!(stats().rejected > rejected);
    assert_eq!(disk.save(&[2; 500], false), Saved::Written);
    assert_eq!(disk.read().as_deref(), Some(&[2; 500][..]));
}

#[test]
fn past_the_bound_only_a_run_that_started_from_the_file_removes_it() {
    let _serial = serial();
    let folder = Folder::new("limit");
    let path = folder.0.join("a.bin");
    let disk = Disk::of(path.clone(), 1);
    let past = vec![1; MAX_BYTES + 1];
    assert_eq!(disk.save(&[1; 10], false), Saved::Written);
    assert_eq!(disk.save(&past, false), Saved::Over);
    assert_eq!(on_disk(&path, 1), [1; 10]);
    assert_eq!(disk.save(&past, true), Saved::Over);
    assert!(!path.exists());

    let file = std::fs::File::create(&path).unwrap();
    file.set_len((HEADER + MAX_BYTES + 1) as u64).unwrap();
    drop(file);
    assert_eq!(disk.read(), None);
    assert!(!path.exists());
}

#[test]
fn a_dead_writer_s_temporaries_are_removed() {
    let folder = Folder::new("stale");
    let stale = folder.0.join("a.bin.1.0.tmp");
    let fresh = folder.0.join("a.bin.1.1.tmp");
    std::fs::write(&stale, b"x").unwrap();
    std::fs::write(&fresh, b"x").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(SystemTime::now() - STALE * 2)
        .unwrap();
    Disk::of(folder.0.join("a.bin"), 1).read();
    assert_eq!(folder.files(), ["a.bin.1.1.tmp"]);
}

/// A Vulkan device, or `None` with a line saying why; `REDJS_REQUIRE_VULKAN=1` makes its absence a
/// failure.
fn vulkan() -> Option<(wgpu::Adapter, wgpu::Device)> {
    let skip = |why: &str| {
        assert!(
            std::env::var("REDJS_REQUIRE_VULKAN").as_deref() != Ok("1"),
            "a Vulkan device is required: {why}"
        );
        eprintln!("skipped: {why}");
        None
    };
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(descriptor);
    let Ok(adapter) =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
    else {
        return skip("no Vulkan adapter");
    };
    if !adapter.features().contains(wgpu::Features::PIPELINE_CACHE) {
        return skip("the Vulkan adapter has no PIPELINE_CACHE");
    }
    match pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: wgpu::Features::PIPELINE_CACHE,
        ..Default::default()
    })) {
        Ok((device, _)) => Some((adapter, device)),
        Err(e) => skip(&format!("no Vulkan device: {e}")),
    }
}

const WGSL: &str = "@group(0) @binding(0) var<storage, read_write> out: array<u32>;
@compute @workgroup_size(64) fn main(@builtin(global_invocation_id) id: vec3u) { out[id.x] = id.x * 3u; }";

/// Makes a compute pipeline with `cache`; the error it raised.
fn pipeline(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Option<String> {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(WGSL.into()),
    });
    let (pipeline, error) = crate::backend::scoped(device, || {
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache,
        })
    });
    error
        .or_else(|| crate::backend::scoped(device, || pipeline.get_bind_group_layout(0)).1)
        .map(|e| e.to_string())
}

#[test]
fn a_device_starts_from_the_cache_an_earlier_one_saved() {
    let _serial = serial();
    let Some((adapter, device)) = vulkan() else {
        return;
    };
    let folder = Folder::new("device");
    let supported = stats().supported;
    let slot = Slot::in_dir(Some(folder.0.clone()), &adapter, &device);
    assert!(stats().supported > supported);
    assert!(slot.get().is_none());
    slot.prepare(&adapter, &device);
    let cache = slot
        .get()
        .expect("a Vulkan device with PIPELINE_CACHE has no cache");
    assert!(!cache.seeded);
    assert_eq!(pipeline(&device, Some(&cache.cache)), None);
    cache.made();
    flush();
    let name = file_name(&adapter.get_info()).unwrap();
    assert_eq!(folder.files(), [name.clone()]);
    let saved = stats().saved_bytes;
    assert!(saved > 0);

    let (_, second) = vulkan().unwrap();
    let again = Slot::in_dir(Some(folder.0.clone()), &adapter, &second);
    again.prepare(&adapter, &second);
    let reopened = again.get().unwrap();
    assert!(reopened.seeded);
    assert_eq!(stats().loaded_bytes, saved);
    assert_eq!(pipeline(&second, Some(&reopened.cache)), None);
}

/// The data of a cache that made one pipeline.
fn cache_data(device: &wgpu::Device) -> Option<Vec<u8>> {
    // SAFETY: no initial data.
    let cache = unsafe {
        device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
            label: None,
            data: None,
            fallback: true,
        })
    };
    assert_eq!(pipeline(device, Some(&cache)), None);
    cache.get_data()
}

#[test]
fn data_wgpu_refuses_leaves_an_empty_working_cache_and_no_error() {
    let _serial = serial();
    let Some((adapter, device)) = vulkan() else {
        return;
    };
    let good = cache_data(&device).expect("the driver gave no cache data");
    let folder = Folder::new("refused");
    let disk = Disk::of(folder.0.join("a.bin"), identity(&adapter.get_info()));
    // The driver version in wgpu's header, as a driver update leaves it.
    let mut outdated = good.clone();
    outdated[32] ^= 0xff;
    for (name, data) in [
        ("garbage", b"not a pipeline cache".to_vec()),
        ("truncated", good[..good.len() / 2].to_vec()),
        ("outdated", outdated),
    ] {
        let rejected = stats().rejected;
        let cache = DeviceCache::open(&device, disk.clone(), Some(data), None)
            .unwrap_or_else(|| panic!("{name}: no cache"));
        assert!(stats().rejected > rejected, "{name}");
        assert!(!cache.seeded, "{name}");
        assert_eq!(pipeline(&device, Some(&cache.cache)), None, "{name}");
    }
}

#[test]
fn no_cache_on_other_backends() {
    let host = crate::tests::HostGuard::new();
    if host.gpu.adapter.get_info().backend == wgpu::Backend::Vulkan {
        return;
    }
    let folder = Folder::new("other");
    let slot = Slot::in_dir(Some(folder.0.clone()), &host.gpu.adapter, &host.gpu.device);
    slot.prepare(&host.gpu.adapter, &host.gpu.device);
    assert!(slot.get().is_none());
    assert!(folder.files().is_empty());
}
