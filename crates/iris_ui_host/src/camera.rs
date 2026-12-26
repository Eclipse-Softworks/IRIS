//! Native live camera capture (Windows Media Foundation via dynamic Win32 loading)
//! with deterministic synthetic tactical sensor fallback and fast grid downsampling.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::neural::{
    spawn_neural_worker, write_neural_snapshot_to_buf, NeuralBus, NeuralFrameSnapshot,
    OrtPoseEngine,
};

pub const CAM_MODE_OFFLINE: i32 = 0;
pub const CAM_MODE_LIVE: i32 = 1;
pub const CAM_MODE_SYNTHETIC: i32 = 2;

pub const CAM_TINT_RGB: i32 = 0;
pub const CAM_TINT_NVG: i32 = 1;
pub const CAM_TINT_FLIR: i32 = 2;
pub const CAM_TINT_SLATE: i32 = 3;

pub const MAX_SIM_TARGETS: usize = 6;

#[derive(Debug, Clone, Copy, Default)]
pub struct SimTargetSpec {
    pub nx: f32,
    pub ny: f32,
    pub radius: f32,
    pub alive: bool,
    pub hit_flash: u8,
    pub archetype: u8,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CameraTelemetry {
    pub seq: u64,
    pub sampled_seq: u64,
    pub overwritten_frames: u64,
    pub capture_age_us: u64,
    pub interval_us: u64,
    pub width: u32,
    pub height: u32,
    pub mode: i32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VisionStepResult {
    pub seq: u64,
    pub capture_age_us: u64,
    pub overwritten_frames: u64,
    pub energy_milli: u64,
}

#[derive(Debug, Clone)]
pub struct CameraFrameSnapshot {
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    pub rgba: Vec<u8>,
    pub mode: i32,
    pub device_name: String,
}

#[derive(Debug, Clone)]
pub struct CameraInfo {
    pub width: u32,
    pub height: u32,
    pub mode: i32,
    pub seq: u64,
    pub device_name: String,
}

pub(crate) struct CameraSharedState {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) seq: u64,
    sampled_seq: u64,
    overwritten_frames: u64,
    unconsumed: bool,
    captured_at: Instant,
    interval_us_ema: u64,
    pub(crate) rgba: Vec<u8>,
    pub(crate) mode: i32,
    device_name: String,
    sim_targets: [SimTargetSpec; MAX_SIM_TARGETS],
    sim_dirty: bool,
    sim_dirty_mask: u8,
    sim_external: bool,
    sim_backdrop: Vec<u8>,
    sim_backdrop_dims: (u32, u32),
    neural_bus: Option<Arc<NeuralBus>>,
}

impl CameraSharedState {
    fn new(width: u32, height: u32, mode: i32, device_name: String) -> Self {
        let mut sim_targets = [SimTargetSpec::default(); MAX_SIM_TARGETS];
        sim_targets[0] = SimTargetSpec {
            nx: 0.28,
            ny: 0.38,
            radius: 0.055,
            alive: true,
            hit_flash: 0,
            archetype: 0,
        };
        sim_targets[1] = SimTargetSpec {
            nx: 0.68,
            ny: 0.56,
            radius: 0.048,
            alive: true,
            hit_flash: 0,
            archetype: 0,
        };
        Self {
            width,
            height,
            seq: 0,
            sampled_seq: 0,
            overwritten_frames: 0,
            unconsumed: false,
            captured_at: Instant::now(),
            interval_us_ema: 33_333,
            rgba: vec![0; (width as usize) * (height as usize) * 4],
            mode,
            device_name,
            sim_targets,
            sim_dirty: true,
            sim_dirty_mask: 0,
            sim_external: false,
            sim_backdrop: Vec::new(),
            sim_backdrop_dims: (0, 0),
            neural_bus: None,
        }
    }

    fn record_frame_produced(&mut self) {
        if self.unconsumed {
            self.overwritten_frames = self.overwritten_frames.saturating_add(1);
        }
        let elapsed_us = self.captured_at.elapsed().as_micros().min(1_000_000) as u64;
        if elapsed_us > 0 && self.seq > 0 {
            self.interval_us_ema = (self.interval_us_ema * 7 + elapsed_us) / 8;
        }
        self.captured_at = Instant::now();
        self.seq = self.seq.wrapping_add(1);
        self.unconsumed = true;
        if self.mode == CAM_MODE_LIVE {
            if let Some(ref bus) = self.neural_bus {
                bus.notify_frame(self.seq);
            }
        }
    }

    fn mark_frame_consumed(&mut self) {
        self.sampled_seq = self.seq;
        self.unconsumed = false;
    }
}

struct CameraSession {
    shared: Arc<Mutex<CameraSharedState>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    /// Started by the first call that asks for detections: other programs that
    /// use a camera need neither ONNX Runtime nor the model.
    neural: OnceLock<(Arc<NeuralBus>, Option<JoinHandle<()>>)>,
}

impl CameraSession {
    fn neural_bus(&self, cam_id: i64) -> &NeuralBus {
        let (bus, _) = self.neural.get_or_init(|| {
            let ready = OrtPoseEngine::global().is_some();
            let bus = NeuralBus::new(if ready { 1 } else { -1 });
            if let Ok(mut guard) = self.shared.lock() {
                guard.neural_bus = Some(Arc::clone(&bus));
                bus.notify_frame(guard.seq);
            }
            let worker = ready.then(|| {
                spawn_neural_worker(
                    cam_id,
                    Arc::clone(&self.shared),
                    Arc::clone(&self.stop),
                    Arc::clone(&bus),
                )
            });
            (bus, worker.flatten())
        });
        bus
    }
}

impl Drop for CameraSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let neural = self.neural.take();
        if let Some((bus, _)) = &neural {
            bus.notify_stop();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        if let Some((_, Some(handle))) = neural {
            let _ = handle.join();
        }
    }
}

pub struct CameraManager {
    next_id: i64,
    sessions: HashMap<i64, CameraSession>,
}

