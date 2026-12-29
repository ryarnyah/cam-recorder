# Masked Ring-Start Motion Detection

**Status**: accepted (supersedes [0010](0010-motion-detection.md))  
**Date**: 2026-12-27  
**Decision**: pixel-level ROI-masked detection on the start of the ring, exporting the complete ring

## Context

ADR 0010 chose a JPEG-size proxy and left mask support as a placeholder: `generate_motion_mask()`
was unused and `is_motion_at_ring_start()` only checked the mask's byte length before falling back
to a size comparison, so ROI masks had no effect. Its `MotionState` in the capture loop compared
raw JPEG bytes and discarded its result, so `"movement_detection = true"` never triggered exports.

To capture a motion event **and the next N seconds** after it, detection must be anchored at the
*start* of the ring (the oldest frames), not the end. By the time motion appears at the oldest edge,
the ring already contains the motion followed by up to `ring.duration_secs` of footage; triggering
at that point and saving the complete ring preserves the entire window. Exporting from a motion
timestamp to "now" (as 0010 proposed) would cut off footage still to come.

A first attempt required `movement_window_secs` of continuous frame-to-frame motion at the oldest
pair 30 seconds after the event; in practice ordinary movements are shorter than that and never
triggered. The window must therefore be a span of *ring time inspected at the start of the ring*,
not a wall-clock requirement on the oldest two frames.

## Decision

- `src/motion.rs` owns detection:
  - `MotionMaskPattern` (`full`, `center`, `lower_third`), configurable via
    `capture.movement_mask`, compiled to a 1-bit-per-pixel mask by `generate_motion_mask()`.
  - `masked_rgb_diff_pct()` / `masked_frame_diff_pct()` compare decoded RGB frames, subtract the
    mean signed per-channel shift over monitored pixels to cancel uniform auto-exposure/brightness
    changes, and compute the percentage of *masked* pixels whose remaining deviation exceeds
    `PIXEL_DIFF_TOLERANCE` (20), ignoring changes outside the ROI. A spatially uniform change
    across the entire monitored region is indistinguishable from an exposure shift and is ignored.
  - `motion_at_ring_start()` collapses runs of identical JPEGs (static scene fast path) and
    compares every remaining distinct frame within the first `movement_window_secs` of ring time
    against the oldest frame *and* against its predecessor. Comparing consecutive frames catches
    a quick walk-by that leaves and returns the scene to its original state; comparing against the
    oldest frame catches movement followed by stillness. Neither check ever inspects the newest
    part of the ring. Undecodable frames are skipped instead of using a JPEG-size proxy.
  - `capture.movement_pixel_tolerance` (default 20) sets the per-channel RGB difference above
    which a pixel counts as changed, allowing sensitivity tuning for small or distant subjects.
  - `MotionDetector` triggers once per motion episode. After a trigger it stays disarmed until
    the *live* (newest) frames have shown at least 1 s of uninterrupted calm and the triggering
    episode has scrolled out of the inspected ring-start window (or the whole window is calm),
    with a hard disarm cap so slow exposure/scene drift cannot lock detection out permanently.
    Re-arming checks only consecutive pairs in the newest 1 s of the ring, not the whole
    ring-start window: comparing a 5 s baseline on a real camera always finds some drift, which
    previously kept the detector disarmed forever after its first trigger.
- A dedicated OS thread polls `RingBuffer::oldest_video_frames_in_window()` every 200 ms and calls
  `PersistManager::request_motion_export()`, which atomically drains the ring into a frozen
  snapshot for the job and clears the live ring. This saves the complete triggering footage
  (oldest through newest sample) and guarantees one movement produces one export even while
  ffmpeg renders asynchronously; capture continues into a fresh ring. Keeping JPEG decoding
  off the Tokio worker threads prevents web requests from stalling during motion checks.
- The V4L2 capture thread no longer runs its own motion logic; it only captures frames.
- `RingBuffer::oldest_video_frames_in_window()` and `newest_video_frames_in_window()` provide O(n)
  access to both ends of the ring without snapshotting the whole buffer, anchored on the oldest
  and newest video frame timestamps respectively.

## Consequences

- ROI masks genuinely restrict motion detection; changes outside the mask never trigger.
- A motion trigger saves the complete ring, i.e. the movement plus roughly the next
  `ring.duration_secs` of video/audio, rather than a truncated `[motion_start, now]` range.
- `movement_window_secs` trades trigger alignment for robustness: with a 5 s window on a 30 s
  ring, a movement is detected when it enters the first 5 s of the ring, so the saved ring
  includes up to 5 s before the movement and ~25 s after it. Setting it smaller aligns the
  trigger closer to the oldest edge and captures more of the following N seconds.
- Manual `POST /api/persist` jobs with `duration_secs` continue to export only the last N seconds
  without clearing the ring.
- `MotionDetector` caches block-averaged thumbnails (at most 120 px per side) keyed by timestamp,
  `Bytes` identity, length and a short head/tail fingerprint, so each frame in the window is
  decoded only once instead of on every 200 ms tick. Checks are skipped entirely when the
  ring-start window is unchanged. Every distinct frame in the window is inspected — stride
  subsampling was removed because it missed one-frame transients common in real, slightly noisy
  camera streams. A completely static scene costs zero JPEG decodes (identical JPEG payloads are
  skipped before decoding).
- Unit tests cover mask generation, ROI masking, threshold and tolerance sensitivity, ring-start
  selection, simulated walking events followed by stillness, one-frame transient crossings that
  return to baseline, and re-arming. Integration tests verify that a trigger produces a recording
  spanning the complete ring with the event and following footage.
