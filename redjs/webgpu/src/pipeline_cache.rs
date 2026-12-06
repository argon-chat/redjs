//! A Vulkan pipeline cache per device, kept between launches in a folder the host names: one file per
//! adapter and driver, read where the device is made and written by a background thread.
use std::any::Any;
use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime};

static DIR: RwLock<Option<PathBuf>> = RwLock::new(None);

/// The folder pipeline caches are kept in, for devices made from now on; `None` keeps none.
pub fn set_dir(dir: Option<PathBuf>) {
    *DIR.write().unwrap() = dir;
}

/// Past this a cache is not written. A run that started from the file removes it, so the next launch
/// starts over with only its own pipelines; a run that did not keeps the last file under the bound.
pub(crate) const MAX_BYTES: usize = 32 << 20;
/// A save waits for pipeline creation to pause this long, and never longer than [`LATEST`].
const QUIET: Duration = Duration::from_secs(1);
const LATEST: Duration = Duration::from_secs(10);
/// A temporary file this old belongs to a writer that died.
const STALE: Duration = Duration::from_secs(300);
/// How long the quit's flush waits for a write the saver is in the middle of.
const FLUSH_PATIENCE: Duration = Duration::from_secs(2);

const MAGIC: [u8; 8] = *b"SKPLCACH";
const FORMAT: u32 = 1;
const HEADER: usize = 8 + 4 + 8 + 8 + 8;

static SUPPORTED: AtomicU64 = AtomicU64::new(0);
static DEVICES: AtomicU64 = AtomicU64::new(0);
static LOADED: AtomicU64 = AtomicU64::new(0);
static SAVED: AtomicU64 = AtomicU64::new(0);
static REJECTED: AtomicU64 = AtomicU64::new(0);

/// The pipeline caches of this process.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// Vulkan devices made with `PIPELINE_CACHE`, whether or not a folder was named.
    pub supported: u64,
    /// Devices that made their pipelines with a cache.
    pub devices: u64,
    /// Bytes of the last cache a device started from.
    pub loaded_bytes: u64,
    /// Bytes of the last cache written.
    pub saved_bytes: u64,
    /// Cache files dropped: damaged, too large, or refused by wgpu.
    pub rejected: u64,
}

pub fn stats() -> Stats {
    Stats {
        supported: SUPPORTED.load(Ordering::Relaxed),
        devices: DEVICES.load(Ordering::Relaxed),
        loaded_bytes: LOADED.load(Ordering::Relaxed),
        saved_bytes: SAVED.load(Ordering::Relaxed),
        rejected: REJECTED.load(Ordering::Relaxed),
    }
}

/// The file of an adapter's cache, `None` on a backend without pipeline caches.
pub(crate) fn file_name(info: &wgpu::AdapterInfo) -> Option<String> {
    if info.backend != wgpu::Backend::Vulkan {
        return None;
    }
    wgpu::util::pipeline_cache_key(info).map(|key| format!("{key}.bin"))
}

/// The adapter and driver a file was written for: two drivers of one device share its file name.
pub(crate) fn identity(info: &wgpu::AdapterInfo) -> u64 {
    fnv(format!(
        "{:?}\n{}\n{}\n{}\n{}",
        info.backend, info.vendor, info.device, info.driver, info.driver_info
    )
    .as_bytes())
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub(crate) fn encode(identity: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + data.len());
    out.extend(MAGIC);
    out.extend(FORMAT.to_le_bytes());
    out.extend(identity.to_le_bytes());
    out.extend((data.len() as u64).to_le_bytes());
    out.extend(fnv(data).to_le_bytes());
    out.extend(data);
    out
}

/// A file's header: whose it is, and the length and hash of its data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    identity: u64,
    len: u64,
    hash: u64,
}

