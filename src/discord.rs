//! Mirrors the microphone mute state into Discord through its local RPC pipe.
//!
//! Discord only lets an application control voice settings over RPC for the
//! application's own team and testers, so each user registers a free
//! application in the Discord Developer Portal and authorizes it once
//! (Discord shows an approval popup). From then on the sync worker keeps a
//! connection to the Discord client and sends every mute change as
//! `SET_VOICE_SETTINGS`.
//!
//! - The setup wizard runs [`authorize`]; the tray runs the worker started
//!   with [`start`]. The worker picks up a new authorization by watching the
//!   credentials file.
//! - `auth.bin` holds the client secret and OAuth tokens, encrypted for the
//!   current Windows user with DPAPI.
//!
//! Sync runs mic to Discord. When the connection is first made, only a muted
//! mic is pushed, so connecting never unmutes someone who muted themselves in
//! Discord on purpose; after that both mute and unmute mirror.
//!
//! With two-way sync on, the worker also subscribes to `VOICE_SETTINGS_UPDATE`
//! and reports changes made in Discord through `on_discord_mute`, so the tray
//! can set the Windows mic to match. Only changes count: Discord's state at
//! connect time is a baseline and never touches the mic.
use anyhow::{Context, Result, anyhow, bail};
use once_cell::sync::OnceCell;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::windows::io::AsRawHandle,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const DEVELOPER_PORTAL_URL: &str = "https://discord.com/developers/applications";
/// Registered on the user's application; the token exchange sends it back.
pub const REDIRECT_URI: &str = "http://localhost";
const TOKEN_URL: &str = "https://discord.com/api/v10/oauth2/token";
/// `rpc.voice.read` is only used by two-way sync (to hear about mute changes
/// made in Discord); older authorizations without it still sync one way.
const SCOPES: &[&str] = &["rpc", "rpc.voice.read", "rpc.voice.write"];
const USER_AGENT: &str = concat!("discord-mute-sync/", env!("CARGO_PKG_VERSION"));
const REVOKE_URL: &str = "https://discord.com/api/v10/oauth2/token/revoke";

/// How often the worker looks for Discord while it is not connected, and
/// checks the pipe while it is.
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// How often the pipe is checked for Discord's mute events in two-way sync.
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Refresh the access token when it expires within this many seconds.
const REFRESH_MARGIN_SECS: u64 = 300;
const MAX_FRAME_LEN: usize = 1 << 20;

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// What the worker needs from `config.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscordSettings {
    pub enabled: bool,
    pub client_id: String,
    /// Also mirror mute changes made in Discord onto the Windows mic.
    pub two_way: bool,
}

impl DiscordSettings {
    pub fn normalize(&mut self) {
        self.client_id = self.client_id.trim().to_string();
    }
}

// ---------------------------------------------------------------------------
// Secrets (auth.bin, DPAPI-protected)
// ---------------------------------------------------------------------------

/// Client secret and OAuth tokens. Deliberately not `Debug`.
#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct DiscordAuth {
    pub client_id: String,
    pub client_secret: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// Unix seconds.
    #[serde(default)]
    pub expires_at: u64,
    /// Discord display name from the last successful authentication.
    #[serde(default)]
    pub username: String,
}

impl DiscordAuth {
    /// Tokens exist and were issued to `client_id`.
    pub fn authorized_for(&self, client_id: &str) -> bool {
        !self.access_token.is_empty() && self.client_id == client_id.trim()
    }
}

fn auth_path() -> Result<PathBuf> {
    Ok(crate::config::app_dir()?.join("auth.bin"))
}

pub fn load_auth() -> Option<DiscordAuth> {
    let bytes = fs::read(auth_path().ok()?).ok()?;
    let plain = dpapi::unprotect(&bytes)
        .map_err(|err| crate::log!("failed to decrypt Discord credentials: {err:#}"))
        .ok()?;
    serde_json::from_slice(&plain).ok()
}

fn save_auth(auth: &DiscordAuth) -> Result<()> {
    let path = auth_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let plain = serde_json::to_vec(auth)?;
    fs::write(path, dpapi::protect(&plain)?).context("write Discord credentials")?;
    Ok(())
}

