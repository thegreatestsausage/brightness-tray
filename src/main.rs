#![windows_subsystem = "windows"]

mod autostart;
mod config;
mod hotkeys;
mod log;
mod monitors;
mod popup;
mod schedule;
mod settings;
mod tray;

use config::Config;
use hotkeys::{HotkeyAction, HotkeyManager};
use monitors::{MonitorInfo, MonitorWorker};
use popup::PopupWindow;
use schedule::ScheduleState;
use std::cell::RefCell;
use std::io::{self, Write};
use std::mem::offset_of;
use std::process::ExitCode;
use tray::{TrayIcon, TrayWheelHook};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDP_STATUS_SUCCESS, HidP_GetUsages, HidP_Input, HidP_MaxUsageListLength, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, HSTRING, Owned, w};

const TITLE: &str = "Brightness Tray";
const USAGE: &str = "Usage:
  brightness-tray.exe                         Start the tray app
  brightness-tray.exe --list                  List controllable monitors
  brightness-tray.exe --set <0-100> [--monitor N]  Set all monitors or zero-based index N
  brightness-tray.exe --autostart on|off      Change startup at sign-in
  brightness-tray.exe --debug-keys            Log raw keyboard/HID key events for 15 seconds
  brightness-tray.exe --help | -h             Show this help";

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    RunGui,
    List,
    Set {
        brightness: u8,
        monitor: Option<usize>,
    },
    Autostart(bool),
    DebugKeys,
    Help,
}

fn parse_cli_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliAction, String> {
    let args: Vec<_> = args.into_iter().collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let set = |value: &str, monitor| {
        let brightness = value
            .parse::<u8>()
            .ok()
            .filter(|v| *v <= 100)
            .ok_or("Brightness must be an integer from 0 to 100")?;
        Ok(CliAction::Set {
            brightness,
            monitor,
        })
    };
    match args.as_slice() {
        [] => Ok(CliAction::RunGui),
        ["--list"] => Ok(CliAction::List),
        ["--debug-keys"] => Ok(CliAction::DebugKeys),
        ["--help" | "-h"] => Ok(CliAction::Help),
        ["--autostart", "on"] => Ok(CliAction::Autostart(true)),
        ["--autostart", "off"] => Ok(CliAction::Autostart(false)),
        ["--set", value] => set(value, None),
        ["--set", value, "--monitor", id] | ["--monitor", id, "--set", value] => {
            let id = id
                .parse::<usize>()
                .map_err(|_| "Expected a zero-based monitor index")?;
            set(value, Some(id))
        }
        _ => Err("Invalid arguments".into()),
    }
}

fn execute_cli(action: CliAction) -> Result<(), String> {
    let monitors = match action {
        CliAction::List => monitors::list_monitors_sync(),
        CliAction::Set {
            brightness,
            monitor,
        } => monitors::set_brightness_sync(brightness, monitor)?,
        CliAction::Autostart(enabled) => {
            autostart::set_enabled(enabled)?;
            println!("Autostart {}", if enabled { "on" } else { "off" });
            return Ok(());
        }
        CliAction::DebugKeys => {
            return run_debug_keys();
        }
        CliAction::Help => {
            println!(
                "{USAGE}\n\nConfig: {}\nLog: {}",
                config::config_path().display(),
                log::log_path().display()
            );
            let (h, m, s) = log::local_time_hms();
            println!("Schedule clock (local): {h:02}:{m:02}:{s:02}");
            return Ok(());
        }
        CliAction::RunGui => unreachable!(),
    };
    if monitors.is_empty() {
        println!("No monitors with brightness control found");
    }
    for m in monitors {
        println!(
            "{}: {} [{}] {}%",
            m.id,
            m.name,
            m.backend.as_str(),
            m.brightness
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    let action = parse_cli_args(
        std::env::args_os()
            .skip(1)
            .map(|s| s.to_string_lossy().into_owned()),
    );
    if action == Ok(CliAction::RunGui) {
        return match run_gui() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                log::error(&e);
                ExitCode::FAILURE
            }
        };
    }

    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    let status = match action {
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            ExitCode::from(2)
        }
        Ok(action) => match execute_cli(action) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
    };
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    status
}

const CONSUMER_PAGE: u16 = 0x0c;
const LOGITECH_VENDOR_ID: u32 = 0x046d;
const LOGITECH_HIDPP_PAGE: u16 = 0xff00;

fn classify_consumer_usages(usages: &[u16]) -> Option<i8> {
    match (usages.contains(&0x006f), usages.contains(&0x0070)) {
        (true, false) => Some(1),
        (false, true) => Some(-1),
        _ => None,
    }
}

