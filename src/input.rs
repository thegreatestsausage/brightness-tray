//! Raw Input HID handling for hardware brightness keys (Consumer Control & Logitech HID++ 2.0)
//! plus the `--debug-keys` diagnostic listener.

use crate::log;
use std::io::{self, Write};
use std::mem::offset_of;
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDP_STATUS_SUCCESS, HidP_GetUsages, HidP_Input, HidP_MaxUsageListLength, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, w};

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
// Byte 3: 0x00 (event 0 = divertedButtonsEvent, sw_id 0 = unsolicited device notification)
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

fn register_brightness_devices(hwnd: HWND, enabled: bool) -> Result<(), String> {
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
    unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) }.map_err(|e| {
        format!("Raw Input brightness keys registration failed (enabled={enabled}): {e}")
    })
}

pub fn configure_brightness_keys(hwnd: HWND, enabled: bool) {
    match register_brightness_devices(hwnd, enabled) {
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

unsafe fn read_raw_packet(input: HRAWINPUT) -> Option<(RAWINPUTHEADER, Vec<u8>, usize)> {
    const HEADER: u32 = size_of::<RAWINPUTHEADER>() as u32;
    let mut size = 0;
    if unsafe { GetRawInputData(input, RID_INPUT, None, &mut size, HEADER) } != 0 || size < HEADER {
        return None;
    }
    let mut packet = vec![0u8; size as usize];
    let read = unsafe {
        GetRawInputData(
            input,
            RID_INPUT,
            Some(packet.as_mut_ptr().cast()),
            &mut size,
            HEADER,
        )
    };
    if read < HEADER || read as usize > packet.len() {
        return None;
    }
    let header = unsafe { packet.as_ptr().cast::<RAWINPUTHEADER>().read_unaligned() };
    Some((header, packet, read as usize))
}

unsafe fn hid_device_info(device: HANDLE) -> Option<RID_DEVICE_INFO_HID> {
    let mut info = RID_DEVICE_INFO {
        cbSize: size_of::<RID_DEVICE_INFO>() as u32,
        ..Default::default()
    };
    let mut info_sz = info.cbSize;
    if unsafe {
        GetRawInputDeviceInfoW(
            device,
            RIDI_DEVICEINFO,
            Some((&raw mut info).cast()),
            &mut info_sz,
        )
    } == u32::MAX
    {
        return None;
    }
    Some(unsafe { info.Anonymous.hid })
}

unsafe fn hid_preparsed_data(device: HANDLE) -> Option<Vec<u8>> {
    let mut length = 0u32;
    if unsafe { GetRawInputDeviceInfoW(device, RIDI_PREPARSEDDATA, None, &mut length) } != 0
        || length == 0
    {
        return None;
    }
    let mut data = vec![0u8; length as usize];
    let result = unsafe {
        GetRawInputDeviceInfoW(
            device,
            RIDI_PREPARSEDDATA,
            Some(data.as_mut_ptr().cast()),
            &mut length,
        )
    };
    if result == u32::MAX || result == 0 {
        return None;
    }
    Some(data)
}

pub fn read_brightness_input(input: HRAWINPUT, mut adjust: impl FnMut(i8)) {
    unsafe {
        let Some((header, mut packet, read)) = read_raw_packet(input) else {
            return;
        };
        if header.dwType != RIM_TYPEHID.0 || header.hDevice.is_invalid() {
            return;
        }
        let Some(reports) = hid_reports(&mut packet[offset_of!(RAWINPUT, data)..read]) else {
            return;
        };
        if let Some(hid) = hid_device_info(header.hDevice) {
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
        let Some(data) = hid_preparsed_data(header.hDevice) else {
            return;
        };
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
    unsafe {
        let Some((header, mut packet, read)) = read_raw_packet(input) else {
            return;
        };
        if header.dwType == RIM_TYPEKEYBOARD.0
            && read >= offset_of!(RAWINPUT, data) + size_of::<RAWKEYBOARD>()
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
        let (vid, pid, page, usage) = hid_device_info(header.hDevice)
            .map(|h| (h.dwVendorId, h.dwProductId, h.usUsagePage, h.usUsage))
            .unwrap_or((0, 0, 0, 0));
        let Some(reports) = hid_reports(&mut packet[offset_of!(RAWINPUT, data)..read]) else {
            return;
        };
        let preparsed_buf = hid_preparsed_data(header.hDevice);
        for report in reports {
            let hex: String = report
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ");
            let mut parsed_usages = Vec::new();
            if let Some(ref buf_data) = preparsed_buf {
                let preparsed = PHIDP_PREPARSED_DATA(buf_data.as_ptr() as isize);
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
            let usages_hex: Vec<String> =
                parsed_usages.iter().map(|u| format!("0x{u:04x}")).collect();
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

pub fn run_debug_keys() -> Result<(), String> {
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
            if let Err(e) = RegisterRawInputDevices(&[dev], size_of::<RAWINPUTDEVICE>() as u32) {
                let msg = format!(
                    "[DEBUG-KEYS] Failed to register page=0x{page:04x} usage=0x{usage:04x}: {e}"
                );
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

#[cfg(test)]
mod tests {
    use super::*;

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

        assert_eq!(
            classify_logitech_hidpp_report(&[0x11, 0x01, 0x09, 0x00, 0x00, 0xc7]),
            None
        );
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
}
