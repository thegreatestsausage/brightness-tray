use crate::log;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{
    BOOL, E_FAIL, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE, HWND, LPARAM, RECT,
    RPC_E_CHANGED_MODE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    CoSetProxyBlanket, CoUninitialize, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WBEM_E_NOT_FOUND,
    WBEM_FLAG_CONNECT_USE_MAX_WAIT, WBEM_FLAG_ENSURE_LOCATABLE, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_FLAG_RETURN_WBEM_COMPLETE, WBEM_S_TIMEDOUT, WbemLocator,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::{BSTR, Error, PCWSTR, Result as WinResult, VARIANT, w};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorBackend {
    Ddc,
    Wmi,
}

impl MonitorBackend {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ddc => "DDC/CI",
            Self::Wmi => "WMI",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub id: usize,
    pub name: String,
    pub backend: MonitorBackend,
    pub brightness: u8,
}

fn raw_to_percent(raw: u32, min: u32, max: u32) -> u8 {
    if max <= min {
        return 0;
    }
    let span = u64::from(max - min);
    let offset = u64::from(raw.clamp(min, max) - min);
    ((offset * 100 + span / 2) / span) as u8
}

fn percent_to_raw(pct: u8, min: u32, max: u32) -> u32 {
    let span = u64::from(max.saturating_sub(min));
    min + ((u64::from(pct.min(100)) * span + 50) / 100) as u32
}

fn apply_delta(value: u8, delta: i16) -> u8 {
    i16::from(value).saturating_add(delta).clamp(0, 100) as u8
}

fn wide_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len]).trim().to_owned()
}

fn disambiguate_names<'a>(names: impl Iterator<Item = &'a mut String>) {
    let mut groups = HashMap::<String, Vec<&mut String>>::new();
    for name in names {
        groups.entry(name.clone()).or_default().push(name);
    }
    for group in groups.into_values().filter(|g| g.len() > 1) {
        for (index, name) in group.into_iter().enumerate() {
            name.push_str(&format!(" #{}", index + 1));
        }
    }
}

fn query_friendly_monitor_names() -> HashMap<String, String> {
    let mut names = HashMap::new();
    // Display topology may change between the size and data queries.
    for _ in 0..3 {
        let (mut path_count, mut mode_count) = (0, 0);
        let flags = QDC_ONLY_ACTIVE_PATHS;
        if unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) }
            != ERROR_SUCCESS
            || path_count == 0
            || mode_count == 0
        {
            break;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        let status = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if status != ERROR_SUCCESS {
            break;
        }
        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            // Both request packets are repr(C) with the header as their first field.
            if unsafe { DisplayConfigGetDeviceInfo(std::ptr::addr_of_mut!(source).cast()) } != 0
                || unsafe { DisplayConfigGetDeviceInfo(std::ptr::addr_of_mut!(target).cast()) } != 0
            {
                continue;
            }
            let name = wide_string(&target.monitorFriendlyDeviceName);
            if !name.is_empty() {
                names
                    .entry(wide_string(&source.viewGdiDeviceName))
                    .or_insert(name);
            }
        }
        break;
    }
    names
}

fn logical_monitors() -> Vec<HMONITOR> {
    unsafe extern "system" fn collect(mon: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // EnumDisplayMonitors invokes this callback synchronously on the calling thread.
        unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) }.push(mon);
        BOOL(1)
    }
    let mut result = Vec::new();
    let data = LPARAM(std::ptr::addr_of_mut!(result) as isize);
    if !unsafe { EnumDisplayMonitors(None, None, Some(collect), data) }.as_bool() {
        log::info("EnumDisplayMonitors failed");
    }
    result
}

fn device_name(mon: HMONITOR) -> String {
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(mon, std::ptr::addr_of_mut!(info).cast()) }.as_bool() {
        wide_string(&info.szDevice)
    } else {
        String::new()
    }
}

const VCP_BRIGHTNESS: u8 = 0x10;

struct PhysicalMonitor {
    handle: HANDLE,
    min: u32,
    max: u32,
    use_vcp: bool,
}

impl Drop for PhysicalMonitor {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyPhysicalMonitor(self.handle);
        }
    }
}

