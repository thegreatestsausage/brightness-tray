//! Modeless settings dialog. Only the handle slot survives closing the window.

use crate::config::{self, Config, HotkeysConfig, PauseBehavior, ScheduleConfig};
use crate::schedule::{self, SchedulePoint};
use crate::{autostart, hotkeys, log};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::OnceLock;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, HSTRING, Owned, PCWSTR, Result as WinResult, w};

type MonitorPoints = BTreeMap<String, Vec<SchedulePoint>>;

fn format_presets(presets: &BTreeMap<String, u8>) -> String {
    presets
        .iter()
        .map(|(key, value)| format!("{key} = {value}"))
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn format_schedule_points(points: &[SchedulePoint]) -> String {
    let mut sorted = points.to_vec();
    sorted.sort_by_key(|point| point.minutes);
    sorted
        .iter()
        .map(|p| format!("{} = {}", schedule::format_hhmm(p.minutes), p.brightness))
        .collect::<Vec<_>>()
        .join("\r\n")
}

fn parse_lines(
    text: &str,
    section: &str,
    mut add: impl FnMut(&str, u8) -> Result<(), String>,
) -> Result<(), String> {
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let context = |message: &str| format!("{section}, строка {}: {message}", index + 1);
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| context("пропущен знак «=»"))?;
        let brightness = value
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|v| *v <= 100)
            .ok_or_else(|| context("укажите целое число от 0 до 100"))?;
        add(key.trim(), brightness).map_err(|e| context(&e))?;
    }
    Ok(())
}

fn unique_hotkey(key: &str, seen: &mut BTreeSet<(u32, u32)>) -> Result<(), String> {
    let spec = hotkeys::parse_hotkey(key).map_err(|_| format!("недопустимое сочетание «{key}»"))?;
    if !seen.insert((spec.modifiers, spec.vk)) {
        return Err(format!("сочетание «{key}» уже занято"));
    }
    Ok(())
}

fn parse_presets(text: &str) -> Result<BTreeMap<String, u8>, String> {
    let mut presets = BTreeMap::new();
    let mut seen = BTreeSet::new();
    parse_lines(text, "Пресеты", |key, brightness| {
        unique_hotkey(key, &mut seen)?;
        presets.insert(key.to_owned(), brightness);
        Ok(())
    })?;
    Ok(presets)
}

fn parse_schedule_points(text: &str) -> Result<Vec<SchedulePoint>, String> {
    let mut points = BTreeMap::new();
    parse_lines(text, "Расписание", |time, brightness| {
        let minutes = schedule::parse_hhmm(time)
            .map_err(|_| format!("недопустимое время «{time}», ожидается ЧЧ:ММ"))?;
        if points.insert(minutes, brightness).is_some() {
            return Err(format!("время «{time}» указано дважды"));
        }
        Ok(())
    })?;
    Ok(points
        .into_iter()
        .map(|(minutes, brightness)| SchedulePoint {
            minutes,
            brightness,
        })
        .collect())
}

struct Form {
    step: String,
    debounce: String,
    up: String,
    down: String,
    toggle: String,
    media: bool,
    presets: String,
    enabled: bool,
    transition: String,
    pause: PauseBehavior,
    points: String,
}

