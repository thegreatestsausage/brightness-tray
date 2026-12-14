use crate::log;
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use windows::Win32::Foundation::{BOOL, ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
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
pub const CMD_OPEN_SETTINGS: usize = 11;

fn system_light_theme() -> bool {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    status == ERROR_SUCCESS && value != 0
}

// Distance to a hollow ring and eight round-ended rays, folded into one octant.
fn sun_pixel(x: f32, y: f32, light_taskbar: bool) -> u32 {
    let (a, b) = (x.abs().max(y.abs()), x.abs().min(y.abs()));
    let ring = (x.hypot(y) - 6.0).abs() - 1.25;
    let ray = |u: f32, v: f32| (u - u.clamp(10.6, 13.8)).hypot(v) - 1.2;
    let k = std::f32::consts::FRAC_1_SQRT_2;
    let distance = ring.min(ray(a, b)).min(ray((a + b) * k, (a - b) * k));
    let alpha = (0.5 - distance).clamp(0.0, 1.0);
    let c = if light_taskbar { 27.0 } else { 255.0 };
    // Windows icons use premultiplied BGRA, least significant byte first.
    let a = (255.0 * alpha).round() as u32;
    let rgb = (c * alpha).round() as u32;
    (a << 24) | (rgb << 16) | (rgb << 8) | rgb
}

fn create_sun_icon(light_taskbar: bool) -> Result<HICON, String> {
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
            *pixel = sun_pixel(
                (i % 32) as f32 - 15.5,
                (i / 32) as f32 - 15.5,
                light_taskbar,
            );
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
    light_taskbar: bool,
    added: Cell<bool>,
}

impl TrayIcon {
    pub fn new(hwnd: HWND, callback_msg: u32) -> Result<Self, String> {
        let light_taskbar = system_light_theme();
        let tray = Self {
            hwnd,
            callback_msg,
            icon: create_sun_icon(light_taskbar)?,
            light_taskbar,
            added: Cell::new(false),
        };
        if let Err(e) = tray.re_add() {
            log::warn(&format!("Tray icon deferred (taskbar not ready yet): {e}"));
        }
        Ok(tray)
    }

    pub fn is_added(&self) -> bool {
        self.added.get()
    }

    pub fn refresh_theme(&mut self) {
        let light = system_light_theme();
        if light == self.light_taskbar {
            return;
        }
        let icon = match create_sun_icon(light) {
            Ok(icon) => icon,
            Err(e) => {
                log::warn(&format!("Failed to create tray icon: {e}"));
                return;
            }
        };
        let old = std::mem::replace(&mut self.icon, icon);
        self.light_taskbar = light;
        unsafe {
            if self.added.get() && !Shell_NotifyIconW(NIM_MODIFY, &self.data(NIF_ICON)).as_bool() {
                log::warn("Failed to update tray icon theme");
            }
            let _ = DestroyIcon(old);
        }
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
            AppendMenuW(menu, MF_STRING, CMD_OPEN_SETTINGS, w!("Настройки..."))?;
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
    fn sun_has_a_hollow_ring_and_eight_rays_in_the_taskbar_foreground() {
        for (light, ink) in [(false, 0xffffffff), (true, 0xff1b1b1b)] {
            assert_eq!(sun_pixel(15.5, 15.5, light), 0);
            assert_eq!(sun_pixel(0.5, 0.5, light), 0);
            assert_eq!(sun_pixel(6.0, 0.0, light), ink);
            for i in 0..8 {
                let angle = i as f32 * std::f32::consts::FRAC_PI_4;
                assert_eq!(
                    sun_pixel(12.0 * angle.cos(), 12.0 * angle.sin(), light),
                    ink
                );
            }
        }
    }

    #[test]
    fn sun_is_monochrome_and_premultiplied_in_both_themes() {
        for light in [false, true] {
            for i in 0..1024 {
                let [b, g, r, a] =
                    sun_pixel((i % 32) as f32 - 15.5, (i / 32) as f32 - 15.5, light).to_le_bytes();
                assert!(r <= a && g <= a && b <= a);
                assert!(r == g && g == b);
            }
        }
    }
}