impl Default for CameraManager {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraManager {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            sessions: HashMap::new(),
        }
    }

    pub fn open(
        &mut self,
        device_index: i64,
        req_w: u32,
        req_h: u32,
        synthetic_only: bool,
    ) -> Result<i64, String> {
        let w = req_w.clamp(160, 1920);
        let h = req_h.clamp(120, 1080);
        let id = self.next_id;
        self.next_id += 1;

        let shared = Arc::new(Mutex::new(CameraSharedState::new(
            640,
            360,
            CAM_MODE_SYNTHETIC,
            "IRIS Tactical Sim Feed".to_owned(),
        )));

        // Synchronously render one initial frame so immediate headless queries always see valid data.
        render_synthetic_frame(&shared, 0.0);

        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        let shared_w = Arc::clone(&shared);
        let stop_w = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name(format!("iris-cam-{id}"))
            .spawn(move || {
                run_camera_worker(device_index, w, h, synthetic_only, shared_w, stop_w, tx);
            })
            .map_err(|e| format!("failed to spawn camera worker thread: {e}"))?;

        let _ = rx.recv_timeout(Duration::from_millis(7500));

        self.sessions.insert(
            id,
            CameraSession {
                shared,
                stop,
                worker: Some(handle),
                neural: OnceLock::new(),
            },
        );
        Ok(id)
    }

    pub fn close(&mut self, cam_id: i64) -> bool {
        self.sessions.remove(&cam_id).is_some()
    }

    pub fn info(&self, cam_id: i64) -> Option<CameraInfo> {
        let sess = self.sessions.get(&cam_id)?;
        let guard = sess.shared.lock().ok()?;
        Some(CameraInfo {
            width: guard.width,
            height: guard.height,
            mode: guard.mode,
            seq: guard.seq,
            device_name: guard.device_name.clone(),
        })
    }

    pub fn telemetry(&self, cam_id: i64) -> Option<CameraTelemetry> {
        let sess = self.sessions.get(&cam_id)?;
        let guard = sess.shared.lock().ok()?;
        Some(CameraTelemetry {
            seq: guard.seq,
            sampled_seq: guard.sampled_seq,
            overwritten_frames: guard.overwritten_frames,
            capture_age_us: guard
                .captured_at
                .elapsed()
                .as_micros()
                .min(i64::MAX as u128) as u64,
            interval_us: guard.interval_us_ema,
            width: guard.width,
            height: guard.height,
            mode: guard.mode,
        })
    }

    /// Copy the latest decoded ONNX human pose detections for `cam_id` into `out_buf`.
    pub fn neural_dets(
        &self,
        cam_id: i64,
        mirror: bool,
        wait_ms: u64,
        out_buf: &mut [u8],
    ) -> Option<usize> {
        let sess = self.sessions.get(&cam_id)?;
        let (mode, target_seq) = {
            let guard = sess.shared.lock().ok()?;
            (guard.mode, guard.seq)
        };
        if mode != CAM_MODE_LIVE {
            let empty = NeuralFrameSnapshot::default();
            let _ = write_neural_snapshot_to_buf(&empty, mirror, out_buf);
            return Some(0);
        }
        let snap = sess.neural_bus(cam_id).read_snapshot(wait_ms, target_seq);
        Some(write_neural_snapshot_to_buf(&snap, mirror, out_buf))
    }

    pub fn set_sim_target(&self, cam_id: i64, slot: usize, spec: SimTargetSpec) -> bool {
        let Some(sess) = self.sessions.get(&cam_id) else {
            return false;
        };
        let Ok(mut guard) = sess.shared.lock() else {
            return false;
        };
        if slot >= MAX_SIM_TARGETS {
            return false;
        }
        let bit = 1u8 << slot;
        if guard.unconsumed && (guard.sim_dirty_mask & bit) != 0 {
            guard.overwritten_frames = guard.overwritten_frames.saturating_add(1);
        }
        if !guard.sim_dirty {
            let elapsed_us = guard.captured_at.elapsed().as_micros().min(1_000_000) as u64;
            if elapsed_us > 0 && guard.seq > 0 {
                guard.interval_us_ema = (guard.interval_us_ema * 7 + elapsed_us) / 8;
            }
            guard.captured_at = Instant::now();
        }
        guard.sim_targets[slot] = spec;
        guard.sim_dirty = true;
        guard.sim_dirty_mask |= bit;
        guard.sim_external = true;
        guard.seq = guard.seq.wrapping_add(1);
        guard.unconsumed = true;
        true
    }

    /// Invoke `f` while borrowing the latest `RGBA8` frame directly with zero intermediate copy.
    pub fn with_latest_frame<R>(
        &self,
        cam_id: i64,
        f: impl FnOnce(u32, u32, &[u8]) -> R,
    ) -> Option<R> {
        let sess = self.sessions.get(&cam_id)?;
        let mut guard = sess.shared.lock().ok()?;
        ensure_synthetic_fresh(&mut guard);
        let w = guard.width;
        let h = guard.height;
        let total = (w as usize) * (h as usize) * 4;
        if w == 0 || h == 0 || guard.rgba.len() < total {
            return None;
        }
        Some(f(w, h, &guard.rgba[..total]))
    }

    /// Downsample latest frame into `out_buf` (`grid_w * grid_h * 4` straight RGBA8) and return `seq`.
    pub fn sample_grid(
        &self,
        cam_id: i64,
        grid_w: u32,
        grid_h: u32,
        mirror: bool,
        out_buf: &mut [u8],
    ) -> Option<u64> {
        let gw = grid_w.clamp(4, 512) as usize;
        let gh = grid_h.clamp(4, 512) as usize;
        let need = gw * gh * 4;
        if out_buf.len() < need {
            return None;
        }
        let sess = self.sessions.get(&cam_id)?;
        let mut guard = sess.shared.lock().ok()?;
        ensure_synthetic_fresh(&mut guard);
        let sw = guard.width as usize;
        let sh = guard.height as usize;
        let stride = sw * 4;
        if sw == 0 || sh == 0 || guard.rgba.len() < sh * stride {
            return None;
        }
        average_into_grid(
            &guard.rgba,
            (sw, sh),
            (gw, gh),
            mirror,
            &mut out_buf[..need],
        );
        guard.mark_frame_consumed();
        Some(guard.seq)
    }

    /// Downsample latest frame into `out_rgba` and compute per-cell human cues
    /// (`[luma, skin_u8, edge_u8, vert_bias_u8]`) in `out_cues`.
    /// Returns `(seq, capture_age_us, overwritten_frames)`.
    pub fn analyze_human_grid(
        &self,
        cam_id: i64,
        grid_w: u32,
        grid_h: u32,
        mirror: bool,
        out_rgba: &mut [u8],
        out_cues: &mut [u8],
    ) -> Option<(u64, u64, u64)> {
        let gw = grid_w.clamp(4, 512) as usize;
        let gh = grid_h.clamp(4, 512) as usize;
        let need = gw * gh * 4;
        if out_rgba.len() < need || out_cues.len() < need {
            return None;
        }
        let sess = self.sessions.get(&cam_id)?;
        let mut guard = sess.shared.lock().ok()?;
        ensure_synthetic_fresh(&mut guard);
        let sw = guard.width as usize;
        let sh = guard.height as usize;
        let stride = sw * 4;
        if sw == 0 || sh == 0 || guard.rgba.len() < sh * stride {
            return None;
        }
        let age_us = guard
            .captured_at
            .elapsed()
            .as_micros()
            .min(i64::MAX as u128) as u64;
        let rgba = &guard.rgba;
        downsample_rgba_and_cues(rgba, sw, sh, gw, gh, mirror, out_rgba, out_cues);
        guard.mark_frame_consumed();
        Some((guard.seq, age_us, guard.overwritten_frames))
    }

    /// Single-call Aegis CV step: downsamples frame, applies protected-mask exposure-compensated
    /// background model + salience, and writes 16x9 tile summaries into `meta_tiles`.
    #[allow(clippy::too_many_arguments)]
    pub fn step_vision_field(
        &self,
        cam_id: i64,
        packed_cfg: i64,
        out_rgba: &mut [u8],
        out_cues: &mut [u8],
        bg_sal_mask: &mut [u8],
        meta_tiles: &mut [u8],
    ) -> Option<VisionStepResult> {
        let gw = (packed_cfg & 0xFFFF).clamp(4, 512) as usize;
        let gh = ((packed_cfg >> 16) & 0xFFFF).clamp(4, 512) as usize;
        let mirror = ((packed_cfg >> 32) & 1) != 0;
        let mode = ((packed_cfg >> 33) & 0x7) as u8;
        let bg_ready = ((packed_cfg >> 36) & 1) != 0;

        let cells = gw * gh;
        let rgba_need = cells * 4;
        if out_rgba.len() < rgba_need
            || out_cues.len() < rgba_need
            || bg_sal_mask.len() < cells * 3
            || meta_tiles.len() < 64 + 144 * 8
        {
            return None;
        }

        let sess = self.sessions.get(&cam_id)?;
        let mut guard = sess.shared.lock().ok()?;
        ensure_synthetic_fresh(&mut guard);
        let sw = guard.width as usize;
        let sh = guard.height as usize;
        let stride = sw * 4;
        if sw == 0 || sh == 0 || guard.rgba.len() < sh * stride {
            return None;
        }
        let age_us = guard
            .captured_at
            .elapsed()
            .as_micros()
            .min(i64::MAX as u128) as u64;
        downsample_rgba_and_cues(&guard.rgba, sw, sh, gw, gh, mirror, out_rgba, out_cues);
        guard.mark_frame_consumed();
        let seq = guard.seq;
        let overwritten = guard.overwritten_frames;
        drop(guard);

        let (bg_sal, mask_rest) = bg_sal_mask.split_at_mut(cells * 2);
        let (bg, sal) = bg_sal.split_at_mut(cells);
        let mask = &mut mask_rest[..cells];

        apply_protected_mask(mask, gw, gh, bg_ready, meta_tiles);
        let shift = compute_global_luma_shift(&out_cues[..rgba_need], bg, mask, cells, bg_ready);
        let energy_sum = update_salience_and_bg(
            &out_rgba[..rgba_need],
            &out_cues[..rgba_need],
            bg,
            sal,
            mask,
            cells,
            bg_ready,
            shift,
            mode,
        );
        if gw == 96 && gh == 54 {
            populate_16x9_tiles(
                &out_rgba[..rgba_need],
                &out_cues[..rgba_need],
                sal,
                meta_tiles,
            );
        }
        let denom = (cells as u64).saturating_mul(64).max(1);
        let energy_milli = energy_sum.saturating_mul(1000) / denom;
        Some(VisionStepResult {
            seq,
            capture_age_us: age_us,
            overwritten_frames: overwritten,
            energy_milli: energy_milli.min(1000),
        })
    }

    /// Copy the latest frame directly into a renderer scratch buffer with optional mirror + optical tint.
    pub fn write_tinted_premul(
        &self,
        cam_id: i64,
        mirror: bool,
        tint_mode: i32,
        out_premul: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        let sess = self.sessions.get(&cam_id)?;
        let mut guard = sess.shared.lock().ok()?;
        ensure_synthetic_fresh(&mut guard);
        let w = guard.width;
        let h = guard.height;
        let sw = w as usize;
        let sh = h as usize;
        let total = sw * sh * 4;
        if w == 0 || h == 0 || guard.rgba.len() < total {
            return None;
        }
        out_premul.resize(total, 255);
        if !mirror && tint_mode == CAM_TINT_RGB {
            out_premul.copy_from_slice(&guard.rgba[..total]);
            return Some((w, h));
        }
        for y in 0..sh {
            let row_off = y * sw * 4;
            for x in 0..sw {
                let sx = if mirror { sw - 1 - x } else { x };
                let soff = row_off + sx * 4;
                let doff = row_off + x * 4;
                let [tr, tg, tb] = apply_sensor_tint(
                    guard.rgba[soff],
                    guard.rgba[soff + 1],
                    guard.rgba[soff + 2],
                    tint_mode,
                );
                out_premul[doff] = tr;
                out_premul[doff + 1] = tg;
                out_premul[doff + 2] = tb;
                out_premul[doff + 3] = 255;
            }
        }
        Some((w, h))
    }
}

const fn build_nvg_lut() -> [[u8; 3]; 256] {
    let mut table = [[0u8; 3]; 256];
    let mut i = 0usize;
    while i < 256 {
        let luma = i as u32;
        let raw_boost = luma * 115 / 100;
        let boost = if raw_boost > 255 { 255 } else { raw_boost } as u8;
        table[i] = [(luma * 16 / 100) as u8, boost, (luma * 42 / 100) as u8];
        i += 1;
    }
    table
}

const fn build_flir_lut() -> [[u8; 3]; 256] {
    let mut table = [[0u8; 3]; 256];
    let mut i = 0usize;
    while i < 256 {
        let luma = i as u32;
        table[i] = if luma < 72 {
            let t = luma * 255 / 72;
            [
                (12 + t * 28 / 255) as u8,
                (18 + t * 52 / 255) as u8,
                (48 + t * 120 / 255) as u8,
            ]
        } else if luma < 156 {
            let t = (luma - 72) * 255 / 84;
            [
                (40 + t * 185 / 255) as u8,
                (70 + t * 48 / 255) as u8,
                (168 - t * 120 / 255) as u8,
            ]
        } else {
            let t = (luma - 156) * 255 / 99;
            let r = 225 + t * 30 / 255;
            let g = 118 + t * 134 / 255;
            let b = 48 + t * 195 / 255;
            [
                if r > 255 { 255 } else { r } as u8,
                if g > 255 { 255 } else { g } as u8,
                if b > 255 { 255 } else { b } as u8,
            ]
        };
        i += 1;
    }
    table
}

const fn build_slate_lut() -> [[u8; 3]; 256] {
    let mut table = [[0u8; 3]; 256];
    let mut i = 0usize;
    while i < 256 {
        let luma = i as u32;
        table[i] = [(luma * 68 / 100) as u8, (luma * 86 / 100) as u8, i as u8];
        i += 1;
    }
    table
}

const NVG_LUT: [[u8; 3]; 256] = build_nvg_lut();
const FLIR_LUT: [[u8; 3]; 256] = build_flir_lut();
const SLATE_LUT: [[u8; 3]; 256] = build_slate_lut();

#[inline(always)]
pub(crate) fn apply_sensor_tint(r: u8, g: u8, b: u8, tint_mode: i32) -> [u8; 3] {
    match tint_mode {
        CAM_TINT_NVG => {
            let luma = ((r as usize * 77 + g as usize * 150 + b as usize * 29) >> 8) & 0xFF;
            NVG_LUT[luma]
        }
        CAM_TINT_FLIR => {
            let luma = ((r as usize * 77 + g as usize * 150 + b as usize * 29) >> 8) & 0xFF;
            FLIR_LUT[luma]
        }
        CAM_TINT_SLATE => {
            let luma = ((r as usize * 77 + g as usize * 150 + b as usize * 29) >> 8) & 0xFF;
            SLATE_LUT[luma]
        }
        _ => [r, g, b],
    }
}

/// Shrink an RGBA picture to `grid` cells, each the mean of all the pixels that
/// it covers. A camera's noise differs from pixel to pixel, so the more of them
/// count, the less of it is left.
fn average_into_grid(
    rgba: &[u8],
    (sw, sh): (usize, usize),
    (gw, gh): (usize, usize),
    mirror: bool,
    out: &mut [u8],
) {
    // At least one pixel for each cell, also when the picture is the smaller one.
    let span = |i: usize, cells: usize, size: usize| {
        let from = i * size / cells;
        (from, ((i + 1) * size / cells).max(from + 1).min(size))
    };
    let columns: Vec<_> = (0..gw).map(|x| span(x, gw, sw)).collect();
    let mut sums = vec![[0u32; 3]; gw];
    for gy in 0..gh {
        let (y0, y1) = span(gy, gh, sh);
        sums.fill([0; 3]);
        for row in rgba.chunks_exact(sw * 4).take(y1).skip(y0) {
            for (sum, &(x0, x1)) in sums.iter_mut().zip(&columns) {
                for pixel in row[x0 * 4..x1 * 4].as_chunks::<4>().0 {
                    for (part, &v) in sum.iter_mut().zip(pixel) {
                        *part += u32::from(v);
                    }
                }
            }
        }
        for (gx, (sum, &(x0, x1))) in sums.iter().zip(&columns).enumerate() {
            let n = ((x1 - x0) * (y1 - y0)) as u32;
            let at = (gy * gw + if mirror { gw - 1 - gx } else { gx }) * 4;
            for (k, &part) in sum.iter().enumerate() {
                out[at + k] = ((part + n / 2) / n) as u8;
            }
            out[at + 3] = 255;
        }
    }
}

#[inline]
fn luma_u8(r: u8, g: u8, b: u8) -> i32 {
    (77 * (r as i32) + 150 * (g as i32) + 29 * (b as i32)) >> 8
}

#[inline]
fn skin_score_u8(r: u8, g: u8, b: u8) -> u8 {
    let ri = r as i32;
    let gi = g as i32;
    let bi = b as i32;
    if ri < gi - 4 || ri <= bi {
        return 0;
    }
    let y = luma_u8(r, g, b);
    if !(24..=246).contains(&y) {
        return 0;
    }
    let cb = 128 + ((-43 * ri - 85 * gi + 128 * bi) >> 8);
    let cr = 128 + ((128 * ri - 107 * gi - 21 * bi) >> 8);
    if !(72..=128).contains(&cb) || !(132..=182).contains(&cr) || cr - cb < 12 {
        return 0;
    }
    let dist = (cb - 105).abs() + (cr - 153).abs();
    (255 - dist * 4).clamp(48, 255) as u8
}