/// Deletes the stored secret and tokens; the worker notices and disconnects.
fn forget_auth() -> Result<()> {
    match fs::remove_file(auth_path()?) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).context("delete Discord credentials"),
    }
}

fn auth_modified() -> Option<SystemTime> {
    auth_path().ok()?.metadata().ok()?.modified().ok()
}

mod dpapi {
    use anyhow::{Context, Result};
    use windows::{
        Win32::{
            Foundation::{HLOCAL, LocalFree},
            Security::Cryptography::{
                CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
            },
        },
        core::PCWSTR,
    };

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        }
    }

    /// Copies a DPAPI output blob and frees the system allocation.
    unsafe fn take(output: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if output.pbData.is_null() {
            return Vec::new();
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
        unsafe {
            let _ = LocalFree(HLOCAL(output.pbData as _));
        }
        bytes
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data);
        let mut output = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptProtectData(
                &input,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
            .context("encrypt Discord credentials")?;
            Ok(take(output))
        }
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data);
        let mut output = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
            .context("decrypt Discord credentials")?;
            Ok(take(output))
        }
    }
}

// ---------------------------------------------------------------------------
// Link status (reported to the tray)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinkState {
    /// Sync is disabled or no Client ID is set.
    #[default]
    Off,
    /// No tokens for the configured Client ID yet.
    NotAuthorized,
    /// The Discord desktop client isn't running; the worker keeps looking.
    DiscordNotRunning,
    Connected,
    /// Needs the user: authorize again or fix the Client ID.
    NeedsAttention,
    /// A transient failure; the worker retries on its own.
    Retrying,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkStatus {
    pub state: LinkState,
    /// Display name when connected, otherwise a readable error.
    pub detail: String,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// No Discord IPC pipe exists: the desktop client isn't running.
#[derive(Debug)]
struct DiscordNotRunning;

impl fmt::Display for DiscordNotRunning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Discord isn't running")
    }
}

impl std::error::Error for DiscordNotRunning {}

/// An `ERROR` response or `CLOSE` frame from the Discord client.
#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn from_value(value: &Value) -> Self {
        Self {
            code: value["code"].as_i64().unwrap_or(0),
            message: value["message"]
                .as_str()
                .unwrap_or("unknown error")
                .to_string(),
        }
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Discord error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for RpcError {}

/// Discord's token endpoint refused the request (bad secret, revoked or
/// expired grant). Retrying won't help until the user acts.
#[derive(Debug)]
struct TokenRejected(String);

impl fmt::Display for TokenRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Discord rejected the credentials ({})", self.0)
    }
}

impl std::error::Error for TokenRejected {}

fn is_not_running(err: &anyhow::Error) -> bool {
    err.downcast_ref::<DiscordNotRunning>().is_some()
}

fn rpc_error(err: &anyhow::Error) -> Option<&RpcError> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<RpcError>())
}

/// A message for the settings window.
pub fn describe_error(err: &anyhow::Error) -> String {
    if is_not_running(err) {
        return "Discord isn't running. Open the Discord desktop app and try again.".into();
    }
    if let Some(rejected) = err.chain().find_map(|c| c.downcast_ref::<TokenRejected>()) {
        return format!(
            "Discord rejected the Client Secret or authorization ({}). Check the secret and that {REDIRECT_URI} is added as a redirect, then authorize again.",
            rejected.0
        );
    }
    if let Some(rpc) = rpc_error(err) {
        let lower = rpc.message.to_ascii_lowercase();
        if lower.contains("client id") {
            return "Discord didn't recognise that Client ID.".into();
        }
        if rpc.code == 5000 || lower.contains("oauth2") {
            return format!(
                "Authorization didn't complete in Discord ({}). Make sure you're the application's owner or a tester, then try again.",
                rpc.message
            );
        }
        return rpc.to_string();
    }
    format!("{err:#}")
}

// ---------------------------------------------------------------------------
// RPC client
// ---------------------------------------------------------------------------

struct Rpc {
    pipe: File,
    /// `mute` from each `VOICE_SETTINGS_UPDATE` event, oldest first.
    mute_events: Vec<bool>,
}

