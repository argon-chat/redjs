//! `localStorage` / `sessionStorage` — Web Storage over a host-supplied
//! persistence backend.
//!
//! # Why the backend is a trait and not code in this file
//!
//! Where a key/value pair belongs on disk is not a browser question. A browser
//! answers it from an origin and a profile directory; a desktop app answers it
//! from a known folder, a portable install, or a folder the user picked, and it
//! may want the bytes encrypted at rest. None of that is portable and none of it
//! belongs in a JS engine. What *is* portable is the shape of Web Storage — an
//! ordered string→string map with six members and a quota — so that shape is
//! here and the bytes are somebody else's crate. Same seam as
//! [`crate::webapi::permissions::PermissionHost`], for the same reason.
//!
//! An embedder installs one with [`set_host`] before or after
//! [`crate::webapi::install`] — the hook is read at first touch, not at install
//! time. With no host installed `localStorage` still exists and still works,
//! **in memory only**, and says so once on stderr. That is deliberately not a
//! missing `localStorage`: code that feature-detects `typeof localStorage` would
//! otherwise take a silently different path here than in a browser, and the
//! failure it is guarding against (storage disabled) is not the failure that
//! actually happened (no backend wired up).
//!
//! # Divergence 1: the `storage` event never fires
//!
//! In a browser `storage` fires on *other* browsing contexts of the same origin
//! — it is how one tab learns that another tab wrote a key. This runtime is a
//! single context: there is no other tab, so there is nothing to notify and a
//! `storage` listener would never be called even if the machinery existed.
//!
//! We therefore fire nothing, and advise **once, only if an application
//! actually adds a `storage` listener** — an advisory nobody's code asked for is
//! noise. [`StorageEvent`] itself exists and is constructible, so an app that
//! synthesises its own cross-component notification
//! (`dispatchEvent(new StorageEvent("storage", {...}))`) behaves exactly as it
//! does in a browser.
//!
//! The honest consequence, stated plainly: **two processes sharing one storage
//! folder do not see each other's writes.** Each loads once and writes the whole
//! area; the last writer wins. In a browser that case is two tabs, and the
//! `storage` event is precisely what makes it survivable. Here it is two dev
//! instances, and the answer is to give them different folders — see the
//! embedder's documentation.
//!
//! # (Closed) Divergence 2: `QuotaExceededError`
//!
//! `setItem` past the quota throws a real `QuotaExceededError` — the WebIDL
//! derived interface, so `e instanceof DOMException`, `e.name ===
//! "QuotaExceededError"` and `e.code === 22` all hold, with Chrome's message
//! text and `quota`/`requested` null (Web Storage does not report them). Before
//! `webapi::domexception` existed this was an `Error` with that name.
//!
//! # The named-property surface is a `Proxy`
//!
//! `localStorage.token = "x"`, `delete localStorage.token`,
//! `Object.keys(localStorage)` and `JSON.stringify(localStorage)` are all part
//! of Web Storage. A native handler on a Proxy implements this surface while keeping
//! the writable, enumerable, configurable descriptors of storage keys. Builtins win over stored
//! keys, which is what WebIDL says for an interface without
//! `[LegacyOverrideBuiltIns]`: a key literally named `getItem` is reachable
//! through `getItem("getItem")` and not through `localStorage.getItem`, exactly
//! as in a browser.

use core::ffi::c_void;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use super::events;
use super::util::*;
use crate::{capi, glue};

// ---------------------------------------------------------------------------
// The platform contract
// ---------------------------------------------------------------------------

/// Chrome's, Firefox's and Safari's shared answer, and therefore the number
/// application code is written against: 5 MiB per area.
pub const DEFAULT_QUOTA_BYTES: usize = 5 * 1024 * 1024;

/// A Web Storage key or value, including any unpaired UTF-16 code units.
#[derive(Clone, Debug, Eq)]
pub enum StorageString {
    Latin1(Arc<[u8]>),
    Utf16(Arc<[u16]>),
}

impl StorageString {
    pub fn units(&self) -> std::borrow::Cow<'_, [u16]> {
        match self {
            Self::Latin1(s) => {
                let mut units = vec![0; s.len()];
                encoding_rs::mem::convert_latin1_to_utf16(s, &mut units);
                units.into()
            }
            Self::Utf16(s) => s.as_ref().into(),
        }
    }

    pub fn to_string_lossy(&self) -> String {
        match self {
            Self::Latin1(s) => encoding_rs::mem::decode_latin1(s).into_owned(),
            Self::Utf16(s) => String::from_utf16_lossy(s),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Latin1(s) => s.len() * 2,
            Self::Utf16(s) => s.len() * 2,
        }
    }

    fn held(&self) -> usize {
        match self {
            Self::Latin1(s) => s.len(),
            Self::Utf16(s) => s.len() * 2,
        }
    }

    unsafe fn js(&self, g: *mut c_void) -> u64 {
        match self {
            Self::Latin1(s) => {
                let mut out = UNDEF;
                glue::rjs_string_latin1(g, s.as_ptr(), s.len(), &mut out);
                out
            }
            Self::Utf16(s) => js_string16(g, s),
        }
    }
}

impl Default for StorageString {
    fn default() -> Self {
        Self::Latin1(Arc::default())
    }
}

impl PartialEq for StorageString {
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes() && self.cmp(other).is_eq()
    }
}

impl PartialOrd for StorageString {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StorageString {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        match (self, other) {
            (Self::Latin1(a), Self::Latin1(b)) => a.cmp(b),
            (Self::Utf16(a), Self::Utf16(b)) => a.cmp(b),
            (Self::Latin1(a), Self::Utf16(b)) => {
                a.iter().map(|&x| u16::from(x)).cmp(b.iter().copied())
            }
            (Self::Utf16(_), Self::Latin1(_)) => other.cmp(self).reverse(),
        }
    }
}

impl core::hash::Hash for StorageString {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        state.write_usize(self.bytes());
        match self {
            Self::Latin1(s) => s.iter().for_each(|&x| state.write_u16(x.into())),
            Self::Utf16(s) => s.iter().for_each(|&x| state.write_u16(x)),
        }
    }
}

impl From<&[u16]> for StorageString {
    fn from(units: &[u16]) -> Self {
        if encoding_rs::mem::is_utf16_latin1(units) {
            let mut bytes = Arc::<[u8]>::new_uninit_slice(units.len());
            for (dst, &unit) in Arc::get_mut(&mut bytes).unwrap().iter_mut().zip(units) {
                dst.write(unit as u8);
            }
            // SAFETY: the loop initialized one byte per unit.
            Self::Latin1(unsafe { bytes.assume_init() })
        } else {
            Self::Utf16(units.into())
        }
    }
}

impl From<Vec<u16>> for StorageString {
    fn from(units: Vec<u16>) -> Self {
        units.as_slice().into()
    }
}

impl From<&str> for StorageString {
    fn from(text: &str) -> Self {
        if text.is_ascii() {
            Self::Latin1(text.as_bytes().into())
        } else if encoding_rs::mem::is_str_latin1(text) {
            Self::Latin1(
                encoding_rs::mem::encode_latin1_lossy(text)
                    .into_owned()
                    .into(),
            )
        } else {
            Self::Utf16(crate::unicode::to_utf16(text))
        }
    }
}

pub type StorageEntry = (StorageString, StorageString);

unsafe fn dom_string(g: *mut c_void, mut value: u64) -> Option<StorageString> {
    if glue::rjs_kind(g, value) != 5 && glue::rjs_to_string(g, value, &mut value) != 0 {
        return None;
    }
    let mut info = crate::ffi::RjsStr::default();
    if glue::rjs_string_info(g, value, &mut info) != 0 {
        return None;
    }
    Some(if info.len == 0 {
        StorageString::default()
    } else if info.is8bit != 0 {
        StorageString::Latin1(
            core::slice::from_raw_parts(info.ptr as *const u8, info.len as usize).into(),
        )
    } else {
        core::slice::from_raw_parts(info.ptr as *const u16, info.len as usize).into()
    })
}

