//! ALSA audio capture via dynamic loading of `libasound.so.2`.
//!
//! Linux V4L2 devices expose audio through ALSA rather than V4L2 buffer types, so audio is
//! captured from an ALSA capture device (e.g. the USB camera's integrated microphone) and
//! timestamped alongside V4L2 video frames in the shared ring buffer.
//! Dynamic loading keeps the build free of `libasound-dev` headers.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use libloading::{Library, Symbol};
use serde::Serialize;
use tracing::{info, warn};
use zstd::bulk::{compress as zstd_compress, decompress as zstd_decompress};

use crate::config::CaptureConfig;
use crate::ring::{RingBuffer, Sample, SampleKind};
use crate::v4l2::now_ms;

const SND_PCM_STREAM_CAPTURE: c_int = 1;
const SND_PCM_ACCESS_RW_INTERLEAVED: c_int = 3;
const SND_PCM_FORMAT_S16_LE: c_int = 2;

const LIB_NAMES: &[&str] = &["libasound.so.2", "libasound.so"];

#[derive(Debug, Clone, Serialize)]
pub struct AudioInfo {
    pub device: String,
    pub rate: u32,
    pub channels: u16,
    pub sample_format: &'static str,
    pub compression: &'static str,
}

#[derive(Debug, Clone)]
pub struct AudioOptions {
    pub device: String,
    pub rate: u32,
    pub channels: u16,
    pub chunk_ms: u64,
    pub zstd: bool,
    pub zstd_level: i32,
}

struct PcmHandle(*mut c_void);
// SAFETY: the ALSA PCM handle is exclusively owned by the capture thread after setup.
unsafe impl Send for PcmHandle {}

impl PcmHandle {
    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

struct Alsa {
    pcm_open: Symbol<
        'static,
        unsafe extern "C" fn(*mut *mut c_void, *const c_char, c_int, c_int) -> c_int,
    >,
    pcm_close: Symbol<'static, unsafe extern "C" fn(*mut c_void) -> c_int>,
    hw_params_malloc: Symbol<'static, unsafe extern "C" fn(*mut *mut c_void) -> c_int>,
    hw_params_free: Symbol<'static, unsafe extern "C" fn(*mut c_void) -> c_int>,
    hw_params_any: Symbol<'static, unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    hw_params_set_access:
        Symbol<'static, unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int>,
    hw_params_set_format:
        Symbol<'static, unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int>,
    hw_params_set_channels:
        Symbol<'static, unsafe extern "C" fn(*mut c_void, *mut c_void, c_uint) -> c_int>,
    hw_params_set_rate_near: Symbol<
        'static,
        unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_uint, c_int) -> c_int,
    >,
    hw_params: Symbol<'static, unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int>,
    pcm_prepare: Symbol<'static, unsafe extern "C" fn(*mut c_void) -> c_int>,
    pcm_readi: Symbol<'static, unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong) -> c_long>,
    pcm_recover: Symbol<'static, unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int>,
    pcm_nonblock: Symbol<'static, unsafe extern "C" fn(*mut c_void, c_int) -> c_int>,
    strerror: Symbol<'static, unsafe extern "C" fn(c_int) -> *const c_char>,
}

// SAFETY: libasound's PCM API calls on distinct handles are thread-safe, and the Library
// remains alive for as long as `Alsa` (and its spawned thread) exists.
unsafe impl Send for Alsa {}
unsafe impl Sync for Alsa {}

