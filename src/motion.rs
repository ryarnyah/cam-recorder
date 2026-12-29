//! Masked motion detection based on the oldest frames of the ring buffer.
//!
//! Detection always looks at the *start* of the ring: the oldest video frame (F0) is compared
//! against frames within the first `movement_window_secs` of ring time, never against the newest
//! frames. That way a movement event is detected as soon as it reaches the oldest edge of the
//! ring — at which point the ring already holds the event followed by up to `ring.duration_secs`
//! of footage, so the trigger exports the complete ring.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use image::RgbImage;

use crate::config::CaptureConfig;
use crate::ring::{RingBuffer, Sample, SampleKind};
use crate::v4l2::now_ms;

/// Default percentage of monitored pixels that must change to count as motion.
pub const DEFAULT_MOTION_THRESHOLD: u8 = 5;

/// Default ring-time window (ms) inspected at the start of the ring.
pub const DEFAULT_MOTION_WINDOW_MS: i64 = 5_000;

/// Per-channel difference above which a pixel counts as changed. Filters out JPEG noise.
pub const PIXEL_DIFF_TOLERANCE: u8 = 20;

/// How often the monitor checks the oldest ring frames.
pub const MONITOR_INTERVAL_MS: u64 = 200;

/// Maximum width/height of the downsampled comparison image used for detection.
/// Block-averaging suppresses JPEG noise and makes scanning every frame in the window cheap.
const DETECTOR_MAX_DIM: u32 = 120;

/// Maximum number of thumbnails kept in the detector's decode cache.
const MAX_CACHE_FRAMES: usize = 1024;

/// Maximum number of oldest video frames fetched for one check (covers 120 fps * 5 s).
const MAX_RING_START_FRAMES: usize = 1024;

/// Maximum number of newest video frames fetched for a live-calm check (120 fps * 1 s).
const MAX_LIVE_FRAMES: usize = 256;

/// Above this pixel count the contiguous full-mask path is skipped: `8M * 255`
/// still fits an `i32` illumination sum, larger frames use the `i64` generic path.
const FULL_MASK_MAX_PIXELS: usize = 8_000_000;

/// Continuous calm time required before a disarmed detector can trigger again.
/// Prevents one movement episode from producing repeated exports after the ring is cleared.
const MIN_REARM_CALM_MS: i64 = 1_000;

/// Hard cap on how long a detector can stay disarmed after a trigger. Even if a camera's
/// noise never gives a full calm second in the live frames, a later movement must still
/// be able to trigger rather than locking detection out forever.
const MAX_DISARM_MS: i64 = 120_000;

/// Region of interest monitored by the motion mask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionMaskPattern {
    /// Monitor the entire frame.
    #[default]
    Full,
    /// Monitor the central 50% of the frame.
    Center,
    /// Monitor the lower third of the frame.
    LowerThird,
}

/// Builds a 1-bit-per-pixel mask (1 = monitored, 0 = ignored) for `width x height`.
/// Pixel index is `y * width + x`; bit 7 of each byte is the lowest pixel index.
pub fn generate_motion_mask(pattern: MotionMaskPattern, width: u32, height: u32) -> Vec<u8> {
    let total_pixels = (width as usize).saturating_mul(height as usize);
    let mut mask = vec![0u8; total_pixels.div_ceil(8)];

    match pattern {
        MotionMaskPattern::Full => {
            mask.fill(0xFF);
            // Clear trailing bits beyond the last pixel.
            if total_pixels % 8 != 0
                && let Some(last) = mask.last_mut()
            {
                *last = 0xFF << (8 - (total_pixels % 8));
            }
        }
        MotionMaskPattern::Center => {
            let center_w = width / 2;
            let center_h = height / 2;
            let start_w = (width - center_w) / 2;
            let start_h = (height - center_h) / 2;
            for y in start_h..start_h + center_h {
                for x in start_w..start_w + center_w {
                    set_mask_bit(&mut mask, x, y, width);
                }
            }
        }
        MotionMaskPattern::LowerThird => {
            let start_h = height - height / 3;
            for y in start_h..height {
                for x in 0..width {
                    set_mask_bit(&mut mask, x, y, width);
                }
            }
        }
    }

    mask
}

fn set_mask_bit(mask: &mut [u8], x: u32, y: u32, width: u32) {
    let idx = (y as usize)
        .saturating_mul(width as usize)
        .saturating_add(x as usize);
    if let Some(byte) = mask.get_mut(idx / 8) {
        *byte |= 1 << (7 - (idx % 8));
    }
}

pub fn mask_bit(mask: &[u8], x: u32, y: u32, width: u32) -> bool {
    let idx = (y as usize)
        .saturating_mul(width as usize)
        .saturating_add(x as usize);
    mask.get(idx / 8)
        .is_some_and(|byte| byte & (1 << (7 - (idx % 8))) != 0)
}

/// Counts monitored (set) bits in a mask.
pub fn mask_bit_count(mask: &[u8]) -> usize {
    mask.iter().map(|b| b.count_ones() as usize).sum()
}

/// Returns whether every pixel of a `width x height` frame is monitored by `mask`
/// (including that trailing padding bits in the last byte are clear).
fn is_full_mask(mask: &[u8], width: usize, height: usize) -> bool {
    let total_pixels = width.saturating_mul(height);
    let required_bytes = total_pixels.div_ceil(8);
    if mask.len() < required_bytes
        || !mask[..required_bytes - 1].iter().all(|&b| b == 0xFF)
    {
        return false;
    }
    let Some(&last) = mask.get(required_bytes - 1) else {
        return false;
    };
    let used_bits = total_pixels % 8;
    if used_bits == 0 {
        last == 0xFF
    } else {
        last == (0xFFu8 << (8 - used_bits))
    }
}

/// Visits the RGB byte offset of every monitored pixel using a row-wise bit cursor,
/// avoiding a per-pixel coordinate-to-bit recomputation.
fn for_each_monitored_pixel(mask: &[u8], width: u32, height: u32, mut visit: impl FnMut(usize)) {
    let mask_len = mask.len();
    for y in 0..height {
        let row_start = (y as usize) * (width as usize);
        let mut byte_idx = row_start / 8;
        let mut shift = 7 - (row_start % 8);
        for x in 0..width {
            if byte_idx < mask_len && mask[byte_idx] & (1 << shift) != 0 {
                visit((row_start + x as usize) * 3);
            }
            if shift == 0 {
                shift = 7;
                byte_idx += 1;
            } else {
                shift -= 1;
            }
        }
    }
}

