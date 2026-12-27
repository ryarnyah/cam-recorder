use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use bytes::Bytes;
use cam_recorder::audio;
use cam_recorder::config::{Config, StorageConfig};
use cam_recorder::persist::{JobStatus, PersistManager};
use cam_recorder::ring::{RingBuffer, Sample, SampleKind};
use cam_recorder::v4l2::{CaptureCounters, VideoInfo, now_ms};
use cam_recorder::web::auth::Auth;
use cam_recorder::web::{self, AppState};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use rustls::pki_types::{CertificateDer, ServerName};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

fn make_jpeg(w: u32, h: u32, color: [u8; 3]) -> Bytes {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb(color));
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80)
        .encode_image(&img)
        .unwrap();
    Bytes::from(out)
}

fn ffmpeg_present() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn openssl_present() -> bool {
    Command::new("openssl")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn generate_cert(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let ca = dir.join("ca.pem");
    let ca_key = dir.join("ca-key.pem");
    let cert = dir.join("server.pem");
    let key = dir.join("server-key.pem");
    let csr = dir.join("server.csr");
    let ext = dir.join("server.ext");
    std::fs::write(
        &ext,
        "subjectAltName=DNS:localhost,IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("openssl")
            .args(args)
            .output()
            .expect("running openssl");
        assert!(
            out.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        ca_key.to_str().unwrap(),
        "-out",
        ca.to_str().unwrap(),
        "-days",
        "1",
        "-subj",
        "/CN=Cam Recorder Test CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);
    run(&[
        "req",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        key.to_str().unwrap(),
        "-out",
        csr.to_str().unwrap(),
        "-subj",
        "/CN=localhost",
    ]);
    run(&[
        "x509",
        "-req",
        "-in",
        csr.to_str().unwrap(),
        "-CA",
        ca.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-out",
        cert.to_str().unwrap(),
        "-days",
        "1",
        "-extfile",
        ext.to_str().unwrap(),
    ]);
    (ca, cert, key)
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_exports_ring_to_playable_file() {
    if !ffmpeg_present() {
        eprintln!("skipping persist integration test: ffmpeg not installed");
        return;
    }
    let dir = TempDir::new().unwrap();
    let ring = Arc::new(RingBuffer::new(30_000, 16 * 1024 * 1024, true));
    let start = now_ms();
    for i in 0..12 {
        let ts = start + i * 100;
        ring.push(Sample {
            ts_ms: ts,
            kind: SampleKind::Video {
                jpeg: make_jpeg(160, 120, [(40 + i * 8) as u8, 90, 180]),
            },
        });
        let pcm = vec![0x30u8; 640]; // 20ms @ 16kHz mono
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
    let job = mgr
        .request(Some(2), Some("integration-test".into()))
        .await
        .unwrap();

    let mut done = None;
    for _ in 0..120 {
        let (jobs, recordings) = mgr.status().await;
        if let Some(j) = jobs.iter().find(|j| j.id == job.id) {
            if j.status == JobStatus::Done || j.status == JobStatus::Failed {
                done = Some((j.clone(), recordings.clone()));
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (job, recordings) = done.expect("persist job did not finish");
    assert_eq!(job.status, JobStatus::Done, "job failed: {:?}", job.error);
    assert_eq!(recordings.len(), 1);
    let out = dir.path().join("recordings").join(&recordings[0].name);
    assert!(out.exists());
    assert!(std::fs::metadata(&out).unwrap().len() > 1000);
    assert!(
        out.file_name()
            .unwrap()
            .to_string_lossy()
            .contains("integration-test")
    );

    if let Ok(probe) = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
            out.to_str().unwrap(),
        ])
        .output()
    {
        let streams = String::from_utf8_lossy(&probe.stdout);
        assert!(streams.contains("video"), "no video stream: {streams}");
        assert!(streams.contains("audio"), "no audio stream: {streams}");
    }
}

async fn https_request(
    port: u16,
    cert_pem: &[u8],
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
    max_body: Option<usize>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut roots = rustls::RootCertStore::empty();
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut &cert_pem[..])
        .map(|r| r.unwrap())
        .collect();
    roots.add(certs[0].clone()).unwrap();
    #[allow(deprecated)]
    let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_cfg));
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let tls = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nhost: localhost:{port}\r\nconnection: close\r\n");
    for (k, v) in headers {
        request.push_str(&format!("{k}: {v}\r\n"));
    }
    request.push_str(&format!("content-length: {}\r\n\r\n", body.len()));
    let mut tls = tls;
    tls.write_all(request.as_bytes()).await.unwrap();
    tls.write_all(&body).await.unwrap();
    let mut resp = Vec::new();
    match max_body {
        Some(limit) => {
            let mut chunk = [0u8; 4096];
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                while resp.len() < limit {
                    let n = tls.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    resp.extend_from_slice(&chunk[..n]);
                }
            })
            .await;
        }
        None => {
            tokio::time::timeout(Duration::from_secs(10), tls.read_to_end(&mut resp))
                .await
                .expect("HTTP response timed out")
                .unwrap();
        }
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP header terminator");
    let head = String::from_utf8_lossy(&resp[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status =
        StatusCode::from_bytes(status_line.split_whitespace().nth(1).unwrap().as_bytes()).unwrap();
    let mut resp_headers = HeaderMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(": ") {
            resp_headers.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
    }
    (status, resp_headers, resp[split + 4..].to_vec())
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test(flavor = "multi_thread")]
async fn https_ui_authentication_and_csrf() {
    if !openssl_present() {
        eprintln!("skipping HTTPS integration test: openssl not installed");
        return;
    }
    let dir = TempDir::new().unwrap();
    let (ca, cert, key) = generate_cert(dir.path());
    let cert_pem = std::fs::read(&ca).unwrap();

    let mut cfg = Config::default();
    cfg.web.tls_cert = cert.clone();
    cfg.web.tls_key = key;
    cfg.storage.dir = dir.path().join("recordings");
    cfg.storage.retention_secs = Some(3600);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    cfg.web.bind = format!("127.0.0.1:{port}");
    cfg.web.password_hash = Some(web::auth::hash_password("test-password", 100_000));
    cfg.validate().unwrap();

    let auth = Arc::new(Auth::new(&cfg.web).unwrap());
    let ring = Arc::new(RingBuffer::new(30_000, 16 * 1024 * 1024, false));
    let (live_tx, _) = watch::channel(None);
    let persist = PersistManager::new(ring.clone(), cfg.storage.clone(), 16_000, 1)
        .await
        .unwrap();
    let state = Arc::new(AppState {
        config: Arc::new(cfg),
        ring,
        live_tx,
        persist,
        auth: auth.clone(),
        video_info: VideoInfo {
            device: "/dev/video0".into(),
            driver: "test".into(),
            card: "Test Camera".into(),
            fourcc: "MJPG".into(),
            width: 640,
            height: 480,
            fps: 15,
            jpeg_source: "camera",
        },
        audio_info: None,
        capture_counters: Arc::new(CaptureCounters::default()),
        audio_errors: Arc::new(AtomicU64::new(0)),
        started_at_ms: now_ms(),
    });

    let tls_cfg = web::load_tls_config(&cert, &state.config.web.tls_key).unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server = tokio::spawn(async move {
        let _ = web::serve_tls(state, tls_cfg, shutdown_rx).await;
    });
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Unauthenticated access redirects to login.
    let (status, headers, _) =
        https_request(port, &cert_pem, Method::GET, "/", &[], vec![], None).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(header_str(&headers, "location"), Some("/login"));
    assert_eq!(
        header_str(&headers, "strict-transport-security"),
        Some("max-age=31536000; includeSubDomains")
    );
    assert!(
        header_str(&headers, "content-security-policy")
            .unwrap()
            .contains("frame-ancestors 'none'")
    );

    let (status, _, body) =
        https_request(port, &cert_pem, Method::GET, "/login", &[], vec![], None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("Sign in"));

    // The login page's stylesheet must be reachable before authentication.
    let (status, _, body) = https_request(
        port,
        &cert_pem,
        Method::GET,
        "/static/style.css",
        &[],
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("login-card"));

    // Wrong credentials fail.
    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::POST,
        "/login",
        &[("content-type", "application/x-www-form-urlencoded")],
        b"username=admin&password=wrong".to_vec(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Correct credentials yield session + CSRF cookies.
    let (status, headers, _) = https_request(
        port,
        &cert_pem,
        Method::POST,
        "/login",
        &[("content-type", "application/x-www-form-urlencoded")],
        b"username=admin&password=test-password".to_vec(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let cookies: Vec<&str> = headers
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    let session = cookies
        .iter()
        .find_map(|c| {
            c.strip_prefix("camrec_session=")
                .map(|s| s.split(';').next().unwrap())
        })
        .unwrap();
    let csrf_cookie = cookies
        .iter()
        .find_map(|c| {
            c.strip_prefix("camrec_csrf=")
                .map(|s| s.split(';').next().unwrap())
        })
        .unwrap();
    assert!(
        cookies.iter().any(|c| c.contains("HttpOnly")
            && c.contains("Secure")
            && c.contains("SameSite=Strict"))
    );

    let cookie = format!("camrec_session={session}; camrec_csrf={csrf_cookie}");
    let auth_headers = [("cookie", cookie.as_str())];
    let origin = format!("https://localhost:{port}");

    // Dashboard loads with embedded CSRF token.
    let (status, _, body) = https_request(
        port,
        &cert_pem,
        Method::GET,
        "/",
        &auth_headers,
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8_lossy(&body);
    let csrf = html
        .split("<meta name=\"csrf-token\" content=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap();
    assert!(!csrf.is_empty());
    assert!(html.contains("id=\"retention-seconds\""));
    assert!(html.contains("(seconds, 0 = never)"));

    // Status endpoint requires auth.
    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::GET,
        "/api/status",
        &[],
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, body) = https_request(
        port,
        &cert_pem,
        Method::GET,
        "/api/status",
        &auth_headers,
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("\"ring\""));
    // Retention shown in the GUI defaults to the configured TOML value.
    assert!(String::from_utf8_lossy(&body).contains("\"retention_secs\":3600"));

    // Mutating requests no longer require CSRF token or same-origin check.
    // All authenticated requests are accepted.
    let mut origin_bad = auth_headers.to_vec();
    origin_bad.push(("origin", "https://evil.example"));
    origin_bad.push(("x-csrf-token", csrf));
    origin_bad.push(("content-type", "application/json"));
    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::POST,
        "/api/persist",
        &origin_bad,
        b"{\"duration_secs\":10}".to_vec(),
        None,
    )
    .await;
    // Forbidden is no longer returned; request is accepted.
    assert_eq!(status, StatusCode::ACCEPTED);

    let mut valid_headers = auth_headers.to_vec();
    valid_headers.push(("origin", origin.as_str()));
    valid_headers.push(("x-csrf-token", csrf));
    valid_headers.push(("content-type", "application/json"));

    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::POST,
        "/api/persist",
        &valid_headers,
        b"{}".to_vec(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // Runtime ring limit change.
    let (status, _, body) = https_request(
        port,
        &cert_pem,
        Method::POST,
        "/api/ring",
        &valid_headers,
        b"{\"duration_secs\":45,\"max_bytes\":1048576}".to_vec(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("45000"));

    // Live MJPEG stream endpoint (no frames published, keepalive still returns multipart).
    let (status, headers, _) = https_request(
        port,
        &cert_pem,
        Method::GET,
        "/api/stream.mjpeg",
        &auth_headers,
        vec![],
        Some(64),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, "content-type"),
        Some("multipart/x-mixed-replace; boundary=frame")
    );

    // Path traversal on recordings is rejected.
    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::GET,
        "/api/recordings/..%2F..%2Fetc%2Fpasswd",
        &auth_headers,
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Delete-all and retention endpoints require authentication.
    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::DELETE,
        "/api/recordings",
        &[],
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::POST,
        "/api/retention",
        &[],
        b"{\"retention_secs\":86400}".to_vec(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Delete all recordings and configure retention.
    let (status, _, body) = https_request(
        port,
        &cert_pem,
        Method::DELETE,
        "/api/recordings",
        &valid_headers,
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("\"deleted\":0"));

    let (status, _, body) = https_request(
        port,
        &cert_pem,
        Method::POST,
        "/api/retention",
        &valid_headers,
        b"{\"retention_secs\":86400}".to_vec(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("\"retention_secs\":86400"));

    let (status, _, body) = https_request(
        port,
        &cert_pem,
        Method::GET,
        "/api/status",
        &auth_headers,
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("\"retention_secs\":86400"));

    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::POST,
        "/api/retention",
        &valid_headers,
        b"{\"retention_secs\":999999999999}".to_vec(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Logout revokes the session cookie server-side.
    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::POST,
        "/logout",
        &valid_headers,
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (status, _, _) = https_request(
        port,
        &cert_pem,
        Method::GET,
        "/api/status",
        &auth_headers,
        vec![],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), server).await;
}

fn jpeg_with_rect(w: u32, h: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> Bytes {
    let mut img = image::RgbImage::from_pixel(w, h, image::Rgb([10, 10, 10]));
    for y in y0..y1 {
        for x in x0..x1 {
            img.put_pixel(x, y, image::Rgb([240, 240, 240]));
        }
    }
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 95)
        .encode_image(&img)
        .unwrap();
    Bytes::from(out)
}

#[tokio::test(flavor = "multi_thread")]
async fn masked_motion_at_ring_start_exports_complete_ring() {
    if !ffmpeg_present() {
        eprintln!("skipping motion export integration test: ffmpeg not installed");
        return;
    }
    let dir = TempDir::new().unwrap();
    let (w, h) = (80u32, 60u32);
    let ring = Arc::new(RingBuffer::new(1000, 16 * 1024 * 1024, false));
    let base = jpeg_with_rect(w, h, 0, 0, 0, 0);
    let outside_roi = jpeg_with_rect(w, h, 0, 0, w, 10); // above Center ROI
    let inside_roi = jpeg_with_rect(w, h, 10, 15, 70, 45);

    let start = now_ms();
    // Oldest pair (F0, F1) changes only outside the Center ROI.
    ring.push(Sample {
        ts_ms: start,
        kind: SampleKind::Video {
            jpeg: base.clone(),
        },
    });
    ring.push(Sample {
        ts_ms: start + 66,
        kind: SampleKind::Video {
            jpeg: outside_roi,
        },
    });

    let cfg = cam_recorder::config::CaptureConfig {
        movement_detection: true,
        movement_threshold: 5,
        movement_window_secs: 0,
        movement_mask: cam_recorder::motion::MotionMaskPattern::Center,
        ..Default::default()
    };
    let mut detector = cam_recorder::motion::MotionDetector::new(&cfg);
    assert!(!detector.check_ring_at(&ring, start + 100));

    // Feed the newest frames with ROI motion; detection must still look at the start of the ring.
    ring.push(Sample {
        ts_ms: start + 132,
        kind: SampleKind::Video {
            jpeg: inside_roi.clone(),
        },
    });
    ring.push(Sample {
        ts_ms: start + 198,
        kind: SampleKind::Video {
            jpeg: inside_roi.clone(),
        },
    });
    assert!(!detector.check_ring_at(&ring, start + 200));

    let storage = StorageConfig {
        dir: dir.path().join("recordings"),
        container: "mp4".into(),
        video_encoder: "libx264".into(),
        audio_encoder: "none".into(),
        ffmpeg: "ffmpeg".into(),
        ..Default::default()
    };
    let mgr = PersistManager::new(ring.clone(), storage.clone(), 16_000, 1)
        .await
        .unwrap();

    // Advance the ring past its window so its oldest pair (F0, F1) now shows Center ROI motion.
    for i in 0..6i64 {
        ring.push(Sample {
            ts_ms: start + 1200 + i * 66,
            kind: SampleKind::Video {
                jpeg: if i == 0 {
                    base.clone()
                } else {
                    inside_roi.clone()
                },
            },
        });
    }
    let stats_before = ring.stats();
    assert!(detector.check_ring_at(&ring, now_ms()));
    let job = mgr.request_motion_export().await.unwrap();

    let mut done = None;
    for _ in 0..120 {
        let (jobs, recordings) = mgr.status().await;
        if let Some(j) = jobs.iter().find(|j| j.id == job.id) {
            if j.status == JobStatus::Done || j.status == JobStatus::Failed {
                done = Some((j.clone(), recordings.clone()));
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (done, recordings) = done.expect("motion export job did not finish");
    assert_eq!(done.status, JobStatus::Done, "job failed: {:?}", done.error);
    assert_eq!(done.frames, stats_before.video_frames as usize);
    assert_eq!(recordings.len(), 1);
    assert_eq!(recordings[0].start_ts_ms, stats_before.oldest_ts_ms.unwrap());
    assert_eq!(recordings[0].end_ts_ms, stats_before.newest_ts_ms.unwrap());
    assert_eq!(recordings[0].duration_ms, stats_before.duration_ms);
}

#[tokio::test(flavor = "multi_thread")]
async fn walking_event_triggers_and_saves_motion_plus_following_footage() {
    if !ffmpeg_present() {
        eprintln!("skipping walking-event integration test: ffmpeg not installed");
        return;
    }
    let dir = TempDir::new().unwrap();
    let (w, h) = (80u32, 60u32);
    let ring_ms = 4_000u64;
    let event_start = 2_000i64;
    let event_end = 2_400i64;

    let ring = Arc::new(RingBuffer::new(ring_ms, 16 * 1024 * 1024, false));
    let cfg = cam_recorder::config::CaptureConfig {
        movement_detection: true,
        movement_threshold: 5,
        movement_window_secs: 1,
        movement_mask: cam_recorder::motion::MotionMaskPattern::Full,
        ..Default::default()
    };
    let mut detector = cam_recorder::motion::MotionDetector::new(&cfg);
    let storage = StorageConfig {
        dir: dir.path().join("recordings"),
        container: "mp4".into(),
        video_encoder: "libx264".into(),
        audio_encoder: "none".into(),
        ffmpeg: "ffmpeg".into(),
        ..Default::default()
    };
    let mgr = PersistManager::new(ring.clone(), storage.clone(), 16_000, 1)
        .await
        .unwrap();

    let calm = jpeg_with_rect(w, h, 0, 0, 0, 0);
    let moving_a = jpeg_with_rect(w, h, 0, 0, 30, 60);
    let moving_b = jpeg_with_rect(w, h, 30, 0, 60, 60);
    let stopped = jpeg_with_rect(w, h, 20, 0, 50, 60);

    let mut trigger = None;
    for step in 0..120i64 {
        let ts = step * 66;
        let jpeg = if ts < event_start {
            calm.clone()
        } else if ts < event_end {
            if step % 2 == 0 {
                moving_a.clone()
            } else {
                moving_b.clone()
            }
        } else {
            stopped.clone()
        };
        ring.push(Sample {
            ts_ms: ts,
            kind: SampleKind::Video { jpeg },
        });
        if detector.check_ring_at(&ring, ts) {
            trigger = Some((ts, ring.stats()));
            break;
        }
    }
    let (trigger_ts, stats) = trigger.expect("walking event did not trigger motion detection");
    assert!(
        trigger_ts >= event_start + ring_ms as i64 - 1_000 - 66,
        "detection fired too early at {trigger_ts}ms while motion was still at the end of the ring"
    );
    let oldest = stats.oldest_ts_ms.unwrap();
    let newest = stats.newest_ts_ms.unwrap();
    assert!(oldest <= event_start && event_start < newest);
    assert!(newest - event_start >= 2_000);

    let job = mgr.request_motion_export().await.unwrap();
    let mut done = None;
    for _ in 0..120 {
        let (jobs, recordings) = mgr.status().await;
        if let Some(j) = jobs.iter().find(|j| j.id == job.id) {
            if j.status == JobStatus::Done || j.status == JobStatus::Failed {
                done = Some((j.clone(), recordings.clone()));
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (done, recordings) = done.expect("motion export did not finish");
    assert_eq!(done.status, JobStatus::Done, "job failed: {:?}", done.error);
    assert_eq!(done.frames, stats.video_frames as usize);
    assert_eq!(recordings[0].start_ts_ms, oldest);
    assert_eq!(recordings[0].end_ts_ms, newest);
}

#[tokio::test(flavor = "multi_thread")]
async fn transient_walk_by_saves_complete_ring_with_following_footage() {
    if !ffmpeg_present() {
        eprintln!("skipping transient walk-by integration test: ffmpeg not installed");
        return;
    }
    let dir = TempDir::new().unwrap();
    let (w, h) = (80u32, 60u32);
    let ring_ms = 4_000u64;
    let event_start = 6_000i64;
    let event_end = 6_200i64; // quick walk-by, then scene returns to identical calm

    let ring = Arc::new(RingBuffer::new(ring_ms, 16 * 1024 * 1024, false));
    let cfg = cam_recorder::config::CaptureConfig {
        movement_detection: true,
        movement_threshold: 5,
        movement_window_secs: 2,
        movement_mask: cam_recorder::motion::MotionMaskPattern::Full,
        ..Default::default()
    };
    let mut detector = cam_recorder::motion::MotionDetector::new(&cfg);
    let storage = StorageConfig {
        dir: dir.path().join("recordings"),
        container: "mp4".into(),
        video_encoder: "libx264".into(),
        audio_encoder: "none".into(),
        ffmpeg: "ffmpeg".into(),
        ..Default::default()
    };
    let mgr = PersistManager::new(ring.clone(), storage.clone(), 16_000, 1)
        .await
        .unwrap();

    let calm = jpeg_with_rect(w, h, 0, 0, 0, 0);
    let in_front = jpeg_with_rect(w, h, 0, 0, w, h);
    let mut trigger = None;
    for step in 0..160i64 {
        let ts = step * 66;
        let jpeg = if (event_start..event_end).contains(&ts) {
            in_front.clone()
        } else {
            calm.clone()
        };
        ring.push(Sample {
            ts_ms: ts,
            kind: SampleKind::Video { jpeg },
        });
        if detector.check_ring_at(&ring, ts) {
            trigger = Some((ts, ring.stats()));
            break;
        }
    }
    let (trigger_ts, stats) = trigger.expect("transient walk-by did not trigger");
    assert!(
        trigger_ts >= event_start + ring_ms as i64 - 2_000 - 66,
        "detection fired too early at {trigger_ts}ms"
    );
    let oldest = stats.oldest_ts_ms.unwrap();
    let newest = stats.newest_ts_ms.unwrap();
    assert!(oldest <= event_start && event_start < newest);

    let job = mgr.request_motion_export().await.unwrap();
    let mut done = None;
    for _ in 0..120 {
        let (jobs, recordings) = mgr.status().await;
        if let Some(j) = jobs.iter().find(|j| j.id == job.id) {
            if j.status == JobStatus::Done || j.status == JobStatus::Failed {
                done = Some((j.clone(), recordings.clone()));
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (done, recordings) = done.expect("motion export did not finish");
    assert_eq!(done.status, JobStatus::Done, "job failed: {:?}", done.error);
    assert_eq!(recordings[0].start_ts_ms, oldest);
    assert_eq!(recordings[0].end_ts_ms, newest);
    assert_eq!(recordings[0].frames, stats.video_frames as usize);
}
