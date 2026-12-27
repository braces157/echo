use crate::config::PasteMode;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
    GetClipboardSequenceNumber, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC, VIRTUAL_KEY, VK_CONTROL, VK_INSERT, VK_LCONTROL, VK_LMENU, VK_LSHIFT,
    VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_V,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowTextLengthW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SetForegroundWindow,
    GWL_EXSTYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

const CF_UNICODETEXT_U32: u32 = 13;

#[derive(Debug, Clone, Copy)]
pub struct TargetWindow {
    pub hwnd_raw: isize,
}

impl TargetWindow {
    /// The window being worked in. Using the tray icon hands focus to the taskbar or to Echo,
    /// so look past those to the app underneath.
    pub fn capture_current() -> Self {
        let focused = unsafe { GetForegroundWindow() };
        let hwnd = if is_in_passing(focused) {
            front_app_window().unwrap_or(focused)
        } else {
            focused
        };
        Self {
            hwnd_raw: hwnd.0 as isize,
        }
    }

    /// Give this window the keyboard, if something else has it. Returns whether it does now.
    pub fn focus(&self) -> bool {
        if !self.is_valid() || !takes_text(self.hwnd()) {
            return false;
        }
        let has_focus = || unsafe { GetForegroundWindow() } == self.hwnd();
        if has_focus() {
            return true;
        }
        let _ = unsafe { SetForegroundWindow(self.hwnd()) };
        for _ in 0..10 {
            if has_focus() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd_raw as *mut std::ffi::c_void)
    }

    pub fn is_valid(&self) -> bool {
        self.hwnd_raw != 0 && unsafe { IsWindow(Some(self.hwnd())).as_bool() }
    }
}

/// Whether pasting into this window could ever be what was meant.
fn takes_text(hwnd: HWND) -> bool {
    const DESKTOP: [&str; 2] = ["Progman", "WorkerW"];
    !hwnd.0.is_null() && !is_in_passing(hwnd) && !DESKTOP.contains(&class_name(hwnd).as_str())
}

/// The taskbar, its flyouts and Echo take the keyboard on the way to something else.
fn is_in_passing(hwnd: HWND) -> bool {
    const SHELL: [&str; 5] = [
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "NotifyIconOverflowWindow",
        "TopLevelWindowForOverflowXamlIsland",
        "XamlExplorerHostIslandWindow",
    ];
    if hwnd.0.is_null() {
        return false;
    }
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid == std::process::id() || SHELL.contains(&class_name(hwnd).as_str())
}

/// The frontmost ordinary app window, in the order Alt+Tab would list them.
fn front_app_window() -> Option<HWND> {
    unsafe extern "system" fn visit(hwnd: HWND, found: LPARAM) -> BOOL {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let mut cloaked = 0u32;
        // Suspended store apps report themselves visible but are cloaked by the compositor.
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut std::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let ordinary = IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && cloaked == 0
            && style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) == 0
            && GetWindowTextLengthW(hwnd) > 0
            && takes_text(hwnd);
        if ordinary {
            *(found.0 as *mut Option<HWND>) = Some(hwnd);
        }
        (!ordinary).into()
    }

    let mut found: Option<HWND> = None;
    unsafe {
        // Stops with an "error" as soon as a window is found.
        let _ = EnumWindows(Some(visit), LPARAM(&mut found as *mut _ as isize));
    }
    found
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..len])
}

#[derive(Debug, Clone)]
pub enum PasteOutcome {
    Pasted,
    /// Echo can't type into the app being used, so the text is waiting on the clipboard.
    LeftOnClipboard,
}