fn validate_and_build_config(
    form: &Form,
    original_monitors: &MonitorPoints,
) -> Result<Config, String> {
    let number = |text: &str, name: &str, min, max| {
        text.trim()
            .parse::<u16>()
            .ok()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| format!("{name}: укажите целое число от {min} до {max}."))
    };
    let step = number(&form.step, "Шаг яркости", 1, 50)? as u8;
    let debounce_ms = number(&form.debounce, "Дебаунс", 10, 2000)? as u64;
    let transition_minutes = number(&form.transition, "Плавный переход", 0, 720)?;
    let mut seen = BTreeSet::new();
    let mut binding = |text: &str, name: &str| -> Result<Option<String>, String> {
        let key = text.trim();
        if key.is_empty() {
            return Ok(None);
        }
        unique_hotkey(key, &mut seen).map_err(|e| format!("{name}: {e}"))?;
        Ok(Some(key.to_owned()))
    };
    let hotkeys = HotkeysConfig {
        brightness_up: binding(&form.up, "Увеличить яркость")?,
        brightness_down: binding(&form.down, "Уменьшить яркость")?,
        toggle_schedule: binding(&form.toggle, "Переключить расписание")?,
        media_brightness_keys: form.media,
        presets: parse_presets(&form.presets)?,
    };
    for key in hotkeys.presets.keys() {
        unique_hotkey(key, &mut seen).map_err(|e| format!("Пресеты: {e}"))?;
    }
    Ok(Config {
        step,
        debounce_ms,
        hotkeys,
        schedule: ScheduleConfig {
            enabled: form.enabled,
            transition_minutes,
            pause_on_manual: form.pause,
            points: parse_schedule_points(&form.points)?,
            monitors: original_monitors.clone(),
        },
    })
}

const STEP: i32 = 101;
const DEBOUNCE: i32 = 102;
const AUTOSTART: i32 = 103;
const UP: i32 = 104;
const DOWN: i32 = 105;
const TOGGLE: i32 = 106;
const MEDIA: i32 = 107;
const PRESETS: i32 = 108;
const ENABLED: i32 = 109;
const TRANSITION: i32 = 110;
const PAUSE: i32 = 111;
const POINTS: i32 = 112;
const OPEN_CONFIG: i32 = 113;
const PAUSE_OPTIONS: [(PauseBehavior, PCWSTR); 3] = [
    (PauseBehavior::UntilNextPoint, w!("До следующей точки")),
    (PauseBehavior::Indefinite, w!("До ручного сброса")),
    (PauseBehavior::None, w!("Не приостанавливать")),
];

fn checked(hwnd: HWND, id: i32) -> bool {
    unsafe { SendDlgItemMessageW(hwnd, id, BM_GETCHECK, WPARAM(0), LPARAM(0)).0 == 1 }
}

fn read_form(hwnd: HWND) -> Result<Form, String> {
    let text = |id| unsafe {
        let edit = GetDlgItem(hwnd, id).map_err(|e| e.to_string())?;
        let mut buf = vec![0; GetWindowTextLengthW(edit) as usize + 1];
        let len = GetWindowTextW(edit, &mut buf) as usize;
        String::from_utf16(&buf[..len]).map_err(|e| e.to_string())
    };
    let index = unsafe { SendDlgItemMessageW(hwnd, PAUSE, CB_GETCURSEL, WPARAM(0), LPARAM(0)) };
    Ok(Form {
        step: text(STEP)?,
        debounce: text(DEBOUNCE)?,
        up: text(UP)?,
        down: text(DOWN)?,
        toggle: text(TOGGLE)?,
        media: checked(hwnd, MEDIA),
        presets: text(PRESETS)?,
        enabled: checked(hwnd, ENABLED),
        transition: text(TRANSITION)?,
        pause: PAUSE_OPTIONS
            .get(index.0 as usize)
            .ok_or("Выберите режим паузы.")?
            .0,
        points: text(POINTS)?,
    })
}

const CLASS: PCWSTR = w!("BrightnessTraySettings");
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_OVERLAPPED.0 | WS_CAPTION.0 | WS_SYSMENU.0);
const EX_STYLE: WINDOW_EX_STYLE = WS_EX_DLGMODALFRAME;

struct Control {
    hwnd: HWND,
    bounds: [i32; 4],
    heading: bool,
}

struct Controls {
    parent: HWND,
    items: Vec<Control>,
}

