pub mod frame_pacer;
pub mod pill_window;
pub mod settings_window;

use crate::audio::{
    list_devices, AudioDevice, CaptureConfig, Click, Clicks, EnhanceOptions, Recording,
    TARGET_SAMPLE_RATE,
};
use crate::config::{parse_hotkey, EchoConfig, ParsedHotkey, RecordingMode};
use crate::paste::{
    copy_to_clipboard_only, insert_transcript, wait_for_modifiers_release, ClipboardSnapshot,
    PasteOutcome, TargetWindow,
};
use crate::provider::{build_provider, engine, ProviderError, ProviderStatus, TranscriptionProvider};
use crate::render::icons::create_tray_hicon;
use crate::review::ReviewServer;
use crate::scribe::{self, Outcome, Scribe};
use crate::settings_ui::{SettingsAction, SettingsModel, StatusTone};
use crate::state::{HitZone, PillPhase, PillStateMachine};
use crate::training::{TrainingRecorder, TrainingSample};
use crate::win32::frame_pacer::FramePacer;
use crate::win32::pill_window::{PillAction, PillWindow};
use crate::win32::settings_window::SettingsWindow;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
    VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetForegroundWindow, GetMessageW,
    GetWindowLongPtrW, KillTimer, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, TrackPopupMenu,
    TranslateMessage, GWLP_USERDATA, HICON, HMENU, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    MSG, PM_REMOVE, SM_CXSMICON, SW_SHOWNORMAL, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW,
};

const HOTKEY_PRIMARY_ID: i32 = 1;
const HOTKEY_CANCEL_ID: i32 = 2;

const TIMER_PREVIEW_ID: usize = 103;

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_TRANSCRIBE_DONE: u32 = WM_APP + 2;
const WM_MIC_READY: u32 = WM_APP + 3;
const WM_FRAME: u32 = WM_APP + 4;
const WM_PROVIDER_STATUS: u32 = WM_APP + 5;
const WM_NEW_MODEL: u32 = WM_APP + 6;
const WM_SETTINGS_CLOSED: u32 = WM_APP + 7;
const WM_SETTINGS_REFRESH: u32 = WM_APP + 8;

/// Stopping this soon after the microphone opened was a slip of the finger, not a dictation.
const SLIP: Duration = Duration::from_millis(300);

/// Pressing the shortcut again this soon after stopping is a double tap, not a change of mind,
/// so it must not throw away what was just said.
const DOUBLE_TAP: Duration = Duration::from_millis(600);

const TRAY_ICON_ID: u32 = 1;
const CONTROLLER_CLASS: PCWSTR = w!("EchoControllerHiddenWnd");

// Menu command IDs (kept minimal — full configuration lives in the native Settings window).
const CMD_TOGGLE_RECORD: u32 = 1001;
const CMD_COPY_LAST: u32 = 1002;
const CMD_PASTE_LAST: u32 = 1003;
const CMD_RETRY_FAILED: u32 = 1004;
const CMD_AUTO_STOP_TOGGLE: u32 = 1012;
const CMD_OPEN_SETTINGS: u32 = 1055;
const CMD_QUIT: u32 = 1099;

/// For the program that adds models. Returns whether Echo is running.
pub fn tell_echo_about_new_model() -> bool {
    unsafe {
        FindWindowW(CONTROLLER_CLASS, None).is_ok_and(|echo| PostMessageW(Some(echo), WM_NEW_MODEL, WPARAM(0), LPARAM(0)).is_ok())
    }
}

struct MicReady {
    request_id: u64,
    result: Result<(), String>,
}

struct StatusUpdate {
    provider: Arc<dyn TranscriptionProvider>,
    status: ProviderStatus,
}

struct TranscribeCompletion {
    request_id: u64,
    /// The whole recording, in case it has to be tried again.
    samples: Vec<i16>,
    result: Result<String, ProviderError>,
    raw_text: Option<String>,
    language: Option<String>,
    model_stuck: bool,
    /// What to put back once the text has been pasted.
    clipboard: Option<ClipboardSnapshot>,
}

/// Hand a worker's result to the window procedure, which takes ownership of it.
fn post_to_ui<T>(controller_hwnd: isize, msg: u32, payload: T) {
    let raw = Box::into_raw(Box::new(payload));
    unsafe {
        let hwnd = HWND(controller_hwnd as *mut std::ffi::c_void);
        if PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(raw as isize)).is_err() {
            drop(Box::from_raw(raw));
        }
    }
}

struct AppState {
    controller_hwnd: HWND,
    taskbar_created_msg: u32,
    tray_icon_idle: HICON,
    tray_icon_active: HICON,
    tray_active_shown: bool,
    dark_taskbar: bool,

    config: EchoConfig,
    config_path: PathBuf,
    parsed_hotkey: Option<ParsedHotkey>,
    hotkey_error: Option<String>,
    cancel_hotkey_registered: bool,

    provider: Arc<dyn TranscriptionProvider>,
    provider_status: ProviderStatus,
    recording: Option<Recording>,
    target_window: TargetWindow,
    pill_state: PillStateMachine,
    pill_window: Option<PillWindow>,

    next_request_id: u64,
    active_cancel_flag: Option<Arc<AtomicBool>>,
    /// A dictation the engine failed on, kept until it is retried or thrown away.
    failed_audio: Option<Vec<i16>>,
    /// The microphone went away before the current dictation was stopped.
    mic_lost: bool,
    last_transcript: Option<String>,
    pacer: Option<FramePacer>,
    /// Only there if clicks are wanted.
    clicks: Option<Clicks>,
    /// Recording for as long as the shortcut is held down.
    held_to_talk: bool,
    preview_step: u8,
    menu_open: bool,
    /// On-demand native `tiny-skia` Settings window (destroyed on close -> 0 idle RAM).
    settings_window: Option<SettingsWindow>,
    /// Active microphones cached while the Settings window is open.
    cached_devices: Vec<AudioDevice>,
    /// True while the primary hotkey is temporarily unregistered to record a new shortcut.
    hotkey_capture_active: bool,
    /// Another engine was chosen in the middle of a dictation.
    provider_outdated: bool,
    /// Saves cleaned audio + transcript pairs locally for fine-tuning.
    training: TrainingRecorder,
    /// On-demand local HTTP server for listening to and verifying saved clips.
    review_server: Option<ReviewServer>,
    /// Whether the active transcription came from retrying a failed clip.
    retried_session: bool,
}

