//! d2r bundles1253 (local authored patch, diagnostic only): time spent inside the hal
//! command-encoder calls on the calling thread, so a host can split `CommandEncoder::finish`
//! into wgpu-core work and backend (hal + driver) recording. Off unless [`set_enabled`] is
//! called; while off every hook is one relaxed atomic load.
use core::cell::Cell;
use core::sync::atomic::{AtomicBool, Ordering};

/// Time slots (TSC ticks). [`ALL`] is the sum of every hooked call.
pub const ALL: usize = 0;
/// `end_encoding` (D3D12: `Close`).
pub const CLOSE: usize = 1;
/// `draw*` calls, including the backend's deferred root / vertex-buffer flush.
pub const DRAW: usize = 2;
/// `set_bind_group`.
pub const BIND: usize = 3;
/// `set_render_pipeline` / `set_compute_pipeline`.
pub const PIPELINE: usize = 4;
/// `set_vertex_buffer` / `set_index_buffer`.
pub const BUFFERS: usize = 5;
/// `begin_render_pass` / `end_render_pass` / compute pass begin and end.
pub const PASS: usize = 6;
/// `transition_buffers` / `transition_textures`.
pub const BARRIER: usize = 7;
/// `begin_encoding`.
pub const BEGIN: usize = 8;
/// Every other hooked call (copies, clears, queries, viewport, dispatch, markers).
pub const OTHER: usize = 9;
pub const SLOTS: usize = 10;

/// Count slots.
pub const N_DRAWS: usize = 0;
pub const N_BINDS: usize = 1;
pub const N_PIPELINES: usize = 2;
pub const N_BUFFERS: usize = 3;
/// Root parameters written by the backend (D3D12: SetGraphicsRoot* / SetComputeRoot* calls).
pub const N_ROOT_SETS: usize = 4;
/// Barrier entries handed to `transition_*`.
pub const N_BARRIERS: usize = 5;
pub const COUNTS: usize = 6;

static ON: AtomicBool = AtomicBool::new(false);

std::thread_local! {
    static TIME: [Cell<u64>; SLOTS] = const { [const { Cell::new(0) }; SLOTS] };
    static COUNT: [Cell<u64>; COUNTS] = const { [const { Cell::new(0) }; COUNTS] };
}

/// Turns the hooks on or off for every thread.
pub fn set_enabled(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// The tick source of the time slots (x86_64: TSC; elsewhere nanoseconds).
#[inline(always)]
pub fn ticks() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: RDTSC has no preconditions on x86_64.
        unsafe { core::arch::x86_64::_rdtsc() }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        EPOCH
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_nanos() as u64
            | 1
    }
}

/// Start of a hooked call: 0 while off.
#[inline(always)]
pub fn begin() -> u64 {
    if ON.load(Ordering::Relaxed) {
        ticks()
    } else {
        0
    }
}

/// End of a hooked call started with [`begin`].
#[inline(always)]
pub fn end(slot: usize, t0: u64) {
    if t0 != 0 {
        let d = ticks().wrapping_sub(t0);
        TIME.with(|t| {
            t[slot].set(t[slot].get() + d);
            if slot != ALL {
                t[ALL].set(t[ALL].get() + d);
            }
        });
    }
}

/// Adds `n` to a count slot (while on).
#[inline(always)]
pub fn count(slot: usize, n: u64) {
    if ON.load(Ordering::Relaxed) {
        COUNT.with(|c| c[slot].set(c[slot].get() + n));
    }
}

/// The calling thread's slots since the last take, then zeroed.
pub fn take() -> ([u64; SLOTS], [u64; COUNTS]) {
    let t = TIME.with(|t| core::array::from_fn(|i| t[i].replace(0)));
    let c = COUNT.with(|c| core::array::from_fn(|i| c[i].replace(0)));
    (t, c)
}

