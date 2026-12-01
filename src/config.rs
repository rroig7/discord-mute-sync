//! Settings in `%APPDATA%\DiscordMuteSync\config.json`, plus the
//! "Start with Windows" registry entry.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};
use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
            RegSetKeyValueW,
        },
    },
    core::PCWSTR,
};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "DiscordMuteSync";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Config {
    /// Mirror mute changes into Discord.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// The user's own Discord application.
    #[serde(default)]
    pub client_id: String,
    /// Microphone endpoint to watch; empty follows the Windows default.
    #[serde(default)]
    pub device_id: String,
    /// Also mirror mute changes made in Discord onto the mic.
    #[serde(default)]
    pub two_way: bool,
    /// Look for a new version on GitHub at startup and twice a day.
    #[serde(default = "default_true")]
    pub check_updates: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            client_id: String::new(),
            device_id: String::new(),
            two_way: false,
            check_updates: true,
        }
    }
}

fn default_true() -> bool {
    true
}

pub fn app_dir() -> Result<PathBuf> {
    let appdata = std::env::var_os("APPDATA").context("APPDATA is not set")?;
    Ok(PathBuf::from(appdata).join("DiscordMuteSync"))
}

fn config_path() -> Result<PathBuf> {
    Ok(app_dir()?.join("config.json"))
}

pub fn exists() -> bool {
    config_path().is_ok_and(|path| path.exists())
}

pub fn load() -> Config {
    let Ok(path) = config_path() else {
        return Config::default();
    };
    let Ok(content) = fs::read_to_string(path) else {
        return Config::default();
    };
    let mut config: Config = serde_json::from_str(&content).unwrap_or_default();
    config.client_id = config.client_id.trim().to_string();
    config
}

pub fn save(config: &Config) -> Result<()> {
    let path = config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_string_pretty(config)?).context("write config")?;
    Ok(())
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn run_command() -> Result<String> {
    let exe = std::env::current_exe().context("locate executable")?;
    Ok(format!("\"{}\"", exe.display()))
}

/// True when the Run entry exists and points at this executable.
pub fn start_with_windows() -> bool {
    let key = wide(RUN_KEY);
    let value = wide(RUN_VALUE);
    let mut data = [0_u16; 1024];
    let mut size = std::mem::size_of_val(&data) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return false;
    }
    let len = data.iter().position(|c| *c == 0).unwrap_or(data.len());
    let current = String::from_utf16_lossy(&data[..len]);
    run_command().is_ok_and(|expected| current.eq_ignore_ascii_case(&expected))
}

pub fn set_start_with_windows(enabled: bool) -> Result<()> {
    let key = wide(RUN_KEY);
    let value = wide(RUN_VALUE);
    let status = if enabled {
        let command = wide(&run_command()?);
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(value.as_ptr()),
                REG_SZ.0,
                Some(command.as_ptr().cast()),
                (command.len() * 2) as u32,
            )
        }
    } else {
        let status = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(value.as_ptr()),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            ERROR_SUCCESS
        } else {
            status
        }
    };
    anyhow::ensure!(
        status == ERROR_SUCCESS,
        "updating the startup entry failed ({status:?})"
    );
    Ok(())
}