impl Alsa {
    fn load() -> Result<Self> {
        let mut last_err = None;
        for name in LIB_NAMES {
            // SAFETY: loading a system shared library; symbols are checked immediately below.
            match unsafe { Library::new(*name) } {
                Ok(lib) => {
                    // Transmute the library lifetime to 'static: `Alsa` owns `lib` and is never
                    // dropped before its symbols, so this is sound.
                    let lib: &'static Library = Box::leak(Box::new(lib));
                    macro_rules! sym {
                        ($n:literal, $t:ty) => {
                            // SAFETY: symbol signature is declared explicitly and matches libasound ABI.
                            unsafe { lib.get::<$t>($n.as_bytes()) }
                                .with_context(|| format!("missing ALSA symbol {}", $n))?
                        };
                    }
                    return Ok(Self {
                        pcm_open: sym!(
                            "snd_pcm_open",
                            unsafe extern "C" fn(
                                *mut *mut c_void,
                                *const c_char,
                                c_int,
                                c_int,
                            ) -> c_int
                        ),
                        pcm_close: sym!(
                            "snd_pcm_close",
                            unsafe extern "C" fn(*mut c_void) -> c_int
                        ),
                        hw_params_malloc: sym!(
                            "snd_pcm_hw_params_malloc",
                            unsafe extern "C" fn(*mut *mut c_void) -> c_int
                        ),
                        hw_params_free: sym!(
                            "snd_pcm_hw_params_free",
                            unsafe extern "C" fn(*mut c_void) -> c_int
                        ),
                        hw_params_any: sym!(
                            "snd_pcm_hw_params_any",
                            unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int
                        ),
                        hw_params_set_access: sym!(
                            "snd_pcm_hw_params_set_access",
                            unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int
                        ),
                        hw_params_set_format: sym!(
                            "snd_pcm_hw_params_set_format",
                            unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int
                        ),
                        hw_params_set_channels: sym!(
                            "snd_pcm_hw_params_set_channels",
                            unsafe extern "C" fn(*mut c_void, *mut c_void, c_uint) -> c_int
                        ),
                        hw_params_set_rate_near: sym!(
                            "snd_pcm_hw_params_set_rate_near",
                            unsafe extern "C" fn(
                                *mut c_void,
                                *mut c_void,
                                *mut c_uint,
                                c_int,
                            ) -> c_int
                        ),
                        hw_params: sym!(
                            "snd_pcm_hw_params",
                            unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int
                        ),
                        pcm_prepare: sym!(
                            "snd_pcm_prepare",
                            unsafe extern "C" fn(*mut c_void) -> c_int
                        ),
                        pcm_readi: sym!(
                            "snd_pcm_readi",
                            unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong) -> c_long
                        ),
                        pcm_recover: sym!(
                            "snd_pcm_recover",
                            unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int
                        ),
                        pcm_nonblock: sym!(
                            "snd_pcm_nonblock",
                            unsafe extern "C" fn(*mut c_void, c_int) -> c_int
                        ),
                        strerror: sym!(
                            "snd_strerror",
                            unsafe extern "C" fn(c_int) -> *const c_char
                        ),
                    });
                }
                Err(e) => last_err = Some(e),
            }
        }
        match last_err {
            Some(e) => Err(anyhow::Error::from(e).context("loading ALSA")),
            None => bail!("no ALSA library found"),
        }
    }

    fn error(&self, err: c_int) -> String {
        // SAFETY: snd_strerror always returns a static NUL-terminated string.
        unsafe {
            let p = (self.strerror)(err);
            if p.is_null() {
                format!("ALSA error {err}")
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }
}

/// Attempt to start ALSA capture. Returns `Ok(None)` when audio is disabled in config.
pub fn start(
    cfg: &CaptureConfig,
    ring: Arc<RingBuffer>,
    stop: Arc<AtomicBool>,
    errors: Arc<AtomicU64>,
    zstd: bool,
    zstd_level: i32,
) -> Result<Option<AudioInfo>> {
    let Some(device) = cfg.audio_device.clone() else {
        return Ok(None);
    };
    let opts = AudioOptions {
        device,
        rate: cfg.audio_rate,
        channels: cfg.audio_channels,
        chunk_ms: cfg.audio_chunk_ms,
        zstd,
        zstd_level,
    };
    let alsa = Alsa::load()?;
    let name = CString::new(opts.device.as_str()).context("audio device name contains NUL")?;

    let mut pcm: *mut c_void = std::ptr::null_mut();
    let rc = unsafe { (alsa.pcm_open)(&mut pcm, name.as_ptr(), SND_PCM_STREAM_CAPTURE, 0) };
    if rc < 0 || pcm.is_null() {
        bail!("snd_pcm_open({}): {}", opts.device, alsa.error(rc));
    }

    let setup = || -> Result<u32> {
        let mut params: *mut c_void = std::ptr::null_mut();
        let check = |rc: c_int, what: &str| -> Result<()> {
            if rc < 0 {
                bail!("{what}: {}", alsa.error(rc));
            }
            Ok(())
        };
        check(
            unsafe { (alsa.hw_params_malloc)(&mut params) },
            "snd_pcm_hw_params_malloc",
        )?;
        let result = (|| -> Result<u32> {
            check(
                unsafe { (alsa.hw_params_any)(pcm, params) },
                "snd_pcm_hw_params_any",
            )?;
            check(
                unsafe { (alsa.hw_params_set_access)(pcm, params, SND_PCM_ACCESS_RW_INTERLEAVED) },
                "set_access",
            )?;
            check(
                unsafe { (alsa.hw_params_set_format)(pcm, params, SND_PCM_FORMAT_S16_LE) },
                "set_format",
            )?;
            check(
                unsafe { (alsa.hw_params_set_channels)(pcm, params, opts.channels as c_uint) },
                "set_channels",
            )?;
            let mut rate = opts.rate;
            check(
                unsafe { (alsa.hw_params_set_rate_near)(pcm, params, &mut rate, 0) },
                "set_rate_near",
            )?;
            // Leave period/buffer sizes to the driver: plugins such as PipeWire enforce a
            // minimum period and immediately enter XRUN if forced to an overly small one.
            check(
                unsafe { (alsa.hw_params)(pcm, params) },
                "snd_pcm_hw_params",
            )?;
            check(unsafe { (alsa.pcm_prepare)(pcm) }, "snd_pcm_prepare")?;
            Ok(rate)
        })();
        unsafe { (alsa.hw_params_free)(params) };
        result
    };

    let rate = match setup() {
        Ok(r) => r,
        Err(e) => {
            unsafe { (alsa.pcm_close)(pcm) };
            return Err(e);
        }
    };
    // Non-blocking reads return -EAGAIN when no audio is ready, so the capture loop
    // checks the stop flag regularly and shuts down promptly even if the device stalls.
    let rc = unsafe { (alsa.pcm_nonblock)(pcm, 1) };
    if rc < 0 {
        warn!(
            "snd_pcm_nonblock failed ({}); shutdown may be delayed",
            alsa.error(rc)
        );
    }

    let period_frames = ((rate as u64 * opts.chunk_ms) / 1000).max(64) as usize;
    let frame_bytes = opts.channels as usize * 2;
    let info = AudioInfo {
        device: opts.device.clone(),
        rate,
        channels: opts.channels,
        sample_format: "S16_LE",
        compression: if opts.zstd { "zstd" } else { "none" },
    };
    info!(
        device = %opts.device,
        rate,
        channels = opts.channels,
        compression = info.compression,
        "ALSA capture started"
    );

    let pcm = PcmHandle(pcm);
    std::thread::Builder::new()
        .name("alsa-capture".into())
        .spawn(move || {
            let mut buf = vec![0u8; period_frames * frame_bytes];
            while !stop.load(Ordering::Relaxed) {
                let read = unsafe {
                    (alsa.pcm_readi)(
                        pcm.as_ptr(),
                        buf.as_mut_ptr() as *mut c_void,
                        period_frames as c_ulong,
                    )
                };
                if read > 0 {
                    let bytes = (read as usize) * frame_bytes;
                    let payload = if opts.zstd {
                        match pack_audio(&buf[..bytes], opts.zstd_level) {
                            Ok(p) => p,
                            Err(e) => {
                                errors.fetch_add(1, Ordering::Relaxed);
                                warn!("audio compression failed: {e}");
                                continue;
                            }
                        }
                    } else {
                        buf[..bytes].to_vec()
                    };
                    ring.push(Sample {
                        ts_ms: now_ms(),
                        kind: SampleKind::Audio {
                            data: bytes::Bytes::from(payload),
                            compressed: opts.zstd,
                        },
                    });
                } else {
                    let err = read as c_int;
                    if err != -(libc::EAGAIN as c_int) && err != -(libc::EINTR as c_int) {
                        errors.fetch_add(1, Ordering::Relaxed);
                        if errors.load(Ordering::Relaxed) <= 10 {
                            warn!(
                                "ALSA readi returned {err} ({}); attempting recovery",
                                alsa.error(err)
                            );
                        }
                        let recovered = unsafe { (alsa.pcm_recover)(pcm.as_ptr(), err, 1) };
                        if recovered < 0 {
                            warn!(
                                "ALSA capture failed ({}); stopping audio",
                                alsa.error(recovered)
                            );
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            unsafe { (alsa.pcm_close)(pcm.as_ptr()) };
            info!("ALSA capture thread stopped");
        })
        .context("spawning ALSA capture thread")?;

    Ok(Some(info))
}

/// Wraps PCM bytes as `[u32 LE uncompressed_len][optional zstd frame]`.
pub fn pack_audio(pcm: &[u8], level: i32) -> Result<Vec<u8>> {
    let compressed = zstd_compress(pcm, level).context("compressing audio chunk")?;
    let mut out = Vec::with_capacity(4 + compressed.len());
    out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// Reverses `pack_audio` (or returns raw PCM for uncompressed chunks).
pub fn unpack_audio(data: &[u8], compressed: bool) -> Result<Vec<u8>> {
    if !compressed {
        return Ok(data.to_vec());
    }
    if data.len() < 4 {
        bail!("compressed audio chunk is truncated");
    }
    let expected = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    zstd_decompress(&data[4..], expected).context("decompressing audio chunk")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_roundtrip_zstd() {
        let pcm: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let packed = pack_audio(&pcm, 3).unwrap();
        assert!(packed.len() < pcm.len());
        assert_eq!(unpack_audio(&packed, true).unwrap(), pcm);
    }

    #[test]
    fn audio_roundtrip_plain() {
        let pcm = vec![7u8; 128];
        assert_eq!(unpack_audio(&pcm, false).unwrap(), pcm);
    }
}