/// The persistence backend behind `localStorage`.
///
/// One implementation per embedder. Deliberately free of any browser-shaped
/// type, so a backend can be written and tested with no JS context anywhere
/// near it — and deliberately *whole-area*, because the only file update that
/// is crash-safe is one that replaces the whole file by rename. A backend that
/// wants to coalesce writes does so on its own clock; this trait says "this is
/// the area now", nothing about when it must reach a disk.
///
/// `sessionStorage` never reaches a host: it is per-run by definition.
pub trait StorageHost: Send + Sync {
    /// The persisted area, in the order keys should enumerate. Called **once**,
    /// lazily, the first time anything touches `localStorage`.
    fn load(&self) -> Vec<(String, String)>;

    /// The area after a mutation. Called on every `setItem` / `removeItem` /
    /// `clear` that actually changed something.
    ///
    /// Must not call back into the storage API — it runs while the area lock is
    /// held. Errors are the host's to report: by the time this is called the
    /// mutation has already happened in memory, and a browser does not undo a
    /// `setItem` because a disk was full (it refuses up front, which is what
    /// [`quota_bytes`](StorageHost::quota_bytes) is for).
    fn store(&self, entries: &[(String, String)]);

    /// Override both UTF-16 hooks to persist lone surrogates. The defaults adapt UTF-8 hosts.
    fn load_utf16(&self) -> Vec<StorageEntry> {
        widen(self.load())
    }

    fn store_utf16(&self, entries: &[StorageEntry]) {
        self.store(&utf8_snapshot(entries))
    }

    /// The cap `setItem` enforces, in bytes, counting each key and value as
    /// two bytes per UTF-16 code unit. Default [`DEFAULT_QUOTA_BYTES`].
    fn quota_bytes(&self) -> usize {
        DEFAULT_QUOTA_BYTES
    }

    /// Where this persists, for advisories: a path, or a phrase like
    /// `"the app's local data folder"`.
    fn describe(&self) -> String {
        String::from("the host's storage backend")
    }
}

/// Project to distinct UTF-8 keys, preserving first position and last value on collisions.
pub fn utf8_snapshot(entries: &[StorageEntry]) -> Vec<(String, String)> {
    let mut positions = HashMap::<String, usize>::new();
    let mut out: Vec<(String, String)> = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        let key = key.to_string_lossy();
        let value = value.to_string_lossy();
        if let Some(&i) = positions.get(&key) {
            out[i].1 = value;
        } else {
            positions.insert(key.clone(), out.len());
            out.push((key, value));
        }
    }
    out
}

/// Project to distinct UTF-8 keys in insertion order.
pub fn utf8_keys(keys: &[StorageString]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    keys.iter()
        .map(StorageString::to_string_lossy)
        .filter(|k| seen.insert(k.clone()))
        .collect()
}

fn widen(entries: Vec<(String, String)>) -> Vec<StorageEntry> {
    entries
        .into_iter()
        .map(|(k, v)| (k.as_str().into(), v.as_str().into()))
        .collect()
}

static HOST: RwLock<Option<&'static dyn StorageHost>> = RwLock::new(None);

/// Install the persistence backend. Last writer wins; an embedder calls this
/// once at boot, before or after [`crate::webapi::install`].
///
/// Installing a host after `localStorage` has already been read does **not**
/// re-load the area — the in-memory copy is authoritative for the run, and
/// silently swapping the user's data underneath running code would be worse
/// than the missing-host advisory it replaces.
pub fn set_host(host: &'static dyn StorageHost) {
    *HOST.write().unwrap() = Some(host);
}

/// The installed backend, if any.
pub fn host() -> Option<&'static dyn StorageHost> {
    *HOST.read().unwrap()
}

fn advise_no_host() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        eprintln!(
            "[redjs] localStorage: no StorageHost installed — this run is IN MEMORY ONLY and \
             nothing survives a restart. Call redjs::webapi::storage::set_host()."
        );
    });
}

// ---------------------------------------------------------------------------
// The areas
// ---------------------------------------------------------------------------

/// One storage area: an insertion-ordered string→string map.
///
/// A `Vec` rather than a map because Web Storage is *ordered* (`key(i)` and
/// enumeration both depend on it) and because the realistic size of an area is
/// tens of keys, where a linear scan beats a hash plus a side table.
#[derive(Default)]
struct Area {
    entries: Vec<StorageEntry>,
    /// `localStorage` only: has [`StorageHost::load`] run yet?
    loaded: bool,
}

impl Area {
    fn index_of(&self, key: &StorageString) -> Option<usize> {
        self.entries.iter().position(|(k, _)| k == key)
    }

    /// Bytes charged against the quota: two per UTF-16 code unit of every key
    /// and every value. The count browsers use, so an app that fits in a
    /// browser fits here.
    fn size(&self) -> usize {
        self.entries
            .iter()
            .map(|(k, v)| k.bytes() + v.bytes())
            .sum()
    }
}

enum Outcome {
    Closed,
    Unchanged,
    Stored,
    Quota(usize),
}
fn put(a: &mut Area, quota: usize, key: &StorageString, value: StorageString) -> (Outcome, bool) {
    match a.index_of(key) {
        Some(i) => {
            if a.entries[i].1 == value {
                return (Outcome::Unchanged, false);
            }
            let after = a.size() - a.entries[i].1.bytes() + value.bytes();
            if after > quota {
                return (Outcome::Quota(quota), false);
            }
            a.entries[i].1 = value;
        }
        None => {
            let after = a.size() + key.bytes() + value.bytes();
            if after > quota {
                return (Outcome::Quota(quota), false);
            }
            a.entries.push((key.to_owned(), value));
        }
    }
    (Outcome::Stored, true)
}

/// A scoped area is bounded by both string bytes and map nodes.
pub const MAX_AREA_BYTES: usize = 16 << 20;
const MAX_ENTRIES: usize = 16384;
const NODE_BYTES: usize = 256;

#[derive(Default)]
struct Ordered {
    closed: bool,
    entries: std::collections::BTreeMap<StorageString, (u64, StorageString)>,
    order: std::collections::BTreeMap<u64, StorageString>,
    next: u64,
    usage: usize,
    held: usize,
    charges: Vec<std::sync::Weak<super::isolate::Charge>>,
}

impl Ordered {
    fn insert(
        &mut self,
        key: &StorageString,
        value: StorageString,
        quota: usize,
        writer: Option<&super::isolate::Charge>,
    ) -> Outcome {
        if self.closed {
            return Outcome::Closed;
        }
        let old = self.entries.get(key);
        if old.is_some_and(|(_, v)| v == &value) {
            return Outcome::Unchanged;
        }
        let usage = match old {
            Some((_, v)) => self.usage - v.bytes() + value.bytes(),
            None => self.usage + key.bytes() + value.bytes(),
        };
        let held = match old {
            Some((_, v)) => self.held - v.held() + value.held(),
            None => self.held + NODE_BYTES + key.held() + value.held(),
        };
        if usage > quota
            || (old.is_none() && self.entries.len() >= MAX_ENTRIES)
            || writer.is_some_and(|c| !c.try_resize(held))
        {
            return Outcome::Quota(quota);
        }
        if let Some((_, v)) = self.entries.get_mut(key) {
            *v = value
        } else {
            let k = key.clone();
            self.order.insert(self.next, k.clone());
            self.entries.insert(k, (self.next, value));
            self.next += 1;
        }
        self.usage = usage;
        self.held = held;
        Outcome::Stored
    }
    fn shrink(&mut self) {
        self.charges.retain(|w| {
            if let Some(c) = w.upgrade() {
                c.limit(self.held);
                true
            } else {
                false
            }
        });
    }
}

/// A shared, insertion-ordered area. The notifier only schedules persistence.
pub struct StorageArea {
    area: Mutex<Ordered>,
    changed: Box<dyn Fn() + Send + Sync>,
}
impl Default for StorageArea {
    fn default() -> Self {
        Self {
            area: Mutex::default(),
            changed: Box::new(|| {}),
        }
    }
}
impl StorageArea {
    pub fn from_entries(
        entries: Vec<(String, String)>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, &'static str> {
        Self::from_utf16(widen(entries), changed)
    }