/// Returns the percentage of *monitored* pixels whose RGB channels differ from the frame's
/// global illumination shift by more than `tolerance`. Subtracting the mean signed per-channel
/// difference over monitored pixels ignores uniform exposure/brightness changes while still
/// detecting spatially localized motion. Returns `None` if the dimensions differ or the mask
/// does not cover the frame.
pub fn masked_rgb_diff_pct(
    prev: &RgbImage,
    curr: &RgbImage,
    mask: Option<&[u8]>,
    pattern: MotionMaskPattern,
    tolerance: u8,
) -> Option<f64> {
    if prev.dimensions() != curr.dimensions() {
        return None;
    }
    let (width, height) = prev.dimensions();
    if width == 0 || height == 0 {
        return None;
    }

    let generated;
    let required_bytes = (width as usize).saturating_mul(height as usize).div_ceil(8);
    let mask: &[u8] = match mask {
        Some(m) if m.len() >= required_bytes => m,
        Some(_) => return None, // mask does not cover the frame
        None => {
            generated = generate_motion_mask(pattern, width, height);
            &generated
        }
    };

    let prev_raw = prev.as_raw();
    let curr_raw = curr.as_raw();

    // Every-pixel mask (the default "full" pattern): skip the per-pixel bit test
    // entirely. Two contiguous scans over RGB triples are auto-vectorizable, while
    // the row-wise bit cursor below forces a branch per pixel.
    let total_pixels = (width as usize) * (height as usize);
    if total_pixels <= FULL_MASK_MAX_PIXELS
        && is_full_mask(mask, width as usize, height as usize)
    {
        return Some(full_mask_diff_pct(prev_raw, curr_raw, tolerance));
    }

    // Pass 1: estimate the global per-channel illumination shift over monitored pixels.
    let mut monitored = 0usize;
    let mut sum = [0i64; 3];
    for_each_monitored_pixel(mask, width, height, |idx| {
        monitored += 1;
        sum[0] += prev_raw[idx] as i64 - curr_raw[idx] as i64;
        sum[1] += prev_raw[idx + 1] as i64 - curr_raw[idx + 1] as i64;
        sum[2] += prev_raw[idx + 2] as i64 - curr_raw[idx + 2] as i64;
    });
    if monitored == 0 {
        return Some(0.0);
    }
    let shift = [
        (sum[0] / monitored as i64) as i32,
        (sum[1] / monitored as i64) as i32,
        (sum[2] / monitored as i64) as i32,
    ];

    // Pass 2: count pixels that deviate from that global shift by more than `tolerance`.
    let tol = tolerance as u32;
    let mut changed = 0usize;
    for_each_monitored_pixel(mask, width, height, |idx| {
        let dr = ((prev_raw[idx] as i32 - curr_raw[idx] as i32) - shift[0]).unsigned_abs();
        let dg = ((prev_raw[idx + 1] as i32 - curr_raw[idx + 1] as i32) - shift[1]).unsigned_abs();
        let db = ((prev_raw[idx + 2] as i32 - curr_raw[idx + 2] as i32) - shift[2]).unsigned_abs();
        if dr > tol || dg > tol || db > tol {
            changed += 1;
        }
    });
    Some(changed as f64 * 100.0 / monitored as f64)
}

/// Illumination-invariant changed-pixel percentage when *every* pixel is monitored.
///
/// Same two-pass algorithm as [`masked_rgb_diff_pct`], but operating on contiguous
/// byte runs so the compiler can vectorize both passes.
fn full_mask_diff_pct(prev_raw: &[u8], curr_raw: &[u8], tolerance: u8) -> f64 {
    let (prev_rgb, _) = prev_raw.as_chunks::<3>();
    let (curr_rgb, _) = curr_raw.as_chunks::<3>();
    let mut monitored = 0usize;
    let mut sum = [0i32; 3];
    for (p, c) in prev_rgb.iter().zip(curr_rgb) {
        monitored += 1;
        sum[0] += p[0] as i32 - c[0] as i32;
        sum[1] += p[1] as i32 - c[1] as i32;
        sum[2] += p[2] as i32 - c[2] as i32;
    }
    if monitored == 0 {
        return 0.0;
    }
    let shift = [
        sum[0] / monitored as i32,
        sum[1] / monitored as i32,
        sum[2] / monitored as i32,
    ];
    let tol = tolerance as u32;
    let mut changed = 0usize;
    for (p, c) in prev_rgb.iter().zip(curr_rgb) {
        let dr = ((p[0] as i32 - c[0] as i32) - shift[0]).unsigned_abs();
        let dg = ((p[1] as i32 - c[1] as i32) - shift[1]).unsigned_abs();
        let db = ((p[2] as i32 - c[2] as i32) - shift[2]).unsigned_abs();
        if dr > tol || dg > tol || db > tol {
            changed += 1;
        }
    }
    changed as f64 * 100.0 / monitored as f64
}

/// Decodes two JPEG frames and returns the percentage of *monitored* pixels that changed.
/// Returns `None` if either frame cannot be decoded or their dimensions differ.
pub fn masked_frame_diff_pct(
    prev_jpeg: &[u8],
    curr_jpeg: &[u8],
    mask: Option<&[u8]>,
    pattern: MotionMaskPattern,
    tolerance: u8,
) -> Option<f64> {
    let prev = image::load_from_memory(prev_jpeg).ok()?.into_rgb8();
    let curr = image::load_from_memory(curr_jpeg).ok()?.into_rgb8();
    masked_rgb_diff_pct(&prev, &curr, mask, pattern, tolerance)
}

/// Downsamples an RGB frame by block-averaging so that both sides are at most `max_dim`.
/// Returns `None` when the frame is already small enough to compare at full resolution.
fn downsample_rgb(img: &RgbImage, max_dim: u32) -> Option<RgbImage> {
    let (w, h) = img.dimensions();
    let block = w.max(h).div_ceil(max_dim);
    if block <= 1 {
        return None;
    }
    let dw = w.div_ceil(block);
    let dh = h.div_ceil(block);
    let src = img.as_raw();
    let mut dst = vec![0u8; (dw as usize) * (dh as usize) * 3];
    for dy in 0..dh {
        let y0 = dy * block;
        let y1 = (y0 + block).min(h);
        for dx in 0..dw {
            let x0 = dx * block;
            let x1 = (x0 + block).min(w);
            let mut sum = [0u32; 3];
            let mut count = 0u32;
            for y in y0..y1 {
                let row = (y as usize) * (w as usize) * 3;
                for x in x0..x1 {
                    let i = row + (x as usize) * 3;
                    sum[0] += src[i] as u32;
                    sum[1] += src[i + 1] as u32;
                    sum[2] += src[i + 2] as u32;
                    count += 1;
                }
            }
            let o = ((dy as usize) * (dw as usize) + (dx as usize)) * 3;
            for c in 0..3 {
                dst[o + c] = (sum[c] / count) as u8;
            }
        }
    }
    Some(RgbImage::from_raw(dw, dh, dst).expect("downsampled dimensions match buffer"))
}

/// Decodes a JPEG and downsamples large frames. Returns the comparison image and the
/// original dimensions so an explicit full-resolution mask can be projected onto it.
fn decode_thumbnail(jpeg: &[u8]) -> Option<(RgbImage, u32, u32)> {
    let img = image::load_from_memory(jpeg).ok()?.into_rgb8();
    let (orig_w, orig_h) = img.dimensions();
    let thumb = downsample_rgb(&img, DETECTOR_MAX_DIM).unwrap_or(img);
    Some((thumb, orig_w, orig_h))
}

/// Maps an explicit full-resolution bitmask onto a downsampled frame by taking the center
/// source pixel of each block.
fn project_mask(mask: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let block_x = src_w.div_ceil(dst_w);
    let block_y = src_h.div_ceil(dst_h);
    let mut out = vec![0u8; (dst_w as usize).saturating_mul(dst_h as usize).div_ceil(8)];
    for dy in 0..dst_h {
        for dx in 0..dst_w {
            let sx = (dx * block_x + block_x / 2).min(src_w - 1);
            let sy = (dy * block_y + block_y / 2).min(src_h - 1);
            if mask_bit(mask, sx, sy, src_w) {
                set_mask_bit(&mut out, dx, dy, dst_w);
            }
        }
    }
    out
}

/// Resolves the mask used for comparing downsampled frames. Returns `None` for an invalid
/// explicit mask (too short to cover the original frame).
fn build_mask(
    mask: Option<&[u8]>,
    pattern: MotionMaskPattern,
    orig_dims: (u32, u32),
    thumb_dims: (u32, u32),
) -> Option<Vec<u8>> {
    match mask {
        Some(m) => {
            let required = (orig_dims.0 as usize)
                .saturating_mul(orig_dims.1 as usize)
                .div_ceil(8);
            if m.len() < required {
                return None;
            }
            if orig_dims == thumb_dims {
                Some(m.to_vec())
            } else {
                Some(project_mask(
                    m,
                    orig_dims.0,
                    orig_dims.1,
                    thumb_dims.0,
                    thumb_dims.1,
                ))
            }
        }
        None => Some(generate_motion_mask(pattern, thumb_dims.0, thumb_dims.1)),
    }
}

