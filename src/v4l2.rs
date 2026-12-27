//! Linux V4L2 video capture using memory-mapped streaming I/O.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use image::RgbImage;
use image::codecs::jpeg::JpegEncoder;
use tokio::sync::watch;
use tracing::{info, warn};
use v4l::buffer::Type;
use v4l::io::mmap::Stream as MmapStream;
use v4l::io::traits::CaptureStream;
use v4l::io::traits::Stream as V4lStream;
use v4l::prelude::*;
use v4l::video::capture::Parameters as CaptureParameters;
use v4l::video::traits::Capture;
use v4l::{Format, FourCC};

use crate::config::CaptureConfig;
use crate::ring::{RingBuffer, Sample, SampleKind};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub device: String,
    pub driver: String,
    pub card: String,
    pub fourcc: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub jpeg_source: &'static str,
}

#[derive(Debug, Default)]
pub struct CaptureCounters {
    pub frames: AtomicU64,
    pub errors: AtomicU64,
    pub last_frame_ts_ms: AtomicI64,
}

/// Configure the V4L2 device and start the blocking capture loop.
pub fn start(
    cfg: &CaptureConfig,
    jpeg_quality: u8,
    ring: Arc<RingBuffer>,
    live_tx: watch::Sender<Option<Bytes>>,
    counters: Arc<CaptureCounters>,
    stop: Arc<AtomicBool>,
) -> Result<VideoInfo> {
    let dev = Device::with_path(&cfg.video_device)
        .with_context(|| format!("opening V4L2 device {}", cfg.video_device.display()))?;

    let caps = dev.query_caps().context("VIDIOC_QUERYCAP")?;
    if !caps
        .capabilities
        .contains(v4l::capability::Flags::VIDEO_CAPTURE)
    {
        bail!(
            "{} does not support video capture",
            cfg.video_device.display()
        );
    }
    if !caps
        .capabilities
        .contains(v4l::capability::Flags::STREAMING)
    {
        bail!(
            "{} does not support streaming I/O",
            cfg.video_device.display()
        );
    }

    let (format, jpeg_source) = negotiate_format(&dev, cfg)?;
    let fourcc = String::from_utf8_lossy(&format.fourcc.repr).to_string();
    info!(
        device = %cfg.video_device.display(),
        driver = %caps.driver,
        card = %caps.card,
        "negotiated V4L2 format {} {}x{} (bytesperline {}, sizeimage {}, jpeg: {})",
        fourcc, format.width, format.height, format.stride, format.size, jpeg_source
    );

    let actual_fps = if cfg.fps > 0 {
        match dev.set_params(&CaptureParameters::with_fps(cfg.fps)) {
            Ok(p) if p.interval.numerator > 0 && p.interval.denominator > 0 => {
                (p.interval.denominator / p.interval.numerator).max(1)
            }
            Ok(_) => cfg.fps,
            Err(e) => {
                warn!("VIDIOC_S_PARM failed (using software frame pacing): {e}");
                cfg.fps
            }
        }
    } else {
        0
    };

    let mut stream = MmapStream::with_buffers(&dev, Type::VideoCapture, cfg.buffers)
        .context("allocating V4L2 mmap buffers")?;
    stream.set_timeout(Duration::from_millis(500));

    let info = VideoInfo {
        device: cfg.video_device.display().to_string(),
        driver: caps.driver,
        card: caps.card,
        fourcc: fourcc.clone(),
        width: format.width,
        height: format.height,
        fps: if actual_fps > 0 { actual_fps } else { cfg.fps },
        jpeg_source,
    };

    let target_interval = if cfg.fps > 0 {
        Duration::from_micros(1_000_000 / cfg.fps as u64)
    } else {
        Duration::ZERO
    };

    // Extract motion config as owned values (closure can't capture cfg reference)
            let movement_detection = cfg.movement_detection;
            let movement_threshold = cfg.movement_threshold;
            let movement_window_secs = cfg.movement_window_secs;

            std::thread::Builder::new()
                .name("v4l2-capture".into())
                .spawn(move || {
                    let is_mjpeg = fourcc == "MJPG" || fourcc == "JPEG";
                    let mut last_sent = Instant::now() - target_interval;
                    let mut motion = MotionState::new(
                        movement_detection,
                        movement_threshold,
                        movement_window_secs,
                    );
            if let Err(e) = V4lStream::start(&mut stream) {
                counters.errors.fetch_add(1, Ordering::Relaxed);
                warn!("VIDIOC_STREAMON failed: {e}");
                return;
            }

            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match CaptureStream::next(&mut stream) {
                    Ok((buf, meta)) => {
                        let used = (meta.bytesused as usize).min(buf.len());
                        // Throttle to configured fps before decoding/encoding, so discarded
                        // buffers don't burn CPU (especially for software YUV->JPEG conversion).
                        // Still dequeue every buffer to keep the driver queue healthy.
                        if !target_interval.is_zero() && last_sent.elapsed() < target_interval {
                            continue;
                        }
                        let frames =
                            extract_jpeg_frames(&buf[..used], is_mjpeg, &format, jpeg_quality);
                        if frames.is_empty() {
                            counters.errors.fetch_add(1, Ordering::Relaxed);
                            warn!("no decodable frame in V4L2 buffer ({} bytes)", used);
                            if is_mjpeg {
                                // Reset the queue after a malformed buffer.
                                let _ = V4lStream::stop(&mut stream);
                            }
                            continue;
                        }
                        // Timestamp after (potentially slow) software JPEG encoding.
                        let ts_ms = now_ms();
                        last_sent = Instant::now();
                        for jpeg in frames {
                            let size = jpeg.len();
                            counters.frames.fetch_add(1, Ordering::Relaxed);
                            counters.last_frame_ts_ms.store(ts_ms, Ordering::Relaxed);
                            // Update motion detection before moving jpeg
                            if motion.update(&jpeg, format.width, format.height, ts_ms).unwrap_or(false) {
                                // Sustained motion detected - note the timestamp for export triggering
                            }
                            let _ = live_tx.send(Some(jpeg.clone()));
                            ring.push(Sample {
                                ts_ms,
                                kind: SampleKind::Video { jpeg },
                            });
                            tracing::trace!("captured JPEG frame ({} bytes)", size);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                        // No frame arrived within the poll timeout. STREAMOFF clears the driver's
                        // buffer queue so the next `next()` can safely re-queue all buffers.
                        let _ = V4lStream::stop(&mut stream);
                    }
                    Err(e) => {
                        counters.errors.fetch_add(1, Ordering::Relaxed);
                        warn!("V4L2 capture error: {e}");
                        let _ = V4lStream::stop(&mut stream);
                        std::thread::sleep(Duration::from_millis(250));
                    }
                }
            }
            let _ = V4lStream::stop(&mut stream);
            info!("V4L2 capture thread stopped");
        })
        .context("spawning V4L2 capture thread")?;

    Ok(info)
}

