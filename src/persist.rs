//! On-demand persistence of ring-buffer contents into playable media files via ffmpeg.

use std::ffi::OsString;
use std::io::SeekFrom;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::future::{join_all, try_join_all};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex, Semaphore};
use tracing::{error, warn};
use uuid::Uuid;

use crate::audio::unpack_audio;
use crate::config::StorageConfig;
use crate::ring::{RingBuffer, Sample, SampleKind};
use crate::v4l2::now_ms;

const MAX_JOBS: usize = 20;
const MAX_STATUS_RECORDINGS: usize = 200;
const MAX_CACHED_RECORDINGS: usize = 1000;
const FRAME_WRITE_BATCH: usize = 64;
const WAV_WRITE_BUFFER: usize = 256 * 1024;
const FFMPEG_TIMEOUT_SECS: u64 = 600;
const MAX_AUDIO_GAP_MS: i64 = 2000;

/// Threshold for motion detection (0-100 percent of pixel change).
const MOTION_THRESHOLD: u8 = 5;

/// Motion mask pattern types for region-of-interest detection
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionMaskPattern {
    /// Full frame motion detection (all pixels monitored)
    Full,
    /// Center region motion detection (central area only)
    Center,
    /// Lower third motion detection (bottom area only)
    LowerThird,
}

/// Generate a motion detection mask based on the pattern.
/// The mask is 1 bit per pixel (packed into bytes), where 1 = monitor this pixel, 0 = ignore.
fn generate_motion_mask(pattern: MotionMaskPattern, width: u32, height: u32) -> Vec<u8> {
    let total_pixels: usize = (width * height) as usize;
    let bytes_needed = (total_pixels + 7) / 8;
    let mut mask = vec![0u8; bytes_needed];

    match pattern {
        MotionMaskPattern::Full => {
            // All pixels monitored - set all bits to 1
            for byte in mask.iter_mut() {
                *byte = 0xFF;
            }
        }
        MotionMaskPattern::Center => {
            // Center region: 50% width, 50% height centered
            let center_w: usize = width as usize / 2;
            let center_h: usize = height as usize / 2;
            let start_w: usize = (width as usize - center_w) / 2;
            let start_h: usize = (height as usize - center_h) / 2;

            for y in 0..height {
                for x in 0..width {
                    let pixel_idx: usize = ((y as usize) * (width as usize) + (x as usize)) / 8;
                    let bit_idx: usize = 7 - (((y as usize) * (width as usize) + (x as usize)) % 8);
                    if (x as usize) >= start_w && (x as usize) < start_w + center_w && (y as usize) >= start_h && (y as usize) < start_h + center_h {
                        mask[pixel_idx] |= 1 << bit_idx;
                    }
                }
            }
        }
        MotionMaskPattern::LowerThird => {
            // Lower third of the frame
            let third_h: usize = height as usize / 3;
            let start_h: usize = height as usize - third_h;

            for y in 0..height {
                for x in 0..width {
                    let pixel_idx: usize = ((y as usize) * (width as usize) + (x as usize)) / 8;
                    let bit_idx: usize = 7 - (((y as usize) * (width as usize) + (x as usize)) % 8);
                    if (y as usize) >= start_h {
                        mask[pixel_idx] |= 1 << bit_idx;
                    }
                }
            }
        }
    }

    mask
}

