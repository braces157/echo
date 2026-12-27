//! Runs a model on this computer with llama.cpp's server, which Echo starts, looks after and
//! stops. It is a program of its own, so trouble in it or in the graphics driver can never take
//! Echo down with it.

use crate::audio::{encode_pcm16_wav, TARGET_SAMPLE_RATE};
use crate::config::{LocalConfig, TimeoutsConfig};
use crate::provider::web::{Answer, Endpoint};
use crate::provider::{
    cancelled_error, repeats, shipped, ProviderError, ProviderStatus, TranscriptionProvider,
    TranscriptionRequest,
};
use serde::Deserialize;
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::net::TcpListener;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use windows::Wdk::Graphics::Direct3D::{
    D3DKMTSetProcessSchedulingPriorityClass, D3DKMT_SCHEDULINGPRIORITYCLASS_BELOW_NORMAL,
    D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

/// Room for what the engine has to keep in mind at once, not counting hints. Forty seconds of
/// padded sound take ~527 tokens, `known` text up to ~300, and answers up to 512.
const CONTEXT: usize = 1_536;
/// Minimum decode budget per request so 15–30 s prompts and dense technical/Vietnamese turns never
/// truncate mid-sentence (`>= 220` tokens verified for Qwen3-ASR 1.7B v6).
const MIN_MAX_TOKENS: u64 = 256;
/// Words the engine has written before are checked this many at a time instead of being worked
/// out one by one. With one more, graphics chips switch to a way of calculating that takes twice
/// as long. Questions are read that way in any case, so twice as many go along with each of them.
const AT_ONCE: usize = 7;

/// How often to look whether the engine is up.
const STEP: Duration = Duration::from_millis(30);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A converted model, which comes in two halves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    pub listens: PathBuf,
    pub writes: PathBuf,
}

impl Model {
    pub fn find(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Err(format!("Model not found: {}", path.display()));
        }
        let (folder, chosen) = if path.is_dir() {
            (path, None)
        } else {
            (path.parent().unwrap_or(path), Some(path.to_path_buf()))
        };
        let mut files: Vec<PathBuf> = fs::read_dir(folder)
            .map_err(|e| format!("Can't read {}: {e}", folder.display()))?
            .flatten()
            .map(|entry| entry.path())
            .collect();
        files.sort();

        let is_listener = |file: &Path| {
            let name = file.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
            name.contains("mmproj") || name.starts_with("audio")
        };
        let (listeners, writers): (Vec<PathBuf>, Vec<PathBuf>) = files
            .iter()
            .filter(|file| file.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")))
            .cloned()
            .partition(|file| is_listener(file));
        let has = |name: &str| files.iter().any(|file| file.ends_with(name));
        match (listeners.into_iter().next(), chosen.or(writers.into_iter().next())) {
            (Some(listens), Some(writes)) => Ok(Self { listens, writes }),
            (None, None) if has("config.json") || has("adapter_config.json") => {
                Err("This model has to be converted first: drop its folder on \"Add model.cmd\"".to_string())
            }
            (None, _) => Err(format!("The half that listens (audio*.gguf) is missing in {}", folder.display())),
            (_, None) => Err(format!("The half that writes (*.gguf) is missing in {}", folder.display())),
        }
    }
}

/// All models that have been added, by name.
pub fn models() -> Vec<PathBuf> {
    shipped("models").map(|folder| models_in(&folder)).unwrap_or_default()
}

/// The model that was added last, for when none has been chosen.
pub fn newest_model() -> Option<PathBuf> {
    newest(models())
}

fn models_in(folder: &Path) -> Vec<PathBuf> {
    // One that was not even given a folder of its own counts too.
    let inside = fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path());
    let mut models: Vec<PathBuf> = inside
        .filter(|path| path.is_dir())
        .chain([folder.to_path_buf()])
        .filter(|path| Model::find(path).is_ok())
        .collect();
    models.sort();
    models
}

fn newest(models: Vec<PathBuf>) -> Option<PathBuf> {
    models.into_iter().max_by_key(|model| fs::metadata(model).and_then(|m| m.modified()).ok())
}

/// A model goes by the name of its folder.
pub fn name_of(model: &Path) -> String {
    let folder = if model.is_file() { model.parent() } else { Some(model) };
    let name = folder.and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned());
    name.unwrap_or_else(|| "Qwen3-ASR 1.7B".to_string())
}

/// Windows ends everything in the job when the last handle to it closes, and that happens even
/// if Echo crashes. So the engine never stays behind holding on to its gigabytes.
struct Job(HANDLE);

unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    fn around(process: &Child) -> windows::core::Result<Self> {
        unsafe {
            let job = Self(CreateJobObjectW(None, None)?);
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )?;
            AssignProcessToJobObject(job.0, HANDLE(process.as_raw_handle()))?;
            Ok(job)
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// A running engine.
struct Engine {
    process: Mutex<Child>,
    _job: Option<Job>,
    chat: Endpoint,
    write: Endpoint,
    health: Endpoint,
    wake: Endpoint,
    /// The header that proves a request comes from Echo.
    key: String,
    log: PathBuf,
    ready: AtomicBool,
    warm: AtomicBool,
}

impl Engine {
    /// With `one_table`, words are looked up in the table they are chosen from, instead of in a copy
    /// of it that takes another quarter of a gigabyte.
    fn start(model: &Model, sleep_after: Duration, hints: usize, one_table: bool) -> Result<Self, String> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let program = shipped("engine").map(|folder| folder.join("llama-server.exe"));
        let program = program
            .filter(|program| program.is_file())
            .ok_or("engine\\llama-server.exe is missing next to Echo")?;
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .map_err(|e| format!("No port for the engine: {e}"))?
            .port();
        // Only Echo knows the key, so nothing else on this computer can use the engine.
        let random = || RandomState::new().hash_one(port);
        let key = format!("{:016x}{:016x}", random(), random());
        let log = log_file();
        let _ = fs::create_dir_all(log.parent().unwrap_or(&log));
        let output = File::create(&log).map_err(|e| format!("Can't write {}: {e}", log.display()))?;
        let errors = output.try_clone().map_err(|e| format!("Can't write {}: {e}", log.display()))?;

        let process = Command::new(&program)
            .arg("--model")
            .arg(&model.writes)
            .arg("--mmproj")
            .arg(&model.listens)
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .args(["--gpu-layers", "99", "--parallel", "1", "--ctx-size"])
            .arg((CONTEXT + hints / 2).to_string())
            // It remembers which word followed which, and suggests that whenever it fits again.
            .args(["--spec-type", "ngram-mod", "--spec-ngram-mod-n-match", "3"])
            .args(["--spec-ngram-mod-n-min", "1", "--spec-ngram-mod-n-max", &AT_ONCE.to_string()])
            // Without these it loads everything twice, to see whether it fits, and sets aside
            // half a gigabyte for longer recordings than it ever gets.
            .args(["--fit", "off", "--no-warmup", "--no-reasoning-preserve"])
            .args(["--cache-ram", "0", "--no-ui", "--no-slots", "--offline"])
            // Only problems. Otherwise the log would grow with everything that is said.
            .args(["--log-verbosity", "2"])
            .args(["--sleep-idle-seconds", &sleep_after.as_secs().max(1).to_string()])
            // The graphics chip does the work. Threads that wait for it have to sleep, or they
            // keep several processor cores busy with nothing.
            .args(["--threads", "4"])
            .args(if one_table { &["--override-tensor", "token_embd.weight=Vulkan0"][..] } else { &[] })
            .env("KMP_BLOCKTIME", "0")
            .env("LLAMA_API_KEY", &key)
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("The engine didn't start: {e}"))?;
        let server = Endpoint::new(&format!("http://127.0.0.1:{port}")).ok_or("Windows has no web client")?;
        Ok(Self {
            _job: Job::around(&process).ok(),
            process: Mutex::new(process),
            chat: server.at("/v1/chat/completions"),
            write: server.at("/completion"),
            health: server.at("/health"),
            wake: server.at("/tokenize"),
            key: format!("Authorization: Bearer {key}\r\nContent-Type: application/json\r\n"),
            log,
            ready: AtomicBool::new(false),
            warm: AtomicBool::new(false),
        })
    }

    fn has_ended(&self) -> bool {
        !matches!(lock(&self.process).try_wait(), Ok(None))
    }

    /// Whoever is waiting for an answer from it gets an error.
    fn stop(&self) {
        let mut process = lock(&self.process);
        let _ = process.kill();
        let _ = process.wait();
    }

    /// What went wrong, in the engine's own words.
    fn last_words(&self) -> String {
        let log = fs::read(&self.log).unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        let complaint = log.lines().rev().find(|line| {
            let line = line.to_ascii_lowercase();
            line.contains("error") || line.contains("failed")
        });
        format!("The engine stopped: {}", complaint.unwrap_or("see engine.log").trim())
    }

    fn status(&self) -> ProviderStatus {
        if self.has_ended() {
            return ProviderStatus::Failed(self.last_words());
        }
        if self.is_ready() && self.warm.load(Ordering::Acquire) {
            ProviderStatus::Ready
        } else {
            ProviderStatus::Loading
        }
    }

    /// Whether it has loaded the model and takes questions.
    fn is_ready(&self) -> bool {
        const PATIENCE: Duration = Duration::from_secs(2);

        if !self.ready.load(Ordering::Acquire) {
            let answer = self.health.send("", None, PATIENCE, PATIENCE);
            self.ready.fetch_or(answer.is_ok_and(|answer| answer.status == 200), Ordering::AcqRel);
        }
        self.ready.load(Ordering::Acquire)
    }

    /// Whether every other program goes first on the graphics chip, starting with whatever draws
    /// the screen. Windows takes no notice until the engine has got itself a place there.
    fn give_way(&self, to_others: bool) {
        let class = if to_others {
            D3DKMT_SCHEDULINGPRIORITYCLASS_BELOW_NORMAL
        } else {
            D3DKMT_SCHEDULINGPRIORITYCLASS_NORMAL
        };
        let process = HANDLE(lock(&self.process).as_raw_handle());
        let _ = unsafe { D3DKMTSetProcessSchedulingPriorityClass(process, class) };
    }

    /// Anything takes much longer the first time, because the graphics driver has to build a
    /// program for it. So have it do one of everything before anybody is waiting, and prime the
    /// prompt cache with the active vocabulary hints when configured.
    fn warm_up(&self, prompt: Option<&str>) {
        const SECOND: usize = TARGET_SAMPLE_RATE as usize;
        /// This much sound makes one token.
        const TOKEN: usize = SECOND * 8 / 100;
        const COUNTING: &str = "one two three four five six seven eight nine ten ";

        // Sound is listened to in windows of eight seconds, so this is less than one, and more.
        for seconds in [2, 10] {
            self.listen(seconds * SECOND, prompt);
        }
        // Everybody can go on counting, so every one of these is a suggestion that gets checked.
        // What is left after those that go along with the question is first one word, then two at
        // once, and so on.
        for suggested in 1..=AT_ONCE {
            if self.has_ended() {
                return;
            }
            self.write(&format!("{}one two three", COUNTING.repeat(3)), 2 * AT_ONCE + 1 + suggested + 1);
        }
        self.warm.store(true, Ordering::Release);

        // A very short sound, or the little that is left over behind a full window, makes one to
        // eight tokens, and each of those numbers has a program of its own. That is too rare to
        // keep anybody waiting for it; running them with `prompt` also leaves the system prompt
        // cached in the slot ready for the first dictation.
        for tokens in 1..=8 {
            if self.has_ended() {
                return;
            }
            self.listen(tokens * TOKEN - TOKEN / 2, prompt);
        }
    }

    /// Listen to so many samples of noise, just to have done it.
    fn listen(&self, samples: usize, prompt: Option<&str>) {
        let mut noise = 1u32;
        let sound: Vec<i16> = (0..samples)
            .map(|_| {
                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (noise >> 22) as i16 - 512
            })
            .collect();
        let request = TranscriptionRequest {
            wav_bytes: encode_pcm16_wav(&sound, TARGET_SAMPLE_RATE),
            prompt: prompt.map(str::to_string),
            ..Default::default()
        };
        let question = question(&request, None, "", false, 4);
        let _ = self.ask(&question, "", Duration::from_secs(60), &AtomicBool::new(false));
    }

    /// Go on from `text` for at most so many tokens, just to have done it.
    fn write(&self, text: &str, tokens: usize) {
        const PATIENCE: Duration = Duration::from_secs(60);

        let text = serde_json::Value::from(text);
        let task = format!("{{\"prompt\":{text},\"n_predict\":{tokens},\"temperature\":0}}");
        if let Ok(answer) = self.write.send(&self.key, Some(task.as_bytes()), PATIENCE, PATIENCE) {
            let _ = answer.read_all();
        }
    }

    /// The answer goes on right behind `start`, which is in the question already.
    fn ask(
        &self,
        question: &str,
        start: &str,
        patience: Duration,
        cancelled: &AtomicBool,
    ) -> Result<Said, ProviderError> {
        let answer = self.chat.send(&self.key, Some(question.as_bytes()), Duration::from_secs(2), patience)?;
        if answer.status != 200 {
            let code = answer.status;
            let said = answer.read_all().unwrap_or_default();
            return Err(ProviderError::new("Model failed", format!("The engine answered {code}: {said}"), true));
        }
        Said::follow(answer, start, cancelled)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

fn log_file() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from);
    base.join("Echo").join("engine.log")
}

