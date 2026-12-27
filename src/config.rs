use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EchoConfig {
    pub schema_version: u32,
    pub general: GeneralConfig,
    pub audio: AudioConfig,
    pub pill: PillConfig,
    pub transcription: TranscriptionConfig,
    pub training: TrainingConfig,
}

impl Default for EchoConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            general: GeneralConfig::default(),
            audio: AudioConfig::default(),
            pill: PillConfig::default(),
            transcription: TranscriptionConfig::default(),
            training: TrainingConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub hotkey: String,
    pub recording_mode: RecordingMode,
    pub auto_stop_on_silence: bool,
    pub auto_stop_silence_seconds: f32,
    pub launch_at_startup: bool,
    pub sound_effects: bool,
    pub sound_volume: f32,
    pub paste_mode: PasteMode,
    pub restore_clipboard: bool,
    pub restore_clipboard_delay_ms: u64,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            hotkey: "Ctrl+Shift+Space".to_string(),
            recording_mode: RecordingMode::Toggle,
            auto_stop_on_silence: false,
            auto_stop_silence_seconds: 6.0,
            launch_at_startup: false,
            sound_effects: true,
            sound_volume: 0.35,
            paste_mode: PasteMode::Clipboard,
            restore_clipboard: true,
            restore_clipboard_delay_ms: 350,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Windows capture endpoint ID; empty uses the system default microphone.
    pub device_id: String,
    /// High-pass rumble/hum filter plus adaptive spectral noise suppression.
    pub noise_suppression: bool,
    /// Speech-aware automatic volume leveling plus soft peak limiter.
    pub auto_gain: bool,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            noise_suppression: true,
            auto_gain: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingMode {
    Toggle,
    PushToTalk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasteMode {
    Clipboard,
    Unicode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PillStyle {
    FieldAluminum,
    FieldCarbon,
    Monolith,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PillConfig {
    pub style: PillStyle,
    pub anchor_x: f32,
    pub bottom_offset_dip: i32,
    pub remember_position: bool,
}

impl Default for PillConfig {
    fn default() -> Self {
        Self {
            style: PillStyle::FieldAluminum,
            anchor_x: 0.5,
            bottom_offset_dip: 24,
            remember_position: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriptionConfig {
    pub provider: ProviderKind,
    pub language: String,
    pub prompt: String,
    pub max_recording_seconds: u32,
    pub silence_rms_threshold: f32,
    pub local: LocalConfig,
    pub http: HttpProviderConfig,
    pub command: CommandProviderConfig,
    pub demo: DemoProviderConfig,
    pub timeouts: TimeoutsConfig,
}

/// Default vocabulary hints for Qwen3-ASR 1.7B v6 (agentic, coding, and minimal-pair terms).
pub const DEFAULT_PROMPT: &str = "T3 Code, Echo, subagent, subagents, spin up a subagent, delegate, orchestrator, worktree, handoff, context window, system prompt, tool call, MCP server, slash command, investigate the cause, root cause, reproduce, add a feature, refactor, wire up, smoke test, regression test, code review, open a PR, pull request, merge conflict, rebase, branch, sidebar, thread, parse, pass, file path, patch, cache, catch, build failed, loading state, edge case, race condition, stack trace, rollback, fallback, hotfix, TypeScript, JavaScript, Python, React, Next.js, Node.js, npm, pnpm, GitHub, PostgreSQL, Docker, API, middleware, webhook, async, localhost, JSON, SQL, CLI, endpoint";

impl Default for TranscriptionConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKind::Auto,
            language: "auto".to_string(),
            prompt: DEFAULT_PROMPT.to_string(),
            max_recording_seconds: 300,
            silence_rms_threshold: 0.0025,
            local: LocalConfig::default(),
            http: HttpProviderConfig::default(),
            command: CommandProviderConfig::default(),
            demo: DemoProviderConfig::default(),
            timeouts: TimeoutsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Auto,
    Local,
    Http,
    Command,
    Demo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalConfig {
    pub model_path: String,
    pub auto_start: bool,
    pub sleep_after_minutes: u32,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            model_path: String::new(),
            auto_start: true,
            sleep_after_minutes: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpProviderConfig {
    pub endpoint_url: String,
    pub profile: HttpProfile,
    pub model: String,
    pub health_url: String,
    pub api_key_env: String,
}

impl Default for HttpProviderConfig {
    fn default() -> Self {
        Self {
            endpoint_url: String::new(),
            profile: HttpProfile::Openai,
            model: "echo-qwen3-asr".to_string(),
            health_url: String::new(),
            api_key_env: "ECHO_ASR_API_KEY".to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HttpProfile {
    Openai,
    WhisperCpp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandProviderConfig {
    pub executable: String,
    pub args: Vec<String>,
    pub output_format: CommandOutputFormat,
}

impl Default for CommandProviderConfig {
    fn default() -> Self {
        Self {
            executable: String::new(),
            args: vec!["{audio_path}".to_string()],
            output_format: CommandOutputFormat::Text,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutputFormat {
    Text,
    Json,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DemoProviderConfig {
    pub text: String,
    pub delay_ms: u64,
}

impl Default for DemoProviderConfig {
    fn default() -> Self {
        Self {
            text: "Hello from Echo — ready for your custom Qwen3-ASR 1.7B model ({duration_s}s recorded)."
                .to_string(),
            delay_ms: 550,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeoutsConfig {
    pub connect_ms: u64,
    pub health_ms: u64,
    pub startup_ms: u64,
    pub inference_ms: u64,
}

impl Default for TimeoutsConfig {
    fn default() -> Self {
        Self {
            connect_ms: 3_000,
            health_ms: 2_000,
            startup_ms: 180_000,
            inference_ms: 120_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrainingConfig {
    pub enabled: bool,
    pub folder: String,
    pub min_duration_s: f32,
    pub max_clip_seconds: f32,
    pub max_duplicate_phrases: u32,
    pub max_storage_mb: u64,
}

impl Default for TrainingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            folder: String::new(),
            min_duration_s: 0.5,
            max_clip_seconds: 30.0,
            max_duplicate_phrases: 3,
            max_storage_mb: 2048,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub modifiers: u32,
    pub vk: u32,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub win: bool,
}

pub fn parse_hotkey(spec: &str) -> Result<ParsedHotkey, String> {
    const MOD_ALT: u32 = 0x0001;
    const MOD_CONTROL: u32 = 0x0002;
    const MOD_SHIFT: u32 = 0x0004;
    const MOD_WIN: u32 = 0x0008;

    let mut modifiers = 0u32;
    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut win = false;
    let mut key_vk: Option<u32> = None;

    for raw in spec.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw.to_ascii_lowercase();
        match lower.as_str() {
            "ctrl" | "control" => {
                modifiers |= MOD_CONTROL;
                ctrl = true;
            }
            "shift" => {
                modifiers |= MOD_SHIFT;
                shift = true;
            }
            "alt" | "option" => {
                modifiers |= MOD_ALT;
                alt = true;
            }
            "win" | "super" | "meta" | "cmd" => {
                modifiers |= MOD_WIN;
                win = true;
            }
            other => {
                if key_vk.is_some() {
                    return Err(format!("Multiple primary keys in shortcut '{spec}'"));
                }
                key_vk = Some(parse_vk(other)?);
            }
        }
    }

    let vk = key_vk.ok_or_else(|| format!("Shortcut '{spec}' needs a primary key (e.g. Space)"))?;
    if modifiers == 0 {
        return Err(format!(
            "Shortcut '{spec}' should include a modifier (Ctrl, Shift, Alt, or Win)"
        ));
    }

    Ok(ParsedHotkey {
        modifiers,
        vk,
        ctrl,
        shift,
        alt,
        win,
    })
}

fn parse_vk(token: &str) -> Result<u32, String> {
    match token {
        "space" => Ok(0x20),
        "enter" | "return" => Ok(0x0D),
        "tab" => Ok(0x09),
        "esc" | "escape" => Ok(0x1B),
        "backspace" => Ok(0x08),
        "insert" => Ok(0x2D),
        "delete" | "del" => Ok(0x2E),
        "home" => Ok(0x24),
        "end" => Ok(0x23),
        "pageup" | "pgup" => Ok(0x21),
        "pagedown" | "pgdn" => Ok(0x22),
        "up" => Ok(0x26),
        "down" => Ok(0x28),
        "left" => Ok(0x25),
        "right" => Ok(0x27),
        "oem3" | "`" | "tilde" | "grave" => Ok(0xC0),
        "capslock" => Ok(0x14),
        "pause" => Ok(0x13),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0].to_ascii_uppercase();
            if b.is_ascii_uppercase() || b.is_ascii_digit() {
                Ok(b as u32)
            } else {
                Err(format!("Unsupported shortcut key '{token}'"))
            }
        }
        s if s.starts_with('f') => {
            let num: u32 = s[1..]
                .parse()
                .map_err(|_| format!("Unsupported shortcut key '{token}'"))?;
            if (1..=24).contains(&num) {
                Ok(0x70 + (num - 1))
            } else {
                Err(format!("Function key out of range: '{token}'"))
            }
        }
        _ => Err(format!("Unsupported shortcut key '{token}'")),
    }
}

impl EchoConfig {
    pub fn resolve_config_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let portable = dir.join("echo.toml");
                if portable.exists() {
                    return portable;
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            let local = cwd.join("echo.toml");
            if local.exists() {
                return local;
            }
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("Echo").join("config.toml");
        }
        PathBuf::from("echo.toml")
    }

    pub fn load_or_create() -> (Self, PathBuf) {
        let path = Self::resolve_config_path();
        let cfg = Self::load_from(&path).unwrap_or_else(|_| {
            let default_cfg = Self::default();
            let _ = default_cfg.save_to(&path);
            default_cfg
        });
        (cfg, path)
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        let content = fs::read_to_string(path).map_err(|e| format!("Read config failed: {e}"))?;
        toml::from_str(&content).map_err(|e| format!("Parse config failed: {e}"))
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("Create config dir failed: {e}"))?;
            }
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| format!("Serialize config failed: {e}"))?;
        let header = "# Echo Speech-to-Text Configuration\n\
                      # Every setting is explained in echo.example.toml.\n\n";
        fs::write(path, format!("{header}{body}"))
            .map_err(|e| format!("Write config failed: {e}"))
    }

    /// Use this model from now on, or whichever is added last. Returns whether that is news.
    pub fn use_model(&mut self, model: Option<&Path>) -> bool {
        let settings = &mut self.transcription;
        let path = model.map(|path| path.to_string_lossy().into_owned()).unwrap_or_default();
        let news = settings.local.model_path != path;
        settings.local.model_path = path;
        let elsewhere = !matches!(settings.provider, ProviderKind::Auto | ProviderKind::Local);
        if elsewhere {
            settings.provider = ProviderKind::Auto;
        }
        news || elsewhere
    }

    pub fn effective_language(&self) -> Option<String> {
        let trimmed = self.transcription.language.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    /// How loud speech has to be at least, in decibels below full scale. Hum and rumble are left
    /// out of that, which takes six decibels off most voices.
    pub fn faintest_speech(&self) -> f32 {
        20.0 * self.transcription.silence_rms_threshold.max(1e-6).log10() - 6.0
    }

    /// How many milliseconds of silence after speech trigger auto-stop, or `None` when disabled.
    pub fn auto_stop_silence_ms(&self) -> Option<u32> {
        if !self.general.auto_stop_on_silence {
            return None;
        }
        let secs = self.effective_auto_stop_seconds();
        Some((secs * 1000.0).round() as u32)
    }

    /// Configured auto-stop silence delay clamped to a safe range (1..=60 seconds).
    pub fn effective_auto_stop_seconds(&self) -> f32 {
        let secs = self.general.auto_stop_silence_seconds;
        if secs.is_finite() {
            secs.clamp(1.0, 60.0)
        } else {
            6.0
        }
    }

    /// Selected Windows microphone endpoint ID, or `None` to use the system default.
    pub fn effective_device_id(&self) -> Option<String> {
        let trimmed = self.audio.device_id.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    pub fn effective_prompt(&self) -> Option<String> {
        let trimmed = self.transcription.prompt.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_hotkeys() {
        let hk = parse_hotkey("Ctrl+Shift+Space").unwrap();
        assert!(hk.ctrl && hk.shift && !hk.alt && !hk.win);
        assert_eq!(hk.vk, 0x20);

        let hk2 = parse_hotkey("Alt+F8").unwrap();
        assert!(hk2.alt && !hk2.ctrl);
        assert_eq!(hk2.vk, 0x77);
    }

    #[test]
    fn rejects_invalid_hotkeys() {
        assert!(parse_hotkey("Space").is_err());
        assert!(parse_hotkey("Ctrl+Shift").is_err());
        assert!(parse_hotkey("Ctrl+UnknownKey").is_err());
    }

    #[test]
    fn roundtrips_default_config_toml() {
        let cfg = EchoConfig::default();
        let serialized = toml::to_string_pretty(&cfg).unwrap();
        let parsed: EchoConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.general.hotkey, "Ctrl+Shift+Space");
        assert_eq!(parsed.transcription.local.sleep_after_minutes, 10);
        assert_eq!(parsed.pill.bottom_offset_dip, 24);
    }

    #[test]
    fn the_example_shows_every_setting_as_it_is_by_default() {
        fn names(table: &toml::Table) -> Vec<String> {
            let inside = |(name, value): (&String, &toml::Value)| match value.as_table() {
                Some(table) => names(table).into_iter().map(|inner| format!("{name}.{inner}")).collect(),
                None => vec![name.clone()],
            };
            table.iter().flat_map(inside).collect()
        }
        let example = include_str!("../echo.example.toml");
        let text = |config: &EchoConfig| toml::to_string(config).unwrap();
        let default = text(&EchoConfig::default());
        assert_eq!(text(&toml::from_str(example).unwrap()), default);
        assert_eq!(names(&example.parse().unwrap()), names(&default.parse().unwrap()));
    }

    #[test]
    fn choosing_a_model_also_turns_it_on() {
        let mut config = EchoConfig::default();
        assert!(!config.use_model(None), "that is how it was already");
        config.transcription.provider = ProviderKind::Demo;
        assert!(config.use_model(None));
        assert_eq!(config.transcription.provider, ProviderKind::Auto);

        assert!(config.use_model(Some(Path::new(r"D:\Echo\models\v1"))));
        assert_eq!(config.transcription.local.model_path, r"D:\Echo\models\v1");
        config.transcription.provider = ProviderKind::Local;
        assert!(config.use_model(None), "a new one replaces the one that was chosen");
        assert_eq!(config.transcription.local.model_path, "");
        assert_eq!(config.transcription.provider, ProviderKind::Local);
    }

    #[test]
    fn auto_stop_timeout_is_opt_in_and_safely_clamped() {
        let mut cfg = EchoConfig::default();
        assert!(!cfg.general.auto_stop_on_silence);
        assert_eq!(cfg.auto_stop_silence_ms(), None);

        cfg.general.auto_stop_on_silence = true;
        assert_eq!(cfg.auto_stop_silence_ms(), Some(6_000));

        cfg.general.auto_stop_silence_seconds = 5.0;
        assert_eq!(cfg.auto_stop_silence_ms(), Some(5_000));

        cfg.general.auto_stop_silence_seconds = 0.0;
        assert_eq!(cfg.auto_stop_silence_ms(), Some(1_000));

        cfg.general.auto_stop_silence_seconds = f32::NAN;
        assert_eq!(cfg.auto_stop_silence_ms(), Some(6_000));

        cfg.general.auto_stop_silence_seconds = 999.0;
        assert_eq!(cfg.auto_stop_silence_ms(), Some(60_000));
    }

    #[test]
    fn settings_from_older_versions_still_load() {
        let old = r#"
            [general]
            hotkey = "Alt+F8"
            [transcription.local]
            model_path = 'D:\Models\Mine'
            python_path = ""
            runtime = "auto"
            port = 8765
            max_new_tokens = 4096
        "#;
        let cfg: EchoConfig = toml::from_str(old).unwrap();
        assert_eq!(cfg.general.hotkey, "Alt+F8");
        assert!(!cfg.general.auto_stop_on_silence);
        assert_eq!(cfg.general.auto_stop_silence_seconds, 6.0);
        assert_eq!(cfg.audio, AudioConfig::default());
        assert_eq!(cfg.transcription.local.model_path, r"D:\Models\Mine");
        assert!(cfg.transcription.local.auto_start);
    }
}