fn retry_ddc<T>(mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    attempt().or_else(|| {
        thread::sleep(Duration::from_millis(30));
        attempt()
    })
}

impl PhysicalMonitor {
    fn open(handle: HANDLE) -> Option<(Self, u8)> {
        let mut monitor = Self {
            handle,
            min: 0,
            max: 0,
            use_vcp: false,
        };
        let (min, cur, max, use_vcp) = retry_ddc(|| {
            let (mut min, mut cur, mut max) = (0, 0, 0);
            if unsafe { GetMonitorBrightness(handle, &mut min, &mut cur, &mut max) } != 0
                && max > min
            {
                return Some((min, cur, max, false));
            }
            if unsafe {
                GetVCPFeatureAndVCPFeatureReply(
                    handle,
                    VCP_BRIGHTNESS,
                    None,
                    &mut cur,
                    Some(&mut max),
                )
            } != 0
                && max > 0
            {
                return Some((0, cur, max, true));
            }
            None
        })?;
        monitor.min = min;
        monitor.max = max;
        monitor.use_vcp = use_vcp;
        Some((monitor, raw_to_percent(cur, min, max)))
    }

    fn set(&mut self, value: u8) -> Result<(), String> {
        let raw = percent_to_raw(value, self.min, self.max);
        self.use_vcp = retry_ddc(|| {
            if !self.use_vcp && unsafe { SetMonitorBrightness(self.handle, raw) } != 0 {
                return Some(false);
            }
            (unsafe { SetVCPFeature(self.handle, VCP_BRIGHTNESS, raw) } != 0).then_some(true)
        })
        .ok_or_else(|| format!("DDC/CI write failed: {}", Error::from_win32()))?;
        Ok(())
    }
}

fn enumerate_ddc(monitors: &mut Vec<Monitor>) {
    let names = query_friendly_monitor_names();
    for logical in logical_monitors() {
        let mut count = 0;
        if unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(logical, &mut count) }.is_err()
            || count == 0
        {
            continue;
        }
        let mut physical = vec![PHYSICAL_MONITOR::default(); count as usize];
        if unsafe { GetPhysicalMonitorsFromHMONITOR(logical, &mut physical) }.is_err() {
            continue;
        }
        let friendly = names.get(&device_name(logical));
        for item in physical {
            let Some((device, brightness)) = PhysicalMonitor::open(item.hPhysicalMonitor) else {
                continue;
            };
            let id = monitors.len();
            let mut name = friendly.cloned().unwrap_or_else(|| {
                // PHYSICAL_MONITOR is packed. Copy before borrowing the UTF-16 array.
                let description = item.szPhysicalMonitorDescription;
                wide_string(&description)
            });
            if name.is_empty() {
                name = format!("Display {}", id + 1);
            }
            monitors.push(Monitor {
                info: MonitorInfo {
                    id,
                    name,
                    backend: MonitorBackend::Ddc,
                    brightness,
                },
                control: Control::Ddc(device),
            });
        }
    }
}

// Keep COM initialization and every interface on the thread that enumerated the monitors.
struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct WmiSession {
    services: IWbemServices,
    // Rust drops fields in declaration order. Release services before uninitializing COM.
    _apartment: Option<ComApartment>,
}

impl WmiSession {
    fn connect_in_apartment() -> WinResult<IWbemServices> {
        // Win32_System_Rpc defines these two constants, but no RPC calls are needed here.
        const RPC_C_AUTHN_WINNT: u32 = 10;
        const RPC_C_AUTHZ_NONE: u32 = 0;
        unsafe {
            let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
            let empty = BSTR::new();
            let services = locator.ConnectServer(
                &BSTR::from(r"ROOT\WMI"),
                &empty,
                &empty,
                &empty,
                WBEM_FLAG_CONNECT_USE_MAX_WAIT.0,
                &empty,
                None,
            )?;
            CoSetProxyBlanket(
                &services,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )?;
            Ok(services)
        }
    }

