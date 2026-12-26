# Chronological ring buffer bounded by both time and bytes

Status: accepted

Captured samples live in a single chronological `VecDeque` of JPEG video frames and
zstd-compressed PCM audio chunks (with a 4-byte uncompressed length prefix), owned by a
`Mutex` and shared via reference-counted `bytes::Bytes`. Eviction removes the oldest samples
as soon as either `ring.duration_secs` or `ring.max_bytes` is exceeded, and maintains exact
per-kind byte and frame/chunk counters. Both limits can be tightened or relaxed while running.

**Considered options**

- Time-bound only: a high-bitrate camera or long duration could exhaust RAM unpredictably.
- Byte-bound only: low-bitrate sources would keep far more history than configured, and
  exports would have inconsistent time windows.
- Disk-backed ring: adds I/O pressure to capture and complicates on-demand export of a
  consistent window; RAM is sufficient for the configured budgets (default 128 MiB).
- Storing uncompressed frames: would multiply memory use by roughly 10–20x for video.

**Consequences**

- A single sample larger than `max_bytes` is dropped immediately, keeping the budget strict.
- Live viewers and persist snapshots share payloads via `Bytes` cloning without copying frames.
- Audio compression is configurable (`zstd` with level, or `none`) in the config file.