pub fn run_app() -> Result<(), String> {
    let (config, config_path) = EchoConfig::load_or_create();
    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };

    let wc = WNDCLASSW {
        lpfnWndProc: Some(controller_wnd_proc),
        hInstance: hinstance,
        lpszClassName: CONTROLLER_CLASS,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            CONTROLLER_CLASS,
            CONTROLLER_CLASS,
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
        .map_err(|e| format!("CreateWindowExW controller failed: {e}"))?
    };

    let state = Rc::new(RefCell::new(AppState::new(hwnd, config, config_path)?));

    // Create floating pill window wired back to controller state
    let state_for_pill = Rc::clone(&state);
    let pill = PillWindow::create(Box::new(move |action| {
        handle_pill_action(&state_for_pill, action);
    }))?;
    state.borrow_mut().pill_window = Some(pill);

    // Attach pointer to controller HWND
    let raw_ptr = Rc::into_raw(Rc::clone(&state)) as isize;
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr);
    }

    {
        let mut st = state.borrow_mut();
        let _ = crate::startup::sync(st.config.general.launch_at_startup);
        st.add_tray_icon();
        st.set_up_clicks();
        st.watch_provider();
        st.register_primary_hotkey();
        if st.hotkey_error.is_some() {
            // Otherwise the shortcut would just silently do nothing.
            let notice = format!("{} is taken", st.config.general.hotkey);
            st.show_pill();
            st.pill_state.enter_error(notice, false);
        }
    }

    // Pure blocking Win32 message loop -> ~0% idle CPU
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Cleanup
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<AppState>;
        if !ptr.is_null() {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let recovered = Rc::from_raw(ptr);
            recovered.borrow_mut().shutdown_all();
        }
        let _ = DestroyWindow(hwnd);
    }

    Ok(())
}

impl AppState {
    fn new(controller_hwnd: HWND, config: EchoConfig, config_path: PathBuf) -> Result<Self, String> {
        let icon_size = tray_icon_size();
        let dark_taskbar = is_dark_taskbar();
        Ok(Self {
            controller_hwnd,
            taskbar_created_msg: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            tray_icon_idle: create_tray_hicon(false, dark_taskbar, icon_size)?,
            tray_icon_active: create_tray_hicon(true, dark_taskbar, icon_size)?,
            tray_active_shown: false,
            dark_taskbar,
            provider: build_provider(&config),
            provider_status: ProviderStatus::Starting,
            training: TrainingRecorder::new(config.training.clone()),
            review_server: None,
            retried_session: false,
            config,
            config_path,
            parsed_hotkey: None,
            hotkey_error: None,
            cancel_hotkey_registered: false,
            recording: None,
            target_window: TargetWindow { hwnd_raw: 0 },
            pill_state: PillStateMachine::new(),
            pill_window: None,
            next_request_id: 1,
            active_cancel_flag: None,
            failed_audio: None,
            mic_lost: false,
            last_transcript: None,
            pacer: None,
            clicks: None,
            held_to_talk: false,
            preview_step: 0,
            menu_open: false,
            settings_window: None,
            cached_devices: Vec::new(),
            hotkey_capture_active: false,
            provider_outdated: false,
        })
    }

    fn shutdown_all(&mut self) {
        self.pacer = None;
        self.settings_window = None;
        self.cached_devices.clear();
        self.unregister_cancel_hotkey();
        unsafe {
            let _ = UnregisterHotKey(Some(self.controller_hwnd), HOTKEY_PRIMARY_ID);
        }
        self.recording = None;
        if let Some(mut server) = self.review_server.take() {
            server.shutdown();
        }
        self.training.shutdown();
        self.provider.shutdown();
        self.remove_tray_icon();
        self.pill_window = None;
        unsafe {
            let _ = DestroyIcon(self.tray_icon_idle);
            let _ = DestroyIcon(self.tray_icon_active);
        }
    }

    fn tray_tooltip(&self) -> String {
        let status = self.provider_status.short_label();
        let prov = self.provider.display_name();
        if let Some(ref err) = self.hotkey_error {
            format!("Echo · {prov} · Hotkey error: {err}")
        } else {
            // Windows cuts long tooltips short, so the shortcut comes first.
            format!("Echo · {} · {prov} ({status})", self.config.general.hotkey)
        }
    }

    /// Follow the engine in the background until it is ready. Asking can take seconds, and
    /// the pill must never wait for it, so everything else reads the last answer.
    fn watch_provider(&mut self) {
        const GIVE_UP: Duration = Duration::from_secs(180);

        self.provider_status = ProviderStatus::Starting;
        let provider = Arc::clone(&self.provider);
        let controller = self.controller_hwnd.0 as isize;
        thread::spawn({
            let provider = Arc::clone(&provider);
            move || provider.start()
        });
        thread::spawn(move || {
            let started = Instant::now();
            // Once the app has moved on to another engine, this is the last handle to it.
            while started.elapsed() < GIVE_UP && Arc::strong_count(&provider) > 1 {
                let status = provider.status();
                let settled = matches!(status, ProviderStatus::Ready | ProviderStatus::Failed(_));
                let provider = Arc::clone(&provider);
                post_to_ui(controller, WM_PROVIDER_STATUS, StatusUpdate { provider, status });
                if settled {
                    break;
                }
                thread::sleep(Duration::from_secs(1));
            }
        });
    }

    fn on_provider_status(&mut self, update: StatusUpdate) {
        if Arc::ptr_eq(&update.provider, &self.provider) {
            self.set_provider_status(update.status);
        }
    }

    fn set_provider_status(&mut self, status: ProviderStatus) {
        if status != self.provider_status {
            self.provider_status = status;
            self.update_tray_icon(self.tray_active_shown);
            self.refresh_settings();
        }
    }

    fn rebuild_tray_icons(&mut self) {
        let size = tray_icon_size();
        self.dark_taskbar = is_dark_taskbar();
        let dark = self.dark_taskbar;
        for (slot, active) in [(&mut self.tray_icon_idle, false), (&mut self.tray_icon_active, true)] {
            if let Ok(icon) = create_tray_hicon(active, dark, size) {
                let old = std::mem::replace(slot, icon);
                let _ = unsafe { DestroyIcon(old) };
            }
        }
    }

    /// The taskbar has been rebuilt, because Explorer restarted or the display scale changed.
    fn on_taskbar_created(&mut self) {
        self.rebuild_tray_icons();
        self.add_tray_icon();
        self.update_tray_icon(self.tray_active_shown);
    }

    /// Windows switched between light and dark taskbar themes.
    fn on_theme_changed(&mut self) {
        if is_dark_taskbar() != self.dark_taskbar {
            self.rebuild_tray_icons();
            self.update_tray_icon(self.tray_active_shown);
        }
    }

    fn add_tray_icon(&self) {
        let mut nid = self.build_notify_data(self.tray_icon_idle, &self.tray_tooltip());
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
    }

    fn update_tray_icon(&mut self, active: bool) {
        self.tray_active_shown = active;
        let icon = if active {
            self.tray_icon_active
        } else {
            self.tray_icon_idle
        };
        let nid = self.build_notify_data(icon, &self.tray_tooltip());
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn remove_tray_icon(&self) {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.controller_hwnd,
            uID: TRAY_ICON_ID,
            ..Default::default()
        };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn build_notify_data(&self, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.controller_hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: icon,
            ..Default::default()
        };
        let wide: Vec<u16> = tip.encode_utf16().take(127).collect();
        for (i, ch) in wide.into_iter().enumerate() {
            nid.szTip[i] = ch;
        }
        nid
    }

