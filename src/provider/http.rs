use crate::config::{HttpProfile, HttpProviderConfig, TimeoutsConfig};
use crate::provider::engine;
use crate::provider::repeats;
use crate::provider::web::{Endpoint, WebError};
use crate::provider::{
    cancelled_error, ProviderError, ProviderStatus, TranscriptionProvider, TranscriptionRequest,
};
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Sends recordings to a server that speaks OpenAI's transcription format.
pub struct HttpProvider {
    config: HttpProviderConfig,
    timeouts: TimeoutsConfig,
    endpoint: Option<Endpoint>,
    health: Option<Endpoint>,
    detected_language: Mutex<(u64, Option<String>)>,
    last_stuck_request: AtomicU64,
}

#[derive(Debug, Deserialize)]
struct HealthResponse {
    status: Option<String>,
    ready: Option<bool>,
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct TranscriptionResponse {
    text: Option<String>,
    language: Option<String>,
}

impl From<WebError> for ProviderError {
    fn from(error: WebError) -> Self {
        let short = match error {
            WebError::Offline => "Server offline",
            WebError::TimedOut | WebError::Broken(_) => "Server didn't answer",
        };
        ProviderError::new(short, error.to_string(), true)
    }
}

impl HttpProvider {
    pub fn new(config: HttpProviderConfig, timeouts: TimeoutsConfig) -> Self {
        let health_url = if config.health_url.trim().is_empty() {
            guess_health_url(&config.endpoint_url)
        } else {
            Some(config.health_url.clone())
        };
        Self {
            endpoint: Endpoint::new(&config.endpoint_url),
            health: health_url.as_deref().and_then(Endpoint::new),
            detected_language: Mutex::new((u64::MAX, None)),
            last_stuck_request: AtomicU64::new(u64::MAX),
            config,
            timeouts,
        }
    }

    fn authorization(&self) -> String {
        let key = std::env::var(self.config.api_key_env.trim()).ok();
        key.filter(|key| !key.trim().is_empty())
            .map(|key| format!("Authorization: Bearer {}\r\n", key.trim()))
            .unwrap_or_default()
    }

