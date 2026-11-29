//! The setup window (`--setup`): explains the Discord application, collects
//! the Client ID and Client Secret, and runs the authorization. Built with
//! GPUI (through gpui-kit, which adds the text inputs and buttons).
use crate::{config, discord, tray};
use anyhow::Result;
use gpui_kit::{
    component::{
        ActiveTheme, Disableable, Sizable, StyledExt, Theme,
        button::{Button, ButtonVariants},
        h_flex,
        input::{Input, InputEvent, InputState},
        v_flex,
    },
    prelude::FluentBuilder,
    *,
};
use std::process::Command;
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WPARAM},
        System::Threading::CreateMutexW,
        UI::WindowsAndMessaging::{
            FindWindowW, IsIconic, PostMessageW, SW_RESTORE, SetForegroundWindow, ShowWindow,
        },
    },
    core::{HSTRING, PCWSTR, w},
};

const TITLE: &str = "Discord Mute Sync setup";

fn looks_like_client_id(value: &str) -> bool {
    (15..=21).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

fn mask(value: &str) -> String {
    let tail: String = value
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("****{tail}")
}

/// The saved Client Secret, if `auth.bin` holds one for this Client ID.
fn saved_secret(client_id: &str) -> Option<String> {
    discord::load_auth()
        .filter(|auth| auth.client_id == client_id && !auth.client_secret.is_empty())
        .map(|auth| auth.client_secret)
}

fn secret_placeholder(client_id: &str) -> String {
    match saved_secret(client_id.trim()) {
        Some(saved) => format!("Saved ({}). Leave empty to keep it", mask(&saved)),
        None => "Paste the Client Secret".into(),
    }
}

/// Tells a running tray to reload, or starts one.
fn hand_over_to_tray() {
    if let Some(hwnd) = tray::find_window() {
        unsafe {
            let _ = PostMessageW(hwnd, tray::WM_RELOAD, WPARAM(0), LPARAM(0));
        }
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe).spawn();
    }
}

