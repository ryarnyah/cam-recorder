//! Export throughput benchmark: renders a full ring through the persist pipeline and
//! reports wall-clock time. Pair it with `strace -f -e trace=openat` to count how many
//! temporary frame files the export touches.
//!
//! ```sh
//! cargo run --release --example bench_export
//! strace -f -e trace=openat -o /tmp/export.strace ./target/release/examples/bench_export
//! grep -c '\.jpg' /tmp/export.strace
//! ```

use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use cam_recorder::audio;
use cam_recorder::config::StorageConfig;
use cam_recorder::persist::{JobStatus, PersistManager};
use cam_recorder::ring::{RingBuffer, Sample, SampleKind};
use cam_recorder::v4l2::now_ms;
use tempfile::TempDir;

const FRAMES: usize = 450; // 30 s @ 15 fps
const WIDTH: u32 = 640;
const HEIGHT: u32 = 480;

/// A JPEG whose content shifts every frame so the video encoder cannot trivially skip it.
fn make_frame(i: usize) -> Bytes {
    let shift = (i % 64) as u8;
    let img = image::RgbImage::from_fn(WIDTH, HEIGHT, |x, y| {
        image::Rgb([((x / 8 + y / 8 + shift as u32) % 256) as u8, 90, 180])
    });
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 75)
        .encode_image(&img)
        .unwrap();
    Bytes::from(out)
}

#[tokio::main]
async fn main() {
    let frames: Vec<Bytes> = (0..FRAMES).map(make_frame).collect();
    let avg = frames.iter().map(|f| f.len()).sum::<usize>() / frames.len();
    println!("frames: {FRAMES} x {WIDTH}x{HEIGHT}, avg {avg} bytes");

    let dir = TempDir::new().unwrap();
    let ring = Arc::new(RingBuffer::new(30_000, 64 * 1024 * 1024, false));
    let start = now_ms();
    for (i, jpeg) in frames.iter().enumerate() {
        let ts = start + (i as i64) * 66;
        ring.push(Sample {
            ts_ms: ts,
            kind: SampleKind::Video { jpeg: jpeg.clone() },
        });
        // 40 ms of 16 kHz mono audio between frames.
        let pcm = vec![0x30u8; 640];
        ring.push(Sample {
            ts_ms: ts,
            kind: SampleKind::Audio {
                data: Bytes::from(audio::pack_audio(&pcm, 3).unwrap()),
                compressed: true,
            },
        });
    }

    let storage = StorageConfig {
        dir: dir.path().join("recordings"),
        container: "mp4".into(),
        video_encoder: "libx264".into(),
        audio_encoder: "aac".into(),
        ffmpeg: "ffmpeg".into(),
        ..Default::default()
    };
    let mgr = PersistManager::new(ring, storage, 16_000, 1).await.unwrap();

    let t = Instant::now();
    let job = mgr.request(None, Some("bench".into())).await.unwrap();
    let (job, recordings) = loop {
        let (jobs, recordings) = mgr.status().await;
        if let Some(j) = jobs.iter().find(|j| j.id == job.id)
            && matches!(j.status, JobStatus::Done | JobStatus::Failed)
        {
            break (j.clone(), recordings);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let elapsed = t.elapsed();

    match job.status {
        JobStatus::Done => println!(
            "exported {} frames in {elapsed:?} ({:.1} ms/frame)",
            job.frames,
            elapsed.as_secs_f64() * 1000.0 / job.frames.max(1) as f64
        ),
        other => {
            eprintln!("export failed: {other:?} {:?}", job.error);
            std::process::exit(1);
        }
    }
    for r in &recordings {
        println!(
            "  {} ({} bytes, {} frames, {} ms)",
            r.name, r.size_bytes, r.frames, r.duration_ms
        );
    }
}
