//! On-demand native Win32 host for Echo's `tiny-skia` Settings window.
//!
//! Created when the user clicks Settings and completely destroyed on close so idle RAM stays 0.

use crate::render::icons::create_tray_hicon;
use crate::settings_ui::{
    format_hotkey_capture, SettingsAction, SettingsModel, SettingsView, WINDOW_H_DIP, WINDOW_W_DIP,
};
use std::cell::RefCell;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWCP_ROUND, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
    GetMonitorInfoW, InvalidateRect, MonitorFromPoint, ScreenToClient, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
    VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, GetCursorPos, GetWindowLongPtrW,
    LoadCursorW, RegisterClassW, SendMessageW, SetCursor, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, CS_DROPSHADOW, GWLP_USERDATA, HICON, HTCLIENT, HTCAPTION, ICON_BIG,
    ICON_SMALL, IDC_ARROW, IDC_HAND, SWP_NOACTIVATE, SWP_NOZORDER, SW_RESTORE, SW_SHOW, WM_CLOSE,
    WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCHITTEST, WM_PAINT, WM_SETCURSOR, WM_SETICON, WM_SYSKEYDOWN, WNDCLASSW,
    WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU,
};

const WM_MOUSELEAVE: u32 = 0x02A3;
const SETTINGS_CLASS: PCWSTR = w!("EchoSettingsWnd");

type ActionCallback = Box<dyn FnMut(SettingsAction)>;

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
            let bitmap =
                CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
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

struct SettingsInner {
    hwnd: HWND,
    icon: Option<HICON>,
    view: SettingsView,
    surface: Surface,
    model: SettingsModel,
    tracking_mouse: bool,
}

impl SettingsInner {
    fn redraw(&mut self) {
        self.view.render(&self.model);
        let (rw, rh) = self.view.pixel_size();
        if rw as i32 != self.surface.width || rh as i32 != self.surface.height {
            if let Ok(next) = Surface::new(rw as i32, rh as i32) {
                self.surface = next;
            }
        }
        let bgra = self.surface.bytes_mut();
        self.view.copy_to_bgra(bgra);
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }
}

struct SettingsShared {
    inner: RefCell<SettingsInner>,
    on_action: RefCell<ActionCallback>,
}

impl SettingsShared {
    fn emit(&self, action: SettingsAction) {
        if let Ok(mut cb) = self.on_action.try_borrow_mut() {
            cb(action);
        }
    }
}

pub struct SettingsWindow {
    shared: Box<SettingsShared>,
}

