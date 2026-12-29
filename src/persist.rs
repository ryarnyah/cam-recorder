//! On-demand persistence of ring-buffer contents into playable media files via ffmpeg.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::SeekFrom;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex, Semaphore};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::audio::unpack_audio;
use crate::config::StorageConfig;
use crate::ring::{RingBuffer, Sample, SampleKind};
use crate::v4l2::now_ms;

pub use crate::motion::{
    MotionDetector, MotionMaskPattern, generate_motion_mask, is_motion_at_ring_start,
    is_motion_at_ring_start_with_threshold, masked_frame_diff_pct, motion_at_ring_start,
};

const MAX_JOBS: usize = 20;
const MAX_STATUS_RECORDINGS: usize = 200;
const MAX_CACHED_RECORDINGS: usize = 1000;
const WAV_WRITE_BUFFER: usize = 256 * 1024;
/// Write buffer for the JPEG stream piped into ffmpeg's stdin.
const FRAME_PIPE_BUFFER: usize = 512 * 1024;
const FFMPEG_TIMEOUT_SECS: u64 = 600;
const MAX_AUDIO_GAP_MS: i64 = 2000;

/// Upper bound for recording retention (10 years); 0 disables expiration.
pub const MAX_RETENTION_SECS: u64 = 3650 * 86_400;

/// How often expired recordings are pruned in the background.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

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
    /// Frozen ring snapshots for motion exports, keyed by job id. Captured when the
    /// trigger fires so the ring can be cleared immediately without losing the footage.
    snapshots: HashMap<String, Vec<Sample>>,
}