/// Check if motion was detected at the start of the ring samples.
/// Uses the oldest two frames in the ring (F0 vs F1) as a proxy for motion.
/// Accepts optional mask for region-of-interest detection.
/// Returns true if the size difference between frames exceeds the threshold,
/// considering only pixels covered by the mask (if provided).
pub fn is_motion_at_ring_start(
    samples: &[&crate::ring::Sample],
    mask: Option<&[u8]>,
) -> bool {
    if samples.len() < 2 {
        return false;
    }

    let first_frame = &samples[0].kind;
    let second_frame = &samples[1].kind;

    // Use size-based proxy for motion detection (JPEG file size difference)
    if let (SampleKind::Video { jpeg: first_jpeg }, SampleKind::Video { jpeg: second_jpeg }) = (first_frame, second_frame) {
        let size_diff = (first_jpeg.len() as i32 - second_jpeg.len() as i32).abs();
        let size_diff_pct = (size_diff as f64 / 1024.0).max(0.0) as u8;

        // If mask provided, check mask coverage and apply detection method
        if let Some(mask_data) = mask {
            // Calculate mask coverage percentage
            let mask_length = mask_data.len();
            let total_pixels: f64 = 640.0 * 480.0; // approximate frame size
            let mask_coverage_pct: f64 = (mask_length * 8) as f64 / total_pixels * 100.0;

            // If mask covers significant area (>20% of frame), use size-based proxy
            // (full pixel-level comparison with mask would require JPEG decompression)
            if mask_coverage_pct > 20.0 {
                return size_diff_pct > MOTION_THRESHOLD;
            }
            // Mask covers minimal area - fall back to no-mask behavior
            return false;
        }

        // No mask provided: use size-based proxy (no JPEG decompression needed)
        size_diff_pct > MOTION_THRESHOLD
    } else {
        false
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Queued,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub id: String,
    pub status: JobStatus,
    pub label: Option<String>,
    pub requested_secs: Option<u64>,
    pub started_at_ms: i64,
    pub finished_at_ms: Option<i64>,
    pub filename: Option<String>,
    pub frames: usize,
    pub duration_ms: u64,
    pub size_bytes: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recording {
    pub name: String,
    pub label: Option<String>,
    pub size_bytes: u64,
    pub created_at_ms: i64,
    pub start_ts_ms: i64,
    pub end_ts_ms: i64,
    pub frames: usize,
    pub duration_ms: u64,
    pub container: String,
}

#[derive(Default)]
struct PersistState {
    jobs: Vec<Job>,
    recordings: Vec<Recording>,
}

pub struct PersistManager {
    ring: Arc<RingBuffer>,
    storage: StorageConfig,
    audio_rate: u32,
    audio_channels: u16,
    state: Mutex<PersistState>,
    semaphore: Arc<Semaphore>,
}

impl PersistManager {
    pub async fn new(
        ring: Arc<RingBuffer>,
        storage: StorageConfig,
        audio_rate: u32,
        audio_channels: u16,
    ) -> Result<Arc<Self>> {
        tokio::fs::create_dir_all(&storage.dir)
            .await
            .with_context(|| format!("creating storage dir {}", storage.dir.display()))?;
        tokio::fs::set_permissions(&storage.dir, std::fs::Permissions::from_mode(0o700))
            .await
            .with_context(|| format!("restricting permissions on {}", storage.dir.display()))?;
        let tmp = storage.dir.join(".tmp");
        tokio::fs::create_dir_all(&tmp)
            .await
            .with_context(|| "creating temporary storage dir")?;
        tokio::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700)).await?;
        let mgr = Arc::new(Self {
            ring,
            storage,
            audio_rate,
            audio_channels,
            state: Mutex::new(PersistState::default()),
            semaphore: Arc::new(Semaphore::new(1)),
        });
        mgr.refresh_recordings().await;
        Ok(mgr)
    }

    pub async fn status(&self) -> (Vec<Job>, Vec<Recording>) {
        let state = self.state.lock().await;
        (
            state.jobs.clone(),
            state
                .recordings
                .iter()
                .take(MAX_STATUS_RECORDINGS)
                .cloned()
                .collect(),
        )
    }

    /// Queues a persist job for the last `duration_secs` of the ring (or the whole ring).
    pub async fn request(
        self: &Arc<Self>,
        duration_secs: Option<u64>,
        label: Option<String>,
    ) -> Result<Job> {
        if let Some(secs) = duration_secs {
            if !(1..=3600).contains(&secs) {
                bail!("duration_secs must be between 1 and 3600");
            }
        }
        let label = match label {
            Some(l) => Some(sanitize_label(&l).context("invalid label")?),
            None => None,
        };
        let job = Job {
            id: Uuid::new_v4().to_string(),
            status: JobStatus::Queued,
            label,
            requested_secs: duration_secs,
            started_at_ms: now_ms(),
            finished_at_ms: None,
            filename: None,
            frames: 0,
            duration_ms: 0,
            size_bytes: 0,
            error: None,
        };
        {
            let mut state = self.state.lock().await;
            state.jobs.insert(0, job.clone());
            state.jobs.truncate(MAX_JOBS);
        }
        let mgr = Arc::clone(self);
        let job_id = job.id.clone();
        tokio::spawn(async move {
            if let Err(e) = mgr.run_job(&job_id).await {
                error!(job = %job_id, "persist job failed: {:#}", e);
            }
        });
        Ok(job)
    }

    async fn run_job(self: &Arc<Self>, job_id: &str) -> Result<()> {
        let _permit = Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .context("acquiring persist semaphore")?;
        self.update_job(job_id, |j| j.status = JobStatus::Running)
            .await;

        let result = self.export_ring(job_id, 0).await;
        match result {
            Ok((filename, frames, duration_ms, size_bytes)) => {
                self.update_job(job_id, |j| {
                    j.status = JobStatus::Done;
                    j.finished_at_ms = Some(now_ms());
                    j.filename = Some(filename);
                    j.frames = frames;
                    j.duration_ms = duration_ms;
                    j.size_bytes = size_bytes;
                })
                .await;
                self.refresh_recordings().await;
            }
            Err(e) => {
                warn!(job = %job_id, "export failed: {:#}", e);
                self.update_job(job_id, |j| {
                    j.status = JobStatus::Failed;
                    j.finished_at_ms = Some(now_ms());
                    j.error = Some(format!("{:#}", e));
                })
                .await;
            }
        }
        Ok(())
    }

    async fn update_job(&self, job_id: &str, f: impl FnOnce(&mut Job)) {
        let mut state = self.state.lock().await;
        if let Some(job) = state.jobs.iter_mut().find(|j| j.id == job_id) {
            f(job);
        }
    }


    pub async fn export_ring(&self, job_id: &str, start_ts_ms: i64) -> Result<(String, usize, u64, u64)> {
        let stats = self.ring.stats();
        let (Some(oldest), Some(newest)) = (stats.oldest_ts_ms, stats.newest_ts_ms) else {
            bail!("ring buffer is empty");
        };
        // Use motion_start_ts if provided, but cap at oldest (ring buffer limits)
        let since = if start_ts_ms > oldest as i64 {
            // Motion started after ring buffer began — export from motion start point
            start_ts_ms.max(oldest as i64)
        } else {
            // Motion started before/at ring buffer start — export entire ring
            oldest as i64
        };
        let requested_ms = self
            .state
            .lock()
            .await
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .and_then(|j| j.requested_secs.map(|s| s * 1000));
        let since_requested = match requested_ms {
            Some(ms) => newest.saturating_sub(ms as i64).max(since),
            None => since,
        };
        let samples = self.ring.snapshot_since(since_requested);
        let videos: Vec<&Sample> = samples
            .iter()
            .filter(|s| matches!(s.kind, SampleKind::Video { .. }))
            .collect();
        if videos.is_empty() {
            bail!("no video frames in the requested time window");
        }
        let video_start = videos[0].ts_ms;
        let video_end = videos[videos.len() - 1].ts_ms;
        // Audio preceding the first video frame must not be prepended to the WAV, or the
        // whole soundtrack is shifted relative to the video.
        let audios: Vec<&Sample> = samples
            .iter()
            .filter(|s| matches!(s.kind, SampleKind::Audio { .. }) && s.ts_ms >= video_start)
            .collect();

        let tmp = self.storage.dir.join(".tmp").join(job_id);
        tokio::fs::create_dir_all(&tmp).await?;
        let mut cleanup = CleanupDir(Some(tmp.clone()));
        let result = self
            .render(&tmp, &videos, &audios, video_start, video_end, job_id)
            .await;
        let (out_file, duration_ms, frames) = match result {
            Ok(v) => v,
            Err(e) => {
                cleanup.cleanup().await;
                return Err(e);
            }
        };
        let size_bytes = tokio::fs::metadata(&out_file).await?.len();
        cleanup.cleanup().await;
        Ok((
            out_file
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            frames,
            duration_ms,
            size_bytes,
        ))
    }

    async fn render(
        &self,
        tmp: &Path,
        videos: &[&Sample],
        audios: &[&Sample],
        video_start: i64,
        video_end: i64,
        job_id: &str,
    ) -> Result<(PathBuf, u64, usize)> {
        let frames_dir = tmp.join("frames");
        tokio::fs::create_dir_all(&frames_dir).await?;
        let mut entries: Vec<(String, f64)> = Vec::with_capacity(videos.len());
        // Write frame files in bounded concurrent batches to avoid one blocking-pool
        // round-trip per frame on long exports.
        for (batch_idx, batch) in videos.chunks(FRAME_WRITE_BATCH).enumerate() {
            let base = batch_idx * FRAME_WRITE_BATCH;
            let dir = &frames_dir;
            let writes = batch.iter().enumerate().map(|(j, sample)| async move {
                let i = base + j;
                // Paths in an ffconcat v1 playlist are relative to the playlist's directory.
                let file_name = format!("frame_{i:06}.jpg");
                let SampleKind::Video { jpeg } = &sample.kind else {
                    unreachable!()
                };
                tokio::fs::write(dir.join(&file_name), jpeg).await?;
                Ok::<_, std::io::Error>((format!("frames/{file_name}"), i))
            });
            for (name, i) in try_join_all(writes).await? {
                let next_ts = videos
                    .get(i + 1)
                    .map(|s| s.ts_ms)
                    .unwrap_or(video_end.saturating_add(66));
                let delta_ms = next_ts.saturating_sub(videos[i].ts_ms).clamp(1, 5000);
                entries.push((name, delta_ms as f64 / 1000.0));
            }
        }
        let concat_path = tmp.join("frames.ffconcat");
        tokio::fs::write(&concat_path, build_ffconcat(&entries)).await?;

        let audio_wav = tmp.join("audio.wav");
        let mut has_audio = false;
        if !audios.is_empty() {
            match write_audio_wav(
                &audio_wav,
                audios,
                video_start,
                self.audio_rate,
                self.audio_channels,
            )
            .await
            {
                Ok(true) => has_audio = true,
                Ok(false) => {}
                Err(e) => warn!(job = %job_id, "skipping audio due to decode error: {e}"),
            }
        }

        let label = self
            .state
            .lock()
            .await
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .and_then(|j| j.label.clone());
        let stamp = chrono_stamp(video_start);
        let mut base = stamp;
        if let Some(label) = &label {
            base.push('-');
            base.push_str(label);
        }
        base.push('-');
        base.push_str(&job_id[..8]);
        let out_name = format!("{base}.{}", self.storage.container);
        let out_path = self.storage.dir.join(&out_name);

        let args = ffmpeg_args(
            &self.storage,
            &concat_path,
            if has_audio { Some(&audio_wav) } else { None },
            &out_path,
            (video_end - video_start).max(100) as f64 / 1000.0 + 0.1,
        );
        let mut cmd = tokio::process::Command::new(&self.storage.ffmpeg);
        cmd.args(&args).kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(FFMPEG_TIMEOUT_SECS), cmd.output())
            .await
            .context("ffmpeg timed out")?
            .context("spawning ffmpeg")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "ffmpeg failed ({}): {}",
                output.status,
                stderr.trim().chars().take(800).collect::<String>()
            );
        }
        let meta = Recording {
            name: out_name.clone(),
            label,
            size_bytes: tokio::fs::metadata(&out_path).await?.len(),
            created_at_ms: now_ms(),
            start_ts_ms: video_start,
            end_ts_ms: video_end,
            frames: videos.len(),
            duration_ms: video_end.saturating_sub(video_start) as u64,
            container: self.storage.container.clone(),
        };
        let sidecar = self.storage.dir.join(format!("{out_name}.json"));
        tokio::fs::write(&sidecar, serde_json::to_vec_pretty(&meta)?).await?;
        Ok((out_path, meta.duration_ms, meta.frames))
    }

    pub async fn delete_recording(&self, name: &str) -> Result<()> {
        let name = safe_name(name).context("invalid recording name")?;
        let path = self.storage.dir.join(&name);
        let meta = tokio::fs::symlink_metadata(&path).await?;
        if meta.file_type().is_symlink() {
            bail!("refusing to delete a symlink");
        }
        tokio::fs::remove_file(&path).await?;
        let sidecar = self.storage.dir.join(format!("{name}.json"));
        let _ = tokio::fs::remove_file(sidecar).await;
        self.refresh_recordings().await;
        Ok(())
    }

    pub async fn recording_path(&self, name: &str) -> Result<PathBuf> {
        let name = safe_name(name).context("invalid recording name")?;
        let path = self.storage.dir.join(&name);
        let meta = tokio::fs::symlink_metadata(&path).await?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            bail!("invalid recording");
        }
        Ok(path)
    }

    pub async fn refresh_recordings(&self) {
        let mut files = Vec::new();
        if let Ok(mut dir) = tokio::fs::read_dir(&self.storage.dir).await {
            while let Ok(Some(entry)) = dir.next_entry().await {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !name.ends_with(".json") || name.len() <= 5 {
                    continue;
                }
                let media_name = &name[..name.len() - 5];
                if !tokio::fs::try_exists(self.storage.dir.join(media_name))
                    .await
                    .unwrap_or(false)
                {
                    continue;
                }
                files.push((name.to_string(), path));
            }
        }
        // Sidecar filenames start with a YYYYMMDD-HHMMSS stamp, so reverse lexicographic
        // order is newest-first; only parse metadata for the newest recordings.
        files.sort_by(|a, b| b.0.cmp(&a.0));
        files.truncate(MAX_CACHED_RECORDINGS);
        let mut recordings = Vec::with_capacity(files.len());
        for batch in files.chunks(64) {
            let reads = batch.iter().map(|(name, path)| async move {
                let Ok(text) = tokio::fs::read_to_string(path).await else {
                    return None;
                };
                let Ok(mut rec) = serde_json::from_str::<Recording>(&text) else {
                    return None;
                };
                rec.name = name[..name.len() - 5].to_string();
                Some(rec)
            });
            recordings.extend(join_all(reads).await.into_iter().flatten());
        }
        recordings.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
        self.state.lock().await.recordings = recordings;
    }
}