impl SettingsWindow {
    pub fn open(model: SettingsModel, on_action: ActionCallback) -> Result<Self, String> {
        let hinstance: HINSTANCE = unsafe { GetModuleHandleW(None).unwrap_or_default().into() };
        let wc = WNDCLASSW {
            style: CS_DROPSHADOW,
            lpfnWndProc: Some(settings_wnd_proc),
            hInstance: hinstance,
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: SETTINGS_CLASS,
            ..Default::default()
        };
        unsafe {
            RegisterClassW(&wc);
        }

        // Center on the monitor under the pointer at that monitor's exact DPI.
        let (x, y, scale) = initial_placement();
        let w_px = (WINDOW_W_DIP * scale).round() as i32;
        let h_px = (WINDOW_H_DIP * scale).round() as i32;

        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                SETTINGS_CLASS,
                w!("Echo Settings"),
                WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX,
                x,
                y,
                w_px,
                h_px,
                None,
                None,
                Some(hinstance),
                None,
            )
            .map_err(|e| format!("CreateWindowExW settings failed: {e}"))?
        };

        apply_dwm_styling(hwnd);

        let actual_dpi = unsafe { GetDpiForWindow(hwnd) };
        let actual_scale = if actual_dpi > 0 {
            actual_dpi as f32 / 96.0
        } else {
            scale
        };
        let view = SettingsView::new(actual_scale);
        let (pw, ph) = view.pixel_size();
        let surface = Surface::new(pw as i32, ph as i32)?;

        let icon = create_tray_hicon(true, true, 32).ok();
        if let Some(hicon) = icon {
            unsafe {
                let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(hicon.0 as isize)));
                let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(hicon.0 as isize)));
            }
        }

        let shared = Box::new(SettingsShared {
            inner: RefCell::new(SettingsInner {
                hwnd,
                icon,
                view,
                surface,
                model,
                tracking_mouse: false,
            }),
            on_action: RefCell::new(on_action),
        });

        let raw_ptr = &*shared as *const SettingsShared as isize;
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr);
        }

        shared.inner.borrow_mut().redraw();

        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }

        Ok(Self { shared })
    }

    pub fn focus(&self) {
        let hwnd = self.shared.inner.borrow().hwnd;
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
        }
    }

    pub fn hide(&self) {
        let hwnd = self.shared.inner.borrow().hwnd;
        unsafe {
            let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_HIDE);
        }
    }

    pub fn update(&self, model: SettingsModel) {
        if let Ok(mut inner) = self.shared.inner.try_borrow_mut() {
            inner.model = model;
            inner.redraw();
        }
    }

    pub fn set_capturing_hotkey(&self, capturing: bool) {
        if let Ok(mut inner) = self.shared.inner.try_borrow_mut() {
            if inner.view.capturing_hotkey != capturing {
                inner.view.capturing_hotkey = capturing;
                inner.redraw();
            }
        }
    }
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        let (hwnd, icon) = {
            let inner = self.shared.inner.borrow();
            (inner.hwnd, inner.icon)
        };
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
            if let Some(hicon) = icon {
                let _ = DestroyIcon(hicon);
            }
        }
    }
}

fn initial_placement() -> (i32, i32, f32) {
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let work = if GetMonitorInfoW(monitor, &mut mi).as_bool() {
            mi.rcWork
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            }
        };
        let (mut dpi, mut dpi_y) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        let scale = (dpi as f32 / 96.0).clamp(1.0, 4.0);
        let w = (WINDOW_W_DIP * scale).round() as i32;
        let h = (WINDOW_H_DIP * scale).round() as i32;
        let x = work.left + ((work.right - work.left - w) / 2).max(0);
        let y = work.top + ((work.bottom - work.top - h) / 2).max(0);
        (x, y, scale)
    }
}

fn apply_dwm_styling(hwnd: HWND) {
    unsafe {
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const round).cast(),
            std::mem::size_of_val(&round) as u32,
        );
        // Neutral hardware border (BGR: #303034 -> 0x00343030).
        let border_bgr: u32 = 0x0034_3030;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&raw const border_bgr).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

fn lparam_dip(lparam: LPARAM, scale: f32) -> (f32, f32) {
    let px = (lparam.0 & 0xFFFF) as i16 as f32;
    let py = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    (px / scale, py / scale)
}

