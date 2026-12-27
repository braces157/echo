//! Adds a trained model to Echo. Whatever comes out of training can be dropped on this: a whole
//! model, an adapter, the archive either came in, or files that are converted already.

mod convert;
mod gguf;
mod weights;

use crate::audio::TARGET_SAMPLE_RATE;
use crate::config::{EchoConfig, LocalConfig, TimeoutsConfig};
use crate::provider::engine::{EngineProvider, Model};
use crate::provider::{shipped, ProviderStatus, TranscriptionProvider, TranscriptionRequest};
use crate::win32::tell_echo_about_new_model;
use convert::Config;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{self, Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use weights::{Adapter, Weights};
use windows::Win32::System::Console::GetConsoleProcessList;
use windows::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn run() -> ExitCode {
    // It keeps every processor core busy for a while. Whatever else is going on comes first.
    let _ = unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };
    println!("\n  Add a model to Echo\n");
    let options = parse_args(std::env::args_os().skip(1));
    let mut dropped = options.paths;
    if dropped.is_empty() {
        dropped.extend(ask("Drop the folder or zip file of your model here, then press Enter:"));
    }
    let result = match dropped.first() {
        Some(_) => add(&dropped, options.name.as_deref(), &options.quant, options.audio_f16),
        None => Err("Nothing was dropped.".to_string()),
    };
    if let Err(problem) = &result {
        println!("\n  That didn't work. {problem}");
    }
    // Opened by a double click, the window would be gone before anybody could read this.
    if unsafe { GetConsoleProcessList(&mut [0; 2]) } == 1 {
        ask("Press Enter to close this.");
    }
    if result.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[derive(Debug, PartialEq, Eq)]
struct CliOptions {
    name: Option<String>,
    quant: String,
    audio_f16: bool,
    paths: Vec<PathBuf>,
}

fn parse_args(args: impl IntoIterator<Item = std::ffi::OsString>) -> CliOptions {
    let mut name = None;
    let mut quant = "Q5_K_M".to_string();
    let mut audio_f16 = false;
    let mut paths = Vec::new();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg == "--name" {
            if let Some(value) = iter.next() {
                let value = value.to_string_lossy().trim().to_string();
                if !value.is_empty() {
                    name = Some(value);
                }
            }
        } else if arg == "--quant" {
            if let Some(value) = iter.next() {
                let value = value.to_string_lossy().trim().to_ascii_uppercase();
                if !value.is_empty() {
                    quant = value;
                }
            }
        } else if arg == "--audio-f16" {
            audio_f16 = true;
        } else {
            paths.push(PathBuf::from(arg));
        }
    }
    CliOptions { name, quant, audio_f16, paths }
}

/// Dropping something on the window types its path, in quotes if there are spaces in it.
fn ask(what: &str) -> Option<PathBuf> {
    print!("\n  {what}\n  > ");
    let _ = io::stdout().flush();
    let mut line = String::new();
    io::stdin().read_line(&mut line).ok()?;
    let path = line.trim().trim_matches('"').trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// Something that takes a while, and how far it has got.
struct Step {
    name: &'static str,
    started: Instant,
    percent: AtomicU32,
}

impl Step {
    fn start(name: &'static str) -> Self {
        let step = Self { name, started: Instant::now(), percent: AtomicU32::new(0) };
        step.show("");
        step
    }

    fn show(&self, state: &str) {
        print!("\r  {:<24}{state:<8}", self.name);
        let _ = io::stdout().flush();
    }

    fn progress(&self, done: f32) {
        let percent = (done * 100.0) as u32;
        if self.percent.fetch_max(percent, Ordering::Relaxed) < percent {
            self.show(&format!("{percent}%"));
        }
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        self.show(&format!("{:.0} s", self.started.elapsed().as_secs_f32().max(1.0)));
        println!();
    }
}

/// What can be found in a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    /// A whole model.
    Whole(PathBuf),
    /// Only what training changed about one.
    Adapter(PathBuf),
    /// Both halves, ready to run.
    Converted(PathBuf),
}

