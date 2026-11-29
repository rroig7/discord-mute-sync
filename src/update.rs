//! Update check and self-install from GitHub releases.
//!
//! A release is a tag like `v1.2.3` with `discord-mute-sync.exe` attached
//! (`scripts/release.ps1` makes them). Installing downloads the new exe next
//! to the running one, renames the running exe to `.old` (Windows allows
//! renaming a running exe), moves the new one into place, and starts it with
//! `--wait-for <pid>` so it only takes over once this process has exited.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{path::PathBuf, time::Duration};
use windows::Win32::{
    Foundation::CloseHandle,
    System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
};

pub const REPO: &str = "rroig7/discord-mute-sync";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const ASSET_NAME: &str = "discord-mute-sync.exe";
const WAIT_FOR_ARG: &str = "--wait-for";

#[derive(Clone, Debug)]
pub struct Release {
    /// The tag, e.g. `v1.2.3`.
    pub tag: String,
    pub download_url: String,
    pub size: u64,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

/// `v1.2.3`, `1.2`, `1.2.3-beta` → (1, 2, 3). Pre-release and build suffixes
/// are ignored; missing parts count as 0.
fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse::<u64>());
    let major = parts.next()?.ok()?;
    let minor = parts.next().unwrap_or(Ok(0)).ok()?;
    let patch = parts.next().unwrap_or(Ok(0)).ok()?;
    Some((major, minor, patch))
}

fn is_newer(tag: &str, current: &str) -> bool {
    match (parse_version(tag), parse_version(current)) {
        (Some(tag), Some(current)) => tag > current,
        _ => false,
    }
}

fn block_on<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create update runtime")?
        .block_on(future)
}

fn client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("discord-mute-sync/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .build()
        .context("create update http client")
}

/// Asks GitHub for the latest release. `Ok(None)` means up to date (or no
/// release published yet). Blocking; call it off the UI thread.
pub fn check() -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let release: Option<ApiRelease> = block_on(async {
        let response = client(Duration::from_secs(20))?
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .context("reach GitHub")?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        ensure!(
            response.status().is_success(),
            "GitHub answered HTTP {}",
            response.status()
        );
        let body = response.text().await.context("read the release info")?;
        Ok(Some(
            serde_json::from_str(&body).context("parse the release info")?,
        ))
    })?;
    let Some(release) = release.filter(|r| !r.draft && !r.prerelease) else {
        return Ok(None);
    };
    if !is_newer(&release.tag_name, CURRENT) {
        return Ok(None);
    }
    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name.eq_ignore_ascii_case(ASSET_NAME))
        .with_context(|| format!("release {} has no {ASSET_NAME}", release.tag_name))?;
    Ok(Some(Release {
        tag: release.tag_name,
        download_url: asset.browser_download_url,
        size: asset.size,
    }))
}

fn sibling(exe: &std::path::Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    exe.with_file_name(name)
}

/// Downloads `release` and swaps it in for the running exe. Blocking. After
/// it succeeds, call [`restart`] and exit.
pub fn install(release: &Release) -> Result<()> {
    let exe = std::env::current_exe().context("locate executable")?;
    let new = sibling(&exe, ".new");
    let old = sibling(&exe, ".old");

    let bytes = block_on(async {
        let response = client(Duration::from_secs(300))?
            .get(&release.download_url)
            .send()
            .await
            .context("download the update")?;
        ensure!(
            response.status().is_success(),
            "the download failed with HTTP {}",
            response.status()
        );
        Ok(response.bytes().await.context("download the update")?)
    })?;
    ensure!(
        bytes.len() as u64 == release.size,
        "the download is incomplete ({} of {} bytes)",
        bytes.len(),
        release.size
    );
    ensure!(
        bytes.starts_with(b"MZ"),
        "the download isn't a Windows program"
    );

    std::fs::write(&new, &bytes).with_context(|| {
        format!(
            "save the update next to the app in {} (is the folder writable?)",
            exe.parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        )
    })?;
    let _ = std::fs::remove_file(&old);
    if let Err(err) = std::fs::rename(&exe, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(err).context("move the current version aside");
    }
    if let Err(err) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        let _ = std::fs::remove_file(&new);
        return Err(err).context("put the new version in place");
    }
    crate::log!("installed update {}", release.tag);
    Ok(())
}

/// Starts the (new) exe, which waits for this process to exit first.
pub fn restart() -> Result<()> {
    let exe = std::env::current_exe().context("locate executable")?;
    std::process::Command::new(exe)
        .arg(WAIT_FOR_ARG)
        .arg(std::process::id().to_string())
        .spawn()
        .context("start the new version")?;
    Ok(())
}

/// Handles `--wait-for <pid>` from [`restart`]: waits (up to 20 s) for the
/// previous instance to exit so the single-instance check passes.
pub fn wait_for_previous_instance() {
    let mut args = std::env::args()
        .skip_while(|arg| arg != WAIT_FOR_ARG)
        .skip(1);
    let Some(pid) = args.next().and_then(|pid| pid.parse::<u32>().ok()) else {
        return;
    };
    unsafe {
        if let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(process, 20_000);
            let _ = CloseHandle(process);
        }
    }
}

/// Removes the previous version left behind by an update. Best effort: it
/// fails harmlessly while something still runs from it.
pub fn remove_old_version() {
    if let Ok(exe) = std::env::current_exe() {
        let old = sibling(&exe, ".old");
        if old.exists() && std::fs::remove_file(&old).is_ok() {
            crate::log!("removed the previous version");
        }
    }
}

/// A short reason for a failed check or install, for a message box.
pub fn describe_error(err: &anyhow::Error) -> String {
    if err.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_connect() || e.is_timeout())
    }) {
        return "GitHub couldn't be reached. Check your internet connection.".into();
    }
    format!("{err:#}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("V10.0.1-beta.2"), Some((10, 0, 1)));
        assert_eq!(parse_version("nightly"), None);
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("v0.1.1", "0.1.0"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("v0.0.9", "0.1.0"));
        assert!(!is_newer("garbage", "0.1.0"));
    }

    #[test]
    fn builds_sibling_paths() {
        let exe = std::path::Path::new(r"C:\apps\discord-mute-sync.exe");
        assert_eq!(
            sibling(exe, ".old"),
            std::path::Path::new(r"C:\apps\discord-mute-sync.exe.old")
        );
    }
}