unsafe fn key_down(vk: u16) -> bool {
    GetKeyState(vk as i32) < 0
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SettingsShared;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let shared = &*ptr;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if let Ok(inner) = shared.inner.try_borrow() {
                let _ = BitBlt(
                    hdc,
                    0,
                    0,
                    inner.surface.width,
                    inner.surface.height,
                    Some(inner.surface.mem_dc),
                    0,
                    0,
                    SRCCOPY,
                );
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let mut pt = POINT {
                x: (lparam.0 & 0xFFFF) as i16 as i32,
                y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
            };
            let _ = ScreenToClient(hwnd, &mut pt);
            let is_header = shared.inner.try_borrow().is_ok_and(|inner| {
                let s = inner.view.scale();
                inner.view.is_drag_header(pt.x as f32 / s, pt.y as f32 / s)
            });
            LRESULT(if is_header { HTCAPTION } else { HTCLIENT } as isize)
        }
        WM_SETCURSOR => {
            let hit = (lparam.0 & 0xFFFF) as u32;
            if hit == HTCLIENT {
                let hand = shared.inner.try_borrow().is_ok_and(|inner| {
                    inner.view.is_hovering_interactive() || inner.view.is_dragging_slider()
                });
                let cursor_id = if hand { IDC_HAND } else { IDC_ARROW };
                if let Ok(cursor) = LoadCursorW(None, cursor_id) {
                    SetCursor(Some(cursor));
                }
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            let action = {
                let Ok(mut inner) = shared.inner.try_borrow_mut() else {
                    return LRESULT(0);
                };
                if !inner.tracking_mouse {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    inner.tracking_mouse = true;
                }
                let (lx, ly) = lparam_dip(lparam, inner.view.scale());
                let (repaint, action) = inner.view.on_mouse_move(lx, ly);
                if repaint && action.is_none() {
                    inner.redraw();
                }
                action
            };
            if let Some(act) = action {
                shared.emit(act);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            if let Ok(mut inner) = shared.inner.try_borrow_mut() {
                inner.tracking_mouse = false;
                if inner.view.on_mouse_leave() {
                    inner.redraw();
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let _ = SetFocus(Some(hwnd));
            let (action, capture) = {
                let Ok(mut inner) = shared.inner.try_borrow_mut() else {
                    return LRESULT(0);
                };
                let (lx, ly) = lparam_dip(lparam, inner.view.scale());
                let (repaint, action) = inner.view.on_mouse_down(lx, ly);
                let capture = inner.view.is_dragging_slider();
                if repaint && action.is_none() {
                    inner.redraw();
                }
                (action, capture)
            };
            if capture {
                SetCapture(hwnd);
            }
            if let Some(act) = action {
                shared.emit(act);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (action, release) = {
                let Ok(mut inner) = shared.inner.try_borrow_mut() else {
                    return LRESULT(0);
                };
                let release = inner.view.is_dragging_slider();
                let (lx, ly) = lparam_dip(lparam, inner.view.scale());
                let (repaint, action) = inner.view.on_mouse_up(lx, ly);
                if repaint && action.is_none() {
                    inner.redraw();
                }
                (action, release)
            };
            if release {
                let _ = ReleaseCapture();
            }
            if let Some(act) = action {
                shared.emit(act);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as f32 / 120.0;
            if let Ok(mut inner) = shared.inner.try_borrow_mut() {
                if inner.view.scroll_by(-delta * 44.0) {
                    inner.redraw();
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam.0 as u32;
            let action = {
                let Ok(mut inner) = shared.inner.try_borrow_mut() else {
                    return LRESULT(0);
                };
                if inner.view.capturing_hotkey {
                    if vk == VK_ESCAPE.0 as u32 {
                        inner.view.capturing_hotkey = false;
                        inner.redraw();
                        Some(SettingsAction::CancelCaptureHotkey)
                    } else {
                        let ctrl = key_down(VK_CONTROL.0);
                        let shift = key_down(VK_SHIFT.0);
                        let alt = key_down(VK_MENU.0);
                        let win = key_down(VK_LWIN.0) || key_down(VK_RWIN.0);
                        if let Some(spec) = format_hotkey_capture(vk, ctrl, shift, alt, win) {
                            inner.view.capturing_hotkey = false;
                            inner.redraw();
                            Some(SettingsAction::SetHotkey(spec))
                        } else {
                            None
                        }
                    }
                } else if vk == VK_ESCAPE.0 as u32 {
                    Some(SettingsAction::Close)
                } else {
                    None
                }
            };
            if let Some(act) = action {
                shared.emit(act);
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let scale = (new_dpi as f32 / 96.0).clamp(1.0, 4.0);
            let suggested = lparam.0 as *const RECT;
            if let Ok(mut inner) = shared.inner.try_borrow_mut() {
                inner.view.set_scale(scale);
                let (pw, ph) = inner.view.pixel_size();
                if !suggested.is_null() {
                    let r = *suggested;
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        pw as i32,
                        ph as i32,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                inner.redraw();
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // Defer window destruction cleanly to the controller message loop so `SettingsShared`
            // is never dropped while `settings_wnd_proc` is still on the stack.
            shared.emit(SettingsAction::Close);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
