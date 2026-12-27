//! On-demand localhost HTTP server for listening to, correcting, verifying, and exporting saved
//! voice training clips. Binds strictly to `127.0.0.1:0` with a random per-session token and uses
//! 0% CPU until opened from Echo's tray menu.

use crate::training::{is_safe_clip_id, TrainingClient};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs::File;
use std::hash::{BuildHasher, RandomState};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const REVIEW_HTML: &str = include_str!("review.html");
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub struct ReviewServer {
    port: u16,
    token: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ReviewServer {
    pub fn start(client: TrainingClient) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("Could not start local review server: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Could not read review server port: {e}"))?
            .port();
        let random = || RandomState::new().hash_one(port);
        let token = format!("{:016x}{:016x}", random(), random());

        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let server_token = token.clone();
        let worker = thread::spawn(move || {
            for incoming in listener.incoming() {
                if server_stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = incoming else {
                    continue;
                };
                let client = client.clone();
                let token = server_token.clone();
                thread::spawn(move || handle_connection(stream, &client, &token, port));
            }
        });

        Ok(Self {
            port,
            token,
            stop,
            worker: Some(worker),
        })
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/?token={}", self.port, self.token)
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Unblock listener.incoming() cleanly without polling.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for ReviewServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Deserialize)]
struct UpdateClipBody {
    text: String,
    #[serde(default)]
    language: Option<String>,
    verified: bool,
}

#[derive(Deserialize)]
struct ExportBody {
    #[serde(default)]
    include_unverified_clean: bool,
    #[serde(default)]
    max_duration_s: Option<f32>,
}

