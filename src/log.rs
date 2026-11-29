//! A small append-only log in the app folder (`log.txt`, rotated at 512 KB).
//! The tray app has no console, so this is where errors end up.
use std::{
    fs::{self, OpenOptions},
    io::Write,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_LEN: u64 = 512 * 1024;
static LOCK: Mutex<()> = Mutex::new(());

pub fn write(line: &str) {
    let _guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Ok(dir) = crate::config::app_dir() else {
        return;
    };
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("log.txt");
    if path.metadata().is_ok_and(|meta| meta.len() > MAX_LEN) {
        let _ = fs::rename(&path, dir.join("log.old.txt"));
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{secs}] {line}");
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        $crate::log::write(&format!($($arg)*))
    };
}