impl Controls {
    fn add(
        &mut self,
        class: PCWSTR,
        id: i32,
        text: &str,
        style: u32,
        bounds: [i32; 4],
    ) -> WinResult<HWND> {
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                &HSTRING::from(text),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                0,
                0,
                0,
                0,
                self.parent,
                HMENU(id as *mut _),
                None,
                None,
            )?
        };
        self.items.push(Control {
            hwnd,
            bounds,
            heading: id == -1,
        });
        Ok(hwnd)
    }

    fn label(&mut self, text: &str, y: i32, width: i32) -> WinResult<()> {
        self.add(w!("STATIC"), 0, text, 0, [16, y, width, 19])?;
        Ok(())
    }

    fn heading(&mut self, text: &str, y: i32) -> WinResult<()> {
        self.add(w!("STATIC"), -1, text, 0, [16, y, 428, 19])?;
        Ok(())
    }

    fn edit(&mut self, id: i32, y: i32, label: &str, value: &str) -> WinResult<()> {
        self.label(label, y + 3, 223)?;
        let numeric = matches!(id, STEP | DEBOUNCE | TRANSITION);
        let style = ES_AUTOHSCROLL | if numeric { ES_NUMBER } else { 0 };
        self.add(
            w!("EDIT"),
            id,
            value,
            WS_BORDER.0 | WS_TABSTOP.0 | style as u32,
            [244, y, if numeric { 80 } else { 200 }, 23],
        )?;
        Ok(())
    }

    fn multiline(
        &mut self,
        id: i32,
        y: i32,
        height: i32,
        label: &str,
        text: &str,
    ) -> WinResult<()> {
        self.label(label, y, 428)?;
        let style = WS_BORDER.0
            | WS_TABSTOP.0
            | WS_VSCROLL.0
            | (ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32;
        self.add(w!("EDIT"), id, text, style, [16, y + 20, 428, height])?;
        Ok(())
    }

    fn checkbox(&mut self, id: i32, y: i32, label: &str, on: bool) -> WinResult<()> {
        let button = self.add(
            w!("BUTTON"),
            id,
            label,
            WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32,
            [16, y, 428, 21],
        )?;
        unsafe { SendMessageW(button, BM_SETCHECK, WPARAM(on as usize), LPARAM(0)) };
        Ok(())
    }

    fn populate(&mut self, cfg: &Config, autostart: bool) -> WinResult<i32> {
        self.heading("Общие", 10)?;
        self.edit(STEP, 31, "Шаг яркости (1–50%):", &cfg.step.to_string())?;
        self.edit(
            DEBOUNCE,
            59,
            "Дебаунс (10–2000 мс):",
            &cfg.debounce_ms.to_string(),
        )?;
        self.checkbox(
            AUTOSTART,
            87,
            "Запускать вместе с Windows (автозапуск)",
            autostart,
        )?;

        let keys = &cfg.hotkeys;
        self.heading("Горячие клавиши", 116)?;
        self.edit(
            UP,
            137,
            "Увеличить яркость:",
            keys.brightness_up.as_deref().unwrap_or(""),
        )?;
        self.edit(
            DOWN,
            165,
            "Уменьшить яркость:",
            keys.brightness_down.as_deref().unwrap_or(""),
        )?;
        self.edit(
            TOGGLE,
            193,
            "Переключить расписание:",
            keys.toggle_schedule.as_deref().unwrap_or(""),
        )?;
        self.checkbox(
            MEDIA,
            221,
            "Аппаратные клавиши яркости (Fn+F1 / Fn+F2)",
            keys.media_brightness_keys,
        )?;
        self.multiline(
            PRESETS,
            246,
            58,
            "Пресеты (по строкам: Хоткей = 0..100):",
            &format_presets(&keys.presets),
        )?;

        let schedule = &cfg.schedule;
        self.heading("Расписание", 334)?;
        self.checkbox(ENABLED, 355, "Включить расписание", schedule.enabled)?;
        self.edit(
            TRANSITION,
            381,
            "Плавный переход (0–720 мин):",
            &schedule.transition_minutes.to_string(),
        )?;
        self.label("При ручном изменении:", 412, 223)?;
        let combo = self.add(
            w!("COMBOBOX"),
            PAUSE,
            "",
            WS_TABSTOP.0 | WS_VSCROLL.0 | CBS_DROPDOWNLIST as u32,
            [244, 409, 200, 128],
        )?;
        for (index, (mode, label)) in PAUSE_OPTIONS.iter().enumerate() {
            unsafe {
                if SendMessageW(combo, CB_ADDSTRING, WPARAM(0), LPARAM(label.0 as isize)).0 < 0 {
                    return Err(Error::from_win32());
                }
                if *mode == schedule.pause_on_manual {
                    SendMessageW(combo, CB_SETCURSEL, WPARAM(index), LPARAM(0));
                }
            }
        }
        self.multiline(
            POINTS,
            438,
            74,
            "Точки расписания (по строкам: HH:MM = 0..100):",
            &format_schedule_points(&schedule.points),
        )?;

        let mut y = 544;
        if !schedule.monitors.is_empty() {
            self.add(
                w!("STATIC"),
                0,
                "Индивидуальные переопределения по мониторам сохраняются из config.toml",
                0,
                [16, 538, 428, 36],
            )?;
            y += 38;
        }
        for (id, text, x, width) in [
            (OPEN_CONFIG, "Открыть config.toml", 16, 154),
            (IDOK.0, "Сохранить", 244, 96),
            (IDCANCEL.0, "Отмена", 348, 96),
        ] {
            let style = if id == IDOK.0 {
                BS_DEFPUSHBUTTON
            } else {
                BS_PUSHBUTTON
            };
            self.add(
                w!("BUTTON"),
                id,
                text,
                WS_TABSTOP.0 | style as u32,
                [x, y, width, 28],
            )?;
        }
        Ok(y + 40)
    }
}