impl Found {
    fn in_folder(folder: &Path) -> Option<Self> {
        let holds = |extension: &str| {
            fs::read_dir(folder).is_ok_and(|files| files.flatten().any(|file| has_extension(&file.path(), &[extension])))
        };
        let folder_path = folder.to_path_buf();
        if folder.join("adapter_config.json").exists() {
            Some(Self::Adapter(folder_path))
        } else if folder.join("config.json").exists() && holds("safetensors") {
            Some(Self::Whole(folder_path))
        } else if holds("gguf") && Model::find(folder).is_ok() {
            Some(Self::Converted(folder_path))
        } else {
            None
        }
    }

    fn folder(&self) -> &Path {
        match self {
            Self::Whole(folder) | Self::Adapter(folder) | Self::Converted(folder) => folder,
        }
    }
}

fn has_extension(path: &Path, any_of: &[&str]) -> bool {
    path.extension().is_some_and(|extension| any_of.iter().any(|&one| extension.eq_ignore_ascii_case(one)))
}

fn folders_in(folder: &Path) -> Vec<PathBuf> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let mut folders: Vec<PathBuf> = entries.map(|entry| entry.path()).filter(|path| path.is_dir()).collect();
    folders.sort();
    folders
}

/// The model in a folder, which may be a few folders further down.
fn look_for_model(folder: &Path) -> Result<Found, String> {
    const DEEPEST: usize = 3;

    let mut level = vec![folder.to_path_buf()];
    for _ in 0..=DEEPEST {
        let mut found: Vec<Found> = level.iter().filter_map(|folder| Found::in_folder(folder)).collect();
        match found.len() {
            0 => level = level.iter().flat_map(|folder| folders_in(folder)).collect(),
            1 => return Ok(found.remove(0)),
            _ => {
                let list: Vec<String> = found.iter().map(|one| format!("\n    {}", one.folder().display())).collect();
                return Err(format!("There are several models in there, so drop just one of them:{}", list.concat()));
            }
        }
    }
    Err(format!("There is no model in {}", folder.display()))
}

/// The model an adapter was trained on. It is usually lying around somewhere close.
fn look_for_base(adapter: &Adapter, folder: &Path, dropped: Option<&Path>, models: &Path) -> Option<PathBuf> {
    const FURTHEST: usize = 4;

    let mut places: Vec<PathBuf> = dropped.map(Path::to_path_buf).into_iter().collect();
    places.extend(adapter.base.as_ref().map(PathBuf::from));
    for around in folder.ancestors().take(FURTHEST) {
        places.push(around.to_path_buf());
        places.extend(folders_in(around));
    }
    places.extend(fs::read_to_string(models.join(LAST_BASE)).map(|path| PathBuf::from(path.trim())));
    // Where the usual tools keep what they download.
    let cache = std::env::var_os("HF_HOME").map(PathBuf::from).or_else(|| {
        std::env::var_os("USERPROFILE").map(|home| Path::new(&home).join(".cache").join("huggingface"))
    });
    for download in cache.map(|cache| folders_in(&cache.join("hub"))).unwrap_or_default() {
        if download.to_string_lossy().contains("Qwen3-ASR") {
            places.extend(folders_in(&download.join("snapshots")));
        }
    }
    places.into_iter().find(|place| {
        matches!(Found::in_folder(place), Some(Found::Whole(_)))
            && Config::open(place).is_ok()
            && Weights::open(place).is_ok_and(|weights| adapter.fits(&weights))
    })
}

/// Remembers the model the last adapter was for, because the next one is most likely for it too.
const LAST_BASE: &str = "base.txt";

fn unused_name(base: &str, models: &Path) -> String {
    let mut unused = base.to_string();
    for n in 2.. {
        if !models.join(&unused).exists() {
            break;
        }
        unused = format!("{base} ({n})");
    }
    unused
}

