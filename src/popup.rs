use crate::{log, monitors::MonitorInfo};
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    COLORREF, ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_ESCAPE, VK_TAB};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, HSTRING, PCWSTR, Result, w};

// STATIC styles are in Win32_System_SystemServices in windows 0.58.
const SS_CENTER: u32 = 1;
const SS_RIGHT: u32 = 2;
const SS_ETCHEDHORZ: u32 = 0x10;
const SS_NOPREFIX: u32 = 0x80;
const SS_ENDELLIPSIS: u32 = 0x4000;
// The SDK aliases TBM_GETPOS to WM_USER. windows 0.58 omits the alias.
const TBM_GETPOS: u32 = WM_USER;
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_BORDER.0);
const EX_STYLE: WINDOW_EX_STYLE = WINDOW_EX_STYLE(WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0);

fn dark_mode() -> bool {
    let mut value = 1u32;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    status == ERROR_SUCCESS && value == 0
}

fn scale(px: i32, dpi: u32) -> i32 {
    (px * dpi as i32 + 48) / 96
}

fn message_font(dpi: u32) -> HFONT {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    unsafe {
        let mut font = if SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            metrics.cbSize,
            Some((&raw mut metrics).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
        {
            let mut font = metrics.lfMessageFont;
            let system_dpi = GetDpiForSystem().max(1) as i32;
            font.lfHeight = (font.lfHeight * dpi as i32).div_euclid(system_dpi);
            font
        } else {
            let mut font = LOGFONTW {
                lfHeight: -scale(13, dpi),
                ..Default::default()
            };
            for (dest, ch) in font.lfFaceName.iter_mut().zip("Segoe UI".encode_utf16()) {
                *dest = ch;
            }
            font
        };
        font.lfWidth = 0;
        CreateFontIndirectW(&font)
    }
}

fn work_area(anchor: Option<RECT>) -> Result<RECT> {
    unsafe {
        if let Some(rect) = anchor {
            let pt = POINT {
                x: rect.left.midpoint(rect.right),
                y: rect.top.midpoint(rect.bottom),
            };
            let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                return Ok(info.rcWork);
            }
        }
        let mut rect = RECT::default();
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some((&raw mut rect).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
        Ok(rect)
    }
}

fn position(work: RECT, anchor: Option<RECT>, width: i32, height: i32, gap: i32) -> (i32, i32) {
    let (x, y) = if let Some(icon) = anchor {
        let above = icon.top - gap - height;
        let y = if above < work.top {
            icon.bottom + gap
        } else {
            above
        };
        (icon.left.midpoint(icon.right) - width / 2, y)
    } else {
        (work.right - gap - width, work.bottom - gap - height)
    };
    (
        x.clamp(work.left, (work.right - width).max(work.left)),
        y.clamp(work.top, (work.bottom - height).max(work.top)),
    )
}

fn mean(monitors: &[MonitorInfo]) -> u8 {
    let total: usize = monitors.iter().map(|m| usize::from(m.brightness)).sum();
    ((total + monitors.len() / 2) / monitors.len().max(1)) as u8
}

// Only shared cells are visible to the reentrant window procedure. The owner
// keeps the Rc alive through DestroyWindow, including all child teardown.
struct Events {
    owner: HWND,
    msg_all: u32,
    msg_one: u32,
    last_hidden_at: Cell<Option<Instant>>,
    updating_ui: Cell<bool>,
    background: Cell<COLORREF>,
    foreground: Cell<COLORREF>,
    brush: Cell<HBRUSH>,
}

impl Events {
    fn hide(&self, hwnd: HWND) {
        if unsafe { IsWindowVisible(hwnd) }.as_bool() {
            self.last_hidden_at.set(Some(Instant::now()));
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
    }

    fn set_palette(&self) -> Result<()> {
        let (bg, fg) = if dark_mode() {
            (0x252525, 0xf5f5f5)
        } else {
            (0xf9f9f9, 0x181818)
        };
        let brush = unsafe { CreateSolidBrush(COLORREF(bg)) };
        if brush.is_invalid() {
            return Err(Error::from_win32());
        }
        self.background.set(COLORREF(bg));
        self.foreground.set(COLORREF(fg));
        let old = self.brush.replace(brush);
        if !old.is_invalid() {
            unsafe {
                let _ = DeleteObject(old);
            }
        }
        Ok(())
    }
}

unsafe extern "system" fn popup_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Events;
        let Some(events) = ptr.as_ref() else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        match msg {
            WM_ACTIVATE if wp.0 as u16 as u32 == WA_INACTIVE => events.hide(hwnd),
            WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => events.hide(hwnd),
            WM_CLOSE => events.hide(hwnd),
            WM_ERASEBKGND if !events.brush.get().is_invalid() => {
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                FillRect(HDC(wp.0 as *mut _), &rect, events.brush.get());
                return LRESULT(1);
            }
            WM_THEMECHANGED | WM_SETTINGCHANGE if IsWindowVisible(hwnd).as_bool() => {
                if events.set_palette().is_ok() {
                    let _ = RedrawWindow(
                        hwnd,
                        None,
                        None,
                        RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN,
                    );
                }
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            WM_CTLCOLORSTATIC => {
                let dc = HDC(wp.0 as *mut _);
                SetTextColor(dc, events.foreground.get());
                SetBkColor(dc, events.background.get());
                return LRESULT(events.brush.get().0 as isize);
            }
            WM_HSCROLL if lp.0 != 0 && !events.updating_ui.get() => {
                let slider = HWND(lp.0 as *mut _);
                if IsChild(hwnd, slider).as_bool() && wp.0 as u16 as u32 != TB_ENDTRACK {
                    let pos = SendMessageW(slider, TBM_GETPOS, WPARAM(0), LPARAM(0)).0;
                    let id = GetDlgCtrlID(slider);
                    // The owner synchronously previews the change and syncs all labels.
                    if id == 1 {
                        SendMessageW(
                            events.owner,
                            events.msg_all,
                            WPARAM(pos as usize),
                            LPARAM(0),
                        );
                    } else if id >= 2 {
                        SendMessageW(
                            events.owner,
                            events.msg_one,
                            WPARAM((id - 2) as usize),
                            LPARAM(pos),
                        );
                    }
                }
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        LRESULT(0)
    }
}

struct Row {
    slider: HWND,
    percent: HWND,
    value: Option<u8>,
}

pub struct PopupWindow {
    hwnd: HWND,
    events: Rc<Events>,
    rows: Vec<Row>,
    monitors: Vec<MonitorInfo>,
    font: HFONT,
    anchor: Option<RECT>,
}

impl PopupWindow {
    pub fn new(owner: HWND, msg_all: u32, msg_one: u32) -> Result<Self> {
        unsafe {
            InitCommonControlsEx(&INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_BAR_CLASSES,
            })
            .ok()?;
            let class = WNDCLASSW {
                lpfnWndProc: Some(popup_proc),
                hInstance: GetModuleHandleW(None)?.into(),
                lpszClassName: w!("BrightnessTrayPopup"),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(Error::from_win32());
            }
            let hwnd = CreateWindowExW(
                EX_STYLE,
                class.lpszClassName,
                w!("Brightness Tray"),
                STYLE,
                0,
                0,
                1,
                1,
                owner,
                None,
                class.hInstance,
                None,
            )?;
            let events = Rc::new(Events {
                owner,
                msg_all,
                msg_one,
                last_hidden_at: Cell::new(None),
                updating_ui: Cell::new(false),
                foreground: Cell::default(),
                background: Cell::default(),
                brush: Cell::default(),
            });
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Rc::as_ptr(&events) as isize);
            Ok(Self {
                hwnd,
                events,
                rows: Vec::new(),
                monitors: Vec::new(),
                font: HFONT::default(),
                anchor: None,
            })
        }
    }

    fn child(
        &self,
        class: PCWSTR,
        text: &str,
        style: u32,
        id: usize,
        bounds: [i32; 4],
    ) -> Result<HWND> {
        let [x, y, width, height] = bounds;
        unsafe {
            let child = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                &HSTRING::from(text),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                x,
                y,
                width,
                height,
                self.hwnd,
                HMENU(id as *mut _),
                None,
                None,
            )?;
            SendMessageW(child, WM_SETFONT, WPARAM(self.font.0 as usize), LPARAM(0));
            Ok(child)
        }
    }

    fn rebuild(&mut self, monitors: &[MonitorInfo]) -> Result<()> {
        let work = work_area(self.anchor)?;
        unsafe {
            // Move the hidden window to its destination before querying its per-monitor DPI.
            if !IsWindowVisible(self.hwnd).as_bool() {
                SetWindowPos(
                    self.hwnd,
                    None,
                    work.left,
                    work.top,
                    1,
                    1,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )?;
            }
            let dpi = GetDpiForWindow(self.hwnd);
            let px = |n| scale(n, dpi);
            let width = px(300);
            let show_master = monitors.len() >= 2;
            let content_height = if monitors.is_empty() {
                48
            } else if show_master {
                24 + 58 * (monitors.len() as i32 + 1)
            } else {
                20 + 58
            };
            let mut size = RECT {
                right: width,
                bottom: px(content_height),
                ..Default::default()
            };
            AdjustWindowRectExForDpi(&mut size, STYLE, false, EX_STYLE, dpi)?;
            let w = size.right - size.left;
            let h = size.bottom - size.top;
            let (x, y) = position(work, self.anchor, w, h, px(8));

            self.rows.clear();
            while let Ok(child) = GetWindow(self.hwnd, GW_CHILD) {
                DestroyWindow(child)?;
            }
            self.events.set_palette()?;
            if !self.font.is_invalid() {
                let _ = DeleteObject(self.font);
            }
            self.font = message_font(dpi);
            SetWindowPos(self.hwnd, None, x, y, w, h, SWP_NOACTIVATE | SWP_NOZORDER)?;
            let pad = px(12);
            let inner = width - 2 * pad;
            monitors.clone_into(&mut self.monitors);
            if monitors.is_empty() {
                self.child(
                    w!("STATIC"),
                    "Мониторы не найдены",
                    SS_CENTER,
                    0,
                    [pad, px(14), inner, px(22)],
                )?;
                let _ = InvalidateRect(self.hwnd, None, true);
                return Ok(());
            }
            if show_master {
                self.child(
                    w!("STATIC"),
                    "",
                    SS_ETCHEDHORZ,
                    0,
                    [pad, px(66), inner, px(2)],
                )?;
            }
            let labels = show_master
                .then_some(("Все", 1))
                .into_iter()
                .chain(monitors.iter().map(|m| (m.name.as_str(), m.id + 2)));
            for (index, (name, id)) in labels.enumerate() {
                let top = px(12 + index as i32 * 58 + if show_master && index > 0 { 4 } else { 0 });
                self.child(
                    w!("STATIC"),
                    name,
                    SS_ENDELLIPSIS | SS_NOPREFIX,
                    0,
                    [pad, top, inner - px(56), px(20)],
                )?;
                let percent = self.child(
                    w!("STATIC"),
                    "",
                    SS_RIGHT,
                    0,
                    [width - pad - px(52), top, px(52), px(20)],
                )?;
                let slider = self.child(
                    TRACKBAR_CLASSW,
                    "",
                    TBS_HORZ | TBS_BOTH | TBS_NOTICKS | WS_TABSTOP.0,
                    id,
                    [pad, top + px(21), inner, px(28)],
                )?;
                SendMessageW(slider, TBM_SETRANGE, WPARAM(0), LPARAM(100 << 16));
                self.rows.push(Row {
                    slider,
                    percent,
                    value: None,
                });
            }
            self.update_values(monitors);
            let _ = InvalidateRect(self.hwnd, None, true);
        }
        Ok(())
    }

    fn update_values(&mut self, monitors: &[MonitorInfo]) {
        self.events.updating_ui.set(true);
        let values = (monitors.len() >= 2)
            .then(|| mean(monitors))
            .into_iter()
            .chain(monitors.iter().map(|m| m.brightness));
        for (row, value) in self.rows.iter_mut().zip(values) {
            if row.value.replace(value) != Some(value) {
                unsafe {
                    SendMessageW(row.slider, TBM_SETPOS, WPARAM(1), LPARAM(value.into()));
                    let _ = SetWindowTextW(row.percent, &HSTRING::from(format!("{value}%")));
                }
            }
        }
        self.events.updating_ui.set(false);
    }

    pub fn hide(&self) {
        self.events.hide(self.hwnd);
    }

    pub fn toggle(&mut self, monitors: &[MonitorInfo], anchor: Option<RECT>) {
        if unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            self.hide();
            return;
        }
        if self
            .events
            .last_hidden_at
            .get()
            .is_some_and(|at| at.elapsed() < Duration::from_millis(220))
        {
            return;
        }
        self.anchor = anchor;
        if let Err(e) = self.rebuild(monitors) {
            log::error(&format!("Popup creation failed: {e}"));
            return;
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOW);
            let _ = SetForegroundWindow(self.hwnd);
            if let Some(row) = self.rows.first() {
                let _ = SetFocus(row.slider);
            }
        }
    }

    pub fn sync(&mut self, monitors: &[MonitorInfo]) {
        if !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
            return;
        }
        if self.monitors.len() != monitors.len()
            || self
                .monitors
                .iter()
                .zip(monitors)
                .any(|(a, b)| a.id != b.id || a.name != b.name)
        {
            if let Err(e) = self.rebuild(monitors) {
                log::error(&format!("Popup refresh failed: {e}"));
                self.hide();
            }
        } else {
            self.update_values(monitors);
        }
    }

    pub fn handle_key(&self, msg: &MSG) -> bool {
        if msg.message != WM_KEYDOWN
            || (msg.hwnd != self.hwnd && !unsafe { IsChild(self.hwnd, msg.hwnd) }.as_bool())
        {
            return false;
        }
        match msg.wParam.0 as u16 {
            key if key == VK_ESCAPE.0 => {
                self.hide();
                true
            }
            key if key == VK_TAB.0 => unsafe { IsDialogMessageW(self.hwnd, msg).as_bool() },
            _ => false,
        }
    }
}

impl Drop for PopupWindow {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            if !self.font.is_invalid() {
                let _ = DeleteObject(self.font);
            }
            if !self.events.brush.get().is_invalid() {
                let _ = DeleteObject(self.events.brush.get());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitors::MonitorBackend;

    #[test]
    fn master_rounds_half_up() {
        let displays = [20, 51].map(|brightness| MonitorInfo {
            id: 0,
            name: String::new(),
            backend: MonitorBackend::Ddc,
            brightness,
        });
        assert_eq!(mean(&displays), 36);
        assert_eq!(mean(&[]), 0);
    }

    #[test]
    fn popup_clamps_to_secondary_work_area() {
        let work = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        let mut icon = RECT {
            left: -24,
            top: 1040,
            right: -2,
            bottom: 1072,
        };
        assert_eq!(position(work, Some(icon), 300, 180, 8), (-300, 852));
        icon.top = 0;
        icon.bottom = 32;
        assert_eq!(position(work, Some(icon), 300, 180, 8), (-300, 40));
        assert_eq!(position(work, None, 300, 180, 8), (-308, 852));
    }
}
