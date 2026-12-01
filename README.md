# Discord Mute Sync

A small Windows tray app that mutes you in Discord whenever your microphone is
muted in Windows, and unmutes you when it's unmuted. Discord then shows its
muted icon and plays its mute sound, which makes a handy second confirmation.

It watches the Windows mute flag itself, so it works with anything that sets
it: [silence!](https://github.com/vertopolkaLF/silence) or another mute app,
the Windows sound settings, or a headset mute button that reports to Windows.
It doesn't depend on any of them, so they can update freely.

## Setup

1. Run `discord-mute-sync.exe`. The setup window opens on first run (later:
   tray icon > **Set up again…**).
2. In the [Discord Developer Portal](https://discord.com/developers/applications)
   (the window has an **Open Developer Portal** button), click
   **New Application** (any name).
3. Open **OAuth2**: copy the **Client ID**, click **Reset Secret** and copy the
   **Client Secret**, and under **Redirects** add `http://localhost` (the
   window's **Copy** button copies it). Save.
4. Paste both into the setup window, click **Authorize**, and approve the
   request that pops up in Discord. To change only the Client ID later, leave
   the secret field empty and the saved secret is kept.

Discord only lets apps you own control your voice settings, which is why each
user creates their own application. It's free and only takes a minute.

## Tray menu

The icon is a dot: **green** when connected, **red with a slash** when your mic
is muted, **amber** when something needs attention, **gray** when paused or
not connected. Hover it for details.

- **Sync mute to Discord**: pause or resume.
- **Muting in Discord mutes the mic**: two-way sync, off by default. When on,
  clicking mute or unmute in Discord also mutes or unmutes your microphone in
  Windows. If you authorized before this option existed, use **Set up
  again…** and authorize once more (it needs the `rpc.voice.read` scope); until
  then the icon turns amber and only mic-to-Discord sync works.
- **Microphone**: follow the Windows default microphone, or pick one.
- **Start with Windows**: turned on at first run.
- **Set up again…** / **Sign out of Discord**: sign-out also asks Discord to
  revoke the app's access.
- **Open data folder**: config, encrypted credentials and `log.txt`.
- **Check for updates**: shows the version you have. When a newer one exists
  it becomes **Install update vX…**, which downloads it, swaps it in, and
  restarts the app.
- **Check for updates automatically**: on by default. Checks 30 seconds
  after start and every 12 hours, and shows a notification when an update
  is ready. Nothing installs without asking you.

## How it behaves

- When it first connects to Discord it only pushes a *mute*, so starting up
  never unmutes you if you muted yourself in Discord on purpose. After that,
  mute and unmute both mirror.
- If Discord isn't running it waits and connects when it starts, and it
  reconnects by itself after Discord restarts. Tokens refresh automatically.
- By default it's one-way: muting in Discord does not mute your microphone.
  Turn on **Muting in Discord mutes the mic** for two-way sync. Only changes
  you make in Discord after it connects are copied; starting the app never
  changes your mic. Only Discord's mute is copied, not deafen.

## Privacy and safety

- It talks to the Discord app on your PC through Discord's local RPC pipe and
  to `discord.com` over HTTPS for sign-in and token refresh. To check for
  updates it asks GitHub (`api.github.com`) for the latest release, and it
  downloads from GitHub only when you choose to install. Nothing else.
- It never sees your Discord password or account token. It asks for the
  `rpc`, `rpc.voice.read` and `rpc.voice.write` scopes, the narrowest Discord
  offers for voice control. Those let an app control the local Discord client
  more broadly than mute (for example switching voice channels); this app only
  ever sends mute, and only reads your voice settings for two-way sync.
- The Client Secret and tokens are stored in `%APPDATA%\DiscordMuteSync\auth.bin`,
  encrypted for your Windows user with DPAPI.

## Build

```powershell
cargo build --release
# target\release\discord-mute-sync.exe
```

Tests: `cargo test`. With Discord running and a microphone plugged in,
`cargo test -- --ignored` also checks the Discord pipe (using a made-up Client
ID, so nothing changes in your account) and reads, never changes, the mic mute.

## Releasing

Commit your changes, then:

```powershell
.\scripts\release.ps1            # 0.1.0 -> 0.1.1
.\scripts\release.ps1 minor      # 0.1.0 -> 0.2.0
.\scripts\release.ps1 -DryRun    # test and build only, publish nothing
```

It bumps the version in `Cargo.toml`, runs the tests, builds, commits
`Release vX.Y.Z`, tags it, pushes, and creates the GitHub release with the
exe attached (notes are generated from the commits unless you pass
`-Notes`). Running copies of the app then offer the update. It needs the
GitHub CLI (`gh`) logged in, and the repo has to be public for the app to
see releases. Use `-IncludeChanges` to commit uncommitted work as part of
the release.

## Uninstall

Turn off **Start with Windows** (or delete the `DiscordMuteSync` value under
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`), choose **Sign out of
Discord**, quit, and delete `%APPDATA%\DiscordMuteSync`.
