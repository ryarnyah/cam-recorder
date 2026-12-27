# Motion Detection

**Status**: superseded by [0011](0011-masked-ring-start-motion-detection.md)  
**Date**: 2026-12-27  
**Decision**: size-based proxy using oldest ring frames

## Context

The cam-recorder needs motion detection to automatically trigger ring buffer exports when
significant motion is detected. The feature must use the oldest ring data (first two frames)
and work within the existing ring buffer architecture.

## Considered Options

1. **Size-based proxy (chosen)**: Compare JPEG file sizes between F0 and F1 frames
   - Pros: Zero CPU overhead, no JPEG decompression needed, works immediately
   - Cons: Rough proxy - cannot distinguish motion from lighting changes
   - Threshold: 5% size difference (`MOTION_THRESHOLD = 5`)

2. **Pixel comparison**: Decompress JPEGs and compare pixel values
   - Pros: Accurate motion detection, distinguishes motion from lighting changes
   - Cons: High CPU overhead, requires `image` crate, slower per-frame processing
   - Would need downsampling to be practical

3. **Masked ROI detection**: Region-of-interest masking with optional pixel comparison
   - Pros: Configurable monitoring areas, can reduce false positives
   - Cons: Infrastructure added, full pixel comparison not yet implemented
   - Mask patterns: Full/Center/LowerThird

## Decision

Use **size-based proxy** as the default motion detection method, with mask infrastructure
in place for future pixel-level comparison enhancement.

- `movement_threshold = 5` (5% size difference triggers motion)
- `movement_window_secs = 5` (sustained motion over 5 seconds triggers export)
- `is_motion_at_ring_start(samples)` compares oldest two ring frames (F0 vs F1)
- `export_ring(job_id, start_ts_ms)` exports from motion start when `start_ts_ms > oldest`
- Mask infrastructure: `MotionMaskPattern` enum, `generate_motion_mask()` function
  - Patterns: Full, Center, LowerThird
  - Mask `None` defaults to size-based proxy (active by default)
  - Mask `Some()` with >20% coverage uses size-based proxy
  - Full pixel-level comparison with mask is a future enhancement

## Consequences

- **Unit tests**: 32 tests pass (including motion detection tests)
- **Performance**: Negligible CPU overhead (size comparison only)
- **Accuracy**: Rough proxy - suitable for detecting scene changes, not precise motion
- **Future enhancement**: Pixel-level comparison with mask when CPU resources allow
- **All 30 original tests + 2 new motion tests pass**

## ADR Status

Superseded by [0011](0011-masked-ring-start-motion-detection.md). The file references below are
historical and no longer describe the implementation (`MotionState` was removed from
`src/v4l2.rs` and `is_motion_at_ring_start()` / `MotionMaskPattern` now live in `src/motion.rs`):
- `src/persist.rs`: `is_motion_at_ring_start()`, `export_ring()`, `MotionMaskPattern`
- `src/v4l2.rs`: `MotionState` integration in capture loop
- `src/config.rs`: `movement_detection`, `movement_threshold`, `movement_window_secs`