/// Insert transcribed text into the target foreground window safely.
pub fn insert_transcript(
    text: &str,
    target: TargetWindow,
    owner_hwnd: HWND,
    mode: PasteMode,
    previous_clipboard: Option<ClipboardSnapshot>,
    restore_delay_ms: u64,
) -> Result<PasteOutcome, String> {
    if text.is_empty() {
        return Ok(PasteOutcome::Pasted);
    }

    wait_for_modifiers_release(Duration::from_millis(450));

    // Follow the user if they moved to another app, but never paste into the taskbar.
    let focused = unsafe { GetForegroundWindow() };
    let app = if takes_text(focused) {
        Some(focused)
    } else {
        target.focus().then(|| target.hwnd())
    };
    let Some(app) = app.filter(|&app| !ignores_our_keys(app)) else {
        set_clipboard_unicode(owner_hwnd, text, false)?;
        return Ok(PasteOutcome::LeftOnClipboard);
    };
    let terminal = is_terminal_window(app);

    if mode == PasteMode::Unicode
        && text.chars().count() <= 180
        && !terminal
        && send_unicode_string(text).is_ok()
    {
        return Ok(PasteOutcome::Pasted);
    }

    if let Err(err) = set_clipboard_unicode(owner_hwnd, text, previous_clipboard.is_some()) {
        // Another app is holding on to the clipboard, so type the text out instead.
        return send_unicode_string(text).map(|()| PasteOutcome::Pasted).map_err(|_| err);
    }
    let seq_after_set = unsafe { GetClipboardSequenceNumber() };

    if !send_paste_chord(terminal) {
        return Ok(PasteOutcome::LeftOnClipboard);
    }

    if let Some(previous) = previous_clipboard {
        let delay = Duration::from_millis(restore_delay_ms.clamp(120, 1500));
        let owner_raw = owner_hwnd.0 as isize;
        thread::spawn(move || {
            thread::sleep(delay);
            // Leave it alone if anything has been copied since.
            if unsafe { GetClipboardSequenceNumber() } == seq_after_set {
                previous.restore(HWND(owner_raw as *mut std::ffi::c_void));
            }
        });
    }

    Ok(PasteOutcome::Pasted)
}

pub fn copy_to_clipboard_only(owner_hwnd: HWND, text: &str) -> Result<(), String> {
    set_clipboard_unicode(owner_hwnd, text, false)
}

pub fn wait_for_modifiers_release(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let keys = [
        VK_CONTROL,
        VK_LCONTROL,
        VK_RCONTROL,
        VK_SHIFT,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_MENU,
        VK_LMENU,
        VK_RMENU,
        VK_LWIN,
        VK_RWIN,
    ];
    while Instant::now() < deadline {
        let any_down = keys
            .iter()
            .any(|vk| unsafe { GetAsyncKeyState(vk.0 as i32) < 0 });
        if !any_down {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn is_terminal_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }

    let class = class_name(hwnd);
    if ["CASCADIA_HOSTING_WINDOW_CLASS", "ConsoleWindowClass", "mintty"]
        .iter()
        .any(|terminal| class.eq_ignore_ascii_case(terminal))
    {
        return true;
    }

    matches!(
        program_name(process_of(hwnd)).as_deref(),
        Some(
            "windowsterminal.exe"
                | "wt.exe"
                | "wezterm-gui.exe"
                | "alacritty.exe"
                | "mintty.exe"
                | "conemu64.exe"
                | "conemu.exe"
                | "kitty.exe"
                | "putty.exe"
                | "hyper.exe"
        )
    )
}

fn process_of(hwnd: HWND) -> u32 {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

/// File name of a running program, in lower case.
fn program_name(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let found = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        found.ok()?;
        let path = String::from_utf16_lossy(&path[..len as usize]);
        Some(path.rsplit('\\').next()?.to_lowercase())
    }
}

/// Windows drops keystrokes aimed at an app running as administrator, and reports success.
fn ignores_our_keys(hwnd: HWND) -> bool {
    match (integrity_level(process_of(hwnd)), integrity_level(std::process::id())) {
        (Some(theirs), Some(ours)) => theirs > ours,
        _ => false,
    }
}

/// How much Windows trusts a process: higher for one running as administrator.
fn integrity_level(pid: u32) -> Option<u32> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(process);
        opened.ok()?;

        // Room for the label and the identifier it points at.
        let mut label = [0u64; 16];
        let mut len = 0;
        let read = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(label.as_mut_ptr() as *mut std::ffi::c_void),
            std::mem::size_of_val(&label) as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        read.ok()?;
        let sid = (*(label.as_ptr() as *const TOKEN_MANDATORY_LABEL)).Label.Sid;
        let last = u32::from(*GetSidSubAuthorityCount(sid)).checked_sub(1)?;
        Some(*GetSidSubAuthority(sid, last))
    }
}