fn scale(px: i32, dpi: u32) -> i32 {
    (px * dpi as i32 + 48) / 96
}

fn message_fonts(dpi: u32) -> WinResult<[Owned<HFONT>; 2]> {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    unsafe {
        if SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some((&raw mut metrics).cast()),
            0,
            dpi,
        )
        .is_err()
        {
            metrics.lfMessageFont.lfHeight = -scale(13, dpi);
            let face = &mut metrics.lfMessageFont.lfFaceName;
            for (dest, ch) in face.iter_mut().zip("Segoe UI\0".encode_utf16()) {
                *dest = ch;
            }
        }
        let create = |font: &LOGFONTW| {
            let handle = CreateFontIndirectW(font);
            if handle.is_invalid() {
                return Err(Error::from_win32());
            }
            Ok(Owned::new(handle))
        };
        let normal = create(&metrics.lfMessageFont)?;
        metrics.lfMessageFont.lfWeight = FW_BOLD.0 as i32;
        Ok([normal, create(&metrics.lfMessageFont)?])
    }
}

fn work_area(point: POINT) -> WinResult<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST), &mut info).ok()? };
    Ok(info.rcWork)
}

struct Dialog {
    handle: Rc<Cell<Option<HWND>>>,
    owner: HWND,
    msg_saved: u32,
    msg_open_config: u32,
    initial_autostart: bool,
    original_monitors: MonitorPoints,
    controls: Controls,
    height: i32,
    fonts: Cell<[Owned<HFONT>; 2]>,
}