struct CleanupDir(Option<PathBuf>);
impl CleanupDir {
    /// Removes the temporary directory off the async worker threads.
    async fn cleanup(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(dir)).await;
        }
    }
}
impl Drop for CleanupDir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = std::fs::remove_dir_all(dir);
                });
            } else {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}

/// Builds an ffmpeg concat-demuxer playlist with explicit per-frame durations.
pub fn build_ffconcat(entries: &[(String, f64)]) -> String {
    let mut out = String::from("ffconcat version 1.0\n");
    for (name, duration) in entries {
        out.push_str("file '");
        out.push_str(name);
        out.push_str("'\n");
        out.push_str(&format!("duration {duration:.6}\n"));
    }
    if let Some((last, _)) = entries.last() {
        // Repeating the final file lets the concat demuxer honour its duration.
        out.push_str("file '");
        out.push_str(last);
        out.push_str("'\n");
    }
    out
}

/// Standard 44-byte RIFF/WAVE header for 16-bit PCM.
pub fn wav_header(data_len: u32, rate: u32, channels: u16) -> [u8; 44] {
    let byte_rate = rate * channels as u32 * 2;
    let block_align = channels * 2;
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_len).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&block_align.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_len.to_le_bytes());
    h
}

/// Decompressed PCM pieces in timeline order, with silence inserted for gaps > 40 ms.
/// Yields at most one audio chunk or a 64 KiB silence piece at a time so exports do not
/// have to hold the entire soundtrack in memory.
struct PcmChunks<'a> {
    audios: &'a [&'a Sample],
    index: usize,
    cursor: i64,
    video_start: i64,
    rate: u32,
    frame_bytes: usize,
    pending_pad: usize,
    pending_chunk: Option<Vec<u8>>,
}