pub struct PersistManager {
    ring: Arc<RingBuffer>,
    storage: StorageConfig,
    audio_rate: u32,
    audio_channels: u16,
    state: Mutex<PersistState>,
    semaphore: Arc<Semaphore>,
    retention_secs: AtomicU64,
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
        let retention_secs = storage.retention_secs.unwrap_or(0);
        let mgr = Arc::new(Self {
            ring,
            storage,
            audio_rate,
            audio_channels,
            state: Mutex::new(PersistState::default()),
            semaphore: Arc::new(Semaphore::new(1)),
            retention_secs: AtomicU64::new(retention_secs),
        });
        mgr.refresh_recordings().await;
        mgr.prune_expired().await;
        mgr.spawn_pruner();
        Ok(mgr)
    }

    pub fn retention_secs(&self) -> u64 {
        self.retention_secs.load(Ordering::Relaxed)
    }

    /// Updates the retention period and immediately prunes anything now expired.
    pub async fn update_retention(&self, secs: u64) -> Result<usize> {
        if secs > MAX_RETENTION_SECS {
            bail!("retention_secs must be 0..={MAX_RETENTION_SECS}");
        }
        self.retention_secs.store(secs, Ordering::Relaxed);
        Ok(self.prune_expired().await)
    }

    /// Spawns a periodic task that removes recordings older than `retention_secs`.
    fn spawn_pruner(self: &Arc<Self>) {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(PRUNE_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                mgr.prune_expired().await;
            }
        });
    }

    /// Deletes recordings whose `created_at_ms` is older than the configured retention.
    /// Returns the number of recordings removed.
    pub async fn prune_expired(&self) -> usize {
        let retention_secs = self.retention_secs();
        if retention_secs == 0 {
            return 0;
        }
        let retention_ms = (retention_secs as i64).saturating_mul(1000);
        let now = now_ms();
        let expired: Vec<String> = self
            .state
            .lock()
            .await
            .recordings
            .iter()
            .filter(|r| now.saturating_sub(r.created_at_ms) >= retention_ms)
            .map(|r| r.name.clone())
            .collect();
        let mut removed = 0;
        let mut gone: Vec<String> = Vec::new();
        for name in &expired {
            match self.remove_recording_files(name).await {
                Ok(true) => {
                    removed += 1;
                    gone.push(name.clone());
                    info!(recording = %name, "expired recording deleted");
                }
                // Already gone on disk: drop the stale index entry too.
                Ok(false) => gone.push(name.clone()),
                Err(e) => warn!(recording = %name, "failed to delete expired recording: {:#}", e),
            }
        }
        if !gone.is_empty() {
            let mut state = self.state.lock().await;
            for name in &gone {
                Self::index_remove(&mut state, name);
            }
        }
        removed
    }

    /// Removes every recording and sidecar from the storage directory (leaves `.tmp` intact).
    /// Returns the number of media files deleted.
    pub async fn delete_all_recordings(&self) -> Result<usize> {
        let mut entries = tokio::fs::read_dir(&self.storage.dir).await?;
        let mut deleted = 0usize;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if safe_name(name).is_none() {
                continue;
            }
            let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            tokio::fs::remove_file(&path).await?;
            if !name.ends_with(".json") {
                deleted += 1;
            }
        }
        // Everything on disk is gone: drop the whole index in place.
        self.state.lock().await.recordings.clear();
        Ok(deleted)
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

    async fn enqueue_job(&self, duration_secs: Option<u64>, label: Option<String>) -> Result<Job> {
        if let Some(secs) = duration_secs
            && !(1..=3600).contains(&secs)
        {
            bail!("duration_secs must be between 1 and 3600");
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
        Ok(job)
    }

    fn spawn_job(self: &Arc<Self>, job: &Job) {
        let mgr = Arc::clone(self);
        let job_id = job.id.clone();
        tokio::spawn(async move {
            if let Err(e) = mgr.run_job(&job_id).await {
                error!(job = %job_id, "persist job failed: {:#}", e);
            }
        });
    }

    /// Queues a persist job for the last `duration_secs` of the ring (or the whole ring).
    pub async fn request(
        self: &Arc<Self>,
        duration_secs: Option<u64>,
        label: Option<String>,
    ) -> Result<Job> {
        let job = self.enqueue_job(duration_secs, label).await?;
        self.spawn_job(&job);
        Ok(job)
    }

    /// Queues a persist job that saves the complete ring on a motion trigger, atomically
    /// draining the ring into a frozen snapshot so the same footage cannot trigger
    /// additional exports.
    pub async fn request_motion_export(self: &Arc<Self>) -> Result<Job> {
        let job = self.enqueue_job(None, Some("motion".into())).await?;
        let samples = self.ring.drain_all();
        if samples.is_empty() {
            self.update_job(&job.id, |j| {
                j.status = JobStatus::Failed;
                j.finished_at_ms = Some(now_ms());
                j.error = Some("ring buffer is empty".into());
            })
            .await;
            bail!("ring buffer is empty");
        }
        self.state
            .lock()
            .await
            .snapshots
            .insert(job.id.clone(), samples);
        self.spawn_job(&job);
        Ok(job)
    }

    /// Saves the complete ring at graceful shutdown, after any in-flight export finishes.
    pub async fn flush_on_shutdown(self: &Arc<Self>) -> Result<Option<Job>> {
        if self.ring.stats().video_frames == 0 {
            return Ok(None);
        }
        let job = self.enqueue_job(None, Some("shutdown".into())).await?;
        let job_id = job.id.clone();
        let mgr = Arc::clone(self);
        tokio::time::timeout(
            Duration::from_secs(FFMPEG_TIMEOUT_SECS + 30),
            mgr.run_job(&job_id),
        )
        .await
        .context("shutdown flush timed out")??;
        let (jobs, _) = self.status().await;
        Ok(jobs.into_iter().find(|j| j.id == job_id))
    }

    async fn run_job(self: &Arc<Self>, job_id: &str) -> Result<()> {
        let _permit = Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .context("acquiring persist semaphore")?;
        self.update_job(job_id, |j| j.status = JobStatus::Running)
            .await;

        let snapshot = self.state.lock().await.snapshots.remove(job_id);
        let result = match snapshot {
            Some(samples) => self.export_samples(job_id, &samples).await,
            None => self.export_ring(job_id, 0).await,
        };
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
                // `render` already indexed the new recording; no directory rescan needed.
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

    /// Exports the ring starting at `start_ts_ms` (0 or <= oldest exports the complete ring).
    pub async fn export_ring(
        &self,
        job_id: &str,
        start_ts_ms: i64,
    ) -> Result<(String, usize, u64, u64)> {
        let stats = self.ring.stats();
        let (Some(oldest), Some(newest)) = (stats.oldest_ts_ms, stats.newest_ts_ms) else {
            bail!("ring buffer is empty");
        };
        let since = start_ts_ms.max(oldest);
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
        self.export_samples(job_id, &samples).await
    }

    /// Renders a frozen ring snapshot (used by motion exports so clearing the live ring
    /// cannot affect the recording).
    async fn export_samples(
        &self,
        job_id: &str,
        samples: &[Sample],
    ) -> Result<(String, usize, u64, u64)> {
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

        let duration_secs = (video_end - video_start).max(100) as f64 / 1000.0 + 0.1;
        let frame_rate = average_frame_rate(videos);
        let mut burn = self.storage.burn_timestamp;
        loop {
            let args = ffmpeg_args(
                &self.storage,
                frame_rate,
                if has_audio { Some(&audio_wav) } else { None },
                &out_path,
                duration_secs,
                video_start,
                burn,
            );
            let (status, stderr) = run_ffmpeg_frames(&self.storage.ffmpeg, &args, videos).await?;
            if status.success() {
                break;
            }
            if burn {
                // No freetype/fontconfig/font on this system: better an unlabelled
                // recording than a failed export.
                warn!(
                    job = %job_id,
                    "timestamp overlay failed, retrying without it: {}",
                    stderr_excerpt(&stderr, 300)
                );
                burn = false;
                continue;
            }
            bail!("ffmpeg failed ({status}): {}", stderr_excerpt(&stderr, 800));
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
        // Index in place instead of rescanning the whole recordings directory.
        let (duration_ms, frames) = (meta.duration_ms, meta.frames);
        self.index_insert(meta).await;
        Ok((out_path, duration_ms, frames))
    }

    /// Adds one recording to the in-memory index (newest first), replacing any
    /// previous entry with the same name.
    async fn index_insert(&self, meta: Recording) {
        let mut state = self.state.lock().await;
        state.recordings.retain(|r| r.name != meta.name);
        state.recordings.push(meta);
        state
            .recordings
            .sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
        state.recordings.truncate(MAX_CACHED_RECORDINGS);
    }

    /// Drops one recording from the in-memory index without touching the disk.
    fn index_remove(state: &mut PersistState, name: &str) {
        state.recordings.retain(|r| r.name != name);
    }

    pub async fn delete_recording(&self, name: &str) -> Result<()> {
        if self.remove_recording_files(name).await? {
            let mut state = self.state.lock().await;
            Self::index_remove(&mut state, name);
        }
        Ok(())
    }

    /// Removes a single recording and its sidecar. Returns false if the file is already absent.
    async fn remove_recording_files(&self, name: &str) -> Result<bool> {
        let name = safe_name(name).context("invalid recording name")?;
        let path = self.storage.dir.join(&name);
        let Ok(meta) = tokio::fs::symlink_metadata(&path).await else {
            let _ = tokio::fs::remove_file(self.storage.dir.join(format!("{name}.json"))).await;
            return Ok(false);
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            bail!("refusing to delete a symlink or directory");
        }
        tokio::fs::remove_file(&path).await?;
        let sidecar = self.storage.dir.join(format!("{name}.json"));
        let _ = tokio::fs::remove_file(sidecar).await;
        Ok(true)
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

/// Builds the ffmpeg `drawtext` filter that stamps every frame with the wall-clock
/// time at which it was captured.
///
/// The concat playlist starts at pts 0, so the capture time of the first frame
/// (`start_ts_ms`) is passed as the `localtime` expansion offset; subsequent frames
/// advance with their pts, which mirrors the real inter-frame deltas of the playlist
/// (clamped to 5 s by the caller).
fn drawtext_filter(storage: &StorageConfig, start_ts_ms: i64) -> String {
    let offset = start_ts_ms.div_euclid(1000);
    let mut filter = format!(
        "drawtext=text='%{{pts\\:localtime\\:{offset}}}':\
         x=w-tw-10:y=h-th-10:fontsize=max(h/24\\,14):fontcolor=white:\
         box=1:boxcolor=black@0.55:boxborderw=5"
    );
    match &storage.timestamp_font {
        Some(font) => {
            // Single quotes make ':', ',' and whitespace literal inside the path.
            let escaped = font
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('\'', "\\'");
            filter.push_str(":fontfile='");
            filter.push_str(&escaped);
            filter.push('\'');
        }
        None => filter.push_str(":font=Sans"),
    }
    filter
}

fn ffmpeg_args(
    storage: &StorageConfig,
    frame_rate: f64,
    audio: Option<&Path>,
    output: &Path,
    duration_secs: f64,
    start_ts_ms: i64,
    burn_timestamp: bool,
) -> Vec<OsString> {
    // Input 0 is the JPEG stream written to ffmpeg's stdin: no temporary frame
    // files are ever created, so an export performs one sequential write instead
    // of hundreds of small file creates/reads on the storage device.
    let mut args: Vec<OsString> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-y".into(),
        "-f".into(),
        "image2pipe".into(),
        // Declared explicitly: image2pipe's own probe can report codec "none" for
        // valid streams, which aborts the export before a single frame is read.
        "-c:v".into(),
        "mjpeg".into(),
        "-framerate".into(),
        format!("{frame_rate:.3}").into(),
        "-i".into(),
        "pipe:0".into(),
    ];
    if let Some(audio) = audio {
        args.push("-i".into());
        args.push(audio.as_os_str().to_os_string());
    }
    if burn_timestamp {
        args.push("-vf".into());
        args.push(drawtext_filter(storage, start_ts_ms).into());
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
    if storage.faststart && storage.container == "mp4" {
        // Optional second pass: rewrites the output with the index up front so
        // browsers can stream it. Off by config when export IO matters more.
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    args.push(output.as_os_str().to_os_string());
    args
}

/// Frames-per-second for the piped input, derived from the capture timestamps so
/// the rendered timeline matches the ring's real timing. `image2pipe` assigns a
/// constant rate, so per-frame jitter is smoothed into the average (the same
/// clamping the old concat playlist applied per frame).
fn average_frame_rate(videos: &[&Sample]) -> f64 {
    if videos.len() < 2 {
        return 10.0;
    }
    let mut span_ms = 0u64;
    for pair in videos.windows(2) {
        span_ms += pair[1].ts_ms.saturating_sub(pair[0].ts_ms).clamp(1, 5_000) as u64;
    }
    ((videos.len() as f64 - 1.0) * 1_000.0 / span_ms.max(1) as f64).clamp(1.0, 1_000.0)
}

/// First `limit` characters of ffmpeg's stderr, trimmed.
fn stderr_excerpt(stderr: &[u8], limit: usize) -> String {
    String::from_utf8_lossy(stderr)
        .trim()
        .chars()
        .take(limit)
        .collect()
}

/// Runs ffmpeg with `args`, streaming the JPEG payloads of `videos` into its stdin.
/// Frames never touch the disk: one sequential pipe write replaces creating and
/// re-reading a file per frame. stderr is drained concurrently so a chatty ffmpeg
/// cannot stall on a full pipe while we feed it.
async fn run_ffmpeg_frames(
    ffmpeg: &Path,
    args: &[OsString],
    videos: &[&Sample],
) -> Result<(std::process::ExitStatus, Vec<u8>)> {
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.args(args)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::null());
    let mut child = cmd.spawn().context("spawning ffmpeg")?;
    let stdin = child.stdin.take().context("ffmpeg stdin unavailable")?;
    let mut stderr = child.stderr.take().context("ffmpeg stderr unavailable")?;
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        buf
    });

    let mut writer = BufWriter::with_capacity(FRAME_PIPE_BUFFER, stdin);
    let mut write_err = None;
    for sample in videos {
        let SampleKind::Video { jpeg } = &sample.kind else {
            continue;
        };
        if let Err(e) = writer.write_all(jpeg).await {
            write_err = Some(e);
            break;
        }
    }
    if write_err.is_none() {
        write_err = writer.flush().await.err();
    }
    drop(writer); // EOF lets ffmpeg finish the final frame

    if let Some(e) = write_err {
        // ffmpeg is gone (bad args, missing encoder, ...): collect its complaint
        // instead of blocking on a pipe nobody reads from.
        let _ = child.start_kill();
        let err = stderr_task.await.unwrap_or_default();
        bail!(
            "streaming frames to ffmpeg failed: {e}{}",
            stderr_excerpt(&err, 400)
        );
    }

    let status = tokio::time::timeout(Duration::from_secs(FFMPEG_TIMEOUT_SECS), child.wait())
        .await
        .context("ffmpeg timed out")?
        .context("waiting for ffmpeg")?;
    let err = stderr_task.await.unwrap_or_default();
    Ok((status, err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_args_pipes_frames_from_stdin() {
        let storage = StorageConfig::default();
        let args = ffmpeg_args(
            &storage,
            15.152,
            None,
            Path::new("/tmp/out.mp4"),
            30.1,
            1_700_000_000_000,
            false,
        );
        let as_str: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let value_after = |flag: &str| {
            let i = as_str
                .iter()
                .position(|a| a == flag)
                .unwrap_or_else(|| panic!("missing {flag} in {as_str:?}"));
            as_str[i + 1].clone()
        };
        assert_eq!(value_after("-f"), "image2pipe");
        assert_eq!(value_after("-i"), "pipe:0");
        assert_eq!(value_after("-framerate"), "15.152");
        // The input codec is declared (image2pipe's probe can report codec "none").
        assert_eq!(value_after("-c:v"), "mjpeg");
        // Frames arrive over stdin: no concat playlist.
        assert!(!as_str.iter().any(|a| a == "concat"), "{as_str:?}");
        // mp4 keeps the playback index up front by default (one extra pass).
        assert!(as_str.iter().any(|a| a == "+faststart"), "{as_str:?}");

        // ...and can be disabled to keep the export single-pass.
        let mut single_pass = storage;
        single_pass.faststart = false;
        let args = ffmpeg_args(
            &single_pass,
            15.0,
            None,
            Path::new("/tmp/out.mp4"),
            1.0,
            0,
            false,
        );
        assert!(!args.iter().any(|a| a == "+faststart"), "{args:?}");

        // -movflags is a mov muxer option: never pass it to another container.
        let mut mkv = single_pass;
        mkv.container = "mkv".into();
        let args = ffmpeg_args(&mkv, 15.0, None, Path::new("/tmp/out.mkv"), 1.0, 0, false);
        assert!(!args.iter().any(|a| a == "+faststart"), "{args:?}");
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

    #[tokio::test]
    async fn motion_export_saves_complete_ring() {
        if !std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let storage = StorageConfig {
            dir: dir.path().join("recordings"),
            container: "mp4".into(),
            video_encoder: "libx264".into(),
            audio_encoder: "none".into(),
            ffmpeg: "ffmpeg".into(),
            ..Default::default()
        };
        let ring = Arc::new(RingBuffer::new(30_000, 16 * 1024 * 1024, false));
        let start = now_ms();
        for i in 0i64..8 {
            let img =
                image::RgbImage::from_pixel(80, 60, image::Rgb([(40 + i * 8) as u8, 90, 180]));
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
                .encode_image(&img)
                .unwrap();
            ring.push(Sample {
                ts_ms: start + i * 100,
                kind: SampleKind::Video {
                    jpeg: bytes::Bytes::from(jpeg),
                },
            });
        }
        let stats = ring.stats();
        let mgr = PersistManager::new(ring.clone(), storage.clone(), 16_000, 1)
            .await
            .unwrap();
        let job = mgr.request_motion_export().await.unwrap();
        assert_eq!(job.requested_secs, None);
        assert_eq!(job.label.as_deref(), Some("motion"));

        let mut done = None;
        for _ in 0..120 {
            let (jobs, _) = mgr.status().await;
            if let Some(j) = jobs.iter().find(|j| j.id == job.id)
                && (j.status == JobStatus::Done || j.status == JobStatus::Failed)
            {
                done = Some(j.clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let done = done.expect("motion export job did not finish");
        assert_eq!(done.status, JobStatus::Done, "job failed: {:?}", done.error);
        assert_eq!(done.frames, stats.video_frames as usize);
        assert_eq!(done.duration_ms, stats.duration_ms);
        let meta: Recording = serde_json::from_slice(
            &tokio::fs::read(storage.dir.join(format!("{}.json", done.filename.unwrap())))
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(meta.start_ts_ms, stats.oldest_ts_ms.unwrap());
        assert_eq!(meta.end_ts_ms, stats.newest_ts_ms.unwrap());
        assert_eq!(
            ring.stats().video_frames,
            0,
            "ring must be cleared on motion export"
        );
        assert!(
            mgr.request_motion_export().await.is_err(),
            "empty ring must not queue a duplicate motion export"
        );
    }

    #[tokio::test]
    async fn sustained_movement_triggers_only_one_motion_export() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StorageConfig {
            dir: dir.path().join("recordings"),
            container: "mp4".into(),
            video_encoder: "libx264".into(),
            audio_encoder: "none".into(),
            ffmpeg: "ffmpeg".into(),
            ..Default::default()
        };
        let ring = Arc::new(RingBuffer::new(4_000, 16 * 1024 * 1024, false));
        let mgr = PersistManager::new(ring.clone(), storage, 16_000, 1)
            .await
            .unwrap();
        let cfg = crate::config::CaptureConfig {
            movement_detection: true,
            movement_threshold: 5,
            movement_window_secs: 5,
            movement_mask: crate::motion::MotionMaskPattern::Full,
            ..Default::default()
        };
        let mut detector = MotionDetector::new(&cfg);

        let encode = |rect: (u32, u32, u32, u32)| {
            let (x0, y0, x1, y1) = rect;
            let mut img = image::RgbImage::from_pixel(40, 30, image::Rgb([10, 10, 10]));
            for y in y0..y1 {
                for x in x0..x1 {
                    img.put_pixel(x, y, image::Rgb([240, 240, 240]));
                }
            }
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 95)
                .encode_image(&img)
                .unwrap();
            bytes::Bytes::from(jpeg)
        };
        let calm = encode((0, 0, 0, 0));
        let moving_a = encode((0, 0, 24, 20));
        let moving_b = encode((14, 8, 38, 28));

        let mut triggers = 0;
        for step in 0..220i64 {
            let ts = step * 66;
            let jpeg = if (30..100).contains(&step) {
                if step % 2 == 0 {
                    moving_a.clone()
                } else {
                    moving_b.clone()
                }
            } else {
                calm.clone()
            };
            ring.push(Sample {
                ts_ms: ts,
                kind: SampleKind::Video { jpeg },
            });
            if detector.check_ring_at(&ring, ts) {
                triggers += 1;
                mgr.request_motion_export().await.unwrap();
                detector.on_ring_cleared();
                assert_eq!(
                    ring.stats().video_frames,
                    0,
                    "ring must be empty right after a motion export"
                );
            }
        }
        assert_eq!(
            triggers, 1,
            "one sustained movement must produce one export"
        );
        let (jobs, _) = mgr.status().await;
        assert_eq!(jobs.len(), 1);

        // A new movement after the clear must still trigger a fresh export.
        let mut triggered_again = false;
        for step in 220..260i64 {
            let ts = step * 66;
            let jpeg = if step >= 240 {
                moving_a.clone()
            } else {
                calm.clone()
            };
            ring.push(Sample {
                ts_ms: ts,
                kind: SampleKind::Video { jpeg },
            });
            if detector.check_ring_at(&ring, ts) {
                triggered_again = true;
                mgr.request_motion_export().await.unwrap();
                detector.on_ring_cleared();
                break;
            }
        }
        assert!(
            triggered_again,
            "new movement after clear must trigger again"
        );
    }

    #[tokio::test]
    async fn flush_on_shutdown_saves_complete_ring() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StorageConfig {
            dir: dir.path().join("recordings"),
            container: "mp4".into(),
            video_encoder: "libx264".into(),
            audio_encoder: "none".into(),
            ffmpeg: "ffmpeg".into(),
            ..Default::default()
        };
        let ring = Arc::new(RingBuffer::new(30_000, 16 * 1024 * 1024, false));
        let mgr = PersistManager::new(ring.clone(), storage.clone(), 16_000, 1)
            .await
            .unwrap();
        assert!(mgr.flush_on_shutdown().await.unwrap().is_none());

        if !std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let start = now_ms();
        for i in 0i64..5 {
            let img =
                image::RgbImage::from_pixel(80, 60, image::Rgb([(40 + i * 8) as u8, 90, 180]));
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
                .encode_image(&img)
                .unwrap();
            ring.push(Sample {
                ts_ms: start + i * 100,
                kind: SampleKind::Video {
                    jpeg: bytes::Bytes::from(jpeg),
                },
            });
        }
        let stats = ring.stats();
        let job = mgr
            .flush_on_shutdown()
            .await
            .unwrap()
            .expect("shutdown flush job");
        assert_eq!(job.status, JobStatus::Done, "job failed: {:?}", job.error);
        assert_eq!(job.label.as_deref(), Some("shutdown"));
        assert_eq!(job.frames, stats.video_frames as usize);
        let (_, recordings) = mgr.status().await;
        assert_eq!(recordings.len(), 1);
        assert_eq!(recordings[0].start_ts_ms, stats.oldest_ts_ms.unwrap());
        assert_eq!(recordings[0].end_ts_ms, stats.newest_ts_ms.unwrap());
    }

    #[test]
    fn timestamps() {
        assert_eq!(chrono_stamp(0), "19700101-000000");
        assert_eq!(chrono_stamp(1_700_000_000_000), "20231114-221320");
    }

    fn ffmpeg_has_drawtext() -> bool {
        std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-filters"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(" drawtext"))
            .unwrap_or(false)
    }

    fn burn_filter(storage: &StorageConfig, start_ts_ms: i64) -> String {
        let args = ffmpeg_args(
            storage,
            15.0,
            None,
            Path::new("/tmp/out.mp4"),
            1.0,
            start_ts_ms,
            true,
        );
        let pos = args.iter().position(|a| a == "-vf").expect("no -vf arg");
        args[pos + 1].to_string_lossy().into_owned()
    }

    #[test]
    fn ffmpeg_args_burns_timestamp_overlay() {
        let storage = StorageConfig {
            burn_timestamp: true,
            ..Default::default()
        };
        let filter = burn_filter(&storage, 1_700_000_000_000);
        assert!(
            filter.starts_with("drawtext=text='%{pts\\:localtime\\:1700000000}'"),
            "{filter}"
        );
        assert!(filter.contains("font=Sans"), "{filter}");

        // Disabled: no filter is passed to ffmpeg at all.
        let args = ffmpeg_args(
            &storage,
            15.0,
            None,
            Path::new("/tmp/out.mp4"),
            1.0,
            0,
            false,
        );
        assert!(!args.iter().any(|a| a == "-vf"), "{args:?}");

        // A custom font path is single-quoted so ':' and ',' stay literal.
        let storage = StorageConfig {
            burn_timestamp: true,
            timestamp_font: Some("/opt/fonts/my font's.ttf".into()),
            ..Default::default()
        };
        let filter = burn_filter(&storage, 0);
        assert!(
            filter.ends_with(":fontfile='/opt/fonts/my font\\'s.ttf'"),
            "{filter}"
        );
    }

    #[tokio::test]
    async fn export_burns_timestamp_into_frames() {
        if !ffmpeg_has_drawtext() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let storage = StorageConfig {
            dir: dir.path().join("recordings"),
            container: "mp4".into(),
            video_encoder: "libx264".into(),
            audio_encoder: "none".into(),
            ffmpeg: "ffmpeg".into(),
            burn_timestamp: true,
            ..Default::default()
        };
        let ring = Arc::new(RingBuffer::new(30_000, 16 * 1024 * 1024, false));
        let start = now_ms();
        for i in 0i64..5 {
            // Flat background: only the burned-in overlay adds white pixels.
            let img = image::RgbImage::from_pixel(320, 240, image::Rgb([40, 90, 180]));
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
                .encode_image(&img)
                .unwrap();
            ring.push(Sample {
                ts_ms: start + i * 100,
                kind: SampleKind::Video {
                    jpeg: bytes::Bytes::from(jpeg),
                },
            });
        }
        let mgr = PersistManager::new(ring, storage.clone(), 16_000, 1)
            .await
            .unwrap();
        let job = mgr.request(None, Some("test".into())).await.unwrap();

        let mut done = None;
        for _ in 0..120 {
            let (jobs, _) = mgr.status().await;
            if let Some(j) = jobs.iter().find(|j| j.id == job.id)
                && (j.status == JobStatus::Done || j.status == JobStatus::Failed)
            {
                done = Some(j.clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let done = done.expect("export job did not finish");
        assert_eq!(done.status, JobStatus::Done, "job failed: {:?}", done.error);
        let mp4 = storage.dir.join(done.filename.unwrap());

        // Decode the first frame as raw RGB and look for white text pixels in the
        // bottom-right corner where the timestamp is drawn.
        let raw = dir.path().join("frame.rgb");
        let out = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&mp4)
            .args([
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-y",
            ])
            .arg(&raw)
            .output()
            .unwrap();
        assert!(out.status.success(), "frame extraction failed");
        let rgb = std::fs::read(&raw).unwrap();
        let (w, h) = (320usize, 240usize);
        assert_eq!(rgb.len(), w * h * 3);
        let mut white = 0usize;
        for y in h - 40..h {
            for x in w.saturating_sub(220)..w {
                let p = &rgb[(y * w + x) * 3..(y * w + x) * 3 + 3];
                if p[0] > 170 && p[1] > 170 && p[2] > 170 {
                    white += 1;
                }
            }
        }
        assert!(white > 10, "no burned-in timestamp pixels found ({white})");
    }

    fn write_fake_recording(dir: &Path, name: &str, created_at_ms: i64) {
        let meta = Recording {
            name: name.into(),
            label: None,
            size_bytes: 5,
            created_at_ms,
            start_ts_ms: created_at_ms - 1000,
            end_ts_ms: created_at_ms,
            frames: 1,
            duration_ms: 1000,
            container: "mp4".into(),
        };
        std::fs::write(dir.join(name), b"media").unwrap();
        std::fs::write(
            dir.join(format!("{name}.json")),
            serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn delete_all_removes_recordings_and_sidecars_but_keeps_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recordings");
        std::fs::create_dir_all(rec_dir.join(".tmp")).unwrap();
        std::fs::write(rec_dir.join(".tmp").join("in-progress"), b"tmp").unwrap();
        let now = now_ms();
        for i in 0..3 {
            write_fake_recording(&rec_dir, &format!("20260101-12000{i}-clip.mp4"), now);
        }
        let storage = StorageConfig {
            dir: rec_dir.clone(),
            ..Default::default()
        };
        let ring = Arc::new(RingBuffer::new(30_000, 1024 * 1024, false));
        let mgr = PersistManager::new(ring, storage, 16_000, 1).await.unwrap();
        assert_eq!(mgr.status().await.1.len(), 3);

        assert_eq!(mgr.delete_all_recordings().await.unwrap(), 3);
        assert_eq!(mgr.status().await.1.len(), 0);
        let remaining: Vec<_> = std::fs::read_dir(&rec_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0], ".tmp");
        assert!(rec_dir.join(".tmp").join("in-progress").exists());
    }

    #[tokio::test]
    async fn retention_prunes_expired_recordings_on_startup_and_when_updated() {
        let dir = tempfile::tempdir().unwrap();
        let rec_dir = dir.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let now = now_ms();
        write_fake_recording(&rec_dir, "20260101-000000-old.mp4", now - 120_000);
        write_fake_recording(&rec_dir, "20260101-000001-old.mp4", now - 90_000);
        write_fake_recording(&rec_dir, "20260101-000002-fresh.mp4", now);

        let storage = StorageConfig {
            dir: rec_dir.clone(),
            retention_secs: Some(60),
            ..Default::default()
        };
        let ring = Arc::new(RingBuffer::new(30_000, 1024 * 1024, false));
        let mgr = PersistManager::new(ring, storage, 16_000, 1).await.unwrap();
        assert_eq!(mgr.retention_secs(), 60);
        let (_, recordings) = mgr.status().await;
        assert_eq!(recordings.len(), 1);
        assert_eq!(recordings[0].name, "20260101-000002-fresh.mp4");
        assert!(!rec_dir.join("20260101-000000-old.mp4.json").exists());

        // Disabling retention keeps newly expired recordings.
        assert_eq!(mgr.update_retention(0).await.unwrap(), 0);
        write_fake_recording(&rec_dir, "20260101-000003-old.mp4", now - 300_000);
        mgr.refresh_recordings().await;
        assert_eq!(mgr.prune_expired().await, 0);
        assert_eq!(mgr.status().await.1.len(), 2);

        // Re-enabling retention deletes them immediately.
        assert_eq!(mgr.update_retention(30).await.unwrap(), 1);
        assert_eq!(mgr.status().await.1.len(), 1);
        assert!(mgr.update_retention(MAX_RETENTION_SECS + 1).await.is_err());
    }
}