impl Rpc {
    /// Opens the first Discord IPC pipe and completes the handshake.
    fn connect(client_id: &str) -> Result<Self> {
        for index in 0..10 {
            let path = format!(r"\\.\pipe\discord-ipc-{index}");
            let pipe = match OpenOptions::new().read(true).write(true).open(&path) {
                Ok(pipe) => pipe,
                // Not found, or every instance busy: try the next index.
                Err(_) => continue,
            };
            let mut rpc = Self {
                pipe,
                mute_events: Vec::new(),
            };
            rpc.write_frame(OP_HANDSHAKE, &json!({ "v": 1, "client_id": client_id }))?;
            loop {
                let (op, payload) = rpc.read_frame()?;
                match op {
                    OP_FRAME if payload["evt"] == "READY" => return Ok(rpc),
                    OP_FRAME if payload["evt"] == "ERROR" => {
                        return Err(RpcError::from_value(&payload["data"]).into());
                    }
                    OP_CLOSE => return Err(RpcError::from_value(&payload).into()),
                    OP_PING => rpc.write_frame(OP_PONG, &payload)?,
                    _ => {}
                }
            }
        }
        Err(DiscordNotRunning.into())
    }

    fn write_frame(&mut self, op: u32, payload: &Value) -> Result<()> {
        let body = serde_json::to_vec(payload)?;
        let mut frame = Vec::with_capacity(8 + body.len());
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(&body);
        self.pipe
            .write_all(&frame)
            .context("write to Discord pipe")?;
        Ok(())
    }

    fn read_frame(&mut self) -> Result<(u32, Value)> {
        let mut header = [0_u8; 8];
        self.pipe
            .read_exact(&mut header)
            .context("read from Discord pipe")?;
        let op = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        if len > MAX_FRAME_LEN {
            bail!("Discord sent an oversized frame ({len} bytes)");
        }
        let mut body = vec![0_u8; len];
        self.pipe
            .read_exact(&mut body)
            .context("read from Discord pipe")?;
        Ok((op, serde_json::from_slice(&body).unwrap_or(Value::Null)))
    }

    /// Sends a command and waits for the response with the same nonce.
    fn command(&mut self, cmd: &str, args: Value) -> Result<Value> {
        self.send_command(json!({ "cmd": cmd, "args": args }))
    }

