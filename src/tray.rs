use crate::log;
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, PCWSTR, w};

const ICON_ID: u32 = 1;
pub const CMD_PRESET_0: usize = 1;
pub const CMD_PRESET_25: usize = 2;
pub const CMD_PRESET_50: usize = 3;
pub const CMD_PRESET_75: usize = 4;
pub const CMD_PRESET_100: usize = 5;
pub const CMD_TOGGLE_SCHEDULE: usize = 6;
pub const CMD_TOGGLE_AUTOSTART: usize = 7;
pub const CMD_OPEN_CONFIG: usize = 8;
pub const CMD_RELOAD_CONFIG: usize = 9;
pub const CMD_EXIT: usize = 10;

// Distance to a central disc and eight round-ended rays, folded into one octant.
fn sun_pixel(x: f32, y: f32) -> u32 {
    let (a, b) = (x.abs().max(y.abs()), x.abs().min(y.abs()));
    let ray = |u: f32, v: f32| (u - u.clamp(10.5, 14.0)).hypot(v) - 1.35;
    let k = std::f32::consts::FRAC_1_SQRT_2;
    let distance = (x.hypot(y) - 7.3)
        .min(ray(a, b))
        .min(ray((a + b) * k, (a - b) * k));
    let fill = (0.5 - distance).clamp(0.0, 1.0);
    let rim = (1.45 - distance).clamp(0.0, 1.0) * (1.0 - fill) * 0.72;
    let channel = |gold: f32, edge: f32| (gold * fill + edge * rim).round() as u32;
    // Windows icons use premultiplied BGRA, least significant byte first.
    channel(255.0, 255.0) << 24
        | channel(255.0, 73.0) << 16
        | channel(193.0 - 2.1 * y, 44.0) << 8
        | channel(33.0, 8.0)
}

fn create_sun_icon() -> Result<HICON, String> {
    let bitmap = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: 32,
            biHeight: -32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(None, &bitmap, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| e.to_string())?;
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), 32 * 32);
        for (i, pixel) in pixels.iter_mut().enumerate() {
            *pixel = sun_pixel((i % 32) as f32 - 15.5, (i / 32) as f32 - 15.5);
        }
        let mask = CreateBitmap(32, 32, 1, 1, None);
        let icon = if mask.is_invalid() {
            Err(Error::from_win32())
        } else {
            let result = CreateIconIndirect(&ICONINFO {
                fIcon: BOOL(1),
                hbmMask: mask,
                hbmColor: color,
                ..Default::default()
            });
            let _ = DeleteObject(mask);
            result
        };
        let _ = DeleteObject(color);
        icon.map_err(|e| e.to_string())
    }
}

fn copy_text(buf: &mut [u16], text: &str) {
    let mut pos = 0;
    for ch in text.chars() {
        if pos + ch.len_utf16() >= buf.len() {
            break;
        }
        pos += ch.encode_utf16(&mut buf[pos..]).len();
    }
    buf[pos] = 0;
}

fn icon_rect(hwnd: HWND, id: u32) -> Option<RECT> {
    let key = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: id,
        ..Default::default()
    };
    unsafe { Shell_NotifyIconGetRect(&key).ok() }
}

pub struct TrayIcon {
    hwnd: HWND,
    callback_msg: u32,
    icon: HICON,
    added: Cell<bool>,
}

impl TrayIcon {
    pub fn new(hwnd: HWND, callback_msg: u32) -> Result<Self, String> {
        let tray = Self {
            hwnd,
            callback_msg,
            icon: create_sun_icon()?,
            added: Cell::new(false),
        };
        if let Err(e) = tray.re_add() {
            log::warn(&format!(
                "Tray icon deferred (taskbar not ready yet): {e}"
            ));
        }
        Ok(tray)
    }

    pub fn is_added(&self) -> bool {
        self.added.get()
    }

    fn data(&self, flags: NOTIFY_ICON_DATA_FLAGS) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: ICON_ID,
            uFlags: flags,
            uCallbackMessage: self.callback_msg,
            hIcon: self.icon,
            ..Default::default()
        }
    }

    pub fn re_add(&self) -> Result<(), String> {
        let mut data = self.data(NIF_MESSAGE | NIF_ICON | NIF_TIP);
        copy_text(&mut data.szTip, "Brightness Tray");
        match unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.ok() {
            Ok(()) => {
                self.added.set(true);
                Ok(())
            }
            Err(e) => {
                self.added.set(false);
                Err(format!("Failed to add tray icon: {e}"))
            }
        }
    }

    pub fn update_tooltip(&self, text: &str) {
        if !self.added.get() {
            return;
        }
        let mut data = self.data(NIF_TIP);
        copy_text(&mut data.szTip, text);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    pub fn show_balloon(&self, title: &str, text: &str, is_error: bool) {
        if !self.added.get() {
            return;
        }
        let mut data = self.data(NIF_INFO);
        copy_text(&mut data.szInfoTitle, title);
        copy_text(&mut data.szInfo, text);
        data.dwInfoFlags = if is_error { NIIF_ERROR } else { NIIF_INFO };
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    pub fn get_rect(&self) -> Option<RECT> {
        if !self.added.get() {
            return None;
        }
        icon_rect(self.hwnd, ICON_ID)
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            if self.added.get() {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.data(NOTIFY_ICON_DATA_FLAGS(0)));
            }
            let _ = DestroyIcon(self.icon);
        }
    }
}