    fn register_primary_hotkey(&mut self) {
        unsafe {
            let _ = UnregisterHotKey(Some(self.controller_hwnd), HOTKEY_PRIMARY_ID);
        }
        match parse_hotkey(&self.config.general.hotkey) {
            Ok(parsed) => {
                let mods = HOT_KEY_MODIFIERS(parsed.modifiers | MOD_NOREPEAT.0);
                let res = unsafe {
                    RegisterHotKey(Some(self.controller_hwnd), HOTKEY_PRIMARY_ID, mods, parsed.vk)
                };
                if res.is_ok() {
                    self.parsed_hotkey = Some(parsed);
                    self.hotkey_error = None;
                } else {
                    self.parsed_hotkey = Some(parsed);
                    self.hotkey_error = Some(format!(
                        "{} already in use by another app",
                        self.config.general.hotkey
                    ));
                }
            }
            Err(err) => {
                self.parsed_hotkey = None;
                self.hotkey_error = Some(err);
            }
        }
        self.update_tray_icon(self.tray_active_shown);
    }

    fn register_cancel_hotkey(&mut self) {
        if self.cancel_hotkey_registered {
            return;
        }
        let ok = unsafe {
            RegisterHotKey(
                Some(self.controller_hwnd),
                HOTKEY_CANCEL_ID,
                MOD_NOREPEAT,
                VK_ESCAPE.0 as u32,
            )
            .is_ok()
        };
        self.cancel_hotkey_registered = ok;
    }

    fn unregister_cancel_hotkey(&mut self) {
        if self.cancel_hotkey_registered {
            unsafe {
                let _ = UnregisterHotKey(Some(self.controller_hwnd), HOTKEY_CANCEL_ID);
            }
            self.cancel_hotkey_registered = false;
        }
    }

    /// Keep the pill moving. Frames stop by themselves once it has faded out.
    fn animate(&mut self) {
        if self.pacer.is_none() {
            self.pacer = self
                .pill_window
                .as_ref()
                .map(|pw| FramePacer::start(pw.hwnd(), self.controller_hwnd, WM_FRAME));
        }
    }

    /// Bring the pill up on the monitor being worked on.
    fn show_pill(&mut self) {
        self.target_window = TargetWindow::capture_current();
        if let Some(ref pw) = self.pill_window {
            pw.position_on_monitor(
                self.target_window.hwnd(),
                self.config.pill.anchor_x,
                self.config.pill.bottom_offset_dip,
            );
        }
        self.next_request_id += 1;
        self.pill_state.begin_starting(self.next_request_id);
        self.animate();
    }

    fn is_shortcut_held(&self) -> bool {
        let Some(hk) = self.parsed_hotkey else {
            return false;
        };
        unsafe {
            if GetAsyncKeyState(hk.vk as i32) >= 0 {
                return false;
            }
            if hk.ctrl && GetAsyncKeyState(VK_CONTROL.0 as i32) >= 0 {
                return false;
            }
            if hk.shift && GetAsyncKeyState(VK_SHIFT.0 as i32) >= 0 {
                return false;
            }
            if hk.alt && GetAsyncKeyState(VK_MENU.0 as i32) >= 0 {
                return false;
            }
            if hk.win
                && GetAsyncKeyState(VK_LWIN.0 as i32) >= 0
                && GetAsyncKeyState(VK_RWIN.0 as i32) >= 0
            {
                return false;
            }
        }
        true
    }

    fn start_recording(&mut self) {
        // Cancel any previous running request cleanly
        if let Some(flag) = self.active_cancel_flag.take() {
            flag.store(true, Ordering::Release);
        }
        self.recording = None;
        self.held_to_talk = false;
        self.retried_session = false;
        self.end_preview();

        // Get the pill on screen first: the microphone can take over 100 ms to open.
        self.show_pill();
        self.render_now();
        if let Some(clicks) = &self.clicks {
            clicks.get_ready();
        }
        self.register_cancel_hotkey();

        let request_id = self.pill_state.request_id;
        let controller = self.controller_hwnd.0 as isize;
        // The text is worked out along the way, so that it is there when the recording stops.
        let (microphone, sound) = scribe::line();
        let (scribe, deliver) = self.scribe();
        thread::spawn(move || {
            if let Some(outcome) = scribe.follow(&sound) {
                deliver(outcome);
            }
        });
        self.recording = Some(Recording::start(
            CaptureConfig {
                max_seconds: self.config.transcription.max_recording_seconds,
                device_id: self.config.effective_device_id(),
                enhance: EnhanceOptions {
                    noise_suppression: self.config.audio.noise_suppression,
                    auto_gain: self.config.audio.auto_gain,
                },
                faintest_db: self.config.faintest_speech(),
            },
            microphone,
            move |result| post_to_ui(controller, WM_MIC_READY, MicReady { request_id, result }),
        ));
        // Started from the tray, the app being dictated into has lost the keyboard.
        self.target_window.focus();
    }

    fn on_mic_ready(&mut self, ready: MicReady) {
        // Cancelled or restarted while the microphone was still opening.
        if self.recording.is_none()
            || ready.request_id != self.pill_state.request_id
            || self.pill_state.phase != PillPhase::Starting
        {
            return;
        }
        match ready.result {
            Ok(()) => {
                self.pill_state.enter_listening();
                self.play(Click::Start);
                self.update_tray_icon(true);
            }
            Err(err) => {
                self.recording = None;
                self.unregister_cancel_hotkey();
                self.pill_state.enter_error(err, false);
                self.play(Click::Error);
            }
        }
        self.animate();
    }

    fn play(&self, click: Click) {
        if let Some(clicks) = &self.clicks {
            clicks.play(click, self.config.general.sound_volume);
        }
    }

    fn set_up_clicks(&mut self) {
        self.clicks = self.config.general.sound_effects.then(|| self.clicks.take().unwrap_or_else(Clicks::new));
    }

    fn stop_and_transcribe(&mut self) {
        // A slip folds the pill away without a word, rather than reporting an error.
        let slip = match self.pill_state.phase {
            PillPhase::Starting => true,
            PillPhase::Listening => self.pill_state.phase_started_at.elapsed() < SLIP,
            _ => false,
        };
        if slip && self.recording.is_some() {
            self.cancel_session();
            return;
        }

        let Some(recording) = self.recording.take() else {
            return;
        };
        let was_ptt = std::mem::take(&mut self.held_to_talk);
        self.mic_lost = recording.meter().failed();
        recording.finish(was_ptt);
        self.provider.hurry();
        self.play(Click::Stop);
        self.pill_state.enter_processing();
        self.animate();
        self.update_tray_icon(false);
    }

    fn retry_failed_audio(&mut self) {
        let Some(samples) = self.failed_audio.take() else {
            return;
        };
        if self.pill_state.phase == PillPhase::Hidden {
            self.show_pill();
        } else {
            self.next_request_id += 1;
            self.pill_state.request_id = self.next_request_id;
        }
        self.register_cancel_hotkey();
        self.mic_lost = false;
        self.retried_session = true;
        self.pill_state.enter_processing();
        self.animate();
        let (scribe, deliver) = self.scribe();
        self.provider.hurry();
        thread::spawn(move || deliver(scribe.read(&samples)));
    }