fn negotiate_format(dev: &Device, cfg: &CaptureConfig) -> Result<(Format, &'static str)> {
    let current = dev.format().context("VIDIOC_G_FMT")?;
    let width = if cfg.width > 0 {
        cfg.width
    } else {
        current.width
    };
    let height = if cfg.height > 0 {
        cfg.height
    } else {
        current.height
    };

    let mut candidates: Vec<String> = vec![cfg.preferred_format.to_ascii_uppercase()];
    for c in ["MJPG", "YUYV", "NV12", "YU12", "RGB3"] {
        let c = c.to_string();
        if !candidates.contains(&c) {
            candidates.push(c);
        }
    }

    let supported = dev.enum_formats().unwrap_or_default();
    let mut last_err = None;
    for code in &candidates {
        if !supported.is_empty()
            && !supported
                .iter()
                .any(|d| d.fourcc.repr.as_slice() == code.as_bytes())
        {
            continue;
        }
        let code_bytes: [u8; 4] = code
            .as_bytes()
            .try_into()
            .expect("fourcc is always 4 bytes");
        let fourcc = FourCC::new(&code_bytes);
        match dev.set_format(&Format::new(width, height, fourcc)) {
            Ok(fmt) => {
                let negotiated = String::from_utf8_lossy(&fmt.fourcc.repr).to_string();
                if negotiated != *code || fmt.width == 0 || fmt.height == 0 {
                    continue;
                }
                let source = if negotiated == "MJPG" || negotiated == "JPEG" {
                    "camera"
                } else if matches!(negotiated.as_str(), "YUYV" | "NV12" | "YU12" | "RGB3") {
                    "software"
                } else {
                    continue;
                };
                return Ok((fmt, source));
            }
            Err(e) => last_err = Some(e),
        }
    }
    match last_err {
        Some(e) => Err(e).context("no usable V4L2 capture format"),
        None => bail!(
            "no usable V4L2 capture format found on {}",
            cfg.video_device.display()
        ),
    }
}

