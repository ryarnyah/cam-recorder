# Audio captured from ALSA via dynamic loading

Status: accepted

Linux V4L2 has no audio capture buffer type (`V4L2_BUF_TYPE_AUDIO_CAPTURE` does not exist);
cameras with microphones expose audio through ALSA (or PipeWire/PulseAudio's ALSA
compatibility layer). The daemon therefore captures s16le interleaved PCM from a configurable
ALSA device on a dedicated thread and timestamps chunks against the same wall clock as video
frames. `libasound.so.2` is loaded at runtime with `libloading` instead of linking against
`libasound-dev`.

**Considered options**

- PulseAudio / PipeWire native client API: ties the daemon to a specific sound server and its
  protocol libraries; ALSA's `default`/`pipewire`/`pulse` devices cover both plain ALSA and
  sound servers.
- Build-time `alsa` crate: requires `libasound-dev` headers at compile time, which are absent
  on many minimal Linux build hosts even when `libasound.so.2` is present at runtime.

**Consequences**

- Audio is optional: if the ALSA device is missing or busy, the daemon warns and continues
  with video-only capture rather than failing to start.
- Driver-negotiated sample rate and channel count are propagated to the persistence manager so
  exported WAV headers match the actual PCM.
- Blocking ALSA reads avoid PipeWire's minimum-period XRUN loops; no manual period/buffer size
  overrides are imposed on the driver.