#[allow(clippy::too_many_arguments)]
fn downsample_rgba_and_cues(
    rgba: &[u8],
    sw: usize,
    sh: usize,
    gw: usize,
    gh: usize,
    mirror: bool,
    out_rgba: &mut [u8],
    out_cues: &mut [u8],
) {
    let stride = sw * 4;
    for gy in 0..gh {
        let y0 = (gy * sh) / gh;
        let y1 = (((gy + 1) * sh) / gh).max(y0 + 1).min(sh);
        let span_y = y1 - y0;
        let sy_a = y0 + span_y / 4;
        let sy_b = (y0 + (span_y * 3) / 4).min(sh - 1);
        let row_a = sy_a * stride;
        let row_b = sy_b * stride;
        for gx in 0..gw {
            let src_gx = if mirror { gw - 1 - gx } else { gx };
            let x0 = (src_gx * sw) / gw;
            let x1 = (((src_gx + 1) * sw) / gw).max(x0 + 1).min(sw);
            let span_x = x1 - x0;
            let sx_a = x0 + span_x / 4;
            let sx_b = (x0 + (span_x * 3) / 4).min(sw - 1);
            let p00 = row_a + sx_a * 4;
            let p01 = row_a + sx_b * 4;
            let p10 = row_b + sx_a * 4;
            let p11 = row_b + sx_b * 4;

            let sr = rgba[p00] as u32 + rgba[p01] as u32 + rgba[p10] as u32 + rgba[p11] as u32;
            let sg = rgba[p00 + 1] as u32
                + rgba[p01 + 1] as u32
                + rgba[p10 + 1] as u32
                + rgba[p11 + 1] as u32;
            let sb = rgba[p00 + 2] as u32
                + rgba[p01 + 2] as u32
                + rgba[p10 + 2] as u32
                + rgba[p11 + 2] as u32;

            let dst = (gy * gw + gx) * 4;
            out_rgba[dst] = (sr >> 2) as u8;
            out_rgba[dst + 1] = (sg >> 2) as u8;
            out_rgba[dst + 2] = (sb >> 2) as u8;
            out_rgba[dst + 3] = 255;

            let l00 = luma_u8(rgba[p00], rgba[p00 + 1], rgba[p00 + 2]);
            let l01 = luma_u8(rgba[p01], rgba[p01 + 1], rgba[p01 + 2]);
            let l10 = luma_u8(rgba[p10], rgba[p10 + 1], rgba[p10 + 2]);
            let l11 = luma_u8(rgba[p11], rgba[p11 + 1], rgba[p11 + 2]);
            let luma_avg = ((l00 + l01 + l10 + l11) >> 2).min(255) as u8;

            let skin_hits = skin_score_u8(rgba[p00], rgba[p00 + 1], rgba[p00 + 2]) as u32
                + skin_score_u8(rgba[p01], rgba[p01 + 1], rgba[p01 + 2]) as u32
                + skin_score_u8(rgba[p10], rgba[p10 + 1], rgba[p10 + 2]) as u32
                + skin_score_u8(rgba[p11], rgba[p11 + 1], rgba[p11 + 2]) as u32;
            let skin_avg = (skin_hits >> 2).min(255) as u8;

            let hx = ((l01 - l00).abs() + (l11 - l10).abs()) >> 1;
            let vy = ((l10 - l00).abs() + (l11 - l01).abs()) >> 1;
            let edge_u8 = ((hx + vy) * 2).min(255) as u8;
            let bias = (128 + (hx - vy).clamp(-127, 127)) as u8;

            out_cues[dst] = luma_avg;
            out_cues[dst + 1] = skin_avg;
            out_cues[dst + 2] = edge_u8;
            out_cues[dst + 3] = bias;
        }
    }
}

fn apply_protected_mask(mask: &mut [u8], gw: usize, gh: usize, bg_ready: bool, meta_tiles: &[u8]) {
    mask.fill(0);
    if !bg_ready || meta_tiles.len() < 64 {
        return;
    }
    let count_raw = i64::from_le_bytes(meta_tiles[0..8].try_into().unwrap_or([0; 8]));
    let n_boxes = count_raw.clamp(0, 7) as usize;
    for k in 0..n_boxes {
        let start = (k + 1) * 8;
        let b = i64::from_le_bytes(meta_tiles[start..start + 8].try_into().unwrap_or([0; 8]));
        let x0 = (b & 0xFF).clamp(0, (gw - 1) as i64) as usize;
        let y0 = ((b >> 8) & 0xFF).clamp(0, (gh - 1) as i64) as usize;
        let x1 = ((b >> 16) & 0xFF).clamp(0, (gw - 1) as i64) as usize;
        let y1 = ((b >> 24) & 0xFF).clamp(0, (gh - 1) as i64) as usize;
        if x0 <= x1 && y0 <= y1 {
            for py in y0..=y1 {
                let row = py * gw;
                mask[row + x0..=row + x1].fill(1);
            }
        }
    }
}

fn compute_global_luma_shift(
    cues: &[u8],
    bg: &[u8],
    mask: &[u8],
    cells: usize,
    bg_ready: bool,
) -> i32 {
    if !bg_ready {
        return 0;
    }
    let mut sum = 0i64;
    let mut cnt = 0i64;
    let mut idx = 0usize;
    while idx < cells {
        if mask[idx] == 0 {
            sum += cues[idx * 4] as i64 - bg[idx] as i64;
            cnt += 1;
        }
        idx += 2;
    }
    if cnt > 0 {
        (sum / cnt) as i32
    } else {
        0
    }
}

#[allow(clippy::too_many_arguments)]
fn update_salience_and_bg(
    rgba: &[u8],
    cues: &[u8],
    bg: &mut [u8],
    sal: &mut [u8],
    mask: &[u8],
    cells: usize,
    bg_ready: bool,
    global_shift: i32,
    mode: u8,
) -> u64 {
    let mut energy_sum = 0u64;
    for idx in 0..cells {
        let base = idx * 4;
        let r = rgba[base] as i32;
        let g = rgba[base + 1] as i32;
        let b = rgba[base + 2] as i32;
        let luma = cues[base] as i32;
        let skin = cues[base + 1] as i32;
        let edge = cues[base + 2] as i32;
        let prev_bg = if bg_ready { bg[idx] as i32 } else { luma };
        let comp_diff = ((luma - global_shift) - prev_bg).abs();
        let chroma = r.max(g).max(b) - r.min(g).min(b);
        let color_sal = chroma + if luma > 135 { (luma - 135) * 2 } else { 0 };
        let raw = match mode {
            0 => comp_diff * 2 + (edge * 3) / 4 + skin / 2,
            1 => comp_diff * 3,
            2 => color_sal,
            _ => comp_diff * 2 + color_sal,
        };
        let clamped = raw.clamp(0, 255) as u8;
        sal[idx] = clamped;
        energy_sum += clamped as u64;
        bg[idx] = if !bg_ready {
            cues[base]
        } else if mask[idx] != 0 {
            bg[idx]
        } else {
            let alpha = if clamped > 44 { 3 } else { 14 };
            ((prev_bg * (256 - alpha) + luma * alpha) >> 8).clamp(0, 255) as u8
        };
    }
    energy_sum
}

fn populate_16x9_tiles(rgba: &[u8], cues: &[u8], sal: &[u8], meta_tiles: &mut [u8]) {
    const GW: usize = 96;
    const GH: usize = 54;
    for ty in 0..9usize {
        for tx in 0..16usize {
            let ox0 = (tx * 6).saturating_sub(1);
            let ox1 = (tx * 6 + 7).min(GW);
            let oy0 = (ty * 6).saturating_sub(1);
            let oy1 = (ty * 6 + 7).min(GH);
            let mut skin_sum = 0u32;
            let mut sx = 0u32;
            let mut sy = 0u32;
            let mut w_sum = 0u32;
            let mut ocnt = 0u32;
            for py in oy0..oy1 {
                for px in ox0..ox1 {
                    let idx = py * GW + px;
                    let sk = cues[idx * 4 + 1] as u32;
                    let sl = sal[idx] as u32;
                    skin_sum += sk;
                    ocnt += 1;
                    if sk > 24 || sl > 40 {
                        let w = sk + (sl >> 1);
                        w_sum += w;
                        sx += (px as u32) * w;
                        sy += (py as u32) * w;
                    }
                }
            }
            let skin_denom = ((ocnt * 3) / 4).max(1);
            let skin_avg = (skin_sum / skin_denom).min(255) as u8;
            let cx_u8 = sx
                .checked_div(w_sum)
                .map_or((tx * 6 + 3).min(95) as u8, |v| v.min(95) as u8);
            let cy_u8 = sy
                .checked_div(w_sum)
                .map_or((ty * 6 + 3).min(53) as u8, |v| v.min(53) as u8);

            let mut edge_sum = 0u32;
            let mut sal_sum = 0u32;
            let mut sal_peak = 0u8;
            let mut luma_sum = 0u32;
            let mut chroma_sum = 0u32;
            for py in ty * 6..ty * 6 + 6 {
                for px in tx * 6..tx * 6 + 6 {
                    let idx = py * GW + px;
                    let base = idx * 4;
                    let s = sal[idx];
                    sal_peak = sal_peak.max(s);
                    sal_sum += s as u32;
                    luma_sum += cues[base] as u32;
                    edge_sum += cues[base + 2] as u32;
                    let r = rgba[base] as u32;
                    let g = rgba[base + 1] as u32;
                    let b = rgba[base + 2] as u32;
                    chroma_sum += r.max(g).max(b) - r.min(g).min(b);
                }
            }
            let off = 64 + (ty * 16 + tx) * 8;
            meta_tiles[off] = skin_avg;
            meta_tiles[off + 1] = (edge_sum / 36).min(255) as u8;
            meta_tiles[off + 2] = (sal_sum / 36).min(255) as u8;
            meta_tiles[off + 3] = sal_peak;
            meta_tiles[off + 4] = cx_u8;
            meta_tiles[off + 5] = cy_u8;
            meta_tiles[off + 6] = (luma_sum / 36).min(255) as u8;
            meta_tiles[off + 7] = (chroma_sum / 36).min(255) as u8;
        }
    }
}

fn ensure_synthetic_fresh(guard: &mut CameraSharedState) {
    if guard.mode == CAM_MODE_SYNTHETIC && guard.sim_dirty {
        let w = guard.width;
        let h = guard.height;
        let specs = guard.sim_targets;
        paint_synthetic_rgba_fast(
            w,
            h,
            &specs,
            &mut guard.sim_backdrop,
            &mut guard.sim_backdrop_dims,
            &mut guard.rgba,
        );
        guard.sim_dirty = false;
        guard.sim_dirty_mask = 0;
    }
}

fn render_synthetic_frame(shared: &Arc<Mutex<CameraSharedState>>, elapsed: f64) {
    let Ok(mut guard) = shared.lock() else {
        return;
    };
    let w = guard.width;
    let h = guard.height;
    let specs = guard.sim_targets;
    let mut anim_specs = specs;
    for (idx, t) in anim_specs.iter_mut().enumerate() {
        if t.alive && t.radius <= 0.001 {
            let phase = elapsed * 0.8 + (idx as f64) * 1.4;
            t.nx = 0.5 + 0.25 * (phase.cos() as f32);
            t.ny = 0.5 + 0.18 * ((phase * 1.3).sin() as f32);
            t.radius = 0.05;
        }
    }
    let g = &mut *guard;
    paint_synthetic_rgba_fast(
        w,
        h,
        &anim_specs,
        &mut g.sim_backdrop,
        &mut g.sim_backdrop_dims,
        &mut g.rgba,
    );
    g.sim_dirty = false;
    g.sim_dirty_mask = 0;
    g.record_frame_produced();
}