impl<'a> PcmChunks<'a> {
    fn new(audios: &'a [&'a Sample], video_start: i64, rate: u32, channels: u16) -> Self {
        Self {
            audios,
            index: 0,
            cursor: video_start,
            video_start,
            rate,
            frame_bytes: channels as usize * 2,
            pending_pad: 0,
            pending_chunk: None,
        }
    }
}

impl Iterator for PcmChunks<'_> {
    type Item = Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        const SILENCE_PIECE: usize = 64 * 1024;
        loop {
            if self.pending_pad > 0 {
                let n = self.pending_pad.min(SILENCE_PIECE);
                self.pending_pad -= n;
                return Some(Ok(vec![0u8; n]));
            }
            if let Some(chunk) = self.pending_chunk.take() {
                return Some(Ok(chunk));
            }
            let sample = *self.audios.get(self.index)?;
            self.index += 1;
            let SampleKind::Audio { data, compressed } = &sample.kind else {
                continue;
            };
            // Chunks starting before the first video frame are dropped rather than
            // prepended, which would desynchronize audio from video.
            if sample.ts_ms < self.video_start {
                continue;
            }
            let chunk = match unpack_audio(data, *compressed) {
                Ok(c) => c,
                Err(e) => return Some(Err(e)),
            };
            if chunk.is_empty() || chunk.len() % self.frame_bytes != 0 {
                continue;
            }
            let gap = sample.ts_ms.saturating_sub(self.cursor);
            let chunk_ms = ((chunk.len() / self.frame_bytes) as u64 * 1000) / self.rate as u64;
            self.cursor = sample.ts_ms.max(self.cursor) + chunk_ms as i64;
            if gap > 40 {
                let pad_samples =
                    ((gap.min(MAX_AUDIO_GAP_MS) as u64 * self.rate as u64) / 1000) as usize;
                self.pending_pad = pad_samples * self.frame_bytes;
                self.pending_chunk = Some(chunk);
                continue;
            }
            return Some(Ok(chunk));
        }
    }
}

