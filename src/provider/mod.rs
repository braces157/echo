pub mod command;
pub mod demo;
pub mod engine;
pub mod http;
mod repeats;
#[cfg(test)]
mod test_server;
mod web;

use crate::config::{EchoConfig, ProviderKind};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub struct TranscriptionRequest {
    pub request_id: u64,
    pub wav_bytes: Vec<u8>,
    /// How long it takes to say what the answer is about.
    pub duration_ms: u64,
    pub language: Option<String>,
    pub prompt: Option<String>,
    /// What is said first, if that is known already. The answer goes on right behind it, so it may
    /// begin with a space or a comma. Only an engine that works ahead is ever told.
    pub known: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderStatus {
    Ready,
    Starting,
    Loading,
    Unavailable(String),
    Failed(String),
}

impl ProviderStatus {
    pub fn short_label(&self) -> String {
        match self {
            Self::Ready => "Ready".to_string(),
            Self::Starting => "Starting…".to_string(),
            Self::Loading => "Loading model…".to_string(),
            Self::Unavailable(msg) => format!("Unavailable: {msg}"),
            Self::Failed(msg) => format!("Error: {msg}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProviderError {
    /// A few words for the pill.
    pub short_message: String,
    /// The whole story, for the tray icon and its menu.
    pub detail: String,
    pub retryable: bool,
}

impl ProviderError {
    pub fn new(short_message: impl Into<String>, detail: impl Into<String>, retryable: bool) -> Self {
        Self {
            short_message: short_message.into(),
            detail: detail.into(),
            retryable,
        }
    }
}

fn cancelled_error() -> ProviderError {
    ProviderError::new("Cancelled", "Cancelled", false)
}

pub trait TranscriptionProvider: Send + Sync {
    fn display_name(&self) -> String;
    fn is_demo(&self) -> bool {
        false
    }
    /// It is quick and costs nothing, so it can be asked again and again during a dictation.
    fn works_ahead(&self) -> bool {
        false
    }
    fn status(&self) -> ProviderStatus;
    /// Echo is going to use this from now on. Runs in the background and may take its time.
    fn start(&self) {}
    /// A dictation has just begun, so there will be something to transcribe in a moment.
    fn prepare(&self) {}
    /// It is over, and from here on somebody is waiting for the text.
    fn hurry(&self) {}
    fn transcribe(
        &self,
        request: &TranscriptionRequest,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<String, ProviderError>;
    /// What language the provider detected for `request_id`, if any.
    fn detected_language(&self, _request_id: u64) -> Option<String> {
        None
    }
    /// Whether the model got stuck repeating itself during `request_id`.
    fn was_stuck(&self, _request_id: u64) -> bool {
        false
    }
    fn shutdown(&self) {}
}

/// Something that comes with Echo: next to echo.exe, or further up where it is being built.
pub fn shipped(name: &str) -> Option<PathBuf> {
    let echo = std::env::current_exe().ok()?;
    echo.ancestors().skip(1).take(3).map(|folder| folder.join(name)).find(|path| path.exists())
}

/// Resolve and construct the active provider from configuration.
pub fn build_provider(cfg: &EchoConfig) -> Arc<dyn TranscriptionProvider> {
    let tc = &cfg.transcription;
    let resolved = match tc.provider {
        ProviderKind::Auto => {
            if !tc.local.model_path.trim().is_empty() || engine::newest_model().is_some() {
                ProviderKind::Local
            } else if !tc.http.endpoint_url.trim().is_empty() {
                ProviderKind::Http
            } else if !tc.command.executable.trim().is_empty() {
                ProviderKind::Command
            } else {
                ProviderKind::Demo
            }
        }
        explicit => explicit,
    };

    match resolved {
        ProviderKind::Local => {
            Arc::new(engine::EngineProvider::new(tc.local.clone(), tc.timeouts.clone(), cfg.effective_prompt()))
        }
        ProviderKind::Http => Arc::new(http::HttpProvider::new(tc.http.clone(), tc.timeouts.clone())),
        ProviderKind::Command => Arc::new(command::CommandProvider::new(tc.command.clone())),
        ProviderKind::Demo | ProviderKind::Auto => Arc::new(demo::DemoProvider::new(tc.demo.clone())),
    }
}
