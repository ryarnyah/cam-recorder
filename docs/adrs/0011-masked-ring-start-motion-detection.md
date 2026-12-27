# Masked Ring-Start Motion Detection

**Status**: accepted (supersedes [0010](0010-motion-detection.md))  
**Date**: 2026-12-27  
**Decision**: pixel-level ROI-masked detection on the oldest ring frames, exporting the complete ring

## Context

ADR 0010 chose a JPEG-size proxy and left mask support as a placeholder: `generate_motion_mask()`
was unused and `is_motion_at_ring_start()` only checked the mask's byte length before falling back
to a size comparison, so ROI masks had no effect. Its `MotionState` in the capture loop compared
raw JPEG bytes and discarded its result, so `"movement_detection = true"` never triggered exports.

To capture a motion event **and the next N seconds** after it, detection must be anchored at the
*start* of the ring (oldest frames), not the end. By the time motion appears at the oldest edge,
the ring already contains the motion followed by up to `ring.duration_secs` of footage; triggering
at that point and saving the complete ring preserves the entire window. Exporting from a motion
timestamp to "now" (as 0010 proposed) would cut off footage still to come.

## Decision

- `src/motion.rs` owns detection:
  - `MotionMaskPattern` (`full`, `center`, `lower_third`), configurable via
    `capture.movement_mask`, compiled to a 1-bit-per-pixel mask by `generate_motion_mask()`.
  - `masked_frame_diff_pct()` decodes both JPEGs to RGB and computes the percentage of *masked*
    pixels whose channels differ by more than `PIXEL_DIFF_TOLERANCE` (20), ignoring changes
    outside the ROI.
  - `is_motion_at_ring_start()` / `motion_at_ring_start()` compare the oldest two **video**
    samples in the ring (skipping audio), returning true when that percentage exceeds
    `capture.movement_threshold`. A size-based fallback applies only to undecodable payloads
    with full-frame monitoring.
  - `MotionDetector` requires continuous detection for `capture.movement_window_secs` and
    re-arms only after motion disappears from the ring start (one export per episode).
- A monitor task polls `ring.oldest_video_frames(2)` every 200 ms and calls
  `PersistManager::request_motion_export()`, which queues a job with no time window so
  `export_ring()` saves the complete ring (oldest through newest sample).
- The V4L2 capture thread no longer runs its own motion logic; it only captures frames.
- `RingBuffer::oldest_video_frames(n)` provides O(n) access to the start of the ring without
  snapshotting the whole buffer.

## Consequences

- ROI masks genuinely restrict motion detection; changes outside the mask never trigger.
- A motion trigger saves the complete ring, i.e. the motion plus the next `ring.duration_secs`
  seconds of video/audio, rather than a truncated `[motion_start, now]` range.
- Manual `POST /api/persist` jobs with `duration_secs` continue to export only the last N seconds.
- Detection decodes two JPEGs every 200 ms (~2–5 ms at 640x480); negligible compared to encoding.
- Sustained-motion latency at the ring start is `movement_window_secs` on top of the ring delay;
  the exported file still spans a complete ring of `ring.duration_secs`.
- Unit tests cover mask generation, ROI masking, ring-start selection, and sustained triggering;
  integration tests cover complete-ring export via the public API.