// Logitech HID++ 2.0 REPROG_CONTROLS_V4 (0x1B04) divertedButtonsEvent:
// Byte 0: 0x10 (short, 7B) or 0x11 (long, 20B)
// Byte 1: device index
// Byte 2: feature index
// Byte 3: 0x00 (event 0 = divertedButtonsEvent, sw_id 0 = device notification)
// Bytes 4..: big-endian 16-bit Control IDs (0x00C7 = Brightness Down, 0x00C8 = Brightness Up)
fn classify_logitech_hidpp_report(report: &[u8]) -> Option<i8> {
    if report.len() < 7 || !matches!(report[0], 0x10 | 0x11) || report[3] != 0x00 {
        return None;
    }
    let cid_end = if report[0] == 0x11 {
        report.len().min(12)
    } else {
        6
    };
    let (mut up, mut down) = (false, false);
    let (pairs, _) = report[4..cid_end].as_chunks::<2>();
    for &[hi, lo] in pairs {
        let cid = u16::from_be_bytes([hi, lo]);
        if cid == 0 {
            break;
        }
        if cid == 0x00c8 {
            up = true;
        } else if cid == 0x00c7 {
            down = true;
        }
    }
    match (up, down) {
        (true, false) => Some(1),
        (false, true) => Some(-1),
        _ => None,
    }
}

fn set_raw_input_brightness_keys(hwnd: HWND, enabled: bool) -> Result<(), String> {
    let flags = if enabled {
        RIDEV_INPUTSINK
    } else {
        RIDEV_REMOVE
    };
    let target = if enabled { hwnd } else { HWND::default() };
    let devices = [
        RAWINPUTDEVICE {
            usUsagePage: CONSUMER_PAGE,
            usUsage: 1,
            dwFlags: flags,
            hwndTarget: target,
        },
        RAWINPUTDEVICE {
            usUsagePage: LOGITECH_HIDPP_PAGE,
            usUsage: 1,
            dwFlags: flags,
            hwndTarget: target,
        },
        RAWINPUTDEVICE {
            usUsagePage: LOGITECH_HIDPP_PAGE,
            usUsage: 2,
            dwFlags: flags,
            hwndTarget: target,
        },
    ];
    unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) }
        .map_err(|e| format!("Raw Input brightness keys registration failed (enabled={enabled}): {e}"))
}

fn configure_input(hwnd: HWND, enabled: bool) {
    match set_raw_input_brightness_keys(hwnd, enabled) {
        Ok(()) => log::info(&format!("Raw Input brightness keys enabled={enabled}")),
        Err(e) => log::warn(&e),
    }
}

// RAWHID has a variable-length tail. Small reports can be shorter than
// sizeof(RAWINPUT), so read only the validated header and the actual bytes.
fn hid_reports(bytes: &mut [u8]) -> Option<std::slice::ChunksExactMut<'_, u8>> {
    let width = u32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    let count = u32::from_ne_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
    if width == 0 || count == 0 {
        return None;
    }
    let data = bytes.get_mut(offset_of!(RAWHID, bRawData)..)?;
    Some(
        data.get_mut(..width.checked_mul(count)?)?
            .chunks_exact_mut(width),
    )
}

fn read_raw_input(input: HRAWINPUT, mut adjust: impl FnMut(i8)) {
    const HEADER: u32 = size_of::<RAWINPUTHEADER>() as u32;
    unsafe {
        let mut size = 0;
        if GetRawInputData(input, RID_INPUT, None, &mut size, HEADER) != 0 || size < HEADER {
            return;
        }
        let mut packet = vec![0u8; size as usize];
        let read = GetRawInputData(
            input,
            RID_INPUT,
            Some(packet.as_mut_ptr().cast()),
            &mut size,
            HEADER,
        );
        if read < HEADER || read as usize > packet.len() {
            return;
        }
        let header = packet.as_ptr().cast::<RAWINPUTHEADER>().read_unaligned();
        if header.dwType != RIM_TYPEHID.0 || header.hDevice.is_invalid() {
            return;
        }
        let Some(reports) = hid_reports(&mut packet[offset_of!(RAWINPUT, data)..read as usize])
        else {
            return;
        };
        let mut info = RID_DEVICE_INFO {
            cbSize: size_of::<RID_DEVICE_INFO>() as u32,
            ..Default::default()
        };
        let mut info_sz = info.cbSize;
        if GetRawInputDeviceInfoW(
            header.hDevice,
            RIDI_DEVICEINFO,
            Some((&raw mut info).cast()),
            &mut info_sz,
        ) != u32::MAX
        {
            let hid = info.Anonymous.hid;
            if hid.dwVendorId == LOGITECH_VENDOR_ID && hid.usUsagePage == LOGITECH_HIDPP_PAGE {
                for report in reports {
                    if let Some(direction) = classify_logitech_hidpp_report(report) {
                        adjust(direction);
                    }
                }
                return;
            }
            if hid.usUsagePage != CONSUMER_PAGE {
                return;
            }
        }
        let mut length = 0u32;
        if GetRawInputDeviceInfoW(header.hDevice, RIDI_PREPARSEDDATA, None, &mut length) != 0
            || length == 0
        {
            return;
        }
        let mut data = vec![0u8; length as usize];
        let result = GetRawInputDeviceInfoW(
            header.hDevice,
            RIDI_PREPARSEDDATA,
            Some(data.as_mut_ptr().cast()),
            &mut length,
        );
        if result == u32::MAX || result == 0 {
            return;
        }
        let preparsed = PHIDP_PREPARSED_DATA(data.as_ptr() as isize);
        let capacity = HidP_MaxUsageListLength(HidP_Input, CONSUMER_PAGE, preparsed);
        if capacity == 0 {
            return;
        }
        let mut usages = vec![0u16; capacity as usize];
        for report in reports {
            let mut count = capacity;
            if HidP_GetUsages(
                HidP_Input,
                CONSUMER_PAGE,
                0,
                usages.as_mut_ptr(),
                &mut count,
                preparsed,
                report,
            ) == HIDP_STATUS_SUCCESS
                && let Some(direction) = classify_consumer_usages(&usages[..count as usize])
            {
                adjust(direction);
            }
        }
    }
}

