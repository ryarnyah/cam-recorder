# On-demand persistence by spawning ffmpeg over a temporary directory

Status: accepted

Persisting a window materializes the selected ring samples into a temporary directory as
numbered JPEG files plus an `ffconcat` v1 playlist carrying per-frame durations, and a
gap-padded 16-bit WAV file for audio. A short-lived `ffmpeg` process muxes/encodes them into
the configured container (MP4/MKV/WebM), after which the output and its JSON sidecar are
written into the storage directory and the temp directory is deleted.

**Considered options**

- Persistent ffmpeg process with piped raw frames: keeps an encoder alive continuously,
  burning CPU even when nothing is exported and complicating recovery from encoder crashes.
- Pure-Rust muxer/encoder (e.g. H.264 + AAC): far more code and maintenance for codec
  support that ffmpeg already provides, including browser-compatible MP4/H.264/AAC output.
- Storing a continuous recording on disk: contradicts the on-demand persistence model and
  writes constantly to storage media.

**Consequences**

- Exports are asynchronous (queued via a single-permit semaphore) and never block capture.
- Temp paths are relative-safe: `ffconcat` v1 resolves `frames/...` relative to the playlist
  file, so no absolute paths or shell interpolation are needed.
- Container and encoder values are validated against an allowlist and passed as argv arrays,
  never through a shell; failures surface the ffmpeg stderr tail in the job status.
- Requires `ffmpeg` at runtime, but not at compile time.
