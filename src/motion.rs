//! Masked motion detection based on the oldest frames of the ring buffer.
//!
//! Detection always looks at the *start* of the ring: the oldest video frame (F0) is compared
//! against frames within the first `movement_window_secs` of ring time, never against the newest
//! frames. That way a movement event is detected as soon as it reaches the oldest edge of the
//! ring — at which point the ring already holds the event followed by up to `ring.duration_secs`
//! of footage, so the trigger exports the complete ring.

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

/// Maximum number of distinct frames decoded from the ring-start window per check.
const MAX_DECODED_FRAMES: usize = 24;

/// Maximum number of oldest video frames fetched for one check.
const MAX_RING_START_FRAMES: usize = 256;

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
            if total_pixels % 8 != 0 {
                if let Some(last) = mask.last_mut() {
                    *last = 0xFF << (8 - (total_pixels % 8));
                }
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

/// Returns the percentage of *monitored* pixels whose RGB channels differ by more than
/// `tolerance`. Returns `None` if the dimensions differ or the mask does not cover the frame.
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
    let mut monitored = 0usize;
    let mut changed = 0usize;
    for y in 0..height {
        for x in 0..width {
            if !mask_bit(mask, x, y, width) {
                continue;
            }
            monitored += 1;
            let idx = ((y as usize) * (width as usize) + (x as usize)) * 3;
            let diff = (0..3)
                .map(|c| prev_raw[idx + c].abs_diff(curr_raw[idx + c]))
                .max()
                .unwrap_or(0);
            if diff > tolerance {
                changed += 1;
            }
        }
    }
    if monitored == 0 {
        return Some(0.0);
    }
    Some(changed as f64 * 100.0 / monitored as f64)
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
/// original scene) is still caught by the consecutive-pair check. At most
/// [`MAX_DECODED_FRAMES`] distinct frames are decoded per check.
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
    let Ok(first_img) = image::load_from_memory(first_jpeg).map(|img| img.into_rgb8()) else {
        // Legacy size-based fallback for undecodable payloads when monitoring the full frame.
        // ROI masks always require real pixel data and never use this fallback.
        if mask.is_none() && pattern == MotionMaskPattern::Full {
            let second_jpeg = match &samples
                .iter()
                .copied()
                .find(|s| matches!(s.kind, SampleKind::Video { .. }) && s.ts_ms > first.ts_ms)
                .or_else(|| oldest_video_pair(samples).map(|(_, s)| s))
                .map(|s| &s.kind)
            {
                Some(SampleKind::Video { jpeg }) => jpeg,
                _ => return false,
            };
            let size_diff = first_jpeg.len().abs_diff(second_jpeg.len());
            return size_diff as f64 / 1024.0 > threshold as f64;
        }
        return false;
    };

    let end_ts = first.ts_ms.saturating_add(window_ms.max(0));
    let mut within: Vec<&Sample> = samples
        .iter()
        .copied()
        .filter(|s| matches!(s.kind, SampleKind::Video { .. }) && s.ts_ms > first.ts_ms)
        .take_while(|s| s.ts_ms <= end_ts)
        .collect();
    // With too-short inputs (e.g. just two frames), still compare the oldest pair.
    if within.is_empty() {
        let Some((_, second)) = oldest_video_pair(samples) else {
            return false;
        };
        within.push(second);
    }

    // Collapse runs of identical JPEGs (static camera) so every real change is a candidate.
    let mut distinct: Vec<&Sample> = Vec::new();
    let mut prev_jpeg = first_jpeg;
    for sample in &within {
        let SampleKind::Video { jpeg } = &sample.kind else {
            continue;
        };
        if jpeg != prev_jpeg {
            distinct.push(sample);
            prev_jpeg = jpeg;
        }
    }
    if distinct.len() > MAX_DECODED_FRAMES {
        let stride = distinct.len().div_ceil(MAX_DECODED_FRAMES);
        let mut sampled: Vec<&Sample> = distinct.iter().copied().step_by(stride).collect();
        let last = *distinct.last().unwrap();
        if !sampled.last().is_some_and(|s| std::ptr::eq(*s, last)) {
            sampled.push(last);
        }
        distinct = sampled;
    }

    let mut decoded: Vec<RgbImage> = Vec::with_capacity(distinct.len());
    for sample in &distinct {
        let SampleKind::Video { jpeg } = &sample.kind else {
            continue;
        };
        let Ok(img) = image::load_from_memory(jpeg).map(|img| img.into_rgb8()) else {
            continue;
        };
        if masked_rgb_diff_pct(&first_img, &img, mask, pattern, tolerance).unwrap_or(0.0)
            > threshold as f64
        {
            return true;
        }
        if let Some(prev_img) = decoded.last() {
            if masked_rgb_diff_pct(prev_img, &img, mask, pattern, tolerance).unwrap_or(0.0)
                > threshold as f64
            {
                return true;
            }
        }
        decoded.push(img);
    }
    false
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
}