    pub fn from_utf16(
        entries: Vec<StorageEntry>,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, &'static str> {
        let mut area = Ordered::default();
        for (k, v) in entries {
            if matches!(area.insert(&k, v, MAX_AREA_BYTES, None), Outcome::Quota(_)) {
                return Err("The stored area exceeds the storage limits");
            }
        }
        Ok(Self {
            area: Mutex::new(area),
            changed: Box::new(changed),
        })
    }

    /// Stop mutations before a helper takes its final snapshot.
    pub fn close(&self) {
        self.area.lock().unwrap().closed = true;
    }

    pub fn snapshot(&self) -> Vec<(Arc<str>, Arc<str>)> {
        utf8_snapshot(&self.snapshot_utf16())
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect()
    }

    /// Return all entries in insertion order, including lone surrogates.
    pub fn snapshot_utf16(&self) -> Vec<StorageEntry> {
        let a = self.area.lock().unwrap();
        a.order
            .values()
            .map(|k| (k.clone(), a.entries[k].1.clone()))
            .collect()
    }
    pub fn usage(&self) -> usize {
        self.area.lock().unwrap().usage
    }
    pub fn keys(&self) -> Vec<String> {
        utf8_keys(&self.keys_utf16())
    }
    /// Return every key in insertion order, including lone surrogates.
    pub fn keys_utf16(&self) -> Vec<StorageString> {
        self.area.lock().unwrap().order.values().cloned().collect()
    }
    pub fn get(&self, key: &str) -> Option<String> {
        self.get_utf16(&key.into()).map(|v| v.to_string_lossy())
    }
    /// Look up a key by its exact UTF-16 spelling.
    pub fn get_utf16(&self, key: &StorageString) -> Option<StorageString> {
        self.area
            .lock()
            .unwrap()
            .entries
            .get(key)
            .map(|(_, v)| v.clone())
    }
    fn insert(
        &self,
        key: &StorageString,
        value: StorageString,
        quota: usize,
        writer: Option<&super::isolate::Charge>,
    ) -> Outcome {
        let mut a = self.area.lock().unwrap();
        let before = a.held;
        let result = a.insert(key, value, quota.min(MAX_AREA_BYTES), writer);
        if matches!(result, Outcome::Stored) {
            if a.held < before {
                a.shrink()
            }
            (self.changed)();
        }
        result
    }
    pub fn set(&self, key: &str, value: String, quota: usize) -> Result<(), &'static str> {
        self.set_utf16(&key.into(), value.as_str().into(), quota)
    }
    /// Store exact UTF-16 code units within the supplied byte quota.
    pub fn set_utf16(
        &self,
        key: &StorageString,
        value: StorageString,
        quota: usize,
    ) -> Result<(), &'static str> {
        match self.insert(key, value, quota, None) {
            Outcome::Closed => Err("Storage is closed"),
            Outcome::Quota(_) => Err("The partition local storage quota was exceeded"),
            _ => Ok(()),
        }
    }
    pub fn delete(&self, key: &str) -> Result<bool, &'static str> {
        self.delete_utf16(&key.into())
    }
    /// Delete a key by its exact UTF-16 spelling.
    pub fn delete_utf16(&self, key: &StorageString) -> Result<bool, &'static str> {
        let mut a = self.area.lock().unwrap();
        if a.closed {
            return Err("Storage is closed");
        }
        let Some((key, (id, v))) = a.entries.remove_entry(key) else {
            return Ok(false);
        };
        a.order.remove(&id);
        a.usage -= key.bytes() + v.bytes();
        a.held -= NODE_BYTES + key.held() + v.held();
        a.shrink();
        (self.changed)();
        Ok(true)
    }
    pub fn clear(&self) -> Result<(), &'static str> {
        let mut a = self.area.lock().unwrap();
        if a.closed {
            return Err("Storage is closed");
        }
        let dirty = !a.entries.is_empty();
        a.entries.clear();
        a.order.clear();
        a.usage = 0;
        a.held = 0;
        a.shrink();
        if dirty {
            (self.changed)()
        }
        Ok(())
    }
}
struct Binding {
    area: Arc<StorageArea>,
    quota: usize,
    charge: Option<Arc<super::isolate::Charge>>,
}
impl Binding {
    fn new(g: *mut c_void, area: Arc<StorageArea>, quota: usize) -> Result<Self, &'static str> {
        let mut a = area.area.lock().unwrap();
        let charge = super::isolate::charge(g);
        if let Some(c) = &charge {
            if !c.try_resize(a.held) {
                return Err(super::isolate::OVER_BUDGET);
            }
            a.charges.retain(|w| w.strong_count() != 0);
            a.charges.push(Arc::downgrade(c));
        }
        drop(a);
        Ok(Self {
            area,
            quota,
            charge,
        })
    }
}

fn local_area() -> &'static Mutex<Area> {
    static A: OnceLock<Mutex<Area>> = OnceLock::new();
    A.get_or_init(|| Mutex::new(Area::default()))
}

/// `sessionStorage` is per-context and never persisted.
fn session_areas() -> &'static Mutex<HashMap<usize, Area>> {
    static A: OnceLock<Mutex<HashMap<usize, Area>>> = OnceLock::new();
    A.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Runs `f` against one area, loading `localStorage` from the host on first
/// touch and persisting afterwards if `f` reports a change.
fn with_area<R>(local: bool, g: usize, f: impl FnOnce(&mut Area, usize) -> (R, bool)) -> R {
    if local {
        let mut area = local_area().lock().unwrap();
        if !area.loaded {
            area.loaded = true;
            match host() {
                Some(h) => area.entries = h.load_utf16(),
                None => advise_no_host(),
            }
        }
        let quota = host()
            .map(|h| h.quota_bytes())
            .unwrap_or(DEFAULT_QUOTA_BYTES);
        let (out, dirty) = f(&mut area, quota);
        if dirty {
            if let Some(h) = host() {
                h.store_utf16(&area.entries);
            }
        }
        out
    } else {
        let mut areas = session_areas().lock().unwrap();
        let area = areas.entry(g).or_default();
        f(area, DEFAULT_QUOTA_BYTES).0
    }
}

pub enum StorageAction {
    List,
    Set(StorageString, StorageString),
    Remove(StorageString),
    Clear,
}

pub fn has_unscoped_storage(context: &crate::api::Context) -> bool {
    classes_reg()
        .lock()
        .unwrap()
        .get(&(context.raw() as usize))
        .is_some_and(|c| !c.scoped)
}

/// Access the live, unscoped Web Storage area. Scoped contexts use their own bindings.
pub fn inspect_area(
    context: &crate::api::Context,
    local: bool,
    action: StorageAction,
) -> Option<Result<Vec<StorageEntry>, &'static str>> {
    let g = context.raw() as usize;
    if !has_unscoped_storage(context) {
        return None;
    }
    Some(with_area(local, g, |area, quota| {
        let changed = match action {
            StorageAction::List => return (Ok(area.entries.clone()), false),
            StorageAction::Set(key, value) => {
                let (outcome, changed) = put(area, quota, &key, value);
                if matches!(outcome, Outcome::Quota(_)) {
                    return (Err("storage quota exceeded"), false);
                }
                changed
            }
            StorageAction::Remove(key) => area.index_of(&key).is_some_and(|i| {
                area.entries.remove(i);
                true
            }),
            StorageAction::Clear => {
                let changed = !area.entries.is_empty();
                area.entries.clear();
                changed
            }
        };
        (Ok(Vec::new()), changed)
    }))
}

/// Test-only reset of the process-global `localStorage` area, so one test's
/// keys are not another's fixture. Not part of the web surface.
#[cfg(test)]
fn reset_local_for_tests() {
    let mut area = local_area().lock().unwrap();
    area.entries.clear();
    area.loaded = false;
}

// ---------------------------------------------------------------------------
// Per-context JS state
// ---------------------------------------------------------------------------

struct StorageData {
    local: bool,
    g: usize,
}

struct StorageClasses {
    scoped: bool,
    local: Option<Binding>,
    session: Option<Binding>,
    storage_class: capi::JSClassRef,
    storage: Class,
    event: Class,
    /// Private slot bag on a StorageEvent ({ key, oldValue, newValue, url }).
    s_ev: *mut c_void,
}

impl StorageClasses {
    fn binding(&self, local: bool) -> Option<&Binding> {
        if local {
            self.local.as_ref()
        } else {
            self.session.as_ref()
        }
    }
}

