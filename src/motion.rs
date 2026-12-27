//! Masked motion detection based on the oldest frames of the ring buffer.
//!
//! Detection always looks at the *start* of the ring (the oldest two video frames, F0 vs F1),
//! never the newest frames. When motion has been sustained there for `movement_window_secs`,
//! the ring already holds the motion followed by up to `ring.duration_secs` of footage, so the
//! trigger exports the complete ring.

use crate::config::CaptureConfig;
use crate::ring::{RingBuffer, Sample, SampleKind};
use crate::v4l2::now_ms;

/// Default percentage of monitored pixels that must change to count as motion.
pub const DEFAULT_MOTION_THRESHOLD: u8 = 5;

/// Per-channel difference above which a pixel counts as changed. Filters out JPEG noise.
pub const PIXEL_DIFF_TOLERANCE: u8 = 20;

/// How often the monitor checks the oldest ring frames.
pub const MONITOR_INTERVAL_MS: u64 = 200;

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

/// Decodes two JPEG frames and returns the percentage of *monitored* pixels whose RGB channels
/// differ by more than `tolerance`. Returns `None` if either frame cannot be decoded or their
/// dimensions differ.
pub fn masked_frame_diff_pct(
    prev_jpeg: &[u8],
    curr_jpeg: &[u8],
    mask: Option<&[u8]>,
    pattern: MotionMaskPattern,
    tolerance: u8,
) -> Option<f64> {
    let prev = image::load_from_memory(prev_jpeg).ok()?.into_rgb8();
    let curr = image::load_from_memory(curr_jpeg).ok()?.into_rgb8();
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

/// Returns the oldest two video samples (in chronological order) from the start of the ring.
fn oldest_video_pair<'a>(samples: &[&'a Sample]) -> Option<(&'a Sample, &'a Sample)> {
    let mut videos = samples
        .iter()
        .copied()
        .filter(|s| matches!(s.kind, SampleKind::Video { .. }));
    Some((videos.next()?, videos.next()?))
}

/// Checks for motion between the oldest two video frames in `samples`, restricted to `mask`
/// (or the full frame when `mask` is `None`).
pub fn is_motion_at_ring_start(samples: &[&Sample], mask: Option<&[u8]>) -> bool {
    is_motion_at_ring_start_with_threshold(samples, mask, DEFAULT_MOTION_THRESHOLD)
}

/// Same as [`is_motion_at_ring_start`] with a configurable percentage threshold.
pub fn is_motion_at_ring_start_with_threshold(
    samples: &[&Sample],
    mask: Option<&[u8]>,
    threshold: u8,
) -> bool {
    motion_at_ring_start(samples, mask, MotionMaskPattern::Full, threshold)
}

/// Checks for motion at the ring start using either an explicit bitmask or an ROI pattern.
pub fn motion_at_ring_start(
    samples: &[&Sample],
    mask: Option<&[u8]>,
    pattern: MotionMaskPattern,
    threshold: u8,
) -> bool {
    let Some((first, second)) = oldest_video_pair(samples) else {
        return false;
    };
    let (SampleKind::Video { jpeg: first }, SampleKind::Video { jpeg: second }) =
        (&first.kind, &second.kind)
    else {
        return false;
    };
    let Some(pct) = masked_frame_diff_pct(
        first.as_ref(),
        second.as_ref(),
        mask,
        pattern,
        PIXEL_DIFF_TOLERANCE,
    ) else {
        // Legacy size-based fallback for undecodable payloads when monitoring the full frame.
        // ROI masks always require real pixel data and never use this fallback.
        if mask.is_none() && pattern == MotionMaskPattern::Full {
            let size_diff = first.len().abs_diff(second.len());
            return size_diff as f64 / 1024.0 > threshold as f64;
        }
        return false;
    };
    pct > threshold as f64
}

/// Tracks sustained motion at the start of the ring and fires once per motion episode.
///
/// Motion is evaluated on the oldest two video frames only. It must be detected continuously
/// for `window_secs` before the detector triggers; it re-arms only after motion disappears from
/// the ring start.
#[derive(Debug)]
pub struct MotionDetector {
    enabled: bool,
    threshold: u8,
    window_secs: u64,
    pattern: MotionMaskPattern,
    motion_since_ms: Option<i64>,
    armed: bool,
}

impl MotionDetector {
    pub fn new(cfg: &CaptureConfig) -> Self {
        Self {
            enabled: cfg.movement_detection,
            threshold: cfg.movement_threshold,
            window_secs: cfg.movement_window_secs,
            pattern: cfg.movement_mask,
            motion_since_ms: None,
            armed: true,
        }
    }

    /// Checks the oldest ring frames against the configured mask and window at `now_ms`.
    /// Returns `true` when a complete-ring export should be triggered.
    pub fn check_ring_at(&mut self, ring: &RingBuffer, now_ms: i64) -> bool {
        if !self.enabled {
            return false;
        }
        let frames = ring.oldest_video_frames(2);
        let refs: Vec<&Sample> = frames.iter().collect();
        let detected = motion_at_ring_start(&refs, None, self.pattern, self.threshold);

        if !detected {
            self.motion_since_ms = None;
            self.armed = true;
            return false;
        }
        if !self.armed {
            return false;
        }
        let start = *self.motion_since_ms.get_or_insert(now_ms);
        if now_ms.saturating_sub(start) >= (self.window_secs.saturating_mul(1000)) as i64 {
            self.motion_since_ms = None;
            self.armed = false;
            return true;
        }
        false
    }

    /// Checks the oldest ring frames using the current wall-clock time.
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
    fn detects_only_oldest_video_pair_in_ring() {
        let base = jpeg_with_rect(0, 0, 0, 0);
        let moved = jpeg_with_rect(0, 0, 40, 30);
        // F0 == F1 (oldest pair has no motion), newest frames differ.
        let samples = [
            video(0, base.clone()),
            video(100, base.clone()),
            video(200, moved.clone()),
        ];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(!is_motion_at_ring_start(&refs, None));

        // F0 != F1 (oldest pair has motion), newest frames are identical.
        let samples = [
            video(0, base.clone()),
            video(100, moved.clone()),
            video(200, moved.clone()),
        ];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(is_motion_at_ring_start(&refs, None));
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
    fn detector_requires_sustained_motion_and_rearms_after_calm() {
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
        let top = jpeg_with_rect(0, 0, 40, 10);

        // Motion outside the LowerThird ROI must never trigger.
        let top_ring = ring_with_pair(calm.clone(), top);
        assert!(!detector.check_ring_at(&top_ring, 10_000));
        assert!(!detector.check_ring_at(&top_ring, 16_000));

        // Sustained ROI motion for 5s triggers exactly once.
        let motion_ring = ring_with_pair(calm.clone(), bottom.clone());
        assert!(!detector.check_ring_at(&motion_ring, 20_000));
        assert!(!detector.check_ring_at(&motion_ring, 24_000));
        assert!(detector.check_ring_at(&motion_ring, 25_000));
        assert!(!detector.check_ring_at(&motion_ring, 30_000));

        // Re-arm only when motion disappears from the ring start.
        let calm_ring = ring_with_pair(calm.clone(), calm);
        assert!(!detector.check_ring_at(&calm_ring, 31_000));
        assert!(!detector.check_ring_at(&motion_ring, 36_000));
        assert!(detector.check_ring_at(&motion_ring, 41_000));
    }
}
