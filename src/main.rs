use cam_recorder::{audio, config, motion, persist, ring, v4l2, web};

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use tokio::sync::watch;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::{Config, PBKDF2_ITERATIONS};
use crate::persist::PersistManager;
use crate::ring::RingBuffer;
use crate::v4l2::CaptureCounters;
use crate::web::auth::Auth;

#[derive(Parser, Debug)]
#[command(
    name = "cam-recorder",
    version,
    about = "Linux V4L2 capture daemon with a compressed ring buffer and secured web UI"
)]
struct Cli {
    /// Path to config.toml (defaults to CAMREC_CONFIG or ./config.toml).
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Override web.bind (host:port).
    #[arg(long)]
    bind: Option<String>,
    /// Override capture.video_device.
    #[arg(long)]
    video_device: Option<PathBuf>,
    /// Override capture.audio_device (empty string disables audio).
    #[arg(long)]
    audio_device: Option<String>,
    /// Override ring.duration_secs.
    #[arg(long)]
    duration_secs: Option<u64>,
    /// Print a PBKDF2 password hash for web.password_hash and exit.
    #[arg(long = "hash-password", value_name = "PASSWORD")]
    hash_password: Option<String>,
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    if let Some(password) = &cli.hash_password {
        println!("{}", web::auth::hash_password(password, PBKDF2_ITERATIONS));
        return Ok(());
    }

    let mut cfg = Config::load(cli.config.as_deref())?;
    if let Some(bind) = cli.bind {
        cfg.web.bind = bind;
    }
    if let Some(device) = cli.video_device {
        cfg.capture.video_device = device;
    }
    if let Some(device) = cli.audio_device {
        cfg.capture.audio_device = if device.is_empty() {
            None
        } else {
            Some(device)
        };
    }
    if let Some(secs) = cli.duration_secs {
        cfg.ring.duration_secs = secs;
    }
    cfg.validate()?;

    #[allow(clippy::collapsible_if)]
    if cfg.web.password.is_some() {
        if let Ok(meta) = std::fs::metadata(Config::resolve_path(cli.config.as_deref()))
            && meta.permissions().mode() & 0o077 != 0
        {
            warn!(
                "config file is group/world-readable while containing a plaintext password; chmod 600 it"
            );
        }
    }
    if !cfg.web.tls_cert.exists() || !cfg.web.tls_key.exists() {
        bail!(
            "TLS certificate/key missing ({} / {}). Generate them with scripts/generate-cert.sh or point config to your PEM files.",
            cfg.web.tls_cert.display(),
            cfg.web.tls_key.display()
        );
    }

let auth = Arc::new(Auth::new(&cfg.web)?);
    let tls_config = web::load_tls_config(&cfg.web.tls_cert, &cfg.web.tls_key)?;
    let zstd_audio = cfg.ring.audio_compression == "zstd";
    let ring = Arc::new(RingBuffer::new(
        cfg.ring_duration_ms(),
        cfg.ring.max_bytes,
        zstd_audio,
    ));
    let (live_tx, _) = watch::channel(None);
    let counters = Arc::new(CaptureCounters::default());
    let audio_errors = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));

    let video_info = v4l2::start(
        &cfg.capture,
        cfg.ring.jpeg_quality,
        ring.clone(),
        live_tx.clone(),
        counters.clone(),
        stop.clone(),
    )?;
    info!(
        "video capture active: {} ({} {}x{}, {})",
        video_info.device,
        video_info.fourcc,
        video_info.width,
        video_info.height,
        video_info.jpeg_source
    );

    let audio_info = match audio::start(
        &cfg.capture,
        ring.clone(),
        stop.clone(),
        audio_errors.clone(),
        zstd_audio,
        cfg.ring.zstd_level,
    ) {
        Ok(info) => info,
        Err(e) => {
            warn!("audio capture unavailable, continuing video-only: {:#}", e);
            None
        }
    };

    // Use the ALSA-negotiated rate/channels so exported WAV audio matches captured PCM.
    let (audio_rate, audio_channels) = audio_info
        .as_ref()
        .map(|i| (i.rate, i.channels))
        .unwrap_or((cfg.capture.audio_rate, cfg.capture.audio_channels));
    let persist = PersistManager::new(
        ring.clone(),
        cfg.storage.clone(),
        audio_rate,
        audio_channels,
    )
    .await?;

    // Watches the oldest frames of the ring (not the newest) so a trigger means the ring
    // already holds the motion plus the following `ring.duration_secs` of footage.
    // Runs on a dedicated OS thread: JPEG decoding and pixel comparison are CPU-bound and
    // must never block a Tokio worker serving the HTTPS UI.
    if cfg.capture.movement_detection {
        let mut detector = motion::MotionDetector::new(&cfg.capture);
        info!(
            threshold = cfg.capture.movement_threshold,
            tolerance = cfg.capture.movement_pixel_tolerance,
            window_secs = cfg.capture.movement_window_secs,
            mask = ?cfg.capture.movement_mask,
            "motion detection active at ring start"
        );
        let motion_ring = ring.clone();
        let motion_persist = persist.clone();
        let motion_stop = stop.clone();
        let runtime = tokio::runtime::Handle::current();
        std::thread::Builder::new()
            .name("motion-detector".into())
            .spawn(move || {
                loop {
                    if motion_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if detector.check_ring(&motion_ring) {
                        match runtime.block_on(motion_persist.request_motion_export()) {
                            Ok(job) => {
                                detector.on_ring_cleared();
                                info!(
                                    job = %job.id,
                                    "motion at ring start: saving complete ring and clearing it"
                                );
                            }
                            Err(e) => warn!("motion-triggered export failed: {:#}", e),
                        }
                    }
                    std::thread::sleep(Duration::from_millis(motion::MONITOR_INTERVAL_MS));
                }
            })?;
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("installing SIGTERM handler");
        tokio::select! {
            _ = sigterm.recv() => info!("received SIGTERM"),
            _ = tokio::signal::ctrl_c() => info!("received SIGINT"),
        }
        let _ = shutdown_tx.send(true);
    });

    let state = Arc::new(web::AppState {
        config: Arc::new(cfg),
        ring,
        live_tx,
        persist,
        auth,
        video_info,
        audio_info,
        capture_counters: counters,
        audio_errors,
        started_at_ms: v4l2::now_ms(),
    });

    let result = web::serve_tls(Arc::clone(&state), tls_config, shutdown_rx).await;
    stop.store(true, Ordering::Relaxed);
    match state.persist.flush_on_shutdown().await {
        Ok(Some(job)) if job.status == persist::JobStatus::Done => {
            info!(job = %job.id, "final ring flush completed");
        }
        Ok(Some(job)) => {
            warn!(job = %job.id, error = ?job.error, "final ring flush did not complete");
        }
        Ok(None) => info!("no frames in ring to flush on shutdown"),
        Err(e) => warn!("final ring flush failed: {:#}", e),
    }
    result.context("HTTPS server")
}
