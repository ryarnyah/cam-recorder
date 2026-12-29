use std::collections::VecDeque;
use std::sync::Mutex;

use bytes::Bytes;
use serde::Serialize;

/// A single timestamped item stored in the compressed ring buffer.
#[derive(Clone, Debug)]
pub struct Sample {
    /// Wall-clock timestamp in milliseconds since the Unix epoch.
    pub ts_ms: i64,
    pub kind: SampleKind,
}

#[derive(Clone, Debug)]
pub enum SampleKind {
    /// A complete JPEG frame (from V4L2 MJPEG passthrough or software encoding).
    Video { jpeg: Bytes },
    /// Interleaved signed 16-bit little-endian PCM, optionally zstd-compressed.
    Audio { data: Bytes, compressed: bool },
}

impl Sample {
    pub fn len(&self) -> usize {
        match &self.kind {
            SampleKind::Video { jpeg } => jpeg.len(),
            SampleKind::Audio { data, .. } => data.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RingStats {
    pub bytes: u64,
    pub max_bytes: u64,
    pub utilization_pct: f64,
    pub duration_ms: u64,
    pub max_duration_ms: u64,
    pub video_frames: u64,
    pub audio_chunks: u64,
    pub video_bytes: usize,
    pub audio_bytes: usize,
    pub oldest_ts_ms: Option<i64>,
    pub newest_ts_ms: Option<i64>,
    pub dropped: u64,
    pub audio_compression: &'static str,
}

struct RingInner {
    samples: VecDeque<Sample>,
    bytes: u64,
    video_bytes: usize,
    audio_bytes: usize,
    video_frames: u64,
    audio_chunks: u64,
    dropped: u64,
    max_bytes: u64,
    max_duration_ms: u64,
    zstd_audio: bool,
}

/// Fixed-budget, chronological ring buffer of compressed video frames and audio chunks.
///
/// Oldest samples are evicted as soon as either the byte budget or the time window is exceeded.
/// `Bytes` is reference-counted so snapshots and live viewers can share payloads cheaply.
pub struct RingBuffer {
    inner: Mutex<RingInner>,
}

impl RingBuffer {
    pub fn new(max_duration_ms: u64, max_bytes: u64, zstd_audio: bool) -> Self {
        assert!(max_duration_ms > 0);
        assert!(max_bytes > 0);
        Self {
            inner: Mutex::new(RingInner {
                samples: VecDeque::new(),
                bytes: 0,
                video_bytes: 0,
                audio_bytes: 0,
                video_frames: 0,
                audio_chunks: 0,
                dropped: 0,
                max_bytes,
                max_duration_ms,
                zstd_audio,
            }),
        }
    }

    pub fn push(&self, sample: Sample) {
        let mut inner = self.inner.lock().unwrap();
        if sample.is_empty() {
            return;
        }
        let len = sample.len();
        match &sample.kind {
            SampleKind::Video { .. } => {
                inner.video_bytes += len;
                inner.video_frames += 1;
            }
            SampleKind::Audio { .. } => {
                inner.audio_bytes += len;
                inner.audio_chunks += 1;
            }
        }
        inner.bytes += len as u64;
        inner.samples.push_back(sample);
        inner.evict();
    }

    /// Atomically returns all samples currently in the ring in chronological order and
    /// empties it. Payloads are shared via `Bytes`, so this is cheap; frames pushed
    /// afterwards go into a fresh ring and cannot re-trigger an export of the same footage.
    pub fn drain_all(&self) -> Vec<Sample> {
        let mut inner = self.inner.lock().unwrap();
        let samples = inner.samples.drain(..).collect();
        inner.bytes = 0;
        inner.video_bytes = 0;
        inner.audio_bytes = 0;
        inner.video_frames = 0;
        inner.audio_chunks = 0;
        samples
    }

    pub fn set_limits(&self, max_duration_ms: u64, max_bytes: u64) {
        assert!(max_duration_ms > 0);
        assert!(max_bytes > 0);
        let mut inner = self.inner.lock().unwrap();
        inner.max_duration_ms = max_duration_ms;
        inner.max_bytes = max_bytes;
        inner.evict();
    }

    pub fn stats(&self) -> RingStats {
        let inner = self.inner.lock().unwrap();
        RingStats {
            bytes: inner.bytes,
            max_bytes: inner.max_bytes,
            utilization_pct: (inner.bytes as f64 / inner.max_bytes as f64) * 100.0,
            duration_ms: inner.duration_ms(),
            max_duration_ms: inner.max_duration_ms,
            video_frames: inner.video_frames,
            audio_chunks: inner.audio_chunks,
            video_bytes: inner.video_bytes,
            audio_bytes: inner.audio_bytes,
            oldest_ts_ms: inner.samples.front().map(|s| s.ts_ms),
            newest_ts_ms: inner.samples.back().map(|s| s.ts_ms),
            dropped: inner.dropped,
            audio_compression: if inner.zstd_audio { "zstd" } else { "none" },
        }
    }

    /// Returns all samples with `ts_ms >= since_ms` in chronological order, sharing payloads.
    pub fn snapshot_since(&self, since_ms: i64) -> Vec<Sample> {
        let inner = self.inner.lock().unwrap();
        inner
            .samples
            .iter()
            .filter(|s| s.ts_ms >= since_ms)
            .cloned()
            .collect()
    }

    /// Returns up to `n` oldest video samples from the start of the ring, sharing payloads.
    pub fn oldest_video_frames(&self, n: usize) -> Vec<Sample> {
        let inner = self.inner.lock().unwrap();
        inner
            .samples
            .iter()
            .filter(|s| matches!(s.kind, SampleKind::Video { .. }))
            .take(n)
            .cloned()
            .collect()
    }

    /// Returns video samples from the start of the ring up to `until_ts_ms`
    /// (always at least the oldest two if present), capped at `max_frames`.
    pub fn oldest_video_frames_until(&self, until_ts_ms: i64, max_frames: usize) -> Vec<Sample> {
        let inner = self.inner.lock().unwrap();
        let mut out = Vec::new();
        for s in inner
            .samples
            .iter()
            .filter(|s| matches!(s.kind, SampleKind::Video { .. }))
        {
            if out.len() >= max_frames || (out.len() >= 2 && s.ts_ms > until_ts_ms) {
                break;
            }
            out.push(s.clone());
        }
        out
    }

    /// Returns video samples from the start of the ring within `window_ms` of the oldest
    /// *video* frame (always at least the oldest two if present), capped at `max_frames`.
    /// Anchoring on the first video frame avoids skew when an audio chunk is older.
    pub fn oldest_video_frames_in_window(&self, window_ms: i64, max_frames: usize) -> Vec<Sample> {
        if max_frames == 0 {
            return Vec::new();
        }
        let inner = self.inner.lock().unwrap();
        let mut out = Vec::new();
        let mut end_ts = 0i64;
        for s in inner
            .samples
            .iter()
            .filter(|s| matches!(s.kind, SampleKind::Video { .. }))
        {
            if out.is_empty() {
                end_ts = s.ts_ms.saturating_add(window_ms.max(0));
            } else if out.len() >= max_frames || (out.len() >= 2 && s.ts_ms > end_ts) {
                break;
            }
            out.push(s.clone());
        }
        out
    }

    /// Returns the last `window_ms` of video samples (always at least the newest two if
    /// present), capped at `max_frames`, in chronological order. Anchoring on the newest
    /// video frame avoids skew when an audio chunk is newer.
    pub fn newest_video_frames_in_window(&self, window_ms: i64, max_frames: usize) -> Vec<Sample> {
        if max_frames == 0 {
            return Vec::new();
        }
        let inner = self.inner.lock().unwrap();
        let videos: Vec<&Sample> = inner
            .samples
            .iter()
            .filter(|s| matches!(s.kind, SampleKind::Video { .. }))
            .collect();
        let Some(newest) = videos.last() else {
            return Vec::new();
        };
        let start_ts = newest.ts_ms.saturating_sub(window_ms.max(0));
        let mut out = Vec::new();
        for s in videos.into_iter().rev() {
            if out.len() >= max_frames || (out.len() >= 2 && s.ts_ms < start_ts) {
                break;
            }
            out.push(s.clone());
        }
        out.reverse();
        out
    }
}

impl RingInner {
    fn duration_ms(&self) -> u64 {
        match (self.samples.front(), self.samples.back()) {
            (Some(first), Some(last)) => last.ts_ms.saturating_sub(first.ts_ms).max(0) as u64,
            _ => 0,
        }
    }

    fn evict(&mut self) {
        let newest = self.samples.back().map(|s| s.ts_ms).unwrap_or(0);
        while self.bytes > self.max_bytes
            || (self.samples.len() > 1
                && newest.saturating_sub(self.samples.front().unwrap().ts_ms)
                    > self.max_duration_ms as i64)
        {
            let Some(old) = self.samples.pop_front() else {
                break;
            };
            let len = old.len();
            self.bytes -= len as u64;
            match old.kind {
                SampleKind::Video { .. } => {
                    self.video_bytes -= len;
                    self.video_frames -= 1;
                }
                SampleKind::Audio { .. } => {
                    self.audio_bytes -= len;
                    self.audio_chunks -= 1;
                }
            }
            self.dropped += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(ts_ms: i64, size: usize) -> Sample {
        Sample {
            ts_ms,
            kind: SampleKind::Video {
                jpeg: Bytes::from(vec![0xFF; size]),
            },
        }
    }

    fn audio(ts_ms: i64, size: usize) -> Sample {
        Sample {
            ts_ms,
            kind: SampleKind::Audio {
                data: Bytes::from(vec![0x11; size]),
                compressed: true,
            },
        }
    }

    #[test]
    fn evicts_by_duration() {
        let ring = RingBuffer::new(1000, 1_000_000, true);
        for ts in [0, 200, 400, 600, 800, 1000, 1200] {
            ring.push(video(ts, 10));
        }
        let stats = ring.stats();
        assert_eq!(stats.video_frames, 6);
        assert_eq!(stats.oldest_ts_ms, Some(200));
        assert_eq!(stats.newest_ts_ms, Some(1200));
        assert_eq!(stats.duration_ms, 1000);
        assert_eq!(stats.bytes, 60);
        assert_eq!(stats.dropped, 1);
    }

    #[test]
    fn evicts_by_bytes() {
        let ring = RingBuffer::new(60_000, 35, true);
        for ts in [0, 100, 200, 300] {
            ring.push(audio(ts, 10));
        }
        let stats = ring.stats();
        assert_eq!(stats.audio_chunks, 3);
        assert_eq!(stats.bytes, 30);
        assert_eq!(stats.oldest_ts_ms, Some(100));
        assert_eq!(stats.dropped, 1);
    }

    #[test]
    fn snapshot_and_stats() {
        let ring = RingBuffer::new(10_000, 10_000, false);
        ring.push(audio(100, 4));
        ring.push(video(110, 8));
        ring.push(audio(120, 4));
        ring.push(video(130, 9));

        let snap = ring.snapshot_since(115);
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].ts_ms, 120);
        assert_eq!(snap[1].len(), 9);
        assert_eq!(ring.stats().video_frames, 2);
        assert_eq!(ring.stats().audio_compression, "none");
    }

    #[test]
    fn limits_can_be_tightened_at_runtime() {
        let ring = RingBuffer::new(10_000, 10_000, true);
        for ts in 0..10 {
            ring.push(video(ts * 100, 20));
        }
        ring.set_limits(300, 100);
        let stats = ring.stats();
        assert_eq!(stats.max_duration_ms, 300);
        assert_eq!(stats.max_bytes, 100);
        assert!(stats.duration_ms <= 300);
        assert!(stats.bytes <= 100);
    }

    #[test]
    fn drain_all_empties_ring_and_returns_samples() {
        let ring = RingBuffer::new(10_000, 100_000, true);
        ring.push(audio(100, 4));
        ring.push(video(110, 8));
        ring.push(audio(120, 4));
        ring.push(video(130, 9));
        let drained = ring.drain_all();
        assert_eq!(drained.len(), 4);
        assert_eq!(drained[0].ts_ms, 100);
        assert_eq!(drained[3].len(), 9);
        let stats = ring.stats();
        assert_eq!(stats.bytes, 0);
        assert_eq!(stats.video_frames, 0);
        assert_eq!(stats.audio_chunks, 0);
        assert_eq!(stats.oldest_ts_ms, None);
        ring.push(video(140, 5));
        assert_eq!(ring.stats().video_frames, 1);
    }

    #[test]
    fn oldest_video_frames_in_window_anchors_on_oldest_video_frame() {
        let ring = RingBuffer::new(10_000, 100_000, true);
        ring.push(audio(990, 10)); // audio chunk slightly older than the first video frame
        for ts in [1_000, 1_100, 1_200, 2_000] {
            ring.push(video(ts, 10));
        }
        let frames = ring.oldest_video_frames_in_window(500, 100);
        assert_eq!(
            frames.iter().map(|s| s.ts_ms).collect::<Vec<_>>(),
            vec![1_000, 1_100, 1_200]
        );
        // Zero-length window still returns the oldest pair.
        let pair = ring.oldest_video_frames_in_window(0, 100);
        assert_eq!(pair.len(), 2);
    }

    #[test]
    fn newest_video_frames_in_window_anchors_on_newest_video_frame() {
        let ring = RingBuffer::new(10_000, 100_000, true);
        for ts in [1_000, 1_100, 1_200, 2_000] {
            ring.push(video(ts, 10));
        }
        ring.push(audio(2_010, 10)); // audio chunk slightly newer than the last video frame
        let frames = ring.newest_video_frames_in_window(500, 100);
        assert_eq!(
            frames.iter().map(|s| s.ts_ms).collect::<Vec<_>>(),
            vec![1_200, 2_000]
        );
        assert_eq!(ring.newest_video_frames_in_window(0, 100).len(), 2);
        assert!(ring.newest_video_frames_in_window(500, 0).is_empty());
    }

    #[test]
    fn oversized_sample_is_dropped() {
        let ring = RingBuffer::new(1000, 10, true);
        ring.push(video(1, 100));
        assert_eq!(ring.stats().bytes, 0);
        assert_eq!(ring.stats().dropped, 1);
    }
}
