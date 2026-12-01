//! The tray icon, its menu, and the hidden window that receives mic and
//! Discord events. Everything here runs on the main (STA) thread.
use crate::{
    audio::{self, MicWatcher, WM_MIC_DEVICES_CHANGED, WM_MIC_MUTE_CHANGED},
    config::{self, Config},
    discord::{self, DiscordSettings, LinkState, LinkStatus},
    log,
    update::{self, Release},
};
use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use std::{
    cell::RefCell,
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicI8, AtomicIsize, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
            LibraryLoader::GetModuleHandleW,
            Threading::CreateMutexW,
        },
        UI::{
            Shell::{
                NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
                NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
                DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW,
                GetCursorPos, GetMessageW, GetSystemMetrics, HICON, HMENU, IDYES, KillTimer,
                MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_YESNO,
                MENU_ITEM_FLAGS, MESSAGEBOX_STYLE, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
                MF_STRING, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
                RegisterWindowMessageW, SM_CXSMICON, SetForegroundWindow, SetTimer,
                TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage,
                WINDOW_EX_STYLE, WM_APP, WM_DESTROY, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER,
                WNDCLASSW, WS_OVERLAPPED,
            },
        },
    },
    core::{PCWSTR, w},
};

const CLASS_NAME: PCWSTR = w!("DiscordMuteSyncTray");
const WM_TRAY: u32 = WM_APP + 10;
const WM_LINK_STATUS: u32 = WM_APP + 11;
/// Posted by the setup wizard after it saves new settings or credentials.
pub const WM_RELOAD: u32 = WM_APP + 12;
/// An update check or install finished; the result is in `UPDATE_EVENTS`.
const WM_UPDATE: u32 = WM_APP + 13;
/// Discord was muted or unmuted by hand (two-way sync); the value is in
/// `DISCORD_MUTE`.
const WM_DISCORD_MUTE: u32 = WM_APP + 14;
const TRAY_ID: u32 = 1;

const TIMER_UPDATE_CHECK: usize = 1;
const TIMER_UPDATE_EVENTS: usize = 2;
const TIMER_DISCORD_MUTE: usize = 3;
/// The first automatic check waits a bit so it doesn't compete with startup.
const FIRST_UPDATE_CHECK_MS: u32 = 30_000;
const UPDATE_CHECK_INTERVAL_MS: u32 = 12 * 60 * 60 * 1000;

const ID_ENABLED: usize = 100;
const ID_STARTUP: usize = 101;
const ID_SETUP: usize = 102;
const ID_SIGN_OUT: usize = 103;
const ID_OPEN_FOLDER: usize = 104;
const ID_QUIT: usize = 105;
const ID_CHECK_UPDATES: usize = 106;
const ID_INSTALL_UPDATE: usize = 107;
const ID_AUTO_UPDATES: usize = 108;
const ID_TWO_WAY: usize = 109;
const ID_DEVICE_DEFAULT: usize = 200;
const ID_DEVICE_FIRST: usize = 201;

static LINK: Lazy<Mutex<LinkStatus>> = Lazy::new(|| Mutex::new(LinkStatus::default()));
static HWND_VALUE: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: Lazy<u32> =
    Lazy::new(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });
static UPDATE_EVENTS: Lazy<Mutex<Vec<UpdateEvent>>> = Lazy::new(|| Mutex::new(Vec::new()));
/// The mic state Discord asked for: 1 muted, 0 unmuted, -1 nothing pending.
static DISCORD_MUTE: AtomicI8 = AtomicI8::new(-1);

