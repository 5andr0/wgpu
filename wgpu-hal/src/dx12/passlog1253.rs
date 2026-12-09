//! d2r bundles1253 (local authored diagnostic, timing-free): a command log of one frame.
//!
//! While recording is armed, every encoder notes its render / compute passes (label, extent, every
//! attachment with its view format and load / store operations, resolves), the clears it records,
//! its copies and its resource barriers (texture format, size, mips / layers, state before and
//! after, whole resource or per subresource). The notes travel with the command buffer; while
//! submit logging is armed, `Queue::submit` appends them in submission order (= GPU order).
//!
//! Off unless the host arms it (`passlog_arm1253`); one atomic load per hal call while off.
use alloc::{format, string::String, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Direct3D12;

static RECORD: AtomicBool = AtomicBool::new(false);
static SUBMIT: AtomicBool = AtomicBool::new(false);
static LOG: parking_lot::Mutex<Vec<String>> = parking_lot::const_mutex(Vec::new());

/// Arms note taking at record time (`record`) and the log at submit time (`submit`).
pub fn passlog_arm1253(record: bool, submit: bool) {
    RECORD.store(record, Ordering::Relaxed);
    SUBMIT.store(submit, Ordering::Relaxed);
}

/// Takes the submit-ordered log written so far.
pub fn passlog_take1253() -> Vec<String> {
    core::mem::take(&mut *LOG.lock())
}

#[inline]
pub(super) fn recording() -> bool {
    RECORD.load(Ordering::Relaxed)
}

pub(super) fn state_name(s: Direct3D12::D3D12_RESOURCE_STATES) -> String {
    use Direct3D12 as d;
    let names = [
        (d::D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER, "VB_CB"),
        (d::D3D12_RESOURCE_STATE_INDEX_BUFFER, "IB"),
        (d::D3D12_RESOURCE_STATE_RENDER_TARGET, "RT"),
        (d::D3D12_RESOURCE_STATE_UNORDERED_ACCESS, "UAV"),
        (d::D3D12_RESOURCE_STATE_DEPTH_WRITE, "DEPTH_W"),
        (d::D3D12_RESOURCE_STATE_DEPTH_READ, "DEPTH_R"),
        (d::D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, "SRV_NPS"),
        (d::D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, "SRV_PS"),
        (d::D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, "INDIRECT"),
        (d::D3D12_RESOURCE_STATE_COPY_DEST, "COPY_DST"),
        (d::D3D12_RESOURCE_STATE_COPY_SOURCE, "COPY_SRC"),
        (d::D3D12_RESOURCE_STATE_RESOLVE_DEST, "RESOLVE_DST"),
        (d::D3D12_RESOURCE_STATE_RESOLVE_SOURCE, "RESOLVE_SRC"),
    ];
    if s.0 == 0 {
        return String::from("COMMON");
    }
    let mut out = String::new();
    for (bit, name) in names {
        if s.0 & bit.0 == bit.0 && bit.0 != 0 {
            if !out.is_empty() {
                out.push('|');
            }
            out.push_str(name);
        }
    }
    if out.is_empty() {
        out = format!("{:#x}", s.0);
    }
    out
}

pub(super) fn ops_name(ops: crate::AttachmentOps) -> String {
    let load = if ops.contains(crate::AttachmentOps::LOAD_CLEAR) {
        "clear"
    } else if ops.contains(crate::AttachmentOps::LOAD) {
        "load"
    } else {
        "dontcare"
    };
    let store = if ops.contains(crate::AttachmentOps::STORE) { "store" } else { "discard" };
    format!("{load}/{store}")
}

impl super::CommandEncoder {
    #[inline]
    pub(super) fn note1253(&mut self, f: impl FnOnce() -> String) {
        if recording() {
            self.log1253.push(f());
        }
    }
}

/// `Queue::submit`: appends the submitted buffers' notes, in order.
pub(super) fn submitted1253(command_buffers: &[&super::CommandBuffer]) {
    if !SUBMIT.load(Ordering::Relaxed) {
        return;
    }
    {
        let mut log = LOG.lock();
        log.push(format!("=== submit of {} lists", command_buffers.len()));
        for (i, c) in command_buffers.iter().enumerate() {
            if c.log1253.is_empty() {
                log.push(format!("--- list {i}: no notes (recorded before arming, or empty)"));
            } else {
                log.push(format!("--- list {i}: {} notes", c.log1253.len()));
                log.extend(c.log1253.iter().cloned());
            }
        }
    }
}