impl MotionDetector {
    pub fn new(cfg: &CaptureConfig) -> Self {
        Self {
            enabled: cfg.movement_detection,
            threshold: cfg.movement_threshold,
            tolerance: cfg.movement_pixel_tolerance,
            window_ms: cfg.movement_window_secs.saturating_mul(1000) as i64,
            pattern: cfg.movement_mask,
            armed: true,
        }
    }

    /// Checks the start of the ring; returns `true` when a complete-ring export should fire.
    pub fn check_ring_at(&mut self, ring: &RingBuffer, _now_ms: i64) -> bool {
        if !self.enabled {
            return false;
        }
        let Some(oldest) = ring.stats().oldest_ts_ms else {
            return false;
        };
        let frames = ring.oldest_video_frames_until(
            oldest.saturating_add(self.window_ms),
            MAX_RING_START_FRAMES,
        );
        let refs: Vec<&Sample> = frames.iter().collect();
        let detected = motion_at_ring_start_with_tolerance(
            &refs,
            None,
            self.pattern,
            self.threshold,
            self.window_ms,
            self.tolerance,
        );

        if !detected {
            self.armed = true;
            return false;
        }
        if !self.armed {
            return false;
        }
        self.armed = false;
        true
    }

    /// Checks the start of the ring using the current wall-clock time.
    pub fn check_ring(&mut self, ring: &RingBuffer) -> bool {
        self.check_ring_at(ring, now_ms())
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
        let bottom = jpeg_with_rect(0, 20, 40, 30);
        let lower = generate_motion_mask(MotionMaskPattern::LowerThird, W, H);

        let pct_top =
            masked_frame_diff_pct(&base, &top, Some(&lower), MotionMaskPattern::LowerThird, 20)
                .unwrap();
        assert_eq!(pct_top, 0.0, "top-of-frame change must be masked out");

        let pct_bottom =
            masked_frame_diff_pct(&base, &bottom, Some(&lower), MotionMaskPattern::LowerThird, 20)
                .unwrap();
        assert!(pct_bottom > 30.0, "bottom-of-frame change must be detected");

        let center = generate_motion_mask(MotionMaskPattern::Center, W, H);
        let pct_corner =
            masked_frame_diff_pct(&base, &top, Some(&center), MotionMaskPattern::Center, 20)
                .unwrap();
        assert_eq!(pct_corner, 0.0, "center mask must ignore top strip");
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
        let moved = jpeg_with_rect(0, 0, 40, 30);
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
        let moved = jpeg_with_rect(0, 0, 40, 30);
        let audio = Sample {
            ts_ms: 50,
            kind: SampleKind::Audio {
                data: Bytes::from_static(&[1, 2, 3, 4]),
                compressed: false,
            },
        };
        let samples = [audio.clone(), video(0, base.clone()), audio, video(100, moved)];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(is_motion_at_ring_start(&refs, None));

        let single = [video(0, base.clone())];
        let refs: Vec<&Sample> = single.iter().collect();
        assert!(!is_motion_at_ring_start(&refs, None));

        let invalid = [video(0, Bytes::from_static(&[0xFF; 1024])), video(100, base)];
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
        let bottom = jpeg_with_rect(0, 20, 40, 30);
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
            ring.push(video(step * 66, if step % 2 == 0 { calm.clone() } else { top.clone() }));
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
        let pct_big = masked_frame_diff_pct(&base, &big, None, MotionMaskPattern::Full, 20).unwrap();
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
        let in_front = jpeg_with_rect(0, 0, 40, 30);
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
        // Coarse sampling of the 5 s window would skip this frame entirely.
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
        let subtle = RgbImage::from_pixel(W, H, image::Rgb([25, 10, 10]));
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
            .encode_image(&subtle)
            .unwrap();
        let base_img = image::load_from_memory(&base).unwrap().into_rgb8();
        let subtle_img = image::load_from_memory(&out).unwrap().into_rgb8();
        let pct_default =
            masked_rgb_diff_pct(&base_img, &subtle_img, None, MotionMaskPattern::Full, 20)
                .unwrap();
        let pct_low =
            masked_rgb_diff_pct(&base_img, &subtle_img, None, MotionMaskPattern::Full, 5).unwrap();
        assert_eq!(pct_default, 0.0);
        assert!(pct_low > 90.0, "low tolerance should catch subtle changes");
    }

    #[test]
    fn window_detects_brief_change_between_non_adjacent_frames() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        let moved = jpeg_with_rect(0, 0, 40, 30);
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
}
