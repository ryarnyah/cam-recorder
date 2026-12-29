# cam-recorder

A Linux V4L2 audio/video capture daemon written in Rust. It keeps a **configurable, compressed
ring buffer** of recent footage in memory and persists any chosen time window to disk **on demand**
through an authenticated HTTPS web interface.

## Features

- **V4L2 video capture** (`v4l`, mmap streaming): negotiates MJPG passthrough when the camera
  supports it, or converts `YUYV` / `NV12` / `RGB3` to JPEG in software at a configurable quality.
  Multiple JPEG images per V4L2 buffer are split correctly.
- **ALSA audio capture** loaded dynamically from `libasound.so.2` (no `libasound-dev` needed):
  USB V4L2 cameras expose their microphones via ALSA, so audio is captured there and timestamped
  alongside video frames. Gracefully degrades to video-only if no audio device is available.
- **Compressed ring buffer**: chronological samples of JPEG video frames and optionally
  zstd-compressed s16le PCM audio chunks, bounded by both a time window (`duration_secs`) and a
  memory budget (`max_bytes`). Limits can be adjusted at runtime from the web UI.
- **On-demand persistence**: exports the last N seconds (or the whole ring) to an MP4/MKV/WebM
  file using ffmpeg, with correct VFR frame timing, gap-padded WAV audio, and a JSON sidecar.
  With `burn_timestamp = true` the capture date/time (system local time) is burned into every
  exported frame via ffmpeg's `drawtext`.
  Exports run asynchronously without interrupting capture. Recordings can be deleted individually
  or all at once from the web UI, and expire automatically after a configurable retention period.
- **Motion detection**: scans every distinct frame in the first `movement_window_secs` of ring
  time (comparing both against the oldest frame and between consecutive frames) using an ROI mask
  (`full`, `center`, `lower_third`) and a pixel-change threshold. Catches sustained movement as
  well as a quick walk-by that returns the scene to its original state. When motion is detected at
  the ring start, the complete ring is exported and cleared — capturing the movement plus the
  following footage so one episode produces a single recording. Configurable via
  `movement_detection`, `movement_threshold`,
  `movement_window_secs`, `movement_mask`, and `movement_pixel_tolerance` in `config.toml`.
- **Secured web UI**: HTTPS (rustls, TLS 1.2+), PBKDF2-HMAC-SHA256 password verification,
  HMAC-SHA256 signed sessions in `HttpOnly; Secure; SameSite=Strict` cookies, login rate limiting,
  strict CSP and security headers, and path-traversal-safe recording downloads with HTTP Range
  support (browser playback/seeking). CSRF/Origin checks were removed (see ADR 0013).

## Build

```sh
cargo build --release
```

Requires a C compiler (for `ring` and `zstd-sys`), `ffmpeg` for persistence, and `openssl` only
for the certificate helper script.

### Debian package

`make deb` (default target `aarch64-unknown-linux-gnu`) builds `target/debian/*.deb` inside a
Debian Trixie container (`docker/Dockerfile.deb`), matching Raspberry Pi OS Trixie (glibc 2.41).
Other targets: `make deb-armhf`, `make deb-amd64`, or `make deb TARGET=<rust-triple>`.
Needs Docker/Podman, rustup (>= 1.101) and `cargo-deb` on the host; `.github/workflows/release.yml`
uses the same build environment.

Building the package directly on a newer host (e.g. Ubuntu 26.04, glibc 2.43) makes
`dpkg-shlibdeps` read the host's `libc6-*-cross.shlibs` and emit a `libc6 (>= 2.43)` dependency
that the target cannot satisfy, so use the container to produce installable packages.

## Quick start

```sh
# 1. Generate a local CA + server certificate (add your LAN hostname/IP as extra args)
./scripts/generate-cert.sh certs cam.local 192.168.1.10

# 2. Generate a password hash and create config.toml
cargo run --release -- --hash-password 'choose-a-strong-password'
cp config.example.toml config.toml
# edit web.password_hash with the hash printed above
# edit storage.dir to "recordings" (local dev) - the example ships the
# absolute path the systemd service expects
chmod 600 config.toml

# 3. Run
./target/release/cam-recorder --config config.toml
```

Open `https://localhost:8443/` and trust `certs/ca.pem` in your browser (or accept the
self-signed certificate warning). Sign in with the configured username/password.

### Configuration overrides

Environment: `CAMREC_CONFIG`, `CAMREC_VIDEO_DEVICE`, `CAMREC_AUDIO_DEVICE`, `CAMREC_BIND`,
`CAMREC_RING_SECS`. CLI: `--config`, `--video-device`, `--audio-device`, `--bind`,
`--duration-secs`, `--hash-password`.

## Web interface

| Page / endpoint | Purpose |
| --- | --- |
| `/login` | Sign-in form (rate-limited) |
| `/` | Dashboard: live MJPEG view, ring stats, persist form, runtime ring limits, retention, jobs, recordings |
| `/api/status` | JSON status (ring stats, capture details, jobs, recordings) |
| `/api/stream.mjpeg` | Authenticated live `multipart/x-mixed-replace` MJPEG stream |
| `POST /api/persist` | `{"duration_secs": 30, "label": "front-door"}` (or `duration_secs: null` for entire ring) |
| `POST /api/ring` | `{"duration_secs": 60, "max_bytes": 268435456}` |
| `GET /api/recordings/{name}` | Authenticated media download/streaming with Range support |
| `DELETE /api/recordings/{name}` | Delete a recording and its sidecar |
| `DELETE /api/recordings` | Delete all recordings and sidecars |
| `POST /api/retention` | `{"retention_secs": 604800}` (0 disables auto-expiration) |
| `POST /logout` | Clear session cookies |

All `POST` / `DELETE` requests to authenticated endpoints require a valid session cookie;
no CSRF token or Origin check is performed (see ADR 0013).

## Security notes

- Always put the daemon behind your own CA or a reverse proxy with a trusted certificate when
  exposing it beyond localhost. Do not disable TLS; plaintext HTTP is intentionally unsupported.
- Prefer `web.password_hash` over plaintext `web.password` and keep `config.toml` mode `0600`.
- `web.session_secret`: when omitted, a random 32-byte secret is generated at startup, so active
  sessions are invalidated on restart. Set it explicitly only if you want sessions to survive
  restarts, and protect the config file accordingly.
- Sessions are HMAC-signed with an expiry and are individually revoked on logout (server-side
  revocation set). To revoke all sessions immediately, restart the daemon with an ephemeral
  secret or rotate `session_secret`.
- CSRF and Origin checks are removed (ADR 0013); browser CSRF protection relies on
  `SameSite=Strict` cookies. Avoid exposing the UI to untrusted cross-site contexts.
- The `cam-recorder.service` unit restricts filesystem access and privileges; adjust
  `ReadWritePaths` and the service user to match your deployment.

## Architecture

```
V4L2 (/dev/videoX) --[v4l mmap]--> JPEG frames --\
                                                  +--> RingBuffer (bounded by ms + bytes)
ALSA (hw:0 / default) --[s16le]--> [zstd] --------/          |
                                                             +--> live watch channel -> /api/stream.mjpeg
                                                             +--> PersistManager -> temp frames + WAV
                                                                                   -> ffmpeg -> recordings/*.mp4
```

## Decisions

Architecture decisions are recorded in [docs/adrs](docs/adrs/README.md).

## Development

```sh
cargo test          # unit + integration tests (ffmpeg/openssl/ffprobe used when available)
cargo clippy --all-targets
```
