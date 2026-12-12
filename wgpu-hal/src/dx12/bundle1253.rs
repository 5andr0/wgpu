//! d2r bundles1253 (local authored patch): D3D12 native bundles for wgpu render bundles.
//!
//! wgpu-core replays every command of a `RenderBundle` into the direct command list each time the
//! bundle is executed (one hal call per command, then one or more D3D12 calls each). Here the same
//! hal calls are recorded once into a D3D12 bundle command list (`D3D12_COMMAND_LIST_TYPE_BUNDLE`),
//! and every later execution is one `ExecuteBundle`. The recorded D3D12 commands are the ones the
//! replay would issue (same hal code path, same pipeline / root-signature / root-argument / IA
//! sequence), so the GPU executes the same draws with the same state.
//!
//! Rules of D3D12 bundles that this relies on:
//! - The bundle sets the descriptor heaps the direct list has set (the device's one shader-visible
//!   view heap and one sampler heap, set by every pass begin).
//! - The bundle sets its own root signature and pipeline state (the first command of every wgpu
//!   render bundle is a pipeline set; the hal pass state starts empty, so the root signature is set).
//! - State the bundle sets leaks back to the direct list, so [`super::CommandEncoder::execute_bundle1253`]
//!   forgets the direct list's cached pipeline layout, root arguments and vertex buffers; wgpu-core
//!   sets pipeline, bind groups and buffers again after a bundle (its own state is reset there).
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12;

static ALLOWED: AtomicBool = AtomicBool::new(true);
static RECORDED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static EXECUTED: AtomicU64 = AtomicU64::new(0);

/// Whether wgpu-core may use native bundles now (default true). An application can switch it at
/// frame boundaries for an A/B at the same scene state; render bundles are replayed while false.
pub fn native_allowed1253() -> bool {
    ALLOWED.load(Ordering::Relaxed)
}

/// See [`native_allowed1253`].
pub fn set_native_allowed1253(allowed: bool) {
    ALLOWED.store(allowed, Ordering::Relaxed);
}

/// Process totals: bundles recorded, recordings that failed (replayed instead), bundle executions.
pub fn stats1253() -> [u64; 3] {
    [
        RECORDED.load(Ordering::Relaxed),
        FAILED.load(Ordering::Relaxed),
        EXECUTED.load(Ordering::Relaxed),
    ]
}

/// A closed D3D12 bundle and its allocator (kept alive together).
pub struct NativeBundle1253 {
    list: Direct3D12::ID3D12GraphicsCommandList,
    _allocator: Direct3D12::ID3D12CommandAllocator,
}

// SAFETY: a closed bundle is immutable; D3D12 allows executing it from any thread and from several
// direct lists.
unsafe impl Send for NativeBundle1253 {}
unsafe impl Sync for NativeBundle1253 {}

impl core::fmt::Debug for NativeBundle1253 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("NativeBundle1253")
    }
}

impl super::CommandEncoder {
    /// Records the hal calls made by `record` (on this encoder) into a new D3D12 bundle instead of
    /// the open direct list, which is untouched. Returns None when the bundle cannot be created or
    /// `record` fails; the caller then replays into the direct list as before.
    ///
    /// # Safety
    /// Must be called inside a render pass of this encoder; `record` may only make render-pass
    /// state and draw calls (no pass begin / end, queries, debug markers or indirect draws).
    pub unsafe fn record_bundle1253<E>(
        &mut self,
        record: impl FnOnce(&mut Self) -> Result<(), E>,
    ) -> Option<NativeBundle1253> {
        let allocator: Direct3D12::ID3D12CommandAllocator = unsafe {
            self.device
                .CreateCommandAllocator(Direct3D12::D3D12_COMMAND_LIST_TYPE_BUNDLE)
        }
        .ok()?;
        let list: Direct3D12::ID3D12GraphicsCommandList = unsafe {
            self.device.CreateCommandList(
                0,
                Direct3D12::D3D12_COMMAND_LIST_TYPE_BUNDLE,
                &allocator,
                None,
            )
        }
        .ok()?;
        unsafe {
            list.SetDescriptorHeaps(&[
                Some(self.shared.heap_views.raw.clone()),
                Some(self.shared.sampler_heap.heap().clone()),
            ])
        };
        let saved_list = self.list.replace(list.clone());
        let kind = self.pass.kind;
        let saved_pass = core::mem::replace(&mut self.pass, super::PassState::new());
        self.pass.kind = super::PassKind::Render;
        let recorded = record(self);
        self.pass = saved_pass;
        self.pass.kind = kind;
        self.list = saved_list;
        let closed = unsafe { list.Close() };
        match (recorded, closed) {
            (Ok(()), Ok(())) => {
                RECORDED.fetch_add(1, Ordering::Relaxed);
                Some(NativeBundle1253 {
                    list,
                    _allocator: allocator,
                })
            }
            _ => {
                FAILED.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Executes a bundle made by [`Self::record_bundle1253`] in the open direct list, then forgets
    /// the cached render state the bundle has overwritten.
    ///
    /// # Safety
    /// Must be called inside a render pass of this encoder whose attachments match the bundle's.
    pub unsafe fn execute_bundle1253(&mut self, bundle: &NativeBundle1253) {
        let list = self.list.as_ref().unwrap();
        unsafe { list.ExecuteBundle(&bundle.list) };
        EXECUTED.fetch_add(1, Ordering::Relaxed);
        let kind = self.pass.kind;
        let has_label = self.pass.has_label;
        let resolves = core::mem::take(&mut self.pass.resolves);
        self.pass.clear();
        self.pass.kind = kind;
        self.pass.has_label = has_label;
        self.pass.resolves = resolves;
    }
}