fn log_debug_raw_input(input: HRAWINPUT) {
    const HEADER: u32 = size_of::<RAWINPUTHEADER>() as u32;
    unsafe {
        let mut size = 0;
        if GetRawInputData(input, RID_INPUT, None, &mut size, HEADER) != 0 || size < HEADER {
            return;
        }
        let mut packet = vec![0u8; size as usize];
        let read = GetRawInputData(
            input,
            RID_INPUT,
            Some(packet.as_mut_ptr().cast()),
            &mut size,
            HEADER,
        );
        if read < HEADER || read as usize > packet.len() {
            return;
        }
        let header = packet.as_ptr().cast::<RAWINPUTHEADER>().read_unaligned();
        if header.dwType == RIM_TYPEKEYBOARD.0
            && (read as usize) >= offset_of!(RAWINPUT, data) + size_of::<RAWKEYBOARD>()
        {
            let kb = packet
                .as_ptr()
                .add(offset_of!(RAWINPUT, data))
                .cast::<RAWKEYBOARD>()
                .read_unaligned();
            let line = format!(
                "[DEBUG-KEYS] KBD msg=0x{:04x} vk=0x{:02x} make=0x{:02x} flags=0x{:02x}",
                kb.Message, kb.VKey, kb.MakeCode, kb.Flags
            );
            println!("{line}");
            let _ = io::stdout().flush();
            log::info(&line);
            return;
        }
        if header.dwType != RIM_TYPEHID.0 || header.hDevice.is_invalid() {
            return;
        }
        let mut info = RID_DEVICE_INFO {
            cbSize: size_of::<RID_DEVICE_INFO>() as u32,
            ..Default::default()
        };
        let mut info_sz = info.cbSize;
        let (vid, pid, page, usage) = if GetRawInputDeviceInfoW(
            header.hDevice,
            RIDI_DEVICEINFO,
            Some((&raw mut info).cast()),
            &mut info_sz,
        ) != u32::MAX
        {
            let hid = info.Anonymous.hid;
            (hid.dwVendorId, hid.dwProductId, hid.usUsagePage, hid.usUsage)
        } else {
            (0, 0, 0, 0)
        };
        let Some(reports) = hid_reports(&mut packet[offset_of!(RAWINPUT, data)..read as usize])
        else {
            return;
        };
        let mut preparsed_buf = Vec::new();
        let mut length = 0u32;
        if GetRawInputDeviceInfoW(header.hDevice, RIDI_PREPARSEDDATA, None, &mut length) == 0
            && length > 0
        {
            preparsed_buf.resize(length as usize, 0u8);
            let res = GetRawInputDeviceInfoW(
                header.hDevice,
                RIDI_PREPARSEDDATA,
                Some(preparsed_buf.as_mut_ptr().cast()),
                &mut length,
            );
            if res == u32::MAX || res == 0 {
                preparsed_buf.clear();
            }
        }
        for report in reports {
            let hex: String = report
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ");
            let mut parsed_usages = Vec::new();
            if !preparsed_buf.is_empty() {
                let preparsed = PHIDP_PREPARSED_DATA(preparsed_buf.as_ptr() as isize);
                let cap = HidP_MaxUsageListLength(HidP_Input, page, preparsed);
                if cap > 0 {
                    let mut buf = vec![0u16; cap as usize];
                    let mut count = cap;
                    if HidP_GetUsages(
                        HidP_Input,
                        page,
                        0,
                        buf.as_mut_ptr(),
                        &mut count,
                        preparsed,
                        report,
                    ) == HIDP_STATUS_SUCCESS
                    {
                        parsed_usages.extend_from_slice(&buf[..count as usize]);
                    }
                }
            }
            let usages_hex: Vec<String> = parsed_usages
                .iter()
                .map(|u| format!("0x{u:04x}"))
                .collect();
            let line = format!(
                "[DEBUG-KEYS] HID vid=0x{vid:04x} pid=0x{pid:04x} page=0x{page:04x} usage=0x{usage:04x} usages=[{}] raw=[{hex}]",
                usages_hex.join(", ")
            );
            println!("{line}");
            let _ = io::stdout().flush();
            log::info(&line);
        }
    }
}