fn open_clipboard_retry(owner_hwnd: HWND) -> Result<(), String> {
    for _ in 0..8 {
        if unsafe { OpenClipboard(Some(owner_hwnd)).is_ok() } {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(15));
    }
    Err("Clipboard is busy".to_string())
}

/// Everything on the clipboard, so that dictating can borrow it and put it back. A copied
/// screenshot or file matters as much as copied text.
pub struct ClipboardSnapshot {
    formats: Vec<(u32, Vec<u8>)>,
    /// Windows counts how often the clipboard changes.
    sequence: u32,
}

impl ClipboardSnapshot {
    /// Enough for several 4K screenshots. Anything past this is not worth duplicating.
    const MAX_BYTES: usize = 256 * 1024 * 1024;

    /// Can be slow: the app that was copied from may have to produce the data on demand.
    pub fn take(owner_hwnd: HWND) -> Option<Self> {
        const CF_DIB: u32 = 8;
        const CF_DIBV5: u32 = 17;

        open_clipboard_retry(owner_hwnd).ok()?;
        let mut formats: Vec<(u32, Vec<u8>)> = Vec::new();
        let mut total = 0;
        let sequence;
        unsafe {
            let mut format = EnumClipboardFormats(0);
            while format != 0 {
                // Windows offers every picture both ways and converts between them itself.
                let duplicate = matches!(format, CF_DIB | CF_DIBV5)
                    && formats.iter().any(|(f, _)| matches!(*f, CF_DIB | CF_DIBV5));
                if holds_memory(format) && !duplicate {
                    if let Ok(handle) = GetClipboardData(format) {
                        let hmem = HGLOBAL(handle.0);
                        let size = GlobalSize(hmem);
                        let ptr = GlobalLock(hmem) as *const u8;
                        if !ptr.is_null() {
                            if total + size <= Self::MAX_BYTES {
                                total += size;
                                formats.push((format, std::slice::from_raw_parts(ptr, size).to_vec()));
                            }
                            let _ = GlobalUnlock(hmem);
                        }
                    }
                }
                format = EnumClipboardFormats(format);
            }
            // Data that is produced on demand counts as a change, so this comes last.
            sequence = GetClipboardSequenceNumber();
            let _ = CloseClipboard();
        }
        Some(Self { formats, sequence })
    }

    /// Whether this is still what is on the clipboard.
    pub fn is_current(&self) -> bool {
        self.sequence == unsafe { GetClipboardSequenceNumber() }
    }

    fn restore(&self, owner_hwnd: HWND) {
        if open_clipboard_retry(owner_hwnd).is_err() {
            return;
        }
        unsafe {
            if EmptyClipboard().is_ok() {
                for (format, data) in &self.formats {
                    let _ = put_on_clipboard(*format, data);
                }
                // It is already in the Win+V history from when it was first copied.
                mark_exclude_from_history("ExcludeClipboardContentFromMonitorProcessing");
                mark_exclude_from_history("CanIncludeInClipboardHistory");
            }
            let _ = CloseClipboard();
        }
    }
}

/// Formats whose handle is plain memory, as opposed to a GDI object or something private to
/// one app. Windows recreates the GDI ones from the rest.
fn holds_memory(format: u32) -> bool {
    !matches!(
        format,
        2 | 3 | 9 | 14 | 0x80 | 0x82 | 0x83 | 0x8E | 0x200..=0x2FF | 0x300..=0x3FF
    )
}

/// Hand a copy of `data` to the open clipboard.
unsafe fn put_on_clipboard(format: u32, data: &[u8]) -> windows::core::Result<()> {
    let hmem = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1))?;
    let dst = GlobalLock(hmem) as *mut u8;
    if dst.is_null() {
        let error = windows::core::Error::from_thread();
        let _ = GlobalFree(Some(hmem));
        return Err(error);
    }
    std::ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
    let _ = GlobalUnlock(hmem);
    if let Err(e) = SetClipboardData(format, Some(HANDLE(hmem.0))) {
        let _ = GlobalFree(Some(hmem));
        return Err(e);
    }
    Ok(())
}