fn handle_connection(mut stream: TcpStream, client: &TrainingClient, token: &str, port: u16) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let Ok(req) = read_request(&mut stream) else {
        return;
    };

    // Block cross-origin requests from other sites open in the user's browser.
    if let Some(origin) = req.headers.get("origin") {
        let allowed_ip = format!("http://127.0.0.1:{port}");
        let allowed_host = format!("http://localhost:{port}");
        if origin != &allowed_ip && origin != &allowed_host {
            let _ = send_json(&mut stream, "403 Forbidden", &json!({"error": "Forbidden origin"}));
            return;
        }
    }

    let header_token = req.headers.get("x-echo-token").map(String::as_str);
    let query_token = req.query.get("token").map(String::as_str);
    let authorized = |allow_query: bool| -> bool {
        header_token.is_some_and(|t| constant_time_eq(t, token))
            || (allow_query && query_token.is_some_and(|t| constant_time_eq(t, token)))
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => {
            if !authorized(true) {
                let _ = send_bytes(
                    &mut stream,
                    "401 Unauthorized",
                    "text/plain; charset=utf-8",
                    b"Open this page from Echo's tray menu (Training Data -> Review & Verify Clips).",
                );
                return;
            }
            let _ = send_bytes(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                REVIEW_HTML.as_bytes(),
            );
        }
        ("GET", "/api/clips") => {
            if !authorized(false) {
                let _ = send_json(&mut stream, "401 Unauthorized", &json!({"error": "Unauthorized"}));
                return;
            }
            match client.list_clips() {
                Ok((folder, stats, clips)) => {
                    let _ = send_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "folder": folder.to_string_lossy(),
                            "stats": stats,
                            "clips": clips,
                        }),
                    );
                }
                Err(err) => {
                    let _ = send_json(&mut stream, "500 Internal Server Error", &json!({"error": err}));
                }
            }
        }
        ("POST", "/api/export") => {
            if !authorized(false) {
                let _ = send_json(&mut stream, "401 Unauthorized", &json!({"error": "Unauthorized"}));
                return;
            }
            let body: ExportBody = match serde_json::from_slice(&req.body) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let _ = send_json(&mut stream, "400 Bad Request", &json!({"error": err.to_string()}));
                    return;
                }
            };
            match client.export_dataset(body.include_unverified_clean, body.max_duration_s) {
                Ok(summary) => {
                    let _ = send_json(&mut stream, "200 OK", &summary);
                }
                Err(err) => {
                    let _ = send_json(&mut stream, "500 Internal Server Error", &json!({"error": err}));
                }
            }
        }
        ("GET", path) if path.starts_with("/audio/") && path.ends_with(".wav") => {
            if !authorized(true) {
                let _ = send_json(&mut stream, "401 Unauthorized", &json!({"error": "Unauthorized"}));
                return;
            }
            let id = &path["/audio/".len()..path.len() - ".wav".len()];
            if !is_safe_clip_id(id) {
                let _ = send_json(&mut stream, "400 Bad Request", &json!({"error": "Invalid clip id"}));
                return;
            }
            let Some(wav_path) = client.resolve_audio(id.to_string()) else {
                let _ = send_json(&mut stream, "404 Not Found", &json!({"error": "Audio not found"}));
                return;
            };
            let _ = send_wav(&mut stream, &wav_path, req.headers.get("range").map(String::as_str));
        }
        ("POST", path) if path.starts_with("/api/clips/") => {
            if !authorized(false) {
                let _ = send_json(&mut stream, "401 Unauthorized", &json!({"error": "Unauthorized"}));
                return;
            }
            let id = &path["/api/clips/".len()..];
            if !is_safe_clip_id(id) {
                let _ = send_json(&mut stream, "400 Bad Request", &json!({"error": "Invalid clip id"}));
                return;
            }
            let body: UpdateClipBody = match serde_json::from_slice(&req.body) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let _ = send_json(&mut stream, "400 Bad Request", &json!({"error": err.to_string()}));
                    return;
                }
            };
            match client.update_clip(id.to_string(), body.text, body.language, body.verified) {
                Ok((clip, stats)) => {
                    let _ = send_json(&mut stream, "200 OK", &json!({"clip": clip, "stats": stats}));
                }
                Err(err) => {
                    let status = if err.contains("not found") { "404 Not Found" } else { "400 Bad Request" };
                    let _ = send_json(&mut stream, status, &json!({"error": err}));
                }
            }
        }
        ("DELETE", path) if path.starts_with("/api/clips/") => {
            if !authorized(false) {
                let _ = send_json(&mut stream, "401 Unauthorized", &json!({"error": "Unauthorized"}));
                return;
            }
            let id = &path["/api/clips/".len()..];
            if !is_safe_clip_id(id) {
                let _ = send_json(&mut stream, "400 Bad Request", &json!({"error": "Invalid clip id"}));
                return;
            }
            match client.delete_clip(id.to_string()) {
                Ok(stats) => {
                    let _ = send_json(&mut stream, "200 OK", &json!({"ok": true, "stats": stats}));
                }
                Err(err) => {
                    let status = if err.contains("not found") { "404 Not Found" } else { "400 Bad Request" };
                    let _ = send_json(&mut stream, status, &json!({"error": err}));
                }
            }
        }
        _ => {
            let _ = send_json(&mut stream, "404 Not Found", &json!({"error": "Not found"}));
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Result<Request, ()> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(());
        }
        let n = stream.read(&mut chunk).map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = std::str::from_utf8(&buf[..header_end]).map_err(|_| ())?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or(())?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().ok_or(())?.to_string();
    let target = parts.next().ok_or(())?;
    let (path, query_str) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q),
        None => (target.to_string(), ""),
    };

    let mut query = HashMap::new();
    for pair in query_str.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(k.to_string(), v.to_string());
    }

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_len > MAX_BODY_BYTES {
        return Err(());
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let need = (content_len - body.len()).min(chunk.len());
        let n = stream.read(&mut chunk[..need]).map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);

    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn send_json(stream: &mut TcpStream, status: &str, value: &impl serde::Serialize) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    send_bytes(stream, status, "application/json; charset=utf-8", &body)
}

fn send_bytes(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn send_wav(stream: &mut TcpStream, path: &std::path::Path, range_header: Option<&str>) -> std::io::Result<()> {
    let mut file = File::open(path)?;
    let total = file.metadata()?.len();

    if let Some(range) = range_header.and_then(|r| parse_byte_range(r, total)) {
        match range {
            Ok((start, end)) => {
                let len = end - start + 1;
                file.seek(SeekFrom::Start(start))?;
                let mut data = vec![0u8; len as usize];
                file.read_exact(&mut data)?;
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     Content-Type: audio/wav\r\n\
                     Accept-Ranges: bytes\r\n\
                     Content-Range: bytes {start}-{end}/{total}\r\n\
                     Content-Length: {len}\r\n\
                     Cache-Control: no-store\r\n\
                     Connection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                stream.write_all(&data)?;
                return stream.flush();
            }
            Err(()) => {
                let header = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\n\
                     Content-Range: bytes */{total}\r\n\
                     Content-Length: 0\r\n\
                     Connection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                return stream.flush();
            }
        }
    }

    let mut data = Vec::with_capacity(total as usize);
    file.read_to_end(&mut data)?;
    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: audio/wav\r\n\
         Accept-Ranges: bytes\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        data.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&data)?;
    stream.flush()
}

