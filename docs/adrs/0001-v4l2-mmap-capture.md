# V4L2 mmap capture via `v4l` with MJPG passthrough

Status: accepted

Video is captured directly from Linux V4L2 device nodes using `v4l` (with the `v4l2-sys`
feature, not `libv4l`) and memory-mapped streaming buffers. The daemon negotiates the first
usable format from the configured FourCC, preferring camera-native `MJPG` passthrough and
falling back to software JPEG encoding of `YUYV`/`YVYU`, `NV12`, `YU12`/`I420`, or `RGB3`. Multiple JPEG images
inside one V4L2 buffer are split on SOI/EOI markers.

**Considered options**

- GStreamer / Pipeline: powerful, but adds a large C runtime dependency graph and a separate
  pipeline model for what is a fixed capture path.
- `libv4l` conversion: convenient emulated formats, but pulls in libv4lconvert and hides
  hardware MJPEG capabilities we want to exploit to keep CPU usage low.
- Raw `libc` ioctls: full control, but duplicates the kernel struct bindings that `v4l`
  already provides.

**Consequences**

- JPEG frames are already compressed before entering the ring buffer, so software encoding
  only runs on cameras without hardware MJPEG.
- Drivers may negotiate a different resolution/FPS than requested; the negotiated format is
  reported in `/api/status` rather than assumed.
