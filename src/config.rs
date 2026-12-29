use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};

pub const DEFAULT_CONFIG_PATH: &str = "config.toml";
pub const PBKDF2_ITERATIONS: u32 = 310_000;
const MIN_BYTES: u64 = 1024 * 1024; // 1 MiB
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub capture: CaptureConfig,
    pub ring: RingConfig,
    pub web: WebConfig,
    pub storage: StorageConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    /// V4L2 device node.
    pub video_device: PathBuf,
    /// Requested capture width (0 = driver default).
    pub width: u32,
    /// Requested capture height (0 = driver default).
    pub height: u32,
    /// Requested frames per second (0 = driver default).
    pub fps: u32,
    /// Preferred fourcc pixel format, e.g. "MJPG", "YUYV", "NV12".
    pub preferred_format: String,
    /// Number of mmap buffers used by V4L2 streaming.
    pub buffers: u32,
    /// ALSA capture device name, or null to disable audio.
    pub audio_device: Option<String>,
    /// Audio sample rate in Hz.
    pub audio_rate: u32,
    /// Audio channel count.
    pub audio_channels: u16,
    /// Audio chunk duration in milliseconds.
    pub audio_chunk_ms: u64,
    /// Movement detection enabled.
    /// When enabled, motion triggers automatic export after N seconds.
    pub movement_detection: bool,
    /// Movement detection threshold (0-100 percent).
    /// How much frame change triggers motion detection.
    pub movement_threshold: u8,
    /// Movement detection window (seconds).
    /// Span of ring time at the oldest edge to inspect for change.
    pub movement_window_secs: u64,
    /// Region of interest monitored for motion ("full", "center", "lower_third").
    #[serde(default)]
    pub movement_mask: crate::motion::MotionMaskPattern,
    /// Per-channel pixel difference (0-255) above which a pixel counts as changed,
    /// after subtracting the frame's global illumination shift. Lower values detect
    /// subtler movement but are more sensitive to JPEG noise; uniform exposure changes
    /// do not count as motion.
    #[serde(default)]
    pub movement_pixel_tolerance: u8,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct RingConfig {
    /// Maximum time span kept in the ring, in seconds.
    pub duration_secs: u64,
    /// Maximum total memory budget of the ring, in bytes.
    pub max_bytes: u64,
    /// JPEG quality (1..=100) when software-encoding raw V4L2 frames.
    pub jpeg_quality: u8,
    /// Compression for audio chunks: "zstd" or "none".
    pub audio_compression: String,
    /// zstd compression level (1..=22) for audio chunks.
    pub zstd_level: i32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebConfig {
    /// TLS listen address (host:port).
    pub bind: String,
    /// PEM-encoded certificate chain.
    pub tls_cert: PathBuf,
    /// PEM-encoded private key (PKCS#8 or RSA).
    pub tls_key: PathBuf,
    pub username: String,
    /// Plaintext password. Discouraged: prefer `password_hash`.
    pub password: Option<String>,
    /// PBKDF2 hash in the form `pbkdf2-sha256$<rounds>$<salt_b64>$<hash_b64>`.
    pub password_hash: Option<String>,
    /// Base64-encoded 32-byte signing secret. Generated randomly if omitted.
    pub session_secret: Option<String>,
    /// Session lifetime in seconds.
    pub session_ttl_secs: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    /// Directory where persisted recordings are written.
    pub dir: PathBuf,
    /// Container: "mp4", "mkv" or "webm".
    pub container: String,
    /// Video encoder: "libx264", "libvpx", "libvpx-vp9" or "copy".
    pub video_encoder: String,
    /// Audio encoder: "aac", "libopus" or "none".
    pub audio_encoder: String,
    /// Path to the ffmpeg binary.
    pub ffmpeg: PathBuf,
    /// Move the mp4 index (`moov`) to the front of the file so players can start
    /// playback without fetching the whole recording first. Costs one extra
    /// read+rewrite pass over the output file. Ignored for other containers.
    pub faststart: bool,
    /// Automatically delete persisted recordings older than this many seconds.
    /// None or 0 keeps recordings forever.
    pub retention_secs: Option<u64>,
    /// Burn the capture date and time (system local time) into every exported frame.
    /// Requires a re-encoding video encoder (not "copy") and a font for drawtext.
    pub burn_timestamp: bool,
    /// TTF/OTF/TTC font file used for the burned-in timestamp.
    /// None uses the system default via fontconfig ("Sans").
    pub timestamp_font: Option<PathBuf>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            video_device: PathBuf::from("/dev/video0"),
            width: 640,
            height: 480,
            fps: 15,
            preferred_format: "MJPG".to_string(),
            buffers: 4,
            audio_device: Some("default".to_string()),
            audio_rate: 16_000,
            audio_channels: 1,
            audio_chunk_ms: 40,
            movement_detection: false,
            movement_threshold: 5,
            movement_window_secs: 5,
            movement_mask: crate::motion::MotionMaskPattern::Full,
            movement_pixel_tolerance: crate::motion::PIXEL_DIFF_TOLERANCE,
        }
    }
}