unsafe extern "system" fn debug_keys_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            log_debug_raw_input(HRAWINPUT(lp.0 as *mut _));
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_TIMER => {
            unsafe {
                let _ = KillTimer(hwnd, 1);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn run_debug_keys() -> Result<(), String> {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(debug_keys_proc),
            hInstance: GetModuleHandleW(None).map_err(|e| e.to_string())?.into(),
            lpszClassName: w!("BrightnessTrayDebugKeys"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(Error::from_win32().to_string());
        }
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class.lpszClassName,
            w!("Brightness Tray Key Debugger"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            class.hInstance,
            None,
        )
        .map_err(|e| e.to_string())?;
        let devices = [
            (0x0001u16, 0x0006u16), // Keyboard
            (0x000cu16, 0x0001u16), // Consumer Control
            (0x0001u16, 0x0080u16), // System Control
            (0xff00u16, 0x0001u16), // Vendor HID++ short
            (0xff00u16, 0x0002u16), // Vendor HID++ long
            (0xffc0u16, 0x0001u16), // Vendor HID
        ];
        for (page, usage) in devices {
            let dev = RAWINPUTDEVICE {
                usUsagePage: page,
                usUsage: usage,
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            };
            if let Err(e) =
                RegisterRawInputDevices(&[dev], size_of::<RAWINPUTDEVICE>() as u32)
            {
                let msg = format!("[DEBUG-KEYS] Failed to register page=0x{page:04x} usage=0x{usage:04x}: {e}");
                println!("{msg}");
                log::warn(&msg);
            }
        }
        let banner = "[DEBUG-KEYS] Listening for 15 seconds — press Fn+F1 and Fn+F2 now...";
        println!("{banner}");
        let _ = io::stdout().flush();
        log::info(banner);
        SetTimer(hwnd, 1, 15_000, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = DestroyWindow(hwnd);
        let done = "[DEBUG-KEYS] Finished listening (15s).";
        println!("{done}");
        log::info(done);
        Ok(())
    }
}

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_WHEEL: u32 = WM_APP + 2;
const WM_APP_SET_ALL: u32 = WM_APP + 3;
const WM_APP_SET_ONE: u32 = WM_APP + 4;
const WM_APP_MONITORS_UPDATED: u32 = WM_APP + 5;
const WM_APP_SETTINGS_SAVED: u32 = WM_APP + 6;
const WM_APP_OPEN_CONFIG: u32 = WM_APP + 7;
const TIMER_SCHEDULE: usize = 1;
const TIMER_REENUM: usize = 2;
const TIMER_TRAY_RETRY: usize = 3;

struct App {
    hwnd: HWND,
    taskbar_created: u32,
    config: Config,
    hotkeys: HotkeyManager,
    _wheel_hook: Option<TrayWheelHook>,
    wheel_remainder: i32,
    popup: PopupWindow,
    settings: settings::SettingsWindow,
    tray: TrayIcon,
    worker: MonitorWorker,
    schedule_state: ScheduleState,
    initial_schedule_applied: bool,
    reapply_schedule_after_refresh: bool,
    refresh_pending: bool,
}

fn schedule_targets(
    config: &config::ScheduleConfig,
    monitors: &[MonitorInfo],
    now: u16,
) -> Vec<(usize, u8)> {
    monitors
        .iter()
        .filter_map(|m| {
            let target = schedule::evaluate_for_monitor(config, m.id, &m.name, now)?;
            (target != m.brightness).then_some((m.id, target))
        })
        .collect()
}

impl App {
    fn new(hwnd: HWND) -> Result<Self, String> {
        let path = config::config_path();
        let create_error = config::ensure_default_config_exists(&path).err();
        let (config, load_error) = config::load_config_or_fallback(&path, None);
        let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        if taskbar_created == 0 {
            return Err(Error::from_win32().to_string());
        }
        let tray = TrayIcon::new(hwnd, WM_APP_TRAY)?;
        let popup =
            PopupWindow::new(hwnd, WM_APP_SET_ALL, WM_APP_SET_ONE).map_err(|e| e.to_string())?;
        let mut app = Self {
            hwnd,
            taskbar_created,
            hotkeys: HotkeyManager::default(),
            _wheel_hook: TrayWheelHook::install(&tray, WM_APP_WHEEL),
            wheel_remainder: 0,
            popup,
            settings: settings::SettingsWindow::default(),
            tray,
            worker: MonitorWorker::spawn(
                config.debounce_ms,
                hwnd.0 as isize,
                WM_APP_MONITORS_UPDATED,
            ),
            config,
            schedule_state: ScheduleState::default(),
            initial_schedule_applied: false,
            reapply_schedule_after_refresh: false,
            refresh_pending: false,
        };
        if let Some(error) = create_error.or(load_error) {
            app.error(&error);
        }
        app.register_hotkeys();
        if app.config.hotkeys.media_brightness_keys {
            configure_input(hwnd, true);
        }
        if unsafe { SetTimer(hwnd, TIMER_SCHEDULE, 60_000, None) } == 0 {
            return Err("Failed to start schedule timer".into());
        }
        if !app.tray.is_added() {
            unsafe {
                let _ = SetTimer(hwnd, TIMER_TRAY_RETRY, 5_000, None);
            }
        }
        Ok(app)
    }

    fn error(&self, message: &str) {
        log::error(message);
        self.tray.show_balloon(TITLE, message, true);
    }

    fn register_hotkeys(&mut self) {
        self.hotkeys.unregister_all(self.hwnd);
        let (manager, errors) = HotkeyManager::register_all(self.hwnd, &self.config.hotkeys);
        self.hotkeys = manager;
        log::info(&format!(
            "Registered {} hotkeys",
            self.hotkeys.registered_count()
        ));
        for e in errors {
            self.error(&e);
        }
    }

    fn reload_config(&mut self, settings_saved: bool) {
        let (next, error) =
            config::load_config_or_fallback(&config::config_path(), Some(&self.config));
        if let Some(e) = error {
            self.error(&e);
            return;
        }
        let media_changed =
            next.hotkeys.media_brightness_keys != self.config.hotkeys.media_brightness_keys;
        self.config = next;
        self.register_hotkeys();
        if media_changed || (settings_saved && self.config.hotkeys.media_brightness_keys) {
            configure_input(self.hwnd, self.config.hotkeys.media_brightness_keys);
        }
        self.worker.set_debounce_ms(self.config.debounce_ms);
        self.apply_schedule_if_active(true);
        if settings_saved {
            log::info("Settings saved and applied");
            self.tray.show_balloon(TITLE, "Настройки сохранены", false);
        } else {
            log::info("Configuration reloaded");
            self.tray
                .show_balloon(TITLE, "Конфигурация перезагружена", false);
        }
    }

    fn open_config(&self) -> Result<(), String> {
        let path = config::config_path();
        config::ensure_default_config_exists(&path)?;
        let result = unsafe {
            ShellExecuteW(
                self.hwnd,
                w!("open"),
                &HSTRING::from(path.as_path()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if result.0 as isize <= 32 {
            Err(format!(
                "Не удалось открыть {} (код {})",
                path.display(),
                result.0 as isize
            ))
        } else {
            Ok(())
        }
    }

    fn apply_schedule_if_active(&mut self, force_clear_pause: bool) {
        if force_clear_pause {
            self.schedule_state.clear_pause();
        }
        let cfg = &self.config.schedule;
        if !cfg.enabled {
            return;
        }
        let now = log::local_minutes_of_day();
        if self.schedule_state.is_paused(cfg, now) {
            return;
        }
        let targets = schedule_targets(cfg, &self.worker.snapshot(), now);
        if !targets.is_empty() {
            log::info(&format!(
                "Applying schedule for {} to {} monitor(s)",
                schedule::format_hhmm(now),
                targets.len()
            ));
            self.worker.set_targets(targets);
            self.popup.sync(&self.worker.snapshot());
        }
    }

    fn update_tooltip(&self, monitors: &[MonitorInfo]) {
        let mut tip = TITLE.to_owned();
        for m in monitors {
            tip.push_str(&format!("\n{}: {}%", m.name, m.brightness));
        }
        self.tray.update_tooltip(&tip);
    }

    fn monitors_updated(&mut self, refreshed: bool) {
        let monitors = self.worker.snapshot();
        self.popup.sync(&monitors);
        self.update_tooltip(&monitors);
        if refreshed
            && (!self.initial_schedule_applied
                || (self.reapply_schedule_after_refresh && !self.refresh_pending))
        {
            self.initial_schedule_applied = true;
            if !self.refresh_pending {
                self.reapply_schedule_after_refresh = false;
            }
            self.apply_schedule_if_active(false);
        }
    }

    fn manual_change(&mut self) {
        self.schedule_state
            .on_manual_change(&self.config.schedule, log::local_minutes_of_day());
        self.popup.sync(&self.worker.snapshot());
    }

    fn adjust(&mut self, steps: i16) {
        self.worker
            .adjust_all(steps.saturating_mul(i16::from(self.config.step)));
        self.manual_change();
    }

    fn action(&mut self, action: HotkeyAction) {
        match action {
            HotkeyAction::BrightnessUp => self.adjust(1),
            HotkeyAction::BrightnessDown => self.adjust(-1),
            HotkeyAction::Preset(value) => {
                self.worker.set_all(value);
                self.manual_change();
            }
            HotkeyAction::ToggleSchedule => {
                self.config.schedule.enabled = !self.config.schedule.enabled;
                self.apply_schedule_if_active(true);
            }
        }
    }

    fn command(&mut self, id: usize) {
        match id {
            tray::CMD_PRESET_0 => self.action(HotkeyAction::Preset(0)),
            tray::CMD_PRESET_25 => self.action(HotkeyAction::Preset(25)),
            tray::CMD_PRESET_50 => self.action(HotkeyAction::Preset(50)),
            tray::CMD_PRESET_75 => self.action(HotkeyAction::Preset(75)),
            tray::CMD_PRESET_100 => self.action(HotkeyAction::Preset(100)),
            tray::CMD_TOGGLE_SCHEDULE => self.action(HotkeyAction::ToggleSchedule),
            tray::CMD_TOGGLE_AUTOSTART => {
                let enabled = autostart::is_enabled().unwrap_or(false);
                if let Err(e) = autostart::set_enabled(!enabled) {
                    self.error(&e);
                }
            }
            tray::CMD_OPEN_SETTINGS => {
                if let Err(e) = self.settings.open(
                    self.hwnd,
                    WM_APP_SETTINGS_SAVED,
                    WM_APP_OPEN_CONFIG,
                    &self.config,
                    autostart::is_enabled().unwrap_or(false),
                ) {
                    self.error(&e);
                }
            }
            tray::CMD_OPEN_CONFIG => {
                if let Err(e) = self.open_config() {
                    self.error(&e);
                }
            }
            tray::CMD_RELOAD_CONFIG => self.reload_config(false),
            tray::CMD_EXIT => unsafe { PostQuitMessage(0) },
            _ => {}
        }
    }

    fn event(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_APP_TRAY if lp.0 as u32 == WM_LBUTTONUP => {
                self.popup
                    .toggle(&self.worker.snapshot(), self.tray.get_rect());
            }
            WM_APP_WHEEL => {
                self.wheel_remainder += i32::from(wp.0 as i16);
                let steps = self.wheel_remainder / WHEEL_DELTA as i32;
                self.wheel_remainder %= WHEEL_DELTA as i32;
                if steps != 0 {
                    self.adjust(steps as i16);
                }
            }
            WM_APP_SET_ALL if wp.0 <= 100 => self.action(HotkeyAction::Preset(wp.0 as u8)),
            WM_APP_SET_ONE if (0..=100).contains(&lp.0) => {
                self.worker.set_monitor(wp.0, lp.0 as u8);
                self.manual_change();
            }
            WM_APP_MONITORS_UPDATED => self.monitors_updated(wp.0 != 0),
            WM_APP_SETTINGS_SAVED => self.reload_config(true),
            WM_APP_OPEN_CONFIG => self.command(tray::CMD_OPEN_CONFIG),
            WM_SETTINGCHANGE | WM_THEMECHANGED => {
                self.tray.refresh_theme();
                return None;
            }
            WM_COMMAND => self.command(wp.0 & 0xffff),
            WM_HOTKEY => {
                if let Some(action) = self.hotkeys.action_for_id(wp.0 as i32) {
                    self.action(action);
                }
            }
            WM_INPUT if self.config.hotkeys.media_brightness_keys => {
                read_raw_input(HRAWINPUT(lp.0 as *mut _), |direction| {
                    let delta = i16::from(direction) * i16::from(self.config.step);
                    log::info(&format!("Raw Input brightness key: {delta:+}"));
                    self.adjust(i16::from(direction));
                });
                return None; // DefWindowProc must clean up foreground raw input.
            }
            WM_TIMER if wp.0 == TIMER_SCHEDULE => self.apply_schedule_if_active(false),
            WM_TIMER if wp.0 == TIMER_REENUM => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_REENUM);
                }
                self.refresh_pending = false;
                self.worker.refresh(None);
            }
            WM_TIMER if wp.0 == TIMER_TRAY_RETRY => {
                if self.tray.is_added() || self.tray.re_add().is_ok() {
                    unsafe {
                        let _ = KillTimer(self.hwnd, TIMER_TRAY_RETRY);
                    }
                    self.update_tooltip(&self.worker.snapshot());
                    log::info("Tray icon added after retry");
                }
            }
            WM_DISPLAYCHANGE | WM_POWERBROADCAST
                if msg == WM_DISPLAYCHANGE
                    || matches!(wp.0 as u32, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) =>
            {
                log::info(if msg == WM_DISPLAYCHANGE {
                    "Display topology changed"
                } else {
                    "Resumed from sleep"
                });
                self.reapply_schedule_after_refresh = true;
                self.refresh_pending =
                    unsafe { SetTimer(self.hwnd, TIMER_REENUM, 1500, None) } != 0;
                if !self.refresh_pending {
                    self.worker.refresh(None);
                }
                return Some(LRESULT(1));
            }
            id if id == self.taskbar_created => {
                if let Err(e) = self.tray.re_add() {
                    log::warn(&e);
                } else {
                    unsafe {
                        let _ = KillTimer(self.hwnd, TIMER_TRAY_RETRY);
                    }
                    self.update_tooltip(&self.worker.snapshot());
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.hotkeys.unregister_all(self.hwnd);
        if self.config.hotkeys.media_brightness_keys {
            configure_input(self.hwnd, false);
        }
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_SCHEDULE);
            let _ = KillTimer(self.hwnd, TIMER_REENUM);
            let _ = KillTimer(self.hwnd, TIMER_TRAY_RETRY);
        }
    }
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

unsafe extern "system" fn owner_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CLOSE {
        unsafe {
            PostQuitMessage(0);
        }
        return LRESULT(0);
    }
    // TrackPopupMenuEx runs a nested message loop, including WM_COMMAND.
    // Release the application borrow before entering the menu.
    if msg == WM_APP_TRAY && lp.0 as u32 == WM_RBUTTONUP {
        let enabled =
            APP.with(|app| Some(app.try_borrow().ok()?.as_ref()?.config.schedule.enabled));
        if let Some(enabled) = enabled
            && let Err(e) =
                tray::show_context_menu(hwnd, enabled, autostart::is_enabled().unwrap_or(false))
        {
            log::warn(&format!("Tray menu failed: {e}"));
        }
        return LRESULT(0);
    }
    APP.with(|app| app.try_borrow_mut().ok()?.as_mut()?.event(msg, wp, lp))
        .unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

fn message_loop(hwnd: HWND) -> Result<(), String> {
    let app = App::new(hwnd)?;
    APP.with(|slot| slot.replace(Some(app)));
    let mut msg = MSG::default();
    let result = loop {
        match unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 {
            -1 => break Err(Error::from_win32().to_string()),
            0 => break Ok(()),
            _ => {}
        }
        // IsDialogMessageW may dispatch window messages synchronously.
        let settings = APP.with(|slot| slot.borrow().as_ref()?.settings.hwnd());
        if let Some(dialog) = settings
            && unsafe { IsDialogMessageW(dialog, &msg) }.as_bool()
        {
            continue;
        }
        if msg.message == WM_KEYDOWN
            && APP.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|app| app.popup.handle_key(&msg))
            })
        {
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    };
    drop(APP.with(RefCell::take));
    result
}

fn owner_window() -> windows::core::Result<HWND> {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(owner_proc),
            hInstance: GetModuleHandleW(None)?.into(),
            lpszClassName: w!("BrightnessTrayOwner"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(Error::from_win32());
        }
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class.lpszClassName,
            w!("Brightness Tray"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            class.hInstance,
            None,
        )
    }
}