unsafe impl Send for StorageClasses {}
unsafe impl Sync for StorageClasses {}

fn classes_reg() -> &'static Mutex<HashMap<usize, Arc<StorageClasses>>> {
    static R: OnceLock<Mutex<HashMap<usize, Arc<StorageClasses>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn classes(g: *mut c_void) -> Arc<StorageClasses> {
    classes_reg()
        .lock()
        .unwrap()
        .get(&(g as usize))
        .cloned()
        .expect("webapi::storage not installed")
}

/// `(context, the Proxy object JS actually holds) -> is it localStorage?`
///
/// The price of the named-property `Proxy` (module header): `localStorage
/// .getItem(k)` calls the prototype method with `this` bound to the **proxy**,
/// not to the native object behind it, so the brand check has nothing to check.
///
/// The alternatives were worse. Returning `fn.bind(target)` from the `get` trap
/// makes `localStorage.getItem !== Storage.prototype.getItem` and mints a
/// closure per property read; making the methods lenient about `this` would let
/// `Storage.prototype.clear.call({})` wipe an area. So the two proxies — there
/// are exactly two, they are protected, and JSC's heap does not move objects —
/// are registered here as legitimate receivers, and everything else is still a
/// `TypeError`.
fn proxies() -> &'static Mutex<HashMap<(usize, u64), bool>> {
    static P: OnceLock<Mutex<HashMap<(usize, u64), bool>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `crate::context` fan-out. A gone context's `sessionStorage` dies with it —
/// a browsing context's session area does — instead of greeting the next
/// context that lands on the same address.
pub(crate) fn forget(gone: crate::context::Gone) {
    classes_reg().lock().unwrap().remove(&gone.key);
    session_areas().lock().unwrap().remove(&gone.key);
    proxies().lock().unwrap().retain(|(g, _), _| *g != gone.key);
}

/// `(is_local, context)` for a `this` that is either a native Storage or one of
/// this context's two proxies.
unsafe fn this_area(g: *mut c_void, cf: *mut c_void) -> Option<(bool, usize, Arc<StorageClasses>)> {
    let this = cf_this(cf);
    let c = classes(g);
    if let Some(d) = host_data::<StorageData>(g, c.storage_class, this) {
        return (!c.scoped || c.binding(d.local).is_some()).then_some((d.local, d.g, c));
    }
    proxies()
        .lock()
        .unwrap()
        .get(&(g as usize, this))
        .filter(|&&local| !c.scoped || c.binding(local).is_some())
        .map(|&local| (local, g as usize, c))
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

macro_rules! this_storage {
    ($g:expr, $cf:expr, $member:literal) => {
        match this_area($g, $cf) {
            Some((local, _, ref classes))
                if classes
                    .binding(local)
                    .and_then(|b| b.charge.as_ref())
                    .is_some_and(|c| !c.storage_active()) =>
            {
                return throw_type_error($g, "The isolate has closed");
            }
            Some(pair) => pair,
            None => {
                return throw_type_error(
                    $g,
                    concat!(
                        "Storage.",
                        $member,
                        " called on an object that is not a Storage"
                    ),
                )
            }
        }
    };
}

#[crate::host_fn]
unsafe fn storage_length(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (local, ctx, c) = this_storage!(g, cf, "length");
    if let Some(b) = c.binding(local) {
        return enc_i32(b.area.area.lock().unwrap().entries.len() as i32);
    }
    let n = with_area(local, ctx, |a, _| (a.entries.len(), false));
    enc_i32(n as i32)
}

/// `key(n)` — the nth key in insertion order, or `null`.
#[crate::host_fn]
unsafe fn storage_key(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (local, ctx, c) = this_storage!(g, cf, "key");
    // WebIDL `unsigned long`: NaN/undefined → 0, negatives wrap. Anything past
    // the end is `null`, which is also where a wrapped negative lands.
    let n = read_number(g, cf_arg(cf, 0));
    let idx = if n.is_finite() && n >= 0.0 {
        n as u64
    } else {
        0
    };
    let found = if let Some(b) = c.binding(local) {
        b.area
            .area
            .lock()
            .unwrap()
            .order
            .values()
            .nth(idx as usize)
            .cloned()
    } else {
        with_area(local, ctx, |a, _| {
            (a.entries.get(idx as usize).map(|(k, _)| k.clone()), false)
        })
    };
    match found {
        Some(k) => k.js(g),
        None => NULL,
    }
}

#[crate::host_fn]
unsafe fn storage_get_item(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (local, ctx, c) = this_storage!(g, cf, "getItem");
    let Some(key) = dom_string(g, cf_arg(cf, 0)) else {
        return UNDEF;
    };
    let found = if let Some(b) = c.binding(local) {
        b.area.get_utf16(&key)
    } else {
        with_area(local, ctx, |a, _| {
            (a.index_of(&key).map(|i| a.entries[i].1.clone()), false)
        })
    };
    match found {
        Some(v) => v.js(g),
        None => NULL,
    }
}

#[crate::host_fn]
unsafe fn storage_set_item(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (local, ctx, c) = this_storage!(g, cf, "setItem");
    // Both arguments are `DOMString`, so both are ToString-coerced: the browser
    // behaviour every "I stored an object and got [object Object] back" bug
    // report depends on. A missing second argument really is the string
    // "undefined", not a removal.
    let Some(key) = dom_string(g, cf_arg(cf, 0)) else {
        return UNDEF;
    };
    let Some(value) = dom_string(g, cf_arg(cf, 1)) else {
        return UNDEF;
    };

    let outcome = if let Some(b) = c.binding(local) {
        b.area.insert(&key, value, b.quota, b.charge.as_deref())
    } else {
        with_area(local, ctx, |a, quota| put(a, quota, &key, value))
    };

    match outcome {
        // A no-op write is not a write: it must not rewrite the file, and in a
        // browser it does not fire `storage` either.
        Outcome::Unchanged | Outcome::Stored => UNDEF,
        Outcome::Closed => throw_type_error(g, "Storage is closed"),
        Outcome::Quota(quota) => throw_quota_exceeded(
            g,
            &format!(
                "Failed to execute 'setItem' on 'Storage': Setting the value of '{}' exceeded \
                 the quota ({} KiB).",
                key.to_string_lossy(),
                quota / 1024
            ),
        ),
    }
}

#[crate::host_fn]
unsafe fn storage_remove_item(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (local, ctx, c) = this_storage!(g, cf, "removeItem");
    let Some(key) = dom_string(g, cf_arg(cf, 0)) else {
        return UNDEF;
    };
    if let Some(b) = c.binding(local) {
        if let Err(e) = b.area.delete_utf16(&key) {
            return throw_type_error(g, e);
        }
        return UNDEF;
    }
    with_area(local, ctx, |a, _| match a.index_of(&key) {
        Some(i) => {
            a.entries.remove(i);
            ((), true)
        }
        None => ((), false),
    });
    UNDEF
}

#[crate::host_fn]
unsafe fn storage_clear(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (local, ctx, c) = this_storage!(g, cf, "clear");
    if let Some(b) = c.binding(local) {
        if let Err(e) = b.area.clear() {
            return throw_type_error(g, e);
        }
        return UNDEF;
    }
    with_area(local, ctx, |a, _| {
        let had = !a.entries.is_empty();
        a.entries = Vec::new();
        ((), had)
    });
    UNDEF
}

/// The `QuotaExceededError` a browser throws — the real derived interface
/// (WebIDL `QuotaExceededError`), `quota`/`requested` null as Web Storage
/// leaves them.
unsafe fn throw_quota_exceeded(g: *mut c_void, msg: &str) -> u64 {
    glue::rjs_throw(
        g,
        super::domexception::create_quota_exceeded(g, msg, None, None),
    );
    UNDEF
}

// ---------------------------------------------------------------------------
// StorageEvent
// ---------------------------------------------------------------------------

#[crate::host_fn]
unsafe fn storage_event_construct(g: *mut c_void, cf: *mut c_void) -> u64 {
    if cf_argc(cf) < 1 {
        return throw_type_error(g, "StorageEvent constructor requires a type argument");
    }
    let c = classes(g);
    let obj = ordinary_create(g, cf_new_target(cf), c.event.proto);
    events::init_event(g, obj, cf_arg(cf, 0), cf_arg(cf, 1), false);

    let init = cf_arg(cf, 1);
    let slots = new_object(g, UNDEF);
    // Every member is `DOMString?` with a `null` default, so an absent one is
    // `null` and an explicitly-passed `undefined` is… also null. WebIDL
    // nullable string conversion: `undefined` → the default.
    let member = |name: &str| {
        let raw = if is_cell(init) {
            get(g, init, name)
        } else {
            UNDEF
        };
        if raw == UNDEF || raw == NULL {
            NULL
        } else {
            let mut value = raw;
            if glue::rjs_kind(g, raw) == 5 || glue::rjs_to_string(g, raw, &mut value) == 0 {
                value
            } else {
                NULL
            }
        }
    };
    define(g, slots, "key", member("key"), 0);
    define(g, slots, "oldValue", member("oldValue"), 0);
    define(g, slots, "newValue", member("newValue"), 0);
    // `url` is a plain `USVString` with a `""` default, not nullable.
    let url = if is_cell(init) {
        get(g, init, "url")
    } else {
        UNDEF
    };
    let url = if url == UNDEF {
        js_string(g, "")
    } else {
        read_string(g, url)
            .map(|s| js_string(g, &s))
            .unwrap_or_else(|| js_string(g, ""))
    };
    define(g, slots, "url", url, 0);
    let area = if is_cell(init) {
        get(g, init, "storageArea")
    } else {
        UNDEF
    };
    define(
        g,
        slots,
        "storageArea",
        if is_cell(area) { area } else { NULL },
        0,
    );

    glue::rjs_define(g, obj, c.s_ev, slots, 0);
    obj
}

unsafe fn ev_member(g: *mut c_void, cf: *mut c_void, name: &str) -> u64 {
    let slots = get_a(g, cf_this(cf), classes(g).s_ev);
    if !is_cell(slots) {
        return throw_type_error(g, "StorageEvent accessor on wrong this");
    }
    get(g, slots, name)
}

#[crate::host_fn]
unsafe fn ev_key(g: *mut c_void, cf: *mut c_void) -> u64 {
    ev_member(g, cf, "key")
}
#[crate::host_fn]
unsafe fn ev_old_value(g: *mut c_void, cf: *mut c_void) -> u64 {
    ev_member(g, cf, "oldValue")
}
#[crate::host_fn]
unsafe fn ev_new_value(g: *mut c_void, cf: *mut c_void) -> u64 {
    ev_member(g, cf, "newValue")
}
#[crate::host_fn]
unsafe fn ev_url(g: *mut c_void, cf: *mut c_void) -> u64 {
    ev_member(g, cf, "url")
}
#[crate::host_fn]
unsafe fn ev_storage_area(g: *mut c_void, cf: *mut c_void) -> u64 {
    ev_member(g, cf, "storageArea")
}

/// The `storage` advisory (module header, divergence 1). Registered with
/// [`events::on_listener_added`] at install, so it costs one relaxed atomic
/// load per `addEventListener` in a build that has this module, and literally
/// nothing in a build that does not.
fn listener_added(ty: &str) {
    if ty != "storage" {
        return;
    }
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        eprintln!(
            "[redjs] a 'storage' listener was added, and this runtime never fires one: the event \
             exists to tell one browsing context that ANOTHER wrote a key, and there is only one \
             context here. Writes made by this process are visible immediately through \
             localStorage itself. `new StorageEvent(...)` + dispatchEvent still works if you want \
             to notify your own components."
        );
    });
}

