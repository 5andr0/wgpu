//! Render bundles recorded once into Vulkan secondary command buffers.
//!
//! `wgpu-core` normally replays a render bundle command by command in every pass that executes it.
//! Where the driver allows inline commands and secondary command buffers in one subpass
//! (`VK_EXT_nested_command_buffer`), it can record the bundle once with
//! [`CommandEncoder::record_bundle`] and run it with [`CommandEncoder::execute_bundle`].
//!
//! A secondary command buffer inherits no dynamic state, so each recording is made for one
//! [`DynamicState`] and may only run where the pass has that state.
//!
//! `D2R_VK_BUNDLES=0` turns this off: every render bundle is then replayed.

use alloc::sync::Arc;
use core::sync::atomic::Ordering;

use ash::vk;

use super::{CommandEncoder, Device, DeviceShared};

/// Off with `D2R_VK_BUNDLES=0` (read once per process).
pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("D2R_VK_BUNDLES").is_none_or(|v| v != "0"))
}

/// The dynamic state of a render pass, with floats as bits so that it can be compared exactly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DynamicState {
    viewport: [u32; 6],
    scissor: [i32; 2],
    scissor_extent: [u32; 2],
    stencil_reference: u32,
    blend_constants: [u32; 4],
}

impl DynamicState {
    pub(super) fn set_viewport(&mut self, v: &vk::Viewport) {
        self.viewport = [v.x, v.y, v.width, v.height, v.min_depth, v.max_depth].map(f32::to_bits);
    }

    pub(super) fn set_scissor(&mut self, r: &vk::Rect2D) {
        self.scissor = [r.offset.x, r.offset.y];
        self.scissor_extent = [r.extent.width, r.extent.height];
    }

    pub(super) fn set_stencil_reference(&mut self, value: u32) {
        self.stencil_reference = value;
    }

    pub(super) fn set_blend_constants(&mut self, color: &[f32; 4]) {
        self.blend_constants = color.map(f32::to_bits);
    }

    unsafe fn emit(&self, device: &ash::Device, to: vk::CommandBuffer) {
        let [x, y, width, height, min_depth, max_depth] = self.viewport.map(f32::from_bits);
        let viewport = vk::Viewport {
            x,
            y,
            width,
            height,
            min_depth,
            max_depth,
        };
        let scissor = vk::Rect2D {
            offset: vk::Offset2D {
                x: self.scissor[0],
                y: self.scissor[1],
            },
            extent: vk::Extent2D {
                width: self.scissor_extent[0],
                height: self.scissor_extent[1],
            },
        };
        unsafe {
            device.cmd_set_viewport(to, 0, &[viewport]);
            device.cmd_set_scissor(to, 0, &[scissor]);
            device.cmd_set_stencil_reference(
                to,
                vk::StencilFaceFlags::FRONT_AND_BACK,
                self.stencil_reference,
            );
            device.cmd_set_blend_constants(to, &self.blend_constants.map(f32::from_bits));
        }
    }
}

/// What [`CommandEncoder`] knows about its open render pass.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct PassState {
    pub raw: vk::RenderPass,
    pub dynamic: DynamicState,
    /// The pass was begun for inline commands and secondary command buffers.
    pub takes_secondaries: bool,
    /// Queries begun and not ended. A secondary command buffer would have to declare them.
    pub open_queries: u32,
    /// `vkCmdExecuteCommands` left the primary's state undefined; the next pipeline restores it.
    pub dynamic_lost: bool,
}

/// A render bundle in a secondary command buffer, with a command pool of its own: recording needs
/// no lock shared with other threads, and dropping frees everything.
///
/// Every [`CommandEncoder`] that executed it keeps it alive until its command buffers are reset.
/// The resources it uses are the caller's to keep alive.
pub struct NativeBundle {
    device: Arc<DeviceShared>,
    pool: vk::CommandPool,
    raw: vk::CommandBuffer,
}

impl core::fmt::Debug for NativeBundle {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NativeBundle")
            .field("raw", &self.raw)
            .finish()
    }
}

impl NativeBundle {
    fn new(device: &Arc<DeviceShared>) -> Result<Self, vk::Result> {
        let pool_info =
            vk::CommandPoolCreateInfo::default().queue_family_index(device.family_index);
        let pool = unsafe { device.raw.create_command_pool(&pool_info, None) }?;
        device.native_bundles_alive.fetch_add(1, Ordering::Relaxed);
        let mut bundle = Self {
            device: Arc::clone(device),
            pool,
            raw: vk::CommandBuffer::null(),
        };
        let buffer_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .level(vk::CommandBufferLevel::SECONDARY)
            .command_buffer_count(1);
        bundle.raw = unsafe { device.raw.allocate_command_buffers(&buffer_info) }?[0];
        Ok(bundle)
    }
}