/// Splits one or more JPEG images out of a V4L2 buffer, or encodes a raw frame to JPEG.
fn extract_jpeg_frames(data: &[u8], is_mjpeg: bool, format: &Format, quality: u8) -> Vec<Bytes> {
    if is_mjpeg {
        return split_mjpeg(data);
    }
    let rgb = match &format.fourcc.repr {
        b"YUYV" | b"YVYU" => yuyv_to_rgb(
            data,
            format.width as usize,
            format.height as usize,
            format.stride as usize,
        ),
        b"NV12" => nv12_to_rgb(
            data,
            format.width as usize,
            format.height as usize,
            format.stride as usize,
        ),
        b"YU12" | b"I420" => yu12_to_rgb(
            data,
            format.width as usize,
            format.height as usize,
            format.stride as usize,
        ),
        b"RGB3" => {
            let stride = (format.stride as usize).max(format.width as usize * 3);
            let w = format.width as usize;
            let h = format.height as usize;
            if data.len() < stride * h {
                return Vec::new();
            }
            let mut out = vec![0u8; w * h * 3];
            for y in 0..h {
                out[y * w * 3..(y + 1) * w * 3]
                    .copy_from_slice(&data[y * stride..y * stride + w * 3]);
            }
            Some(out)
        }
        _ => None,
    };
    let Some(rgb) = rgb else {
        return Vec::new();
    };
    let Some(img) = RgbImage::from_raw(format.width, format.height, rgb) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(format.width as usize * format.height as usize / 4);
    match JpegEncoder::new_with_quality(&mut out, quality).encode_image(&img) {
        Ok(()) if !out.is_empty() => vec![Bytes::from(out)],
        Ok(()) => Vec::new(),
        Err(e) => {
            warn!("JPEG encoding failed: {e}");
            Vec::new()
        }
    }
}

/// Splits concatenated JPEG images by walking their marker segments rather than
/// searching for raw `FF D9` bytes, which also occur inside EXIF thumbnails/comments.
fn split_mjpeg(data: &[u8]) -> Vec<Bytes> {
    let mut frames = Vec::new();
    let mut i = 0;
    while i + 1 < data.len() {
        if data[i] != 0xFF || data[i + 1] != 0xD8 {
            i += 1;
            continue;
        }
        let start = i;
        let mut pos = i + 2;
        let mut complete = false;
        while pos < data.len() {
            if data[pos] != 0xFF {
                pos += 1;
                continue;
            }
            // Skip 0xFF fill bytes before the marker code.
            while pos < data.len() && data[pos] == 0xFF {
                pos += 1;
            }
            if pos >= data.len() {
                break;
            }
            let marker = data[pos];
            pos += 1;
            match marker {
                0x00 => continue,                      // byte-stuffed 0xFF in entropy data
                0x01 | 0xD0..=0xD7 | 0xD8 => continue, // standalone markers
                0xD9 => {
                    frames.push(Bytes::copy_from_slice(&data[start..pos]));
                    i = pos;
                    complete = true;
                    break;
                }
                _ => {
                    // All other markers carry a 2-byte length (including these 2 bytes).
                    if pos + 2 > data.len() {
                        break;
                    }
                    let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                    if len < 2 || pos + len > data.len() {
                        break;
                    }
                    pos += len;
                }
            }
        }
        if !complete {
            break;
        }
    }
    frames
}