impl Default for RingConfig {
    fn default() -> Self {
        Self {
            duration_secs: 30,
            max_bytes: 64 * 1024 * 1024,
            jpeg_quality: 75,
            audio_compression: "zstd".to_string(),
            zstd_level: 3,
        }
    }
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8443".to_string(),
            tls_cert: PathBuf::from("certs/server.pem"),
            tls_key: PathBuf::from("certs/server-key.pem"),
            username: "admin".to_string(),
            password: None,
            password_hash: None,
            session_secret: None,
            session_ttl_secs: 3600,
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("recordings"),
            container: "mp4".to_string(),
            video_encoder: "libx264".to_string(),
            audio_encoder: "aac".to_string(),
            ffmpeg: PathBuf::from("ffmpeg"),
            faststart: true,
            retention_secs: None,
            burn_timestamp: false,
            timestamp_font: None,
        }
    }
}

impl Config {
    /// Resolves the effective config path from CLI argument, `CAMREC_CONFIG`, or default.
    pub fn resolve_path(path: Option<&Path>) -> PathBuf {
        path.map(Path::to_path_buf).unwrap_or_else(|| {
            PathBuf::from(std::env::var("CAMREC_CONFIG").unwrap_or(DEFAULT_CONFIG_PATH.to_string()))
        })
    }

