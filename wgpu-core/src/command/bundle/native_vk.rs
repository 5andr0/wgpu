//! Render bundles as Vulkan secondary command buffers (see `wgpu_hal::vulkan::NativeBundle`).

use alloc::{sync::Arc, vec::Vec};

use super::{ArcRenderCommand as Cmd, RenderBundle};
use crate::{
    binding_model::BindGroup,
    lock::{rank, Mutex},
    resource::{Buffer, RawResourceAccess as _},
    snatch::SnatchGuard,
    FastHashSet,
};

/// Bundles with fewer commands are replayed. Measured on RADV: recording shorter ones saves no frame
/// time in scenes made of many short bundles.
const MIN_COMMANDS: usize = 96;
/// A bundle is recorded at this execution with the same dynamic state. Short-lived bundles, and
/// states that change every frame, would never earn back the recording.
const RECORD_AT_USE: u32 = 3;
/// The dynamic states remembered per bundle.
const MAX_VARIANTS: usize = 4;
/// A variant not used for this many executions of its bundle makes room for a new one.
const STALE_AFTER: u64 = 64;

struct Variant {
    state: hal::vulkan::DynamicState,
    uses: u32,
    last_used: u64,
    native: Option<Arc<hal::vulkan::NativeBundle>>,
}

#[derive(Default)]
struct State {
    /// Whether a secondary command buffer can hold this bundle; decided at the first execution.
    recordable: Option<bool>,
    executions: u64,
    variants: Vec<Variant>,
    /// What a recording uses and `destroy` can invalidate.
    groups: Vec<Arc<BindGroup>>,
    buffers: Vec<Arc<Buffer>>,
    /// The snatch epoch at which all of these were last found alive.
    validated: Option<u64>,
}

pub(super) struct NativeVk(Mutex<State>);

impl Default for NativeVk {
    fn default() -> Self {
        Self(Mutex::new(rank::RENDER_BUNDLE_NATIVE, State::default()))
    }
}

impl core::fmt::Debug for NativeVk {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Without locking: the state may be locked by this thread.
        f.debug_struct("NativeVk").finish_non_exhaustive()
    }
}

impl State {
    /// Count a use of `state` and return its variant's index, or `None` if there is no room.
    fn use_variant(&mut self, state: hal::vulkan::DynamicState) -> Option<usize> {
        self.executions += 1;
        let now = self.executions;
        let index = match self.variants.iter().position(|v| v.state == state) {
            Some(index) => index,
            None => {
                let variant = Variant {
                    state,
                    uses: 0,
                    last_used: now,
                    native: None,
                };
                if self.variants.len() < MAX_VARIANTS {
                    self.variants.push(variant);
                    self.variants.len() - 1
                } else {
                    let (index, oldest) = self
                        .variants
                        .iter_mut()
                        .enumerate()
                        .min_by_key(|(_, v)| v.last_used)?;
                    if now - oldest.last_used <= STALE_AFTER {
                        return None;
                    }
                    *oldest = variant;
                    index
                }
            }
        };
        let variant = &mut self.variants[index];
        variant.uses = variant.uses.saturating_add(1);
        variant.last_used = now;
        Some(index)
    }

    /// Replay this bundle from now on. Encoders keep the recordings they executed alive.
    fn give_up(&mut self) {
        *self = Self {
            recordable: Some(false),
            ..Self::default()
        };
    }

    fn collect_resources(&mut self, commands: &[Cmd]) {
        let mut seen = FastHashSet::default();
        for command in commands {
            match command {
                Cmd::SetBindGroup {
                    bind_group: Some(group),
                    ..
                } => {
                    if seen.insert(Arc::as_ptr(group) as *const ()) {
                        self.groups.push(group.clone());
                    }
                }
                Cmd::SetIndexBuffer { buffer, .. }
                | Cmd::SetVertexBuffer {
                    buffer: Some(buffer),
                    ..
                } => {
                    if seen.insert(Arc::as_ptr(buffer) as *const ()) {
                        self.buffers.push(buffer.clone());
                    }
                }
                _ => {}
            }
        }
    }

    /// Whether nothing the recordings use was destroyed. Destroying needs the exclusive snatch
    /// lock, which advances the epoch, so an unchanged epoch means nothing was.
    fn resources_alive(&mut self, snatch_guard: &SnatchGuard) -> bool {
        let epoch = crate::snatch::epoch1253();
        if self.validated == Some(epoch) {
            return true;
        }
        let alive = self.groups.iter().all(|g| g.try_raw(snatch_guard).is_ok())
            && self.buffers.iter().all(|b| b.try_raw(snatch_guard).is_ok());
        if alive {
            self.validated = Some(epoch);
        }
        alive
    }
}

/// Commands a secondary command buffer can hold. Indirect draws are left out because their
/// validation is set up per execution.
fn recordable(commands: &[Cmd]) -> bool {
    commands.len() >= MIN_COMMANDS
        && commands.iter().all(|command| {
            matches!(
                command,
                Cmd::SetBindGroup { .. }
                    | Cmd::SetPipeline(_)
                    | Cmd::SetIndexBuffer { .. }
                    | Cmd::SetVertexBuffer { .. }
                    | Cmd::SetImmediate { .. }
                    | Cmd::Draw { .. }
                    | Cmd::DrawIndexed { .. }
            )
        })
}

impl RenderBundle {
    /// Execute this bundle as a secondary command buffer, recording it first when it is due.
    ///
    /// Returns `false`, with nothing encoded, if the bundle has to be replayed. That includes a
    /// destroyed resource, so that the replay reports the error.
    pub(super) unsafe fn execute_native_vk(
        &self,
        raw: &mut dyn hal::DynCommandEncoder,
        indirect_draw_validation_resources: &mut crate::indirect_validation::DrawResources,
        indirect_draw_validation_batcher: &mut crate::indirect_validation::DrawBatcher,
        snatch_guard: &SnatchGuard,
    ) -> bool {
        let Some(encoder) = raw
            .as_any_mut()
            .downcast_mut::<hal::vulkan::CommandEncoder>()
        else {
            return false;
        };
        let Some(dynamic_state) = encoder.native_bundle_state() else {
            return false;
        };

        let mut state = self.native_vk.0.lock();
        let commands = &self.base.commands;
        if !*state.recordable.get_or_insert_with(|| recordable(commands)) {
            return false;
        }
        let Some(index) = state.use_variant(dynamic_state) else {
            return false;
        };

        if state.variants[index].native.is_none() {
            if state.variants[index].uses < RECORD_AT_USE {
                return false;
            }
            let recorded = unsafe {
                encoder.record_bundle(|encoder| {
                    self.execute_commands(
                        encoder,
                        indirect_draw_validation_resources,
                        indirect_draw_validation_batcher,
                        snatch_guard,
                    )
                })
            };
            let Some(native) = recorded else {
                state.give_up();
                return false;
            };
            if state.groups.is_empty() && state.buffers.is_empty() {
                state.collect_resources(commands);
            }
            state.variants[index].native = Some(Arc::new(native));
        }

        if !state.resources_alive(snatch_guard) {
            state.give_up();
            return false;
        }
        if let Some(native) = &state.variants[index].native {
            unsafe { encoder.execute_bundle(native) };
        }
        true
    }
}