    /// Sends `request` (a command without its nonce) and waits for the
    /// response. Events read meanwhile are kept in `mute_events`.
    fn send_command(&mut self, mut request: Value) -> Result<Value> {
        static NONCE: AtomicU64 = AtomicU64::new(1);
        let nonce = format!(
            "silence-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        );
        request["nonce"] = json!(nonce);
        self.write_frame(OP_FRAME, &request)?;
        loop {
            let (op, payload) = self.read_frame()?;
            match op {
                OP_FRAME if payload["nonce"].as_str() == Some(nonce.as_str()) => {
                    if payload["evt"] == "ERROR" {
                        return Err(RpcError::from_value(&payload["data"]).into());
                    }
                    return Ok(payload["data"].clone());
                }
                OP_PING => self.write_frame(OP_PONG, &payload)?,
                OP_CLOSE => {
                    return Err(anyhow!(RpcError::from_value(&payload))
                        .context("Discord closed the connection"));
                }
                OP_FRAME => self.note_event(&payload),
                _ => {}
            }
        }
    }

    /// Keeps the mute state from a `VOICE_SETTINGS_UPDATE` event.
    fn note_event(&mut self, payload: &Value) {
        if payload["cmd"] == "DISPATCH"
            && payload["evt"] == "VOICE_SETTINGS_UPDATE"
            && let Some(muted) = payload["data"]["mute"].as_bool()
        {
            self.mute_events.push(muted);
        }
    }

    /// Checks the idle connection without blocking: answers pings and
    /// returns false once Discord has gone away.
    fn healthy(&mut self) -> bool {
        use windows::Win32::{Foundation::HANDLE, System::Pipes::PeekNamedPipe};
        loop {
            let mut available = 0_u32;
            let handle = HANDLE(self.pipe.as_raw_handle() as _);
            let peeked = unsafe {
                PeekNamedPipe(
                    handle,
                    None,
                    0,
                    None,
                    Some(&mut available as *mut u32),
                    None,
                )
            };
            if peeked.is_err() {
                return false;
            }
            if available < 8 {
                return true;
            }
            match self.read_frame() {
                Ok((OP_PING, payload)) => {
                    if self.write_frame(OP_PONG, &payload).is_err() {
                        return false;
                    }
                }
                Ok((OP_CLOSE, _)) | Err(_) => return false,
                Ok((OP_FRAME, payload)) => self.note_event(&payload),
                Ok(_) => {}
            }
        }
    }

    fn authenticate(&mut self, access_token: &str) -> Result<String> {
        let data = self.command("AUTHENTICATE", json!({ "access_token": access_token }))?;
        Ok(display_name(&data["user"]))
    }

    fn set_mute(&mut self, muted: bool) -> Result<()> {
        self.command("SET_VOICE_SETTINGS", json!({ "mute": muted }))?;
        Ok(())
    }

    /// Subscribes to Discord's voice settings changes and returns the
    /// current mute state as the baseline. Needs `rpc.voice.read`.
    fn watch_voice_settings(&mut self) -> Result<bool> {
        self.send_command(json!({
            "cmd": "SUBSCRIBE",
            "evt": "VOICE_SETTINGS_UPDATE",
            "args": {},
        }))?;
        let settings = self.command("GET_VOICE_SETTINGS", json!({}))?;
        // Anything that arrived so far is covered by the baseline.
        self.mute_events.clear();
        settings["mute"]
            .as_bool()
            .context("Discord didn't report its mute state")
    }
}

fn display_name(user: &Value) -> String {
    ["global_name", "username"]
        .iter()
        .filter_map(|key| user[*key].as_str())
        .find(|name| !name.is_empty())
        .unwrap_or("Discord user")
        .to_string()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// OAuth token endpoint
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_in: u64,
}

#[derive(Deserialize)]
struct TokenErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: String,
}

fn request_token(
    client_id: &str,
    client_secret: &str,
    params: &[(&str, &str)],
) -> Result<TokenResponse> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create Discord token runtime")?;
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            .build()
            .context("create Discord http client")?;
        let mut form = vec![("client_id", client_id), ("client_secret", client_secret)];
        form.extend_from_slice(params);
        let response = client
            .post(TOKEN_URL)
            .form(&form)
            .send()
            .await
            .context("reach Discord")?;
        let status = response.status();
        let body = response.text().await.context("read Discord response")?;
        if status.is_client_error() {
            let reason = serde_json::from_str::<TokenErrorBody>(&body)
                .ok()
                .map(
                    |err| match (err.error.is_empty(), err.error_description.is_empty()) {
                        (false, false) => format!("{}: {}", err.error, err.error_description),
                        (false, true) => err.error,
                        _ => format!("HTTP {status}"),
                    },
                )
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(TokenRejected(reason).into());
        }
        if !status.is_success() {
            bail!("Discord token request failed with HTTP {status}");
        }
        serde_json::from_str(&body).context("parse Discord token response")
    })
}

fn exchange_code(client_id: &str, client_secret: &str, code: &str) -> Result<TokenResponse> {
    let with_redirect = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", REDIRECT_URI),
    ];
    match request_token(client_id, client_secret, &with_redirect) {
        Ok(token) => Ok(token),
        // RPC-issued codes have no redirect; some apps reject one that isn't
        // registered, so retry without it before giving up.
        Err(first) => request_token(
            client_id,
            client_secret,
            &[("grant_type", "authorization_code"), ("code", code)],
        )
        .map_err(|_| first),
    }
}

/// Exchanges the refresh token and saves the new tokens.
fn refresh(auth: &mut DiscordAuth) -> Result<()> {
    if auth.refresh_token.is_empty() {
        return Err(TokenRejected("no refresh token".into()).into());
    }
    let token = request_token(
        &auth.client_id,
        &auth.client_secret,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", auth.refresh_token.as_str()),
        ],
    )?;
    auth.access_token = token.access_token;
    if !token.refresh_token.is_empty() {
        auth.refresh_token = token.refresh_token;
    }
    auth.expires_at = unix_now() + token.expires_in;
    save_auth(auth)
}

