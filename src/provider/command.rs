use crate::config::{CommandOutputFormat, CommandProviderConfig};
use crate::provider::{
    ProviderError, ProviderStatus, TranscriptionProvider, TranscriptionRequest,
};
use serde::Deserialize;
use std::fs;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Deserialize)]
struct JsonCommandOutput {
    text: Option<String>,
}

pub struct CommandProvider {
    config: CommandProviderConfig,
}

impl CommandProvider {
    pub fn new(config: CommandProviderConfig) -> Self {
        Self { config }
    }
}

impl TranscriptionProvider for CommandProvider {
    fn display_name(&self) -> String {
        "Command ASR".to_string()
    }

    fn status(&self) -> ProviderStatus {
        if self.config.executable.trim().is_empty() {
            ProviderStatus::Unavailable("No executable configured".to_string())
        } else {
            ProviderStatus::Ready
        }
    }

    fn transcribe(
        &self,
        request: &TranscriptionRequest,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<String, ProviderError> {
        let exe = self.config.executable.trim();
        if exe.is_empty() {
            return Err(ProviderError::new(
                "No command set",
                "Set [transcription.command].executable in config.toml",
                false,
            ));
        }

        let temp_path = std::env::temp_dir().join(format!(
            "echo_audio_{}_{}.wav",
            std::process::id(),
            request.request_id
        ));
        fs::write(&temp_path, &request.wav_bytes).map_err(|e| {
            ProviderError::new("Temp WAV failed", format!("Could not write temp WAV: {e}"), true)
        })?;

        let path_str = temp_path.to_string_lossy().into_owned();
        let args: Vec<String> = self
            .config
            .args
            .iter()
            .map(|a| a.replace("{audio_path}", &path_str))
            .collect();

        let output = Command::new(exe)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        let _ = fs::remove_file(&temp_path);

        if cancelled.load(Ordering::Acquire) {
            return Err(ProviderError::new("Cancelled", "Cancelled", false));
        }

        let out = output.map_err(|e| {
            ProviderError::new("Command failed", format!("Failed spawning {exe}: {e}"), true)
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(ProviderError::new(
                "Command failed",
                format!("Exit {:?}: {stderr}", out.status.code()),
                true,
            ));
        }

        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        match self.config.output_format {
            CommandOutputFormat::Text => Ok(stdout),
            CommandOutputFormat::Json => {
                let parsed: JsonCommandOutput = serde_json::from_str(&stdout).map_err(|e| {
                    ProviderError::new("Invalid JSON", format!("CLI JSON parse error: {e}"), false)
                })?;
                Ok(parsed.text.unwrap_or_default().trim().to_string())
            }
        }
    }
}