impl Dialog {
    fn layout(&self, dpi: u32, work: RECT, position: Option<POINT>) -> WinResult<()> {
        let mut frame = RECT::default();
        unsafe { AdjustWindowRectExForDpi(&mut frame, STYLE, false, EX_STYLE, dpi)? };
        let frame_w = frame.right - frame.left;
        let frame_h = frame.bottom - frame.top;
        let available_w = work.right - work.left - frame_w;
        let available_h = work.bottom - work.top - frame_h;
        // Keep the action row on screen even on small displays at high scaling.
        let dpi = (dpi as i32)
            .min(available_h * 96 / self.height)
            .min(available_w * 96 / 460)
            .max(1) as u32;
        let width = scale(460, dpi) + frame_w;
        let height = scale(self.height, dpi) + frame_h;
        let origin = position.unwrap_or(POINT {
            x: work.left + (work.right - work.left - width) / 2,
            y: work.top + (work.bottom - work.top - height) / 2,
        });
        let fonts = message_fonts(dpi)?;
        unsafe {
            SetWindowPos(
                self.controls.parent,
                None,
                origin.x.min(work.right - width).max(work.left),
                origin.y.min(work.bottom - height).max(work.top),
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
            for item in &self.controls.items {
                let [x, y, w, h] = item.bounds.map(|v| scale(v, dpi));
                SetWindowPos(item.hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE)?;
            }
            for item in &self.controls.items {
                let font = &fonts[item.heading as usize];
                SendMessageW(item.hwnd, WM_SETFONT, WPARAM(font.0 as usize), LPARAM(1));
            }
        }
        // Release old GDI objects only after every control has switched fonts.
        self.fonts.set(fonts);
        Ok(())
    }

    fn notify(&self, message: u32) {
        if let Err(e) = unsafe { PostMessageW(self.owner, message, WPARAM(0), LPARAM(0)) } {
            log::error(&format!("Settings notification failed: {e}"));
            warning(
                self.controls.parent,
                &format!("Не удалось передать команду приложению: {e}"),
            );
        }
    }

    fn save(&self) -> Result<(), String> {
        let hwnd = self.controls.parent;
        let form = read_form(hwnd)?;
        let new_config = validate_and_build_config(&form, &self.original_monitors)?;
        let startup = checked(hwnd, AUTOSTART);
        config::save_config(&config::config_path(), &new_config)?;
        if startup != self.initial_autostart
            && let Err(e) = autostart::set_enabled(startup)
        {
            warning(
                hwnd,
                &format!("Настройки сохранены, но изменить автозапуск не удалось.\n{e}"),
            );
        }
        self.notify(self.msg_saved);
        Ok(())
    }
}

fn warning(hwnd: HWND, message: &str) {
    unsafe {
        MessageBoxW(
            hwnd,
            &HSTRING::from(message),
            w!("Ошибка в настройках"),
            MB_OK | MB_ICONWARNING,
        );
    }
}

unsafe extern "system" fn settings_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Dialog;
        if !ptr.is_null() && msg == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let dialog = Rc::from_raw(ptr);
            dialog.handle.set(None);
        } else if !ptr.is_null()
            && matches!(msg, WM_COMMAND | WM_CLOSE | DM_GETDEFID | WM_DPICHANGED)
        {
            // Modal warnings and DestroyWindow can re-enter this procedure.
            // Retain a separate reference for this call until it returns.
            Rc::increment_strong_count(ptr);
            let dialog = Rc::from_raw(ptr);
            match msg {
                DM_GETDEFID => return LRESULT(((DC_HASDEFID << 16) | IDOK.0 as u32) as isize),
                WM_DPICHANGED => {
                    let rect = &*(lp.0 as *const RECT);
                    let center = POINT {
                        x: rect.left.midpoint(rect.right),
                        y: rect.top.midpoint(rect.bottom),
                    };
                    let pos = POINT {
                        x: rect.left,
                        y: rect.top,
                    };
                    let dpi = (wp.0 & 0xffff) as u32;
                    if let Err(e) =
                        work_area(center).and_then(|work| dialog.layout(dpi, work, Some(pos)))
                    {
                        log::warn(&format!("Settings DPI update failed: {e}"));
                    }
                }
                WM_CLOSE => {
                    let _ = DestroyWindow(hwnd);
                }
                WM_COMMAND => match (wp.0 & 0xffff) as i32 {
                    OPEN_CONFIG => dialog.notify(dialog.msg_open_config),
                    id if id == IDCANCEL.0 => {
                        let _ = DestroyWindow(hwnd);
                    }
                    id if id == IDOK.0 => match dialog.save() {
                        Ok(()) => {
                            let _ = DestroyWindow(hwnd);
                        }
                        Err(e) => warning(hwnd, &e),
                    },
                    _ => {}
                },
                _ => {}
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

fn register_class() -> WinResult<()> {
    static REGISTERED: OnceLock<WinResult<()>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(settings_proc),
                hInstance: GetModuleHandleW(None)?.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as *mut _),
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(Error::from_win32());
            }
            Ok(())
        })
        .clone()
}