/// wgpu-core phase slots (TSC ticks unless named N_*), filled by the patched wgpu-core through
/// [`CoreSpan`] / [`core_add`]; they overlap each other and the hal slots (a span includes the hal
/// calls made inside it).
/// Whole `CommandEncoder::finish`.
pub const C_FINISH: usize = 0;
/// Waiting for the encoder data mutex and the device snatch lock (read) in `finish`.
pub const C_LOCK: usize = 1;
/// `encode_render_pass` (every render pass of the encoder).
pub const C_RPASS: usize = 2;
/// `execute_bundle`: tracker insert, device and target compatibility checks.
pub const C_B_PRE: usize = 3;
/// `execute_bundle`: buffer memory init actions.
pub const C_B_BUFINIT: usize = 4;
/// `execute_bundle`: texture memory init actions.
pub const C_B_TEXINIT: usize = 5;
/// `execute_bundle`: `RenderBundle::execute` (replay or native bundle, hal included).
pub const C_B_EXEC: usize = 6;
/// `execute_bundle`: `merge_render_bundle` into the pass usage scope.
pub const C_B_MERGE: usize = 7;
/// `insert_barriers_from_scope` (every caller).
pub const C_BARRIERS: usize = 8;
/// Count: render bundles executed.
pub const C_N_BUNDLES: usize = 9;
/// Count: texture memory init actions registered by executed bundles.
pub const C_N_TEXINIT: usize = 10;
/// hal D3D12 `begin_encoding`: `ID3D12GraphicsCommandList::Reset` of a pooled list.
pub const C_HAL_LIST_RESET: usize = 11;
/// hal D3D12 `begin_encoding`: `CreateCommandList` (no pooled list left).
pub const C_HAL_LIST_CREATE: usize = 12;
/// hal D3D12 `begin_encoding`: `SetName` of the list (encoder label).
pub const C_HAL_LIST_NAME: usize = 13;
/// Count: hal `begin_encoding` calls.
pub const C_N_BEGIN: usize = 14;
/// Count: lists created by `begin_encoding`.
pub const C_N_CREATE: usize = 15;
pub const CORE_SLOTS: usize = 16;

/// In-run A/B of the wgpu-core validation cuts 3 and 4 (bundles1253): while set, executions use
/// every init action of a render bundle (no dedup) and native bundles check every resource (no
/// epoch skip). Only honoured when the process was started with `D2R_VALIDATION_AB1253`.
static VALIDATION_CUTS_OFF: AtomicBool = AtomicBool::new(false);

/// See [`VALIDATION_CUTS_OFF`]; set by the viewer at frame start.
pub fn set_validation_cuts_off1253(off: bool) {
    VALIDATION_CUTS_OFF.store(off, Ordering::Relaxed);
}

/// See [`VALIDATION_CUTS_OFF`].
pub fn validation_cuts_off1253() -> bool {
    VALIDATION_CUTS_OFF.load(Ordering::Relaxed)
}

std::thread_local! {
    static CORE: [Cell<u64>; CORE_SLOTS] = const { [const { Cell::new(0) }; CORE_SLOTS] };
}

/// Adds `v` to a core slot of the calling thread (while on).
#[inline(always)]
pub fn core_add(slot: usize, v: u64) {
    if ON.load(Ordering::Relaxed) {
        CORE.with(|c| c[slot].set(c[slot].get() + v));
    }
}

/// Ends a core span started with [`begin`].
#[inline(always)]
pub fn core_end(slot: usize, t0: u64) {
    if t0 != 0 {
        let d = ticks().wrapping_sub(t0);
        CORE.with(|c| c[slot].set(c[slot].get() + d));
    }
}

/// Times its scope into a core slot (while on).
#[derive(Debug)]
pub struct CoreSpan {
    slot: usize,
    t0: u64,
}

impl CoreSpan {
    #[inline(always)]
    pub fn new(slot: usize) -> Self {
        Self { slot, t0: begin() }
    }
}

impl Drop for CoreSpan {
    #[inline(always)]
    fn drop(&mut self) {
        core_end(self.slot, self.t0);
    }
}

/// The calling thread's core slots since the last take, then zeroed.
pub fn take_core() -> [u64; CORE_SLOTS] {
    CORE.with(|c| core::array::from_fn(|i| c[i].replace(0)))
}