fn paint_synthetic_rgba_fast(
    w: u32,
    h: u32,
    targets: &[SimTargetSpec; MAX_SIM_TARGETS],
    backdrop: &mut Vec<u8>,
    backdrop_dims: &mut (u32, u32),
    out: &mut Vec<u8>,
) {
    let sw = w as usize;
    let sh = h as usize;
    let need = sw * sh * 4;
    if *backdrop_dims != (w, h) || backdrop.len() != need {
        backdrop.resize(need, 255);
        let hf = h as f32;
        for y in 0..sh {
            let yf = (y as f32) / hf;
            let scan = if y % 4 == 0 { 4u8 } else { 0u8 };
            let grid_y = y % 45 == 0;
            let row_off = y * sw * 4;
            for x in 0..sw {
                let hash =
                    ((x as u64).wrapping_mul(73_856_093) ^ (y as u64).wrapping_mul(19_349_663)) & 3;
                let grid_hit = grid_y || x % 64 == 0;
                let off = row_off + x * 4;
                backdrop[off] = 14 + scan + (hash as u8) + if grid_hit { 8 } else { 0 };
                backdrop[off + 1] =
                    22 + ((yf * 16.0) as u8) + scan + (hash as u8) + if grid_hit { 12 } else { 0 };
                backdrop[off + 2] =
                    34 + ((yf * 24.0) as u8) + scan + (hash as u8) + if grid_hit { 18 } else { 0 };
                backdrop[off + 3] = 255;
            }
        }
        *backdrop_dims = (w, h);
    }

    if out.len() != need {
        out.resize(need, 255);
    }
    out.copy_from_slice(backdrop);
    let wf = w as f32;
    let hf = h as f32;

    // Draw actors first, then foreground occluders (`archetype == 9`) on top.
    for pass in 0..2 {
        for spec in targets {
            let is_occ = spec.archetype == 9;
            if (pass == 0 && is_occ) || (pass == 1 && !is_occ) {
                continue;
            }
            if !spec.alive && spec.hit_flash == 0 {
                continue;
            }
            if is_occ {
                paint_occluder_column(sw, sh, wf, spec, out);
            } else if spec.archetype >= 1 && spec.archetype <= 4 {
                paint_human_silhouette(sw, sh, wf, hf, spec, out);
            } else {
                paint_drone_silhouette(sw, sh, wf, hf, spec, out);
            }
        }
    }
}

fn paint_occluder_column(sw: usize, sh: usize, wf: f32, spec: &SimTargetSpec, out: &mut [u8]) {
    let cx = spec.nx.clamp(0.05, 0.95) * wf;
    let half_w = (spec.radius.clamp(0.03, 0.25) * wf * 0.55).max(12.0);
    let min_x = (cx - half_w).floor().max(0.0) as usize;
    let max_x = ((cx + half_w).ceil() as usize + 1).min(sw);
    for y in 0..sh {
        let row_off = y * sw * 4;
        for x in min_x..max_x {
            let off = row_off + x * 4;
            let edge = x == min_x || x + 1 >= max_x;
            out[off] = if edge { 42 } else { 24 };
            out[off + 1] = if edge { 52 } else { 30 };
            out[off + 2] = if edge { 68 } else { 42 };
            out[off + 3] = 255;
        }
    }
}

fn human_palette(archetype: u8) -> ([u8; 3], [u8; 3], [u8; 3]) {
    match archetype {
        1 => ([212, 162, 132], [36, 108, 224], [74, 86, 104]),
        2 => ([178, 122, 92], [205, 52, 64], [176, 150, 110]),
        3 => ([226, 180, 148], [34, 168, 112], [32, 48, 92]),
        _ => ([142, 94, 68], [224, 152, 38], [54, 58, 66]),
    }
}

fn paint_human_silhouette(
    sw: usize,
    sh: usize,
    wf: f32,
    hf: f32,
    spec: &SimTargetSpec,
    out: &mut [u8],
) {
    let (skin, shirt, pants) = human_palette(spec.archetype);
    let cx = spec.nx.clamp(0.03, 0.97) * wf;
    let cy = spec.ny.clamp(0.08, 0.92) * hf;
    let h_px = (spec.radius.clamp(0.03, 0.25) * hf * 3.8).max(36.0);
    let top = cy - h_px * 0.5;
    let head_cy = top + h_px * 0.16;
    let head_rx = (h_px * 0.11).max(4.0);
    let head_ry = (h_px * 0.14).max(5.0);
    let shoulder_half = (h_px * 0.22).max(9.0);
    let pants_half = (h_px * 0.17).max(7.0);
    let min_x = (cx - shoulder_half * 1.15).floor().max(0.0) as usize;
    let max_x = ((cx + shoulder_half * 1.15).ceil() as usize + 1).min(sw);
    let min_y = top.floor().max(0.0) as usize;
    let max_y = ((cy + h_px * 0.5).ceil() as usize + 1).min(sh);

    for y in min_y..max_y {
        let yf = y as f32;
        let v = (yf - top) / h_px;
        let row_off = y * sw * 4;
        for x in min_x..max_x {
            let dx = (x as f32) - cx;
            let off = row_off + x * 4;
            let hnx = dx / head_rx;
            let hny = (yf - head_cy) / head_ry;
            let head_d2 = hnx * hnx + hny * hny;
            if head_d2 <= 1.0 {
                let shade = 1.0 - 0.14 * head_d2;
                let rgb = if hny < -0.52 {
                    [44, 34, 28]
                } else {
                    [
                        ((skin[0] as f32) * shade) as u8,
                        ((skin[1] as f32) * shade) as u8,
                        ((skin[2] as f32) * shade) as u8,
                    ]
                };
                out[off] = rgb[0];
                out[off + 1] = rgb[1];
                out[off + 2] = rgb[2];
                continue;
            }
            if (0.28..=0.35).contains(&v) && dx.abs() <= h_px * 0.058 {
                out[off] = skin[0];
                out[off + 1] = skin[1];
                out[off + 2] = skin[2];
            } else if (0.33..=0.68).contains(&v) {
                let slope = if v < 0.42 {
                    0.38 + (v - 0.33) * 6.8
                } else {
                    1.0
                };
                let lim = shoulder_half * slope.min(1.0);
                if dx.abs() <= lim {
                    let edge_shade = if dx.abs() > lim * 0.84 { 0.82 } else { 1.0 };
                    out[off] = ((shirt[0] as f32) * edge_shade) as u8;
                    out[off + 1] = ((shirt[1] as f32) * edge_shade) as u8;
                    out[off + 2] = ((shirt[2] as f32) * edge_shade) as u8;
                }
            } else if (0.68..=1.0).contains(&v) && dx.abs() <= pants_half {
                let gap = v > 0.78 && dx.abs() < h_px * 0.022;
                if !gap {
                    out[off] = pants[0];
                    out[off + 1] = pants[1];
                    out[off + 2] = pants[2];
                }
            }
        }
    }
}

fn paint_drone_silhouette(
    sw: usize,
    sh: usize,
    wf: f32,
    hf: f32,
    spec: &SimTargetSpec,
    out: &mut [u8],
) {
    let cx = spec.nx.clamp(0.05, 0.95) * wf;
    let cy = spec.ny.clamp(0.08, 0.92) * hf;
    let rad_px = (spec.radius.clamp(0.02, 0.25) * hf).max(8.0);
    let max_r = if spec.hit_flash > 0 {
        rad_px * 1.9
    } else {
        rad_px * 1.35
    };
    let min_x = (cx - max_r).floor().max(0.0) as usize;
    let max_x = ((cx + max_r).ceil() as usize + 1).min(sw);
    let min_y = (cy - max_r).floor().max(0.0) as usize;
    let max_y = ((cy + max_r).ceil() as usize + 1).min(sh);

    for y in min_y..max_y {
        let dy = (y as f32) - cy;
        let row_off = y * sw * 4;
        for x in min_x..max_x {
            let dx = (x as f32) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let off = row_off + x * 4;
            if spec.hit_flash > 0 && dist <= rad_px * 1.8 {
                let fade = (1.0 - dist / (rad_px * 1.8)).clamp(0.0, 1.0);
                let intensity = ((spec.hit_flash as f32) / 255.0) * fade;
                out[off] = (out[off] as f32 + 255.0 * intensity).min(255.0) as u8;
                out[off + 1] = (out[off + 1] as f32 + 195.0 * intensity).min(255.0) as u8;
                out[off + 2] = (out[off + 2] as f32 + 95.0 * intensity).min(255.0) as u8;
            }
            if spec.alive {
                if dist <= rad_px * 0.42 {
                    out[off] = 250;
                    out[off + 1] = 110;
                    out[off + 2] = 68;
                } else if dist <= rad_px {
                    let body = (1.0 - (dist / rad_px)).clamp(0.0, 1.0);
                    out[off] = (120.0 + 125.0 * body).min(255.0) as u8;
                    out[off + 1] = (200.0 + 50.0 * body).min(255.0) as u8;
                    out[off + 2] = (240.0 + 15.0 * body).min(255.0) as u8;
                } else if dy.abs() <= rad_px * 0.22 && dx.abs() <= rad_px * 1.32 {
                    out[off] = 180;
                    out[off + 1] = 235;
                    out[off + 2] = 255;
                }
            }
        }
    }
}