    /// Whoever gets the text of the dictation that has just begun, and the way back with it.
    fn scribe(&mut self) -> (Scribe, impl FnOnce(Outcome) + Send + 'static) {
        let cancelled = Arc::new(AtomicBool::new(false));
        self.active_cancel_flag = Some(Arc::clone(&cancelled));

        let request_id = self.pill_state.request_id;
        let controller = self.controller_hwnd.0 as isize;
        // Whatever is on the clipboard has to come back later. Copying that can take a while if an
        // app has to produce it first, so it is done while nobody is waiting.
        let copy_clipboard = move || ClipboardSnapshot::take(HWND(controller as *mut std::ffi::c_void));
        let copy = self.config.general.restore_clipboard.then(|| thread::spawn(copy_clipboard));
        let scribe = Scribe {
            provider: Arc::clone(&self.provider),
            request_id,
            language: self.config.effective_language(),
            prompt: self.config.effective_prompt(),
            faintest: self.config.faintest_speech(),
            cancelled,
        };
        let deliver = move |outcome: Outcome| {
            // Get everything slow about pasting out of the way here, where it can't stall the
            // pill: letting go of the shortcut, and copying what is on the clipboard by now.
            let mut clipboard = None;
            if outcome.result.as_ref().is_ok_and(|text| !text.is_empty()) {
                wait_for_modifiers_release(Duration::from_millis(450));
                if let Some(copy) = copy {
                    let earlier = copy.join().ok().flatten();
                    clipboard = earlier.filter(ClipboardSnapshot::is_current).or_else(copy_clipboard);
                }
            }
            post_to_ui(
                controller,
                WM_TRANSCRIBE_DONE,
                TranscribeCompletion {
                    request_id,
                    samples: outcome.samples,
                    result: outcome.result,
                    raw_text: outcome.raw_text,
                    language: outcome.language,
                    model_stuck: outcome.model_stuck,
                    clipboard,
                },
            );
        };
        (scribe, deliver)
    }

    fn cancel_session(&mut self) {
        let was_active = self.pill_state.is_active_session() && !self.pill_state.dismissing;
        self.unregister_cancel_hotkey();
        self.end_preview();
        if let Some(flag) = self.active_cancel_flag.take() {
            flag.store(true, Ordering::Release);
        }
        self.recording = None;
        self.held_to_talk = false;
        self.update_tray_icon(false);
        if was_active {
            self.play(Click::Cancel);
        }
        self.pill_state.begin_dismiss();
        self.animate();
    }

    fn on_transcribe_done(&mut self, completion: TranscribeCompletion) {
        // Ignore stale or cancelled completions so they never paste late! Cancelling takes the
        // flag, which matters while the pill is still fading out as "processing".
        if completion.request_id != self.pill_state.request_id
            || self.pill_state.phase != PillPhase::Processing
            || self.active_cancel_flag.is_none()
        {
            return;
        }
        self.unregister_cancel_hotkey();
        self.active_cancel_flag = None;

        match completion.result {
            Ok(text) => {
                let text = text.trim().to_string();
                if text.is_empty() {
                    let message = if self.mic_lost { "Mic disconnected" } else { "Didn't catch that" };
                    self.pill_state.enter_error(message, false);
                    return;
                }
                self.set_provider_status(ProviderStatus::Ready);
                self.last_transcript = Some(text.clone());

                match insert_transcript(
                    &text,
                    self.target_window,
                    self.controller_hwnd,
                    self.config.general.paste_mode,
                    completion.clipboard,
                    self.config.general.restore_clipboard_delay_ms,
                ) {
                    Ok(PasteOutcome::Pasted) => {
                        self.pill_state.enter_success();
                    }
                    Ok(PasteOutcome::LeftOnClipboard) => {
                        self.pill_state.enter_error("Copied, press Ctrl+V", false);
                    }
                    Err(err) => {
                        self.pill_state.enter_error(err, false);
                    }
                }

                if self.config.training.enabled && !self.provider.is_demo() && !self.mic_lost {
                    self.training.record(
                        self.config.training.clone(),
                        TrainingSample {
                            samples: completion.samples,
                            text,
                            raw_text: completion.raw_text,
                            language: completion.language,
                            model: self.provider.display_name(),
                            prompt: self.config.effective_prompt(),
                            faintest: self.config.faintest_speech(),
                            retried: self.retried_session,
                            model_stuck: completion.model_stuck,
                        },
                    );
                    self.schedule_settings_refresh();
                }
                self.retried_session = false;
            }
            Err(err) => {
                self.play(Click::Error);
                // Even when trying again right now is pointless, the words are not lost.
                self.failed_audio = Some(completion.samples);
                self.set_provider_status(ProviderStatus::Failed(one_line(&err.detail)));
                self.pill_state.enter_error(err.short_message, err.retryable);
            }
        }
    }

    fn on_shortcut(&mut self) {
        self.toggle();
        self.held_to_talk = self.recording.is_some() && self.config.general.recording_mode == RecordingMode::PushToTalk;
    }

    /// Start talking, or stop.
    fn toggle(&mut self) {
        // A pill on its way out is already finished with, so never swallow the press.
        if self.pill_state.dismissing || self.preview_step > 0 {
            self.start_recording();
            return;
        }
        match self.pill_state.phase {
            PillPhase::Hidden | PillPhase::Success | PillPhase::Error { .. } => {
                self.start_recording();
            }
            PillPhase::Starting | PillPhase::Listening => {
                if !self.held_to_talk {
                    self.stop_and_transcribe();
                }
            }
            PillPhase::Processing => {
                if self.pill_state.phase_started_at.elapsed() > DOUBLE_TAP {
                    self.cancel_session();
                }
            }
        }
    }

    fn should_auto_stop_on_silence(&self, quiet_after_speech_ms: Option<u32>) -> bool {
        !self.held_to_talk
            && self.config.auto_stop_silence_ms().is_some_and(|limit_ms| {
                quiet_after_speech_ms.is_some_and(|quiet_ms| quiet_ms >= limit_ms)
            })
    }

    fn tick_animation(&mut self) {
        // A last message can still arrive after the pill has gone.
        let Some(now) = self.pacer.as_ref().map(FramePacer::last_refresh) else {
            return;
        };

        if self.held_to_talk && self.recording.is_some() && !self.is_shortcut_held() {
            self.stop_and_transcribe();
        }
        // Out of time, out of microphone, or silent long enough after speaking (when enabled).
        let quiet_ms = self
            .recording
            .as_ref()
            .and_then(|r| r.meter().quiet_after_speech_ms());
        let silence_timed_out = self.should_auto_stop_on_silence(quiet_ms);
        if self.pill_state.phase == PillPhase::Listening
            && (silence_timed_out || self.recording.as_ref().is_some_and(|r| r.meter().ended()))
        {
            self.stop_and_transcribe();
        }

        let (bars, level) = if self.preview_step > 0 && self.pill_state.phase == PillPhase::Listening {
            let t = self.pill_state.anim_time;
            let mut synth = [0.0f32; crate::state::BAR_COUNT];
            let center = (crate::state::BAR_COUNT as f32 - 1.0) * 0.5;
            for (i, slot) in synth.iter_mut().enumerate() {
                let c = (i as f32 - center) / center;
                let bell = 1.0 - 0.55 * c * c;
                let wave = 0.5 + 0.5 * (t * 7.5 + i as f32 * 0.65).sin();
                *slot = (0.18 + 0.78 * wave * bell).clamp(0.0, 1.0);
            }
            (synth, 0.72)
        } else {
            self.recording
                .as_ref()
                .map(|r| r.meter().read_bars())
                .unwrap_or_default()
        };

        let finished_hiding = self.pill_state.tick(now, &bars, level);
        if finished_hiding {
            self.pacer = None;
            if let Some(ref pw) = self.pill_window {
                pw.hide();
            }
            if let Some(clicks) = &self.clicks {
                clicks.rest();
            }
            if self.provider_outdated {
                self.restart_provider();
            }
        } else {
            self.render_at(now);
        }
    }