fn clamp(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

fn yuyv_to_rgb(data: &[u8], width: usize, height: usize, stride: usize) -> Option<Vec<u8>> {
    let stride = stride.max(width * 2);
    if data.len() < stride * height {
        return None;
    }
    let mut rgb = vec![0u8; width * height * 3];
    for y in 0..height {
        let row = &data[y * stride..y * stride + stride];
        for x in (0..width).step_by(2) {
            let i = x * 2;
            let y0 = row[i] as i32 - 16;
            let u = row[i + 1] as i32 - 128;
            let y1 = row[i + 2] as i32 - 16;
            let v = row[i + 3] as i32 - 128;
            let r0 = clamp((298 * y0 + 409 * v + 128) >> 8);
            let g0 = clamp((298 * y0 - 100 * u - 208 * v + 128) >> 8);
            let b0 = clamp((298 * y0 + 516 * u + 128) >> 8);
            let r1 = clamp((298 * y1 + 409 * v + 128) >> 8);
            let g1 = clamp((298 * y1 - 100 * u - 208 * v + 128) >> 8);
            let b1 = clamp((298 * y1 + 516 * u + 128) >> 8);
            let o = (y * width + x) * 3;
            rgb[o] = r0;
            rgb[o + 1] = g0;
            rgb[o + 2] = b0;
            if x + 1 < width {
                rgb[o + 3] = r1;
                rgb[o + 4] = g1;
                rgb[o + 5] = b1;
            }
        }
    }
    Some(rgb)
}

fn yu12_to_rgb(data: &[u8], width: usize, height: usize, stride: usize) -> Option<Vec<u8>> {
    let stride = stride.max(width);
    let uv_stride = stride.div_ceil(2);
    let y_size = stride * height;
    let uv_size = uv_stride * height.div_ceil(2);
    if data.len() < y_size + 2 * uv_size {
        return None;
    }
    let (u_plane, v_plane) = data[y_size..].split_at(uv_size);
    let mut rgb = vec![0u8; width * height * 3];
    for y in 0..height {
        let y_row = &data[y * stride..y * stride + stride];
        let uv_row = (y / 2) * uv_stride;
        for x in 0..width {
            let yy = y_row[x] as i32 - 16;
            let u = u_plane[uv_row + x / 2] as i32 - 128;
            let v = v_plane[uv_row + x / 2] as i32 - 128;
            let o = (y * width + x) * 3;
            rgb[o] = clamp((298 * yy + 409 * v + 128) >> 8);
            rgb[o + 1] = clamp((298 * yy - 100 * u - 208 * v + 128) >> 8);
            rgb[o + 2] = clamp((298 * yy + 516 * u + 128) >> 8);
        }
    }
    Some(rgb)
}

fn nv12_to_rgb(data: &[u8], width: usize, height: usize, stride: usize) -> Option<Vec<u8>> {
    let stride = stride.max(width);
    let y_size = stride * height;
    let uv_size = stride * (height / 2);
    if data.len() < y_size + uv_size {
        return None;
    }
    let mut rgb = vec![0u8; width * height * 3];
    for y in 0..height {
        let y_row = &data[y * stride..y * stride + stride];
        let uv_row = &data[y_size + (y / 2) * stride..y_size + (y / 2) * stride + stride];
        for x in 0..width {
            let yy = y_row[x] as i32 - 16;
            let u = uv_row[x & !1] as i32 - 128;
            let v = uv_row[(x & !1) + 1] as i32 - 128;
            let o = (y * width + x) * 3;
            rgb[o] = clamp((298 * yy + 409 * v + 128) >> 8);
            rgb[o + 1] = clamp((298 * yy - 100 * u - 208 * v + 128) >> 8);
            rgb[o + 2] = clamp((298 * yy + 516 * u + 128) >> 8);
        }
    }
    Some(rgb)
}


/// State tracking for motion detection across frames.
#[derive(Debug)]
pub struct MotionState {
    /// Previous JPEG frame for comparison (None if not yet initialized).
    prev_frame: Option<Bytes>,
    /// Timestamp when motion was first detected (None if not yet detecting).
    motion_start_ts: Option<i64>,
    /// Movement detection enabled flag from config.
    enabled: bool,
    /// Motion detection threshold (0-100 percent).
    threshold: u8,
    /// Motion window duration in seconds - how long motion must be sustained.
    window_secs: u64,
}

impl MotionState {
    /// Create new motion state.
    pub fn new(enabled: bool, threshold: u8, window_secs: u64) -> Self {
        Self {
            prev_frame: None,
            motion_start_ts: None,
            enabled,
            threshold,
            window_secs,
        }
    }

    /// Calculate motion between the previous and current frame.
    /// Returns `Some(true)` if motion has been sustained for at least `window_secs`,
    /// triggering export. Returns `None` otherwise.
    pub fn update(&mut self, curr_frame: &[u8], width: u32, height: u32, ts_ms: i64) -> Option<bool> {
        if !self.enabled {
            self.prev_frame = Some(curr_frame.to_vec().into());
            return None;
        }

        // Initialize previous frame on first call
        if self.prev_frame.is_none() {
            self.prev_frame = Some(curr_frame.to_vec().into());
            self.motion_start_ts = None;
            return None;
        }

        let percent = calculate_motion(
            self.prev_frame.as_ref().unwrap(),
            curr_frame,
            width,
            height,
            self.threshold,
        );

        if percent > 0 {
            // Motion detected
            if self.motion_start_ts.is_none() {
                self.motion_start_ts = Some(ts_ms);
            }

            // Check if motion has been sustained for the required window
            if let Some(start_ts) = self.motion_start_ts {
                let elapsed_ms = ts_ms.saturating_sub(start_ts);
                let elapsed_secs = (elapsed_ms as f64 / 1000.0).ceil() as u64;
                if elapsed_secs >= self.window_secs {
                    // Sustained motion detected - trigger export
                    self.motion_start_ts = None; // Reset for next detection
                    self.prev_frame = Some(curr_frame.to_vec().into());
                    return Some(true); // Export should trigger
                }
            }
        } else {
            // No motion - reset tracking
            self.prev_frame = Some(curr_frame.to_vec().into());
            self.motion_start_ts = None;
        }

        self.prev_frame = Some(curr_frame.to_vec().into());
        None // No export trigger yet
    }
}

/// Calculate motion between two JPEG frames.
/// Returns the percentage of changed pixels (0-100).
pub fn calculate_motion(prev_frame: &[u8], curr_frame: &[u8], width: u32, height: u32, threshold: u8) -> u8 {
    let pixels = width as u32 * height as u32;
    if pixels == 0 || prev_frame.len() != curr_frame.len() {
        return 0;
    }
    let mut changed = 0u32;
    for i in 0..prev_frame.len() {
        if prev_frame[i] != curr_frame[i] {
            changed += 1;
        }
    }
    let percent = (changed as u32 * 100) / (pixels * 3); // 3 bytes per RGB pixel
    if percent > threshold as u32 {
        percent as u8
    } else {
        0
    }
}#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_multiple_mjpeg_frames() {
        let mut data = vec![0x00, 0x11];
        data.extend_from_slice(&[0xFF, 0xD8, 0x12, 0x34, 0xFF, 0xD9]);
        data.extend_from_slice(&[0xFF, 0xD8, 0x56, 0xFF, 0xD9]);
        data.extend_from_slice(&[0xFF, 0xD8, 0x99]); // incomplete tail
        let frames = split_mjpeg(&data);
        assert_eq!(frames.len(), 2);
        assert_eq!(&frames[0][..], &[0xFF, 0xD8, 0x12, 0x34, 0xFF, 0xD9]);
        assert_eq!(&frames[1][..], &[0xFF, 0xD8, 0x56, 0xFF, 0xD9]);
    }

    #[test]
    fn splits_mjpeg_with_embedded_soi_eoi_in_app_segment() {
        // APP1 segment whose payload contains a thumbnail SOI/EOI pair plus a stuffed FF 00.
        let app_payload: Vec<u8> = vec![
            b'E', b'x', b'i', b'f', 0xFF, 0xD8, 0xAA, 0xFF, 0xD9, 0xFF, 0x00,
        ];
        let mut frame = vec![0xFF, 0xD8, 0xFF, 0xE1];
        frame.extend_from_slice(&((app_payload.len() + 2) as u16).to_be_bytes());
        frame.extend_from_slice(&app_payload);
        frame.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        frame.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34]);
        frame.extend_from_slice(&[0xFF, 0xD9]);

        let mut data = vec![0x00, 0x11];
        data.extend_from_slice(&frame);
        data.extend_from_slice(&frame);
        let frames = split_mjpeg(&data);
        assert_eq!(frames.len(), 2);
        assert_eq!(&frames[0][..], &frame[..]);
        assert_eq!(&frames[1][..], &frame[..]);
    }

    #[test]
    fn encodes_yu12_to_jpeg() {
        let (w, h) = (4, 4);
        let mut data = vec![180u8; w * h]; // Y plane
        data.extend_from_slice(&vec![128u8; (w / 2) * (h / 2)]); // U
        data.extend_from_slice(&vec![128u8; (w / 2) * (h / 2)]); // V
        let fmt = Format::new(w as u32, h as u32, FourCC::new(b"YU12"));
        let frames = extract_jpeg_frames(&data, false, &fmt, 75);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].starts_with(&[0xFF, 0xD8]));
        assert!(frames[0].ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn encodes_yuyv_to_jpeg() {
        let width = 4;
        let height = 2;
        let mut data = vec![0u8; width * 2 * height];
        for i in (0..data.len()).step_by(4) {
            data[i] = 180; // Y0
            data[i + 1] = 128; // U
            data[i + 2] = 180; // Y1
            data[i + 3] = 128; // V
        }
        let fmt = Format::new(width as u32, height as u32, FourCC::new(b"YUYV"));
        let frames = extract_jpeg_frames(&data, false, &fmt, 75);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].starts_with(&[0xFF, 0xD8]));
        assert!(frames[0].ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn encodes_nv12_to_jpeg() {
        let (w, h) = (4, 4);
        let data = vec![128u8; w * h + w * (h / 2)];
        let fmt = Format::new(w as u32, h as u32, FourCC::new(b"NV12"));
        let frames = extract_jpeg_frames(&data, false, &fmt, 70);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].starts_with(&[0xFF, 0xD8]));
    }
}