// ---------------------------------------------------------------------------
// The named-property surface
// ---------------------------------------------------------------------------

unsafe fn invoke(g: *mut c_void, obj: u64, name: &str, args: &[u64]) -> Result<u64, ()> {
    let f = try_get(g, obj, name)?;
    call(g, f, obj, args).map_err(|exception| {
        glue::rjs_throw(g, exception);
    })
}

unsafe fn reflect(g: *mut c_void, name: &str, args: &[u64]) -> Result<u64, ()> {
    let object = try_get(g, glue::rjs_global(g), "Reflect")?;
    invoke(g, object, name, args)
}

unsafe fn is_symbol(g: *mut c_void, value: u64) -> bool {
    glue::rjs_kind(g, value) == 6
}

unsafe fn builtin(g: *mut c_void, key: u64) -> Result<bool, ()> {
    Ok(to_bool(
        g,
        reflect(g, "has", &[classes(g).storage.proto, key])?,
    ))
}

#[crate::host_fn]
unsafe fn named_get(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (obj, key) = (cf_arg(cf, 0), cf_arg(cf, 1));
    let result = (|| {
        if is_symbol(g, key) || builtin(g, key)? {
            return reflect(g, "get", &[obj, key, obj]);
        }
        let item = invoke(g, obj, "getItem", &[key])?;
        Ok(if item == NULL { UNDEF } else { item })
    })();
    result.unwrap_or(UNDEF)
}

#[crate::host_fn]
unsafe fn named_set(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (obj, key, value) = (cf_arg(cf, 0), cf_arg(cf, 1), cf_arg(cf, 2));
    if is_symbol(g, key) {
        return reflect(g, "set", &[obj, key, value, obj]).unwrap_or(UNDEF);
    }
    invoke(g, obj, "setItem", &[key, value]).map_or(UNDEF, |_| TRUE)
}

#[crate::host_fn]
unsafe fn named_has(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (obj, key) = (cf_arg(cf, 0), cf_arg(cf, 1));
    if is_symbol(g, key) {
        return reflect(g, "has", &[obj, key]).unwrap_or(UNDEF);
    }
    match builtin(g, key) {
        Ok(true) => TRUE,
        Ok(false) => invoke(g, obj, "getItem", &[key]).map_or(UNDEF, |v| enc_bool(v != NULL)),
        Err(()) => UNDEF,
    }
}

#[crate::host_fn]
unsafe fn named_delete(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (obj, key) = (cf_arg(cf, 0), cf_arg(cf, 1));
    if is_symbol(g, key) {
        return reflect(g, "deleteProperty", &[obj, key]).unwrap_or(UNDEF);
    }
    invoke(g, obj, "removeItem", &[key]).map_or(UNDEF, |_| TRUE)
}

#[crate::host_fn]
unsafe fn named_keys(g: *mut c_void, cf: *mut c_void) -> u64 {
    let obj = cf_arg(cf, 0);
    let Ok(length) = try_get(g, obj, "length") else {
        return UNDEF;
    };
    let Ok(ctor) = try_get(g, glue::rjs_global(g), "Array") else {
        return UNDEF;
    };
    let mut out = UNDEF;
    if glue::rjs_construct(g, ctor, &length, 1, &mut out) != 0 {
        glue::rjs_throw(g, out);
        return UNDEF;
    }
    let c = classes(g);
    if let Some(data) = host_data::<StorageData>(g, c.storage_class, obj) {
        if let Some(b) = c.binding(data.local) {
            for (i, key) in b.area.keys_utf16().iter().enumerate() {
                set_i(g, out, i as u32, key.js(g));
            }
            return out;
        }
    }
    let Ok(count) = to_number(g, length) else {
        return UNDEF;
    };
    for i in 0..count.ceil() as u32 {
        let Ok(key) = invoke(g, obj, "key", &[enc_f64(i as f64)]) else {
            return UNDEF;
        };
        set_i(g, out, i, key);
    }
    out
}

#[crate::host_fn]
unsafe fn named_descriptor(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (obj, key) = (cf_arg(cf, 0), cf_arg(cf, 1));
    if is_symbol(g, key) {
        return reflect(g, "getOwnPropertyDescriptor", &[obj, key]).unwrap_or(UNDEF);
    }
    let Ok(v) = invoke(g, obj, "getItem", &[key]) else {
        return UNDEF;
    };
    if v == NULL {
        return UNDEF;
    }
    let out = new_object(g, UNDEF);
    define_many(
        g,
        out,
        &["value", "writable", "enumerable", "configurable"],
        &[v, TRUE, TRUE, TRUE],
        0,
    );
    out
}