    fn render_now(&self) {
        self.render_at(Instant::now());
    }

    fn render_at(&self, now: Instant) {
        if let Some(ref pw) = self.pill_window {
            pw.present(&self.pill_state.snapshot(now), self.config.pill.style);
        }
    }

    fn reload_config(&mut self) {
        if let Ok(new_cfg) = EchoConfig::load_from(&self.config_path) {
            self.config = new_cfg;
            let _ = crate::startup::sync(self.config.general.launch_at_startup);
            self.set_up_clicks();
            self.training.reconfigure(self.config.training.clone());
            self.restart_provider();
            self.register_primary_hotkey();
            self.refresh_settings();
        }
    }

    /// Start over with the engine and the model the settings ask for now.
    fn restart_provider(&mut self) {
        // Whatever is being said right now is still for the old one.
        self.provider_outdated = self.pill_state.is_active_session();
        if !self.provider_outdated {
            self.provider.shutdown();
            self.provider = build_provider(&self.config);
            self.watch_provider();
            self.update_tray_icon(self.tray_active_shown);
            self.refresh_settings();
        }
    }

    fn use_model(&mut self, model: Option<&Path>) {
        if self.config.use_model(model) {
            self.save_config();
        }
        self.restart_provider();
    }

    fn settings_model(&self) -> SettingsModel {
        let status_tone = match &self.provider_status {
            ProviderStatus::Ready => StatusTone::Ready,
            ProviderStatus::Starting | ProviderStatus::Loading => StatusTone::Starting,
            ProviderStatus::Failed(_) | ProviderStatus::Unavailable(_) => StatusTone::Failed,
        };
        SettingsModel {
            config: self.config.clone(),
            provider_name: self.provider.display_name(),
            status_label: self.provider_status.short_label().to_string(),
            status_tone,
            hotkey_error: self.hotkey_error.clone(),
            devices: self.cached_devices.clone(),
            models: engine::models(),
            training_stats: self.training.stats(),
        }
    }

    fn refresh_settings(&self) {
        if let Some(ref win) = self.settings_window {
            win.update(self.settings_model());
        }
    }

