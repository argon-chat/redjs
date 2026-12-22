//! Heap snapshots of a VM, in JavaScriptCore's own JSON format.
//!
//! The JSON has `nodes` as `[id, size, class name index, flags]`, `nodeClassNames`, `edges` as
//! `[from id, to id, edge type index, data]`, `edgeTypes` and `edgeNames`. Node 0 is the root.

use std::borrow::Cow;

use crate::api::Context;
use crate::glue::{self, RjsHeapSnapshot};

/// A finished snapshot. It holds no reference to the heap and may be read and dropped on any thread.
pub struct HeapSnapshot(RjsHeapSnapshot);

// SAFETY: the owner is a heap allocation nothing else refers to, and it is only read until it is freed.
unsafe impl Send for HeapSnapshot {}
unsafe impl Sync for HeapSnapshot {}

/// An object that has an own number under the key [`Context::heap_snapshot`] was given.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeapMark<'a> {
    /// The object's node id in the snapshot.
    pub node: u32,
    pub value: f64,
    /// Its own string under the label key, or empty.
    pub label: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapTooLarge;

impl core::fmt::Display for HeapTooLarge {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("the heap has more objects or references than a snapshot can hold")
    }
}
impl std::error::Error for HeapTooLarge {}

/// # Safety: `data` points at `len` initialised values that outlive `'a`, or `len` is 0.
unsafe fn slice<'a, T>(data: *const T, len: usize) -> &'a [T] {
    if len == 0 {
        return &[];
    }
    core::slice::from_raw_parts(data, len)
}

impl HeapSnapshot {
    /// The snapshot's JSON. Copies unless the engine wrote plain ASCII.
    pub fn json(&self) -> Cow<'_, str> {
        // SAFETY: the engine's string of that width, alive until `self` is dropped.
        unsafe {
            if self.0.is_8bit == 0 {
                let units = slice(self.0.json.cast::<u16>(), self.0.json_len);
                return Cow::Owned(String::from_utf16_lossy(units));
            }
            let latin1 = slice(self.0.json.cast::<u8>(), self.0.json_len);
            match core::str::from_utf8(latin1) {
                Ok(ascii) if latin1.is_ascii() => Cow::Borrowed(ascii),
                _ => Cow::Owned(latin1.iter().map(|&b| b as char).collect()),
            }
        }
    }

    /// The objects found under the key the snapshot was taken with.
    pub fn marks(&self) -> impl Iterator<Item = HeapMark<'_>> {
        // SAFETY: arrays of the owner, alive until `self` is dropped.
        let (marks, mut labels) = unsafe {
            (
                slice(self.0.marks, self.0.mark_count),
                slice(self.0.labels, self.0.labels_len),
            )
        };
        marks.iter().map(move |m| {
            let (label, rest) = labels.split_at(m.label_len as usize);
            labels = rest;
            HeapMark {
                node: m.node,
                value: m.value,
                label: core::str::from_utf8(label).unwrap_or_default(),
            }
        })
    }
}

impl Drop for HeapSnapshot {
    fn drop(&mut self) {
        // SAFETY: made by rjs_heap_snapshot and freed once.
        unsafe { glue::rjs_heap_snapshot_free(self.0.owner) }
    }
}

impl Context {
    /// Collects garbage and records every live object and reference of this context's VM. Blocks the
    /// VM's thread until the snapshot is written; reading it needs no thread of the VM's.
    ///
    /// `mark` is `(key, label key)`: plain objects with an own number under `key` are listed in
    /// [`HeapSnapshot::marks`]. It reads data properties only, so no JS runs.
    ///
    /// The VM remembers the cells of each snapshot, which keeps an object's node id the same in later
    /// ones, until [`Context::clear_heap_snapshots`].
    pub fn heap_snapshot(&self, mark: Option<(&str, &str)>) -> Result<HeapSnapshot, HeapTooLarge> {
        let (key, label) = mark.unwrap_or_default();
        let mut out = RjsHeapSnapshot::default();
        // SAFETY: a live context; the strings are only read during the call.
        let status = unsafe {
            glue::rjs_heap_snapshot(
                self.raw(),
                key.as_ptr(),
                key.len(),
                label.as_ptr(),
                label.len(),
                &mut out,
            )
        };
        match status {
            glue::OK => Ok(HeapSnapshot(out)),
            _ => Err(HeapTooLarge),
        }
    }

    /// Forgets the earlier snapshots' cells. Node ids are never reused, so objects get new ones.
    pub fn clear_heap_snapshots(&self) {
        // SAFETY: a live context.
        unsafe { glue::rjs_heap_snapshots_clear(self.raw()) }
    }
}