    fn connect() -> Result<Self, String> {
        let apartment = unsafe {
            let status = CoInitializeEx(None, COINIT_MULTITHREADED);
            if status == RPC_E_CHANGED_MODE {
                None
            } else {
                status.ok().map_err(|e| e.to_string())?;
                Some(ComApartment)
            }
        };
        // Convert any COM Error (which can hold a live IErrorInfo ComPtr) to String
        // before `apartment` drops and calls CoUninitialize().
        let services = Self::connect_in_apartment().map_err(|e| e.to_string())?;
        Ok(Self {
            services,
            _apartment: apartment,
        })
    }

    fn query(&self, query: &str) -> WinResult<Vec<IWbemClassObject>> {
        let enumerator = unsafe {
            self.services.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(query),
                WBEM_FLAG_RETURN_IMMEDIATELY | WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_ENSURE_LOCATABLE,
                None,
            )?
        };
        let mut objects = Vec::new();
        loop {
            let mut rows = [None];
            let mut returned = 0;
            let status = unsafe { enumerator.Next(3000, &mut rows, &mut returned) };
            status.ok()?;
            if status.0 == WBEM_S_TIMEDOUT.0 {
                return Err(Error::new(E_FAIL, "WMI monitor query timed out"));
            }
            if returned == 0 {
                break;
            }
            objects.push(rows[0].take().ok_or_else(|| Error::from(E_FAIL))?);
        }
        Ok(objects)
    }

    fn set(&self, path: &BSTR, brightness: u8) -> WinResult<()> {
        let mut class = None;
        let mut signature = None;
        let mut output = None;
        unsafe {
            self.services.GetObject(
                &BSTR::from("WmiMonitorBrightnessMethods"),
                WBEM_FLAG_RETURN_WBEM_COMPLETE,
                None,
                Some(&mut class),
                None,
            )?;
            let class = class.ok_or_else(|| Error::from(E_FAIL))?;
            class.GetMethod(
                w!("WmiSetBrightness"),
                0,
                &mut signature,
                std::ptr::null_mut(),
            )?;
            let input = signature
                .ok_or_else(|| Error::from(E_FAIL))?
                .SpawnInstance(0)?;
            // WMI uses VT_I4 for CIM_UINT32 and VT_UI1 for CIM_UINT8.
            input.Put(w!("Timeout"), 0, &VARIANT::from(1i32), 0)?;
            input.Put(w!("Brightness"), 0, &VARIANT::from(brightness), 0)?;
            self.services.ExecMethod(
                path,
                &BSTR::from("WmiSetBrightness"),
                WBEM_FLAG_RETURN_WBEM_COMPLETE,
                None,
                &input,
                Some(&mut output),
                None,
            )?;
        }
        if let Some(output) = output {
            let code = match property(&output, w!("ReturnValue")) {
                Ok(value) => u32::try_from(&value)?,
                Err(e) if e.code().0 == WBEM_E_NOT_FOUND.0 => return Ok(()),
                Err(e) => return Err(e),
            };
            if code != 0 {
                return Err(Error::new(
                    E_FAIL,
                    format!("WmiSetBrightness returned {code}"),
                ));
            }
        }
        Ok(())
    }
}

fn property(object: &IWbemClassObject, name: PCWSTR) -> WinResult<VARIANT> {
    let mut value = VARIANT::default();
    unsafe { object.Get(name, 0, &mut value, None, None)? };
    Ok(value)
}

fn enumerate_wmi_in_session(
    session: &Rc<WmiSession>,
    monitors: &mut Vec<Monitor>,
) -> WinResult<()> {
    let panels = session.query(
        "SELECT InstanceName, CurrentBrightness FROM WmiMonitorBrightness WHERE Active = TRUE",
    )?;
    if panels.is_empty() {
        log::info("No active WMI brightness instances");
        return Ok(());
    }

    // Match locally so driver-supplied instance names never need WQL escaping.
    // Cache provider-supplied paths only until the next display refresh.
    let mut paths = HashMap::new();
    for method in session.query("SELECT * FROM WmiMonitorBrightnessMethods")? {
        let instance = BSTR::try_from(&property(&method, w!("InstanceName"))?)?;
        let path = BSTR::try_from(&property(&method, w!("__PATH"))?)?;
        if !path.is_empty() {
            paths.insert(instance.to_string().to_ascii_lowercase(), path);
        }
    }
    for panel in panels {
        let instance = BSTR::try_from(&property(&panel, w!("InstanceName"))?)?;
        let Some(path) = paths.remove(&instance.to_string().to_ascii_lowercase()) else {
            log::info("No matching WMI brightness method for active display");
            continue;
        };
        let brightness = u32::try_from(&property(&panel, w!("CurrentBrightness"))?)?.min(100) as u8;
        monitors.push(Monitor {
            info: MonitorInfo {
                id: monitors.len(),
                name: "Internal display".to_owned(),
                backend: MonitorBackend::Wmi,
                brightness,
            },
            control: Control::Wmi(Rc::clone(session), path),
        });
    }
    Ok(())
}

