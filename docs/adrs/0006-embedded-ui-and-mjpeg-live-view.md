# Embedded static UI and MJPEG live stream

Status: accepted

The HTML, CSS, and JavaScript for login and dashboard are embedded into the binary at compile
time with `include_str!`, and the live view is a `multipart/x-mixed-replace` MJPEG stream
fed from a `tokio::sync::watch` channel holding the latest JPEG frame, throttled to roughly
15 fps with keepalive comments.

**Considered options**

- WebRTC or HLS for live viewing: requires a continuous video encoder/segmenter and extra
  signaling or segment storage; JPEG frames already exist in the capture path, so MJPEG is
  cheap and universally supported in browsers without transcoding.
- External static asset directory: adds a deployment path to keep in sync with the binary and
  complicates the `ProtectSystem=strict` systemd sandbox.

**Consequences**

- Live frames are best-effort and can be shared with the ring via `Bytes` cloning; no frame
  queue accumulates for slow viewers.
- The dashboard injects the session CSRF token into a `<meta>` tag and renders server data
  with `textContent` only, avoiding injected markup.
- Changing static assets requires a rebuild, which is acceptable for a single-binary daemon.