fn run_camera_worker(
    device_index: i64,
    req_w: u32,
    req_h: u32,
    synthetic_only: bool,
    shared: Arc<Mutex<CameraSharedState>>,
    stop: Arc<AtomicBool>,
    ready_tx: std::sync::mpsc::SyncSender<()>,
) {
    #[cfg(target_os = "windows")]
    let mut signaled = false;

    #[cfg(target_os = "windows")]
    if !synthetic_only {
        match win_mf::capture_loop(device_index, req_w, req_h, &shared, &stop, || {
            if !signaled {
                signaled = true;
                let _ = ready_tx.try_send(());
            }
        }) {
            Ok(()) => return,
            Err(msg) => {
                if let Some(mf_count) = msg
                    .strip_prefix("MF_OUT_OF_RANGE:")
                    .and_then(|s| s.parse::<i64>().ok())
                {
                    if device_index == mf_count
                        && usb_phone::capture_loop(&shared, &stop, &ready_tx).is_ok()
                    {
                        return;
                    }
                }
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    let _ = (device_index, req_w, req_h, synthetic_only);

    let _ = ready_tx.try_send(());
    let start = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let external = shared.lock().map(|g| g.sim_external).unwrap_or(false);
        if !external {
            render_synthetic_frame(&shared, start.elapsed().as_secs_f64());
        }
        thread::sleep(Duration::from_millis(33));
    }
}

#[cfg(target_os = "windows")]
mod win_mf {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use super::{CameraSharedState, CAM_MODE_LIVE};

    type Hresult = i32;

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Guid {
        d1: u32,
        d2: u16,
        d3: u16,
        d4: [u8; 8],
    }

    const fn guid(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Guid {
        Guid { d1, d2, d3, d4 }
    }

    const COINIT_MULTITHREADED: u32 = 0x0;
    const S_OK: Hresult = 0;
    const S_FALSE: Hresult = 1;
    const RPC_E_CHANGED_MODE: Hresult = -2147417850; // 0x80010106

    const MF_SDK_VERSION: u32 = 0x2;
    const MF_API_VERSION: u32 = 0x0070;
    const MF_VERSION: u32 = (MF_SDK_VERSION << 16) | MF_API_VERSION;
    const MFSTARTUP_NOSOCKET: u32 = 1;
    const MF_SOURCE_READER_FIRST_VIDEO_STREAM: u32 = 0xFFFF_FFFC;
    const MF_SOURCE_READERF_ERROR: u32 = 0x0000_0001;
    const MF_SOURCE_READERF_ENDOFSTREAM: u32 = 0x0000_0002;
    const MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED: u32 = 0x0000_0020;

    // Exact Media Foundation GUIDs verified against UCRT64 mfapi.h / mfidl.h / mfreadwrite.h.
    const MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE: Guid = guid(
        0xc60a_c5fe,
        0x252a,
        0x478f,
        [0xa0, 0xef, 0xbc, 0x8f, 0xa5, 0xf7, 0xca, 0xd3],
    );
    const MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID: Guid = guid(
        0x8ac3_587a,
        0x4ae7,
        0x42d8,
        [0x99, 0xe0, 0x0a, 0x60, 0x13, 0xee, 0xf9, 0x0f],
    );
    const MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME: Guid = guid(
        0x60d0_e559,
        0x52f8,
        0x4fa2,
        [0xbb, 0xce, 0xac, 0xdb, 0x34, 0xa8, 0xec, 0x01],
    );
    const IID_IMF_MEDIA_SOURCE: Guid = guid(
        0x279a_808d,
        0xaec7,
        0x40c8,
        [0x9c, 0x6b, 0xa6, 0xb4, 0x92, 0xc7, 0x8a, 0x66],
    );
    const MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING: Guid = guid(
        0xfb39_4f3d,
        0xccf1,
        0x42ee,
        [0xbb, 0xb3, 0xf9, 0xb8, 0x45, 0xd5, 0x68, 0x1d],
    );
    const MF_MT_MAJOR_TYPE: Guid = guid(
        0x48eb_a18e,
        0xf8c9,
        0x4687,
        [0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f],
    );
    const MF_MT_SUBTYPE: Guid = guid(
        0xf7e3_4c9a,
        0x42e8,
        0x4714,
        [0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5],
    );
    const MF_MT_FRAME_SIZE: Guid = guid(
        0x1652_c33d,
        0xd6b2,
        0x4012,
        [0xb8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xa3, 0x7d],
    );
    const MF_MT_DEFAULT_STRIDE: Guid = guid(
        0x644b_4e48,
        0x1e02,
        0x4516,
        [0xb0, 0xeb, 0xc0, 0x1c, 0xa9, 0xd4, 0x9a, 0xc6],
    );
    const MF_MEDIA_TYPE_VIDEO: Guid = guid(
        0x7364_6976,
        0x0000,
        0x0010,
        [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
    );
    const MF_VIDEO_FORMAT_RGB32: Guid = guid(
        22,
        0x0000,
        0x0010,
        [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
    );
    const MF_VIDEO_FORMAT_YUY2: Guid = guid(
        u32::from_le_bytes(*b"YUY2"),
        0x0000,
        0x0010,
        [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
    );
    const MF_VIDEO_FORMAT_NV12: Guid = guid(
        u32::from_le_bytes(*b"NV12"),
        0x0000,
        0x0010,
        [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
    );

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lp_lib_file_name: *const u8) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    struct LibGuard(*mut c_void);

    impl LibGuard {
        fn open(name: &[u8]) -> Option<Self> {
            // SAFETY: Caller passes NUL-terminated ASCII DLL name.
            let h = unsafe { LoadLibraryA(name.as_ptr()) };
            if h.is_null() {
                None
            } else {
                Some(Self(h))
            }
        }

        fn sym(&self, proc_name: &[u8]) -> Option<*const c_void> {
            // SAFETY: `self.0` is a valid module handle and `proc_name` is NUL-terminated ASCII.
            let p = unsafe { GetProcAddress(self.0, proc_name.as_ptr()) };
            if p.is_null() {
                None
            } else {
                Some(p)
            }
        }
    }

    impl Drop for LibGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Paired with a successful `LoadLibraryA`.
                unsafe {
                    let _ = FreeLibrary(self.0);
                }
            }
        }
    }

    struct ComGuard(bool);

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: Resolved via live ole32 or skipped on RPC_E_CHANGED_MODE.
                if let Some(ole) = LibGuard::open(b"ole32.dll\0") {
                    if let Some(p) = ole.sym(b"CoUninitialize\0") {
                        let f: unsafe extern "system" fn() = unsafe { std::mem::transmute(p) };
                        unsafe { f() };
                    }
                }
            }
        }
    }

    struct MfGuard {
        shutdown: unsafe extern "system" fn() -> Hresult,
        active: bool,
    }

    impl Drop for MfGuard {
        fn drop(&mut self) {
            if self.active {
                // SAFETY: Paired with a successful `MFStartup` while `mfplat.dll` stays loaded.
                unsafe {
                    let _ = (self.shutdown)();
                }
            }
        }
    }

    struct ComPtr(*mut c_void);

    impl ComPtr {
        fn as_ptr(&self) -> *mut c_void {
            self.0
        }

        unsafe fn vtable(&self) -> *const *const c_void {
            // SAFETY: Valid COM object begins with a pointer to its vtable.
            unsafe { *(self.0 as *const *const *const c_void) }
        }
    }

    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Every `IUnknown` COM pointer puts `Release` at vtable slot 2.
                unsafe {
                    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                        std::mem::transmute(*self.vtable().add(2));
                    let _ = release(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    struct CoTaskMemGuard(*mut c_void, unsafe extern "system" fn(*mut c_void));

    impl Drop for CoTaskMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Pointer returned by COM allocator (`CoTaskMemAlloc`).
                unsafe { (self.1)(self.0) };
                self.0 = ptr::null_mut();
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PixelFmt {
        Rgb32,
        Yuy2,
        Nv12,
    }

    struct FormatSpec {
        w: u32,
        h: u32,
        stride: i32,
        fmt: PixelFmt,
    }

    pub fn capture_loop<F: FnMut()>(
        device_index: i64,
        req_w: u32,
        req_h: u32,
        shared: &Arc<Mutex<CameraSharedState>>,
        stop: &Arc<AtomicBool>,
        mut on_live: F,
    ) -> Result<(), String> {
        let ole32 = LibGuard::open(b"ole32.dll\0").ok_or("ole32.dll missing")?;
        let mfplat = LibGuard::open(b"mfplat.dll\0").ok_or("mfplat.dll missing")?;
        let mf = LibGuard::open(b"mf.dll\0").ok_or("mf.dll missing")?;
        let mfreadwrite = LibGuard::open(b"mfreadwrite.dll\0").ok_or("mfreadwrite.dll missing")?;

        let co_init: unsafe extern "system" fn(*mut c_void, u32) -> Hresult =
            unsafe { std::mem::transmute(ole32.sym(b"CoInitializeEx\0").ok_or("CoInitializeEx")?) };
        let co_task_free: unsafe extern "system" fn(*mut c_void) =
            unsafe { std::mem::transmute(ole32.sym(b"CoTaskMemFree\0").ok_or("CoTaskMemFree")?) };

        let mf_startup: unsafe extern "system" fn(u32, u32) -> Hresult =
            unsafe { std::mem::transmute(mfplat.sym(b"MFStartup\0").ok_or("MFStartup")?) };
        let mf_shutdown: unsafe extern "system" fn() -> Hresult =
            unsafe { std::mem::transmute(mfplat.sym(b"MFShutdown\0").ok_or("MFShutdown")?) };
        let mf_create_attrs: unsafe extern "system" fn(*mut *mut c_void, u32) -> Hresult = unsafe {
            std::mem::transmute(
                mfplat
                    .sym(b"MFCreateAttributes\0")
                    .ok_or("MFCreateAttributes")?,
            )
        };
        let mf_create_mt: unsafe extern "system" fn(*mut *mut c_void) -> Hresult = unsafe {
            std::mem::transmute(
                mfplat
                    .sym(b"MFCreateMediaType\0")
                    .ok_or("MFCreateMediaType")?,
            )
        };
        let mf_enum_sources: unsafe extern "system" fn(
            *mut c_void,
            *mut *mut *mut c_void,
            *mut u32,
        ) -> Hresult = unsafe {
            std::mem::transmute(
                mf.sym(b"MFEnumDeviceSources\0")
                    .ok_or("MFEnumDeviceSources")?,
            )
        };
        let mf_create_reader: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *mut *mut c_void,
        ) -> Hresult = unsafe {
            std::mem::transmute(
                mfreadwrite
                    .sym(b"MFCreateSourceReaderFromMediaSource\0")
                    .ok_or("MFCreateSourceReaderFromMediaSource")?,
            )
        };

        // SAFETY: Initializing COM on this capture worker thread.
        let co_hr = unsafe { co_init(ptr::null_mut(), COINIT_MULTITHREADED) };
        let _com_guard = if co_hr == S_OK || co_hr == S_FALSE {
            ComGuard(true)
        } else if co_hr == RPC_E_CHANGED_MODE {
            ComGuard(false)
        } else {
            return Err(format!("CoInitializeEx failed: 0x{:08x}", co_hr as u32));
        };

        // SAFETY: Start Windows Media Foundation after COM init.
        let mf_hr = unsafe { mf_startup(MF_VERSION, MFSTARTUP_NOSOCKET) };
        if mf_hr < 0 {
            return Err(format!("MFStartup failed: 0x{:08x}", mf_hr as u32));
        }
        let _mf_guard = MfGuard {
            shutdown: mf_shutdown,
            active: true,
        };

        // Enumerate video capture devices.
        let mut enum_raw = ptr::null_mut();
        let hr = unsafe { mf_create_attrs(&mut enum_raw, 1) };
        if hr < 0 || enum_raw.is_null() {
            return Err("MFCreateAttributes failed".to_owned());
        }
        let enum_attrs = ComPtr(enum_raw);
        unsafe {
            let set_guid: unsafe extern "system" fn(
                *mut c_void,
                *const Guid,
                *const Guid,
            ) -> Hresult = std::mem::transmute(*enum_attrs.vtable().add(24));
            let hr = set_guid(
                enum_attrs.as_ptr(),
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            );
            if hr < 0 {
                return Err(format!("SetGUID vidcap failed: 0x{:08x}", hr as u32));
            }
        }

        let mut raw_list: *mut *mut c_void = ptr::null_mut();
        let mut count: u32 = 0;
        let hr = unsafe { mf_enum_sources(enum_attrs.as_ptr(), &mut raw_list, &mut count) };
        if hr < 0 || count == 0 || raw_list.is_null() {
            if !raw_list.is_null() {
                unsafe { co_task_free(raw_list as *mut c_void) };
            }
            return Err("MF_OUT_OF_RANGE:0".to_owned());
        }

        // Own every IMFActivate pointer in `activates` so none leak on early exit.
        let mut activates = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            activates.push(ComPtr(unsafe { *raw_list.add(i) }));
        }
        unsafe { co_task_free(raw_list as *mut c_void) };

        if device_index < 0 {
            return Err("negative device_index".to_owned());
        }
        if (device_index as usize) >= activates.len() {
            return Err(format!("MF_OUT_OF_RANGE:{}", activates.len()));
        }
        let chosen_idx = device_index as usize;
        let activate = &activates[chosen_idx];
        let device_name = read_friendly_name(activate, co_task_free);

        let mut source_raw = ptr::null_mut();
        let hr = unsafe {
            let act_obj: unsafe extern "system" fn(
                *mut c_void,
                *const Guid,
                *mut *mut c_void,
            ) -> Hresult = std::mem::transmute(*activate.vtable().add(33));
            act_obj(activate.as_ptr(), &IID_IMF_MEDIA_SOURCE, &mut source_raw)
        };
        if hr < 0 || source_raw.is_null() {
            return Err(format!("ActivateObject failed: 0x{:08x}", hr as u32));
        }
        let media_source = ComPtr(source_raw);

        // Create source reader with video processing enabled so MF handles YUV->RGB32 conversion cleanly.
        let mut rd_attr_raw = ptr::null_mut();
        let hr = unsafe { mf_create_attrs(&mut rd_attr_raw, 1) };
        if hr < 0 || rd_attr_raw.is_null() {
            return Err("MFCreateAttributes reader failed".to_owned());
        }
        let reader_attrs = ComPtr(rd_attr_raw);
        unsafe {
            let set_u32: unsafe extern "system" fn(*mut c_void, *const Guid, u32) -> Hresult =
                std::mem::transmute(*reader_attrs.vtable().add(21));
            let _ = set_u32(
                reader_attrs.as_ptr(),
                &MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
                1,
            );
        }

        let mut reader_raw = ptr::null_mut();
        let hr = unsafe {
            mf_create_reader(
                media_source.as_ptr(),
                reader_attrs.as_ptr(),
                &mut reader_raw,
            )
        };
        if hr < 0 || reader_raw.is_null() {
            return Err(format!(
                "MFCreateSourceReaderFromMediaSource failed: 0x{:08x}",
                hr as u32
            ));
        }
        let reader = ComPtr(reader_raw);

        let mut spec = negotiate_media_type(&reader, mf_create_mt, req_w, req_h)?;
        let (init_w, init_h) = if spec.w >= 960 && spec.h >= 540 {
            (spec.w / 2, spec.h / 2)
        } else {
            (spec.w, spec.h)
        };
        {
            if let Ok(mut guard) = shared.lock() {
                guard.width = init_w;
                guard.height = init_h;
                guard.mode = CAM_MODE_LIVE;
                guard.device_name = device_name;
                guard
                    .rgba
                    .resize((init_w as usize) * (init_h as usize) * 4, 255);
            }
        }

        let read_sample: unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            *mut u32,
            *mut u32,
            *mut i64,
            *mut *mut c_void,
        ) -> Hresult = unsafe { std::mem::transmute(*reader.vtable().add(9)) };

        let mut staging: Vec<u8> = Vec::with_capacity((init_w as usize) * (init_h as usize) * 4);
        let mut got_first = false;
        let mut null_spins = 0u32;
        while !stop.load(Ordering::Acquire) {
            let mut actual_idx = 0u32;
            let mut stream_flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample_raw = ptr::null_mut();
            let hr = unsafe {
                read_sample(
                    reader.as_ptr(),
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM,
                    0,
                    &mut actual_idx,
                    &mut stream_flags,
                    &mut timestamp,
                    &mut sample_raw,
                )
            };
            if hr < 0
                || (stream_flags & (MF_SOURCE_READERF_ERROR | MF_SOURCE_READERF_ENDOFSTREAM)) != 0
            {
                if !got_first {
                    return Err(format!("ReadSample stream failure: 0x{:08x}", hr as u32));
                }
                break;
            }
            if (stream_flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED) != 0 {
                if let Ok(updated) = read_current_format(&reader) {
                    spec = updated;
                }
            }
            if sample_raw.is_null() {
                null_spins += 1;
                if !got_first && null_spins > 60 {
                    return Err("timed out waiting for first webcam frame".to_owned());
                }
                thread::sleep(Duration::from_millis(8));
                continue;
            }
            let sample = ComPtr(sample_raw);
            if let Ok((out_w, out_h)) = decode_sample_to_buf(&sample, &spec, &mut staging) {
                if let Ok(mut guard) = shared.lock() {
                    guard.width = out_w;
                    guard.height = out_h;
                    std::mem::swap(&mut guard.rgba, &mut staging);
                    guard.record_frame_produced();
                }
                if !got_first {
                    got_first = true;
                    on_live();
                }
            }
        }
        on_live();
        Ok(())
    }

    fn read_friendly_name(
        activate: &ComPtr,
        co_task_free: unsafe extern "system" fn(*mut c_void),
    ) -> String {
        let mut wide_ptr: *mut u16 = ptr::null_mut();
        let mut wide_len: u32 = 0;
        let hr = unsafe {
            let get_alloc_str: unsafe extern "system" fn(
                *mut c_void,
                *const Guid,
                *mut *mut u16,
                *mut u32,
            ) -> Hresult = std::mem::transmute(*activate.vtable().add(13));
            get_alloc_str(
                activate.as_ptr(),
                &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
                &mut wide_ptr,
                &mut wide_len,
            )
        };
        if hr >= 0 && !wide_ptr.is_null() && wide_len > 0 {
            let _guard = CoTaskMemGuard(wide_ptr as *mut c_void, co_task_free);
            // SAFETY: COM returned valid UTF-16 slice of `wide_len` u16 code units.
            let slice = unsafe { std::slice::from_raw_parts(wide_ptr, wide_len as usize) };
            let name = String::from_utf16_lossy(slice)
                .trim_end_matches('\0')
                .to_owned();
            if !name.is_empty() {
                return name;
            }
        }
        "Laptop Camera".to_owned()
    }

    fn negotiate_media_type(
        reader: &ComPtr,
        mf_create_mt: unsafe extern "system" fn(*mut *mut c_void) -> Hresult,
        req_w: u32,
        req_h: u32,
    ) -> Result<FormatSpec, String> {
        let set_current: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut u32,
            *mut c_void,
        ) -> Hresult = unsafe { std::mem::transmute(*reader.vtable().add(7)) };

        let candidates = [
            MF_VIDEO_FORMAT_RGB32,
            MF_VIDEO_FORMAT_NV12,
            MF_VIDEO_FORMAT_YUY2,
        ];
        let mut size_attempts: Vec<Option<(u32, u32)>> = Vec::with_capacity(4);
        size_attempts.push(Some((req_w, req_h)));
        if (req_w, req_h) != (640, 480) {
            size_attempts.push(Some((640, 480)));
        }
        if (req_w, req_h) != (640, 360) {
            size_attempts.push(Some((640, 360)));
        }
        size_attempts.push(None);

        for sz in size_attempts {
            for sub in candidates {
                let mut mt_raw = ptr::null_mut();
                let hr = unsafe { mf_create_mt(&mut mt_raw) };
                if hr < 0 || mt_raw.is_null() {
                    continue;
                }
                let mt = ComPtr(mt_raw);
                let ok_set = unsafe {
                    let set_guid: unsafe extern "system" fn(
                        *mut c_void,
                        *const Guid,
                        *const Guid,
                    ) -> Hresult = std::mem::transmute(*mt.vtable().add(24));
                    let set_u64: unsafe extern "system" fn(
                        *mut c_void,
                        *const Guid,
                        u64,
                    ) -> Hresult = std::mem::transmute(*mt.vtable().add(22));
                    let mut ok = set_guid(mt.as_ptr(), &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)
                        >= 0
                        && set_guid(mt.as_ptr(), &MF_MT_SUBTYPE, &sub) >= 0;
                    if ok {
                        if let Some((w, h)) = sz {
                            let packed = ((w as u64) << 32) | (h as u64);
                            ok = set_u64(mt.as_ptr(), &MF_MT_FRAME_SIZE, packed) >= 0;
                        }
                    }
                    ok
                };
                if ok_set
                    && unsafe {
                        set_current(
                            reader.as_ptr(),
                            MF_SOURCE_READER_FIRST_VIDEO_STREAM,
                            ptr::null_mut(),
                            mt.as_ptr(),
                        )
                    } >= 0
                {
                    if let Ok(spec) = read_current_format(reader) {
                        return Ok(spec);
                    }
                }
            }
        }
        Err("failed to negotiate RGB32/NV12/YUY2 stream type".to_owned())
    }

    fn read_current_format(reader: &ComPtr) -> Result<FormatSpec, String> {
        let mut cur_raw = ptr::null_mut();
        let hr = unsafe {
            let get_current: unsafe extern "system" fn(
                *mut c_void,
                u32,
                *mut *mut c_void,
            ) -> Hresult = std::mem::transmute(*reader.vtable().add(6));
            get_current(
                reader.as_ptr(),
                MF_SOURCE_READER_FIRST_VIDEO_STREAM,
                &mut cur_raw,
            )
        };
        if hr < 0 || cur_raw.is_null() {
            return Err("GetCurrentMediaType failed".to_owned());
        }
        let mt = ComPtr(cur_raw);
        let mut frame_size: u64 = 0;
        let hr = unsafe {
            let get_u64: unsafe extern "system" fn(*mut c_void, *const Guid, *mut u64) -> Hresult =
                std::mem::transmute(*mt.vtable().add(8));
            get_u64(mt.as_ptr(), &MF_MT_FRAME_SIZE, &mut frame_size)
        };
        if hr < 0 {
            return Err("MF_MT_FRAME_SIZE unavailable".to_owned());
        }
        let w = (frame_size >> 32) as u32;
        let h = (frame_size & 0xFFFF_FFFF) as u32;
        if w == 0 || h == 0 {
            return Err("invalid zero camera dimensions".to_owned());
        }

        let mut subtype = Guid {
            d1: 0,
            d2: 0,
            d3: 0,
            d4: [0; 8],
        };
        unsafe {
            let get_guid: unsafe extern "system" fn(
                *mut c_void,
                *const Guid,
                *mut Guid,
            ) -> Hresult = std::mem::transmute(*mt.vtable().add(10));
            let _ = get_guid(mt.as_ptr(), &MF_MT_SUBTYPE, &mut subtype);
        }

        let fmt = if subtype == MF_VIDEO_FORMAT_YUY2 {
            PixelFmt::Yuy2
        } else if subtype == MF_VIDEO_FORMAT_NV12 {
            PixelFmt::Nv12
        } else {
            PixelFmt::Rgb32
        };

        let mut stride_u32 = 0u32;
        let stride_hr = unsafe {
            let get_u32: unsafe extern "system" fn(*mut c_void, *const Guid, *mut u32) -> Hresult =
                std::mem::transmute(*mt.vtable().add(7));
            get_u32(mt.as_ptr(), &MF_MT_DEFAULT_STRIDE, &mut stride_u32)
        };
        let stride = if stride_hr >= 0 && stride_u32 != 0 {
            stride_u32 as i32
        } else {
            match fmt {
                PixelFmt::Rgb32 => (w * 4) as i32,
                PixelFmt::Yuy2 => (w * 2) as i32,
                PixelFmt::Nv12 => w as i32,
            }
        };

        Ok(FormatSpec { w, h, stride, fmt })
    }

    fn decode_sample_to_buf(
        sample: &ComPtr,
        spec: &FormatSpec,
        out_rgba: &mut Vec<u8>,
    ) -> Result<(u32, u32), String> {
        let mut buf_raw = ptr::null_mut();
        let hr = unsafe {
            let convert: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult =
                std::mem::transmute(*sample.vtable().add(41));
            convert(sample.as_ptr(), &mut buf_raw)
        };
        if hr < 0 || buf_raw.is_null() {
            return Err("ConvertToContiguousBuffer failed".to_owned());
        }
        let media_buf = ComPtr(buf_raw);

        struct UnlockGuard<'a>(&'a ComPtr, bool);
        impl<'a> Drop for UnlockGuard<'a> {
            fn drop(&mut self) {
                if self.1 {
                    unsafe {
                        let unlock: unsafe extern "system" fn(*mut c_void) -> Hresult =
                            std::mem::transmute(*self.0.vtable().add(4));
                        let _ = unlock(self.0.as_ptr());
                    }
                }
            }
        }

        let mut data_ptr: *mut u8 = ptr::null_mut();
        let mut max_len: u32 = 0;
        let mut cur_len: u32 = 0;
        let hr = unsafe {
            let lock: unsafe extern "system" fn(
                *mut c_void,
                *mut *mut u8,
                *mut u32,
                *mut u32,
            ) -> Hresult = std::mem::transmute(*media_buf.vtable().add(3));
            lock(
                media_buf.as_ptr(),
                &mut data_ptr,
                &mut max_len,
                &mut cur_len,
            )
        };
        if hr < 0 || data_ptr.is_null() || cur_len == 0 {
            return Err("IMFMediaBuffer::Lock failed".to_owned());
        }
        let _unlock = UnlockGuard(&media_buf, true);

        // SAFETY: Buffer is locked through `_unlock` across the entire read below.
        let src = unsafe { std::slice::from_raw_parts(data_ptr, cur_len as usize) };
        let sw = spec.w as usize;
        let sh = spec.h as usize;
        let step = if sw >= 960 && sh >= 540 { 2 } else { 1 };
        let ow = sw / step;
        let oh = sh / step;
        let need = ow * oh * 4;
        if out_rgba.len() != need {
            out_rgba.resize(need, 255);
        }

        let abs_stride = spec.stride.unsigned_abs() as usize;
        let bottom_up = spec.stride < 0;

        match spec.fmt {
            PixelFmt::Rgb32 => {
                let row_bytes = abs_stride.max(sw * 4);
                for dy in 0..oh {
                    let sy = dy * step;
                    let src_y = if bottom_up { sh - 1 - sy } else { sy };
                    let row_start = src_y * row_bytes;
                    if row_start + sw * 4 > src.len() {
                        break;
                    }
                    let dst_start = dy * ow * 4;
                    for dx in 0..ow {
                        let sp = row_start + (dx * step) * 4;
                        let dp = dst_start + dx * 4;
                        // MFVideoFormat_RGB32 memory layout is BGRX in little-endian.
                        out_rgba[dp] = src[sp + 2];
                        out_rgba[dp + 1] = src[sp + 1];
                        out_rgba[dp + 2] = src[sp];
                        out_rgba[dp + 3] = 255;
                    }
                }
            }
            PixelFmt::Yuy2 => {
                let row_bytes = abs_stride.max(sw * 2);
                for dy in 0..oh {
                    let row_start = (dy * step) * row_bytes;
                    if row_start + sw * 2 > src.len() {
                        break;
                    }
                    let dst_start = dy * ow * 4;
                    if step == 1 {
                        let mut x = 0;
                        while x + 1 < ow {
                            let sp = row_start + x * 2;
                            let y0 = src[sp] as i32;
                            let u = src[sp + 1] as i32;
                            let y1 = src[sp + 2] as i32;
                            let v = src[sp + 3] as i32;
                            let [r0, g0, b0] = yuv_to_rgb(y0, u, v);
                            let [r1, g1, b1] = yuv_to_rgb(y1, u, v);
                            let dp0 = dst_start + x * 4;
                            out_rgba[dp0] = r0;
                            out_rgba[dp0 + 1] = g0;
                            out_rgba[dp0 + 2] = b0;
                            out_rgba[dp0 + 3] = 255;
                            let dp1 = dp0 + 4;
                            out_rgba[dp1] = r1;
                            out_rgba[dp1 + 1] = g1;
                            out_rgba[dp1 + 2] = b1;
                            out_rgba[dp1 + 3] = 255;
                            x += 2;
                        }
                    } else {
                        for dx in 0..ow {
                            let sp = row_start + dx * 4;
                            let [r, g, b] =
                                yuv_to_rgb(src[sp] as i32, src[sp + 1] as i32, src[sp + 3] as i32);
                            let dp = dst_start + dx * 4;
                            out_rgba[dp] = r;
                            out_rgba[dp + 1] = g;
                            out_rgba[dp + 2] = b;
                            out_rgba[dp + 3] = 255;
                        }
                    }
                }
            }
            PixelFmt::Nv12 => {
                let row_bytes = abs_stride.max(sw);
                let uv_base = row_bytes * sh;
                for dy in 0..oh {
                    let sy = dy * step;
                    let y_row = sy * row_bytes;
                    let uv_row = uv_base + (sy / 2) * row_bytes;
                    if y_row + sw > src.len() || uv_row + sw > src.len() {
                        break;
                    }
                    let dst_start = dy * ow * 4;
                    for dx in 0..ow {
                        let sx = dx * step;
                        let yv = src[y_row + sx] as i32;
                        let uv_off = uv_row + (sx & !1);
                        let u = src[uv_off] as i32;
                        let v = src[uv_off + 1] as i32;
                        let [r, g, b] = yuv_to_rgb(yv, u, v);
                        let dp = dst_start + dx * 4;
                        out_rgba[dp] = r;
                        out_rgba[dp + 1] = g;
                        out_rgba[dp + 2] = b;
                        out_rgba[dp + 3] = 255;
                    }
                }
            }
        }
        Ok((ow as u32, oh as u32))
    }

    #[inline]
    fn yuv_to_rgb(y: i32, u: i32, v: i32) -> [u8; 3] {
        let c = (y - 16).max(0);
        let d = u - 128;
        let e = v - 128;
        let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
        let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
        let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
        [r, g, b]
    }
}