    /// Refresh Settings shortly after an async training worker command completes.
    fn schedule_settings_refresh(&self) {
        if self.settings_window.is_none() {
            return;
        }
        let controller = self.controller_hwnd.0 as isize;
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            unsafe {
                let hwnd = HWND(controller as *mut std::ffi::c_void);
                let _ = PostMessageW(Some(hwnd), WM_SETTINGS_REFRESH, WPARAM(0), LPARAM(0));
            }
        });
    }

    fn close_settings_now(&mut self) {
        if self.hotkey_capture_active {
            self.hotkey_capture_active = false;
            self.register_primary_hotkey();
        }
        self.settings_window = None;
        self.cached_devices.clear();
    }

    fn apply_settings_action(&mut self, action: SettingsAction) {
        match action {
            SettingsAction::Close => {
                if self.hotkey_capture_active {
                    self.hotkey_capture_active = false;
                    self.register_primary_hotkey();
                }
                if let Some(ref win) = self.settings_window {
                    win.hide();
                }
                unsafe {
                    let _ = PostMessageW(
                        Some(self.controller_hwnd),
                        WM_SETTINGS_CLOSED,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
                return;
            }
            SettingsAction::BeginCaptureHotkey => {
                unsafe {
                    let _ = UnregisterHotKey(Some(self.controller_hwnd), HOTKEY_PRIMARY_ID);
                }
                self.hotkey_capture_active = true;
                if let Some(ref win) = self.settings_window {
                    win.set_capturing_hotkey(true);
                }
                return;
            }
            SettingsAction::CancelCaptureHotkey => {
                self.hotkey_capture_active = false;
                self.register_primary_hotkey();
                if let Some(ref win) = self.settings_window {
                    win.set_capturing_hotkey(false);
                }
            }
            SettingsAction::SetHotkey(spec) => {
                self.hotkey_capture_active = false;
                self.config.general.hotkey = spec;
                self.register_primary_hotkey();
                self.save_config();
            }
            SettingsAction::SetRecordingMode(mode) => {
                self.config.general.recording_mode = mode;
                self.save_config();
            }
            SettingsAction::ToggleAutoStop => {
                self.config.general.auto_stop_on_silence = !self.config.general.auto_stop_on_silence;
                self.save_config();
            }
            SettingsAction::SetAutoStopSeconds { seconds, commit } => {
                self.config.general.auto_stop_silence_seconds = seconds.clamp(1.0, 60.0);
                if commit {
                    self.save_config();
                }
            }
            SettingsAction::ToggleSoundEffects => {
                self.config.general.sound_effects = !self.config.general.sound_effects;
                self.set_up_clicks();
                self.save_config();
            }
            SettingsAction::SetSoundVolume { volume, commit } => {
                self.config.general.sound_volume = volume.clamp(0.0, 1.0);
                if commit {
                    self.save_config();
                    self.play(Click::Start);
                }
            }
            SettingsAction::ToggleLaunchAtStartup => {
                let desired = !self.config.general.launch_at_startup;
                match crate::startup::sync(desired) {
                    Ok(()) => {
                        self.config.general.launch_at_startup = desired;
                        self.save_config();
                    }
                    Err(err) => {
                        self.show_pill();
                        self.pill_state.enter_error(one_line(&err), false);
                    }
                }
            }
            SettingsAction::SetPasteMode(mode) => {
                self.config.general.paste_mode = mode;
                self.save_config();
            }
            SettingsAction::ToggleRestoreClipboard => {
                self.config.general.restore_clipboard = !self.config.general.restore_clipboard;
                self.save_config();
            }
            SettingsAction::SelectMicDevice(id) => {
                self.config.audio.device_id = id.unwrap_or_default();
                self.save_config();
            }
            SettingsAction::RefreshMicDevices => {
                self.cached_devices = list_devices();
            }
            SettingsAction::ToggleNoiseSuppression => {
                self.config.audio.noise_suppression = !self.config.audio.noise_suppression;
                self.save_config();
            }
            SettingsAction::ToggleAutoGain => {
                self.config.audio.auto_gain = !self.config.audio.auto_gain;
                self.save_config();
            }
            SettingsAction::SetSilenceThreshold { threshold, commit } => {
                self.config.transcription.silence_rms_threshold = threshold.clamp(0.0, 0.05);
                if commit {
                    self.save_config();
                }
            }
            SettingsAction::SetMaxRecordingSeconds(secs) => {
                self.config.transcription.max_recording_seconds = secs.clamp(15, 3600);
                self.save_config();
            }
            SettingsAction::SetProvider(kind) => {
                self.config.transcription.provider = kind;
                self.save_config();
                self.restart_provider();
            }
            SettingsAction::SelectModel(path) => {
                self.use_model(path.as_deref());
            }
            SettingsAction::AddModel => {
                if let Ok(echo) = std::env::current_exe() {
                    open(&echo.with_file_name("add-model.exe"));
                }
            }
            SettingsAction::ToggleLocalAutoStart => {
                self.config.transcription.local.auto_start =
                    !self.config.transcription.local.auto_start;
                self.save_config();
            }
            SettingsAction::SetSleepAfterMinutes(mins) => {
                self.config.transcription.local.sleep_after_minutes = mins;
                self.save_config();
                self.restart_provider();
            }
            SettingsAction::SetLanguage(lang) => {
                self.config.transcription.language = lang;
                self.save_config();
            }
            SettingsAction::SetPillStyle(style) => {
                self.config.pill.style = style;
                self.save_config();
                self.render_now();
            }
            SettingsAction::ToggleRememberPosition => {
                self.config.pill.remember_position = !self.config.pill.remember_position;
                self.save_config();
            }
            SettingsAction::PreviewPill => self.start_visual_preview(),
            SettingsAction::ResetPillPosition => {
                self.config.pill.anchor_x = 0.5;
                self.config.pill.bottom_offset_dip = 24;
                self.save_config();
                if let Some(ref pw) = self.pill_window {
                    pw.position_on_monitor(
                        self.target_window.hwnd(),
                        self.config.pill.anchor_x,
                        self.config.pill.bottom_offset_dip,
                    );
                }
            }
            SettingsAction::ToggleTrainingEnabled => {
                self.config.training.enabled = !self.config.training.enabled;
                self.save_config();
            }
            SettingsAction::OpenTrainingReview => self.open_review_ui(),
            SettingsAction::FlagLastClip => {
                self.training.flag_last_for_review();
                self.schedule_settings_refresh();
            }
            SettingsAction::DeleteLastClip => {
                self.training.delete_last();
                self.schedule_settings_refresh();
            }
            SettingsAction::OpenTrainingFolder => {
                let folder = self.training.folder().to_path_buf();
                let _ = std::fs::create_dir_all(&folder);
                open(&folder);
            }
            SettingsAction::OpenConfigFile => {
                self.save_config();
                open(&self.config_path);
            }
            SettingsAction::ReloadConfig => {
                self.reload_config();
                return;
            }
        }
        self.refresh_settings();
    }

    fn save_config(&self) {
        let _ = self.config.save_to(&self.config_path);
    }

    fn start_visual_preview(&mut self) {
        self.cancel_session();
        self.show_pill();
        self.pill_state.enter_listening();
        self.set_preview_step(1, 2200);
    }

    fn advance_visual_preview(&mut self) {
        match self.preview_step {
            0 => {} // Ended while this step was already on its way.
            1 => {
                self.pill_state.enter_processing();
                self.set_preview_step(2, 1400);
            }
            _ => {
                self.pill_state.enter_success();
                self.end_preview();
            }
        }
    }

    fn set_preview_step(&mut self, step: u8, millis: u32) {
        self.preview_step = step;
        unsafe {
            SetTimer(Some(self.controller_hwnd), TIMER_PREVIEW_ID, millis, None);
        }
    }

    fn end_preview(&mut self) {
        if self.preview_step > 0 {
            self.preview_step = 0;
            unsafe {
                let _ = KillTimer(Some(self.controller_hwnd), TIMER_PREVIEW_ID);
            }
        }
    }

    fn build_context_menu(&mut self) -> Option<HMENU> {
        unsafe {
            let menu = CreatePopupMenu().ok()?;

            let status_header = format!(
                "Echo · {} ({})",
                self.provider.display_name(),
                self.provider_status.short_label()
            );
            append_item(menu, 0, &status_header, MF_STRING.0 | MF_GRAYED.0);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);

            let rec_label = if self.pill_state.is_active_session() {
                format!("Stop Dictation ({})", self.config.general.hotkey)
            } else {
                format!("Start Dictation ({})", self.config.general.hotkey)
            };
            append_item(menu, CMD_TOGGLE_RECORD, &rec_label, MF_STRING.0);

            if let Some(ref samples) = self.failed_audio {
                let secs = samples.len() / TARGET_SAMPLE_RATE as usize;
                let label = format!("Retry Failed Dictation ({}:{:02})", secs / 60, secs % 60);
                append_item(menu, CMD_RETRY_FAILED, &label, MF_STRING.0);
            }
            if self.last_transcript.is_some() {
                append_item(menu, CMD_COPY_LAST, "Copy Last Transcript", MF_STRING.0);
                append_item(menu, CMD_PASTE_LAST, "Paste Last Transcript", MF_STRING.0);
            }

            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);

            let auto_stop_label = format!(
                "Auto-Stop on Silence ({})",
                format_seconds(self.config.effective_auto_stop_seconds())
            );
            append_checked(
                menu,
                CMD_AUTO_STOP_TOGGLE,
                &auto_stop_label,
                self.config.general.auto_stop_on_silence,
            );
            append_item(menu, CMD_OPEN_SETTINGS, "Settings…", MF_STRING.0);

            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            append_item(menu, CMD_QUIT, "Quit Echo", MF_STRING.0);
            Some(menu)
        }
    }

    fn execute_menu_command(&mut self, cmd: u32) {
        match cmd {
            CMD_TOGGLE_RECORD => self.toggle(),
            CMD_RETRY_FAILED if !self.pill_state.is_active_session() => self.retry_failed_audio(),
            CMD_COPY_LAST => {
                if let Some(ref text) = self.last_transcript {
                    let _ = copy_to_clipboard_only(self.controller_hwnd, text);
                }
            }
            CMD_PASTE_LAST => {
                if let Some(ref text) = self.last_transcript {
                    let restore = self.config.general.restore_clipboard;
                    let _ = insert_transcript(
                        text,
                        TargetWindow::capture_current(),
                        self.controller_hwnd,
                        self.config.general.paste_mode,
                        restore
                            .then(|| ClipboardSnapshot::take(self.controller_hwnd))
                            .flatten(),
                        self.config.general.restore_clipboard_delay_ms,
                    );
                }
            }
            CMD_AUTO_STOP_TOGGLE => {
                self.config.general.auto_stop_on_silence = !self.config.general.auto_stop_on_silence;
                self.save_config();
                self.refresh_settings();
            }
            CMD_QUIT => unsafe {
                PostQuitMessage(0);
            },
            _ => {}
        }
    }
    fn open_review_ui(&mut self) {
        if self.review_server.is_none() {
            if let Some(client) = self.training.client() {
                self.review_server = ReviewServer::start(client).ok();
            }
        }
        if let Some(ref server) = self.review_server {
            open_target(&server.url());
        }
    }
}

/// Open a file, folder, URL, or program the way a double click does.
fn open(path: &Path) {
    open_target(&path.to_string_lossy());
}

fn open_target(target: &str) {
    let target: Vec<u16> = target.encode_utf16().chain([0]).collect();
    unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(target.as_ptr()), None, None, SW_SHOWNORMAL);
    }
}

/// Whether the Windows taskbar uses dark chrome (`SystemUsesLightTheme == 0`).
fn is_dark_taskbar() -> bool {
    let mut light: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut light).cast()),
            Some(&raw mut size),
        )
    };
    if status.is_ok() {
        light == 0
    } else {
        true
    }
}