#[derive(Default)]
pub struct SettingsWindow {
    hwnd: Rc<Cell<Option<HWND>>>,
}

impl SettingsWindow {
    pub fn hwnd(&self) -> Option<HWND> {
        self.hwnd
            .get()
            .filter(|&hwnd| unsafe { IsWindow(hwnd).as_bool() })
    }

    pub fn open(
        &mut self,
        owner: HWND,
        msg_saved: u32,
        msg_open_config: u32,
        config: &Config,
        autostart_enabled: bool,
    ) -> Result<(), String> {
        if let Some(hwnd) = self.hwnd() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            return Ok(());
        }
        let create = || -> WinResult<()> {
            register_class()?;
            let mut cursor = POINT::default();
            unsafe { GetCursorPos(&mut cursor)? };
            let work = work_area(cursor)?;
            // Build hidden on the target monitor to obtain its DPI without flashing a partial form.
            let hwnd = unsafe {
                CreateWindowExW(
                    EX_STYLE,
                    CLASS,
                    w!("Настройки — Brightness Tray"),
                    STYLE,
                    work.left,
                    work.top,
                    1,
                    1,
                    owner,
                    None,
                    GetModuleHandleW(None)?,
                    None,
                )?
            };
            self.hwnd.set(Some(hwnd));
            let mut controls = Controls {
                parent: hwnd,
                items: Vec::new(),
            };
            let height = controls.populate(config, autostart_enabled)?;
            let dialog = Rc::new(Dialog {
                handle: self.hwnd.clone(),
                owner,
                msg_saved,
                msg_open_config,
                initial_autostart: autostart_enabled,
                original_monitors: config.schedule.monitors.clone(),
                controls,
                height,
                fonts: Cell::default(),
            });
            unsafe {
                dialog.layout(GetDpiForWindow(hwnd), work, None)?;
                let initial = GetDlgItem(hwnd, STEP)?;
                let ptr = Rc::into_raw(dialog);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
                if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != ptr as isize {
                    drop(Rc::from_raw(ptr));
                    return Err(Error::from_win32());
                }
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(initial);
            }
            Ok(())
        };
        create().map_err(|e| {
            self.close();
            format!("Не удалось открыть настройки: {e}")
        })
    }

    pub fn close(&mut self) {
        if let Some(hwnd) = self.hwnd() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        self.hwnd.set(None);
    }
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> Form {
        Form {
            step: "10".into(),
            debounce: "80".into(),
            up: "Ctrl+Alt+Up".into(),
            down: "Ctrl+Alt+Down".into(),
            toggle: " F13 ".into(),
            media: false,
            presets: "Ctrl+Alt+1 = 100".into(),
            enabled: true,
            transition: "30".into(),
            pause: PauseBehavior::Indefinite,
            points: "20:00 = 30\n7:00 = 60".into(),
        }
    }

    #[test]
    fn presets_round_trip_with_comments_blanks_and_crlf() {
        let parsed = parse_presets(" # presets\r\n F13=0 \n\n Ctrl+1  =  100").unwrap();
        let text = format_presets(&parsed);
        assert_eq!(text, "Ctrl+1 = 100\r\nF13 = 0");
        assert_eq!(parse_presets(&text).unwrap(), parsed);
        assert!(parse_presets("\n# empty").unwrap().is_empty());
    }

    #[test]
    fn presets_reject_syntax_invalid_bindings_and_equivalent_shortcuts() {
        for text in [
            "Ctrl+1 50",
            "F13 = 20 = 1",
            " = 2",
            "Fn+F1 = 10",
            "F13 = -1",
            "F13 = 101",
            "F13 = 300",
            "F13 = 20\nF13 = 80",
            "Ctrl+Alt+PageUp = 5\nalt+control+pgup = 6",
        ] {
            assert!(parse_presets(text).is_err(), "{text}");
        }
    }

    #[test]
    fn schedule_is_sorted_normalized_and_formatted_for_windows() {
        let mut points =
            parse_schedule_points("23:59 = 0\n # early\n\n0:00=100\r\n7:05 = 9").unwrap();
        assert_eq!(
            points.iter().map(|p| p.minutes).collect::<Vec<_>>(),
            [0, 425, 1439]
        );
        points.reverse();
        let text = format_schedule_points(&points);
        assert_eq!(text, "00:00 = 100\r\n07:05 = 9\r\n23:59 = 0");
        assert_eq!(parse_schedule_points(&text).unwrap()[1].brightness, 9);
        assert!(parse_schedule_points("# none\n").unwrap().is_empty());
    }

    #[test]
    fn invalid_or_duplicate_schedule_entries_report_the_line() {
        for text in [
            "24:00=1",
            "12:60=20",
            "12:0=5",
            "07:00=50",
            "10:00 50",
            "10:00=101",
            "10:00=",
            "10:00=0.1",
            "12:00=-1",
        ] {
            let error = parse_schedule_points(&format!("7:00=80\n# comment\n{text}")).unwrap_err();
            assert!(error.contains("строка 3"), "{error}");
        }
    }

    #[test]
    fn numeric_limits_are_inclusive_without_silent_clamping() {
        let build = |step: &str, debounce: &str, transition: &str| {
            let values = Form {
                step: step.into(),
                debounce: debounce.into(),
                transition: transition.into(),
                ..form()
            };
            validate_and_build_config(&values, &MonitorPoints::new())
        };
        assert!(build("1", "10", "0").is_ok());
        assert!(build("50", "2000", "720").is_ok());
        for (s, d, t) in [
            ("0", "80", "0"),
            ("51", "80", "0"),
            ("", "80", "0"),
            ("1", "9", "0"),
            ("1", "2001", "0"),
            ("1", "100000", "0"),
            ("1", "10", "-1"),
            ("1", "10", "721"),
            ("1", "10", "abc"),
        ] {
            assert!(build(s, d, t).is_err(), "{s}, {d}, {t}");
        }
    }

    #[test]
    fn invalid_fields_and_cross_action_conflicts_prevent_save() {
        for values in [
            Form {
                up: "Ctrl".into(),
                ..form()
            },
            Form {
                down: "F1".into(),
                ..form()
            },
            Form {
                toggle: "Fn+F2".into(),
                ..form()
            },
            Form {
                up: "alt+ctrl+down".into(),
                ..form()
            },
            Form {
                presets: "f13=100".into(),
                ..form()
            },
            Form {
                presets: "bad".into(),
                ..form()
            },
            Form {
                points: "30:00=20".into(),
                ..form()
            },
        ] {
            assert!(validate_and_build_config(&values, &MonitorPoints::new()).is_err());
        }
    }

    #[test]
    fn edited_config_preserves_overrides_even_with_empty_global_points() {
        let monitors = MonitorPoints::from([
            ("0".into(), parse_schedule_points("09:10 = 81").unwrap()),
            ("Office display".into(), vec![]),
        ]);
        for (pause, _) in PAUSE_OPTIONS {
            let values = Form {
                up: "  ".into(),
                down: String::new(),
                points: String::new(),
                pause,
                ..form()
            };
            let cfg = validate_and_build_config(&values, &monitors).unwrap();
            assert_eq!(cfg.hotkeys.brightness_up, None);
            assert_eq!(cfg.hotkeys.brightness_down, None);
            assert_eq!(cfg.hotkeys.toggle_schedule.as_deref(), Some("F13"));
            assert!(!cfg.hotkeys.media_brightness_keys);
            assert_eq!(cfg.hotkeys.presets["Ctrl+Alt+1"], 100);
            assert!(cfg.schedule.enabled);
            assert_eq!(cfg.schedule.pause_on_manual, pause);
            assert!(cfg.schedule.points.is_empty());
            assert_eq!(cfg.schedule.monitors, monitors);
            assert_eq!(
                config::parse_config(&config::serialize_config(&cfg)).unwrap(),
                cfg
            );
        }
    }
}