/// Returns whether the percentage of changed monitored pixels exceeds `threshold`.
fn frame_motion(
    prev: &RgbImage,
    curr: &RgbImage,
    mask: Option<&[u8]>,
    pattern: MotionMaskPattern,
    threshold: u8,
    tolerance: u8,
) -> bool {
    masked_rgb_diff_pct(prev, curr, mask, pattern, tolerance).unwrap_or(0.0) > threshold as f64
}

/// Returns the oldest two video samples (in chronological order) from the start of the ring.
fn oldest_video_pair<'a>(samples: &[&'a Sample]) -> Option<(&'a Sample, &'a Sample)> {
    let mut videos = samples
        .iter()
        .copied()
        .filter(|s| matches!(s.kind, SampleKind::Video { .. }));
    Some((videos.next()?, videos.next()?))
}

/// Checks for motion between the oldest two video frames in `samples`, restricted to `mask`
/// (or the full frame when `mask` is `None`), using the default ring-start window.
pub fn is_motion_at_ring_start(samples: &[&Sample], mask: Option<&[u8]>) -> bool {
    is_motion_at_ring_start_with_threshold(samples, mask, DEFAULT_MOTION_THRESHOLD)
}

/// Same as [`is_motion_at_ring_start`] with a configurable percentage threshold.
pub fn is_motion_at_ring_start_with_threshold(
    samples: &[&Sample],
    mask: Option<&[u8]>,
    threshold: u8,
) -> bool {
    motion_at_ring_start(
        samples,
        mask,
        MotionMaskPattern::Full,
        threshold,
        DEFAULT_MOTION_WINDOW_MS,
    )
}

/// Checks for motion at the start of `samples` using either an explicit bitmask or an ROI pattern.
pub fn motion_at_ring_start(
    samples: &[&Sample],
    mask: Option<&[u8]>,
    pattern: MotionMaskPattern,
    threshold: u8,
    window_ms: i64,
) -> bool {
    motion_at_ring_start_with_tolerance(
        samples,
        mask,
        pattern,
        threshold,
        window_ms,
        PIXEL_DIFF_TOLERANCE,
    )
}

/// Checks for motion in the first `window_ms` of ring time, comparing the oldest video frame as
/// a baseline against every *distinct* frame in that window and each consecutive distinct pair.
///
/// Identical JPEG payloads are collapsed before decoding, so a static scene costs no JPEG
/// decodes while a fast transient crossing (person walks past and leaves, returning to the
/// original scene) is still caught by the consecutive-pair check. Every distinct frame in the
/// window is inspected — no stride subsampling that could skip a one-frame event.
pub fn motion_at_ring_start_with_tolerance(
    samples: &[&Sample],
    mask: Option<&[u8]>,
    pattern: MotionMaskPattern,
    threshold: u8,
    window_ms: i64,
    tolerance: u8,
) -> bool {
    let Some((first, _)) = oldest_video_pair(samples) else {
        return false;
    };
    let SampleKind::Video { jpeg: first_jpeg } = &first.kind else {
        return false;
    };

    let end_ts = first.ts_ms.saturating_add(window_ms.max(0));
    let within: Vec<&Sample> = samples
        .iter()
        .copied()
        .filter(|s| matches!(s.kind, SampleKind::Video { .. }) && s.ts_ms > first.ts_ms)
        .take_while(|s| s.ts_ms <= end_ts)
        .collect();
    // With too-short inputs (e.g. just two frames), still compare the oldest pair.
    let within = if within.is_empty() {
        let Some((_, second)) = oldest_video_pair(samples) else {
            return false;
        };
        vec![second]
    } else {
        within
    };

    // Collapse runs of identical JPEGs (static camera) so every real change is a candidate.
    let mut distinct: Vec<&[u8]> = Vec::new();
    let mut prev_jpeg = first_jpeg.as_ref();
    for sample in &within {
        let SampleKind::Video { jpeg } = &sample.kind else {
            continue;
        };
        if jpeg.as_ref() != prev_jpeg {
            distinct.push(jpeg.as_ref());
            prev_jpeg = jpeg.as_ref();
        }
    }

    // Use the first decodable frame as the baseline; a single corrupt frame does not
    // disable detection for the rest of the window.
    let mut baseline: Option<RgbImage> = None;
    let mut prev_img: Option<RgbImage> = None;
    let mut active_mask: Vec<u8> = Vec::new();
    for jpeg in std::iter::once(first_jpeg.as_ref()).chain(distinct) {
        let Some((img, orig_w, orig_h)) = decode_thumbnail(jpeg) else {
            continue;
        };
        if let Some(base) = &baseline {
            if base.dimensions() != img.dimensions() {
                continue;
            }
            let prev = prev_img.as_ref().expect("baseline implies previous frame");
            if frame_motion(
                base,
                &img,
                Some(&active_mask),
                pattern,
                threshold,
                tolerance,
            ) || frame_motion(
                prev,
                &img,
                Some(&active_mask),
                pattern,
                threshold,
                tolerance,
            ) {
                return true;
            }
            prev_img = Some(img);
        } else {
            active_mask = match build_mask(mask, pattern, (orig_w, orig_h), img.dimensions()) {
                Some(m) => m,
                None => return false,
            };
            baseline = Some(img.clone());
            prev_img = Some(img);
        }
    }
    false
}

/// Identity of a cached frame. `Bytes` clones share an allocation, so pointer + length
/// plus a small content fingerprint avoids hashing multi-KB JPEG payloads on every tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct FrameKey {
    ts_ms: i64,
    ptr: usize,
    len: usize,
    fingerprint: u64,
}

impl FrameKey {
    fn new(ts_ms: i64, jpeg: &[u8]) -> Self {
        Self {
            ts_ms,
            ptr: jpeg.as_ptr() as usize,
            len: jpeg.len(),
            fingerprint: jpeg_fingerprint(jpeg),
        }
    }
}