fn header(bytes: &[u8]) -> Option<Header> {
    if bytes.len() < HEADER || bytes[..8] != MAGIC || bytes[8..12] != FORMAT.to_le_bytes() {
        return None;
    }
    let word = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    Some(Header {
        identity: word(12),
        len: word(20),
        hash: word(28),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unread {
    /// Not a whole cache file of this format.
    Damaged,
    /// Written for another adapter or driver.
    Foreign,
}

pub(crate) fn decode(identity: u64, bytes: &[u8]) -> Result<(Header, &[u8]), Unread> {
    let h = header(bytes).ok_or(Unread::Damaged)?;
    let data = &bytes[HEADER..];
    if data.len() as u64 != h.len || fnv(data) != h.hash {
        return Err(Unread::Damaged);
    }
    if h.identity != identity {
        return Err(Unread::Foreign);
    }
    Ok((h, data))
}

fn peek(path: &Path) -> Option<Header> {
    let mut bytes = [0; HEADER];
    std::fs::File::open(path)
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    header(&bytes)
}

/// What this process last read from a cache file or wrote to it.
#[derive(Default)]
struct Known {
    header: Option<Header>,
    /// The file under `header` cannot be used: a damaged body, or data wgpu refused.
    unusable: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Saved {
    Written,
    /// The file already holds this cache, or a fuller one of the same driver.
    Kept,
    /// Past [`MAX_BYTES`]: the device writes no more.
    Over,
    Failed,
}

/// The one writer of a cache file for one driver in this process.
pub(crate) struct Disk {
    path: PathBuf,
    identity: u64,
    /// Never held across file IO, so a device being made does not wait on a write.
    known: Mutex<Known>,
    /// Held across a save's IO; only the saver and the quit's flush take it.
    writing: Mutex<()>,
    warned: AtomicBool,
}

impl Disk {
    pub(crate) fn of(path: PathBuf, identity: u64) -> Arc<Self> {
        static DISKS: Mutex<Option<HashMap<(PathBuf, u64), Arc<Disk>>>> = Mutex::new(None);
        let mut disks = DISKS.lock().unwrap();
        disks
            .get_or_insert_with(HashMap::new)
            .entry((path.clone(), identity))
            .or_insert_with(|| {
                Arc::new(Self {
                    path,
                    identity,
                    known: Mutex::default(),
                    writing: Mutex::new(()),
                    warned: AtomicBool::new(false),
                })
            })
            .clone()
    }

    /// The cache data in the file, if it is whole and this driver's.
    pub(crate) fn read(&self) -> Option<Vec<u8>> {
        self.remove_stale_temporaries();
        let mut file = std::fs::File::open(&self.path).ok()?;
        if file.metadata().ok()?.len() > (HEADER + MAX_BYTES) as u64 {
            REJECTED.fetch_add(1, Ordering::Relaxed);
            drop(file);
            let _ = std::fs::remove_file(&self.path);
            return None;
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        drop(file);
        let read = decode(self.identity, &bytes);
        *self.known.lock().unwrap() = Known {
            header: header(&bytes),
            unusable: read == Err(Unread::Damaged),
        };
        match read {
            Ok((_, data)) => Some(data.to_vec()),
            Err(Unread::Damaged) => {
                REJECTED.fetch_add(1, Ordering::Relaxed);
                None
            }
            Err(Unread::Foreign) => None,
        }
    }

    /// The data [`read`](Self::read) gave was refused by wgpu.
    fn refused(&self) {
        self.known.lock().unwrap().unusable = true;
    }

    /// Writes `data` unless the file holds it or a fuller cache of this driver. Past [`MAX_BYTES`]
    /// it writes nothing, and removes the file when the device started from it (`seeded`).
    pub(crate) fn save(&self, data: &[u8], seeded: bool) -> Saved {
        let _writing = self.writing.lock().unwrap();
        let _others = self.lock_out_processes();
        let on_disk = peek(&self.path);
        if data.len() > MAX_BYTES {
            if seeded && on_disk.is_some_and(|h| h.identity == self.identity) {
                let _ = std::fs::remove_file(&self.path);
                *self.known.lock().unwrap() = Known::default();
            }
            return Saved::Over;
        }
        let mine = Header {
            identity: self.identity,
            len: data.len() as u64,
            hash: fnv(data),
        };
        let damaged = {
            let known = self.known.lock().unwrap();
            known.unusable && on_disk.is_some() && on_disk == known.header
        };
        if let Some(theirs) = on_disk.filter(|_| !damaged) {
            if theirs == mine || (theirs.identity == self.identity && theirs.len >= mine.len) {
                return Saved::Kept;
            }
        }
        if let Err(e) = self.replace(&encode(self.identity, data)) {
            if !self.warned.swap(true, Ordering::Relaxed) {
                let dir = self.path.parent().unwrap_or(&self.path);
                crate::shader_set::log(
                    "warn",
                    &format!(
                        "window.gpu cannot write its pipeline cache in {} ({e}); pipelines are compiled \
                         again at each launch until that folder can be written",
                        dir.display()
                    ),
                );
            }
            return Saved::Failed;
        }
        *self.known.lock().unwrap() = Known {
            header: Some(mine),
            unusable: false,
        };
        SAVED.store(mine.len, Ordering::Relaxed);
        Saved::Written
    }

    /// Held from reading what is on disk to replacing it, so another process cannot put a fuller
    /// cache there in between. The lock goes with the file handle, also when the process dies.
    fn lock_out_processes(&self) -> Option<std::fs::File> {
        let dir = self.path.parent()?;
        std::fs::create_dir_all(dir).ok()?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{}.lock", self.name())))
            .ok()?;
        file.lock().ok()?;
        Some(file)
    }

    fn replace(&self, bytes: &[u8]) -> std::io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = self.path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(dir)?;
        let temporary = dir.join(format!(
            "{}.{}.{}.tmp",
            self.name(),
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        if let Err(e) = std::fs::write(&temporary, bytes) {
            let _ = std::fs::remove_file(&temporary);
            return Err(e);
        }
        // Windows refuses the rename while another process has the file open without sharing
        // delete, as a scanner may for a moment.
        let mut attempt = 0;
        loop {
            match std::fs::rename(&temporary, &self.path) {
                Ok(()) => return Ok(()),
                Err(_) if attempt < 4 => {
                    std::thread::sleep(Duration::from_millis(20 << attempt));
                    attempt += 1;
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&temporary);
                    return Err(e);
                }
            }
        }
    }

    fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn remove_stale_temporaries(&self) {
        let (Some(dir), prefix) = (self.path.parent(), format!("{}.", self.name())) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age > STALE);
            if old && name.starts_with(&prefix) && name.ends_with(".tmp") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// A device's pipeline cache: made by [`prepare`](Self::prepare) where the device is made, and
/// absent for pipelines made before that.
pub(crate) struct Slot {
    dir: Option<PathBuf>,
    /// What the device belongs to (a host's generation, a parent context), kept by the cache so a
    /// device the saver releases last still goes before it.
    pub(crate) keep: Option<Arc<dyn Any + Send + Sync>>,
    cache: OnceLock<Option<Arc<DeviceCache>>>,
}

impl Slot {
    pub(crate) fn new(adapter: &wgpu::Adapter, device: &wgpu::Device) -> Self {
        Self::in_dir(DIR.read().unwrap().clone(), adapter, device)
    }

    pub(crate) fn in_dir(
        dir: Option<PathBuf>,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
    ) -> Self {
        let supported = adapter.get_info().backend == wgpu::Backend::Vulkan
            && device.features().contains(wgpu::Features::PIPELINE_CACHE);
        if supported {
            SUPPORTED.fetch_add(1, Ordering::Relaxed);
        }
        Self {
            dir: dir.filter(|_| supported),
            keep: None,
            cache: OnceLock::new(),
        }
    }

    /// Reads the file and makes the cache. Off the JS thread: it reads the disk.
    pub(crate) fn prepare(&self, adapter: &wgpu::Adapter, device: &wgpu::Device) {
        self.cache.get_or_init(|| {
            let info = adapter.get_info();
            let disk = Disk::of(self.dir.as_ref()?.join(file_name(&info)?), identity(&info));
            let data = disk.read();
            DeviceCache::open(device, disk, data, self.keep.clone())
        });
    }

    /// Never waits: `None` until [`prepare`](Self::prepare) is done.
    pub(crate) fn get(&self) -> Option<&Arc<DeviceCache>> {
        self.cache.get()?.as_ref()
    }
}

pub(crate) struct DeviceCache {
    pub(crate) cache: wgpu::PipelineCache,
    disk: Arc<Disk>,
    /// Started from the file's data.
    seeded: bool,
    over: Arc<AtomicBool>,
    keep: Option<Arc<dyn Any + Send + Sync>>,
}

impl DeviceCache {
    fn open(
        device: &wgpu::Device,
        disk: Arc<Disk>,
        data: Option<Vec<u8>>,
        keep: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Option<Arc<Self>> {
        let create = |data: Option<&[u8]>| {
            super::backend::scoped(device, || {
                // SAFETY: `data` comes from the app's own data folder, trusted as its other caches
                // there are: written by `Disk::save` from `get_data` on this adapter. The hash only
                // catches accidental damage; wgpu checks its header against this adapter and driver
                // version, and the driver checks its own.
                unsafe {
                    device.create_pipeline_cache(&wgpu::PipelineCacheDescriptor {
                        label: Some("redjs pipeline cache"),
                        data,
                        fallback: false,
                    })
                }
            })
        };
        let mut seeded = None;
        if let Some(data) = data.as_deref() {
            match create(Some(data)) {
                (made, None) => {
                    LOADED.store(data.len() as u64, Ordering::Relaxed);
                    seeded = Some(made);
                }
                (_, Some(_)) => {
                    REJECTED.fetch_add(1, Ordering::Relaxed);
                    disk.refused();
                }
            }
        }
        let (cache, seeded) = match seeded {
            Some(cache) => (cache, true),
            None => match create(None) {
                (made, None) => (made, false),
                (_, Some(_)) => return None,
            },
        };
        DEVICES.fetch_add(1, Ordering::Relaxed);
        let made = Arc::new(Self {
            cache,
            disk,
            seeded,
            over: Arc::default(),
            keep,
        });
        saver().watch(&made);
        Some(made)
    }

    /// After a pipeline was made with the cache: a save follows when creation pauses.
    pub(crate) fn made(self: &Arc<Self>) {
        saver().touch(self);
    }
}

impl Drop for DeviceCache {
    fn drop(&mut self) {
        let Some(saver) = SAVER.get() else {
            return;
        };
        if !saver.forget(self) || self.over.load(Ordering::Relaxed) {
            return;
        }
        saver.queue(Job {
            source: Some(self.cache.clone()),
            keep: self.keep.clone(),
            disk: self.disk.clone(),
            seeded: self.seeded,
        });
    }
}

struct Entry {
    cache: Weak<DeviceCache>,
    /// When the first and the last pipeline not saved yet were made.
    pending: Option<(Instant, Instant)>,
}

/// A save of a cache whose device has gone. The saver copies the data out and lets go of the
/// cache, then of what it belongs to, before it touches the disk.
struct Job {
    source: Option<wgpu::PipelineCache>,
    keep: Option<Arc<dyn Any + Send + Sync>>,
    disk: Arc<Disk>,
    seeded: bool,
}

enum Work {
    Live(Arc<DeviceCache>),
    Gone(Job),
}

#[derive(Default)]
struct Pending {
    entries: Vec<Entry>,
    jobs: Vec<Job>,
    /// The saver is writing what it took.
    busy: bool,
}

struct Saver {
    state: Mutex<Pending>,
    wake: Condvar,
}

static SAVER: OnceLock<Saver> = OnceLock::new();

/// Started with the first cache.
fn saver() -> &'static Saver {
    static THREAD: OnceLock<()> = OnceLock::new();
    let this = SAVER.get_or_init(|| Saver {
        state: Mutex::new(Pending::default()),
        wake: Condvar::new(),
    });
    THREAD.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("redjs-pipeline-cache".into())
            .spawn(|| saver().run());
    });
    this
}

impl Saver {
    fn watch(&self, cache: &Arc<DeviceCache>) {
        self.state.lock().unwrap().entries.push(Entry {
            cache: Arc::downgrade(cache),
            pending: None,
        });
    }

    fn touch(&self, cache: &Arc<DeviceCache>) {
        let now = Instant::now();
        let mut state = self.state.lock().unwrap();
        let this = Arc::as_ptr(cache);
        if let Some(entry) = state.entries.iter_mut().find(|e| e.cache.as_ptr() == this) {
            entry.pending = Some((entry.pending.map_or(now, |(first, _)| first), now));
        }
        self.wake.notify_all();
    }

    /// Drops a cache that is going away; whether it has pipelines not saved yet.
    fn forget(&self, cache: &DeviceCache) -> bool {
        let mut state = self.state.lock().unwrap();
        let mut pending = false;
        state.entries.retain(|e| {
            let this = std::ptr::eq(e.cache.as_ptr(), cache);
            pending |= this && e.pending.is_some();
            !this
        });
        pending
    }

    fn queue(&self, job: Job) {
        self.state.lock().unwrap().jobs.push(job);
        self.wake.notify_all();
    }

    /// What is due for a save at `now` (all that is pending when `all`), and when the next falls due.
    fn take(state: &mut Pending, now: Instant, all: bool) -> (Vec<Work>, Option<Instant>) {
        let mut work: Vec<Work> = state.jobs.drain(..).map(Work::Gone).collect();
        let mut next: Option<Instant> = None;
        // A cache going away leaves in `forget`, which queues its pending pipelines itself.
        for entry in &mut state.entries {
            let Some((first, last)) = entry.pending else {
                continue;
            };
            let at = (last + QUIET).min(first + LATEST);
            if all || at <= now {
                if let Some(cache) = entry.cache.upgrade() {
                    entry.pending = None;
                    work.push(Work::Live(cache));
                }
            } else {
                next = Some(next.map_or(at, |n| n.min(at)));
            }
        }
        (work, next)
    }

    fn write(work: Vec<Work>) {
        for item in work {
            let (data, disk, seeded, over) = match item {
                Work::Live(cache) => {
                    if cache.over.load(Ordering::Relaxed) {
                        continue;
                    }
                    let data = cache.cache.get_data();
                    (
                        data,
                        cache.disk.clone(),
                        cache.seeded,
                        Some(cache.over.clone()),
                    )
                }
                Work::Gone(mut job) => {
                    let data = job.source.take().and_then(|c| c.get_data());
                    job.keep.take();
                    (data, job.disk, job.seeded, None)
                }
            };
            let Some(data) = data else { continue };
            if disk.save(&data, seeded) == Saved::Over {
                if let Some(over) = over {
                    over.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    fn run(&self) {
        let mut state = self.state.lock().unwrap();
        loop {
            let now = Instant::now();
            let (work, next) = Self::take(&mut state, now, false);
            if work.is_empty() {
                state = match next {
                    Some(at) => self.wake.wait_timeout(state, at - now).unwrap().0,
                    None => self.wake.wait(state).unwrap(),
                };
                continue;
            }
            state.busy = true;
            drop(state);
            Self::write(work);
            state = self.state.lock().unwrap();
            state.busy = false;
            self.wake.notify_all();
        }
    }
}

/// Writes every cache with pipelines not saved yet, on this thread, after a write the saver is in
/// the middle of. For the host's quit.
pub fn flush() {
    let Some(saver) = SAVER.get() else {
        return;
    };
    let until = Instant::now() + FLUSH_PATIENCE;
    let mut state = saver.state.lock().unwrap();
    while state.busy {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        state = saver.wake.wait_timeout(state, left).unwrap().0;
    }
    let (work, _) = Saver::take(&mut state, Instant::now(), true);
    drop(state);
    Saver::write(work);
}

#[cfg(test)]
#[path = "pipeline_cache_tests.rs"]
mod tests;