fn parse_byte_range(header: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = header.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_str, end_str) = first.split_once('-')?;
    if total == 0 {
        return Some(Err(()));
    }
    if start_str.is_empty() {
        let suffix: u64 = end_str.parse().ok()?;
        if suffix == 0 {
            return Some(Err(()));
        }
        let start = total.saturating_sub(suffix);
        return Some(Ok((start, total - 1)));
    }
    let start: u64 = start_str.parse().ok()?;
    if start >= total {
        return Some(Err(()));
    }
    let end = if end_str.is_empty() {
        total - 1
    } else {
        end_str.parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return Some(Err(()));
    }
    Some(Ok((start, end)))
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TrainingConfig;
    use crate::training::{TrainingRecorder, TrainingSample};
    use crate::voice::tests::{play, Part::*};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("echo_review_{name}_{}_{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn http_call(port: u16, raw_request: &str) -> (String, Vec<u8>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(raw_request.as_bytes()).unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).unwrap();
        let split = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&resp[..split]).into_owned();
        let body = resp[split + 4..].to_vec();
        (head, body)
    }

    #[test]
    fn review_server_authenticates_streams_wav_verifies_exports_and_deletes() {
        let dir = temp_dir("e2e");
        let cfg = TrainingConfig {
            folder: dir.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let mut recorder = TrainingRecorder::new(cfg.clone());
        recorder.record(
            cfg,
            TrainingSample {
                samples: play(&[Hush(300), Talk(1_600), Hush(300)]),
                text: "open the dock file".into(),
                raw_text: None,
                language: Some("English".into()),
                model: "Qwen3-ASR".into(),
                prompt: None,
                faintest: -58.0,
                retried: false,
                model_stuck: true,
            },
        );
        let client = recorder.client().unwrap();
        let mut server = ReviewServer::start(client).unwrap();
        let port = server.port;
        let token = server.token.clone();

        // Rejects missing token and foreign Origin.
        let (head, _) = http_call(port, "GET /api/clips HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(head.starts_with("HTTP/1.1 401"), "{head}");
        let (head, _) = http_call(
            port,
            &format!("GET /api/clips HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nX-Echo-Token: {token}\r\n\r\n"),
        );
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");

        // Serves HTML UI with valid query token.
        let (head, body) = http_call(
            port,
            &format!("GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"),
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(String::from_utf8_lossy(&body).contains("Echo"), "html returned");

        // Lists the saved clip.
        let (head, body) = http_call(
            port,
            &format!("GET /api/clips HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Echo-Token: {token}\r\n\r\n"),
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = payload["clips"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(payload["stats"]["review"], 1);

        // Streams WAV with Range support (206 Partial Content).
        let (head, body) = http_call(
            port,
            &format!("GET /audio/{id}.wav HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Echo-Token: {token}\r\nRange: bytes=0-43\r\n\r\n"),
        );
        assert!(head.starts_with("HTTP/1.1 206"), "{head}");
        assert_eq!(body.len(), 44);
        assert_eq!(&body[..4], b"RIFF");

        // Updates & verifies transcript.
        let update = r#"{"text":"open the docker file","language":"English","verified":true}"#;
        let (head, body) = http_call(
            port,
            &format!(
                "POST /api/clips/{id} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Echo-Token: {token}\r\nContent-Length: {}\r\n\r\n{update}",
                update.len()
            ),
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let updated: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(updated["clip"]["text"], "open the docker file");
        assert_eq!(updated["clip"]["verified"], true);
        assert_eq!(updated["stats"]["verified"], 1);

        // Exports verified Qwen3-ASR JSONL.
        let export_req = r#"{"include_unverified_clean":false,"max_duration_s":30.0}"#;
        let (head, body) = http_call(
            port,
            &format!(
                "POST /api/export HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Echo-Token: {token}\r\nContent-Length: {}\r\n\r\n{export_req}",
                export_req.len()
            ),
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let exported: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(exported["count"], 1);
        assert!(dir.join("train_verified.jsonl").is_file());

        // Deletes the clip.
        let (head, body) = http_call(
            port,
            &format!("DELETE /api/clips/{id} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Echo-Token: {token}\r\n\r\n"),
        );
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let deleted: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(deleted["stats"]["verified"], 0);

        server.shutdown();
        recorder.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