enum UpdateEvent {
    Checked {
        manual: bool,
        result: Result<Option<Release>, String>,
    },
    Installed(Result<(), String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateTask {
    Checking,
    Installing,
}

struct App {
    hwnd: HWND,
    config: Config,
    watcher: Option<MicWatcher>,
    muted: Option<bool>,
    link: LinkStatus,
    icon: Option<HICON>,
    /// Devices shown in the open menu, indexed from `ID_DEVICE_FIRST`.
    menu_devices: Vec<audio::Device>,
    /// A newer release found by the last check.
    update: Option<Release>,
    update_task: Option<UpdateTask>,
    /// The release the last "update available" notification was about.
    notified_tag: Option<String>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app state. Returns `None` if the state is busy (a nested
/// message while the menu is open) or not created yet.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|app| app.try_borrow_mut().ok()?.as_mut().map(f))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn settings_of(config: &Config) -> DiscordSettings {
    DiscordSettings {
        enabled: config.enabled,
        client_id: config.client_id.clone(),
        two_way: config.two_way,
    }
}

/// The tray's window, when a tray instance is running.
pub fn find_window() -> Option<HWND> {
    unsafe { FindWindowW(CLASS_NAME, PCWSTR::null()) }
        .ok()
        .filter(|hwnd| !hwnd.0.is_null())
}

fn show_message_box(text: &str, style: MESSAGEBOX_STYLE) -> bool {
    let text = wide(text);
    let answer = unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            w!("Discord Mute Sync"),
            style | MB_SETFOREGROUND,
        )
    };
    answer == IDYES
}

fn message_box(text: &str) {
    show_message_box(text, MB_OK | MB_ICONINFORMATION);
}

fn confirm(text: &str) -> bool {
    show_message_box(text, MB_YESNO | MB_ICONQUESTION)
}

fn launch_setup() {
    let result = std::env::current_exe()
        .context("locate executable")
        .and_then(|exe| {
            Command::new(exe)
                .arg("--setup")
                .spawn()
                .context("start setup")
        });
    if let Err(err) = result {
        log!("failed to open setup: {err:#}");
    }
}

pub fn run() -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }
    let _instance = unsafe { CreateMutexW(None, true, w!("DiscordMuteSyncTray"))? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        message_box("Discord Mute Sync is already running. Look for its icon in the system tray.");
        return Ok(());
    }
    update::remove_old_version();

    let module = unsafe { GetModuleHandleW(None)? };
    unsafe {
        RegisterClassW(&WNDCLASSW {
            hInstance: module.into(),
            lpszClassName: CLASS_NAME,
            lpfnWndProc: Some(wnd_proc),
            ..Default::default()
        });
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS_NAME,
            CLASS_NAME,
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            module,
            None,
        )
    }
    .context("create tray window")?;
    HWND_VALUE.store(hwnd.0 as isize, Ordering::Relaxed);

    let first_run = !config::exists();
    let config = config::load();
    if first_run {
        if let Err(err) = config::save(&config) {
            log!("failed to save config: {err:#}");
        }
        if let Err(err) = config::set_start_with_windows(true) {
            log!("failed to enable start with Windows: {err:#}");
        }
    }

    let mut app = App {
        hwnd,
        config,
        watcher: None,
        muted: None,
        link: LinkStatus::default(),
        icon: None,
        menu_devices: Vec::new(),
        update: None,
        update_task: None,
        notified_tag: None,
    };
    app.rebind();
    discord::start(
        settings_of(&app.config),
        app.muted.unwrap_or(false),
        Box::new(|status| {
            *LINK.lock().unwrap() = status;
            let hwnd = HWND(HWND_VALUE.load(Ordering::Relaxed) as _);
            unsafe {
                let _ = PostMessageW(hwnd, WM_LINK_STATUS, WPARAM(0), LPARAM(0));
            }
        }),
        Box::new(|muted| {
            DISCORD_MUTE.store(muted as i8, Ordering::Relaxed);
            let hwnd = HWND(HWND_VALUE.load(Ordering::Relaxed) as _);
            unsafe {
                let _ = PostMessageW(hwnd, WM_DISCORD_MUTE, WPARAM(0), LPARAM(0));
            }
        }),
    );
    app.add_icon();
    unsafe {
        SetTimer(hwnd, TIMER_UPDATE_CHECK, FIRST_UPDATE_CHECK_MS, None);
    }
    let needs_setup = app.config.client_id.is_empty();
    APP.with(|cell| *cell.borrow_mut() = Some(app));
    log!("started v{}", update::CURRENT);
    if needs_setup {
        launch_setup();
    }

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Some(mut app) = APP.with(|cell| cell.borrow_mut().take()) {
        app.remove_icon();
    }
    Ok(())
}