/// Brings an already open setup window to the front.
fn focus_existing_window() {
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), &HSTRING::from(TITLE)) {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

enum Phase {
    Editing,
    Authorizing,
    Failed(String),
    Done(String),
}

struct SetupView {
    client_id: Entity<InputState>,
    secret: Entity<InputState>,
    phase: Phase,
    copied: bool,
    _subscriptions: Vec<Subscription>,
}

impl SetupView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let current = config::load().client_id;
        let placeholder = secret_placeholder(&current);
        let client_id = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("A long number, like 1234567890123456789")
                .default_value(current)
        });
        let secret = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(placeholder)
        });

        let subscriptions = vec![
            cx.subscribe_in(
                &client_id,
                window,
                |this, state, event, window, cx| match event {
                    InputEvent::Change => {
                        let placeholder = secret_placeholder(&state.read(cx).value());
                        this.secret.update(cx, |secret, cx| {
                            secret.set_placeholder(placeholder, window, cx)
                        });
                        this.edited(cx);
                    }
                    InputEvent::PressEnter { .. } => this.secret.update(cx, |secret, cx| {
                        secret.focus(window, cx);
                    }),
                    _ => {}
                },
            ),
            cx.subscribe_in(&secret, window, |this, _, event, window, cx| match event {
                InputEvent::Change => this.edited(cx),
                InputEvent::PressEnter { .. } => this.authorize(window, cx),
                _ => {}
            }),
        ];

        let focus = if config::load().client_id.is_empty() {
            &client_id
        } else {
            &secret
        };
        focus.update(cx, |input, cx| input.focus(window, cx));

        Self {
            client_id,
            secret,
            phase: Phase::Editing,
            copied: false,
            _subscriptions: subscriptions,
        }
    }

    /// Clears an old error once the user starts fixing it.
    fn edited(&mut self, cx: &mut Context<Self>) {
        if matches!(self.phase, Phase::Failed(_)) {
            self.phase = Phase::Editing;
            cx.notify();
        }
    }

    fn authorize(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.phase, Phase::Authorizing | Phase::Done(_)) {
            return;
        }
        let client_id = self.client_id.read(cx).value().trim().to_string();
        let entered = self.secret.read(cx).value().trim().to_string();
        if client_id.is_empty() {
            self.phase = Phase::Failed("Enter the Client ID first.".into());
            cx.notify();
            return;
        }
        let Some(secret) = Some(entered)
            .filter(|s| !s.is_empty())
            .or_else(|| saved_secret(&client_id))
        else {
            self.phase = Phase::Failed("Enter the Client Secret first.".into());
            cx.notify();
            return;
        };

        self.phase = Phase::Authorizing;
        cx.notify();

        // `authorize` blocks until the user answers Discord's popup, so it
        // gets its own thread rather than one of GPUI's pool threads.
        let (sender, receiver) = flume::bounded(1);
        let id = client_id.clone();
        std::thread::spawn(move || {
            let result = discord::authorize(&id, &secret).map_err(|err| {
                crate::log!("authorization failed: {err:#}");
                discord::describe_error(&err)
            });
            let _ = sender.send(result);
        });
        cx.spawn(async move |this, cx| {
            let result = receiver
                .recv_async()
                .await
                .unwrap_or_else(|_| Err("Authorization stopped unexpectedly.".into()));
            let _ = this.update(cx, |this, cx| this.finish(client_id, result, cx));
        })
        .detach();
    }

    fn finish(
        &mut self,
        client_id: String,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        let mut config = config::load();
        config.client_id = client_id;
        self.phase = match result {
            Ok(username) => {
                config.enabled = true;
                match config::save(&config) {
                    Ok(()) => {
                        hand_over_to_tray();
                        Phase::Done(username)
                    }
                    Err(err) => {
                        crate::log!("failed to save config: {err:#}");
                        Phase::Failed(format!(
                            "Signed in, but saving the settings failed: {err:#}"
                        ))
                    }
                }
            }
            Err(message) => {
                // Remember the Client ID so the next attempt starts with it.
                let _ = config::save(&config);
                Phase::Failed(message)
            }
        };
        cx.notify();
    }

    fn copy_redirect(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(discord::REDIRECT_URI.into()));
        self.copied = true;
        cx.notify();
    }

    fn step(number: usize, body: impl IntoElement, cx: &App) -> Div {
        h_flex()
            .items_start()
            .gap_3()
            .child(
                div()
                    .flex_none()
                    .size_6()
                    .rounded_full()
                    .bg(cx.theme().secondary)
                    .text_color(cx.theme().secondary_foreground)
                    .text_xs()
                    .font_semibold()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(number.to_string()),
            )
            .child(div().flex_1().min_w_0().pt_0p5().child(body))
    }

    fn field(label: &str, hint: Option<SharedString>, input: Input, cx: &App) -> Div {
        v_flex()
            .gap_1p5()
            .child(div().text_sm().font_medium().child(label.to_string()))
            .child(input)
            .children(hint.map(|hint| {
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(hint)
            }))
    }

    fn status(&self, cx: &App) -> Option<Div> {
        let theme = cx.theme();
        let (color, text): (Hsla, String) = match &self.phase {
            Phase::Editing => return None,
            Phase::Authorizing => (
                theme.foreground,
                "Waiting for you to approve the request in Discord. Make sure the Discord desktop app is open and you're logged in."
                    .into(),
            ),
            Phase::Failed(message) => (theme.danger, message.clone()),
            Phase::Done(username) => (
                theme.success,
                format!(
                    "All set! Signed in as {username}. Mute your microphone to try it: Discord should show you muted. Discord Mute Sync keeps running in the system tray."
                ),
            ),
        };
        Some(
            div()
                .p_3()
                .rounded(theme.radius)
                .border_1()
                .border_color(color.opacity(0.4))
                .bg(color.opacity(0.08))
                .text_sm()
                .text_color(color)
                .child(text),
        )
    }
}