/// Asks Discord to invalidate a token.
fn revoke(auth: &DiscordAuth, token: &str, hint: &str) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create Discord token runtime")?;
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            .build()
            .context("create Discord http client")?;
        let response = client
            .post(REVOKE_URL)
            .form(&[
                ("client_id", auth.client_id.as_str()),
                ("client_secret", auth.client_secret.as_str()),
                ("token", token),
                ("token_type_hint", hint),
            ])
            .send()
            .await
            .context("reach Discord")?;
        anyhow::ensure!(
            response.status().is_success(),
            "Discord answered HTTP {}",
            response.status()
        );
        Ok(())
    })
}

/// Revokes the tokens with Discord, then deletes the local credentials.
/// Returns false when Discord couldn't be told; the local copy is removed
/// anyway, and the app can still be removed under Discord's Authorized Apps.
pub fn sign_out() -> Result<bool> {
    let mut revoked = true;
    if let Some(auth) = load_auth() {
        for (token, hint) in [
            (auth.refresh_token.as_str(), "refresh_token"),
            (auth.access_token.as_str(), "access_token"),
        ] {
            if token.is_empty() {
                continue;
            }
            if let Err(err) = revoke(&auth, token, hint) {
                crate::log!("revoking the Discord {hint} failed: {err:#}");
                revoked = false;
            }
        }
    }
    forget_auth()?;
    Ok(revoked)
}

// ---------------------------------------------------------------------------
// Authorization (setup wizard)
// ---------------------------------------------------------------------------

/// Runs the one-time authorization. Blocks until the user answers Discord's
/// approval popup, so call it off the UI thread. Returns the display name.
pub fn authorize(client_id: &str, client_secret: &str) -> Result<String> {
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();
    if client_id.is_empty() || client_secret.is_empty() {
        bail!("Enter the Client ID and Client Secret first.");
    }
    let mut rpc = Rpc::connect(client_id)?;
    let data = rpc.command(
        "AUTHORIZE",
        json!({ "client_id": client_id, "scopes": SCOPES }),
    )?;
    let code = data["code"]
        .as_str()
        .context("Discord didn't return an authorization code")?;
    let token = exchange_code(client_id, client_secret, code)?;
    let username = rpc.authenticate(&token.access_token)?;
    save_auth(&DiscordAuth {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at: unix_now() + token.expires_in,
        username: username.clone(),
    })?;
    Ok(username)
}

// ---------------------------------------------------------------------------
// Sync worker (tray)
// ---------------------------------------------------------------------------

enum Message {
    Muted(bool),
    Settings(DiscordSettings),
}

static WORKER: OnceCell<flume::Sender<Message>> = OnceCell::new();

type StatusCallback = Box<dyn Fn(LinkStatus) + Send>;
type MuteCallback = Box<dyn Fn(bool) + Send>;

/// Starts the sync worker; later calls are ignored. `on_status` runs on the
/// worker thread whenever the connection state changes. With two-way sync,
/// `on_discord_mute` runs there when the user mutes or unmutes in Discord and
/// the mic should follow.
pub fn start(
    settings: DiscordSettings,
    muted: bool,
    on_status: StatusCallback,
    on_discord_mute: MuteCallback,
) {
    let (sender, receiver) = flume::unbounded();
    if WORKER.set(sender).is_err() {
        return;
    }
    let spawned = thread::Builder::new()
        .name("discord-sync".into())
        .spawn(move || Worker::new(settings, muted, on_status, on_discord_mute).run(receiver));
    if let Err(err) = spawned {
        crate::log!("failed to start Discord sync: {err:#}");
    }
}

/// Reports a mute change. A no-op unless the worker is running.
pub fn notify_mute(muted: bool) {
    if let Some(sender) = WORKER.get() {
        let _ = sender.send(Message::Muted(muted));
    }
}

/// Applies changed settings. A no-op unless the worker is running.
pub fn apply_settings(settings: &DiscordSettings) {
    if let Some(sender) = WORKER.get() {
        let _ = sender.send(Message::Settings(settings.clone()));
    }
}