pub fn show_context_menu(hwnd: HWND, schedule: bool, autostart: bool) -> windows::core::Result<()> {
    let checked = |on| if on { MF_CHECKED } else { MF_UNCHECKED };
    unsafe {
        let menu = CreatePopupMenu()?;
        let build = || {
            for (id, label) in [
                (CMD_PRESET_0, w!("0%")),
                (CMD_PRESET_25, w!("25%")),
                (CMD_PRESET_50, w!("50%")),
                (CMD_PRESET_75, w!("75%")),
                (CMD_PRESET_100, w!("100%")),
            ] {
                AppendMenuW(menu, MF_STRING, id, label)?;
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
            AppendMenuW(
                menu,
                checked(schedule),
                CMD_TOGGLE_SCHEDULE,
                w!("Расписание"),
            )?;
            AppendMenuW(
                menu,
                checked(autostart),
                CMD_TOGGLE_AUTOSTART,
                w!("Автозапуск"),
            )?;
            AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
            AppendMenuW(menu, MF_STRING, CMD_OPEN_CONFIG, w!("Открыть конфиг"))?;
            AppendMenuW(menu, MF_STRING, CMD_RELOAD_CONFIG, w!("Перечитать конфиг"))?;
            AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
            AppendMenuW(menu, MF_STRING, CMD_EXIT, w!("Выход"))?;
            let mut pt = POINT::default();
            GetCursorPos(&mut pt)?;
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenuEx(menu, TPM_RIGHTBUTTON.0, pt.x, pt.y, hwnd, None);
            PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0))
        };
        let result = build();
        let _ = DestroyMenu(menu);
        result
    }
}

static TARGET: AtomicIsize = AtomicIsize::new(0);
static ICON: AtomicU32 = AtomicU32::new(0);
static WHEEL_MSG: AtomicU32 = AtomicU32::new(0);

pub struct TrayWheelHook(HHOOK);

impl TrayWheelHook {
    pub fn install(tray: &TrayIcon, msg: u32) -> Option<Self> {
        ICON.store(ICON_ID, Ordering::Relaxed);
        WHEEL_MSG.store(msg, Ordering::Relaxed);
        TARGET.store(tray.hwnd.0 as isize, Ordering::Release);
        match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(hook_proc), None, 0) } {
            Ok(hook) => Some(Self(hook)),
            Err(e) => {
                TARGET.store(0, Ordering::Release);
                log::warn(&format!("Tray wheel unavailable: {e}"));
                None
            }
        }
    }
}

impl Drop for TrayWheelHook {
    fn drop(&mut self) {
        TARGET.store(0, Ordering::Release);
        unsafe {
            let _ = UnhookWindowsHookEx(self.0);
        }
    }
}

unsafe extern "system" fn hook_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && wp.0 as u32 == WM_MOUSEWHEEL {
        let hwnd = HWND(TARGET.load(Ordering::Acquire) as *mut _);
        let mouse = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
        if !hwnd.is_invalid()
            && let Some(rect) = icon_rect(hwnd, ICON.load(Ordering::Relaxed))
            && (rect.left - 2..rect.right + 2).contains(&mouse.pt.x)
            && (rect.top - 2..rect.bottom + 2).contains(&mouse.pt.y)
        {
            let delta = (mouse.mouseData >> 16) as i16;
            let msg = WHEEL_MSG.load(Ordering::Relaxed);
            unsafe {
                let _ = PostMessageW(hwnd, msg, WPARAM(delta as u16 as usize), LPARAM(0));
            }
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_truncation_respects_utf16_boundaries() {
        let mut buf = [0; 128];
        copy_text(&mut buf, &format!("{}🌞", "я".repeat(126)));
        assert_eq!(buf[126], 0);
        copy_text(&mut buf, &format!("{}🌞!", "я".repeat(125)));
        assert!(String::from_utf16(&buf[..127]).unwrap().ends_with('🌞'));
        assert_eq!(buf[127], 0);
    }

    #[test]
    fn sun_has_transparent_corners_and_premultiplied_edges() {
        assert_eq!(sun_pixel(15.5, 15.5), 0);
        assert_eq!(sun_pixel(0.5, 0.5) >> 24, 255);
        for i in 0..1024 {
            let [b, g, r, a] =
                sun_pixel((i % 32) as f32 - 15.5, (i / 32) as f32 - 15.5).to_le_bytes();
            assert!(r <= a && g <= a && b <= a);
        }
    }
}