impl Drop for NativeBundle {
    fn drop(&mut self) {
        // SAFETY: no command buffer that executes this one is pending (see the type's docs).
        unsafe { self.device.raw.destroy_command_pool(self.pool, None) };
        self.device
            .native_bundles_alive
            .fetch_sub(1, Ordering::Relaxed);
    }
}

/// Points an encoder at a bundle's command buffer, and back at its own when dropped. That includes
/// a panic while recording: the encoder must not keep a command buffer whose pool is destroyed.
struct Redirect<'a> {
    encoder: &'a mut CommandEncoder,
    primary: vk::CommandBuffer,
    dynamic_lost: bool,
}

impl<'a> Redirect<'a> {
    fn new(encoder: &'a mut CommandEncoder, to: vk::CommandBuffer) -> Self {
        Self {
            primary: core::mem::replace(&mut encoder.active, to),
            dynamic_lost: core::mem::take(&mut encoder.pass.dynamic_lost),
            encoder,
        }
    }
}

impl Drop for Redirect<'_> {
    fn drop(&mut self) {
        self.encoder.active = self.primary;
        self.encoder.pass.dynamic_lost = self.dynamic_lost;
    }
}

impl Device {
    /// The number of native render bundles that currently exist on this device.
    pub fn native_bundles_alive(&self) -> usize {
        self.shared.native_bundles_alive.load(Ordering::Relaxed)
    }
}

impl CommandEncoder {
    /// The dynamic state a bundle must be recorded for to run here, or `None` where bundles have
    /// to be replayed: no driver support, or a query is open.
    pub fn native_bundle_state(&self) -> Option<DynamicState> {
        (self.pass.takes_secondaries && self.pass.open_queries == 0).then_some(self.pass.dynamic)
    }

    /// Record what `f` encodes into a native bundle for the current [`Self::native_bundle_state`].
    /// Nothing is added to this encoder's own command buffer.
    ///
    /// Returns `None` if `f` or the driver fails.
    ///
    /// # Safety
    ///
    /// - [`Self::native_bundle_state`] must be `Some`.
    /// - `f` may only set a pipeline, bind groups, immediates, vertex and index buffers, and draw.
    pub unsafe fn record_bundle<E>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<(), E>,
    ) -> Option<NativeBundle> {
        let bundle = NativeBundle::new(&self.device).ok()?;
        // Bundles only run in passes with their attachment formats, sample count and view mask. For
        // a single subpass that makes the render passes compatible, whichever one is named here.
        let inheritance = vk::CommandBufferInheritanceInfo::default()
            .render_pass(self.pass.raw)
            .subpass(0);
        let begin_info = vk::CommandBufferBeginInfo::default()
            .flags(
                vk::CommandBufferUsageFlags::RENDER_PASS_CONTINUE
                    | vk::CommandBufferUsageFlags::SIMULTANEOUS_USE,
            )
            .inheritance_info(&inheritance);
        unsafe {
            self.device
                .raw
                .begin_command_buffer(bundle.raw, &begin_info)
        }
        .ok()?;

        let recorded = {
            let redirect = Redirect::new(self, bundle.raw);
            let encoder = &mut *redirect.encoder;
            unsafe {
                encoder
                    .pass
                    .dynamic
                    .emit(&encoder.device.raw, encoder.active)
            };
            f(encoder)
        };

        unsafe { self.device.raw.end_command_buffer(bundle.raw) }.ok()?;
        recorded.ok()?;
        Some(bundle)
    }

    /// Execute a recorded bundle. The pipeline, bind groups, immediates, and vertex and index
    /// buffers are undefined afterwards.
    ///
    /// # Safety
    ///
    /// - [`Self::native_bundle_state`] must equal the state the bundle was recorded for.
    /// - The open render pass must be compatible with the one the bundle was recorded in.
    /// - The resources the bundle uses must live until this encoder's command buffers are reset.
    pub unsafe fn execute_bundle(&mut self, bundle: &Arc<NativeBundle>) {
        unsafe {
            self.device
                .raw
                .cmd_execute_commands(self.active, &[bundle.raw])
        };
        self.pass.dynamic_lost = true;
        self.executed_bundles.push(Arc::clone(bundle));
    }

    /// Restore the dynamic state if a native bundle lost it. Every draw after a bundle needs a new
    /// pipeline first, so this is called there.
    pub(super) unsafe fn restore_dynamic_state(&mut self) {
        if core::mem::take(&mut self.pass.dynamic_lost) {
            unsafe { self.pass.dynamic.emit(&self.device.raw, self.active) };
        }
    }
}