/// What the new model is going to be called.
fn name_for(dropped: &Path, models: &Path) -> String {
    const SAYS_NOTHING: [&str; 7] = ["adapter", "model", "merged", "output", "final", "text", "audio"];

    // The files inside a model are called the same in all of them.
    let names = dropped.ancestors().filter(|path| !has_extension(path, &["safetensors", "json"])).filter_map(|path| {
        if has_extension(path, &["zip", "gguf"]) { path.file_stem() } else { path.file_name() }.and_then(OsStr::to_str)
    });
    let name = names.take(3).find(|name| !SAYS_NOTHING.iter().any(|dull| name.eq_ignore_ascii_case(dull)));
    unused_name(name.unwrap_or("My model"), models)
}

fn unpack(archive: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("Can't write to {}: {e}", to.display()))?;
    // Part of Windows, and it knows what a zip file is.
    let tar = Path::new(&std::env::var_os("SystemRoot").unwrap_or_default()).join("System32").join("tar.exe");
    let unpacked = Command::new(tar).arg("-xf").arg(archive).arg("-C").arg(to).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW).status();
    match unpacked {
        Ok(status) if status.success() => Ok(()),
        _ => Err(format!("{} can't be unpacked", archive.display())),
    }
}

/// A folder that is gone again afterwards, whatever happens.
struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn add(dropped: &[PathBuf], chosen_name: Option<&str>, quant: &str, audio_f16: bool) -> Result<(), String> {
    let engine = shipped("engine").ok_or("The engine folder is missing next to Echo.")?;
    let models = engine.parent().unwrap_or(&engine).join("models");
    let given = path::absolute(&dropped[0]).unwrap_or_default();
    if !given.exists() {
        return Err(format!("There is no {}", dropped[0].display()));
    }
    let name = match chosen_name {
        Some(custom) => unused_name(custom, &models),
        None => name_for(&given, &models),
    };
    let making = Temporary(models.join(format!("{name}.unfinished")));
    let _ = fs::remove_dir_all(&making.0);

    let folder = if given.is_dir() {
        given.clone()
    } else if has_extension(&given, &["zip"]) {
        let unpacked = making.0.join("unpacked");
        unpack(&given, &unpacked)?;
        unpacked
    } else if has_extension(&given, &["gguf", "safetensors", "json"]) {
        given.parent().unwrap_or(&given).to_path_buf()
    } else {
        return Err(format!("{} is not a model. Drop the folder it is in, or a zip file.", given.display()));
    };
    let (mut found, mut base) = (look_for_model(&folder)?, dropped.get(1).cloned());
    // Dropped together, they arrive in any order.
    if let (Found::Whole(whole), Some(Ok(other @ Found::Adapter(_)))) = (&found, base.as_deref().map(look_for_model)) {
        (base, found) = (Some(whole.clone()), other);
    }

    let made = making.0.join("model");
    fs::create_dir_all(&made).map_err(|e| format!("Can't write to {}: {e}", made.display()))?;
    println!("  Model                   {name}");
    match &found {
        Found::Converted(folder) => copy_converted(folder, &made)?,
        Found::Whole(folder) => convert(&name, folder, &Adapter::default(), &made, &engine, quant, audio_f16)?,
        Found::Adapter(folder) => {
            let adapter = Adapter::open(folder)?;
            let around = if given.is_dir() { folder.as_path() } else { given.as_path() };
            let mut whole = look_for_base(&adapter, around, base.as_deref(), &models);
            if whole.is_none() {
                println!("\n  This is an adapter: only what training changed. It needs the model it was trained on.");
                let given = ask("Drop the folder of that model here (Qwen3-ASR-1.7B), then press Enter:");
                whole = look_for_base(&adapter, around, given.as_deref(), &models);
            }
            let whole = whole.ok_or("Without the model this adapter was trained on there is nothing to add it to.")?;
            println!("  Trained parts           {}, added to {}", adapter.len(), whole.display());
            convert(&name, &whole, &adapter, &made, &engine, quant, audio_f16)?;
            let _ = fs::write(models.join(LAST_BASE), whole.to_string_lossy().as_bytes());
        }
    }

    try_out(&made)?;
    let done = models.join(&name);
    move_when_free(&made, &done)?;
    drop(making);
    println!("\n  Done. It is in {}", done.display());
    if tell_echo_about_new_model() {
        println!("  Echo is using it from now on.");
    } else {
        let (mut config, path) = EchoConfig::load_or_create();
        if config.use_model(None) {
            config.save_to(&path)?;
        }
        println!("  Echo will use it as soon as you start it.");
    }
    Ok(())
}