    fn connect_timeout(&self) -> Duration {
        Duration::from_millis(self.timeouts.connect_ms.max(500))
    }
}

/// Servers usually report how they are doing next to where they take requests.
fn guess_health_url(endpoint_url: &str) -> Option<String> {
    let base = endpoint_url.find("/v1/").or_else(|| endpoint_url.find("/inference"))?;
    Some(format!("{}/health", &endpoint_url[..base]))
}

/// The words in an error, which servers wrap in different ways.
fn error_text(error: &serde_json::Value) -> String {
    let message = error.get("message").unwrap_or(error);
    message.as_str().map_or_else(|| message.to_string(), str::to_string)
}

pub fn build_multipart_body(boundary: &str, wav_bytes: &[u8], fields: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav_bytes.len() + 1024);
    for (name, value) in fields.iter().filter(|(_, value)| !value.trim().is_empty()) {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"recording.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

impl TranscriptionProvider for HttpProvider {
    fn display_name(&self) -> String {
        if self.config.model.trim().is_empty() {
            "HTTP ASR".to_string()
        } else {
            self.config.model.clone()
        }
    }

    fn status(&self) -> ProviderStatus {
        if self.endpoint.is_none() {
            return ProviderStatus::Unavailable("No valid endpoint_url set".to_string());
        }
        let Some(health) = &self.health else {
            return ProviderStatus::Ready;
        };
        let patience = Duration::from_millis(self.timeouts.health_ms.max(500));
        let Ok(answer) = health.send(&self.authorization(), None, self.connect_timeout(), patience) else {
            return ProviderStatus::Unavailable("Server offline".to_string());
        };
        let code = answer.status;
        let said = answer.read_all().unwrap_or_default();
        let Ok(health) = serde_json::from_str::<HealthResponse>(&said) else {
            // Up, but without much to say about it.
            return ProviderStatus::Ready;
        };
        match health.status.as_deref() {
            _ if health.ready == Some(true) => ProviderStatus::Ready,
            Some("ready" | "ok") => ProviderStatus::Ready,
            Some("failed") => {
                ProviderStatus::Failed(health.error.as_ref().map_or("Server load error".to_string(), error_text))
            }
            Some("loading" | "warming") => ProviderStatus::Loading,
            // How llama.cpp says that it is still loading.
            _ if code == 503 => ProviderStatus::Loading,
            _ => ProviderStatus::Starting,
        }
    }

    fn transcribe(
        &self,
        request: &TranscriptionRequest,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<String, ProviderError> {
        let Some(endpoint) = &self.endpoint else {
            return Err(ProviderError::new(
                "No server set",
                "Set [transcription.http].endpoint_url in config.toml",
                false,
            ));
        };
        if cancelled.load(Ordering::Acquire) {
            return Err(cancelled_error());
        }

        let model = match self.config.profile {
            HttpProfile::Openai => self.config.model.as_str(),
            HttpProfile::WhisperCpp => "",
        };
        let fields = [
            ("model", model),
            ("language", request.language.as_deref().unwrap_or_default()),
            ("prompt", request.prompt.as_deref().unwrap_or_default()),
            ("response_format", "json"),
        ];
        let boundary = format!("----EchoBoundary{:016x}", request.request_id ^ 0x5A17_EC40);
        let body = build_multipart_body(&boundary, &request.wav_bytes, &fields);
        let headers = format!(
            "Content-Type: multipart/form-data; boundary={boundary}\r\n{}",
            self.authorization()
        );

        let patience = Duration::from_millis(self.timeouts.inference_ms.max(1_000));
        let answer = endpoint.send(&headers, Some(&body), self.connect_timeout(), patience)?;
        let code = answer.status;
        if code != 200 {
            let (short, retryable) = match code {
                401 | 403 => ("Auth failed", false),
                404 => ("Model not found", false),
                413 => ("Audio too large", false),
                429 => ("Server busy", true),
                503 => ("Model loading…", true),
                504 => ("Timed out", true),
                _ => ("Server error", true),
            };
            let said = answer.read_all().unwrap_or_default();
            return Err(ProviderError::new(short, format!("HTTP {code}: {said}"), retryable));
        }

        let said = answer.read_all()?;
        if cancelled.load(Ordering::Acquire) {
            return Err(cancelled_error());
        }
        let parsed: TranscriptionResponse = serde_json::from_str(&said)
            .map_err(|e| ProviderError::new("Invalid JSON", format!("Response parse error: {e}"), false))?;
        if let Some(lang) = parsed.language.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let canonical = engine::language_name(lang).map(str::to_string).unwrap_or_else(|| lang.to_string());
            *self.detected_language.lock().unwrap_or_else(PoisonError::into_inner) =
                (request.request_id, Some(canonical));
        }
        let raw = parsed.text.unwrap_or_default();
        let trimmed = raw.trim();
        let squashed = repeats::squash(trimmed);
        if squashed != trimmed {
            self.last_stuck_request.store(request.request_id, Ordering::Release);
        }
        Ok(squashed)
    }

    fn detected_language(&self, request_id: u64) -> Option<String> {
        let guard = self.detected_language.lock().unwrap_or_else(PoisonError::into_inner);
        (guard.0 == request_id).then(|| guard.1.clone()).flatten()
    }

    fn was_stuck(&self, request_id: u64) -> bool {
        self.last_stuck_request.load(Ordering::Acquire) == request_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{encode_pcm16_wav, TARGET_SAMPLE_RATE};
    use crate::provider::test_server::{say, serve, unused_port};

    fn provider(port: u16) -> HttpProvider {
        let config = HttpProviderConfig {
            endpoint_url: format!("http://127.0.0.1:{port}/v1/audio/transcriptions"),
            // Every computer has this one.
            api_key_env: "SystemRoot".to_string(),
            ..Default::default()
        };
        HttpProvider::new(config, TimeoutsConfig::default())
    }

    fn clip() -> TranscriptionRequest {
        TranscriptionRequest {
            request_id: 77,
            wav_bytes: encode_pcm16_wav(&[3_000; 1600], TARGET_SAMPLE_RATE),
            duration_ms: 100,
            language: Some("vi".into()),
            prompt: Some("Echo".into()),
            ..Default::default()
        }
    }

    #[test]
    fn sends_the_recording_and_reads_back_any_language() {
        let (port, server) =
            serve(|stream| say(stream, "200 OK", r#"{"text":" Xin chào Echo — ready! ","language":"vi"}"#));
        let http = provider(port);
        let transcript = http.transcribe(&clip(), &Arc::default()).unwrap();
        assert_eq!(transcript, "Xin chào Echo — ready!");
        assert_eq!(http.detected_language(77).as_deref(), Some("Vietnamese"));
        assert!(!http.was_stuck(77));

        let request = server.join().unwrap();
        let text = String::from_utf8_lossy(&request);
        assert!(text.starts_with("POST /v1/audio/transcriptions HTTP/1.1\r\n"), "{text}");
        let key = std::env::var("SystemRoot").unwrap();
        assert!(text.contains(&format!("Authorization: Bearer {key}\r\n")));
        assert!(text.contains("name=\"model\"\r\n\r\necho-qwen3-asr\r\n"));
        assert!(text.contains("name=\"language\"\r\n\r\nvi\r\n"));
        assert!(text.contains("name=\"prompt\"\r\n\r\nEcho\r\n"));
        assert!(text.contains("filename=\"recording.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF"));
        let wav = clip().wav_bytes;
        assert!(request.windows(wav.len()).any(|part| part == wav), "the sound arrives untouched");
        assert!(request.ends_with(b"--\r\n"));
    }

    #[test]
    fn endless_repeats_are_said_once() {
        let stuck = format!(r#"{{"text":"well{}"}}"#, " uh".repeat(90));
        let (port, _server) = serve(move |stream| say(stream, "200 OK", &stuck));
        let http = provider(port);
        assert_eq!(http.transcribe(&clip(), &Arc::default()).unwrap(), "well uh");
        assert!(http.was_stuck(77));
    }

    #[test]
    fn problems_are_told_apart() {
        let problem = |status: &'static str, body: &'static str| {
            let (port, _server) = serve(move |stream| say(stream, status, body));
            provider(port).transcribe(&clip(), &Arc::default()).unwrap_err()
        };
        let loading = problem("503 Service Unavailable", r#"{"error":{"message":"Loading model"}}"#);
        assert_eq!((loading.short_message.as_str(), loading.retryable), ("Model loading…", true));
        assert!(loading.detail.contains("Loading model"));
        assert_eq!(problem("401 Unauthorized", "").short_message, "Auth failed");
        assert_eq!(problem("200 OK", "<html>").short_message, "Invalid JSON");

        let nobody = provider(unused_port());
        assert_eq!(nobody.transcribe(&clip(), &Arc::default()).unwrap_err().short_message, "Server offline");
        assert_eq!(nobody.status(), ProviderStatus::Unavailable("Server offline".into()));
    }

    #[test]
    fn health_is_understood_from_every_server() {
        let status = |code: &'static str, body: &'static str| {
            let (port, server) = serve(move |stream| say(stream, code, body));
            let status = provider(port).status();
            assert!(server.join().unwrap().starts_with(b"GET /health "));
            status
        };
        assert_eq!(status("200 OK", r#"{"status":"ok"}"#), ProviderStatus::Ready);
        assert_eq!(status("200 OK", r#"{"ready":true}"#), ProviderStatus::Ready);
        assert_eq!(status("200 OK", "fine"), ProviderStatus::Ready);
        assert_eq!(status("200 OK", r#"{"status":"warming"}"#), ProviderStatus::Loading);
        assert_eq!(
            status("503 Service Unavailable", r#"{"error":{"message":"Loading model","code":503}}"#),
            ProviderStatus::Loading
        );
        assert_eq!(
            status("200 OK", r#"{"status":"failed","error":"out of memory"}"#),
            ProviderStatus::Failed("out of memory".into())
        );
    }
}