fn enumerate_wmi(monitors: &mut Vec<Monitor>) -> Result<(), String> {
    let session = Rc::new(WmiSession::connect()?);
    // Format and drop any COM Error while `session` still keeps the COM apartment alive.
    enumerate_wmi_in_session(&session, monitors).map_err(|e| e.to_string())
}

enum Control {
    Ddc(PhysicalMonitor),
    Wmi(Rc<WmiSession>, BSTR),
}

struct Monitor {
    info: MonitorInfo,
    control: Control,
}

impl Monitor {
    fn set(&mut self, value: u8) -> Result<(), String> {
        let value = value.min(100);
        match &mut self.control {
            Control::Ddc(device) => device.set(value),
            Control::Wmi(session, path) => session.set(path, value).map_err(|e| e.to_string()),
        }
        .map_err(|e| format!("{}: {e}", self.info.name))?;
        self.info.brightness = value;
        Ok(())
    }
}

fn enumerate() -> Vec<Monitor> {
    let mut monitors = Vec::new();
    enumerate_ddc(&mut monitors);
    if let Err(e) = enumerate_wmi(&mut monitors) {
        log::info(&format!("WMI brightness unavailable: {e}"));
    }
    disambiguate_names(monitors.iter_mut().map(|m| &mut m.info.name));
    monitors
}

pub fn list_monitors_sync() -> Vec<MonitorInfo> {
    enumerate().into_iter().map(|m| m.info).collect()
}