fn copy_converted(from: &Path, to: &Path) -> Result<(), String> {
    let _step = Step::start("Copying it");
    let model = Model::find(from)?;
    for (file, name) in [(&model.writes, "text.gguf"), (&model.listens, "audio.gguf")] {
        fs::copy(file, to.join(name)).map_err(|e| format!("Can't copy {}: {e}", file.display()))?;
    }
    Ok(())
}

/// Turn a trained model into the two files the engine runs.
fn convert(
    name: &str,
    from: &Path,
    adapter: &Adapter,
    to: &Path,
    engine: &Path,
    quant: &str,
    audio_f16: bool,
) -> Result<(), String> {
    /// The size of model the list of important numbers was made with.
    const KNOWN_WIDTH: usize = 2_048;

    let config = Config::open(from)?;
    let weights = Weights::open(from)?;
    if !adapter.fits(&weights) {
        return Err(format!("This adapter was not trained on the model in {}", from.display()));
    }
    let large = to.join("text.large");
    let failed = |e: io::Error| format!("The new model can't be written: {e}. It needs about 6 GB of free space for a moment.");
    {
        let step = Step::start("Putting it together");
        convert::listener(name, &config, &weights, audio_f16)?
            .write(&to.join("audio.gguf"), adapter, |done| step.progress(done * 0.2))
            .map_err(failed)?;
        convert::writer(name, from, &config, &weights)?
            .write(&large, adapter, |done| step.progress(0.2 + done * 0.8))
            .map_err(failed)?;
    }

    if quant.eq_ignore_ascii_case("F16") {
        return fs::rename(&large, to.join("text.gguf"))
            .map_err(|e| format!("Can't save F16 text.gguf: {e}"));
    }

    let step = Step::start("Making it smaller");
    let mut shrink = Command::new(engine.join("llama-quantize.exe"));
    // Importance matrix only helps sub-8-bit quantizations; Q8_0 is uniform 8-bit.
    let important = engine.join("importance.gguf");
    let use_imatrix = !quant.eq_ignore_ascii_case("Q8_0") && config.width()? == KNOWN_WIDTH && important.exists();
    if use_imatrix {
        shrink.arg("--imatrix").arg(important);
    }
    let mut shrinking = shrink
        .arg(&large)
        .arg(to.join("text.gguf"))
        .arg(quant)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("engine\\llama-quantize.exe doesn't start: {e}"))?;
    let mut last_words = String::new();
    for line in shrinking.stderr.take().map(BufReader::new).into_iter().flat_map(BufRead::lines).map_while(Result::ok) {
        if let Some(done) = share_done(&line) {
            step.progress(done);
        } else if line.to_lowercase().contains("error") || line.to_lowercase().contains("failed") {
            last_words = line;
        }
    }
    let status = shrinking.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("The model can't be made smaller. {last_words}"));
    }
    fs::remove_file(&large).map_err(|e| format!("Can't remove {}: {e}", large.display()))
}

/// How far the engine's tool has got, from lines that start like `[  12/ 311]`.
fn share_done(line: &str) -> Option<f32> {
    let line = &line[line.find('[')? + 1..];
    let (done, all) = line[..line.find(']')?].split_once('/')?;
    let (done, all): (f32, f32) = (done.trim().parse().ok()?, all.trim().parse().ok()?);
    (all > 0.0).then_some(done / all)
}

