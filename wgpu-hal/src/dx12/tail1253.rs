//! d2r bundles1253 cut 6 (local authored patch): one D3D12 command list per pass.
//!
//! wgpu-core records every render or compute pass into a list of its own, and the barriers the pass
//! needs into a second list placed before it (the barriers are only known once the pass has been
//! recorded). Every list costs a `Reset` when it is opened, a `Close`, and an entry in
//! `ExecuteCommandLists`.
//!
//! Here the list that is open when a pass begins is parked: it stays open while the pass records
//! into a new list. When the pass ends, its barriers are appended to the parked list, which is then
//! closed and placed before the pass list. The pass list stays open and takes the commands that
//! follow, including the barriers of the next pass. The GPU sees the same commands in the same
//! order: earlier commands, the pass's barriers, the pass.
//!
//! D3D12 allows only one list per command allocator to record at a time. The parked list and the
//! pass list therefore record into different allocators: the encoder's own and a second one created
//! on first use. Both allocators are reset together in `reset_all`, after the GPU has finished every
//! list of the encoder.
use core::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Direct3D12;

use crate::auxil::dxgi::result::HResult as _;

static OFF: AtomicBool = AtomicBool::new(false);

/// Whether wgpu-core may record passes this way now: on unless `D2R_PASS_TAIL1253=0` (read once per
/// process), and not during the off blocks of an in-run A/B (see [`set_pass_tail_off1253`]).
pub fn pass_tail_enabled1253() -> bool {
    // The dx12 backend always links std (wgpu-hal has no `std` feature to gate on).
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let on = *ON.get_or_init(|| std::env::var_os("D2R_PASS_TAIL1253").is_none_or(|v| v != "0"));
    on && !OFF.load(Ordering::Relaxed)
}

/// In-run A/B: while set, passes use two lists (upstream). Takes effect at the next pass begin.
pub fn set_pass_tail_off1253(off: bool) {
    OFF.store(off, Ordering::Relaxed);
}

#[derive(Default)]
pub(super) struct Tail {
    /// The second allocator (created on first use).
    allocator2: Option<Direct3D12::ID3D12CommandAllocator>,
    /// The parked list and whether it records into `allocator2`.
    parked: Option<(Direct3D12::ID3D12GraphicsCommandList, bool)>,
    /// Whether the current list records into `allocator2`.
    on2: bool,
}

impl super::CommandEncoder {
    /// `begin_encoding`: chooses the allocator of the next list (the second one while a list that
    /// records into the first one is parked) and creates the second allocator when needed.
    pub(super) fn tail_choose_allocator1253(&mut self) -> Result<(), crate::DeviceError> {
        let use2 = self.tail1253.parked.as_ref().is_some_and(|&(_, on2)| !on2);
        if use2 && self.tail1253.allocator2.is_none() {
            let allocator: Direct3D12::ID3D12CommandAllocator = unsafe {
                self.device
                    .CreateCommandAllocator(Direct3D12::D3D12_COMMAND_LIST_TYPE_DIRECT)
            }
            .into_device_result("Command allocator creation")?;
            self.tail1253.allocator2 = Some(allocator);
        }
        self.tail1253.on2 = use2;
        Ok(())
    }

    /// The allocator chosen by [`Self::tail_choose_allocator1253`].
    pub(super) fn tail_allocator1253(&self) -> &Direct3D12::ID3D12CommandAllocator {
        match (&self.tail1253.allocator2, self.tail1253.on2) {
            (Some(allocator2), true) => allocator2,
            _ => &self.allocator,
        }
    }

    /// `discard_encoding`: a parked list is closed and returned to the free lists.
    pub(super) fn tail_discard1253(&mut self) {
        if let Some((list, _)) = self.tail1253.parked.take() {
            if unsafe { list.Close() }.is_ok() {
                self.free_lists.push(list);
            }
        }
    }

    /// `reset_all`: the second allocator is reset with the first.
    pub(super) fn tail_reset1253(&mut self) {
        if let Some(allocator2) = &self.tail1253.allocator2 {
            if let Err(e) = unsafe { allocator2.Reset() } {
                log::error!("ID3D12CommandAllocator::Reset() failed with {e}");
            }
        }
    }

    /// Parks the open list (wgpu-core: when a pass begins), so that the pass can open a list of its
    /// own. False when no list is open or one is already parked.
    ///
    /// # Safety
    /// The parked list must be closed with [`Self::close_parked1253`] before the encoder ends.
    pub unsafe fn park1253(&mut self) -> bool {
        if self.tail1253.parked.is_some() {
            return false;
        }
        match self.list.take() {
            Some(list) => {
                self.tail1253.parked = Some((list, self.tail1253.on2));
                true
            }
            None => false,
        }
    }

    /// Runs `f` with the parked list as the current list, for barriers only (the pass state is left
    /// as it is). None when no list is parked.
    ///
    /// # Safety
    /// `f` may only record barriers.
    pub unsafe fn with_parked1253<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> Option<R> {
        let (parked, parked_on2) = self.tail1253.parked.take()?;
        let current = self.list.replace(parked);
        let current_on2 = core::mem::replace(&mut self.tail1253.on2, parked_on2);
        let r = f(self);
        let parked = self.list.take().expect("parked list");
        self.list = current;
        self.tail1253.on2 = current_on2;
        self.tail1253.parked = Some((parked, parked_on2));
        Some(r)
    }

    /// Closes the parked list. None when no list is parked.
    ///
    /// # Safety
    /// The returned command buffer must be submitted before the pass list.
    pub unsafe fn close_parked1253(
        &mut self,
    ) -> Option<Result<super::CommandBuffer, crate::DeviceError>> {
        let (raw, _) = self.tail1253.parked.take()?;
        Some(
            unsafe { raw.Close() }
                .into_device_result("GraphicsCommandList::close")
                .map(|()| super::CommandBuffer { raw, log1253: alloc::vec::Vec::new() }),
        )
    }
}