fn run_gui() -> Result<(), String> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mutex = CreateMutexW(None, false, w!("Local\\BrightnessTraySingleInstanceMutex"))
            .map_err(|e| e.to_string())?;
        let already_running = GetLastError() == ERROR_ALREADY_EXISTS;
        let _mutex = Owned::new(mutex);
        if already_running {
            log::info("Another instance is already running; exiting");
            return Ok(());
        }
        let hwnd = owner_window().map_err(|e| e.to_string())?;
        let result = message_loop(hwnd);
        let _ = DestroyWindow(hwnd);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monitors::MonitorBackend;

    fn parse(args: &str) -> Result<CliAction, String> {
        parse_cli_args(args.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn cli_modes() {
        assert_eq!(parse(""), Ok(CliAction::RunGui));
        assert_eq!(parse("--list"), Ok(CliAction::List));
        assert_eq!(parse("--debug-keys"), Ok(CliAction::DebugKeys));
        assert_eq!(parse("-h"), Ok(CliAction::Help));
        assert_eq!(parse("--help"), Ok(CliAction::Help));
        assert_eq!(parse("--autostart on"), Ok(CliAction::Autostart(true)));
        assert_eq!(parse("--autostart off"), Ok(CliAction::Autostart(false)));
    }

    #[test]
    fn cli_set_endpoints_and_monitor_order() {
        assert_eq!(
            parse("--set 0"),
            Ok(CliAction::Set {
                brightness: 0,
                monitor: None
            })
        );
        for args in ["--set 100 --monitor 0", "--monitor 0 --set 100"] {
            assert_eq!(
                parse(args),
                Ok(CliAction::Set {
                    brightness: 100,
                    monitor: Some(0)
                })
            );
        }
        assert_eq!(
            parse("--monitor 2 --set 75"),
            Ok(CliAction::Set {
                brightness: 75,
                monitor: Some(2)
            })
        );
    }

    #[test]
    fn cli_rejects_bad_values_extra_args_and_missing_operands() {
        for args in [
            "--set",
            "--set 101",
            "--set -1",
            "--set x",
            "--set 1.5",
            "--set 25 --monitor -1",
            "--monitor 1",
            "--list --monitor 0",
            "--list --set 10",
            "--set 25 --set 25",
            "--autostart",
            "--autostart yes",
            "--unknown",
            "--help junk",
        ] {
            assert!(parse(args).is_err(), "{args}");
        }
    }

    #[test]
    fn consumer_control_classifies_only_unambiguous_keys() {
        assert_eq!(classify_consumer_usages(&[0x6f, 0xe9]), Some(1));
        assert_eq!(classify_consumer_usages(&[0x70]), Some(-1));
        assert_eq!(classify_consumer_usages(&[0x6f, 0x70]), None);
        assert_eq!(classify_consumer_usages(&[0xe9, 0xea]), None);
        assert_eq!(classify_consumer_usages(&[]), None);
    }

    #[test]
    fn logitech_hidpp_classifies_diverted_brightness_keys() {
        let mut down = [0u8; 20];
        down[..6].copy_from_slice(&[0x11, 0x01, 0x09, 0x00, 0x00, 0xc7]);
        assert_eq!(classify_logitech_hidpp_report(&down), Some(-1));

        let mut up = [0u8; 20];
        up[..6].copy_from_slice(&[0x11, 0x01, 0x09, 0x00, 0x00, 0xc8]);
        assert_eq!(classify_logitech_hidpp_report(&up), Some(1));

        let mut release = [0u8; 20];
        release[..4].copy_from_slice(&[0x11, 0x01, 0x09, 0x00]);
        assert_eq!(classify_logitech_hidpp_report(&release), None);

        let mut proximity = [0u8; 20];
        proximity[..7].copy_from_slice(&[0x11, 0x02, 0x09, 0x20, 0x00, 0x50, 0x01]);
        assert_eq!(classify_logitech_hidpp_report(&proximity), None);

        let short_down = [0x10, 0x01, 0x09, 0x00, 0x00, 0xc7, 0x00];
        assert_eq!(classify_logitech_hidpp_report(&short_down), Some(-1));

        let mut both = [0u8; 20];
        both[..8].copy_from_slice(&[0x11, 0x01, 0x09, 0x00, 0x00, 0xc7, 0x00, 0xc8]);
        assert_eq!(classify_logitech_hidpp_report(&both), None);

        assert_eq!(classify_logitech_hidpp_report(&[0x11, 0x01, 0x09, 0x00, 0x00, 0xc7]), None);
    }

    #[test]
    fn hid_report_boundaries_exclude_padding_and_reject_truncation() {
        let mut bytes = [2, 0, 0, 0, 2, 0, 0, 0, 7, 8, 9, 10, 0, 0];
        let reports: Vec<_> = hid_reports(&mut bytes)
            .unwrap()
            .map(|s| s.to_vec())
            .collect();
        assert_eq!(reports, [[7, 8], [9, 10]]);
        assert!(hid_reports(&mut bytes[..11]).is_none());
        assert!(hid_reports(&mut bytes[..4]).is_none());
        bytes[0] = 0;
        assert!(hid_reports(&mut bytes).is_none());
        assert!(hid_reports(&mut [255; 16]).is_none());
    }

    #[test]
    fn schedule_skips_matches_and_uses_per_display_overrides() {
        let cfg = config::parse_config("[schedule.monitors.Dell]\n\"08:00\" = 55").unwrap();
        let monitors = ["LG", "Dell"].map(|name| MonitorInfo {
            id: usize::from(name == "Dell"),
            name: name.into(),
            backend: MonitorBackend::Ddc,
            brightness: 70,
        });
        assert_eq!(schedule_targets(&cfg.schedule, &monitors, 600), [(1, 55)]);
        assert!(schedule_targets(&cfg.schedule, &monitors[..1], 600).is_empty());
    }
}