impl Render for SetupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let busy = matches!(self.phase, Phase::Authorizing);
        let done = matches!(self.phase, Phase::Done(_));

        let client_id = self.client_id.read(cx).value();
        let id_hint = (!client_id.trim().is_empty() && !looks_like_client_id(client_id.trim()))
            .then(|| {
                "That doesn't look like a Client ID (a long number). It will be used anyway.".into()
            });

        let steps = v_flex()
            .gap_3()
            .p_4()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(0.5))
            .text_sm()
            .child(Self::step(
                1,
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child("In the Discord Developer Portal, click New Application (any name).")
                    .child(
                        Button::new("portal")
                            .label("Open Developer Portal")
                            .outline()
                            .small()
                            .on_click(|_, _, cx| cx.open_url(discord::DEVELOPER_PORTAL_URL)),
                    ),
                cx,
            ))
            .child(Self::step(
                2,
                "Open OAuth2. Copy the Client ID, then click Reset Secret and copy the Client Secret.",
                cx,
            ))
            .child(Self::step(
                3,
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child("Under Redirects, add")
                    .child(
                        div()
                            .px_1p5()
                            .rounded_sm()
                            .bg(theme.secondary)
                            .font_family(theme.mono_font_family.clone())
                            .child(discord::REDIRECT_URI),
                    )
                    .child("and save.")
                    .child(
                        Button::new("copy")
                            .label(if self.copied { "Copied" } else { "Copy" })
                            .ghost()
                            .xsmall()
                            .on_click(cx.listener(|this, _, _, cx| this.copy_redirect(cx))),
                    ),
                cx,
            ))
            .child(Self::step(
                4,
                "Paste both below, click Authorize, and approve the request that pops up in Discord.",
                cx,
            ));

        let fields = v_flex()
            .gap_4()
            .child(Self::field(
                "Client ID",
                id_hint,
                Input::new(&self.client_id).disabled(busy || done),
                cx,
            ))
            .child(Self::field(
                "Client Secret",
                Some("Stored encrypted on this PC, and only sent to Discord.".into()),
                Input::new(&self.secret)
                    .mask_toggle()
                    .disabled(busy || done),
                cx,
            ));

        let actions = h_flex()
            .justify_end()
            .gap_2()
            .when(!done, |row| {
                row.child(
                    Button::new("close")
                        .label("Cancel")
                        .ghost()
                        .on_click(|_, window, _| window.remove_window()),
                )
                .child(
                    Button::new("authorize")
                        .label(if busy { "Authorizing…" } else { "Authorize" })
                        .primary()
                        .loading(busy)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| this.authorize(window, cx))),
                )
            })
            .when(done, |row| {
                row.child(
                    Button::new("done")
                        .label("Done")
                        .primary()
                        .on_click(|_, window, _| window.remove_window()),
                )
            });

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .p_6()
            .gap_5()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xl().font_semibold().child("Connect to Discord"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Discord only lets apps you own change your voice settings, so you create a free Discord application once and Discord Mute Sync signs in through it."),
                    ),
            )
            .child(steps)
            .child(fields)
            .children(self.status(cx))
            .child(div().flex_1())
            .child(actions)
    }
}

pub fn run() -> Result<()> {
    let _instance = unsafe { CreateMutexW(None, true, w!("DiscordMuteSyncSetup"))? };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        focus_existing_window();
        return Ok(());
    }

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            cx.on_window_closed(|cx, _| cx.quit()).detach();

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(560.), px(720.)), cx)),
                window_min_size: Some(size(px(440.), px(560.))),
                titlebar: Some(TitlebarOptions {
                    title: Some(TITLE.into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let opened = gpui_kit::open_window(options, cx, |window, cx| {
                Theme::sync_system_appearance(Some(window), cx);
                window
                    .observe_window_appearance(|window, cx| {
                        Theme::sync_system_appearance(Some(window), cx)
                    })
                    .detach();
                cx.new(|cx| SetupView::new(window, cx))
            });
            if let Err(err) = opened {
                crate::log!("failed to open the setup window: {err:#}");
                cx.quit();
            }
        });
    Ok(())
}