struct Worker {
    settings: DiscordSettings,
    /// The mic state Discord should show.
    desired: bool,
    /// What this connection last told Discord; `None` forces a send.
    sent: Option<bool>,
    /// Discord's mute state as last seen (two-way sync only); `None` until
    /// the baseline is read after connecting.
    discord: Option<bool>,
    /// Why Discord's mute state can't be watched (two-way sync only).
    watch_error: Option<String>,
    rpc: Option<Rpc>,
    auth: Option<DiscordAuth>,
    /// Modification time of the auth file as last loaded or written.
    auth_stamp: Option<SystemTime>,
    auth_loaded: bool,
    /// Set when only the user can fix things; cleared by new settings or auth.
    blocked: bool,
    retry_at: Instant,
    status: Option<LinkStatus>,
    /// Display name from the current connection.
    username: String,
    on_status: StatusCallback,
    on_discord_mute: MuteCallback,
}

impl Worker {
    fn new(
        mut settings: DiscordSettings,
        muted: bool,
        on_status: StatusCallback,
        on_discord_mute: MuteCallback,
    ) -> Self {
        settings.normalize();
        Self {
            settings,
            desired: muted,
            sent: None,
            discord: None,
            watch_error: None,
            rpc: None,
            auth: None,
            auth_stamp: None,
            auth_loaded: false,
            blocked: false,
            retry_at: Instant::now(),
            status: None,
            username: String::new(),
            on_status,
            on_discord_mute,
        }
    }