#[cfg(target_os = "windows")]
mod usb_phone {
    use std::io::{ErrorKind, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::SyncSender;
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use super::{CameraSharedState, CAM_MODE_LIVE};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const STANDBY_W: u32 = 480;
    const STANDBY_H: u32 = 270;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum AdbState {
        Authorized(String),
        Unauthorized(String),
        None,
    }

    fn find_adb() -> Option<String> {
        if let Ok(custom) = std::env::var("IRIS_ADB_PATH") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() && PathBuf::from(trimmed).exists() {
                return Some(trimmed.to_owned());
            }
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let sdk_adb = PathBuf::from(local)
                .join("Android")
                .join("Sdk")
                .join("platform-tools")
                .join("adb.exe");
            if sdk_adb.exists() {
                return Some(sdk_adb.to_string_lossy().into_owned());
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let scoop_adb = PathBuf::from(profile)
                .join("scoop")
                .join("shims")
                .join("adb.exe");
            if scoop_adb.exists() {
                return Some(scoop_adb.to_string_lossy().into_owned());
            }
        }
        let ok_path = Command::new("adb")
            .arg("version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok_path {
            return Some("adb".to_owned());
        }
        None
    }

    fn run_adb(adb: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(adb)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn ensure_adb_daemon(adb: &str) -> bool {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 5037));
        if TcpStream::connect_timeout(&addr, Duration::from_millis(80)).is_ok() {
            return false;
        }
        let _ = Command::new(adb)
            .arg("start-server")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
            .status();
        true
    }

