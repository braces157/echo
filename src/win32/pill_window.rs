use crate::config::PillStyle;
use crate::render::PillRenderer;
use crate::state::{HitZone, PillSnapshot, PillStateMachine};
use std::cell::RefCell;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetMonitorInfoW, MonitorFromPoint,
    MonitorFromWindow, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetWindowLongPtrW, GetWindowRect,
    LoadCursorW, RegisterClassW, SetCursor, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    UpdateLayeredWindow, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_SIZEALL,
    MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA,
    WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_RBUTTONUP, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Debug, Clone, Copy)]
pub enum PillAction {
    HoverChanged(HitZone),
    PressChanged(HitZone),
    ClickCancel,
    ClickStop,
    ClickRetry,
    OpenPillMenu(i32, i32),
    PositionDragged { anchor_x: f32, bottom_offset_dip: i32 },
}

type ActionCallback = Box<dyn FnMut(PillAction)>;

struct Surface {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    byte_len: usize,
    width: i32,
    height: i32,
}

impl Surface {
    fn new(width: i32, height: i32) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        unsafe {
            let mem_dc = CreateCompatibleDC(None);
            if mem_dc.is_invalid() {
                return Err("CreateCompatibleDC failed".to_string());
            }
            let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
                .map_err(|e| {
                    let _ = DeleteDC(mem_dc);
                    format!("CreateDIBSection failed: {e}")
                })?;
            if bits_ptr.is_null() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                return Err("DIB section bits null".to_string());
            }
            let old_obj = SelectObject(mem_dc, bitmap.into());
            Ok(Self {
                mem_dc,
                bitmap,
                old_obj,
                bits: bits_ptr as *mut u8,
                byte_len: (w as usize) * (h as usize) * 4,
                width: w,
                height: h,
            })
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.byte_len) }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.mem_dc);
        }
    }
}

struct PillWindowInner {
    hwnd: HWND,
    renderer: PillRenderer,
    surface: Surface,
    last_snapshot: Option<PillSnapshot>,
    tracking_mouse: bool,
    dragging: bool,
    /// Where on the window the pointer took hold of it, in pixels.
    drag_grab: POINT,
    pressed_zone: HitZone,
    visible: bool,
}

struct PillShared {
    inner: RefCell<PillWindowInner>,
    /// Kept outside `inner`: callbacks repaint and move this window, so no window
    /// state may be borrowed while one runs.
    on_action: RefCell<ActionCallback>,
}

impl PillShared {
    fn emit(&self, action: PillAction) {
        // Events delivered while a callback is still running (e.g. inside the
        // context menu's modal loop) are dropped.
        if let Ok(mut on_action) = self.on_action.try_borrow_mut() {
            on_action(action);
        }
    }
}

pub struct PillWindow {
    shared: Box<PillShared>,
}

impl PillWindow {
    pub fn create(on_action: ActionCallback) -> Result<Self, String> {
        let class_name: Vec<u16> = "EchoFloatingPillWnd\0".encode_utf16().collect();
        let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };

        let wc = WNDCLASSW {
            lpfnWndProc: Some(pill_wnd_proc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            RegisterClassW(&wc);
        }

        let ex_style = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(class_name.as_ptr()),
                WS_POPUP,
                0,
                0,
                300,
                100,
                None,
                None,
                Some(hinstance),
                None,
            )
            .map_err(|e| format!("CreateWindowExW pill failed: {e}"))?
        };

        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
        let renderer = PillRenderer::new(scale);
        let (pw, ph) = renderer.pixel_size();
        let surface = Surface::new(pw as i32, ph as i32)?;

        let shared = Box::new(PillShared {
            inner: RefCell::new(PillWindowInner {
                hwnd,
                renderer,
                surface,
                last_snapshot: None,
                tracking_mouse: false,
                dragging: false,
                drag_grab: POINT::default(),
                pressed_zone: HitZone::None,
                visible: false,
            }),
            on_action: RefCell::new(on_action),
        });

        let raw_ptr = &*shared as *const PillShared as isize;
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr);
        }

        Ok(Self { shared })
    }

    pub fn hwnd(&self) -> HWND {
        self.shared.inner.borrow().hwnd
    }

    pub fn position_on_monitor(&self, target_hwnd: HWND, anchor_x: f32, bottom_offset_dip: i32) {
        let mut inner = self.shared.inner.borrow_mut();
        let monitor = unsafe {
            if !target_hwnd.0.is_null() {
                MonitorFromWindow(target_hwnd, MONITOR_DEFAULTTONEAREST)
            } else {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
            }
        };

        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let work = if unsafe { GetMonitorInfoW(monitor, &mut mi).as_bool() } {
            mi.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            }
        };

        // Take the scale of the monitor being moved to: until the window has moved it still
        // reports the one it is on, and would pop up the wrong size.
        let (mut dpi, mut dpi_y) = (96, 96);
        unsafe {
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        }
        let scale = dpi as f32 / 96.0;
        inner.ensure_scale(scale);

        let win_w = inner.surface.width;
        let win_h = inner.surface.height;
        let work_w = work.right - work.left;

        let pill_bottom_pad_px = (PillStateMachine::SHADOW_PAD_DIP * scale).round() as i32;
        let bottom_offset_px = (bottom_offset_dip as f32 * scale).round() as i32;

        let frac = anchor_x.clamp(0.08, 0.92);
        let center_x = work.left + (work_w as f32 * frac).round() as i32;
        let x = (center_x - win_w / 2).clamp(work.left - 20, work.right - win_w + 20);
        let y = (work.bottom - bottom_offset_px - win_h + pill_bottom_pad_px)
            .clamp(work.top, work.bottom - win_h + pill_bottom_pad_px);

        unsafe {
            let _ = SetWindowPos(
                inner.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                win_w,
                win_h,
                SWP_NOACTIVATE,
            );
        }
    }

    pub fn present(&self, snap: &PillSnapshot, style: PillStyle) {
        let mut inner = self.shared.inner.borrow_mut();
        inner.last_snapshot = Some(snap.clone());
        inner.renderer.render(snap, style);

        let (rw, rh) = inner.renderer.pixel_size();
        if rw as i32 != inner.surface.width || rh as i32 != inner.surface.height {
            if let Ok(new_surf) = Surface::new(rw as i32, rh as i32) {
                inner.surface = new_surf;
            }
        }

        let inner_ref = &mut *inner;
        let bgra = inner_ref.surface.bytes_mut();
        inner_ref.renderer.copy_to_bgra(bgra);

        let size = SIZE {
            cx: inner.surface.width,
            cy: inner.surface.height,
        };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (snap.opacity.clamp(0.0, 1.0) * 255.0).round() as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        unsafe {
            let _ = UpdateLayeredWindow(
                inner.hwnd,
                None,
                None,
                Some(&size),
                Some(inner.surface.mem_dc),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );

            if !inner.visible {
                inner.visible = true;
                let _ = SetWindowPos(
                    inner.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }

    pub fn hide(&self) {
        let mut inner = self.shared.inner.borrow_mut();
        if inner.visible {
            inner.visible = false;
            inner.dragging = false;
            inner.pressed_zone = HitZone::None;
            unsafe {
                let _ = ShowWindow(inner.hwnd, SW_HIDE);
            }
        }
    }
}

impl PillWindowInner {
    fn ensure_scale(&mut self, scale: f32) {
        if (scale - self.renderer.scale()).abs() > 0.01 {
            self.renderer.set_scale(scale);
            let (pw, ph) = self.renderer.pixel_size();
            if let Ok(surf) = Surface::new(pw as i32, ph as i32) {
                self.surface = surf;
            }
        }
    }

    /// The pill zone under a mouse message's client coordinates.
    fn zone_at(&self, lparam: LPARAM) -> HitZone {
        let lx_px = (lparam.0 & 0xFFFF) as i16 as f32;
        let ly_px = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
        let scale = self.renderer.scale();
        self.last_snapshot
            .as_ref()
            .map(|snap| PillStateMachine::hit_test(snap, lx_px / scale, ly_px / scale))
            .unwrap_or(HitZone::None)
    }

    /// Returns the hovered zone, or `None` while the pill is being dragged.
    fn on_mouse_move(&mut self, lparam: LPARAM) -> Option<HitZone> {
        if !self.tracking_mouse {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            let _ = unsafe { TrackMouseEvent(&mut tme) };
            self.tracking_mouse = true;
        }

        if self.dragging {
            unsafe {
                let mut cur = POINT::default();
                if GetCursorPos(&mut cur).is_ok() {
                    self.drag_to(cur);
                    // Crossing onto a monitor with another scale resizes the pill: keep hold
                    // of the same spot on it.
                    let scale = GetDpiForWindow(self.hwnd) as f32 / 96.0;
                    let ratio = scale / self.renderer.scale();
                    if scale > 0.0 && (ratio - 1.0).abs() > 0.01 {
                        self.ensure_scale(scale);
                        self.drag_grab.x = (self.drag_grab.x as f32 * ratio).round() as i32;
                        self.drag_grab.y = (self.drag_grab.y as f32 * ratio).round() as i32;
                        self.drag_to(cur);
                    }
                }
                if let Ok(c) = LoadCursorW(None, IDC_SIZEALL) {
                    SetCursor(Some(c));
                }
            }
            return None;
        }

        let zone = self.zone_at(lparam);
        let cursor_id = match zone {
            HitZone::CancelButton | HitZone::StopButton | HitZone::RetryButton => IDC_HAND,
            _ => IDC_ARROW,
        };
        unsafe {
            if let Ok(c) = LoadCursorW(None, cursor_id) {
                SetCursor(Some(c));
            }
        }
        Some(zone)
    }

    fn drag_to(&self, cursor: POINT) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                cursor.x - self.drag_grab.x,
                cursor.y - self.drag_grab.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// Returns the button that was pressed; a press on the body starts a drag instead.
    fn on_button_down(&mut self, lparam: LPARAM) -> Option<HitZone> {
        let zone = self.zone_at(lparam);
        self.pressed_zone = zone;
        match zone {
            HitZone::None => None,
            HitZone::Body => {
                unsafe {
                    let mut cur = POINT::default();
                    let mut rect = RECT::default();
                    if GetCursorPos(&mut cur).is_ok() && GetWindowRect(self.hwnd, &mut rect).is_ok() {
                        self.dragging = true;
                        self.drag_grab = POINT {
                            x: cur.x - rect.left,
                            y: cur.y - rect.top,
                        };
                        SetCapture(self.hwnd);
                    }
                }
                None
            }
            _ => {
                unsafe {
                    SetCapture(self.hwnd);
                }
                Some(zone)
            }
        }
    }

    fn on_button_up(&mut self, lparam: LPARAM) -> Release {
        let _ = unsafe { ReleaseCapture() };
        let pressed = std::mem::replace(&mut self.pressed_zone, HitZone::None);

        if self.dragging {
            self.dragging = false;
            return Release::Dragged(self.dragged_position());
        }

        // What this one throws away is gone, so sliding off it before letting go changes nothing.
        let cancelled = pressed == HitZone::CancelButton && self.zone_at(lparam) == pressed;
        Release::Clicked(cancelled.then_some(PillAction::ClickCancel))
    }

    /// Where the pill was dropped, relative to its monitor's work area.
    fn dragged_position(&self) -> Option<PillAction> {
        unsafe {
            let mut rect = RECT::default();
            GetWindowRect(self.hwnd, &mut rect).ok()?;
            let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor, &mut mi).as_bool() {
                return None;
            }
            let work = mi.rcWork;
            let work_w = (work.right - work.left).max(1) as f32;
            let win_cx = (rect.left + rect.right) as f32 * 0.5;
            let anchor_x = ((win_cx - work.left as f32) / work_w).clamp(0.08, 0.92);
            let scale = self.renderer.scale();
            let pad_px = (PillStateMachine::SHADOW_PAD_DIP * scale).round() as i32;
            let bottom_px = work.bottom - (rect.bottom - pad_px);
            let bottom_dip = (bottom_px as f32 / scale).round() as i32;
            Some(PillAction::PositionDragged {
                anchor_x,
                bottom_offset_dip: bottom_dip.clamp(8, 800),
            })
        }
    }
}

/// What a left-button release meant.
enum Release {
    Dragged(Option<PillAction>),
    Clicked(Option<PillAction>),
}

impl Drop for PillWindow {
    fn drop(&mut self) {
        let hwnd = self.hwnd();
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
        }
    }
}