impl App {
    /// Follows the configured mic (or the default) and re-reads its state.
    fn rebind(&mut self) {
        if self.watcher.is_none() {
            match MicWatcher::new(self.hwnd) {
                Ok(watcher) => self.watcher = Some(watcher),
                Err(err) => log!("failed to watch audio devices: {err:#}"),
            }
        }
        if let Some(watcher) = self.watcher.as_mut()
            && let Err(err) = watcher.bind(&self.config.device_id)
        {
            log!("no microphone to watch: {err:#}");
        }
        self.refresh_mute();
    }

    fn refresh_mute(&mut self) {
        let muted = self.watcher.as_ref().and_then(|w| w.muted().ok());
        if muted != self.muted {
            if let Some(muted) = muted {
                discord::notify_mute(muted);
            }
            self.muted = muted;
            self.update_icon();
        }
    }

    /// Two-way sync: Discord was muted or unmuted by hand, so the mic follows.
    fn apply_discord_mute(&mut self, muted: bool) {
        if !self.config.enabled || !self.config.two_way || self.muted == Some(muted) {
            return;
        }
        let Some(watcher) = self.watcher.as_ref() else {
            return;
        };
        if let Err(err) = watcher.set_muted(muted) {
            log!(
                "failed to {} the mic: {err:#}",
                if muted { "mute" } else { "unmute" }
            );
        }
        self.refresh_mute();
    }

    fn reload(&mut self) {
        let config = config::load();
        if config != self.config {
            self.config = config;
            discord::apply_settings(&settings_of(&self.config));
            self.rebind();
            self.update_icon();
        }
    }

    fn save_config(&mut self) {
        if let Err(err) = config::save(&self.config) {
            log!("failed to save config: {err:#}");
        }
        discord::apply_settings(&settings_of(&self.config));
        self.update_icon();
    }

    fn status_text(&self) -> String {
        if !self.config.enabled {
            return "Sync is paused".into();
        }
        match self.link.state {
            LinkState::Off | LinkState::NotAuthorized => "Not set up yet".into(),
            LinkState::DiscordNotRunning => "Waiting for Discord to start".into(),
            LinkState::Connected => format!("Connected as {}", self.link.detail),
            LinkState::NeedsAttention | LinkState::Retrying => self.link.detail.clone(),
        }
    }

    fn mic_text(&self) -> String {
        let name = self
            .watcher
            .as_ref()
            .map(|w| w.device_name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "No microphone".into());
        match self.muted {
            Some(true) => format!("{name}: muted"),
            Some(false) => format!("{name}: live"),
            None => name,
        }
    }

    fn tooltip(&self) -> String {
        format!(
            "Discord Mute Sync v{}\n{}\n{}",
            update::CURRENT,
            self.status_text(),
            self.mic_text()
        )
    }