#[crate::host_fn]
unsafe fn named_define(g: *mut c_void, cf: *mut c_void) -> u64 {
    let (obj, key, desc) = (cf_arg(cf, 0), cf_arg(cf, 1), cf_arg(cf, 2));
    if is_symbol(g, key) {
        return reflect(g, "defineProperty", &[obj, key, desc]).unwrap_or(UNDEF);
    }
    if glue::rjs_has(g, desc, super::util::key(g, "value")) != 1 {
        return FALSE;
    }
    let Ok(value) = try_get(g, desc, "value") else {
        return UNDEF;
    };
    invoke(g, obj, "setItem", &[key, value]).map_or(UNDEF, |_| TRUE)
}

// ---------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------

pub unsafe fn install(g: *mut c_void, event_proto: u64) -> i32 {
    install_areas(g, event_proto, false, None, None)
}

/// Installs only the granted areas in a fresh isolate scope.
pub unsafe fn install_scoped(
    g: *mut c_void,
    local: Option<(Arc<StorageArea>, usize)>,
    session: Option<usize>,
) -> Result<(), &'static str> {
    if local.is_none() && session.is_none() {
        return Ok(());
    }
    let local = local
        .map(|(area, q)| Binding::new(g, area, q))
        .transpose()?;
    let session = session
        .map(|q| Binding::new(g, Arc::new(StorageArea::default()), q))
        .transpose()?;
    if install_areas(g, with_state(g, |s| s.event.proto), true, local, session) != 0 {
        return Err("Could not install isolate storage");
    }
    Ok(())
}

unsafe fn install_areas(
    g: *mut c_void,
    event_proto: u64,
    scoped: bool,
    local: Option<Binding>,
    session: Option<Binding>,
) -> i32 {
    let storage = define_class(
        g,
        &ClassSpec {
            name: "Storage",
            arity: 0,
            construct: None,
            parent_proto: 0,
            methods: &[
                ("key", 1, storage_key),
                ("getItem", 1, storage_get_item),
                ("setItem", 2, storage_set_item),
                ("removeItem", 1, storage_remove_item),
                ("clear", 0, storage_clear),
            ],
            getters: &[("length", storage_length)],
            accessors: &[],
        },
    );

    let event = define_class(
        g,
        &ClassSpec {
            name: "StorageEvent",
            arity: 1,
            construct: Some(storage_event_construct),
            parent_proto: event_proto,
            methods: &[],
            getters: &[
                ("key", ev_key),
                ("oldValue", ev_old_value),
                ("newValue", ev_new_value),
                ("url", ev_url),
                ("storageArea", ev_storage_area),
            ],
            accessors: &[],
        },
    );

    let storage_class = context_host_class::<StorageData>(g, "Storage");
    let s_ev = context_private_key(g, "redjs#storageEvent");
    let boxed: Arc<StorageClasses> = Arc::new(StorageClasses {
        scoped,
        local,
        session,
        storage_class,
        storage,
        event,
        s_ev,
    });
    classes_reg()
        .lock()
        .unwrap()
        .insert(g as usize, boxed.clone());

    let global = glue::rjs_global(g);
    let proxy = get(g, global, "Proxy");
    let handler = new_object(g, UNDEF);
    let traps: &[(&str, u32, HostFn)] = &[
        ("get", 3, named_get),
        ("set", 4, named_set),
        ("has", 2, named_has),
        ("deleteProperty", 2, named_delete),
        ("ownKeys", 1, named_keys),
        ("getOwnPropertyDescriptor", 2, named_descriptor),
        ("defineProperty", 3, named_define),
    ];
    for &(name, arity, hook) in traps {
        define(g, handler, name, make_fn(g, name, arity, hook), 0);
    }
    for (name, local) in [("localStorage", true), ("sessionStorage", false)] {
        if scoped
            && (if local {
                boxed.local.is_none()
            } else {
                boxed.session.is_none()
            })
        {
            continue;
        }
        let target = host_create(
            g,
            storage_class,
            boxed.storage.proto,
            StorageData {
                local,
                g: g as usize,
            },
        );
        let args = [target, handler];
        let mut wrapped = UNDEF;
        if glue::rjs_construct(g, proxy, args.as_ptr(), 2, &mut wrapped) != 0 {
            return 1;
        }
        crate::ffi::redjs_protect(g, wrapped);
        proxies()
            .lock()
            .unwrap()
            .insert((g as usize, wrapped), local);
        define(g, global, name, wrapped, 1);
    }
    static LISTENER_HOOK: OnceLock<()> = OnceLock::new();
    LISTENER_HOOK.get_or_init(|| events::on_listener_added(listener_added));
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn full_and_closed_areas_reject_mutations_without_losing_entries() {
        let a = super::StorageArea::from_entries(Vec::new(), || {}).unwrap();
        for n in 0..16384 {
            a.set(&format!("{n}"), String::new(), 1 << 20).unwrap();
        }
        assert!(a.set("extra", String::new(), 1 << 20).is_err());
        a.set("0", "updated".into(), 1 << 20).unwrap();
        a.delete("1").unwrap();
        a.set("extra", "written".into(), 1 << 20).unwrap();
        a.close();
        assert!(a.set("extra", "written".into(), 1 << 20).is_err());
        assert!(a.delete("extra").is_err());
        assert!(a.clear().is_err());
        assert_eq!(a.get("extra").as_deref(), Some("written"));
    }

    use super::*;

    #[test]
    fn the_quota_is_counted_in_utf16_bytes_like_a_browser() {
        // The number an app's "am I near the limit" check is written against.
        // ASCII is 2 bytes/char here, not 1 — a browser charges the same.
        assert_eq!(StorageString::from("abc").bytes(), 6);
        // Astral characters are surrogate PAIRS: 2 code units, 4 bytes.
        assert_eq!(StorageString::from("\u{1F600}").bytes(), 4);
        assert_eq!(StorageString::from("").bytes(), 0);
    }

    #[test]
    fn scoped_quota_counts_unpaired_units_across_snapshots() {
        let a = StorageArea::default();
        let k = StorageString::from(vec![0xd800]);
        let v = StorageString::from(vec![0xdc00, 0xd800]);
        a.set_utf16(&k, v.clone(), 6).unwrap();
        let restored = StorageArea::from_utf16(a.snapshot_utf16(), || {}).unwrap();
        assert_eq!(restored.get_utf16(&k), Some(v));
        assert_eq!(restored.usage(), 6);
        assert!(restored.set("x", String::new(), 6).is_err());
        assert!(restored.delete_utf16(&k).unwrap());
        assert_eq!(restored.usage(), 0);
    }

    #[test]
    fn an_areas_size_is_keys_plus_values() {
        let mut a = Area::default();
        a.entries.push(("ab".into(), "cd".into()));
        a.entries.push(("e".into(), "".into()));
        assert_eq!(a.size(), 4 + 4 + 2);
    }

    #[test]
    fn lookup_is_by_exact_key_and_order_is_insertion_order() {
        // `key(i)` and enumeration both depend on this, and a map would give
        // neither a stable nor a browser-like order.
        let mut a = Area::default();
        for k in ["z", "a", "m"] {
            a.entries.push((k.into(), k.into()));
        }
        assert_eq!(a.index_of(&"z".into()), Some(0));
        assert_eq!(a.index_of(&"a".into()), Some(1));
        assert_eq!(a.index_of(&"m".into()), Some(2));
        assert_eq!(a.index_of(&"Z".into()), None, "keys are case-sensitive");
        assert_eq!(a.index_of(&"".into()), None);
    }

    /// A host that records what it was asked to persist — the shape every
    /// backend test uses.
    struct RecordingHost {
        seed: Vec<(String, String)>,
        writes: Mutex<Vec<Vec<(String, String)>>>,
        quota: usize,
    }

    impl StorageHost for RecordingHost {
        fn load(&self) -> Vec<(String, String)> {
            self.seed.clone()
        }
        fn store(&self, entries: &[(String, String)]) {
            self.writes.lock().unwrap().push(entries.to_vec());
        }
        fn quota_bytes(&self) -> usize {
            self.quota
        }
    }

    #[test]
    fn the_default_quota_is_the_browsers_five_mebibytes() {
        // Pinned: an app that fits in a browser must fit here, and this is the
        // number that decides it.
        struct Bare;
        impl StorageHost for Bare {
            fn load(&self) -> Vec<(String, String)> {
                Vec::new()
            }
            fn store(&self, _: &[(String, String)]) {}
        }
        assert_eq!(Bare.quota_bytes(), 5 * 1024 * 1024);
        assert_eq!(DEFAULT_QUOTA_BYTES, 5_242_880);
    }

    #[test]
    fn a_host_describes_itself_even_without_overriding() {
        struct Bare;
        impl StorageHost for Bare {
            fn load(&self) -> Vec<(String, String)> {
                Vec::new()
            }
            fn store(&self, _: &[(String, String)]) {}
        }
        assert!(
            !Bare.describe().is_empty(),
            "an advisory has to be able to name it"
        );
    }

    #[test]
    fn store_receives_the_whole_area_not_a_delta() {
        // The invariant the atomic-rename discipline depends on: a host can
        // always write the file it was just handed, with no read-modify-write.
        let h = RecordingHost {
            seed: vec![("a".into(), "1".into())],
            writes: Mutex::new(Vec::new()),
            quota: 1024,
        };
        let mut area = Area {
            entries: h.load_utf16(),
            loaded: true,
        };
        area.entries.push(("b".into(), "2".into()));
        h.store_utf16(&area.entries);
        let writes = h.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(
            writes[0],
            vec![("a".into(), "1".into()), ("b".into(), "2".into())]
        );
    }
}