unsafe extern "system" fn pill_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PillShared;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let shared = &*ptr;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            if new_dpi > 0 {
                if let Ok(mut inner) = shared.inner.try_borrow_mut() {
                    inner.ensure_scale(new_dpi as f32 / 96.0);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let zone = shared
                .inner
                .try_borrow_mut()
                .ok()
                .and_then(|mut inner| inner.on_mouse_move(lparam));
            if let Some(zone) = zone {
                shared.emit(PillAction::HoverChanged(zone));
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let left = shared.inner.try_borrow_mut().is_ok_and(|mut inner| {
                inner.tracking_mouse = false;
                !inner.dragging
            });
            if left {
                shared.emit(PillAction::HoverChanged(HitZone::None));
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let zone = shared
                .inner
                .try_borrow_mut()
                .ok()
                .and_then(|mut inner| inner.on_button_down(lparam));
            if let Some(zone) = zone {
                shared.emit(PillAction::PressChanged(zone));
                // Like on a real recorder, a key acts as it goes down.
                match zone {
                    HitZone::StopButton => shared.emit(PillAction::ClickStop),
                    HitZone::RetryButton => shared.emit(PillAction::ClickRetry),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let release = shared
                .inner
                .try_borrow_mut()
                .ok()
                .map(|mut inner| inner.on_button_up(lparam));
            match release {
                Some(Release::Dragged(Some(moved))) => shared.emit(moved),
                Some(Release::Clicked(click)) => {
                    shared.emit(PillAction::PressChanged(HitZone::None));
                    if let Some(click) = click {
                        shared.emit(click);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_ok() {
                shared.emit(PillAction::OpenPillMenu(pt.x, pt.y));
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Instant;
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

    /// Hovering or clicking a pill button calls back into the app, which repaints
    /// this same window before the window procedure has returned.
    #[test]
    fn actions_may_repaint_the_pill_reentrantly() {
        let holder: Rc<RefCell<Option<PillWindow>>> = Rc::default();
        let repaints = Rc::new(Cell::new(0u32));
        let (cb_holder, cb_repaints) = (Rc::clone(&holder), Rc::clone(&repaints));
        let pill = PillWindow::create(Box::new(move |_| {
            if let Some(pw) = cb_holder.borrow().as_ref() {
                // A hidden snapshot renders fully transparent, so nothing flashes on screen.
                pw.present(&PillStateMachine::new().snapshot(Instant::now()), PillStyle::FieldAluminum);
                cb_repaints.set(cb_repaints.get() + 1);
            }
        }))
        .expect("create pill window");
        let hwnd = pill.shared.inner.borrow().hwnd;
        *holder.borrow_mut() = Some(pill);

        unsafe {
            SendMessageW(hwnd, WM_MOUSEMOVE, Some(WPARAM(0)), Some(LPARAM(0)));
        }

        assert_eq!(repaints.get(), 1);
        let pill = holder.borrow_mut().take();
        drop(pill);
    }

    /// The first pop-up on a monitor must already have that monitor's scale and be centred
    /// on it, whichever monitor the pill was last seen on.
    #[test]
    fn first_popup_on_each_monitor_is_the_right_size_and_centred() {
        use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HMONITOR};
        use windows::Win32::UI::HiDpi::{
            GetDpiForMonitor, SetThreadDpiAwarenessContext,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
        };

        unsafe extern "system" fn collect(
            monitor: HMONITOR,
            _: HDC,
            _: *mut RECT,
            out: LPARAM,
        ) -> windows::core::BOOL {
            (*(out.0 as *mut Vec<HMONITOR>)).push(monitor);
            true.into()
        }

        let mut monitors: Vec<HMONITOR> = Vec::new();
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut monitors as *mut _ as isize));
        }
        let pill = PillWindow::create(Box::new(|_| {})).expect("create pill window");

        // Twice round, so every monitor is also reached from every other one.
        for &monitor in monitors.iter().chain(&monitors) {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let (mut dpi, mut dpi_y) = (0, 0);
            let target = unsafe {
                assert!(GetMonitorInfoW(monitor, &mut info).as_bool());
                GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).unwrap();
                // Stands in for the app being dictated into. Never shown.
                let class: Vec<u16> = "Static\0".encode_utf16().collect();
                CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    PCWSTR(class.as_ptr()),
                    PCWSTR::null(),
                    WS_POPUP,
                    info.rcWork.left + 200,
                    info.rcWork.top + 200,
                    300,
                    200,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };

            pill.position_on_monitor(target, 0.5, 24);

            let mut rect = RECT::default();
            let inner = pill.shared.inner.borrow();
            unsafe {
                GetWindowRect(inner.hwnd, &mut rect).unwrap();
                let _ = DestroyWindow(target);
            }
            let expected = dpi as f32 / 96.0;
            assert_eq!(inner.renderer.scale(), expected, "scale on {:?}", info.rcWork);
            assert_eq!(rect.right - rect.left, inner.renderer.pixel_size().0 as i32);
            let work = info.rcWork;
            let off_centre = (rect.left + rect.right - work.left - work.right).abs();
            assert!(off_centre <= 2, "{off_centre} half-pixels off centre on {work:?}");
        }
    }
}
