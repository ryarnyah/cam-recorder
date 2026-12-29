//! Temporary micro-benchmark for the motion-detection hot path (not shipped).
//! Run: cargo run --release --example bench_motion

use std::time::Instant;

use bytes::Bytes;
use cam_recorder::config::CaptureConfig;
use cam_recorder::motion::{
    MotionDetector, MotionMaskPattern, motion_at_ring_start_with_tolerance,
};
use cam_recorder::ring::{RingBuffer, Sample, SampleKind};

const W: u32 = 640;
const H: u32 = 480;
const FRAME_MS: i64 = 66;

/// A plausible static scene: smooth gradient plus a fixed texture, with per-frame
/// sensor noise below the pixel tolerance (so a calm scene stays calm).
fn scene_frame(frame: u64) -> Bytes {
    let mut raw = vec![0u8; (W * H * 3) as usize];
    let mut state = 0x2545F4914F6CDD1Du64 ^ frame;
    for y in 0..H {
        for x in 0..W {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let noise = ((state >> 56) as i16 % 9) as i8 as i16; // ±4
            let base = 60 + ((x * 3 / 8) % 120) as i16 + ((y / 4) % 60) as i16;
            let tex = if (x / 16 + y / 16) % 3 == 0 { 25 } else { 0 };
            let v = (base + tex + noise).clamp(0, 255) as u8;
            let i = ((y * W + x) * 3) as usize;
            raw[i] = v;
            raw[i + 1] = v;
            raw[i + 2] = v;
        }
    }
    let img = image::RgbImage::from_raw(W, H, raw).unwrap();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 75)
        .encode_image(&img)
        .unwrap();
    Bytes::from(out)
}

fn sample(ts_ms: i64, jpeg: Bytes) -> Sample {
    Sample {
        ts_ms,
        kind: SampleKind::Video { jpeg },
    }
}

fn main() {
    let calm = scene_frame(0);
    println!("frame size: {} bytes", calm.len());

    // 1. Raw JPEG decode at full resolution (image crate / zune-jpeg).
    let iters = 100u32;
    let t = Instant::now();
    for _ in 0..iters {
        let img = image::load_from_memory(&calm).unwrap().into_rgb8();
        std::hint::black_box(img);
    }
    let per = t.elapsed() / iters;
    println!(
        "decode 640x480 JPEG -> RGB8: {per:?} ({:.0} fps)",
        1e9 / per.as_nanos() as f64
    );

    // 2. Two-frame diff through the public helper (2 full decodes + 2 passes).
    let moved = scene_frame(1);
    let t = Instant::now();
    let n = 50u32;
    for _ in 0..n {
        std::hint::black_box(motion_at_ring_start_with_tolerance(
            &[&sample(0, calm.clone()), &sample(FRAME_MS, moved.clone())],
            None,
            MotionMaskPattern::Full,
            10,
            5_000,
            20,
        ));
    }
    let per_pair = t.elapsed() / n;
    println!(
        "2-frame window (decode x2 + diff): {per_pair:?} => {:.2?} per decode+diff",
        per_pair / 2
    );

    // 2b. Raw masked-diff cost at thumbnail and full resolution (no decode).
    for (label, w, h) in [
        ("thumb 107x80", 107u32, 80u32),
        ("full 640x480", 640u32, 480u32),
    ] {
        let a = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([((x * 7 + y * 3) % 251) as u8, 90, 180])
        });
        let b = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([((x * 7 + y * 3 + 3) % 251) as u8, 95, 175])
        });
        let n = 2_000u32;
        let mask = cam_recorder::motion::generate_motion_mask(MotionMaskPattern::Full, w, h);
        let t = Instant::now();
        for _ in 0..n {
            std::hint::black_box(cam_recorder::motion::masked_rgb_diff_pct(
                &a,
                &b,
                Some(&mask),
                MotionMaskPattern::Full,
                20,
            ));
        }
        let per = t.elapsed() / n;
        println!("masked_rgb_diff_pct {label}: {per:?} / call");
    }

    // 3. Cold full-window scan: 75 distinct calm frames, no cache, no early exit.
    let samples: Vec<Sample> = (0..75i64)
        .map(|s| sample(s * FRAME_MS, scene_frame(s as u64)))
        .collect();
    let refs: Vec<&Sample> = samples.iter().collect();
    let t = Instant::now();
    let n = 10u32;
    for _ in 0..n {
        std::hint::black_box(motion_at_ring_start_with_tolerance(
            &refs,
            None,
            MotionMaskPattern::Full,
            10,
            5_000,
            20,
        ));
    }
    println!("cold 75-frame window scan: {:?}", t.elapsed() / n);

    // 4. Steady state: 15 fps, detector polled every 200 ms (3 fresh frames/tick),
    //    window identity changes every tick so the whole window is re-scanned.
    let cfg = CaptureConfig {
        movement_detection: true,
        movement_threshold: 10,
        movement_window_secs: 5,
        movement_mask: MotionMaskPattern::Full,
        ..Default::default()
    };
    let ring = RingBuffer::new(30_000, 128 * 1024 * 1024, false);
    let mut detector = MotionDetector::new(&cfg);
    // Pre-generate frames so encoding does not pollute the timed region.
    let frames: Vec<Bytes> = (0..400 + 3 * 400u64).map(scene_frame).collect();
    let mut step = 0i64;
    while step < 400 {
        for k in 0..3 {
            ring.push(sample(
                (step + k) * FRAME_MS,
                frames[(step + k) as usize].clone(),
            ));
        }
        step += 3;
        detector.check_ring_at(&ring, step * FRAME_MS);
    }
    let ticks = 300u32;
    let t = Instant::now();
    for _ in 0..ticks {
        for k in 0..3 {
            ring.push(sample(
                (step + k) * FRAME_MS,
                frames[(step + k) as usize].clone(),
            ));
        }
        step += 3;
        detector.check_ring_at(&ring, step * FRAME_MS);
    }
    let per_tick = t.elapsed() / ticks;
    // 3 frames per tick, 5 ticks/s => 15 frames/s
    let cpu_pct = per_tick.as_secs_f64() * 5.0 * 100.0;
    println!("detector tick (3 new frames + full window re-scan): {per_tick:?}");
    println!(
        "  => {:.1}% of one core at 15 fps (x86 dev box; ~{}% on a Pi 3 at ~6x slower)",
        cpu_pct,
        (cpu_pct * 6.0) as u32
    );
}