pub fn set_brightness_sync(
    brightness: u8,
    monitor_index: Option<usize>,
) -> Result<Vec<MonitorInfo>, String> {
    let mut monitors = enumerate();
    if monitors.is_empty() {
        return Err("No monitors with brightness control found".to_owned());
    }
    if let Some(index) = monitor_index {
        let count = monitors.len();
        let monitor = monitors.get_mut(index).ok_or_else(|| {
            format!(
                "Monitor index {index} out of range (expected 0..{})",
                count - 1
            )
        })?;
        monitor.set(brightness)?;
    } else {
        let mut errors = Vec::new();
        for monitor in &mut monitors {
            if let Err(error) = monitor.set(brightness) {
                errors.push(error);
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
    }
    Ok(monitors.into_iter().map(|m| m.info).collect())
}

type Snapshot = Arc<Mutex<Vec<MonitorInfo>>>;
type Targets = Vec<(usize, u8)>;

enum Command {
    SetAll(u8),
    SetTargets(Targets),
    Refresh(Option<Targets>),
    Debounce(u64),
    Shutdown,
}

impl Command {
    fn for_each_target(&self, count: usize, mut apply: impl FnMut(usize, u8)) {
        match self {
            Self::SetAll(value) => {
                for id in 0..count {
                    apply(id, (*value).min(100));
                }
            }
            Self::SetTargets(targets) => {
                for &(id, value) in targets {
                    if id < count {
                        apply(id, value.min(100));
                    }
                }
            }
            _ => {}
        }
    }

    fn preview(&self, snapshot: &mut [MonitorInfo]) {
        self.for_each_target(snapshot.len(), |id, value| snapshot[id].brightness = value);
    }

    fn merge(&self, count: usize, pending: &mut HashMap<usize, u8>) {
        self.for_each_target(count, |id, value| {
            pending.insert(id, value);
        });
    }
}

pub struct MonitorWorker {
    snapshot: Snapshot,
    tx: mpsc::Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl MonitorWorker {
    pub fn spawn(debounce_ms: u64, notify_hwnd: isize, updated_msg: u32) -> Self {
        let snapshot = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&snapshot);
        let (tx, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("brightness-worker".to_owned())
            .spawn(move || worker_loop(rx, shared, debounce_ms, notify_hwnd, updated_msg))
            .expect("could not start brightness worker");
        Self {
            snapshot,
            tx,
            thread: Some(thread),
        }
    }

    pub fn snapshot(&self) -> Vec<MonitorInfo> {
        self.snapshot.lock().unwrap().clone()
    }

    fn enqueue(&self, command: Command) {
        let mut snapshot = self.snapshot.lock().unwrap();
        command.preview(&mut snapshot);
        let _ = self.tx.send(command);
    }

    pub fn set_monitor(&self, id: usize, brightness: u8) {
        self.set_targets(vec![(id, brightness)]);
    }

    pub fn set_all(&self, brightness: u8) {
        self.enqueue(Command::SetAll(brightness));
    }

    pub fn adjust_all(&self, delta: i16) -> Option<u8> {
        let mut snapshot = self.snapshot.lock().unwrap();
        if snapshot.is_empty() {
            return None;
        }
        let mut total = 0usize;
        let mut targets = Vec::with_capacity(snapshot.len());
        for monitor in snapshot.iter_mut() {
            monitor.brightness = apply_delta(monitor.brightness, delta);
            total += usize::from(monitor.brightness);
            targets.push((monitor.id, monitor.brightness));
        }
        let _ = self.tx.send(Command::SetTargets(targets));
        Some(((total + snapshot.len() / 2) / snapshot.len()) as u8)
    }

    pub fn set_targets(&self, targets: Vec<(usize, u8)>) {
        self.enqueue(Command::SetTargets(targets));
    }

    pub fn refresh(&self, apply_after: Option<Vec<(usize, u8)>>) {
        let _ = self.tx.send(Command::Refresh(apply_after));
    }

    pub fn set_debounce_ms(&self, ms: u64) {
        let _ = self.tx.send(Command::Debounce(ms));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(Command::Shutdown);
    }
}

impl Drop for MonitorWorker {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn flush(monitors: &mut [Monitor], pending: &mut HashMap<usize, u8>) {
    for (id, value) in pending.drain() {
        if let Some(monitor) = monitors.get_mut(id)
            && let Err(error) = monitor.set(value)
        {
            log::warn(&error);
        }
    }
}

fn worker_loop(
    rx: mpsc::Receiver<Command>,
    snapshot: Snapshot,
    debounce_ms: u64,
    notify_hwnd: isize,
    updated_msg: u32,
) {
    let mut monitors = enumerate();
    let mut pending = HashMap::new();
    let mut debounce = Duration::from_millis(debounce_ms);
    let mut last_edit = Instant::now();
    let mut queued = VecDeque::new();

    let publish = |monitors: &[Monitor], queued: &mut VecDeque<Command>, refreshed: bool| {
        let mut infos: Vec<_> = monitors.iter().map(|m| m.info.clone()).collect();
        {
            // A slow write/refresh may have overlapped newer slider edits. Reapply those
            // previews while the UI cannot enqueue another edit, then process them in order.
            let mut view = snapshot.lock().unwrap();
            queued.extend(rx.try_iter());
            for command in queued.iter() {
                command.preview(&mut infos);
            }
            *view = infos;
        }
        if notify_hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(notify_hwnd as *mut _),
                    updated_msg,
                    WPARAM(usize::from(refreshed)),
                    LPARAM(0),
                );
            }
        }
    };
    publish(&monitors, &mut queued, true);
    loop {
        let command = if let Some(command) = queued.pop_front() {
            command
        } else if pending.is_empty() {
            let Ok(command) = rx.recv() else { break };
            command
        } else {
            let remaining = debounce.saturating_sub(last_edit.elapsed());
            match rx.recv_timeout(remaining) {
                Ok(command) => command,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    flush(&mut monitors, &mut pending);
                    publish(&monitors, &mut queued, false);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        match command {
            Command::SetAll(_) | Command::SetTargets(_) => {
                command.merge(monitors.len(), &mut pending);
                last_edit = Instant::now();
            }
            Command::Debounce(ms) => debounce = Duration::from_millis(ms),
            Command::Refresh(apply_after) => {
                // IDs are enumeration-local. Finish old edits against the old handles.
                flush(&mut monitors, &mut pending);
                monitors.clear();
                monitors = enumerate();
                if let Some(targets) = apply_after {
                    Command::SetTargets(targets).merge(monitors.len(), &mut pending);
                    flush(&mut monitors, &mut pending);
                }
                publish(&monitors, &mut queued, true);
            }
            Command::Shutdown => break,
        }
    }
    if !pending.is_empty() {
        flush(&mut monitors, &mut pending);
        publish(&monitors, &mut queued, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_range_round_trips() {
        for pct in 0..=100 {
            assert_eq!(percent_to_raw(pct, 0, 100), u32::from(pct));
            assert_eq!(raw_to_percent(u32::from(pct), 0, 100), pct);
            assert_eq!(
                raw_to_percent(percent_to_raw(pct, 0, u32::MAX), 0, u32::MAX),
                pct
            );
        }
    }

    #[test]
    fn nonzero_minimum_and_rounding() {
        assert_eq!(raw_to_percent(10, 10, 90), 0);
        assert_eq!(raw_to_percent(20, 10, 90), 13);
        assert_eq!(raw_to_percent(50, 10, 90), 50);
        assert_eq!(raw_to_percent(90, 10, 90), 100);
        assert_eq!(percent_to_raw(0, 10, 90), 10);
        assert_eq!(percent_to_raw(13, 10, 90), 20);
        assert_eq!(percent_to_raw(50, 10, 90), 50);
        assert_eq!(percent_to_raw(100, 10, 90), 90);
    }

    #[test]
    fn invalid_ranges_and_out_of_bounds_values_are_safe() {
        assert_eq!(raw_to_percent(25, 25, 25), 0);
        assert_eq!(percent_to_raw(90, 25, 25), 25);
        assert_eq!(raw_to_percent(25, 90, 10), 0);
        assert_eq!(percent_to_raw(90, 90, 10), 90);
        assert_eq!(raw_to_percent(0, 10, 90), 0);
        assert_eq!(raw_to_percent(150, 10, 90), 100);
        assert_eq!(percent_to_raw(255, 10, 90), 90);
    }

    #[test]
    fn only_duplicates_are_numbered_in_enumeration_order() {
        let mut names = ["DELL", "LG", "DELL", "LG", "Internal display"].map(str::to_owned);
        disambiguate_names(names.iter_mut());
        assert_eq!(
            names,
            ["DELL #1", "LG #1", "DELL #2", "LG #2", "Internal display"]
        );
    }

    #[test]
    fn deltas_saturate_at_both_ends() {
        assert_eq!(apply_delta(20, 5), 25);
        assert_eq!(apply_delta(20, -5), 15);
        assert_eq!(apply_delta(2, -5), 0);
        assert_eq!(apply_delta(99, 5), 100);
        assert_eq!(apply_delta(50, i16::MIN), 0);
        assert_eq!(apply_delta(50, i16::MAX), 100);
    }

    #[test]
    fn debounce_retains_only_the_latest_target_for_each_display() {
        let mut pending = HashMap::new();
        Command::SetTargets(vec![(0, 10), (1, 25)]).merge(3, &mut pending);
        Command::SetAll(70).merge(3, &mut pending);
        Command::SetTargets(vec![(0, 45), (0, 30), (2, 255), (3, 10)]).merge(3, &mut pending);
        assert_eq!(pending, HashMap::from([(0, 30), (1, 70), (2, 100)]));
    }

    #[test]
    fn preview_uses_latest_value_per_monitor_and_ignores_missing_ids() {
        let mut view = [0, 1].map(|id| MonitorInfo {
            id,
            name: format!("Display {id}"),
            backend: MonitorBackend::Ddc,
            brightness: 10,
        });
        Command::SetAll(70).preview(&mut view);
        Command::SetTargets(vec![(0, 85), (8, 20), (0, 120)]).preview(&mut view);
        assert_eq!(view.map(|info| info.brightness), [100, 70]);
    }
}