    pub fn load(path: Option<&Path>) -> Result<Self> {
        let path = Self::resolve_path(path);

        let mut cfg = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading config {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?
        } else if path.as_os_str() == DEFAULT_CONFIG_PATH {
            Config::default()
        } else {
            bail!("config file not found: {}", path.display());
        };

        if let Ok(v) = std::env::var("CAMREC_VIDEO_DEVICE") {
            cfg.capture.video_device = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("CAMREC_AUDIO_DEVICE") {
            cfg.capture.audio_device = if v.is_empty() { None } else { Some(v) };
        }
        if let Ok(v) = std::env::var("CAMREC_BIND") {
            cfg.web.bind = v;
        }
        if let Ok(v) = std::env::var("CAMREC_RING_SECS") {
            cfg.ring.duration_secs = v.parse().context("invalid CAMREC_RING_SECS")?;
        }

        cfg.capture.audio_device = cfg.capture.audio_device.filter(|s| !s.trim().is_empty());
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.capture.buffers < 2 || self.capture.buffers > 64 {
            bail!("capture.buffers must be between 2 and 64");
        }
        if self.capture.fps > 120 {
            bail!("capture.fps must be <= 120");
        }
        let fourcc = self.capture.preferred_format.to_ascii_uppercase();
        if fourcc.len() != 4
            || !fourcc
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b' ')
        {
            bail!("capture.preferred_format must be a 4-character FourCC");
        }
        if self.capture.width > 7680 || self.capture.height > 4320 {
            bail!("capture dimensions are out of range");
        }
        if !(8_000..=192_000).contains(&self.capture.audio_rate) {
            bail!("capture.audio_rate must be between 8000 and 192000");
        }
        if !(1..=8).contains(&self.capture.audio_channels) {
            bail!("capture.audio_channels must be between 1 and 8");
        }
        if !(10..=1000).contains(&self.capture.audio_chunk_ms) {
            bail!("capture.audio_chunk_ms must be between 10 and 1000");
        }
        if self.capture.movement_threshold > 100 {
            bail!("capture.movement_threshold must be between 0 and 100");
        }
        if self.capture.movement_window_secs > 3600 {
            bail!("capture.movement_window_secs must be <= 3600");
        }

        if !(1..=3600).contains(&self.ring.duration_secs) {
            bail!("ring.duration_secs must be between 1 and 3600");
        }
        if !(MIN_BYTES..=MAX_BYTES).contains(&self.ring.max_bytes) {
            bail!("ring.max_bytes must be between 1 MiB and 4 GiB");
        }
        if !(1..=100).contains(&self.ring.jpeg_quality) {
            bail!("ring.jpeg_quality must be between 1 and 100");
        }
        match self.ring.audio_compression.as_str() {
            "zstd" => {
                if !(1..=22).contains(&self.ring.zstd_level) {
                    bail!("ring.zstd_level must be between 1 and 22");
                }
            }
            "none" => {}
            other => bail!("invalid ring.audio_compression '{other}' (expected 'zstd' or 'none')"),
        }

        if self.web.bind.parse::<std::net::SocketAddr>().is_err() {
            bail!("web.bind must be a socket address like 127.0.0.1:8443");
        }
        if self.web.username.is_empty() || self.web.username.len() > 128 {
            bail!("web.username must be 1..=128 characters");
        }
        if self.web.password.is_none() && self.web.password_hash.is_none() {
            bail!("configure either web.password_hash (recommended) or web.password");
        }
        if !(60..=86400 * 30).contains(&self.web.session_ttl_secs) {
            bail!("web.session_ttl_secs must be between 60 and 2592000");
        }
        if let Some(secret) = &self.web.session_secret {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(secret)
                .context("web.session_secret must be base64")?;
            if bytes.len() < 32 {
                bail!("web.session_secret must decode to at least 32 bytes");
            }
        }

        if !matches!(self.storage.container.as_str(), "mp4" | "mkv" | "webm") {
            bail!("storage.container must be 'mp4', 'mkv' or 'webm'");
        }
        if !matches!(
            self.storage.video_encoder.as_str(),
            "libx264" | "libvpx" | "libvpx-vp9" | "copy"
        ) {
            bail!("storage.video_encoder must be 'libx264', 'libvpx', 'libvpx-vp9' or 'copy'");
        }
        if !matches!(
            self.storage.audio_encoder.as_str(),
            "aac" | "libopus" | "none"
        ) {
            bail!("storage.audio_encoder must be 'aac', 'libopus' or 'none'");
        }
        if self.storage.container == "webm" {
            if self.storage.video_encoder == "copy" || self.storage.video_encoder == "libx264" {
                bail!("webm requires video_encoder 'libvpx' or 'libvpx-vp9'");
            }
            if self.storage.audio_encoder != "libopus" && self.storage.audio_encoder != "none" {
                bail!("webm requires audio_encoder 'libopus' or 'none'");
            }
        }
        if self.storage.container == "mp4" && self.storage.audio_encoder == "libopus" {
            bail!("mp4 does not support 'libopus'; use 'aac'");
        }
        if self.storage.burn_timestamp && self.storage.video_encoder == "copy" {
            bail!(
                "storage.burn_timestamp requires re-encoding; storage.video_encoder must not be 'copy'"
            );
        }
        if let Some(font) = &self.storage.timestamp_font
            && !font.is_file()
        {
            bail!("storage.timestamp_font does not exist: {}", font.display());
        }
        if self
            .storage
            .retention_secs
            .is_some_and(|s| s > crate::persist::MAX_RETENTION_SECS)
        {
            bail!(
                "storage.retention_secs must be 0..={} (0 disables expiration)",
                crate::persist::MAX_RETENTION_SECS
            );
        }
        Ok(())
    }

    pub fn ring_duration_ms(&self) -> u64 {
        self.ring.duration_secs * 1000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movement_window_secs_is_bounded() {
        let mut cfg = Config::default();
        cfg.web.password_hash = Some("pbkdf2-sha256$1$AQ==$AQ==".into());
        cfg.capture.movement_window_secs = 3600;
        assert!(cfg.validate().is_ok());
        cfg.capture.movement_window_secs = u64::MAX;
        assert!(cfg.validate().is_err());
    }
}