fn set_clipboard_unicode(
    owner_hwnd: HWND,
    text: &str,
    exclude_from_history: bool,
) -> Result<(), String> {
    open_clipboard_retry(owner_hwnd)?;

    let wide: Vec<u8> = text
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_ne_bytes)
        .collect();
    unsafe {
        let written =
            EmptyClipboard().and_then(|()| put_on_clipboard(CF_UNICODETEXT_U32, &wide));
        if written.is_ok() && exclude_from_history {
            // Prevent temporary dictated paste from cluttering Win+V clipboard history
            mark_exclude_from_history("ExcludeClipboardContentFromMonitorProcessing");
            mark_exclude_from_history("CanIncludeInClipboardHistory");
        }
        let _ = CloseClipboard();
        written.map_err(|_| "Clipboard isn't working".to_string())
    }
}

unsafe fn mark_exclude_from_history(format_name: &str) {
    let wide: Vec<u16> = format_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let fmt = RegisterClipboardFormatW(PCWSTR(wide.as_ptr()));
    if fmt == 0 {
        return;
    }
    if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, 4) {
        let ptr = GlobalLock(hmem) as *mut u32;
        if !ptr.is_null() {
            *ptr = 0u32;
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(fmt, Some(HANDLE(hmem.0))).is_err() {
                let _ = GlobalFree(Some(hmem));
            }
        } else {
            let _ = GlobalFree(Some(hmem));
        }
    }
}

fn key_input(vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                // Some apps go by the position of the key instead of its meaning.
                wScan: unsafe { MapVirtualKeyW(u32::from(vk.0), MAPVK_VK_TO_VSC) } as u16,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Press paste. Terminals keep Ctrl+V for themselves, and the classic console ignores
/// Ctrl+Shift+V too, but every one of them pastes on Shift+Insert.
fn send_paste_chord(terminal: bool) -> bool {
    let down = KEYBD_EVENT_FLAGS(0);
    let (modifier, key, extended) = if terminal {
        (VK_SHIFT, VK_INSERT, KEYEVENTF_EXTENDEDKEY)
    } else {
        (VK_CONTROL, VK_V, down)
    };
    let inputs = [
        key_input(modifier, down),
        key_input(key, extended),
        key_input(key, extended | KEYEVENTF_KEYUP),
        key_input(modifier, KEYEVENTF_KEYUP),
    ];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    sent as usize == inputs.len()
}

fn send_unicode_string(text: &str) -> Result<(), String> {
    let mut inputs = Vec::with_capacity(text.len() * 2);
    for unit in text.encode_utf16() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err("Unicode SendInput blocked".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, FindWindowW};

    #[test]
    fn text_is_never_aimed_at_the_desktop_the_taskbar_or_echo_itself() {
        assert!(!takes_text(HWND::default()));
        unsafe {
            for shell in [w!("Shell_TrayWnd"), w!("Progman")] {
                if let Ok(window) = FindWindowW(shell, None) {
                    assert!(!takes_text(window));
                    // Only the taskbar is worth looking past for the app underneath.
                    assert_eq!(is_in_passing(window), shell.to_string().unwrap() != "Progman");
                }
            }
            let own = CreateWindowExW(
                Default::default(),
                w!("Static"),
                None,
                Default::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert!(!takes_text(own));
            let _ = DestroyWindow(own);
        }
        if let Some(app) = front_app_window() {
            assert!(takes_text(app));
        }
    }

    #[test]
    fn only_plain_memory_formats_are_copied() {
        for text_picture_or_file in [1, 8, 13, 15, 17, 0xC0A1] {
            assert!(holds_memory(text_picture_or_file), "{text_picture_or_file:#x}");
        }
        for gdi_or_private in [2, 3, 9, 14, 0x80, 0x82, 0x8E, 0x200, 0x2FF, 0x300, 0x3FF] {
            assert!(!holds_memory(gdi_or_private), "{gdi_or_private:#x}");
        }
    }

    #[test]
    fn apps_can_be_told_apart_by_name_and_by_rights() {
        let me = std::process::id();
        assert!(program_name(me).unwrap().starts_with("echo"));
        assert_eq!(program_name(0), None);
        assert!(integrity_level(me).unwrap() >= 0x1000);
        // Something that isn't there must not count as an app that ignores us.
        assert!(!ignores_our_keys(HWND::default()));
    }
}