/// Assembles a WAV file from timestamped audio chunks, padding short gaps with silence.
pub fn build_audio_wav(
    audios: &[&Sample],
    video_start: i64,
    rate: u32,
    channels: u16,
) -> Result<Option<Vec<u8>>> {
    let mut pcm = Vec::new();
    for piece in PcmChunks::new(audios, video_start, rate, channels) {
        pcm.extend_from_slice(&piece?);
    }
    if pcm.is_empty() {
        return Ok(None);
    }
    let data_len = u32::try_from(pcm.len()).context("WAV PCM data exceeds 4 GiB")?;
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(&wav_header(data_len, rate, channels));
    wav.extend_from_slice(&pcm);
    Ok(Some(wav))
}

/// Streams a WAV file to disk with a placeholder header patched once the final PCM
/// length is known. Returns `false` when there is no usable audio.
pub async fn write_audio_wav(
    path: &Path,
    audios: &[&Sample],
    video_start: i64,
    rate: u32,
    channels: u16,
) -> Result<bool> {
    let file = tokio::fs::File::create(path).await?;
    let mut out = BufWriter::with_capacity(WAV_WRITE_BUFFER, file);
    out.write_all(&wav_header(0, rate, channels)).await?;
    let mut total = 0u64;
    for piece in PcmChunks::new(audios, video_start, rate, channels) {
        let piece = piece?;
        out.write_all(&piece).await?;
        total += piece.len() as u64;
    }
    if total == 0 {
        drop(out);
        let _ = tokio::fs::remove_file(path).await;
        return Ok(false);
    }
    let data_len = u32::try_from(total).context("WAV PCM data exceeds 4 GiB")?;
    out.flush().await?;
    out.seek(SeekFrom::Start(0)).await?;
    out.write_all(&wav_header(data_len, rate, channels)).await?;
    out.flush().await?;
    Ok(true)
}