/// What stands between the language and the text in an answer.
const TEXT: &str = "<asr_text>";

/// What Qwen3-ASR calls a language.
pub fn language_name(language: &str) -> Option<&'static str> {
    const LANGUAGES: [(&str, &str); 30] = [
        ("ar", "Arabic"), ("cs", "Czech"), ("da", "Danish"), ("de", "German"), ("el", "Greek"),
        ("en", "English"), ("es", "Spanish"), ("fa", "Persian"), ("fi", "Finnish"), ("fil", "Filipino"),
        ("fr", "French"), ("hi", "Hindi"), ("hu", "Hungarian"), ("id", "Indonesian"), ("it", "Italian"),
        ("ja", "Japanese"), ("ko", "Korean"), ("mk", "Macedonian"), ("ms", "Malay"), ("nl", "Dutch"),
        ("pl", "Polish"), ("pt", "Portuguese"), ("ro", "Romanian"), ("ru", "Russian"), ("sv", "Swedish"),
        ("th", "Thai"), ("tr", "Turkish"), ("vi", "Vietnamese"), ("yue", "Cantonese"), ("zh", "Chinese"),
    ];
    let code = language.split(['-', '_']).next().unwrap_or_default();
    LANGUAGES
        .iter()
        .find(|(short, name)| short.eq_ignore_ascii_case(code) || name.eq_ignore_ascii_case(language))
        .map(|&(_, name)| name)
}

/// The request for the text of a clip in this `language`, which begins with `start`. If it is
/// `careful`, words that keep coming back get less and less likely.
///
/// The model writes `language English<asr_text>` in front of the text, so knowing the language saves
/// the time for that as well. If it has to find out, it still gets the first word of it: one that was
/// always told the language during its training may have forgotten that anything comes first.
fn question(request: &TranscriptionRequest, language: Option<&str>, start: &str, careful: bool, most_tokens: u64) -> String {
    let quoted = |text: &str| serde_json::Value::from(text).to_string();
    let mut body = String::with_capacity(request.wav_bytes.len() * 4 / 3 + 1_024);
    body.push_str("{\"messages\":[");
    if let Some(hints) = &request.prompt {
        body.push_str(&format!("{{\"role\":\"system\",\"content\":{}}},", quoted(hints)));
    }
    body.push_str("{\"role\":\"user\",\"content\":[{\"type\":\"input_audio\",\"input_audio\":{\"format\":\"wav\",\"data\":\"");
    push_base64(&mut body, &request.wav_bytes);
    body.push_str("\"}}]}");
    let begins = match language {
        Some(language) => format!("language {language}{TEXT}{start}"),
        None => "language".to_string(),
    };
    body.push_str(&format!(",{{\"role\":\"assistant\",\"content\":{}}}]", quoted(&begins)));
    body.push_str(",\"continue_final_message\":true,\"add_generation_prompt\":false,\"reasoning_format\":\"none\"");
    if careful {
        body.push_str(",\"frequency_penalty\":0.6,\"repeat_last_n\":64");
    }
    body.push_str(&format!(",\"temperature\":0,\"max_tokens\":{most_tokens},\"stream\":true}}"));
    body
}

