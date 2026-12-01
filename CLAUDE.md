# CLAUDE.md

Discord Mute Sync is a small Windows tray app that mirrors the Windows microphone
mute flag into Discord through Discord's local RPC (and, opt-in, Discord's mute
back onto the mic). It is standalone on purpose:
it started as a feature inside silence! (https://github.com/vertopolkaLF/silence),
was moved out so silence! can take official updates freely, and must never
depend on silence! or any other mute app. It reads the Windows endpoint mute
flag, so anything that sets that flag works.

README.md is the user-facing doc (setup, tray menu, privacy, uninstall). Keep
it in sync when behavior changes.

## Commands

```powershell
cargo build --release            # target\release\discord-mute-sync.exe (~24 MB, mostly GPUI)
cargo test                       # unit tests, no hardware or Discord needed
cargo test -- --include-ignored  # + live tests: needs Discord running and a mic plugged in
cargo fmt
```

Builds should stay warning-free. Rust edition 2024, `windows`/`windows-core`
0.58 (crate API forms for that version, e.g. `Option<*mut T>` params).
The setup UI uses `gpui-kit` 0.11 (GPUI as the `gpui-pre` crates, plus
gpui-component). Import it as `gpui_kit::*`; `StyledExt` (font weights) and
`prelude::FluentBuilder` (`.when`) need explicit imports. A clean release
build takes several minutes because of GPUI.
Cargo.lock was seeded from silence!'s lock so versions match a known-good set.

## Layout

| File | Role |
|---|---|
| `src/main.rs` | `windows_subsystem = "windows"`, per-monitor DPI v2; `--setup` → `setup::run()`, else `tray::run()`; fatal errors go to the log |
| `src/tray.rs` | Hidden window + `Shell_NotifyIconW` tray icon, menu, message loop. Owns the `MicWatcher`. Procedurally drawn icon (`draw_icon`) |
| `src/audio.rs` | Core Audio: `MicWatcher` binds one capture endpoint (chosen id, else default eConsole capture), `set_muted` for two-way sync, `devices()` for the menu. COM callbacks only `PostMessage` to the tray window |
| `src/discord.rs` | Discord RPC client, OAuth token exchange/refresh/revoke, DPAPI-protected `auth.bin`, background worker, `describe_error` |
| `src/setup.rs` | GPUI setup window (via `gpui-kit`: inputs, buttons, theme that follows system light/dark). Client ID + masked Client Secret (empty keeps the saved one), runs `discord::authorize` on its own thread, saves config, hands over to the tray. A second `--setup` focuses the open window by its title |
| `src/update.rs` | Update check against GitHub's `releases/latest` for `REPO` (`rroig7/discord-mute-sync`), self-install (download `.new`, rename running exe to `.old`, move new in place), `restart` with `--wait-for <pid>`, `.old` cleanup at tray start |
| `scripts/release.ps1` | Bump version in `Cargo.toml`, test, build, commit `Release vX`, tag, push, `gh release create` with the exe. `-DryRun`, `-Version`, `minor`/`major`, `-Notes`, `-IncludeChanges`. Honors `CARGO_TARGET_DIR` |
| `src/config.rs` | `config.json` (`enabled`, `client_id`, `device_id`, `two_way`, `check_updates`), `%APPDATA%\DiscordMuteSync`, HKCU `Run` value `DiscordMuteSync` |
| `build.rs` | Procedurally draws the app icon (mic + sync badge on an indigo tile, original art, not Discord's logo), writes a multi-size `.ico` to `OUT_DIR`, embeds it as icon resource 1 via `embed-resource` (needs `rc.exe` from the Windows SDK). GPUI loads resource 1 for the setup window |
| `src/log.rs` | `log!` macro → `log.txt`, rotates to `log.old.txt` past 512 KB |

Data dir: `%APPDATA%\DiscordMuteSync\` → `config.json`, `auth.bin`, `log.txt`.

## How it fits together

- **Threads.** The tray thread runs the Win32 message loop and all audio work.
  The Discord worker is a separate thread fed by a `flume` channel
  (`notify_mute`, `apply_settings`); it coalesces bursts and polls every 3 s.
  Status flows back via the `on_status` callback, which posts `WM_LINK_STATUS`
  to the tray window. The tray's `App` lives in a `thread_local` (`with_app`
  uses `try_borrow_mut` so re-entrant window messages can't panic).
- **Messages.** `WM_APP+1` mic mute changed, `WM_APP+2` devices changed,
  `WM_APP+10` tray icon, `WM_APP+11` link status, `WM_APP+12` `WM_RELOAD`
  (setup tells a running tray to reload config), `WM_APP+13` update check or
  install finished (results queued in `UPDATE_EVENTS`), `WM_APP+14` Discord
  was muted/unmuted by hand (value in `DISCORD_MUTE`). `TaskbarCreated`
  re-adds the icon. Timers: 1 = automatic update check (30 s after start,
  then every 12 h), 2 = retry update events if the app state was busy,
  3 = retry a Discord mute if the app state was busy.
- **Single instance.** Named mutexes `DiscordMuteSyncTray` and
  `DiscordMuteSyncSetup`. Setup finds the tray window by class name
  `DiscordMuteSyncTray`; if none, it spawns the exe.
- **Updates.** Releases are tags `vX.Y.Z` with `discord-mute-sync.exe`
  attached; the app compares the tag with `CARGO_PKG_VERSION`. Anything
  that shows a message box (install prompt, check results) runs outside
  `with_app`. After installing, the tray starts the new exe with
  `--wait-for <pid>` and exits; the new one waits for that pid so the
  single-instance mutex is free. The repo must be public, because the app
  checks without a token and must never ship one.
- **Auth handoff.** The worker reloads `auth.bin` whenever its mtime changes,
  so the setup process can write new tokens and the running tray picks them up.
- **First run.** Saves a default config, turns on Start with Windows (pointing
  at the exe's *current* path), and opens setup if no Client ID is set.

## Discord protocol notes

- Pipe `\\.\pipe\discord-ipc-0..9`. Frame = opcode `u32` LE + length `u32` LE +
  JSON. Ops: 0 handshake, 1 frame, 2 close, 3 ping, 4 pong. Max frame 1 MB.
  Synchronous pipe I/O on the worker; `PeekNamedPipe` for health checks.
- Handshake `{"v":1,"client_id":…}` → `READY`. Then `AUTHORIZE` (scopes `rpc`,
  `rpc.voice.read`, `rpc.voice.write`; the user approves a popup in Discord) →
  code → POST `https://discord.com/api/v10/oauth2/token` → `AUTHENTICATE` →
  `SET_VOICE_SETTINGS {mute}`.
- Two-way sync: after `AUTHENTICATE`, `SUBSCRIBE` (`evt`
  `VOICE_SETTINGS_UPDATE`, top level, not in `args`) + `GET_VOICE_SETTINGS`
  for a baseline. Events (`cmd` `DISPATCH`) are collected by every pipe read
  into `Rpc::mute_events`; the worker polls the pipe every 100 ms while
  watching. Tokens from before `rpc.voice.read` was added fail the subscribe
  with an RPC error → NeedsAttention telling the user to authorize again, while
  mic → Discord keeps working.
- The token exchange sends `redirect_uri=http://localhost` first and retries
  without it. Users are told to add that redirect in the Developer Portal.
- Error codes mapped by `describe_error`: 4000 invalid client id,
  5000 OAuth2 error, 4009 invalid token. A token rejected by `AUTHENTICATE`
  triggers one refresh + retry.
- Sign-out revokes the tokens at `/oauth2/token/revoke`, then deletes `auth.bin`.
- Each user creates their *own* Discord application (Discord only lets
  app owners/testers use `rpc.voice.write`). Never ship or hard-code a Client
  ID or secret.

## Behavior rules (intentional, keep them)

- **Never unmute on connect.** On (re)connect, a muted mic is pushed
  immediately, but an unmuted mic is *not* sent (`sent = Some(false)`), so
  starting the app never undoes a manual Discord mute. After that, mute and
  unmute both mirror.
- **One-way by default.** Discord mute changes the Windows mic only when
  `two_way` is on (tray: "Muting in Discord mutes the mic"). Even then, only
  *changes* after connecting count (`Worker::discord` holds Discord's last
  known state; an event equal to it, like the echo of our own
  `SET_VOICE_SETTINGS`, is ignored), so connecting never touches the mic.
  Only `mute` is mirrored, not `deaf`.
- If Discord refuses a command (RPC error), mark it sent and show
  NeedsAttention. Don't reconnect in a loop.
- `LinkState`: Off, NotAuthorized, DiscordNotRunning, Connected,
  NeedsAttention, Retrying. Icon: green connected, red + slash when muted,
  amber needs attention, gray off/not connected.

## Security / privacy

- Client secret and tokens live only in `auth.bin`, encrypted with DPAPI
  (`CryptProtectData`, current user, `CRYPTPROTECT_UI_FORBIDDEN`).
  `DiscordAuth` deliberately has no `Debug`. Never log secrets or tokens.
- Network: only the local Discord pipe, `discord.com` over HTTPS, and
  GitHub (`api.github.com` for the update check, GitHub's release download
  hosts for installing). `reqwest` + native-tls.

## Testing rules

- Don't change the user's real mic mute state or real config while testing.
  The live audio test only *reads* the mute flag; two-way logic is unit-tested
  through `Worker::apply_discord_events` without touching the mic. The live Discord test uses a
  made-up Client ID, so it never touches the account.
- To run the tray in isolation, point `APPDATA` at a temp folder. Clean up
  afterward, and don't leave a `Run` registry entry behind.
- For screenshots of the app's own windows, use `PrintWindow` on the window
  handle. Never capture the whole screen; other windows may hold private content.

## Status

- Everything builds and tests pass. Not yet verified end to end: the real
  authorize → mute flow with a user-owned Discord application (in particular,
  whether `redirect_uri` is required; there's a fallback for both), and
  two-way sync against real Discord (event shape, whether deafening also
  flips `mute`).
- Repo: `rroig7/discord-mute-sync` (was private; the user chose to make it
  public so update checks work). Releases come from `scripts/release.ps1`.
  Not yet verified end to end: installing an update from a real release.
  The exe is unsigned, so SmartScreen warns on first launch.
- Commit or push only when the user asks.