/// Say something to the new model, just as Echo is going to.
fn try_out(model: &Path) -> Result<(), String> {
    const SENTENCE: &str = "The quick brown fox jumps over the lazy dog.";

    let step = Step::start("Trying it out");
    let config = LocalConfig { model_path: model.to_string_lossy().into_owned(), ..Default::default() };
    let provider = Arc::new(EngineProvider::new(config, TimeoutsConfig::default(), None));
    let engine = Arc::clone(&provider);
    thread::spawn(move || engine.start());
    let speech = speak(SENTENCE, &model.join("test.wav"));
    while !matches!(provider.status(), ProviderStatus::Ready | ProviderStatus::Failed(_)) {
        thread::sleep(Duration::from_millis(50));
    }
    // Without a voice there is still something to listen to: nothing.
    let mut sound = speech.unwrap_or_else(|| vec![0; TARGET_SAMPLE_RATE as usize]);
    let duration_ms = sound.len() as u64 * 1_000 / u64::from(TARGET_SAMPLE_RATE);
    crate::audio::append_tail_silence(&mut sound);
    let request = TranscriptionRequest {
        wav_bytes: crate::audio::encode_pcm16_wav(&sound, TARGET_SAMPLE_RATE),
        duration_ms,
        ..Default::default()
    };
    let asked = Instant::now();
    let heard = provider.transcribe(&request, &Arc::default());
    let took = asked.elapsed();
    provider.shutdown();
    drop(step);
    let heard = heard.map_err(|problem| format!("The engine can't run this model. {}", problem.detail))?;
    if sound.iter().any(|&sample| sample != 0) {
        println!("  Windows said            {SENTENCE}");
        println!("  The model heard         {heard}   ({:.1} s)", took.as_secs_f32());
    }
    Ok(())
}

/// Have Windows read a sentence out, into a file instead of to anybody.
fn speak(sentence: &str, file: &Path) -> Option<Vec<i16>> {
    const HEADER: usize = 44;

    let script = format!(
        "Add-Type -AssemblyName System.Speech; $voice = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
         $format = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo({TARGET_SAMPLE_RATE}, 'Sixteen', 'Mono'); \
         $voice.SetOutputToWaveFile($env:ECHO_FILE, $format); $voice.Speak('{sentence}'); $voice.Dispose()"
    );
    let powershell = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .env("ECHO_FILE", file)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let sound = fs::read(file).ok().filter(|_| powershell.is_ok_and(|status| status.success()));
    let _ = fs::remove_file(file);
    let samples = sound?.get(HEADER..)?.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect::<Vec<_>>();
    (!samples.is_empty()).then_some(samples)
}