fn jpeg_fingerprint(jpeg: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x1000_0000_01b3;
    let mut hash = FNV_OFFSET ^ jpeg.len() as u64;
    for &byte in jpeg.iter().take(32).chain(jpeg.iter().rev().take(32)) {
        hash = (hash ^ byte as u64).wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Triggers once per motion episode by inspecting the oldest `movement_window_secs` of ring time.
///
/// Unlike wall-clock sustained tracking on the newest frames, this anchors detection at the
/// *start* of the ring. As soon as a movement event reaches the oldest edge, the complete ring
/// contains the event plus the following `ring.duration_secs`, so a trigger exports the whole ring.
#[derive(Debug)]
pub struct MotionDetector {
    enabled: bool,
    threshold: u8,
    tolerance: u8,
    window_ms: i64,
    pattern: MotionMaskPattern,
    armed: bool,
    /// Wall-clock time of the last trigger, used to bound the disarm period.
    disarmed_since_wall_ms: Option<i64>,
    /// Wall-clock time of the most recent strong motion seen in the newest frames.
    last_motion_wall_ms: Option<i64>,
    /// Ring timestamp of that most recent live motion, used to wait until the same
    /// episode has scrolled out of the inspected ring-start window before re-arming.
    last_motion_ts_ms: Option<i64>,
    /// Identity of the newest live frame last inspected (timestamp + JPEG length).
    last_live_id: Option<(i64, usize)>,
    /// Identity of the oldest and newest frames and the frame count of the last inspected
    /// ring-start window. An append-only chronological ring cannot change without changing it.
    last_window_id: Option<(FrameKey, FrameKey, usize)>,
    /// Cached ROI mask for the current pattern and thumbnail dimensions.
    cached_mask: Option<(MotionMaskPattern, u32, u32, Vec<u8>)>,
    /// Downsampled thumbnails of frames inside the inspected window, keyed by [`FrameKey`]
    /// so each frame is decoded only once even though the same window is re-checked every
    /// `MONITOR_INTERVAL_MS`.
    cache: HashMap<FrameKey, Arc<RgbImage>>,
    /// Eviction order for `cache`, oldest first.
    order: VecDeque<FrameKey>,
    /// Percentage-vs-threshold outcome of frame pairs already compared, keyed by the
    /// identity of *both* frames. While the window slides, consecutive pairs keep their
    /// identity, so a tick only pays for pairs involving genuinely new frames instead
    /// of re-running every comparison in the window.
    pair_cache: HashMap<(FrameKey, FrameKey), bool>,
    /// Number of JPEG decodes performed since construction.
    decodes: u64,
}

impl MotionDetector {
    pub fn new(cfg: &CaptureConfig) -> Self {
        Self {
            enabled: cfg.movement_detection,
            threshold: cfg.movement_threshold,
            tolerance: cfg.movement_pixel_tolerance,
            window_ms: cfg
                .movement_window_secs
                .saturating_mul(1000)
                .min(i64::MAX as u64) as i64,
            pattern: cfg.movement_mask,
            armed: true,
            disarmed_since_wall_ms: None,
            last_motion_wall_ms: None,
            last_motion_ts_ms: None,
            last_live_id: None,
            last_window_id: None,
            cached_mask: None,
            cache: HashMap::new(),
            order: VecDeque::new(),
            pair_cache: HashMap::new(),
            decodes: 0,
        }
    }

    fn get_or_decode(&mut self, key: FrameKey, jpeg: &[u8]) -> Option<Arc<RgbImage>> {
        if let Some(img) = self.cache.get(&key) {
            return Some(Arc::clone(img));
        }
        let (img, _, _) = decode_thumbnail(jpeg)?;
        self.decodes += 1;
        let img = Arc::new(img);
        self.cache.insert(key, Arc::clone(&img));
        self.order.push_back(key);
        Some(img)
    }

    fn prune_cache(&mut self, oldest_ts_ms: i64) {
        while self
            .order
            .front()
            .is_some_and(|key| key.ts_ms < oldest_ts_ms)
        {
            let key = self.order.pop_front().unwrap();
            self.cache.remove(&key);
        }
        if self.cache.len() > MAX_CACHE_FRAMES {
            let excess = self.cache.len() - MAX_CACHE_FRAMES;
            for key in self.order.drain(..excess) {
                self.cache.remove(&key);
            }
        }
        // Pair results are only meaningful while both frames are still in the window.
        self.pair_cache
            .retain(|(a, b), _| a.ts_ms >= oldest_ts_ms && b.ts_ms >= oldest_ts_ms);
    }

    fn mask_for(&mut self, width: u32, height: u32) -> &[u8] {
        let pattern = self.pattern;
        if !self
            .cached_mask
            .as_ref()
            .is_some_and(|(p, w, h, _)| *p == pattern && *w == width && *h == height)
        {
            let mask = generate_motion_mask(pattern, width, height);
            self.cached_mask = Some((pattern, width, height, mask));
        }
        &self.cached_mask.as_ref().unwrap().3
    }

    /// Returns the timestamp of the newest frame examined when motion is found.
    fn detect_in_frames(&mut self, frames: &[Sample]) -> Option<i64> {
        let first = frames.first()?;
        if frames.len() < 2 || !matches!(first.kind, SampleKind::Video { .. }) {
            return None;
        }

        self.prune_cache(first.ts_ms);

        // Use the first decodable frame as the baseline so a single corrupt frame does not
        // disable detection for the rest of the window.
        let mut baseline: Option<(FrameKey, Arc<RgbImage>)> = None;
        let mut prev: Option<(FrameKey, Arc<RgbImage>)> = None;
        let mut prev_jpeg: &[u8] = &[];
        for sample in frames {
            let SampleKind::Video { jpeg } = &sample.kind else {
                continue;
            };
            if jpeg.as_ref() == prev_jpeg {
                continue;
            }
            prev_jpeg = jpeg.as_ref();
            let key = FrameKey::new(sample.ts_ms, jpeg);
            let Some(img) = self.get_or_decode(key, jpeg) else {
                continue;
            };
            let entry = (key, img);
            let Some(base) = baseline.as_ref() else {
                baseline = Some(entry.clone());
                prev = Some(entry);
                continue;
            };
            if entry.1.dimensions() != base.1.dimensions() {
                continue;
            }
            let prev_entry = prev.as_ref().expect("baseline implies previous frame");
            if self.motion_between(base, &entry) || self.motion_between(prev_entry, &entry) {
                return Some(sample.ts_ms);
            }
            prev = Some(entry);
        }
        None
    }

    /// Threshold comparison for one frame pair, memoized by the identity of both frames:
    /// a sliding window only recomputes pairs that involve a frame it has not seen before.
    fn motion_between(
        &mut self,
        a: &(FrameKey, Arc<RgbImage>),
        b: &(FrameKey, Arc<RgbImage>),
    ) -> bool {
        if a.1.dimensions() != b.1.dimensions() {
            return false;
        }
        // Order the pair so the same two frames share one entry regardless of direction.
        let (first, second) = if a.0 <= b.0 { (a, b) } else { (b, a) };
        let pair = (first.0, second.0);
        if let Some(&known) = self.pair_cache.get(&pair) {
            return known;
        }
        let (pattern, threshold, tolerance) = (self.pattern, self.threshold, self.tolerance);
        let mask = self.mask_for(second.1.width(), second.1.height());
        let hit = frame_motion(
            &first.1,
            &second.1,
            Some(mask),
            pattern,
            threshold,
            tolerance,
        );
        self.pair_cache.insert(pair, hit);
        hit
    }

    /// Returns whether consecutive distinct frames in the newest part of the ring show
    /// motion. Unlike [`Self::detect_in_frames`], this does not compare against a distant
    /// baseline, so slow exposure/scene drift cannot keep the detector disarmed.
    fn detect_live_motion(&mut self, frames: &[Sample]) -> bool {
        let mut prev: Option<(FrameKey, Arc<RgbImage>)> = None;
        let mut prev_jpeg: &[u8] = &[];
        for sample in frames {
            let SampleKind::Video { jpeg } = &sample.kind else {
                continue;
            };
            if jpeg.as_ref() == prev_jpeg {
                continue;
            }
            prev_jpeg = jpeg.as_ref();
            let key = FrameKey::new(sample.ts_ms, jpeg);
            let Some(img) = self.get_or_decode(key, jpeg) else {
                continue;
            };
            let entry = (key, img);
            if let Some(p) = prev.as_ref()
                && p.1.dimensions() == entry.1.dimensions()
                && self.motion_between(p, &entry)
            {
                return true;
            }
            prev = Some(entry);
        }
        false
    }

    /// Checks the start of the ring; returns `true` when a complete-ring export should fire.
    pub fn check_ring_at(&mut self, ring: &RingBuffer, now_ms: i64) -> bool {
        if !self.enabled {
            return false;
        }

        // Inspect the live (newest) frames for re-arming. A 5 s ring-start window always
        // holds some slow drift or sensor noise on a real camera; requiring that whole
        // window to be motionless would keep the detector disarmed forever after a trigger.
        let live = ring.newest_video_frames_in_window(MIN_REARM_CALM_MS, MAX_LIVE_FRAMES);
        let newest_live = live.last().map(|s| (s.ts_ms, s.len()));
        if !self.armed && newest_live.is_some() && self.last_live_id != newest_live {
            self.last_live_id = newest_live;
            if self.detect_live_motion(&live) {
                self.last_motion_wall_ms = Some(now_ms);
                self.last_motion_ts_ms = newest_live.map(|(ts, _)| ts);
            }
        }

        let frames = ring.oldest_video_frames_in_window(self.window_ms, MAX_RING_START_FRAMES);
        let window_id = match (frames.first(), frames.last()) {
            (
                Some(Sample {
                    ts_ms: first_ts,
                    kind: SampleKind::Video { jpeg: first_jpeg },
                }),
                Some(Sample {
                    ts_ms: last_ts,
                    kind: SampleKind::Video { jpeg: last_jpeg },
                }),
            ) => Some((
                FrameKey::new(*first_ts, first_jpeg),
                FrameKey::new(*last_ts, last_jpeg),
                frames.len(),
            )),
            _ => None,
        };
        if window_id.is_some() && self.last_window_id == window_id {
            return false; // Ring-start window is unchanged; detection result cannot change.
        }
        self.last_window_id = window_id;

        let motion_ts = self.detect_in_frames(&frames);
        if !self.armed {
            let calm_gap = self.last_motion_wall_ms.is_some_and(|last| {
                now_ms.saturating_sub(last) >= MIN_REARM_CALM_MS
            });
            // A whole-window calm result ends the episode immediately; otherwise wait
            // until the live scene has been calm AND the triggering frames have scrolled
            // past the ring-start window. Slow exposure drift in the window must not
            // keep a real camera permanently disarmed.
            let episode_left_ring_start = self.last_motion_ts_ms.is_some_and(|ts| {
                frames.first().is_some_and(|first| first.ts_ms > ts)
            });
            let over_cap = self
                .disarmed_since_wall_ms
                .is_some_and(|since| now_ms.saturating_sub(since) >= MAX_DISARM_MS);
            if (calm_gap && (motion_ts.is_none() || episode_left_ring_start)) || over_cap {
                self.armed = true;
                self.disarmed_since_wall_ms = None;
                self.last_motion_wall_ms = None;
                self.last_motion_ts_ms = None;
            }
        }

        if motion_ts.is_some() && self.armed {
            self.armed = false;
            self.disarmed_since_wall_ms = Some(now_ms);
            self.last_motion_wall_ms = Some(now_ms);
            self.last_motion_ts_ms = newest_live.map(|(ts, _)| ts);
            self.last_live_id = newest_live;
            true
        } else {
            false
        }
    }

    /// Checks the start of the ring using the current wall-clock time.
    pub fn check_ring(&mut self, ring: &RingBuffer) -> bool {
        self.check_ring_at(ring, now_ms())
    }

    /// Drops cached thumbnails after the ring has been drained by a motion export.
    /// The disarm state is deliberately preserved: continuing movement in the fresh
    /// ring must not trigger a second export for the same episode.
    pub fn on_ring_cleared(&mut self) {
        self.last_window_id = None;
        self.last_live_id = None;
        self.cache.clear();
        self.order.clear();
        self.pair_cache.clear();
    }

    #[cfg(test)]
    pub(crate) fn decodes(&self) -> u64 {
        self.decodes
    }

    #[cfg(test)]
    pub(crate) fn cache_len(&self) -> usize {
        self.cache.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::Sample;
    use bytes::Bytes;
    use image::RgbImage;

    const W: u32 = 40;
    const H: u32 = 30;

    fn jpeg_with_rect(x0: u32, y0: u32, x1: u32, y1: u32) -> Bytes {
        let mut img = RgbImage::from_pixel(W, H, image::Rgb([10, 10, 10]));
        for y in y0..y1 {
            for x in x0..x1 {
                img.put_pixel(x, y, image::Rgb([240, 240, 240]));
            }
        }
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(&img)
            .unwrap();
        Bytes::from(out)
    }

    fn video(ts_ms: i64, jpeg: Bytes) -> Sample {
        Sample {
            ts_ms,
            kind: SampleKind::Video { jpeg },
        }
    }

    #[test]
    fn mask_patterns_cover_expected_regions() {
        let full = generate_motion_mask(MotionMaskPattern::Full, W, H);
        assert_eq!(full.len(), (W as usize * H as usize).div_ceil(8));
        assert_eq!(mask_bit_count(&full), W as usize * H as usize);

        let center = generate_motion_mask(MotionMaskPattern::Center, W, H);
        assert_eq!(mask_bit_count(&center), (W / 2) as usize * (H / 2) as usize);
        assert!(mask_bit(&center, W / 2, H / 2, W));
        assert!(!mask_bit(&center, 0, 0, W));
        assert!(!mask_bit(&center, W - 1, H - 1, W));

        let lower = generate_motion_mask(MotionMaskPattern::LowerThird, W, H);
        assert_eq!(mask_bit_count(&lower), (H / 3) as usize * W as usize);
        assert!(!mask_bit(&lower, W / 2, H / 3 - 1, W));
        assert!(mask_bit(&lower, W / 2, H - 1, W));
    }

    #[test]
    fn non_byte_aligned_width_mask_is_exact() {
        let (w, h) = (13u32, 11u32);
        let full = generate_motion_mask(MotionMaskPattern::Full, w, h);
        assert_eq!(mask_bit_count(&full), (w * h) as usize);
        assert!(mask_bit(&full, w - 1, h - 1, w));
        assert_eq!(full.last().unwrap() & 1, 0); // trailing padding bit stays clear

        let lower = generate_motion_mask(MotionMaskPattern::LowerThird, w, h);
        assert_eq!(mask_bit_count(&lower), (w * (h / 3)) as usize);
        assert!(!mask_bit(&lower, 0, h - h / 3 - 1, w));
        assert!(mask_bit(&lower, w - 1, h - 1, w));
    }

    #[test]
    fn full_mask_detects_changes_anywhere() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        let corner = jpeg_with_rect(0, 0, 20, 15);
        let pct = masked_frame_diff_pct(&base, &corner, None, MotionMaskPattern::Full, 20).unwrap();
        assert!(pct > 20.0, "expected motion in full frame, got {pct}%");
    }

    #[test]
    fn roi_mask_ignores_changes_outside_region() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        let top = jpeg_with_rect(0, 0, 40, 7);
        let bottom = jpeg_with_rect(0, 22, 40, 30);
        let lower = generate_motion_mask(MotionMaskPattern::LowerThird, W, H);

        let pct_top =
            masked_frame_diff_pct(&base, &top, Some(&lower), MotionMaskPattern::LowerThird, 20)
                .unwrap();
        assert_eq!(pct_top, 0.0, "top-of-frame change must be masked out");

        let pct_bottom = masked_frame_diff_pct(
            &base,
            &bottom,
            Some(&lower),
            MotionMaskPattern::LowerThird,
            20,
        )
        .unwrap();
        assert!(pct_bottom > 30.0, "bottom-of-frame change must be detected");

        let center = generate_motion_mask(MotionMaskPattern::Center, W, H);
        let pct_corner =
            masked_frame_diff_pct(&base, &top, Some(&center), MotionMaskPattern::Center, 20)
                .unwrap();
        assert_eq!(pct_corner, 0.0, "center mask must ignore top strip");
    }

    #[test]
    fn full_mask_fast_path_requires_all_monitored_bits() {
        // 3x3 = 9 pixels, 2 mask bytes (7 padding bits). This mask sets 9 bits in
        // total (7 valid + 2 padding) while leaving pixel (0, 0) unmonitored.
        let base = RgbImage::from_pixel(3, 3, image::Rgb([10, 10, 10]));
        let mut moved = base.clone();
        moved.put_pixel(0, 0, image::Rgb([240, 240, 240]));
        let mask = [0x7Fu8, 0xC0];
        let pct = masked_rgb_diff_pct(
            &base,
            &moved,
            Some(&mask),
            MotionMaskPattern::Full,
            PIXEL_DIFF_TOLERANCE,
        )
        .unwrap();
        assert_eq!(pct, 0.0, "unmonitored pixel must not take the full-mask fast path");

        // Setting the remaining valid bit makes every pixel monitored.
        let full_pct = masked_rgb_diff_pct(
            &RgbImage::from_pixel(3, 3, image::Rgb([10, 10, 10])),
            &moved,
            Some(&[0xFF, 0x80]),
            MotionMaskPattern::Full,
            PIXEL_DIFF_TOLERANCE,
        )
        .unwrap();
        assert!(full_pct > 90.0, "full mask must detect the change, got {full_pct}%");
    }

    #[test]
    fn too_short_mask_never_triggers() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        let moved = jpeg_with_rect(0, 0, 40, 30);
        let short = [0xFFu8; 4];
        assert_eq!(
            masked_frame_diff_pct(&base, &moved, Some(&short), MotionMaskPattern::Full, 20),
            None
        );
        let samples = [video(0, base), video(100, moved)];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(!is_motion_at_ring_start(&refs, Some(&short)));
    }

    #[test]
    fn detects_motion_only_within_ring_start_window() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        let moved = jpeg_with_rect(0, 0, 24, 20);
        // Change at the end of the ring, well after the inspected window: no trigger.
        let samples = [
            video(0, base.clone()),
            video(100, base.clone()),
            video(200, base.clone()),
            video(6_000, moved.clone()),
        ];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(!motion_at_ring_start(
            &refs,
            None,
            MotionMaskPattern::Full,
            5,
            1_000
        ));

        // Same change inside the inspected ring-start window: trigger.
        let samples = [
            video(0, base.clone()),
            video(100, base.clone()),
            video(200, base.clone()),
            video(800, moved),
        ];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(motion_at_ring_start(
            &refs,
            None,
            MotionMaskPattern::Full,
            5,
            1_000
        ));
    }

    #[test]
    fn ignores_audio_and_incomplete_or_invalid_frames() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        let moved = jpeg_with_rect(0, 0, 24, 20);
        let audio = Sample {
            ts_ms: 50,
            kind: SampleKind::Audio {
                data: Bytes::from_static(&[1, 2, 3, 4]),
                compressed: false,
            },
        };
        let samples = [
            audio.clone(),
            video(0, base.clone()),
            audio,
            video(100, moved),
        ];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(is_motion_at_ring_start(&refs, None));

        let single = [video(0, base.clone())];
        let refs: Vec<&Sample> = single.iter().collect();
        assert!(!is_motion_at_ring_start(&refs, None));

        let invalid = [
            video(0, Bytes::from_static(&[0xFF; 1024])),
            video(100, base),
        ];
        let refs: Vec<&Sample> = invalid.iter().collect();
        assert!(!is_motion_at_ring_start(&refs, None));
    }

    fn ring_with_pair(first: Bytes, second: Bytes) -> RingBuffer {
        let ring = RingBuffer::new(30_000, 16 * 1024 * 1024, false);
        ring.push(video(0, first));
        ring.push(video(66, second));
        ring
    }

    #[test]
    fn detector_triggers_on_short_motion_followed_by_stillness() {
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 5,
            movement_mask: MotionMaskPattern::LowerThird,
            ..Default::default()
        };
        let mut detector = MotionDetector::new(&cfg);

        let calm = jpeg_with_rect(0, 0, 0, 0);
        let bottom = jpeg_with_rect(0, 22, 40, 30);
        let top = jpeg_with_rect(0, 0, 40, 7);

        // Motion outside the LowerThird ROI must never trigger.
        let top_ring = ring_with_pair(calm.clone(), top);
        assert!(!detector.check_ring_at(&top_ring, 10_000));

        // A brief movement inside the ROI (F0 -> F1) followed by stillness must trigger
        // immediately when it reaches the start of the ring, without waiting 5s of motion.
        let motion_ring = ring_with_pair(calm.clone(), bottom);
        assert!(detector.check_ring_at(&motion_ring, 20_000));
        assert!(!detector.check_ring_at(&motion_ring, 20_200));

        // Re-arm only when motion disappears from the ring start.
        let calm_ring = ring_with_pair(calm.clone(), calm);
        assert!(!detector.check_ring_at(&calm_ring, 21_000));
        assert!(detector.check_ring_at(&motion_ring, 22_000));
    }

    /// Simulates a 15 fps camera with a movement event that starts at `event_start_ms`,
    /// moves for `event_duration_ms`, and leaves a changed scene afterwards.
    fn simulate_ring(
        ring_ms: u64,
        cfg: CaptureConfig,
        event_start_ms: i64,
        event_duration_ms: i64,
    ) -> (RingBuffer, Option<i64>) {
        let ring = RingBuffer::new(ring_ms, 16 * 1024 * 1024, false);
        let mut detector = MotionDetector::new(&cfg);
        let calm = jpeg_with_rect(0, 0, 0, 0);
        let moving_a = jpeg_with_rect(0, 0, 18, 30);
        let moving_b = jpeg_with_rect(18, 0, 36, 30);
        let stopped = jpeg_with_rect(14, 0, 32, 30);
        let mut first_trigger = None;

        // 200 frames at ~66 ms (13.2 s) is enough for a 4 s ring to pass the event completely.
        for step in 0..200i64 {
            let ts = step * 66;
            let jpeg = if ts < event_start_ms {
                calm.clone()
            } else if ts < event_start_ms + event_duration_ms {
                if step % 2 == 0 {
                    moving_a.clone()
                } else {
                    moving_b.clone()
                }
            } else {
                stopped.clone()
            };
            ring.push(video(ts, jpeg));
            if detector.check_ring_at(&ring, ts) {
                first_trigger.get_or_insert(ts);
            }
        }
        (ring, first_trigger)
    }

    #[test]
    fn walking_event_triggers_when_it_reaches_ring_start() {
        let ring_ms = 4_000;
        let event_start_ms = 2_000;
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 0, // compare the oldest pair only
            movement_mask: MotionMaskPattern::Full,
            ..Default::default()
        };
        let (_ring, trigger) = simulate_ring(ring_ms, cfg.clone(), event_start_ms, 400);
        let triggered_at = trigger.expect("walking event was never detected");
        assert!(
            (triggered_at >= event_start_ms + ring_ms as i64 - 66)
                && (triggered_at <= event_start_ms + ring_ms as i64 + 132),
            "trigger must fire when the movement reaches the oldest edge of the ring, got {triggered_at}ms"
        );

        // With a 2 s inspection window, a brief movement followed by stillness is also caught.
        let cfg_window = CaptureConfig {
            movement_window_secs: 2,
            ..cfg
        };
        let (_ring, trigger) = simulate_ring(ring_ms, cfg_window, event_start_ms, 400);
        assert!(
            trigger.is_some_and(|ts| ts >= event_start_ms + ring_ms as i64 - 2_000
                && ts <= event_start_ms + ring_ms as i64 + 66),
            "movement inside the ring-start window must trigger: {trigger:?}"
        );
    }

    #[test]
    fn roi_mask_prevents_outside_motion_from_triggering_in_ring() {
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 2,
            movement_mask: MotionMaskPattern::LowerThird,
            ..Default::default()
        };
        // All changes are in the top 7 rows, above the LowerThird ROI.
        let ring = RingBuffer::new(4_000, 16 * 1024 * 1024, false);
        let calm = jpeg_with_rect(0, 0, 0, 0);
        let top = jpeg_with_rect(0, 0, 40, 7);
        for step in 0..100i64 {
            ring.push(video(
                step * 66,
                if step % 2 == 0 {
                    calm.clone()
                } else {
                    top.clone()
                },
            ));
        }
        let mut detector = MotionDetector::new(&cfg);
        for step in 0..100i64 {
            assert!(!detector.check_ring_at(&ring, step * 66));
        }
    }

    #[test]
    fn threshold_controls_sensitivity_to_small_movements() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        let small = jpeg_with_rect(0, 0, 6, 6); // ~3% of the frame
        let big = jpeg_with_rect(0, 0, 20, 20); // ~33% of the frame
        let pct_small =
            masked_frame_diff_pct(&base, &small, None, MotionMaskPattern::Full, 20).unwrap();
        let pct_big =
            masked_frame_diff_pct(&base, &big, None, MotionMaskPattern::Full, 20).unwrap();
        assert!(pct_small > 1.0 && pct_small < 5.0, "small: {pct_small}%");
        assert!(pct_big > 5.0, "big: {pct_big}%");
        assert!(!motion_at_ring_start(
            &[&video(0, base.clone()), &video(100, small.clone())],
            None,
            MotionMaskPattern::Full,
            5,
            1000
        ));
        assert!(motion_at_ring_start(
            &[&video(0, base.clone()), &video(100, small)],
            None,
            MotionMaskPattern::Full,
            1,
            1000
        ));
        assert!(motion_at_ring_start(
            &[&video(0, base), &video(100, big)],
            None,
            MotionMaskPattern::Full,
            5,
            1000
        ));
    }

    /// Simulates a person stepping in front of the camera for `event_frames` frames and then
    /// leaving, so the scene returns to the exact pre-event image.
    fn simulate_transient_crossing(
        ring_ms: u64,
        cfg: CaptureConfig,
        event_start_ms: i64,
        event_frames: i64,
    ) -> Option<(i64, crate::ring::RingStats)> {
        let ring = RingBuffer::new(ring_ms, 16 * 1024 * 1024, false);
        let mut detector = MotionDetector::new(&cfg);
        let calm = jpeg_with_rect(0, 0, 0, 0);
        let in_front = jpeg_with_rect(0, 0, 24, 20);
        for step in 0..320i64 {
            let ts = step * 66;
            let offset = (ts - event_start_ms) / 66;
            let jpeg = if offset >= 0 && offset < event_frames {
                in_front.clone()
            } else {
                calm.clone()
            };
            ring.push(video(ts, jpeg));
            if detector.check_ring_at(&ring, ts) {
                return Some((ts, ring.stats()));
            }
        }
        None
    }

    #[test]
    fn fast_transient_crossing_returning_to_baseline_triggers() {
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 5,
            movement_mask: MotionMaskPattern::Full,
            ..Default::default()
        };
        // One 66 ms frame in front of the camera, then back to identical calm scene.
        let event_start = 10_000i64; // ring is already full when the person walks past
        let (ts, stats) = simulate_transient_crossing(8_000, cfg, event_start, 1)
            .expect("fast walk-by was not detected");
        assert!(
            ts >= event_start + 8_000 - 5_000 - 66,
            "detection fired too early at {ts}ms (motion still at the end of the ring)"
        );
        let oldest = stats.oldest_ts_ms.unwrap();
        let newest = stats.newest_ts_ms.unwrap();
        assert!(oldest <= event_start && event_start < newest);
        assert!(
            newest - event_start >= 2_000,
            "complete ring should include footage after the event"
        );
    }

    #[test]
    fn tolerance_controls_sensitivity_to_subtle_changes() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        // Localized subtle change on half the frame (a uniform change is treated as
        // an illumination shift and ignored).
        let mut subtle = RgbImage::from_pixel(W, H, image::Rgb([10, 10, 10]));
        for y in 0..H {
            for x in 0..W / 2 {
                subtle.put_pixel(x, y, image::Rgb([25, 10, 10]));
            }
        }
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(&subtle)
            .unwrap();
        let base_img = image::load_from_memory(&base).unwrap().into_rgb8();
        let subtle_img = image::load_from_memory(&out).unwrap().into_rgb8();
        let pct_default =
            masked_rgb_diff_pct(&base_img, &subtle_img, None, MotionMaskPattern::Full, 20).unwrap();
        let pct_low =
            masked_rgb_diff_pct(&base_img, &subtle_img, None, MotionMaskPattern::Full, 5).unwrap();
        assert_eq!(pct_default, 0.0);
        assert!(pct_low > 90.0, "low tolerance should catch subtle changes");
    }

    #[test]
    fn window_detects_brief_change_between_non_adjacent_frames() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        let moved = jpeg_with_rect(0, 0, 24, 20);
        let samples = [
            video(0, base.clone()),
            video(100, base.clone()),
            video(200, base.clone()),
            video(300, moved.clone()),
            video(400, moved.clone()),
        ];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(motion_at_ring_start(
            &refs,
            None,
            MotionMaskPattern::Full,
            5,
            500
        ));
        // Outside the inspected window: F0 and the window frames are all calm.
        assert!(!motion_at_ring_start(
            &refs[..3],
            None,
            MotionMaskPattern::Full,
            5,
            150
        ));
    }

    fn jpeg_with_rgb(r: u8, g: u8, b: u8) -> Bytes {
        let img = RgbImage::from_pixel(W, H, image::Rgb([r, g, b]));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(&img)
            .unwrap();
        Bytes::from(out)
    }

    #[test]
    fn one_frame_transient_is_not_missed_among_many_distinct_frames() {
        // Real camera JPEGs are rarely byte-identical, so a 5s window at 15fps holds
        // ~75 distinct frames. Stride subsampling used to skip short events entirely.
        let intruder = jpeg_with_rect(0, 0, 24, 20);
        let mut samples = Vec::new();
        for step in 0..40i64 {
            let k = step as u32;
            let jpeg = if step == 3 {
                intruder.clone()
            } else {
                // Distinct JPEG bytes with sub-tolerance per-channel noise (<= 9).
                jpeg_with_rgb(10 + (k % 10) as u8, 10 + ((k / 10) % 10) as u8, 10)
            };
            samples.push(video(step * 66, jpeg));
        }
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(
            motion_at_ring_start(&refs, None, MotionMaskPattern::Full, 5, 5_000),
            "a single-frame walk-by inside the inspection window must be detected"
        );
    }

    #[test]
    fn detector_decodes_each_frame_only_once() {
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 5,
            movement_mask: MotionMaskPattern::Full,
            ..Default::default()
        };
        let mut detector = MotionDetector::new(&cfg);
        let ring = RingBuffer::new(10_000, 16 * 1024 * 1024, false);
        // Sub-tolerance brightness noise so every JPEG is distinct but the scene is calm.
        for step in 0..40i64 {
            let k = step as u32;
            ring.push(video(
                step * 66,
                jpeg_with_rgb(10 + (k % 10) as u8, 10 + ((k / 10) % 10) as u8, 10),
            ));
            detector.check_ring_at(&ring, step * 66);
        }
        let decodes_after_fill = detector.decodes();
        assert!(
            (25..=40).contains(&decodes_after_fill),
            "each distinct JPEG is decoded once: {decodes_after_fill}"
        );
        assert_eq!(detector.cache_len(), decodes_after_fill as usize);
        for _ in 0..10 {
            assert!(!detector.check_ring_at(&ring, 3_000));
        }
        assert_eq!(
            detector.decodes(),
            decodes_after_fill,
            "re-checking an unchanged ring must reuse cached thumbnails"
        );
    }

    #[test]
    fn large_frame_downsampling_preserves_roi_and_mask_projection() {
        let (w, h) = (640u32, 480u32);
        let mut img = RgbImage::from_pixel(w, h, image::Rgb([10, 10, 10]));
        // 25% of the frame, inside the LowerThird ROI.
        for y in 320..440 {
            for x in 100..540 {
                img.put_pixel(x, y, image::Rgb([240, 240, 240]));
            }
        }
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
            .encode_image(&img)
            .unwrap();
        let moved = Bytes::from(out);
        let mut calm_out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut calm_out, 80)
            .encode_image(&RgbImage::from_pixel(w, h, image::Rgb([10, 10, 10])))
            .unwrap();
        let calm = Bytes::from(calm_out);

        let ring = ring_with_pair(calm.clone(), moved.clone());
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 5,
            movement_mask: MotionMaskPattern::LowerThird,
            ..Default::default()
        };
        let mut detector = MotionDetector::new(&cfg);
        assert!(detector.check_ring_at(&ring, 1_000));

        // Explicit full-resolution mask must also be projected onto downsampled frames.
        let mask = generate_motion_mask(MotionMaskPattern::LowerThird, w, h);
        let calm_img = image::load_from_memory(&calm).unwrap().into_rgb8();
        let moved_img = image::load_from_memory(&moved).unwrap().into_rgb8();
        let thumb_dims = downsample_rgb(&calm_img, DETECTOR_MAX_DIM)
            .unwrap()
            .dimensions();
        let projected = build_mask(
            Some(&mask),
            MotionMaskPattern::LowerThird,
            (w, h),
            thumb_dims,
        )
        .unwrap();
        let pct = masked_rgb_diff_pct(
            &downsample_rgb(&calm_img, DETECTOR_MAX_DIM).unwrap(),
            &downsample_rgb(&moved_img, DETECTOR_MAX_DIM).unwrap(),
            Some(&projected),
            MotionMaskPattern::LowerThird,
            PIXEL_DIFF_TOLERANCE,
        )
        .unwrap();
        assert!(
            pct > 5.0,
            "projected ROI mask should detect motion, got {pct}%"
        );
    }

    #[test]
    fn detector_skips_corrupt_oldest_frame() {
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 5,
            movement_mask: MotionMaskPattern::Full,
            ..Default::default()
        };
        let mut detector = MotionDetector::new(&cfg);
        let ring = RingBuffer::new(10_000, 16 * 1024 * 1024, false);
        ring.push(video(0, Bytes::from_static(&[0xFF; 1024])));
        ring.push(video(66, jpeg_with_rect(0, 0, 0, 0)));
        ring.push(video(132, jpeg_with_rect(0, 0, 24, 20)));
        assert!(detector.check_ring_at(&ring, 200));
    }

    #[test]
    fn uniform_illumination_changes_are_ignored() {
        let mut dark = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut dark, 95)
            .encode_image(&RgbImage::from_pixel(W, H, image::Rgb([10, 10, 10])))
            .unwrap();
        let mut bright = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bright, 95)
            .encode_image(&RgbImage::from_pixel(W, H, image::Rgb([240, 240, 240])))
            .unwrap();
        let dark = Bytes::from(dark);
        let bright = Bytes::from(bright);

        let pct = masked_frame_diff_pct(&dark, &bright, None, MotionMaskPattern::Full, 20).unwrap();
        assert_eq!(pct, 0.0, "uniform exposure jump must not count as motion");

        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 5,
            movement_mask: MotionMaskPattern::LowerThird,
            ..Default::default()
        };
        let mut detector = MotionDetector::new(&cfg);
        let ring = ring_with_pair(dark.clone(), bright.clone());
        assert!(!detector.check_ring_at(&ring, 1_000));

        // A local movement on top of a global exposure shift must still be detected.
        let mut exposure_plus_object = RgbImage::from_pixel(W, H, image::Rgb([40, 40, 40]));
        for y in 24..30 {
            for x in 0..20 {
                exposure_plus_object.put_pixel(x, y, image::Rgb([250, 250, 250]));
            }
        }
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(&exposure_plus_object)
            .unwrap();
        let ring = ring_with_pair(dark, Bytes::from(out));
        assert!(detector.check_ring_at(&ring, 2_000));
    }

    #[test]
    fn detector_re_arms_only_after_a_calm_gap() {
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 1,
            movement_mask: MotionMaskPattern::Full,
            ..Default::default()
        };
        let calm = jpeg_with_rect(0, 0, 0, 0);
        let motion = jpeg_with_rect(0, 0, 24, 20);

        // Continuous movement must trigger once, even with a calm ring window afterwards.
        let mut detector = MotionDetector::new(&cfg);
        let ring = RingBuffer::new(10_000, 16 * 1024 * 1024, false);
        let mut triggers = 0;
        for step in 0..220i64 {
            let ts = step * 66;
            let jpeg = if (30..100).contains(&step) {
                motion.clone()
            } else {
                calm.clone()
            };
            ring.push(video(ts, jpeg));
            if detector.check_ring_at(&ring, ts) {
                triggers += 1;
            }
        }
        assert_eq!(triggers, 1, "one movement episode must trigger once");

        // A distinct later event separated by a calm gap must trigger again.
        let mut detector = MotionDetector::new(&cfg);
        let ring = RingBuffer::new(10_000, 16 * 1024 * 1024, false);
        let mut triggers = Vec::new();
        for step in 0..300i64 {
            let ts = step * 66;
            let jpeg = if step == 30 || step == 90 {
                motion.clone()
            } else {
                calm.clone()
            };
            ring.push(video(ts, jpeg));
            if detector.check_ring_at(&ring, ts) {
                triggers.push(ts);
            }
        }
        assert_eq!(
            triggers.len(),
            2,
            "separate episodes must trigger (got {triggers:?})"
        );
    }

    #[test]
    fn detector_re_arms_after_slow_camera_drift() {
        // A real camera has slow scene/exposure drift: consecutive frames change by
        // less than the pixel tolerance, but the oldest frame in the inspection window
        // differs from later frames by more than the threshold. That must not permanently
        // lock out re-arming after a trigger.
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 1,
            movement_mask: MotionMaskPattern::Full,
            movement_pixel_tolerance: 20,
            ..Default::default()
        };
        let ring = RingBuffer::new(8_000, 16 * 1024 * 1024, false);
        let mut detector = MotionDetector::new(&cfg);
        let mut triggers = Vec::new();
        // 180 frames at 66 ms = ~12 s; a distinct large event at step 150.
        for step in 0..180i64 {
            let ts = step * 66;
            let jpeg = if (150..154).contains(&step) {
                // Obvious event covering ~40% of the frame.
                jpeg_with_rect(0, 0, 25, 24)
            } else {
                // Smooth triangular brightness drift (+/-4 per frame) on 25% of the
                // frame: consecutive diff is below tolerance, 15-frame baseline diff
                // stays above it even after the global illumination shift is removed.
                let phase = step % 90;
                let ramp = if phase < 45 { phase } else { 90 - phase };
                let shade = (30 + 4 * ramp) as u8;
                let mut img = RgbImage::from_pixel(W, H, image::Rgb([10, 10, 10]));
                for y in 0..30 {
                    for x in 10..20 {
                        img.put_pixel(x, y, image::Rgb([shade, shade, shade]));
                    }
                }
                let mut out = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
                    .encode_image(&img)
                    .unwrap();
                Bytes::from(out)
            };
            ring.push(video(ts, jpeg));
            if detector.check_ring_at(&ring, ts) {
                triggers.push(ts);
                detector.on_ring_cleared();
            }
        }
        assert!(
            triggers.len() >= 2,
            "a distinct motion event after slow camera drift must trigger (got {triggers:?})"
        );
    }

    #[test]
    fn high_fps_window_is_not_truncated() {
        // 120 fps over a 5 s window = 600 frames; previously capped at 256 frames.
        let ring = RingBuffer::new(10_000, 16 * 1024 * 1024, false);
        let calm = jpeg_with_rect(0, 0, 0, 0);
        let intruder = jpeg_with_rect(0, 0, 24, 20);
        for step in 0..620i64 {
            ring.push(video(
                step * 8,
                if step == 500 {
                    intruder.clone()
                } else {
                    calm.clone()
                },
            ));
        }
        let cfg = CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 5,
            movement_mask: MotionMaskPattern::Full,
            ..Default::default()
        };
        let mut detector = MotionDetector::new(&cfg);
        assert!(
            detector.check_ring_at(&ring, 5_000),
            "event at 4 s into the 5 s window must be inspected"
        );
    }
}
