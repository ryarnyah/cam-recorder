# Architecture Decision Records

Records of decisions that are hard to reverse, surprising without context, or the result of a
real trade-off in `cam-recorder`. Each ADR is short and kept immutable once accepted; new
decisions get the next sequential number.

| ADR | Decision |
| --- | --- |
| [0001](0001-v4l2-mmap-capture.md) | V4L2 mmap capture via `v4l` with MJPG passthrough |
| [0002](0002-separate-alsa-audio-capture.md) | Audio captured from ALSA via dynamic loading |
| [0003](0003-compressed-dual-bounded-ring-buffer.md) | Chronological ring buffer bounded by both time and bytes |
| [0004](0004-ffmpeg-on-demand-export.md) | On-demand persistence by spawning ffmpeg over a temporary directory |
| [0005](0005-https-only-authentication-and-csrf.md) | HTTPS-only web UI with signed sessions (CSRF part superseded by 0013) |
| [0006](0006-embedded-ui-and-mjpeg-live-view.md) | Embedded static UI and MJPEG live stream |
| [0007](0007-configuration-and-secret-handling.md) | Layered TOML configuration with CLI/env overrides and safe defaults |
| [0008](0008-hardened-systemd-deployment.md) | Hardened systemd unit with dedicated service account |
| [0009](0009-test-strategy-with-real-tools.md) | Test strategy: unit tests plus real-tool integration tests |
| [0010](0010-motion-detection.md) | Motion detection (superseded by 0011) |
| [0011](0011-masked-ring-start-motion-detection.md) | Masked ring-start motion detection with complete-ring export |
| [0012](0012-recording-retention-and-bulk-delete.md) | Recording retention/expiration and GUI bulk deletion |
| [0013](0013-csrf-and-origin-checks-disabled.md) | CSRF and Origin checks disabled on mutating requests |