#[cfg(test)]
mod jsc_tests {
    use super::*;
    use crate::api::Context;
    use crate::webapi::testing::*;

    /// A host whose area lives in a `Mutex<Vec<..>>` — a file, without a disk.
    struct MemoryHost;
    static SEED: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    static WRITES: Mutex<u32> = Mutex::new(0);

    impl StorageHost for MemoryHost {
        fn load(&self) -> Vec<(String, String)> {
            SEED.lock().unwrap().clone()
        }
        fn store(&self, entries: &[(String, String)]) {
            *SEED.lock().unwrap() = entries.to_vec();
            *WRITES.lock().unwrap() += 1;
        }
        fn quota_bytes(&self) -> usize {
            // Small on purpose: the quota path has to be reachable from a test
            // without allocating five megabytes of JS string.
            256
        }
    }

    /// `localStorage` is process-global by design (module header: one origin,
    /// one area), and so is the host — so these tests are one at a time.
    /// Poison-tolerant, so one failure does not turn the rest into lock
    /// panics that hide it.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static L: Mutex<()> = Mutex::new(());
        L.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fresh() -> (Context, std::sync::MutexGuard<'static, ()>) {
        let guard = serial();
        static H: MemoryHost = MemoryHost;
        set_host(&H);
        SEED.lock().unwrap().clear();
        *WRITES.lock().unwrap() = 0;
        reset_local_for_tests();
        (ctx(), guard)
    }

    #[test]
    fn native_access_and_js_share_the_same_areas() {
        let (c, _guard) = fresh();
        for (local, area) in [(true, "localStorage"), (false, "sessionStorage")] {
            ok(&c, &format!("({area}.setItem('k','js'), true)"));
            let entries = inspect_area(&c, local, StorageAction::List)
                .unwrap()
                .unwrap();
            assert_eq!(entries, vec![("k".into(), "js".into())]);
            inspect_area(&c, local, StorageAction::Set("k".into(), "host".into()))
                .unwrap()
                .unwrap();
            ok(&c, &format!("{area}.getItem('k') === 'host'"));
            inspect_area(&c, local, StorageAction::Remove("k".into()))
                .unwrap()
                .unwrap();
            ok(&c, &format!("{area}.length === 0"));
        }
    }

    #[test]
    fn both_areas_are_storage_instances_on_the_global() {
        let (c, _g) = fresh();
        ok(&c, "localStorage instanceof Storage");
        ok(&c, "sessionStorage instanceof Storage");
        ok(&c, "localStorage !== sessionStorage");
        ok(
            &c,
            "Object.prototype.toString.call(localStorage) === '[object Storage]'",
        );
        // Same object every time — a browser's `localStorage` is one object.
        ok(&c, "localStorage === localStorage");
        assert!(throws(&c, "new Storage()").contains("Illegal constructor"));
    }

    #[test]
    fn the_six_members_behave_like_a_browsers() {
        let (c, _g) = fresh();
        assert_eq!(s(&c, "localStorage.length"), "0");
        assert_eq!(s(&c, "localStorage.getItem('nope')"), "null");
        assert_eq!(s(&c, "localStorage.key(0)"), "null");
        s(
            &c,
            "localStorage.setItem('a', '1'); localStorage.setItem('b', '2')",
        );
        assert_eq!(s(&c, "localStorage.length"), "2");
        assert_eq!(s(&c, "localStorage.getItem('a')"), "1");
        assert_eq!(
            s(&c, "localStorage.key(0) + ',' + localStorage.key(1)"),
            "a,b"
        );
        assert_eq!(s(&c, "localStorage.key(2)"), "null");
        s(&c, "localStorage.removeItem('a')");
        assert_eq!(s(&c, "localStorage.getItem('a')"), "null");
        assert_eq!(s(&c, "localStorage.length"), "1");
        // Removing something that is not there is not an error.
        s(&c, "localStorage.removeItem('a')");
        s(&c, "localStorage.clear()");
        assert_eq!(s(&c, "localStorage.length"), "0");
    }