fn push_base64(text: &mut String, bytes: &[u8]) {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    for chunk in bytes.chunks(3) {
        let group = (0..3).fold(0u32, |group, i| group << 8 | u32::from(*chunk.get(i).unwrap_or(&0)));
        for digit in 0..4 {
            text.push(if digit <= chunk.len() {
                DIGITS[(group >> (18 - 6 * digit)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
}

/// What the model has written.
#[derive(Debug, Default, PartialEq, Eq)]
struct Said {
    text: String,
    language: Option<&'static str>,
    /// It kept repeating itself and was stopped.
    stuck: bool,
}

#[derive(Deserialize)]
struct Event {
    #[serde(default)]
    choices: Vec<Choice>,
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
}

#[derive(Deserialize, Default)]
struct Delta {
    content: Option<String>,
}

impl Said {
    /// Read along while the model writes, and hang up as soon as it gets stuck.
    fn follow(mut answer: Answer, start: &str, cancelled: &AtomicBool) -> Result<Self, ProviderError> {
        let mut said = Self::default();
        let mut bytes = Vec::new();
        let mut read = 0;
        while answer.read_more(&mut bytes)? {
            if cancelled.load(Ordering::Acquire) {
                return Err(cancelled_error());
            }
            while let Some(length) = bytes[read..].iter().position(|&byte| byte == b'\n') {
                let line = &bytes[read..read + length];
                read += length + 1;
                let Some(event) = line.strip_prefix(b"data: ") else {
                    continue;
                };
                let Ok(event) = serde_json::from_slice::<Event>(event) else {
                    continue; // The closing [DONE]
                };
                if let Some(error) = event.error {
                    return Err(ProviderError::new("Model failed", error.to_string(), true));
                }
                for Choice { delta } in event.choices {
                    said.text.push_str(&delta.content.unwrap_or_default());
                }
            }
            // It may have been at it before.
            if !said.text.is_empty() && repeats::is_stuck(&format!("{start}{}", said.text)) {
                said.stuck = true;
                break;
            }
        }
        // If it had to find out the language, that comes first.
        if let Some((language, text)) = said.text.split_once(TEXT) {
            let trimmed = language.trim();
            let cleaned = trimmed.strip_prefix("language ").map_or(trimmed, str::trim);
            said.language = language_name(cleaned);
            said.text = text.to_string();
        }
        Ok(said)
    }
}

pub struct EngineProvider {
    config: LocalConfig,
    timeouts: TimeoutsConfig,
    /// Where the model is, if there is one.
    model: Option<PathBuf>,
    /// Vocabulary hints that come with every question (also primed during warm-up).
    prompt: Option<String>,
    engine: Mutex<Option<Arc<Engine>>>,
    /// What the last answer was in.
    language: Mutex<Option<&'static str>>,
    /// Language resolved for a specific request id, so unrelated dictations never bleed together.
    detected_language: Mutex<(u64, Option<&'static str>)>,
    /// Last request id where the model entered a repetition loop.
    last_stuck_request: AtomicU64,
    /// Why there is no engine.
    problem: Mutex<Option<String>>,
    /// Without a graphics chip there is nowhere to keep the only word table.
    two_tables: AtomicBool,
    /// Echo has moved on to something else, so the engine must not be started again.
    retired: AtomicBool,
}

impl EngineProvider {
    pub fn new(config: LocalConfig, timeouts: TimeoutsConfig, prompt: Option<String>) -> Self {
        let chosen = config.model_path.trim();
        Self {
            model: if chosen.is_empty() { newest_model() } else { Some(PathBuf::from(chosen)) },
            config,
            timeouts,
            prompt,
            engine: Mutex::new(None),
            language: Mutex::new(None),
            detected_language: Mutex::new((u64::MAX, None)),
            last_stuck_request: AtomicU64::new(u64::MAX),
            problem: Mutex::new(None),
            two_tables: AtomicBool::new(false),
            retired: AtomicBool::new(false),
        }
    }

    fn model(&self) -> Result<Model, String> {
        Model::find(self.model.as_ref().ok_or("No model yet: drop its folder on \"Add model.cmd\"")?)
    }

    /// It ended before it was ready, but there is another way to start it.
    fn starts_over(&self, engine: &Engine) -> bool {
        engine.has_ended() && !engine.ready.load(Ordering::Acquire) && !self.two_tables.load(Ordering::Acquire)
    }

    /// The running engine, started if there is none.
    fn engine(&self) -> Result<Arc<Engine>, String> {
        let mut engine = lock(&self.engine);
        if self.retired.load(Ordering::Acquire) {
            return Err("Echo has switched to another engine".to_string());
        }
        if let Some(running) = engine.as_ref().filter(|engine| !engine.has_ended()) {
            return Ok(Arc::clone(running));
        }
        if engine.take().is_some_and(|ended| self.starts_over(&ended)) {
            self.two_tables.store(true, Ordering::Release);
        }
        let sleep_after = Duration::from_secs(u64::from(self.config.sleep_after_minutes) * 60);
        let one_table = !self.two_tables.load(Ordering::Acquire);
        let hints = self.prompt.as_deref().map_or(0, str::len);
        let started = self.model().and_then(|model| Engine::start(&model, sleep_after, hints, one_table)).map(Arc::new);
        *lock(&self.problem) = started.as_ref().err().cloned();
        engine.clone_from(&started.as_ref().ok().cloned());
        if let Ok(new) = started.clone() {
            let prompt = self.prompt.clone();
            thread::spawn(move || {
                while !new.is_ready() {
                    if new.has_ended() {
                        return;
                    }
                    thread::sleep(STEP);
                }
                new.give_way(true);
                new.warm_up(prompt.as_deref());
            });
        }
        started
    }

    /// An engine that can take a question.
    fn ready_engine(&self, cancelled: &AtomicBool) -> Result<Arc<Engine>, ProviderError> {
        let start = || self.engine().map_err(|problem| ProviderError::new("No model", problem, false));
        let mut engine = start()?;
        let deadline = Instant::now() + Duration::from_millis(self.timeouts.startup_ms);
        while !engine.is_ready() {
            if cancelled.load(Ordering::Acquire) {
                return Err(cancelled_error());
            }
            if engine.has_ended() {
                let replaced = lock(&self.engine).as_ref().is_some_and(|other| !Arc::ptr_eq(other, &engine));
                if !replaced && !self.starts_over(&engine) {
                    return Err(ProviderError::new("Model failed", engine.last_words(), false));
                }
                engine = start()?;
                continue;
            }
            if Instant::now() > deadline {
                return Err(ProviderError::new("Model took too long", "The engine never got ready", true));
            }
            thread::sleep(STEP);
        }
        Ok(engine)
    }

    fn ask(&self, request: &TranscriptionRequest, cancelled: &AtomicBool) -> Result<Said, ProviderError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(cancelled_error());
        }
        let engine = self.ready_engine(cancelled)?;
        if cancelled.load(Ordering::Acquire) {
            return Err(cancelled_error());
        }
        let patience = Duration::from_millis(self.timeouts.inference_ms.max(1_000));
        // Nobody says more than this, but a model that has lost the thread might; keep at least
        // MIN_MAX_TOKENS so 15–30 s prompts and dense technical turns never clip mid-sentence.
        let most_tokens = (32 + request.duration_ms * 12 / 1000).max(MIN_MAX_TOKENS);
        let ask = |language: Option<&str>, start: &str, careful: bool| {
            engine.ask(&question(request, language, start, careful, most_tokens), start, patience, cancelled)
        };
        let mut language = request.language.as_deref().and_then(language_name);
        if language.is_none() && !request.known.is_empty() {
            // Going on with a text only works in a language, and that is still the same.
            let (id, detected) = *lock(&self.detected_language);
            language = (id == request.request_id)
                .then_some(detected)
                .flatten()
                .or_else(|| *lock(&self.language))
                .or(Some("English"));
        }

        let said = ask(language, &request.known, false)?;
        if !said.stuck {
            return Ok(said);
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(cancelled_error());
        }
        self.last_stuck_request.store(request.request_id, Ordering::Release);
        // It got stuck on a hesitation. The words after it come back if it is made to move on.
        let so_far = repeats::squash(&said.text);
        let language = language.or(said.language).or(Some("English"));
        let again = ask(language, &format!("{}{so_far}", request.known), true)?;
        // The answer leaves out what the question already contained.
        let text = if again.stuck { so_far } else { so_far + &again.text };
        Ok(Said { text, ..said })
    }
}

impl TranscriptionProvider for EngineProvider {
    fn display_name(&self) -> String {
        name_of(self.model.as_deref().unwrap_or(Path::new("")))
    }

    fn works_ahead(&self) -> bool {
        true
    }

    fn status(&self) -> ProviderStatus {
        let engine = lock(&self.engine).clone();
        match engine {
            Some(engine) if self.starts_over(&engine) => ProviderStatus::Starting,
            Some(engine) => engine.status(),
            None => match lock(&self.problem).clone() {
                Some(problem) => ProviderStatus::Failed(problem),
                None if self.config.auto_start => ProviderStatus::Starting,
                None => ProviderStatus::Ready,
            },
        }
    }

    fn start(&self) {
        if self.config.auto_start {
            let _ = self.ready_engine(&AtomicBool::new(false));
        }
    }

    fn prepare(&self) {
        const PATIENCE: Duration = Duration::from_secs(60);

        let Ok(engine) = self.engine() else {
            return;
        };
        engine.give_way(true);
        // Any question wakes it up, and this one takes no time to answer.
        if engine.warm.load(Ordering::Acquire) {
            let _ = engine.wake.send(&engine.key, Some(b"{\"content\":\"\"}"), PATIENCE, PATIENCE);
        }
    }

    fn hurry(&self) {
        // This comes from the pill, which can't wait for an engine that is only just being started.
        if let Some(engine) = self.engine.try_lock().ok().and_then(|engine| engine.clone()) {
            engine.give_way(false);
        }
    }

    fn transcribe(
        &self,
        request: &TranscriptionRequest,
        cancelled: &Arc<AtomicBool>,
    ) -> Result<String, ProviderError> {
        let mut said = self.ask(request, cancelled);
        // A graphics driver that resets takes the engine with it. A new one can take over.
        if said.is_err() && !cancelled.load(Ordering::Acquire) {
            let ended = lock(&self.engine).as_ref().is_some_and(|engine| engine.has_ended());
            if ended {
                said = self.ask(request, cancelled);
            }
        }
        let said = said?;
        if cancelled.load(Ordering::Acquire) {
            return Err(cancelled_error());
        }
        // It only mentions the language if it had to find out.
        let explicit = said.language.or(request.language.as_deref().and_then(language_name));
        if let Some(language) = explicit {
            *lock(&self.language) = Some(language);
        }
        if let Some(language) = explicit.or_else(|| (!request.known.is_empty()).then(|| *lock(&self.language)).flatten()) {
            *lock(&self.detected_language) = (request.request_id, Some(language));
        }
        let text = if request.known.is_empty() { said.text.trim() } else { said.text.trim_end() };
        let squashed = repeats::squash(text);
        if squashed != text {
            self.last_stuck_request.store(request.request_id, Ordering::Release);
        }
        Ok(squashed)
    }

    fn detected_language(&self, request_id: u64) -> Option<String> {
        let (id, language) = *lock(&self.detected_language);
        (id == request_id).then_some(language).flatten().map(str::to_string)
    }

    fn was_stuck(&self, request_id: u64) -> bool {
        self.last_stuck_request.load(Ordering::Acquire) == request_id
    }

    fn shutdown(&self) {
        self.retired.store(true, Ordering::Release);
        // Giving back gigabytes takes a moment, and nobody has to wait for it.
        if let Some(engine) = lock(&self.engine).take() {
            thread::spawn(move || engine.stop());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::test_server::{read_request, say, say_more, serve, STREAM};
    use serde_json::{json, Value};
    use std::io::Write;
    use std::sync::mpsc;

    /// An engine whose answers come from a test server.
    fn engine_at(port: u16) -> Engine {
        let server = Endpoint::new(&format!("http://127.0.0.1:{port}")).unwrap();
        let process = Command::new("ping").args(["-n", "60", "127.0.0.1"]).stdout(Stdio::null()).spawn().unwrap();
        Engine {
            _job: Job::around(&process).ok(),
            process: Mutex::new(process),
            chat: server.at("/v1/chat/completions"),
            write: server.at("/completion"),
            health: server.at("/health"),
            wake: server.at("/tokenize"),
            key: "Authorization: Bearer secret\r\n".to_string(),
            log: PathBuf::new(),
            ready: AtomicBool::new(true),
            warm: AtomicBool::new(true),
        }
    }

    fn provider_at(port: u16) -> EngineProvider {
        let provider = EngineProvider::new(LocalConfig::default(), TimeoutsConfig::default(), None);
        *lock(&provider.engine) = Some(Arc::new(engine_at(port)));
        provider
    }

    fn clip() -> TranscriptionRequest {
        TranscriptionRequest {
            wav_bytes: encode_pcm16_wav(&[1, -2, 300, 4], TARGET_SAMPLE_RATE),
            duration_ms: 10_000,
            language: Some("en".into()),
            prompt: Some("Say \"Echo\"".into()),
            ..Default::default()
        }
    }

    fn write(stream: &mut std::net::TcpStream, text: &str) -> std::io::Result<()> {
        say_more(stream, &json!({"choices": [{"index": 0, "delta": {"content": text}}]}).to_string())
    }

    fn body(request: &[u8]) -> Value {
        let start = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        serde_json::from_slice(&request[start..]).unwrap()
    }

    #[test]
    fn both_halves_of_a_model_are_found() {
        let folder = std::env::temp_dir().join(format!("echo_model_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let model = folder.join("mine");
        fs::create_dir_all(&model).unwrap();
        let problem = |path: &Path| Model::find(path).unwrap_err();
        assert!(problem(&folder.join("nowhere")).contains("not found"));
        assert_eq!(models_in(&folder), [] as [PathBuf; 0]);

        fs::write(model.join("config.json"), "{}").unwrap();
        assert!(problem(&model).contains("Add model.cmd"));
        fs::write(model.join("text.gguf"), "").unwrap();
        assert!(problem(&model).contains("half that listens"));
        fs::write(model.join("audio.gguf"), "").unwrap();
        let halves = Model { listens: model.join("audio.gguf"), writes: model.join("text.gguf") };
        assert_eq!(Model::find(&model).unwrap(), halves);
        assert_eq!(Model::find(&model.join("text.gguf")).unwrap(), halves);
        fs::rename(model.join("audio.gguf"), model.join("My-Model-mmproj-f16.GGUF")).unwrap();
        assert!(Model::find(&model).unwrap().listens.ends_with("My-Model-mmproj-f16.GGUF"));
        assert_eq!(models_in(&folder), std::slice::from_ref(&model));

        // The last one added is used, whatever it is called.
        thread::sleep(Duration::from_millis(20));
        let newer = folder.join("another");
        fs::create_dir_all(&newer).unwrap();
        fs::write(newer.join("text.gguf"), "").unwrap();
        fs::write(newer.join("audio.gguf"), "").unwrap();
        assert_eq!(models_in(&folder), [newer.clone(), model.clone()]);
        assert_eq!(newest(models_in(&folder)), Some(newer.clone()));
        assert_eq!((name_of(&newer), name_of(&newer.join("text.gguf"))), ("another".into(), "another".into()));
        assert_eq!(name_of(Path::new("")), "Qwen3-ASR 1.7B");
        // Dropped in without a folder of its own.
        fs::write(folder.join("text.gguf"), "").unwrap();
        fs::write(folder.join("mmproj.gguf"), "").unwrap();
        assert_eq!(models_in(&folder), [folder.clone(), newer, model]);
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn questions_say_what_is_known_and_carry_the_sound() {
        let asked: Value = serde_json::from_str(&question(&clip(), Some("English"), "one two", false, 50)).unwrap();
        let messages = asked["messages"].as_array().unwrap();
        assert_eq!(messages[0], json!({"role": "system", "content": "Say \"Echo\""}));
        assert_eq!(messages[1]["content"][0]["input_audio"]["format"], "wav");
        assert_eq!(messages[2], json!({"role": "assistant", "content": "language English<asr_text>one two"}));
        assert_eq!((&asked["continue_final_message"], &asked["max_tokens"]), (&json!(true), &json!(50)));
        assert_eq!(asked.get("frequency_penalty"), None);

        // The model works out the language by itself, but it is told to begin with that.
        let open = TranscriptionRequest { language: None, prompt: None, ..clip() };
        let asked: Value = serde_json::from_str(&question(&open, None, "", true, 50)).unwrap();
        assert_eq!(asked["messages"].as_array().unwrap().len(), 2);
        assert_eq!(asked["messages"][1], json!({"role": "assistant", "content": "language"}));
        assert_eq!(asked["frequency_penalty"], 0.6);
    }

    #[test]
    fn sound_is_encoded_the_way_everybody_does() {
        for (bytes, expected) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            let mut text = String::new();
            push_base64(&mut text, bytes.as_bytes());
            assert_eq!(text, expected);
        }
        let mut text = String::new();
        push_base64(&mut text, &[0xFB, 0xEF, 0xFF, 0x00]);
        assert_eq!(text, "++//AA==");
    }

    #[test]
    fn languages_are_known_by_code_and_by_name() {
        for language in ["en", "EN-us", "English", "english"] {
            assert_eq!(language_name(language), Some("English"));
        }
        assert_eq!(language_name("vi"), Some("Vietnamese"));
        assert_eq!(language_name("auto"), None);
    }

    #[test]
    fn an_answer_is_put_together_as_it_arrives() {
        let (port, server) = serve(|stream| {
            stream.write_all(STREAM).unwrap();
            say_more(stream, r#"{"choices":[{"delta":{"role":"assistant","content":null}}]}"#).unwrap();
            for word in [" Viet", "namese", "<asr_", "text>", " Xin", " chào", "!"] {
                write(stream, word).unwrap();
            }
            say_more(stream, r#"{"choices":[],"timings":{}}"#).unwrap();
            say_more(stream, "[DONE]").unwrap();
            stream.write_all(b"0\r\n\r\n").unwrap();
        });
        let open = TranscriptionRequest { request_id: 42, language: None, ..clip() };
        let provider = provider_at(port);
        assert_eq!(provider.transcribe(&open, &Arc::default()).unwrap(), "Xin chào!");
        assert_eq!(*lock(&provider.language), Some("Vietnamese"));
        assert_eq!(provider.detected_language(42).as_deref(), Some("Vietnamese"));
        assert_eq!(provider.detected_language(43), None);
        assert!(!provider.was_stuck(42));
        let request = server.join().unwrap();
        assert!(request.starts_with(b"POST /v1/chat/completions "));
        assert!(String::from_utf8_lossy(&request).contains("Authorization: Bearer secret"));
        assert_eq!(body(&request)["max_tokens"], MIN_MAX_TOKENS);

        // Long clips (e.g. 25 s) scale above the floor so they never truncate.
        let (port2, server2) = serve(|stream| {
            stream.write_all(STREAM).unwrap();
            write(stream, " English<asr_text>Long prompt.").unwrap();
            stream.write_all(b"0\r\n\r\n").unwrap();
        });
        let long_req = TranscriptionRequest { duration_ms: 25_000, language: None, ..clip() };
        assert_eq!(provider_at(port2).transcribe(&long_req, &Arc::default()).unwrap(), "Long prompt.");
        assert_eq!(body(&server2.join().unwrap())["max_tokens"], 332);
    }

    #[test]
    fn a_model_that_forgets_to_name_the_language_is_understood_all_the_same() {
        let (port, server) = serve(|stream| {
            stream.write_all(STREAM).unwrap();
            write(stream, " It was still a fish trap.").unwrap();
            stream.write_all(b"0\r\n\r\n").unwrap();
        });
        let provider = provider_at(port);
        let open = TranscriptionRequest { language: None, ..clip() };
        assert_eq!(provider.transcribe(&open, &Arc::default()).unwrap(), "It was still a fish trap.");
        assert_eq!(*lock(&provider.language), None);
        server.join().unwrap();
    }

    #[test]
    fn a_stuck_model_is_stopped_and_made_to_move_on() {
        let stuck = |begins: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = thread::spawn(move || {
                let (mut first, _) = listener.accept().unwrap();
                read_request(&mut first);
                first.write_all(STREAM).unwrap();
                write(&mut first, begins).unwrap();
                let written = (0..500).take_while(|_| {
                    thread::sleep(Duration::from_millis(5));
                    write(&mut first, " uh").is_ok()
                });
                let written = written.count();
                let (mut second, _) = listener.accept().unwrap();
                let asked = body(&read_request(&mut second));
                second.write_all(STREAM).unwrap();
                write(&mut second, " I would say so").unwrap();
                second.write_all(b"0\r\n\r\n").unwrap();
                (written, asked)
            });
            (port, server)
        };
        let (port, server) = stuck(" well");
        let provider = provider_at(port);
        let req = TranscriptionRequest { request_id: 9, ..clip() };
        let text = provider.transcribe(&req, &Arc::default()).unwrap();
        // The second answer goes on where the first was stopped.
        assert_eq!(text, "well uh I would say so");
        assert!(provider.was_stuck(9));
        assert!(!provider.was_stuck(10));
        let (written, asked) = server.join().unwrap();
        assert!((9..100).contains(&written), "the model went on for {written} words");
        assert_eq!(asked["messages"][2]["content"], "language English<asr_text> well uh");
        assert_eq!(asked["frequency_penalty"], 0.6);

        // What was known before counts as well, or it would go on a little with every answer.
        let (port, server) = stuck(" uh");
        let known = TranscriptionRequest { known: "well uh uh uh uh uh".into(), ..clip() };
        let text = provider_at(port).transcribe(&known, &Arc::default()).unwrap();
        assert!(text.starts_with(" uh ") && text.ends_with(" uh I would say so"), "{text}");
        assert!((5..9).contains(&text.matches(" uh").count()), "{text}");
        assert_eq!(server.join().unwrap().1["frequency_penalty"], 0.6);
    }

    #[test]
    fn a_part_goes_on_where_and_how_the_one_before_it_ended() {
        for (last, language) in [(Some("Vietnamese"), "Vietnamese"), (None, "English")] {
            let (port, server) = serve(|stream| {
                stream.write_all(STREAM).unwrap();
                write(stream, " các bạn. ").unwrap();
                stream.write_all(b"0\r\n\r\n").unwrap();
            });
            let provider = provider_at(port);
            *lock(&provider.language) = last;
            let request = TranscriptionRequest { language: None, known: "Xin chào".into(), ..clip() };
            // The space in front belongs to the text.
            assert_eq!(provider.transcribe(&request, &Arc::default()).unwrap(), " các bạn.");
            let start = format!("language {language}<asr_text>Xin chào");
            assert_eq!(body(&server.join().unwrap())["messages"][2]["content"], start);
            assert_eq!(*lock(&provider.language), last);
        }
    }

    #[test]
    fn warming_up_covers_sounds_and_suggestions_of_every_length() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let mut asked = Vec::new();
            for _ in 0..2 + AT_ONCE + 8 {
                let (mut stream, _) = listener.accept().unwrap();
                asked.push(body(&read_request(&mut stream)));
                say(&mut stream, "200 OK", "{}");
            }
            asked
        });
        let engine = engine_at(port);
        engine.warm.store(false, Ordering::Relaxed);
        assert_eq!(engine.status(), ProviderStatus::Loading);
        engine.warm_up(None);
        assert_eq!(engine.status(), ProviderStatus::Ready);
        let asked = server.join().unwrap();
        let (counting, sounds): (Vec<Value>, Vec<Value>) =
            asked.into_iter().partition(|task| task.get("n_predict").is_some());
        let lengths: Vec<u64> = counting.iter().map(|task| task["n_predict"].as_u64().unwrap()).collect();
        assert_eq!(lengths, [17, 18, 19, 20, 21, 22, 23]);
        let milliseconds = |question: &Value| {
            let sound = question["messages"][0]["content"][0]["input_audio"]["data"].as_str().unwrap();
            (sound.len() * 3 / 4 - 44) / 32
        };
        let lengths: Vec<usize> = sounds.iter().map(milliseconds).collect();
        assert_eq!(lengths, [2_000, 10_000, 40, 120, 200, 280, 360, 440, 520, 600]);
    }

    #[test]
    fn warming_up_primes_configured_vocabulary_hints() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let mut asked = Vec::new();
            for _ in 0..2 + AT_ONCE + 8 {
                let (mut stream, _) = listener.accept().unwrap();
                asked.push(body(&read_request(&mut stream)));
                say(&mut stream, "200 OK", "{}");
            }
            asked
        });
        let engine = engine_at(port);
        engine.warm_up(Some("T3 Code, Echo, subagent"));
        let asked = server.join().unwrap();
        let audio_reqs: Vec<&Value> = asked.iter().filter(|t| t.get("messages").is_some()).collect();
        assert_eq!(audio_reqs.len(), 10);
        for req in audio_reqs {
            assert_eq!(req["messages"][0], json!({"role": "system", "content": "T3 Code, Echo, subagent"}));
        }
    }

    #[test]
    fn cancelled_request_returns_immediately_without_mutating_language() {
        let provider = provider_at(1);
        *lock(&provider.language) = Some("Vietnamese");
        let cancelled = Arc::new(AtomicBool::new(true));
        let req = TranscriptionRequest { request_id: 99, language: Some("en".into()), ..clip() };
        let err = provider.transcribe(&req, &cancelled).unwrap_err();
        assert_eq!(err.short_message, "Cancelled");
        assert_eq!(*lock(&provider.language), Some("Vietnamese"));
        assert_eq!(provider.detected_language(99), None);
    }

    #[test]
    fn an_engine_that_never_gets_going_is_started_another_way() {
        let provider = provider_at(1);
        let engine = lock(&provider.engine).clone().unwrap();
        engine.stop();
        // One that has worked before is started again just as it was.
        assert!(matches!(provider.status(), ProviderStatus::Failed(_)));
        assert!(!provider.starts_over(&engine));
        engine.ready.store(false, Ordering::Relaxed);
        assert_eq!(provider.status(), ProviderStatus::Starting);
        // There is no model here, so that is where it ends.
        assert!(provider.engine().is_err());
        assert!(provider.two_tables.load(Ordering::Relaxed) && !provider.starts_over(&engine));
    }

    #[test]
    fn nothing_waits_for_a_running_transcription() {
        let (asked, begun) = mpsc::channel();
        let (port, _server) = serve(move |_| {
            asked.send(()).unwrap();
            thread::sleep(Duration::from_secs(5));
        });
        let provider = Arc::new(provider_at(port));
        let worker = Arc::clone(&provider);
        thread::spawn(move || worker.transcribe(&clip(), &Arc::default()).is_ok());
        begun.recv_timeout(Duration::from_secs(5)).expect("transcription started");

        let start = Instant::now();
        assert_eq!(provider.status(), ProviderStatus::Ready);
        provider.shutdown();
        assert!(start.elapsed() < Duration::from_millis(500), "blocked for {:?}", start.elapsed());
        // Once let go of, it stays that way.
        assert!(provider.transcribe(&clip(), &Arc::default()).is_err());
    }

    #[test]
    fn refusals_are_passed_on() {
        let (port, _server) = serve(|stream| say(stream, "400 Bad Request", r#"{"error":"too long"}"#));
        let problem = provider_at(port).transcribe(&clip(), &Arc::default()).unwrap_err();
        assert_eq!(problem.short_message, "Model failed");
        assert!(problem.detail.contains("400") && problem.detail.contains("too long"), "{}", problem.detail);
    }
}