/// The engine that tried it out may still be letting go of the files.
fn move_when_free(from: &Path, to: &Path) -> Result<(), String> {
    const PATIENCE: Duration = Duration::from_secs(10);

    let started = Instant::now();
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if started.elapsed() > PATIENCE => return Err(format!("Can't create {}: {e}", to.display())),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use weights::tests::{new_folder, save};

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "{}").unwrap();
    }

    #[test]
    fn a_model_is_found_wherever_it_is_in_what_was_dropped() {
        let folder = new_folder("look");
        assert!(look_for_model(&folder).unwrap_err().contains("no model"));

        let adapter = folder.join("results").join("run").join("adapter");
        touch(&adapter.join("adapter_config.json"));
        assert_eq!(look_for_model(&folder), Ok(Found::Adapter(adapter)));

        // The one closer to the top is what was meant.
        let whole = folder.join("merged");
        touch(&whole.join("config.json"));
        touch(&whole.join("model.safetensors"));
        assert_eq!(look_for_model(&folder), Ok(Found::Whole(whole)));

        let ready = folder.join("ready");
        touch(&ready.join("text.gguf"));
        assert!(Found::in_folder(&ready).is_none(), "half a model is none");
        touch(&ready.join("mmproj.gguf"));
        assert_eq!(Found::in_folder(&ready), Some(Found::Converted(ready.clone())));
        let problem = look_for_model(&folder).unwrap_err();
        assert!(problem.contains("several") && problem.contains("merged") && problem.contains("ready"), "{problem}");
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn models_are_named_after_what_was_dropped() {
        let models = new_folder("names");
        let name = |path: &str| name_for(Path::new(path), &models);
        assert_eq!(name(r"C:\runs\results17_v2\adapter"), "results17_v2");
        assert_eq!(name(r"C:\Downloads\Qwen3-ASR-1.7B-mine.zip"), "Qwen3-ASR-1.7B-mine");
        assert_eq!(name(r"C:\Models\Qwen3-ASR-1.7B"), "Qwen3-ASR-1.7B");
        assert_eq!(name(r"C:\Models\Mine-Q8.gguf"), "Mine-Q8");
        for file in ["config.json", "model-00001-of-00002.safetensors", "text.gguf"] {
            assert_eq!(name(&format!(r"C:\runs\v3\model\{file}")), "v3");
        }
        assert_eq!(name(r"C:\adapter"), "My model");
        fs::create_dir_all(models.join("results17_v2")).unwrap();
        assert_eq!(name(r"C:\runs\results17_v2\adapter"), "results17_v2 (2)");
        fs::remove_dir_all(&models).unwrap();
    }

    #[test]
    fn the_model_an_adapter_belongs_to_is_found_nearby() {
        let folder = new_folder("nearby");
        let adapter = folder.join("results").join("adapter");
        fs::create_dir_all(&adapter).unwrap();
        fs::write(adapter.join("adapter_config.json"), r#"{"peft_type":"LORA","lora_alpha":1}"#).unwrap();
        save(&adapter.join("adapter_model.safetensors"), &[
            ("base_model.model.model.layers.0.mlp.up_proj.lora_A.weight", &[1, 3], &[1.0; 3]),
            ("base_model.model.model.layers.0.mlp.up_proj.lora_B.weight", &[2, 1], &[1.0; 2]),
        ]);
        let trained = Adapter::open(&adapter).unwrap();
        let models = folder.join("models");
        let look = |dropped| look_for_base(&trained, &adapter, dropped, &models);
        assert_eq!(look(None), None);

        let model = |name: &str, shape: &[usize], kind: &str| {
            let path = folder.join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("config.json"), format!(r#"{{"model_type":"x"{kind}}}"#)).unwrap();
            save(&path.join("model.safetensors"), &[("thinker.model.layers.0.mlp.up_proj.weight", shape, &[0.0; 6])]);
            path
        };
        let asr = r#","text_config":{},"audio_config":{}"#;
        model("a-smaller-one", &[3, 2], asr);
        model("b-another-kind", &[2, 3], "");
        assert_eq!(look(None), None);
        let right = model("c-the-right-one", &[2, 3], asr);
        assert_eq!(look(None), Some(right));
        // One that was dropped on purpose comes first.
        let chosen = model("d-chosen", &[2, 3], asr);
        assert_eq!(look(Some(&chosen)), Some(chosen));
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn progress_is_read_from_what_the_tool_says() {
        assert_eq!(share_done("[  31/ 310]  blk.0.attn_k.weight - [ 2048,  1024], type = f16"), Some(0.1));
        assert_eq!(share_done("0.12.345 I [ 310/ 310] output_norm.weight"), Some(1.0));
        assert_eq!(share_done("main: quantize time = 100 ms"), None);
        assert_eq!(share_done("[1, 2]"), None);
    }

    #[test]
    fn an_archive_is_unpacked_by_windows() {
        let folder = new_folder("unpack");
        touch(&folder.join("in").join("adapter").join("adapter_config.json"));
        let archive = folder.join("model.zip");
        let packed = Command::new("powershell")
            .args(["-NoProfile", "-Command", "Compress-Archive -Path $env:FROM -DestinationPath $env:TO"])
            .env("FROM", folder.join("in").join("adapter"))
            .env("TO", &archive)
            .status();
        assert!(packed.unwrap().success());
        let out = folder.join("out");
        unpack(&archive, &out).unwrap();
        assert_eq!(look_for_model(&out), Ok(Found::Adapter(out.join("adapter"))));
        assert!(unpack(&folder.join("in"), &out).is_err());
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn cli_options_parse_precision_and_name_flags() {
        let opts = parse_args(
            ["--name", "v6-q8", "--quant", "q8_0", "--audio-f16", "adapter", "base"]
                .into_iter()
                .map(std::ffi::OsString::from),
        );
        assert_eq!(opts.name.as_deref(), Some("v6-q8"));
        assert_eq!(opts.quant, "Q8_0");
        assert!(opts.audio_f16);
        assert_eq!(opts.paths, vec![PathBuf::from("adapter"), PathBuf::from("base")]);
    }
}