    fn run(mut self, receiver: flume::Receiver<Message>) {
        loop {
            // Discord's events arrive on the pipe, which can't wake the
            // channel, so check it often while they matter.
            let watching = self.rpc.is_some() && self.discord.is_some();
            let timeout = if watching {
                EVENT_POLL_INTERVAL
            } else {
                POLL_INTERVAL
            };
            match receiver.recv_timeout(timeout) {
                Ok(message) => self.handle(message),
                Err(flume::RecvTimeoutError::Timeout) => {}
                Err(flume::RecvTimeoutError::Disconnected) => return,
            }
            // Coalesce bursts so Discord only gets the latest state.
            for message in receiver.try_iter() {
                self.handle(message);
            }
            self.step();
        }
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::Muted(muted) => self.desired = muted,
            Message::Settings(mut settings) => {
                settings.normalize();
                if settings != self.settings {
                    self.settings = settings;
                    self.rpc = None;
                    self.blocked = false;
                    self.retry_at = Instant::now();
                }
            }
        }
    }

    fn set_status(&mut self, state: LinkState, detail: impl Into<String>) {
        let status = LinkStatus {
            state,
            detail: detail.into(),
        };
        if self.status.as_ref() != Some(&status) {
            (self.on_status)(status.clone());
            self.status = Some(status);
        }
    }

    /// Connected, unless two-way sync couldn't start.
    fn set_connected(&mut self) {
        match self.watch_error.clone() {
            Some(problem) => self.set_status(LinkState::NeedsAttention, problem),
            None => {
                let username = self.username.clone();
                self.set_status(LinkState::Connected, username);
            }
        }
    }

    /// Acts on mute changes Discord reported since the last call. A change
    /// counts only when it differs from Discord's last known state, so the
    /// echo of our own `SET_VOICE_SETTINGS` is ignored.
    fn handle_discord_events(&mut self) {
        if let Some(rpc) = self.rpc.as_mut() {
            let events = std::mem::take(&mut rpc.mute_events);
            self.apply_discord_events(events);
        }
    }

    fn apply_discord_events(&mut self, events: Vec<bool>) {
        for muted in events {
            let Some(known) = self.discord else {
                continue;
            };
            self.discord = Some(muted);
            if known == muted || muted == self.desired {
                continue;
            }
            crate::log!(
                "Discord was {} by hand; setting the mic to match",
                if muted { "muted" } else { "unmuted" }
            );
            // The mic change comes back through `notify_mute` with the same
            // value, which then needs no send.
            self.desired = muted;
            self.sent = Some(muted);
            (self.on_discord_mute)(muted);
        }
    }

    fn reload_auth_if_changed(&mut self) {
        let stamp = auth_modified();
        if self.auth_loaded && stamp == self.auth_stamp {
            return;
        }
        self.auth_loaded = true;
        self.auth_stamp = stamp;
        self.auth = load_auth();
        self.rpc = None;
        self.blocked = false;
        self.retry_at = Instant::now();
    }

    fn step(&mut self) {
        if !self.settings.enabled || self.settings.client_id.is_empty() {
            self.rpc = None;
            self.set_status(LinkState::Off, "");
            return;
        }
        self.reload_auth_if_changed();
        let authorized = self
            .auth
            .as_ref()
            .is_some_and(|auth| auth.authorized_for(&self.settings.client_id));
        if !authorized {
            self.rpc = None;
            self.set_status(LinkState::NotAuthorized, "");
            return;
        }
        if self.blocked {
            return;
        }
        if let Some(rpc) = self.rpc.as_mut()
            && !rpc.healthy()
        {
            self.rpc = None;
        }
        self.handle_discord_events();

        // One retry covers a connection Discord dropped since the last check.
        for _ in 0..2 {
            if self.rpc.is_none() {
                if Instant::now() < self.retry_at {
                    return;
                }
                if let Err(err) = self.connect() {
                    self.connect_failed(err);
                    return;
                }
            }
            if self.sent == Some(self.desired) {
                return;
            }
            let desired = self.desired;
            let Some(rpc) = self.rpc.as_mut() else {
                return;
            };
            match rpc.set_mute(desired) {
                Ok(()) => {
                    // Events read during the command predate it.
                    self.handle_discord_events();
                    if self.discord.is_some() {
                        self.discord = Some(desired);
                    }
                    self.sent = Some(desired);
                    self.set_connected();
                    return;
                }
                // Discord answered but refused (e.g. a missing scope): the
                // connection is fine, so don't reconnect in a loop.
                Err(err) if rpc_error(&err).is_some() => {
                    crate::log!("Discord refused the mute change: {err:#}");
                    self.sent = Some(desired);
                    self.set_status(LinkState::NeedsAttention, describe_error(&err));
                    return;
                }
                Err(err) => {
                    crate::log!("Discord mute sync failed: {err:#}");
                    self.rpc = None;
                }
            }
        }
    }

    fn connect(&mut self) -> Result<()> {
        let mut auth = self.auth.clone().context("Discord isn't authorized")?;
        let mut rpc = Rpc::connect(&auth.client_id)?;
        if auth.expires_at <= unix_now() + REFRESH_MARGIN_SECS {
            self.refresh(&mut auth)?;
        }
        let username = match rpc.authenticate(&auth.access_token) {
            Ok(username) => username,
            Err(err) if rpc_error(&err).is_some() => {
                // Revoked or expired early: a fresh token usually fixes it.
                self.refresh(&mut auth)?;
                rpc.authenticate(&auth.access_token)?
            }
            Err(err) => return Err(err),
        };
        self.discord = None;
        self.watch_error = None;
        if self.settings.two_way {
            match rpc.watch_voice_settings() {
                Ok(muted) => self.discord = Some(muted),
                // Usually an authorization from before two-way sync existed,
                // without `rpc.voice.read`. Mic to Discord still works.
                Err(err) if rpc_error(&err).is_some() => {
                    crate::log!("can't watch Discord's mute state: {err:#}");
                    self.watch_error = Some(
                        "Discord didn't share its mute state. Use Set up again… and authorize                         once more so muting in Discord can mute the mic."
                            .into(),
                    );
                }
                Err(err) => return Err(err),
            }
        }
        self.rpc = Some(rpc);
        // Push a muted mic right away, but never unmute on connect.
        self.sent = (!self.desired).then_some(false);
        self.username = username;
        self.set_connected();
        Ok(())
    }

    fn refresh(&mut self, auth: &mut DiscordAuth) -> Result<()> {
        refresh(auth)?;
        self.auth = Some(auth.clone());
        // Our own write must not look like a new authorization.
        self.auth_stamp = auth_modified();
        Ok(())
    }

    fn connect_failed(&mut self, err: anyhow::Error) {
        self.rpc = None;
        if is_not_running(&err) {
            self.retry_at = Instant::now() + POLL_INTERVAL;
            self.set_status(LinkState::DiscordNotRunning, "");
            return;
        }
        crate::log!("Discord connection failed: {err:#}");
        let needs_user = err
            .chain()
            .any(|cause| cause.downcast_ref::<TokenRejected>().is_some())
            || rpc_error(&err).is_some();
        if needs_user {
            self.blocked = true;
            self.set_status(LinkState::NeedsAttention, describe_error(&err));
        } else {
            self.retry_at = Instant::now() + Duration::from_secs(15);
            self.set_status(LinkState::Retrying, describe_error(&err));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_prefers_global_name() {
        let user = json!({ "username": "handle", "global_name": "Shown" });
        assert_eq!(display_name(&user), "Shown");
        let user = json!({ "username": "handle", "global_name": null });
        assert_eq!(display_name(&user), "handle");
        assert_eq!(display_name(&Value::Null), "Discord user");
    }

    #[test]
    fn auth_is_tied_to_client_id() {
        let auth = DiscordAuth {
            client_id: "123".into(),
            access_token: "token".into(),
            ..Default::default()
        };
        assert!(auth.authorized_for(" 123 "));
        assert!(!auth.authorized_for("456"));
        assert!(!DiscordAuth::default().authorized_for(""));
    }

    /// A worker in two-way sync that has read Discord's baseline, plus the
    /// mic changes it asked for.
    fn two_way_worker(
        mic_muted: bool,
        discord_muted: bool,
    ) -> (Worker, std::sync::Arc<std::sync::Mutex<Vec<bool>>>) {
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = asked.clone();
        let mut worker = Worker::new(
            DiscordSettings {
                enabled: true,
                client_id: "1".into(),
                two_way: true,
            },
            mic_muted,
            Box::new(|_| {}),
            Box::new(move |muted| sink.lock().unwrap().push(muted)),
        );
        worker.discord = Some(discord_muted);
        worker.sent = Some(mic_muted);
        (worker, asked)
    }

    #[test]
    fn discord_mute_by_hand_mutes_the_mic() {
        let (mut worker, asked) = two_way_worker(false, false);
        worker.apply_discord_events(vec![true]);
        assert_eq!(*asked.lock().unwrap(), vec![true]);
        assert!(worker.desired);
        // The mic change comes back and needs no send.
        assert_eq!(worker.sent, Some(true));

        worker.apply_discord_events(vec![false]);
        assert_eq!(*asked.lock().unwrap(), vec![true, false]);
    }

    #[test]
    fn echo_of_our_own_change_is_ignored() {
        // Discord confirms what it already had.
        let (mut worker, asked) = two_way_worker(false, false);
        worker.apply_discord_events(vec![false]);
        assert!(asked.lock().unwrap().is_empty());

        // Discord already knew about our mute; the mic was unmuted since.
        let (mut worker, asked) = two_way_worker(false, true);
        worker.apply_discord_events(vec![true, true]);
        assert!(asked.lock().unwrap().is_empty());
        assert!(!worker.desired);
    }

    #[test]
    fn no_baseline_means_no_mic_changes() {
        let (mut worker, asked) = two_way_worker(false, false);
        worker.discord = None;
        worker.apply_discord_events(vec![true]);
        assert!(asked.lock().unwrap().is_empty());
        assert!(!worker.desired);
    }

    #[test]
    fn dpapi_round_trip() {
        let secret = b"{\"client_secret\":\"s3cr3t\"}";
        let protected = dpapi::protect(secret).unwrap();
        assert_ne!(protected.as_slice(), secret.as_slice());
        assert_eq!(dpapi::unprotect(&protected).unwrap(), secret);
    }

    /// Talks to the local Discord client; run with `cargo test -- --ignored`.
    /// A made-up Client ID exercises the pipe framing and the handshake
    /// error path without touching the account.
    #[test]
    #[ignore]
    fn live_handshake_rejects_unknown_client_id() {
        let err = Rpc::connect("1").err().expect("handshake should fail");
        println!("{err:#} -> {}", describe_error(&err));
        assert!(
            !is_not_running(&err),
            "Discord must be running for this test"
        );
        assert!(
            rpc_error(&err).is_some(),
            "expected an RPC error, got {err:#}"
        );
    }
}