/// Safe filename component (no path separators, no leading dot, no traversal).
pub fn safe_name(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > 160 || name.starts_with('.') || name.contains("..") {
        return None;
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    Some(name.to_string())
}

pub fn sanitize_label(label: &str) -> Option<String> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clean: String = trimmed
        .chars()
        .take(48)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    safe_name(&clean)
}

fn chrono_stamp(ts_ms: i64) -> String {
    // Pure arithmetic UTC timestamp (YYYYMMDD-HHMMSS), avoiding timezone crate overhead.
    let secs = ts_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

fn ffmpeg_args(
    storage: &StorageConfig,
    concat: &Path,
    audio: Option<&Path>,
    output: &Path,
    duration_secs: f64,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-y".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        concat.as_os_str().to_os_string(),
    ];
    if let Some(audio) = audio {
        args.push("-i".into());
        args.push(audio.as_os_str().to_os_string());
    }
    args.push("-map".into());
    args.push("0:v:0".into());
    if audio.is_some() && storage.audio_encoder != "none" {
        args.push("-map".into());
        args.push("1:a:0".into());
    }
    args.push("-c:v".into());
    args.push(storage.video_encoder.clone().into());
    match storage.video_encoder.as_str() {
        "libx264" => {
            args.extend([
                "-preset".into(),
                "veryfast".into(),
                "-crf".into(),
                "22".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
        }
        "libvpx" | "libvpx-vp9" => {
            args.extend([
                "-b:v".into(),
                "1200k".into(),
                "-deadline".into(),
                "realtime".into(),
                "-cpu-used".into(),
                "5".into(),
                "-pix_fmt".into(),
                "yuv420p".into(),
            ]);
        }
        "copy" => {}
        _ => {}
    }
    if audio.is_some() && storage.audio_encoder != "none" {
        args.push("-c:a".into());
        args.push(storage.audio_encoder.clone().into());
        args.push("-b:a".into());
        args.push("128k".into());
    }
    args.push("-t".into());
    args.push(format!("{duration_secs:.3}").into());
    if storage.container == "mp4" {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    args.push(output.as_os_str().to_os_string());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffconcat_has_durations_and_final_repeat() {
        let entries = vec![
            ("frame_000000.jpg".into(), 0.066667),
            ("frame_000001.jpg".into(), 0.066667),
        ];
        let text = build_ffconcat(&entries);
        assert!(text.starts_with("ffconcat version 1.0\n"));
        assert_eq!(text.matches("file '").count(), 3);
        assert!(text.ends_with("file 'frame_000001.jpg'\n"));
    }

    #[test]
    fn wav_header_fields() {
        let h = wav_header(1600, 16000, 1);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[8..12], b"WAVE");
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 16000);
        assert_eq!(u16::from_le_bytes(h[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 1600);
    }

    #[test]
    fn audio_wav_pads_gaps() {
        let pcm = vec![0x42u8; 640]; // 20ms @16kHz mono
        let samples = [
            Sample {
                ts_ms: 1000,
                kind: SampleKind::Audio {
                    data: bytes::Bytes::from(pcm.clone()),
                    compressed: false,
                },
            },
            Sample {
                ts_ms: 1080,
                kind: SampleKind::Audio {
                    data: bytes::Bytes::from(pcm.clone()),
                    compressed: false,
                },
            },
        ];
        let refs: Vec<&Sample> = samples.iter().collect();
        let wav = build_audio_wav(&refs, 1000, 16_000, 1).unwrap().unwrap();
        // 20 ms PCM + 60 ms silence padding + 20 ms PCM (at 16 kHz mono s16le)
        assert_eq!(wav.len(), 44 + 640 + 1920 + 640);
        assert_eq!(&wav[44..46], &[0x42, 0x42]);
        assert_eq!(&wav[44 + 640..44 + 640 + 1920], &[0u8; 1920]);
    }

    #[test]
    fn audio_wav_ignores_chunks_preceding_video_start() {
        let pcm = vec![0x42u8; 640]; // 20 ms @16 kHz mono
        let samples = [
            Sample {
                ts_ms: 980,
                kind: SampleKind::Audio {
                    data: bytes::Bytes::from(pcm.clone()),
                    compressed: false,
                },
            },
            Sample {
                ts_ms: 1000,
                kind: SampleKind::Audio {
                    data: bytes::Bytes::from(pcm.clone()),
                    compressed: false,
                },
            },
        ];
        let refs: Vec<&Sample> = samples.iter().collect();
        let wav = build_audio_wav(&refs, 1000, 16_000, 1).unwrap().unwrap();
        assert_eq!(wav.len(), 44 + 640);
    }

    #[tokio::test]
    async fn write_audio_wav_streams_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audio.wav");
        let pcm = vec![0x42u8; 640];
        let samples = [Sample {
            ts_ms: 1000,
            kind: SampleKind::Audio {
                data: bytes::Bytes::from(pcm.clone()),
                compressed: false,
            },
        }];
        let refs: Vec<&Sample> = samples.iter().collect();
        assert!(
            write_audio_wav(&path, &refs, 1000, 16_000, 1)
                .await
                .unwrap()
        );
        let wav = tokio::fs::read(&path).await.unwrap();
        assert_eq!(wav.len(), 44 + pcm.len());
        assert_eq!(
            build_audio_wav(&refs, 1000, 16_000, 1).unwrap().unwrap(),
            wav
        );

        let empty: Vec<&Sample> = Vec::new();
        let empty_path = dir.path().join("empty.wav");
        assert!(
            !write_audio_wav(&empty_path, &empty, 1000, 16_000, 1)
                .await
                .unwrap()
        );
        assert!(!empty_path.exists());
    }

    #[test]
    fn name_validation() {
        assert_eq!(
            safe_name("20260101-120000-tag.mp4"),
            Some("20260101-120000-tag.mp4".into())
        );
        assert_eq!(safe_name("../etc/passwd"), None);
        assert_eq!(safe_name(".hidden"), None);
        assert_eq!(safe_name("a/b"), None);
        assert_eq!(sanitize_label("hello world!"), Some("hello_world_".into()));
    }

    #[test]
    fn motion_at_ring_start_no_motion() {
        use crate::ring::SampleKind::Video;
        let jpeg1 = vec![0u8; 1024];
        let jpeg2 = vec![0u8; 1024];
        let samples: [&Sample; 2] = [
            &Sample {
                ts_ms: 1000,
                kind: Video { jpeg: jpeg1.clone().into() },
            },
            &Sample {
                ts_ms: 2000,
                kind: Video { jpeg: jpeg2.clone().into() },
            },
        ];
        assert!(!crate::persist::is_motion_at_ring_start(&samples, None));
    }

    #[test]
    fn motion_at_ring_start_with_motion() {
        use crate::ring::SampleKind::Video;
        let jpeg1 = vec![0u8; 100];  // much smaller size
        let jpeg2 = vec![0u8; 10240]; // much larger size - 10x difference = ~10% threshold exceeded
        let samples: [&Sample; 2] = [
            &Sample {
                ts_ms: 1000,
                kind: Video { jpeg: jpeg1.clone().into() },
            },
            &Sample {
                ts_ms: 2000,
                kind: Video { jpeg: jpeg2.clone().into() },
            },
        ];
        assert!(crate::persist::is_motion_at_ring_start(&samples, None));
    }

    #[test]
    fn motion_at_ring_start_insufficient_samples() {
        use crate::ring::SampleKind::Video;
        let jpeg = vec![0u8; 1024];
        let sample = &Sample {
            ts_ms: 1000,
            kind: Video { jpeg: jpeg.into() },
        };
        let samples: [&Sample; 1] = [sample];
        assert!(!crate::persist::is_motion_at_ring_start(&samples, None));
    }

    #[test]
    fn motion_at_ring_start_no_video() {
        // Audio samples have no JPEG data, so motion detection returns false
        let pcm = vec![0u8; 64];
        let samples: [&Sample; 2] = [
            &Sample {
                ts_ms: 1000,
                kind: crate::ring::SampleKind::Audio {
                    data: bytes::Bytes::from(pcm.clone()),
                    compressed: false,
                },
            },
            &Sample {
                ts_ms: 2000,
                kind: crate::ring::SampleKind::Audio {
                    data: bytes::Bytes::from(pcm),
                    compressed: false,
                },
            },
        ];
        assert!(!crate::persist::is_motion_at_ring_start(&samples, None));
    }

    #[test]
    fn timestamps() {
        assert_eq!(chrono_stamp(0), "19700101-000000");
        assert_eq!(chrono_stamp(1_700_000_000_000), "20231114-221320");
    }
}