    #[test]
    fn storage_keys_and_values_keep_every_code_unit() {
        let (c, _guard) = fresh();
        assert_eq!(
            s(
                &c,
                r#"(() => {
            const keys = ["\ud800", "\udc00", "\udc00\ud800", "\ud800\udc00", "\ufffd", "\0", "\ufffe", "\uffff", "\ud800\ud800\udc00", "é"];
            return [localStorage, sessionStorage].every(area => {
                keys.forEach(k => area.setItem(k, {toString: () => k}));
                const names = Object.keys(area);
                if (area.length !== keys.length || !keys.every((k, i) =>
                    area.key(i) === k && names[i] === k && area[k] === k && area.getItem(k) === k
                )) return false;
                area.removeItem(keys[0]);
                return area.getItem(keys[0]) === null && area[keys[4]] === keys[4];
            });
        })()"#
            ),
            "true"
        );
    }

    #[test]
    fn everything_is_coerced_to_a_string_on_the_way_in() {
        // The single most common source of "why is my object [object Object]"
        // — and the behaviour an app written against a browser depends on.
        let (c, _g) = fresh();
        s(&c, "localStorage.setItem('n', 42)");
        s(&c, "localStorage.setItem('o', { a: 1 })");
        s(&c, "localStorage.setItem('u')");
        s(&c, "localStorage.setItem(7, 'seven')");
        assert_eq!(s(&c, "typeof localStorage.getItem('n')"), "string");
        assert_eq!(s(&c, "localStorage.getItem('n')"), "42");
        assert_eq!(s(&c, "localStorage.getItem('o')"), "[object Object]");
        assert_eq!(s(&c, "localStorage.getItem('u')"), "undefined");
        assert_eq!(s(&c, "localStorage.getItem('7')"), "seven");
    }

    #[test]
    fn named_properties_are_the_same_store_as_the_methods() {
        let (c, _g) = fresh();
        s(&c, "localStorage.token = 'abc'");
        assert_eq!(s(&c, "localStorage.getItem('token')"), "abc");
        s(&c, "localStorage.setItem('other', 'x')");
        assert_eq!(s(&c, "localStorage.other"), "x");
        ok(&c, "'token' in localStorage");
        ok(&c, "!('missing' in localStorage)");
        assert_eq!(s(&c, "localStorage.missing"), "undefined");
        assert_eq!(s(&c, "Object.keys(localStorage).join(',')"), "token,other");
        assert_eq!(
            s(&c, "JSON.stringify(localStorage)"),
            r#"{"token":"abc","other":"x"}"#
        );
        s(&c, "delete localStorage.token");
        assert_eq!(s(&c, "localStorage.length"), "1");
        ok(&c, "!('token' in localStorage)");
    }

    #[test]
    fn named_descriptors_symbols_and_key_overrides_are_preserved() {
        let (c, _guard) = fresh();
        let result = s(&c, "const store = sessionStorage, symbol = Symbol(); \
            const global = Object.getOwnPropertyDescriptor(globalThis, 'sessionStorage'); \
            Object.defineProperty(store, 'first', { value: 3, configurable: true }); \
            const key = Object.getOwnPropertyDescriptor(store, 'first'); \
            store[symbol] = 7; const value = store[symbol]; delete store[symbol]; \
            Storage.prototype.key = () => 'overridden'; \
            [global.enumerable, global.writable, global.configurable, key.value, key.enumerable, \
             key.writable, key.configurable, value, symbol in store, Reflect.ownKeys(store)[0]].join(',')");
        assert_eq!(
            result,
            "true,false,true,3,true,true,true,7,false,overridden"
        );
    }

    #[test]
    fn a_builtin_name_is_never_shadowed_by_a_stored_key() {
        // WebIDL: Storage has no [LegacyOverrideBuiltIns], so a key called
        // "getItem" is reachable only through getItem(). Getting this backwards
        // would break the API the moment an app stored such a key.
        let (c, _g) = fresh();
        s(&c, "localStorage.setItem('getItem', 'not a function')");
        assert_eq!(s(&c, "typeof localStorage.getItem"), "function");
        assert_eq!(s(&c, "localStorage.getItem('getItem')"), "not a function");
        s(&c, "localStorage.setItem('length', 'nine')");
        assert_eq!(s(&c, "localStorage.length"), "2");
        assert_eq!(s(&c, "localStorage.getItem('length')"), "nine");
    }

    #[test]
    fn session_storage_is_separate_and_never_reaches_the_host() {
        let (c, _g) = fresh();
        s(&c, "localStorage.setItem('k', 'local')");
        s(&c, "sessionStorage.setItem('k', 'session')");
        assert_eq!(s(&c, "localStorage.getItem('k')"), "local");
        assert_eq!(s(&c, "sessionStorage.getItem('k')"), "session");
        // The host saw the localStorage write and only that one.
        assert_eq!(
            SEED.lock().unwrap().clone(),
            vec![("k".to_string(), "local".to_string())]
        );
    }

    #[test]
    fn a_write_reaches_the_host_and_a_no_op_write_does_not() {
        // Rewriting a file because somebody re-set the value it already holds
        // is the difference between an idle app and one that touches the disk
        // on every frame.
        let (c, _g) = fresh();
        s(&c, "localStorage.setItem('a', '1')");
        assert_eq!(*WRITES.lock().unwrap(), 1);
        s(&c, "localStorage.setItem('a', '1')");
        assert_eq!(
            *WRITES.lock().unwrap(),
            1,
            "an identical write is not a write"
        );
        s(&c, "localStorage.setItem('a', '2')");
        assert_eq!(*WRITES.lock().unwrap(), 2);
        s(&c, "localStorage.removeItem('zzz')");
        assert_eq!(
            *WRITES.lock().unwrap(),
            2,
            "removing nothing is not a write"
        );
        s(&c, "localStorage.clear()");
        assert_eq!(*WRITES.lock().unwrap(), 3);
        s(&c, "localStorage.clear()");
        assert_eq!(
            *WRITES.lock().unwrap(),
            3,
            "clearing an empty area is not a write"
        );
    }

    #[test]
    fn the_area_is_loaded_from_the_host_exactly_once_and_lazily() {
        // Persistence, seen from the JS side: whatever the host has is what
        // `localStorage` starts with.
        let (c, _g) = fresh();
        *SEED.lock().unwrap() = vec![("restored".into(), "yes".into())];
        assert_eq!(s(&c, "localStorage.getItem('restored')"), "yes");
        assert_eq!(s(&c, "localStorage.length"), "1");
    }

    #[test]
    fn past_the_quota_setitem_throws_a_quota_exceeded_error_and_stores_nothing() {
        let (c, _g) = fresh();
        let msg = throws(&c, "localStorage.setItem('big', 'x'.repeat(1000))");
        assert!(msg.contains("exceeded the quota"), "{msg}");
        assert_eq!(
            s(&c, "localStorage.length"),
            "0",
            "a refused write stores nothing"
        );
        // The check every real catch block does.
        assert_eq!(
            s(
                &c,
                "(() => { try { localStorage.setItem('b', 'x'.repeat(1000)); return 'no throw'; } \
                  catch (e) { return e.name + '/' + e.code + '/' + (e instanceof QuotaExceededError) \
                    + '/' + (e instanceof DOMException) + '/' + e.quota; } })()"
            ),
            "QuotaExceededError/22/true/true/null"
        );
        // And what fits still fits.
        s(&c, "localStorage.setItem('small', 'ok')");
        assert_eq!(s(&c, "localStorage.getItem('small')"), "ok");
    }

    #[test]
    fn compact_strings_charge_actual_bytes_but_have_utf16_identity_and_quota() {
        use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
        let hash = BuildHasherDefault::<DefaultHasher>::default();
        let k = StorageString::from("é");
        let wide = StorageString::Utf16(Arc::from([233]));
        assert_eq!(k, wide);
        assert_eq!(hash.hash_one(&k), hash.hash_one(&wide));
        let area = StorageArea::default();
        area.set_utf16(&k, "123".into(), 8).unwrap();
        assert_eq!(area.usage(), 8);
        assert_eq!(area.area.lock().unwrap().held, NODE_BYTES + 4);
        assert!(area.set_utf16(&wide, "1234".into(), 8).is_err());
        area.set_utf16(&wide, "漢".into(), 8).unwrap();
        assert_eq!(area.area.lock().unwrap().held, NODE_BYTES + 3);
        assert!(area.delete_utf16(&wide).unwrap());
        assert_eq!(area.area.lock().unwrap().held, 0);
    }

    #[test]
    fn utf8_views_collapse_replacement_collisions() {
        let _guard = serial();
        let entries = vec![
            (vec![0xd800].into(), "a".into()),
            ("x".into(), "x".into()),
            ("�".into(), "b".into()),
        ];
        MemoryHost.store_utf16(&entries);
        assert_eq!(
            MemoryHost.load(),
            [("�".into(), "b".into()), ("x".into(), "x".into())]
        );
        let area = StorageArea::from_utf16(entries.clone(), || {}).unwrap();
        assert_eq!(area.keys(), ["�", "x"]);
        assert_eq!(
            area.snapshot(),
            [("�".into(), "b".into()), ("x".into(), "x".into())]
        );
        assert_eq!(area.snapshot_utf16(), entries);
    }

    #[test]
    fn storage_event_is_constructible_and_dispatchable_even_though_we_never_fire_it() {
        // The escape hatch named in the module header: an app that wants
        // same-process notification builds the event itself.
        let (c, _g) = fresh();
        assert_eq!(
            s(
                &c,
                "let seen = null;
                 addEventListener('storage', (e) => { seen = e.key + '=' + e.newValue + '|' + \
                   e.oldValue + '|' + e.url; });
                 dispatchEvent(new StorageEvent('storage', { key: 'k', newValue: 'new', \
                   oldValue: 'old' }));
                 seen"
            ),
            "k=new|old|"
        );
        ok(
            &c,
            r#"(() => {
            const e = new StorageEvent('storage', {key:'\ud800',oldValue:'\udc00',newValue:'\ud800\ud800\udc00'});
            return e.key === '\ud800' && e.oldValue === '\udc00' && e.newValue === '\ud800\ud800\udc00';
        })()"#,
        );
        ok(&c, "new StorageEvent('storage') instanceof Event");
        ok(&c, "new StorageEvent('storage').key === null");
        ok(&c, "new StorageEvent('storage').storageArea === null");
        ok(&c, "new StorageEvent('storage', { storageArea: localStorage }).storageArea === localStorage");
        assert!(throws(&c, "new StorageEvent()").contains("requires a type"));
    }

    #[test]
    fn the_members_refuse_a_foreign_this() {
        let (c, _g) = fresh();
        let msg = throws(&c, "Storage.prototype.getItem.call({}, 'k')");
        assert!(msg.contains("not a Storage"), "{msg}");
        let msg = throws(
            &c,
            "Object.getOwnPropertyDescriptor(Storage.prototype, 'length').get.call({})",
        );
        assert!(msg.contains("not a Storage"), "{msg}");
    }
}