    fn query_adb_state(adb: Option<&str>) -> AdbState {
        let Some(adb_bin) = adb else {
            return AdbState::None;
        };
        let cold = ensure_adb_daemon(adb_bin);
        let attempts = if cold { 6 } else { 1 };
        for attempt in 0..attempts {
            if attempt > 0 {
                thread::sleep(Duration::from_millis(250));
            }
            let Some(out) = run_adb(adb_bin, &["devices"]) else {
                continue;
            };
            let state = parse_adb_devices(&out);
            if state != AdbState::None {
                return state;
            }
        }
        AdbState::None
    }

    fn parse_adb_devices(out: &str) -> AdbState {
        let mut fallback_unauth: Option<String> = None;
        let mut after_header = false;
        for line in out.lines() {
            let trimmed = line.trim();
            if !after_header {
                if trimmed.starts_with("List of devices attached") {
                    after_header = true;
                }
                continue;
            }
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            let Some(serial) = parts.next() else {
                continue;
            };
            let Some(status) = parts.next() else {
                continue;
            };
            if status == "device" {
                return AdbState::Authorized(serial.to_owned());
            }
            if status == "unauthorized" && fallback_unauth.is_none() {
                fallback_unauth = Some(serial.to_owned());
            }
        }
        if let Some(serial) = fallback_unauth {
            AdbState::Unauthorized(serial)
        } else {
            AdbState::None
        }
    }

    fn device_label(state: &AdbState, port: u16) -> String {
        match state {
            AdbState::Authorized(serial) => {
                format!("USB Phone [{serial}] (http://127.0.0.1:{port})")
            }
            AdbState::Unauthorized(serial) => {
                format!("USB Phone [{serial}] (Tap 'Allow USB debugging' on phone)")
            }
            AdbState::None => format!("USB Phone Bridge (http://0.0.0.0:{port})"),
        }
    }

    pub fn capture_loop(
        shared: &Arc<Mutex<CameraSharedState>>,
        stop: &Arc<AtomicBool>,
        ready_tx: &SyncSender<()>,
    ) -> Result<(), String> {
        let adb_bin = find_adb();
        let mut adb_state = query_adb_state(adb_bin.as_deref());
        if adb_state == AdbState::None && std::env::var_os("IRIS_PHONE_CAM").is_none() {
            return Err("no USB phone detected".to_owned());
        }

        let (listener, port) = bind_listener()?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("usb_phone set_nonblocking failed: {e}"))?;

        let label = device_label(&adb_state, port);
        {
            if let Ok(mut guard) = shared.lock() {
                guard.width = STANDBY_W;
                guard.height = STANDBY_H;
                guard
                    .rgba
                    .resize((STANDBY_W as usize) * (STANDBY_H as usize) * 4, 0);
                guard.mode = CAM_MODE_LIVE;
                guard.device_name = label.clone();
                render_standby_rgba(&mut guard.rgba, STANDBY_W, STANDBY_H, 0.0);
                guard.seq = guard.seq.max(1);
            }
        }
        let _ = ready_tx.try_send(());

        let got_live_frame = Arc::new(AtomicBool::new(false));
        let mut clients: Vec<JoinHandle<()>> = Vec::new();
        let mut tunnel_ready = false;
        let mut browser_launched = false;
        let started = Instant::now();
        let mut last_adb_poll = Instant::now() - Duration::from_secs(2);
        let mut last_standby = Instant::now() - Duration::from_millis(200);

