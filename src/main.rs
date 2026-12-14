#![windows_subsystem = "windows"]

mod autostart;
mod config;
mod hotkeys;
mod input;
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
use std::process::ExitCode;
use tray::{TrayIcon, TrayWheelHook};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::HRAWINPUT;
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
            return input::run_debug_keys();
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
            input::configure_brightness_keys(hwnd, true);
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
            input::configure_brightness_keys(self.hwnd, self.config.hotkeys.media_brightness_keys);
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
                input::read_brightness_input(HRAWINPUT(lp.0 as *mut _), |direction| {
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
            input::configure_brightness_keys(self.hwnd, false);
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