/// The size Windows shows tray icons at on the main screen, so ours is never resampled.
fn tray_icon_size() -> u32 {
    let (mut dpi, mut dpi_y) = (96, 96);
    unsafe {
        let main_screen = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
        let _ = GetDpiForMonitor(main_screen, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        GetSystemMetricsForDpi(SM_CXSMICON, dpi).clamp(16, 64) as u32
    }
}

/// Format seconds cleanly for menu labels (e.g. `6.0` -> `"6s"`, `5.5` -> `"5.5s"`).
fn format_seconds(secs: f32) -> String {
    if (secs - secs.round()).abs() < 0.05 {
        format!("{}s", secs.round() as u32)
    } else {
        format!("{secs:.1}s")
    }
}

/// The start of a longer message, for a menu or tooltip.
fn one_line(text: &str) -> String {
    const MAX_CHARS: usize = 100;
    let line = text.trim().lines().next().unwrap_or_default();
    if line.chars().count() <= MAX_CHARS {
        return line.to_string();
    }
    line.chars().take(MAX_CHARS).chain(['…']).collect()
}

/// Open (or focus) the native `tiny-skia` Settings window on demand.
fn open_settings_window(state: &Rc<RefCell<AppState>>) {
    let model = {
        let Ok(mut st) = state.try_borrow_mut() else {
            return;
        };
        st.cached_devices = list_devices();
        let model = st.settings_model();
        if let Some(ref win) = st.settings_window {
            win.update(model);
            win.focus();
            return;
        }
        model
    };

    let weak: Weak<RefCell<AppState>> = Rc::downgrade(state);
    let callback = Box::new(move |action: SettingsAction| {
        if let Some(state_rc) = weak.upgrade() {
            if let Ok(mut st) = state_rc.try_borrow_mut() {
                st.apply_settings_action(action);
            }
        }
    });

    if let Ok(window) = SettingsWindow::open(model, callback) {
        if let Ok(mut st) = state.try_borrow_mut() {
            st.settings_window = Some(window);
        }
    }
}

/// Borrow an extra `Rc` handle from the raw pointer stashed in `GWLP_USERDATA`.
unsafe fn clone_state_rc(ptr: *const RefCell<AppState>) -> Rc<RefCell<AppState>> {
    Rc::increment_strong_count(ptr);
    Rc::from_raw(ptr)
}

/// Show the menu and run whatever is picked. The menu runs its own message loop, so nothing
/// may be borrowed while it is open: the pill has to keep moving, the shortcut has to keep
/// working, and a transcript that arrives meanwhile must not be lost.
fn show_context_menu(state: &Rc<RefCell<AppState>>, x: i32, y: i32) {
    let (menu, owner) = {
        let Ok(mut st) = state.try_borrow_mut() else {
            return;
        };
        if st.menu_open {
            return;
        }
        let Some(menu) = st.build_context_menu() else {
            return;
        };
        st.menu_open = true;
        // The pointer is about to leave for the menu, and the pill won't hear about it.
        st.pill_state.hovered = HitZone::None;
        (menu, st.controller_hwnd)
    };

    // A menu only closes on an outside click if its owner has the keyboard, so borrow it and
    // hand it straight back to the app being worked in.
    let working_in = TargetWindow::capture_current();
    let cmd = unsafe {
        let _ = SetForegroundWindow(owner);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
            x,
            y,
            Some(0),
            owner,
            None,
        );
        let _ = DestroyMenu(menu);
        cmd.0 as u32
    };
    // Unless another window was clicked instead, which is a choice of its own.
    if cmd != CMD_OPEN_SETTINGS && unsafe { GetForegroundWindow() } == owner {
        working_in.focus();
    }

    if let Ok(mut st) = state.try_borrow_mut() {
        st.menu_open = false;
    }
    if cmd == CMD_OPEN_SETTINGS {
        open_settings_window(state);
    } else if cmd != 0 {
        if let Ok(mut st) = state.try_borrow_mut() {
            st.execute_menu_command(cmd);
        }
    }
}

fn handle_pill_action(state: &Rc<RefCell<AppState>>, action: PillAction) {
    if let PillAction::OpenPillMenu(x, y) = action {
        show_context_menu(state, x, y);
        return;
    }
    let Ok(mut st) = state.try_borrow_mut() else {
        return;
    };
    match action {
        PillAction::HoverChanged(zone) => {
            if st.pill_state.hovered != zone {
                st.pill_state.hovered = zone;
                st.render_now();
            }
        }
        PillAction::PressChanged(zone) => {
            if st.pill_state.pressed != zone {
                st.pill_state.pressed = zone;
                st.render_now();
            }
        }
        PillAction::ClickCancel => {
            if matches!(st.pill_state.phase, PillPhase::Error { .. }) {
                st.failed_audio = None;
            }
            st.cancel_session();
        }
        PillAction::ClickStop if st.preview_step > 0 => st.advance_visual_preview(),
        PillAction::ClickStop => st.stop_and_transcribe(),
        PillAction::ClickRetry => st.retry_failed_audio(),
        PillAction::OpenPillMenu(..) => {}
        PillAction::PositionDragged {
            anchor_x,
            bottom_offset_dip,
        } => {
            if st.config.pill.remember_position {
                st.config.pill.anchor_x = anchor_x;
                st.config.pill.bottom_offset_dip = bottom_offset_dip;
                st.save_config();
            }
        }
    }
}

unsafe fn append_item(menu: HMENU, id: u32, text: &str, flags: u32) {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let _ = AppendMenuW(
        menu,
        windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS(flags),
        id as usize,
        PCWSTR(wide.as_ptr()),
    );
}

unsafe fn append_checked(menu: HMENU, id: u32, text: &str, checked: bool) {
    let flags = MF_STRING.0 | if checked { MF_CHECKED.0 } else { 0 };
    append_item(menu, id, text, flags);
}

