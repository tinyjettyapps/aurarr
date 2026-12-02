//! End-to-end: server + worker in one process, a mock Radarr, a generated MKV.
//! Skipped when ffmpeg/ffprobe are not installed.
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn have(tool: &str) -> bool {
    Command::new(tool).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// 4s clip: h264 video, audio jpn/eng/untagged, subtitles eng/ger.
fn make_sample(dir: &Path) -> PathBuf {
    let srt = dir.join("s.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:02,000\nHello\n").unwrap();
    let out = dir.join("Movie.mkv");
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=s=640x360:r=25:d=4"])
        .args(["-f", "lavfi", "-i", "sine=f=440:d=4", "-f", "lavfi", "-i", "sine=f=660:d=4", "-f", "lavfi", "-i", "sine=f=880:d=4"])
        .args(["-i"]).arg(&srt).args(["-i"]).arg(&srt)
        .args(["-map", "0", "-map", "1", "-map", "2", "-map", "3", "-map", "4", "-map", "5"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-b:v", "8M", "-c:a", "aac", "-c:s", "srt"])
        .args(["-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=jpn"])
        .args(["-metadata:s:s:0", "language=eng", "-metadata:s:s:1", "language=ger"])
        .arg(&out)
        .status()
        .unwrap();
    assert!(status.success(), "sample generation failed");
    out
}

fn ffprobe_streams(path: &Path) -> Vec<(String, String, String)> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_streams"])
        .arg(path)
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            let tag = s.pointer("/tags/language").and_then(Value::as_str).unwrap_or("und");
            (s["codec_type"].as_str().unwrap().to_string(), s["codec_name"].as_str().unwrap().to_string(), tag.to_string())
        })
        .collect()
}

async fn mock_radarr(movie_dir: String, rescans: Arc<Mutex<Vec<Value>>>) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route(
            "/api/v3/movie",
            get(move || {
                let dir = movie_dir.clone();
                async move { Json(json!([{ "id": 42, "path": dir, "originalLanguage": { "id": 8, "name": "Japanese" } }])) }
            }),
        )
        .route(
            "/api/v3/command",
            post(move |Json(body): Json<Value>| {
                let rescans = rescans.clone();
                async move {
                    rescans.lock().unwrap().push(body);
                    Json(json!({ "id": 1 }))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn drops_tracks_reencodes_and_keeps_original() {
    if !have("ffmpeg") || !have("ffprobe") {
        eprintln!("skipping: ffmpeg/ffprobe not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let movie_dir = tmp.path().join("library/Movie (2020)");
    std::fs::create_dir_all(&movie_dir).unwrap();
    let source = make_sample(&movie_dir);
    let rescans = Arc::new(Mutex::new(Vec::new()));
    let radarr_port = mock_radarr(movie_dir.to_string_lossy().into_owned(), rescans.clone()).await;
    let port = free_port();
    let token = "test-token";
    let config = json!({
        "log_level": "info",
        "server": {
            "listen": format!("127.0.0.1:{port}"),
            "token": token,
            "data_dir": tmp.path().join("data"),
            "scan": { "interval_minutes": 0, "min_file_age_secs": 0 },
            "lease_secs": 20,
            "arrs": { "radarr": { "kind": "radarr", "url": format!("http://127.0.0.1:{radarr_port}"), "api_key": "k" } },
            "profiles": {
                "base": { "audio": { "keep": ["original"] }, "subtitles": { "keep": ["eng"] } },
                "movies": { "inherits": "base", "video": { "enabled": true, "targets": ["hevc"], "allow_software": true, "min_savings_percent": 0 } }
            },
            "libraries": [{ "name": "movies", "path": tmp.path().join("library"), "profile": "movies", "arr": "radarr" }]
        },
        "worker": {
            "name": "e2e",
            "server_url": format!("http://127.0.0.1:{port}"),
            "token": token,
            "encoders": ["hevc_videotoolbox", "hevc_nvenc", "libx265"],
            "scratch_dir": tmp.path().join("scratch"),
            "poll_secs": 1
        }
    });
    let config_path = tmp.path().join("config.json");
    std::fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let bin = env!("CARGO_BIN_EXE_aurarr");
    let _proc = KillOnDrop(Command::new(bin).arg("run").arg("-c").arg(&config_path).spawn().unwrap());
    let http = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while http.get(format!("{base}/health")).send().await.is_err() {
        assert!(Instant::now() < deadline, "server did not start");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // No manual scan: the default `on_start: first_run` queues the file on a fresh data_dir.
    let deadline = Instant::now() + Duration::from_secs(180);
    let job = loop {
        let jobs: Value = http.get(format!("{base}/api/jobs")).bearer_auth(token).send().await.unwrap().json().await.unwrap();
        let status = jobs[0]["status"].as_str().unwrap_or("").to_string();
        match status.as_str() {
            "done" | "failed" | "cancelled" | "skipped" => break jobs[0].clone(),
            _ => {}
        }
        assert!(Instant::now() < deadline, "job did not finish: {jobs}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    assert_eq!(job["status"], "done", "job: {job}");

    // A worker retrying `complete` after a lost reply is accepted; a foreign lease is not.
    let db = rusqlite::Connection::open(tmp.path().join("data/aurarr.db")).unwrap();
    let marked: Option<String> = db.query_row("SELECT value FROM meta WHERE key = 'initial_scan_done'", [], |r| r.get(0)).ok();
    assert!(marked.is_some(), "first full scan is recorded");
    let lease: String = db.query_row("SELECT lease FROM jobs WHERE id = 1", [], |r| r.get(0)).unwrap();
    let complete = |lease: String| http.post(format!("{base}/api/jobs/1/complete")).bearer_auth(token).json(&json!({ "lease": lease, "output_size": 0 })).send();
    assert_eq!(complete(lease).await.unwrap().status(), 202);
    assert_eq!(complete("0".repeat(32)).await.unwrap().status(), 409);

    let streams = ffprobe_streams(&source);
    let kinds: Vec<_> = streams.iter().map(|(k, c, l)| format!("{k}:{c}:{l}")).collect();
    assert_eq!(kinds, ["video:hevc:und", "audio:aac:jpn", "audio:aac:und", "subtitle:subrip:eng"], "got {kinds:?}");
    let trash: Vec<_> = std::fs::read_dir(tmp.path().join("data/trash")).unwrap().flatten().map(|e| e.path()).collect();
    assert!(
        trash.len() == 1 && trash[0].file_name().unwrap().to_string_lossy().starts_with("1-") && trash[0].join("Movie.mkv").exists(),
        "original kept in trash: {trash:?}"
    );
    assert!(std::fs::read_dir(tmp.path().join("data/staging")).unwrap().next().is_none(), "staging cleaned");

    let rescan: Value = http.post(format!("{base}/api/scan")).bearer_auth(token).json(&json!({ "force": true })).send().await.unwrap().json().await.unwrap();
    assert_eq!(rescan[0]["outcome"], "skip", "processed file must not be queued again: {rescan}");

    let deadline = Instant::now() + Duration::from_secs(5);
    while rescans.lock().unwrap().is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(rescans.lock().unwrap().first(), Some(&json!({ "name": "RescanMovie", "movieId": 42 })));
}
