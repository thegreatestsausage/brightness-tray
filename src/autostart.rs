//! HKCU Run-key autostart registration.

use std::path::Path;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::PCWSTR;

const SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "BrightnessTray";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn format_command(exe_path: &Path) -> String {
    format!("\"{}\"", exe_path.display())
}

pub fn is_enabled() -> Result<bool, String> {
    let subkey = wide(SUBKEY);
    let name = wide(VALUE_NAME);
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        return if status == ERROR_FILE_NOT_FOUND {
            Ok(false)
        } else {
            Err(format!("failed to open Run key: {status:?}"))
        };
    }

    let mut size = 0u32;
    let query = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR::from_raw(name.as_ptr()),
            None,
            None,
            None,
            Some(&mut size),
        )
    };
    let _ = unsafe { RegCloseKey(key) };

    if query == ERROR_FILE_NOT_FOUND {
        Ok(false)
    } else if query != ERROR_SUCCESS {
        Err(format!("failed to query autostart value: {query:?}"))
    } else {
        Ok(size > 2)
    }
}

pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let command = if enabled {
        let exe =
            std::env::current_exe().map_err(|e| format!("failed to locate executable: {e}"))?;
        Some(format_command(&exe))
    } else {
        None
    };
    let data = command.as_deref().map(wide);

    let subkey = wide(SUBKEY);
    let name = wide(VALUE_NAME);
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR::from_raw(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("failed to open Run key for writing: {status:?}"));
    }

    let result = if let Some(data) = &data {
        let bytes =
            unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len() * 2) };
        unsafe { RegSetValueExW(key, PCWSTR::from_raw(name.as_ptr()), 0, REG_SZ, Some(bytes)) }
    } else {
        unsafe { RegDeleteValueW(key, PCWSTR::from_raw(name.as_ptr())) }
    };
    let _ = unsafe { RegCloseKey(key) };

    if result == ERROR_SUCCESS || (!enabled && result == ERROR_FILE_NOT_FOUND) {
        Ok(())
    } else {
        Err(format!("failed to update autostart value: {result:?}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_command_quotes_paths() {
        assert_eq!(format_command(Path::new(r"C:\app.exe")), r#""C:\app.exe""#);
        assert_eq!(
            format_command(Path::new(r"C:\Program Files\App\app.exe")),
            r#""C:\Program Files\App\app.exe""#
        );
    }
}