unsafe extern "system" fn controller_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<AppState>;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let taskbar_msg = (*ptr).try_borrow().map(|s| s.taskbar_created_msg).unwrap_or(0);
    if taskbar_msg != 0 && msg == taskbar_msg {
        if let Ok(mut st) = (*ptr).try_borrow_mut() {
            st.on_taskbar_created();
        }
        return LRESULT(0);
    }

    match msg {
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            if let Ok(mut st) = (*ptr).try_borrow_mut() {
                if id == HOTKEY_PRIMARY_ID {
                    st.on_shortcut();
                } else if id == HOTKEY_CANCEL_ID {
                    st.cancel_session();
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if let Ok(mut st) = (*ptr).try_borrow_mut() {
                if wparam.0 == TIMER_PREVIEW_ID {
                    st.advance_visual_preview();
                }
            }
            LRESULT(0)
        }
        WM_FRAME => {
            // Skip frames that piled up while something else had the thread.
            let mut stale = MSG::default();
            while PeekMessageW(&mut stale, Some(hwnd), WM_FRAME, WM_FRAME, PM_REMOVE).as_bool() {}
            if let Ok(mut st) = (*ptr).try_borrow_mut() {
                st.tick_animation();
            }
            LRESULT(0)
        }
        WM_MIC_READY => {
            let raw = lparam.0 as *mut MicReady;
            if !raw.is_null() {
                let ready = *Box::from_raw(raw);
                if let Ok(mut st) = (*ptr).try_borrow_mut() {
                    st.on_mic_ready(ready);
                }
            }
            LRESULT(0)
        }
        WM_PROVIDER_STATUS => {
            let raw = lparam.0 as *mut StatusUpdate;
            if !raw.is_null() {
                let update = *Box::from_raw(raw);
                if let Ok(mut st) = (*ptr).try_borrow_mut() {
                    st.on_provider_status(update);
                }
            }
            LRESULT(0)
        }
        WM_NEW_MODEL => {
            if let Ok(mut st) = (*ptr).try_borrow_mut() {
                st.use_model(None);
            }
            LRESULT(0)
        }
        WM_SETTINGS_CLOSED => {
            if let Ok(mut st) = (*ptr).try_borrow_mut() {
                st.close_settings_now();
            }
            LRESULT(0)
        }
        WM_SETTINGS_REFRESH => {
            if let Ok(st) = (*ptr).try_borrow() {
                st.refresh_settings();
            }
            LRESULT(0)
        }
        WM_TRANSCRIBE_DONE => {
            let raw = lparam.0 as *mut TranscribeCompletion;
            if !raw.is_null() {
                let completion = *Box::from_raw(raw);
                if let Ok(mut st) = (*ptr).try_borrow_mut() {
                    st.on_transcribe_done(completion);
                }
            }
            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let event = (lparam.0 & 0xFFFF) as u32;
            match event {
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    let mut pt = POINT::default();
                    if GetCursorPos(&mut pt).is_ok() {
                        let state_rc = clone_state_rc(ptr);
                        show_context_menu(&state_rc, pt.x, pt.y);
                    }
                }
                WM_LBUTTONUP => {
                    if let Ok(mut st) = (*ptr).try_borrow_mut() {
                        // A double-click ends with one more of these, right after it has
                        // started the preview.
                        if st.preview_step == 0 {
                            st.toggle();
                        }
                    }
                }
                WM_LBUTTONDBLCLK => {
                    if let Ok(mut st) = (*ptr).try_borrow_mut() {
                        st.start_visual_preview();
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if let Ok(mut st) = (*ptr).try_borrow_mut() {
                st.on_theme_changed();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;
    use std::collections::HashSet;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMenuItemCount, GetMenuItemID, GetMenuState, GetMenuStringW, GetSubMenu, MF_BYPOSITION,
    };

    /// An app without windows, in demo mode and silent.
    fn app() -> AppState {
        let mut config = EchoConfig::default();
        config.transcription.provider = ProviderKind::Demo;
        config.general.sound_effects = false;
        config.training.folder = std::env::temp_dir()
            .join(format!("echo_menu_test_empty_{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        AppState::new(HWND::default(), config, PathBuf::new()).unwrap()
    }

    /// Every line of a menu and what it does. Submenus are indented, ticked lines start with a star.
    unsafe fn read(menu: HMENU, indent: &str, lines: &mut Vec<(String, u32)>) {
        for at in 0..GetMenuItemCount(Some(menu)) {
            let mut text = [0u16; 128];
            let length = GetMenuStringW(menu, at as u32, Some(&mut text), MF_BYPOSITION) as usize;
            let ticked = GetMenuState(menu, at as u32, MF_BYPOSITION) & MF_CHECKED.0 != 0;
            let text = String::from_utf16_lossy(&text[..length]);
            lines.push((format!("{indent}{}{text}", if ticked { "*" } else { "" }), GetMenuItemID(menu, at)));
            let inner = GetSubMenu(menu, at);
            if !inner.is_invalid() {
                read(inner, &format!("{indent}  "), lines);
            }
        }
    }

    #[test]
    fn the_menu_offers_everything_once() {
        let mut app = app();
        app.last_transcript = Some("Hello".into());
        app.failed_audio = Some(vec![0; 65 * TARGET_SAMPLE_RATE as usize]);
        let mut lines = Vec::new();
        unsafe {
            let menu = app.build_context_menu().unwrap();
            read(menu, "", &mut lines);
            let _ = DestroyMenu(menu);
        }
        let texts: Vec<&str> = lines.iter().map(|(text, _)| text.as_str()).collect();
        for line in [
            "Start Dictation (Ctrl+Shift+Space)",
            "Retry Failed Dictation (1:05)",
            "Copy Last Transcript",
            "Paste Last Transcript",
            "Auto-Stop on Silence (6s)",
            "Settings…",
            "Quit Echo",
        ] {
            assert!(texts.contains(&line), "{line:?} is missing in {texts:#?}");
        }

        // Separators have no number, and neither do submenus.
        let commands: Vec<u32> = lines.iter().map(|&(_, id)| id).filter(|&id| id != 0 && id != u32::MAX).collect();
        assert_eq!(commands.iter().collect::<HashSet<_>>().len(), commands.len(), "{commands:?}");
    }

    #[test]
    fn a_dictation_is_finished_with_the_engine_it_was_begun_with() {
        let mut app = app();
        let before = Arc::clone(&app.provider);
        app.pill_state.begin_starting(1);
        app.restart_provider();
        assert!(Arc::ptr_eq(&app.provider, &before) && app.provider_outdated);
        app.pill_state.force_hidden();
        app.restart_provider();
        assert!(!Arc::ptr_eq(&app.provider, &before) && !app.provider_outdated);
    }

    #[test]
    fn auto_stop_and_mic_settings_actions_behave_as_expected() {
        let mut app = app();
        // Auto-stop is off by default and never fires when disabled.
        assert!(!app.config.general.auto_stop_on_silence);
        assert!(!app.should_auto_stop_on_silence(Some(10_000)));

        // Toggle ON -> fires once silence after speech reaches configured delay (default 6s).
        app.execute_menu_command(CMD_AUTO_STOP_TOGGLE);
        assert!(app.config.general.auto_stop_on_silence);
        assert!(!app.should_auto_stop_on_silence(None));
        assert!(!app.should_auto_stop_on_silence(Some(5_900)));
        assert!(app.should_auto_stop_on_silence(Some(6_000)));

        // Switching delay via Settings updates the threshold immediately.
        app.apply_settings_action(SettingsAction::SetAutoStopSeconds {
            seconds: 5.0,
            commit: true,
        });
        assert!(app.should_auto_stop_on_silence(Some(5_000)));
        app.apply_settings_action(SettingsAction::SetAutoStopSeconds {
            seconds: 7.0,
            commit: true,
        });
        assert!(!app.should_auto_stop_on_silence(Some(6_500)));
        assert!(app.should_auto_stop_on_silence(Some(7_000)));

        // Never fires while Push-to-Talk is actively held.
        app.held_to_talk = true;
        assert!(!app.should_auto_stop_on_silence(Some(10_000)));
        app.held_to_talk = false;

        // Mic quality toggles flip independently via Settings actions.
        assert!(app.config.audio.noise_suppression && app.config.audio.auto_gain);
        app.apply_settings_action(SettingsAction::ToggleNoiseSuppression);
        assert!(!app.config.audio.noise_suppression && app.config.audio.auto_gain);
        app.apply_settings_action(SettingsAction::ToggleAutoGain);
        assert!(!app.config.audio.noise_suppression && !app.config.audio.auto_gain);
    }
}
