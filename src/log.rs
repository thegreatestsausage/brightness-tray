use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use windows::Win32::System::SystemInformation::GetLocalTime;

const MAX_LOG_BYTES: u64 = 512 * 1024;

static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn app_data_dir() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata).join("brightness-tray");
    }
    PathBuf::from(".")
}

pub fn log_path() -> PathBuf {
    app_data_dir().join("brightness-tray.log")
}

pub fn local_time_hms() -> (u16, u16, u16) {
    let st = unsafe { GetLocalTime() };
    (st.wHour, st.wMinute, st.wSecond)
}

pub fn local_minutes_of_day() -> u16 {
    let st = unsafe { GetLocalTime() };
    st.wHour * 60 + st.wMinute
}

fn timestamp() -> String {
    let st = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

fn write_entry(level: &str, msg: &str) {
    let _guard = match LOG_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    let dir = app_data_dir();
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("brightness-tray.log");

    if let Ok(meta) = fs::metadata(&path)
        && meta.len() > MAX_LOG_BYTES
    {
        let _ = fs::write(&path, b"");
    }

    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "[{}] [{}] {}", timestamp(), level, msg);
    }
}

pub fn info(msg: &str) {
    write_entry("INFO", msg);
}

pub fn warn(msg: &str) {
    write_entry("WARN", msg);
}

pub fn error(msg: &str) {
    write_entry("ERROR", msg);
}