    fn notify_data(&self) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: self.icon.unwrap_or_default(),
            ..Default::default()
        };
        let mut tip = [0_u16; 128];
        for (slot, unit) in tip.iter_mut().take(127).zip(self.tooltip().encode_utf16()) {
            *slot = unit;
        }
        data.szTip = tip;
        data
    }

    fn rebuild_icon(&mut self) {
        let color = match (self.config.enabled, self.link.state, self.muted) {
            (false, _, _) => GRAY,
            (true, LinkState::Connected, Some(true)) => RED,
            (true, LinkState::Connected, _) => GREEN,
            (true, LinkState::NeedsAttention | LinkState::Retrying, _) => AMBER,
            _ => GRAY,
        };
        let icon = draw_icon(color, self.muted == Some(true));
        if let Some(old) = std::mem::replace(&mut self.icon, icon) {
            unsafe {
                let _ = DestroyIcon(old);
            }
        }
    }

    fn add_icon(&mut self) {
        self.rebuild_icon();
        unsafe {
            if !Shell_NotifyIconW(NIM_ADD, &self.notify_data()).as_bool() {
                log!("failed to add the tray icon");
            }
        }
    }

    fn update_icon(&mut self) {
        self.rebuild_icon();
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.notify_data());
        }
    }

    /// A notification next to the tray (a toast on Windows 10 and 11).
    fn show_balloon(&self, title: &str, text: &str) {
        let mut data = self.notify_data();
        data.uFlags |= NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        for (slot, unit) in data
            .szInfoTitle
            .iter_mut()
            .take(63)
            .zip(title.encode_utf16())
        {
            *slot = unit;
        }
        for (slot, unit) in data.szInfo.iter_mut().take(255).zip(text.encode_utf16()) {
            *slot = unit;
        }
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
        }
    }

    fn start_update_check(&mut self, manual: bool) {
        if self.update_task.is_some() {
            return;
        }
        self.update_task = Some(UpdateTask::Checking);
        std::thread::spawn(move || {
            let result = update::check().map_err(|err| {
                log!("update check failed: {err:#}");
                update::describe_error(&err)
            });
            post_update_event(UpdateEvent::Checked { manual, result });
        });
    }

    fn start_install(&mut self) {
        let Some(release) = self.update.clone() else {
            return;
        };
        if self.update_task.is_some() {
            return;
        }
        self.update_task = Some(UpdateTask::Installing);
        std::thread::spawn(move || {
            let result = update::install(&release).map_err(|err| {
                log!("update install failed: {err:#}");
                update::describe_error(&err)
            });
            post_update_event(UpdateEvent::Installed(result));
        });
    }

    fn remove_icon(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.notify_data());
        }
        if let Some(icon) = self.icon.take() {
            unsafe {
                let _ = DestroyIcon(icon);
            }
        }
    }

    fn build_menu(&mut self) -> Result<HMENU> {
        let menu = unsafe { CreatePopupMenu()? };
        let devices_menu = unsafe { CreatePopupMenu()? };
        let append = |menu: HMENU, flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
            let text = wide(text);
            unsafe {
                let _ = AppendMenuW(menu, flags, id, PCWSTR(text.as_ptr()));
            }
        };
        let checked = |on: bool| if on { MF_CHECKED } else { MENU_ITEM_FLAGS(0) };

        append(menu, MF_STRING | MF_GRAYED, 0, &self.status_text());
        append(menu, MF_STRING | MF_GRAYED, 0, &self.mic_text());
        unsafe {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        append(
            menu,
            MF_STRING | checked(self.config.enabled),
            ID_ENABLED,
            "Sync mute to Discord",
        );
        append(
            menu,
            MF_STRING
                | checked(self.config.two_way)
                | if self.config.enabled {
                    MENU_ITEM_FLAGS(0)
                } else {
                    MF_GRAYED
                },
            ID_TWO_WAY,
            "Muting in Discord mutes the mic",
        );

        self.menu_devices = audio::devices().unwrap_or_default();
        let default_name = self
            .menu_devices
            .iter()
            .find(|d| d.is_default)
            .map(|d| format!("Windows default ({})", d.name))
            .unwrap_or_else(|| "Windows default".into());
        let follows_default = self.config.device_id.is_empty()
            || !self
                .menu_devices
                .iter()
                .any(|d| d.id == self.config.device_id);
        append(
            devices_menu,
            MF_STRING | checked(follows_default),
            ID_DEVICE_DEFAULT,
            &default_name,
        );
        for (index, device) in self.menu_devices.iter().enumerate() {
            let on = !follows_default && device.id == self.config.device_id;
            append(
                devices_menu,
                MF_STRING | checked(on),
                ID_DEVICE_FIRST + index,
                &device.name,
            );
        }
        append(
            menu,
            MF_STRING | MF_POPUP,
            devices_menu.0 as usize,
            "Microphone",
        );
        append(
            menu,
            MF_STRING | checked(config::start_with_windows()),
            ID_STARTUP,
            "Start with Windows",
        );
        unsafe {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        let has_auth = discord::load_auth().is_some();
        append(
            menu,
            MF_STRING,
            ID_SETUP,
            if has_auth {
                "Set up again…"
            } else {
                "Set up Discord…"
            },
        );
        append(
            menu,
            MF_STRING
                | if has_auth {
                    MENU_ITEM_FLAGS(0)
                } else {
                    MF_GRAYED
                },
            ID_SIGN_OUT,
            "Sign out of Discord",
        );
        append(menu, MF_STRING, ID_OPEN_FOLDER, "Open data folder");
        unsafe {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        match (self.update_task, &self.update) {
            (Some(UpdateTask::Checking), _) => {
                append(menu, MF_STRING | MF_GRAYED, 0, "Checking for updates…")
            }
            (Some(UpdateTask::Installing), _) => {
                append(menu, MF_STRING | MF_GRAYED, 0, "Downloading update…")
            }
            (None, Some(release)) => append(
                menu,
                MF_STRING,
                ID_INSTALL_UPDATE,
                &format!("Install update {}…", release.tag),
            ),
            (None, None) => append(
                menu,
                MF_STRING,
                ID_CHECK_UPDATES,
                &format!("Check for updates (v{})", update::CURRENT),
            ),
        }
        append(
            menu,
            MF_STRING | checked(self.config.check_updates),
            ID_AUTO_UPDATES,
            "Check for updates automatically",
        );
        unsafe {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        append(menu, MF_STRING, ID_QUIT, "Quit");
        Ok(menu)
    }

    fn handle_command(&mut self, id: usize) {
        match id {
            ID_ENABLED => {
                self.config.enabled = !self.config.enabled;
                self.save_config();
            }
            ID_TWO_WAY => {
                self.config.two_way = !self.config.two_way;
                self.save_config();
            }
            ID_STARTUP => {
                if let Err(err) = config::set_start_with_windows(!config::start_with_windows()) {
                    log!("{err:#}");
                }
            }
            ID_SETUP => launch_setup(),
            ID_SIGN_OUT => sign_out(),
            ID_OPEN_FOLDER => {
                if let Ok(dir) = config::app_dir() {
                    let _ = Command::new("explorer").arg(dir).spawn();
                }
            }
            ID_QUIT => unsafe {
                let _ = DestroyWindow(self.hwnd);
            },
            ID_CHECK_UPDATES => self.start_update_check(true),
            ID_AUTO_UPDATES => {
                self.config.check_updates = !self.config.check_updates;
                self.save_config();
            }
            ID_DEVICE_DEFAULT => {
                self.config.device_id.clear();
                self.save_config();
                self.rebind();
            }
            id if id >= ID_DEVICE_FIRST => {
                if let Some(device) = self.menu_devices.get(id - ID_DEVICE_FIRST) {
                    self.config.device_id = device.id.clone();
                    self.save_config();
                    self.rebind();
                }
            }
            _ => {}
        }
    }
}

fn sign_out() {
    // Revoking talks to Discord, so keep it off the UI thread.
    std::thread::spawn(|| {
        let message = match discord::sign_out() {
            Ok(true) => "Signed out. Discord has revoked this app's access.".to_string(),
            Ok(false) => {
                "Signed out on this PC, but Discord couldn't be reached to revoke access. \
                You can remove the app in Discord under User Settings > Authorized Apps."
                    .to_string()
            }
            Err(err) => format!("Signing out failed: {err:#}"),
        };
        message_box(&message);
    });
}

fn post_update_event(event: UpdateEvent) {
    UPDATE_EVENTS.lock().unwrap().push(event);
    let hwnd = HWND(HWND_VALUE.load(Ordering::Relaxed) as _);
    unsafe {
        let _ = PostMessageW(hwnd, WM_UPDATE, WPARAM(0), LPARAM(0));
    }
}

/// Handles finished update work. Runs outside `with_app` so its message
/// boxes don't hold the app state while they're open.
fn process_update_events(hwnd: HWND) {
    if !APP.with(|app| app.try_borrow_mut().is_ok()) {
        // A nested message loop holds the state; try again shortly.
        unsafe {
            SetTimer(hwnd, TIMER_UPDATE_EVENTS, 250, None);
        }
        return;
    }
    let events = std::mem::take(&mut *UPDATE_EVENTS.lock().unwrap());
    for event in events {
        match event {
            UpdateEvent::Checked { manual, result } => {
                with_app(|app| {
                    app.update_task = None;
                    if let Ok(found) = &result {
                        app.update = found.clone();
                    }
                    if manual {
                        return;
                    }
                    let Some(release) = app.update.clone() else {
                        return;
                    };
                    if app.notified_tag.as_deref() != Some(release.tag.as_str()) {
                        app.notified_tag = Some(release.tag.clone());
                        app.show_balloon(
                            "Update available",
                            &format!(
                                "Discord Mute Sync {} is ready to install. Click here, or use the tray menu.",
                                release.tag
                            ),
                        );
                    }
                });
                if manual {
                    match result {
                        Ok(Some(_)) => offer_install(),
                        Ok(None) => message_box(&format!(
                            "You're up to date (version {}).",
                            update::CURRENT
                        )),
                        Err(message) => {
                            message_box(&format!("Couldn't check for updates.\n\n{message}"))
                        }
                    }
                }
            }
            UpdateEvent::Installed(Ok(())) => match update::restart() {
                Ok(()) => unsafe {
                    let _ = DestroyWindow(hwnd);
                },
                Err(err) => {
                    with_app(|app| app.update_task = None);
                    message_box(&format!(
                        "The update is installed, but the new version didn't start ({err:#}). \
                        Quit and start Discord Mute Sync again to finish."
                    ));
                }
            },
            UpdateEvent::Installed(Err(message)) => {
                with_app(|app| app.update_task = None);
                message_box(&format!("Updating failed.\n\n{message}"));
            }
        }
    }
}

/// Asks whether to install the release found by the last check.
fn offer_install() {
    let tag = with_app(|app| {
        if app.update_task.is_some() {
            return None;
        }
        app.update.as_ref().map(|release| release.tag.clone())
    });
    let Some(Some(tag)) = tag else {
        return;
    };
    let question = format!(
        "Discord Mute Sync {tag} is available. You have v{}.\n\n\
        Install it now? It downloads the new version and restarts by itself.",
        update::CURRENT
    );
    if confirm(&question) {
        with_app(App::start_install);
    }
}

fn apply_discord_mute(hwnd: HWND) {
    let pending = DISCORD_MUTE.swap(-1, Ordering::Relaxed);
    if pending < 0 {
        return;
    }
    if with_app(|app| app.apply_discord_mute(pending == 1)).is_none() {
        // A nested message loop holds the state; try again shortly, unless
        // a newer value has arrived meanwhile.
        let _ = DISCORD_MUTE.compare_exchange(-1, pending, Ordering::Relaxed, Ordering::Relaxed);
        unsafe {
            SetTimer(hwnd, TIMER_DISCORD_MUTE, 100, None);
        }
    }
}

fn show_menu(hwnd: HWND) {
    let Some(Ok(menu)) = with_app(|app| app.build_menu()) else {
        return;
    };
    let command = unsafe {
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        // Required so the menu closes when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            point.x,
            point.y,
            0,
            hwnd,
            None,
        );
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        // Destroying the menu also destroys its Microphone submenu.
        let _ = DestroyMenu(menu);
        command.0 as usize
    };
    if command == ID_INSTALL_UPDATE {
        // It opens a message box, so it can't run inside `with_app`.
        offer_install();
    } else if command != 0 {
        with_app(|app| app.handle_command(command));
    }
}

extern "system" fn wnd_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_TRAY => {
            let event = (lparam.0 & 0xffff) as u32;
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                show_menu(hwnd);
            } else if event == NIN_BALLOONUSERCLICK {
                offer_install();
            }
            LRESULT(0)
        }
        WM_UPDATE => {
            process_update_events(hwnd);
            LRESULT(0)
        }
        WM_DISCORD_MUTE => {
            apply_discord_mute(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            match wparam.0 {
                TIMER_UPDATE_CHECK => {
                    unsafe {
                        SetTimer(hwnd, TIMER_UPDATE_CHECK, UPDATE_CHECK_INTERVAL_MS, None);
                    }
                    with_app(|app| {
                        if app.config.check_updates {
                            app.start_update_check(false);
                        }
                    });
                }
                TIMER_UPDATE_EVENTS => {
                    unsafe {
                        let _ = KillTimer(hwnd, TIMER_UPDATE_EVENTS);
                    }
                    process_update_events(hwnd);
                }
                TIMER_DISCORD_MUTE => {
                    unsafe {
                        let _ = KillTimer(hwnd, TIMER_DISCORD_MUTE);
                    }
                    apply_discord_mute(hwnd);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_MIC_MUTE_CHANGED => {
            with_app(App::refresh_mute);
            LRESULT(0)
        }
        WM_MIC_DEVICES_CHANGED => {
            with_app(App::rebind);
            LRESULT(0)
        }
        WM_LINK_STATUS => {
            let link = LINK.lock().unwrap().clone();
            with_app(|app| {
                if app.link != link {
                    app.link = link;
                    app.update_icon();
                }
            });
            LRESULT(0)
        }
        WM_RELOAD => {
            with_app(App::reload);
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ if message == *TASKBAR_CREATED => {
            // Explorer restarted: the icon has to be added again.
            with_app(App::add_icon);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

// ---------------------------------------------------------------------------
// Icon: a status-colored dot, struck through while the mic is muted
// ---------------------------------------------------------------------------

type Rgb = (u8, u8, u8);
const GREEN: Rgb = (67, 181, 129);
const RED: Rgb = (237, 66, 69);
const AMBER: Rgb = (250, 166, 26);
const GRAY: Rgb = (128, 132, 142);

fn draw_icon(color: Rgb, muted: bool) -> Option<HICON> {
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64);
    let s = size as f32;
    let center = s / 2.;
    let radius = s * 0.44;
    // Slash from top-left to bottom-right, as a distance-to-segment test.
    let (ax, ay, bx, by) = (s * 0.27, s * 0.27, s * 0.73, s * 0.73);
    let half_width = s * 0.075;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let distance = ((px - center).powi(2) + (py - center).powi(2)).sqrt();
            let alpha = (radius - distance + 0.5).clamp(0., 1.);
            let mut rgb = (color.0 as f32, color.1 as f32, color.2 as f32);
            if muted {
                let t = (((px - ax) * (bx - ax) + (py - ay) * (by - ay))
                    / ((bx - ax).powi(2) + (by - ay).powi(2)))
                .clamp(0., 1.);
                let (cx, cy) = (ax + t * (bx - ax), ay + t * (by - ay));
                let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
                let white = (half_width - d + 0.5).clamp(0., 1.);
                rgb = (
                    rgb.0 + (255. - rgb.0) * white,
                    rgb.1 + (255. - rgb.1) * white,
                    rgb.2 + (255. - rgb.2) * white,
                );
            }
            // BGRA, top-down.
            pixels.extend_from_slice(&[
                rgb.2 as u8,
                rgb.1 as u8,
                rgb.0 as u8,
                (alpha * 255.) as u8,
            ]);
        }
    }
    let mask_stride = ((size + 15) / 16 * 2) as usize;
    let and_mask = vec![0_u8; mask_stride * size as usize];
    unsafe { CreateIcon(None, size, size, 1, 32, and_mask.as_ptr(), pixels.as_ptr()).ok() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_every_icon_state() {
        for color in [GREEN, RED, AMBER, GRAY] {
            for muted in [false, true] {
                let icon = draw_icon(color, muted).expect("icon");
                unsafe { DestroyIcon(icon).unwrap() };
            }
        }
    }
}
