//! On-demand persistence of ring-buffer contents into playable media files via ffmpeg.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Semaphore};
use tracing::{error, warn};
use uuid::Uuid;

use crate::audio::unpack_audio;
use crate::config::StorageConfig;
use crate::ring::{RingBuffer, Sample, SampleKind};
use crate::v4l2::now_ms;

const MAX_JOBS: usize = 20;
const FFMPEG_TIMEOUT_SECS: u64 = 600;
const MAX_AUDIO_GAP_MS: i64 = 2000;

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
        (state.jobs.clone(), state.recordings.clone())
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

        let result = self.export_ring(job_id).await;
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

    async fn export_ring(&self, job_id: &str) -> Result<(String, usize, u64, u64)> {
        let stats = self.ring.stats();
        let (Some(oldest), Some(newest)) = (stats.oldest_ts_ms, stats.newest_ts_ms) else {
            bail!("ring buffer is empty");
        };
        let requested_ms = self
            .state
            .lock()
            .await
            .jobs
            .iter()
            .find(|j| j.id == job_id)
            .and_then(|j| j.requested_secs.map(|s| s * 1000));
        let since = match requested_ms {
            Some(ms) => newest.saturating_sub(ms as i64).max(oldest),
            None => oldest,
        };
        let samples = self.ring.snapshot_since(since);
        let videos: Vec<&Sample> = samples
            .iter()
            .filter(|s| matches!(s.kind, SampleKind::Video { .. }))
            .collect();
        let audios: Vec<&Sample> = samples
            .iter()
            .filter(|s| matches!(s.kind, SampleKind::Audio { .. }))
            .collect();
        if videos.is_empty() {
            bail!("no video frames in the requested time window");
        }
        let video_start = videos[0].ts_ms;
        let video_end = videos[videos.len() - 1].ts_ms;

        let tmp = self.storage.dir.join(".tmp").join(job_id);
        tokio::fs::create_dir_all(&tmp).await?;
        let cleanup = CleanupDir(tmp.clone());
        let result = self
            .render(&tmp, &videos, &audios, video_start, video_end, job_id)
            .await;
        let (out_file, duration_ms, frames) = match result {
            Ok(v) => v,
            Err(e) => {
                drop(cleanup);
                return Err(e);
            }
        };
        let size_bytes = tokio::fs::metadata(&out_file).await?.len();
        drop(cleanup);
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
        for (i, sample) in videos.iter().enumerate() {
            // Paths in an ffconcat v1 playlist are relative to the playlist's directory.
            let file_name = format!("frame_{i:06}.jpg");
            let name = format!("frames/{file_name}");
            let SampleKind::Video { jpeg } = &sample.kind else {
                unreachable!()
            };
            tokio::fs::write(frames_dir.join(&file_name), jpeg).await?;
            let next_ts = videos
                .get(i + 1)
                .map(|s| s.ts_ms)
                .unwrap_or(video_end.saturating_add(66));
            let delta_ms = next_ts.saturating_sub(sample.ts_ms).clamp(1, 5000);
            entries.push((name, delta_ms as f64 / 1000.0));
        }
        let concat_path = tmp.join("frames.ffconcat");
        tokio::fs::write(&concat_path, build_ffconcat(&entries)).await?;

        let audio_wav = tmp.join("audio.wav");
        let mut has_audio = false;
        if !audios.is_empty() {
            match build_audio_wav(audios, video_start, self.audio_rate, self.audio_channels) {
                Ok(Some(wav)) => {
                    tokio::fs::write(&audio_wav, wav).await?;
                    has_audio = true;
                }
                Ok(None) => {}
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
        let mut recordings = Vec::new();
        if let Ok(mut dir) = tokio::fs::read_dir(&self.storage.dir).await {
            while let Ok(Some(entry)) = dir.next_entry().await {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let name = match path.file_name().and_then(|n| n.to_str()) {
                    Some(n) => n,
                    None => continue,
                };
                if !name.ends_with(".json") {
                    continue;
                }
                let media_name = &name[..name.len() - 5];
                if !tokio::fs::try_exists(self.storage.dir.join(media_name))
                    .await
                    .unwrap_or(false)
                {
                    continue;
                }
                if let Ok(text) = tokio::fs::read_to_string(&path).await {
                    if let Ok(mut rec) = serde_json::from_str::<Recording>(&text) {
                        rec.name = media_name.to_string();
                        recordings.push(rec);
                    }
                }
            }
        }
        recordings.sort_by_key(|a| std::cmp::Reverse(a.created_at_ms));
        self.state.lock().await.recordings = recordings;
    }
}

struct CleanupDir(PathBuf);
impl Drop for CleanupDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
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

/// Assembles a WAV file from timestamped audio chunks, padding short gaps with silence.
pub fn build_audio_wav(
    audios: &[&Sample],
    video_start: i64,
    rate: u32,
    channels: u16,
) -> Result<Option<Vec<u8>>> {
    let frame_bytes = channels as usize * 2;
    let mut pcm = Vec::new();
    let mut cursor = video_start;
    for sample in audios {
        let SampleKind::Audio { data, compressed } = &sample.kind else {
            continue;
        };
        let chunk = unpack_audio(data, *compressed)?;
        if chunk.len() % frame_bytes != 0 {
            continue;
        }
        let gap = sample.ts_ms.saturating_sub(cursor);
        if gap > 40 {
            let pad_samples = ((gap.min(MAX_AUDIO_GAP_MS) as u64 * rate as u64) / 1000) as usize;
            pcm.resize(pcm.len() + pad_samples * frame_bytes, 0);
        }
        pcm.extend_from_slice(&chunk);
        let chunk_ms = ((chunk.len() / frame_bytes) as u64 * 1000) / rate as u64;
        cursor = sample.ts_ms.max(cursor) + chunk_ms as i64;
    }
    if pcm.is_empty() {
        return Ok(None);
    }
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(&wav_header(pcm.len() as u32, rate, channels));
    wav.extend_from_slice(&pcm);
    Ok(Some(wav))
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
    fn timestamps() {
        assert_eq!(chrono_stamp(0), "19700101-000000");
        assert_eq!(chrono_stamp(1_700_000_000_000), "20231114-221320");
    }
}