        while !stop.load(Ordering::Acquire) {
            if !tunnel_ready && last_adb_poll.elapsed() >= Duration::from_millis(1200) {
                last_adb_poll = Instant::now();
                adb_state = query_adb_state(adb_bin.as_deref());
                if let AdbState::Authorized(ref serial) = adb_state {
                    if let Some(ref adb) = adb_bin {
                        let port_spec = format!("tcp:{port}");
                        let _ = run_adb(adb, &["-s", serial, "reverse", &port_spec, &port_spec]);
                        tunnel_ready = true;
                        if !got_live_frame.load(Ordering::Acquire) {
                            if let Ok(mut guard) = shared.lock() {
                                if guard.device_name != "USB Phone Camera (Live)" {
                                    guard.device_name = device_label(&adb_state, port);
                                }
                            }
                        }
                    }
                }
            }

            if tunnel_ready
                && !browser_launched
                && !got_live_frame.load(Ordering::Acquire)
                && started.elapsed() >= Duration::from_millis(450)
            {
                browser_launched = true;
                if let (Some(ref adb), AdbState::Authorized(ref serial)) = (&adb_bin, &adb_state) {
                    let url = format!("http://127.0.0.1:{port}");
                    let _ = run_adb(
                        adb,
                        &[
                            "-s",
                            serial,
                            "shell",
                            "am",
                            "start",
                            "-a",
                            "android.intent.action.VIEW",
                            "-d",
                            &url,
                        ],
                    );
                }
            }

            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let shared_c = Arc::clone(shared);
                        let stop_c = Arc::clone(stop);
                        let live_c = Arc::clone(&got_live_frame);
                        if let Ok(h) = thread::Builder::new()
                            .name("iris-usb-cam-client".to_owned())
                            .spawn(move || handle_client(stream, &shared_c, &stop_c, &live_c))
                        {
                            clients.push(h);
                        }
                    }
                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }

            if !got_live_frame.load(Ordering::Acquire)
                && last_standby.elapsed() >= Duration::from_millis(66)
            {
                last_standby = Instant::now();
                let phase = started.elapsed().as_secs_f32();
                if let Ok(mut guard) = shared.lock() {
                    if guard.device_name != "USB Phone Camera (Live)" {
                        guard.width = STANDBY_W;
                        guard.height = STANDBY_H;
                        guard
                            .rgba
                            .resize((STANDBY_W as usize) * (STANDBY_H as usize) * 4, 0);
                        guard.mode = CAM_MODE_LIVE;
                        render_standby_rgba(&mut guard.rgba, STANDBY_W, STANDBY_H, phase);
                        guard.record_frame_produced();
                    }
                }
            }

            clients.retain(|h| !h.is_finished());
            thread::sleep(Duration::from_millis(12));
        }

        for h in clients {
            let _ = h.join();
        }
        if tunnel_ready {
            if let (Some(ref adb), AdbState::Authorized(ref serial)) = (&adb_bin, &adb_state) {
                let port_spec = format!("tcp:{port}");
                let _ = run_adb(adb, &["-s", serial, "reverse", "--remove", &port_spec]);
            }
        }
        Ok(())
    }

    fn bind_listener() -> Result<(TcpListener, u16), String> {
        for port in 8765u16..=8770u16 {
            if let Ok(l) = TcpListener::bind(("0.0.0.0", port)) {
                return Ok((l, port));
            }
        }
        TcpListener::bind(("0.0.0.0", 0))
            .and_then(|l| l.local_addr().map(|addr| (l, addr.port())))
            .map_err(|e| format!("usb_phone failed to bind HTTP listener: {e}"))
    }

    fn handle_client(
        mut stream: TcpStream,
        shared: &Arc<Mutex<CameraSharedState>>,
        stop: &Arc<AtomicBool>,
        got_live: &Arc<AtomicBool>,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = stream.set_nodelay(true);
        let mut read_buf = Vec::<u8>::with_capacity(64 * 1024);
        let mut tmp = [0u8; 8192];
        let mut frame_buf = Vec::<u8>::with_capacity((STANDBY_W * STANDBY_H * 4) as usize);

        while !stop.load(Ordering::Acquire) {
            let header_end = loop {
                if let Some(pos) = find_header_end(&read_buf) {
                    break Some(pos);
                }
                if read_buf.len() > 16 * 1024 {
                    break None;
                }
                if stop.load(Ordering::Acquire) {
                    return;
                }
                match stream.read(&mut tmp) {
                    Ok(0) => return,
                    Ok(n) => read_buf.extend_from_slice(&tmp[..n]),
                    Err(ref e)
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                    {
                        continue;
                    }
                    Err(_) => return,
                }
            };
            let Some(hdr_end) = header_end else {
                return;
            };
            let hdr_str = String::from_utf8_lossy(&read_buf[..hdr_end]).into_owned();
            let mut lines = hdr_str.lines();
            let req_line = lines.next().unwrap_or("");
            let mut req_parts = req_line.split_whitespace();
            let method = req_parts.next().unwrap_or("");
            let path = req_parts.next().unwrap_or("/");
            let mut content_len: usize = 0;
            let mut close_requested = false;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    if key.eq_ignore_ascii_case("content-length") {
                        content_len = val.parse::<usize>().unwrap_or(0);
                    } else if key.eq_ignore_ascii_case("connection")
                        && val.eq_ignore_ascii_case("close")
                    {
                        close_requested = true;
                    }
                }
            }

            read_buf.drain(..hdr_end);
            if content_len > 4 * 1024 * 1024 {
                let _ = write_http(
                    &mut stream,
                    "413 Payload Too Large",
                    "text/plain",
                    b"",
                    true,
                );
                return;
            }
            frame_buf.clear();
            if content_len > 0 {
                let take = read_buf.len().min(content_len);
                frame_buf.extend_from_slice(&read_buf[..take]);
                read_buf.drain(..take);
                while frame_buf.len() < content_len {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    let need = content_len - frame_buf.len();
                    let cap = need.min(tmp.len());
                    match stream.read(&mut tmp[..cap]) {
                        Ok(0) => return,
                        Ok(n) => frame_buf.extend_from_slice(&tmp[..n]),
                        Err(ref e)
                            if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                        {
                            continue;
                        }
                        Err(_) => return,
                    }
                }
            }

            if method == "GET" {
                let html = MOBILE_CAMERA_HTML.as_bytes();
                if write_http(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    html,
                    close_requested,
                )
                .is_err()
                {
                    return;
                }
            } else if method == "POST" && path.starts_with("/frame") {
                let (w, h) = parse_wh_query(path);
                let expected = (w as usize) * (h as usize) * 4;
                if expected > 0 && frame_buf.len() == expected {
                    if let Ok(mut guard) = shared.lock() {
                        guard.width = w;
                        guard.height = h;
                        if guard.rgba.len() != expected {
                            guard.rgba.resize(expected, 255);
                        }
                        guard.rgba.copy_from_slice(&frame_buf);
                        guard.mode = CAM_MODE_LIVE;
                        guard.device_name = "USB Phone Camera (Live)".to_owned();
                        guard.record_frame_produced();
                    }
                    got_live.store(true, Ordering::Release);
                    if write_http(
                        &mut stream,
                        "204 No Content",
                        "text/plain",
                        b"",
                        close_requested,
                    )
                    .is_err()
                    {
                        return;
                    }
                } else if write_http(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain",
                    b"invalid frame dimensions",
                    true,
                )
                .is_err()
                {
                    return;
                }
            } else if method == "OPTIONS" {
                if write_http(
                    &mut stream,
                    "204 No Content",
                    "text/plain",
                    b"",
                    close_requested,
                )
                .is_err()
                {
                    return;
                }
            } else {
                let _ = write_http(&mut stream, "404 Not Found", "text/plain", b"", true);
                return;
            }

            if close_requested {
                return;
            }
        }
    }

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|idx| idx + 4)
    }

    fn parse_wh_query(path: &str) -> (u32, u32) {
        let mut w = STANDBY_W;
        let mut h = STANDBY_H;
        if let Some((_, query)) = path.split_once('?') {
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if k == "w" {
                        if let Ok(parsed) = v.parse::<u32>() {
                            w = parsed.clamp(16, 1280);
                        }
                    } else if k == "h" {
                        if let Ok(parsed) = v.parse::<u32>() {
                            h = parsed.clamp(16, 720);
                        }
                    }
                }
            }
        }
        (w, h)
    }

    fn write_http(
        stream: &mut TcpStream,
        status: &str,
        content_type: &str,
        body: &[u8],
        close: bool,
    ) -> std::io::Result<()> {
        let conn = if close { "close" } else { "keep-alive" };
        let hdr = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: {conn}\r\n\r\n",
            body.len()
        );
        stream.write_all(hdr.as_bytes())?;
        if !body.is_empty() {
            stream.write_all(body)?;
        }
        stream.flush()
    }

    fn render_standby_rgba(buf: &mut [u8], w: u32, h: u32, phase: f32) {
        let wi = w as usize;
        let hi = h as usize;
        let sweep = ((phase * 0.45).fract() * w as f32) as isize;
        for y in 0..hi {
            let gy = y % 24 == 0;
            for x in 0..wi {
                let gx = x % 24 == 0;
                let dist = (x as isize - sweep).abs();
                let mut r: u8 = 12;
                let mut g: u8 = 20;
                let mut b: u8 = 34;
                if gx || gy {
                    r = 22;
                    g = 40;
                    b = 64;
                }
                if dist < 4 {
                    let boost = (4 - dist) as u8 * 24;
                    g = g.saturating_add(boost);
                    b = b.saturating_add(boost);
                }
                let idx = (y * wi + x) * 4;
                buf[idx] = r;
                buf[idx + 1] = g;
                buf[idx + 2] = b;
                buf[idx + 3] = 255;
            }
        }
    }

    const MOBILE_CAMERA_HTML: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no">
<title>IRIS USB Phone Camera</title>
<style>
  body { margin:0; background:#0b1120; color:#e2e8f0; font-family:system-ui,sans-serif; display:flex; flex-direction:column; align-items:center; padding:14px; gap:10px; }
  video { width:100%; max-width:520px; border-radius:10px; border:1px solid #334155; background:#020617; }
  .row { display:flex; gap:10px; flex-wrap:wrap; justify-content:center; }
  button { padding:10px 16px; border-radius:8px; border:0; background:#0284c7; color:#fff; font-weight:600; font-size:15px; }
  button.sec { background:#334155; }
  #status { font-size:13px; color:#38bdf8; text-align:center; }
</style>
</head>
<body>
  <h3 style="margin:4px 0">IRIS USB Phone Camera</h3>
  <div id="status">Tap Start Camera and allow permission</div>
  <div class="row">
    <button onclick="startCam()">Start / Restart</button>
    <button class="sec" onclick="flipCam()">Switch Rear / Front</button>
  </div>
  <video id="v" autoplay playsinline muted></video>
  <canvas id="c" width="480" height="270" style="display:none"></canvas>
<script>
let facing = "environment";
let stream = null;
let running = false;
const video = document.getElementById("v");
const canvas = document.getElementById("c");
const ctx = canvas.getContext("2d", { willReadFrequently: true });
const st = document.getElementById("status");

async function startCam() {
  try {
    if (stream) { stream.getTracks().forEach(t => t.stop()); }
    stream = await navigator.mediaDevices.getUserMedia({
      video: { facingMode: facing, width: { ideal: 640 }, height: { ideal: 360 } },
      audio: false
    });
    video.srcObject = stream;
    await video.play();
    if (!running) { running = true; loop(); }
  } catch (e) {
    st.textContent = "Camera error: " + e.message;
  }
}

function flipCam() {
  facing = facing === "environment" ? "user" : "environment";
  startCam();
}

async function loop() {
  let frames = 0;
  let t0 = performance.now();
  while (running) {
    if (video.readyState >= 2) {
      ctx.drawImage(video, 0, 0, canvas.width, canvas.height);
      const img = ctx.getImageData(0, 0, canvas.width, canvas.height);
      try {
        await fetch("/frame?w=" + canvas.width + "&h=" + canvas.height, {
          method: "POST",
          body: img.data,
          keepalive: false
        });
        frames++;
        const dt = performance.now() - t0;
        if (dt >= 1000) {
          st.textContent = "Streaming " + facing + " " + canvas.width + "x" + canvas.height + " @ " + Math.round(frames * 1000 / dt) + " fps";
          frames = 0;
          t0 = performance.now();
        }
      } catch (_) {
        await new Promise(r => setTimeout(r, 150));
      }
    }
    await new Promise(r => setTimeout(r, 10));
  }
}
startCam();
</script>
</body>
</html>"#;
}

#[cfg(test)]
mod shrinking {
    use super::average_into_grid;

    fn shrunk(rgba: &[u8], from: (usize, usize), to: (usize, usize), mirror: bool) -> Vec<u8> {
        let mut out = vec![7; to.0 * to.1 * 4];
        average_into_grid(rgba, from, to, mirror, &mut out);
        out
    }

    #[test]
    fn a_cell_is_the_mean_of_all_its_pixels() {
        // Two cells of 2 by 2 pixels.
        let red = [10, 20, 90, 91, 30, 40, 94, 95];
        let rgba: Vec<u8> = red.iter().flat_map(|&r| [r, 0, 200, 0]).collect();
        assert_eq!(
            shrunk(&rgba, (4, 2), (2, 1), false),
            [25, 0, 200, 255, 93, 0, 200, 255]
        );
        assert_eq!(
            shrunk(&rgba, (4, 2), (2, 1), true),
            [93, 0, 200, 255, 25, 0, 200, 255]
        );
    }

    #[test]
    fn a_picture_smaller_than_the_grid_is_repeated() {
        let rgba = [1, 2, 3, 0, 5, 6, 7, 0];
        let out = shrunk(&rgba, (2, 1), (4, 2), false);
        let row = [1, 2, 3, 255, 1, 2, 3, 255, 5, 6, 7, 255, 5, 6, 7, 255];
        assert_eq!(out, [row, row].concat());
    }

    #[test]
    fn the_noise_of_a_camera_is_averaged_away() {
        let (w, h) = (1280, 720);
        let mut seed = 1u32;
        let rgba: Vec<u8> = (0..w * h * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                100 + ((seed >> 16) % 41) as u8
            })
            .collect();
        let out = shrunk(&rgba, (w, h), (192, 108), false);
        let off = |v: &[u8]| {
            let total: f64 = v.iter().map(|&v| (f64::from(v) - 120.0).powi(2)).sum();
            (total / v.len() as f64).sqrt()
        };
        let red = |v: &[u8]| {
            v.as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[0])
                .collect::<Vec<_>>()
        };
        let (before, after) = (off(&red(&rgba)), off(&red(&out)));
        assert!(before > 11.0 && after < 2.2, "{before} {after}");
    }
}
