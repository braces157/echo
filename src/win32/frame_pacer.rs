use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Wdk::Graphics::Direct3D::{
    D3DKMTCloseAdapter, D3DKMTOpenAdapterFromGdiDisplayName, D3DKMTWaitForVerticalBlankEvent,
    D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME, D3DKMT_WAITFORVERTICALBLANKEVENT,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromWindow, DEVMODEW, ENUM_CURRENT_SETTINGS,
    HMONITOR, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

/// Posts one message per refresh of the screen the pill is on, for as long as it is alive.
///
/// It listens to the screen itself. `DwmFlush` looks made for this, but it also waits for
/// whatever was drawn last, so it runs late exactly while the pill is moving: on a 120 Hz
/// screen only about 80 frames a second got through. Win32 timers are far coarser still.
///
/// The thread only exists while the pill is visible, so a hidden pill costs nothing.
pub struct FramePacer {
    shared: Arc<Shared>,
    started: Instant,
}

struct Shared {
    running: AtomicBool,
    /// When the latest announced refresh happened, in microseconds after the start.
    refresh: AtomicU64,
}

impl FramePacer {
    pub fn start(pill: HWND, notify: HWND, message: u32) -> Self {
        let started = Instant::now();
        let shared = Arc::new(Shared {
            running: AtomicBool::new(true),
            refresh: AtomicU64::new(0),
        });
        let ours = Arc::clone(&shared);
        let (pill, notify) = (pill.0 as isize, notify.0 as isize);
        thread::spawn(move || {
            let handle = |raw: isize| HWND(raw as *mut std::ffi::c_void);
            // It does next to nothing, so it may go first: waking late means a dropped frame.
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
            let mut screen = Screen::showing(handle(pill));
            let mut misfires = 0;
            while ours.running.load(Ordering::Acquire) {
                // Dragged onto another screen, which may refresh at another rate.
                if unsafe { MonitorFromWindow(handle(pill), MONITOR_DEFAULTTONEAREST) } != screen.monitor {
                    screen = Screen::showing(handle(pill));
                }

                // With the screen off or in a remote session the wait fails, or returns at
                // once every time, so sleep instead. A single quick return only means that
                // the previous turn ended a little late.
                let asked = Instant::now();
                let waited = screen.wait_for_refresh() && asked.elapsed() >= screen.period / 16;
                misfires = if waited { 0 } else { misfires + 1 };
                if misfires > 2 {
                    thread::sleep(screen.period / 2);
                }
                let refresh = started.elapsed().as_micros() as u64;

                // The compositor gathers what changed right at the refresh. Halfway to the
                // next one is as far as a frame can stay from being just too late for it.
                thread::sleep(screen.period / 2);
                ours.refresh.store(refresh, Ordering::Release);
                unsafe {
                    let _ = PostMessageW(Some(handle(notify)), message, WPARAM(0), LPARAM(0));
                }
            }
        });
        Self { shared, started }
    }

    /// The refresh the latest message was posted for. These are evenly spaced however late a
    /// message gets handled, so movement that follows them is even too.
    pub fn last_refresh(&self) -> Instant {
        self.started + Duration::from_micros(self.shared.refresh.load(Ordering::Acquire))
    }
}

impl Drop for FramePacer {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::Release);
    }
}

/// One monitor's refresh signal.
struct Screen {
    monitor: HMONITOR,
    period: Duration,
    /// Graphics adapter handle and which of its outputs this is.
    output: Option<(u32, u32)>,
}

impl Screen {
    fn showing(window: HWND) -> Self {
        unsafe {
            let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            let _ = GetMonitorInfoW(monitor, &mut info.monitorInfo);

            let mut mode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let name = PCWSTR(info.szDevice.as_ptr());
            let _ = EnumDisplaySettingsW(name, ENUM_CURRENT_SETTINGS, &mut mode);
            // 0 and 1 both mean "whatever the hardware does".
            let hz = match mode.dmDisplayFrequency {
                0 | 1 => 60,
                hz => hz,
            };

            let mut adapter = D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME {
                DeviceName: info.szDevice,
                ..Default::default()
            };
            let output = D3DKMTOpenAdapterFromGdiDisplayName(&mut adapter)
                .is_ok()
                .then_some((adapter.hAdapter, adapter.VidPnSourceId));
            Self {
                monitor,
                period: Duration::from_secs(1) / hz,
                output,
            }
        }
    }

    /// Returns `false` if this screen has no refresh to wait for.
    fn wait_for_refresh(&self) -> bool {
        self.output.is_some_and(|(adapter, source)| {
            let wait = D3DKMT_WAITFORVERTICALBLANKEVENT {
                hAdapter: adapter,
                hDevice: 0,
                VidPnSourceId: source,
            };
            unsafe { D3DKMTWaitForVerticalBlankEvent(&wait) }.is_ok()
        })
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Some((adapter, _)) = self.output {
            unsafe {
                let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: adapter });
            }
        }
    }
}
