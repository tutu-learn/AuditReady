//! iced-based stats dashboard window.

use iced::widget::{button, column, container, row, scrollable, text};
use iced::window;
use iced::{Element, Length, Subscription, Task};
use std::time::Duration;

use crate::client::actions::{HistoryAction, PendingAction, SharedActions};
use crate::client::frontend::document::{self, Document, Loaded};
use crate::client::frontend::{theme, tray};
use crate::client::stats::{self, ClientStats, SharedStats};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tab {
    Pending,
    Scheduled,
    History,
}

#[derive(Debug, Clone)]
pub enum Message {
    Tick,
    OpenDashboard,
    NoOp,
    Quit,
    WindowOpened,
    WindowClosed(window::Id),
    SwitchTab(Tab),
    ActionButtonPressed(usize, usize),
    ActionReported(String, Result<(), String>),
    /// Policy document finished downloading/rendering for the named action.
    DocLoaded(String, Result<Loaded, String>),
    /// Vertical scroll position of the document viewer (0.0..=1.0).
    DocScrolled(f32),
    RetryDoc,
}

/// State of the policy document attached to the front pending action.
enum DocState {
    None,
    Loading,
    Ready(Document),
    Failed(String),
}

/// `payload.document_url` of an action, if it has one.
fn document_url(action: &PendingAction) -> Option<String> {
    action
        .item
        .payload
        .get("document_url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub struct State {
    stats: SharedStats,
    actions: SharedActions,
    domain: String,
    token: String,
    tray: tray::Handles,
    dashboard: Option<window::Id>,
    snapshot: ClientStats,
    pending_actions: Vec<PendingAction>,
    scheduled_actions: Vec<PendingAction>,
    history_actions: Vec<HistoryAction>,
    reporting: Option<String>,
    last_action_count: usize,
    current_tab: Tab,
    doc_name: Option<String>,
    doc: DocState,
    doc_read: bool,
}

/// Blocks the calling thread until the user quits from the tray menu.
pub fn run(
    stats: SharedStats,
    actions: SharedActions,
    domain: String,
    token: String,
) -> iced::Result {
    iced::daemon(
        move || {
            boot(
                stats.clone(),
                actions.clone(),
                domain.clone(),
                token.clone(),
            )
        },
        update,
        view,
    )
    .subscription(subscription)
    .title(|_state: &State, _id| "AuditReady — Client Dashboard".to_string())
    .theme(|_state: &State, _id| theme::sebrus_theme())
    .run()
}

fn boot(
    stats: SharedStats,
    actions: SharedActions,
    domain: String,
    token: String,
) -> (State, Task<Message>) {
    theme::refresh();
    let tray_handles = tray::build("AuditReady — running, connected");

    let state = State {
        stats,
        actions,
        domain,
        token,
        tray: tray_handles,
        dashboard: None,
        snapshot: ClientStats::default(),
        pending_actions: Vec::new(),
        scheduled_actions: Vec::new(),
        history_actions: Vec::new(),
        reporting: None,
        last_action_count: 0,
        current_tab: Tab::Pending,
        doc_name: None,
        doc: DocState::None,
        doc_read: false,
    };
    // Demo mode (`--demo-dashboard`): show the window immediately.
    let startup = if std::env::var_os("AUDITREADY_DEMO").is_some() {
        Task::done(Message::OpenDashboard)
    } else {
        Task::none()
    };
    (state, startup)
}

fn update(state: &mut State, message: Message) -> Task<Message> {
    match message {
        Message::Tick => {
            state.snapshot = stats::snapshot(&state.stats);
            if let Some(tray) = &state.tray.tray {
                let tooltip = if state.snapshot.connected {
                    "AuditReady — running, connected".to_string()
                } else {
                    "AuditReady — running, connection lost".to_string()
                };
                tray::set_tooltip(tray, &tooltip);
            }

            if let Some(action) = tray::poll(&state.tray.open_item_id, &state.tray.quit_item_id) {
                match action {
                    tray::Action::OpenDashboard => return Task::done(Message::OpenDashboard),
                    tray::Action::Quit => return Task::done(Message::Quit),
                }
            }

            // Promote any scheduled actions that are now due, then pull the
            // latest state for rendering.
            crate::client::actions::promote_due_actions(&state.actions);
            let action_state = state.actions.lock().unwrap().clone();
            let new_count = action_state.pending.len();
            state.pending_actions = action_state.pending;
            state.scheduled_actions = action_state.scheduled;
            state.history_actions = action_state.history;

            // Start downloading the policy document of the front action (once
            // per action); drop any stale document when it's gone.
            let mut doc_task = Task::none();
            match state
                .pending_actions
                .first()
                .map(|a| (a.item.name.clone(), document_url(a)))
            {
                Some((name, Some(url))) if state.doc_name.as_deref() != Some(name.as_str()) => {
                    state.doc_name = Some(name.clone());
                    state.doc = DocState::Loading;
                    state.doc_read = false;
                    let (domain, token) = (state.domain.clone(), state.token.clone());
                    doc_task = Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                document::fetch(&domain, &token, &url)
                            })
                            .await
                            .map_err(|e| e.to_string())
                            .and_then(|r| r)
                        },
                        move |res| Message::DocLoaded(name.clone(), res),
                    );
                }
                Some((_, Some(_))) => {}
                _ => {
                    if state.doc_name.is_some() {
                        state.doc_name = None;
                        state.doc = DocState::None;
                        state.doc_read = false;
                    }
                }
            }

            // Force a native modal alert when new pending actions arrive, then
            // bring the dashboard to the front. This mirrors the
            // connection-lost/restored alerts and shows above other apps even
            // when the dashboard is already open but hidden/minimized.
            if new_count > state.last_action_count && state.reporting.is_none() {
                state.last_action_count = new_count;
                if let Some(action) = state.pending_actions.first() {
                    let title = action.item.title.clone();
                    // Open/focus the dashboard window and show the native modal
                    // at the same time, so a window pops up immediately and the
                    // dialog sits on top of it.
                    return Task::batch([
                        doc_task,
                        Task::done(Message::OpenDashboard),
                        Task::perform(action_alert(title), |_| Message::NoOp),
                    ]);
                }
                return Task::batch([doc_task, Task::done(Message::OpenDashboard)]);
            }
            state.last_action_count = new_count;

            doc_task
        }
        Message::NoOp => Task::none(),
        Message::DocLoaded(name, result) => {
            // Ignore results for an action that is no longer in front.
            if state.doc_name.as_deref() == Some(name.as_str()) {
                match result {
                    Ok(loaded) => {
                        let doc = Document::from_loaded(loaded);
                        state.doc_read = doc.fits_without_scrolling();
                        state.doc = DocState::Ready(doc);
                    }
                    Err(e) => {
                        tracing::warn!("failed to load document for {}: {}", name, e);
                        state.doc = DocState::Failed(e);
                    }
                }
            }
            Task::none()
        }
        Message::DocScrolled(y) => {
            if y >= 0.98 {
                state.doc_read = true;
            }
            Task::none()
        }
        Message::RetryDoc => {
            // Forget the name so the next tick re-downloads.
            state.doc_name = None;
            state.doc = DocState::None;
            Task::none()
        }
        Message::OpenDashboard => {
            theme::refresh();
            if let Some(id) = state.dashboard {
                // Dashboard already exists: restore it if minimized and bring it
                // forward so the user sees the pending action immediately.
                return Task::batch([window::minimize(id, false), window::gain_focus(id)]);
            }
            let (id, open) = window::open(window::Settings {
                size: iced::Size::new(480.0, 640.0),
                resizable: true,
                ..window::Settings::default()
            });
            state.dashboard = Some(id);
            open.map(|_| Message::WindowOpened)
        }
        Message::WindowOpened => Task::none(),
        Message::SwitchTab(tab) => {
            state.current_tab = tab;
            Task::none()
        }
        Message::WindowClosed(id) => {
            if state.dashboard == Some(id) {
                state.dashboard = None;
            }
            Task::none()
        }
        Message::Quit => iced::exit(),
        Message::ActionButtonPressed(action_idx, button_idx) => {
            let Some(action) = state.pending_actions.get(action_idx).cloned() else {
                return Task::none();
            };
            let Some(button) = action.buttons.get(button_idx).cloned() else {
                return Task::none();
            };
            state.reporting = Some(action.item.name.clone());

            let actions = state.actions.clone();
            let domain = state.domain.clone();
            let token = state.token.clone();
            let name = action.item.name.clone();

            Task::perform(
                async move {
                    let result = tokio::task::spawn_blocking(move || {
                        crate::client::actions::execute_and_report(
                            &domain,
                            &token,
                            actions,
                            &action.item,
                            &button,
                        )
                    })
                    .await;
                    match result {
                        Ok(inner) => inner.map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    }
                },
                move |res| Message::ActionReported(name.clone(), res),
            )
        }
        Message::ActionReported(name, result) => {
            state.reporting = None;
            if let Err(e) = &result {
                tracing::warn!("failed to report action {}: {}", name, e);
            }
            // execute_and_report moves the action from pending to history on
            // success; the next Tick refreshes both lists.
            Task::none()
        }
    }
}

fn subscription(_state: &State) -> Subscription<Message> {
    Subscription::batch(vec![
        iced::time::every(Duration::from_millis(500)).map(|_| Message::Tick),
        window::close_events().map(Message::WindowClosed),
    ])
}

fn view(state: &State, _id: window::Id) -> Element<'_, Message> {
    // When pending actions exist, show the action popup fullscreen so the user
    // sees and responds to the action immediately. The normal dashboard is
    // accessible once all pending actions are cleared or via the history view
    // when no actions are pending.
    if let Some(action) = state.pending_actions.first() {
        if document_url(action).is_some() {
            return document_popup(action, 0, state);
        }
        return action_popup(action, 0, &state.reporting);
    }

    let s = &state.snapshot;

    let last_report = s
        .last_report_at
        .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "never".to_string());
    let next_report = s
        .next_report_at
        .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "—".to_string());

    let mut content = column![
        row![
            text("AuditReady").size(20).color(theme::CYAN()),
            text("  Client").size(20).color(theme::DIM()),
        ],
        status_chip(s.connected),
        meta_row("Last report", last_report),
        meta_row("Next report", next_report),
    ]
    .spacing(10);

    if let Some(err) = &s.last_error {
        content = content.push(
            text(format!("Last error: {}", err))
                .size(11)
                .font(theme::MONO)
                .color(theme::RED()),
        );
    }

    content = content
        .push(section("Activity — since start"))
        .push(
            row![
                stat_tile("Clipboard events", s.clipboard_events, theme::CYAN()),
                stat_tile("Mouse events", s.mouse_events, theme::CYAN()),
            ]
            .spacing(10),
        )
        .push(
            row![
                stat_tile("Files scanned", s.files_scanned, theme::CYAN()),
                stat_tile(
                    "Sensitive hits",
                    s.sensitive_hits,
                    if s.sensitive_hits > 0 {
                        theme::RED()
                    } else {
                        theme::CYAN()
                    },
                ),
            ]
            .spacing(10),
        )
        .push(section("Processes / network — latest"))
        .push(
            row![
                stat_tile("Processes", s.total_processes as u64, theme::CYAN()),
                stat_tile(
                    "Flagged",
                    s.flagged_processes as u64,
                    if s.flagged_processes > 0 {
                        theme::RED()
                    } else {
                        theme::CYAN()
                    },
                ),
                stat_tile("Connections", s.network_connections as u64, theme::CYAN()),
            ]
            .spacing(10),
        );

    content = content.push(tab_bar(&state.current_tab));

    match state.current_tab {
        Tab::Pending => {
            if state.pending_actions.is_empty() {
                content = content.push(empty_pending());
            } else {
                content = content.push(section("Pending actions"));
                for (a_idx, action) in state.pending_actions.iter().enumerate() {
                    content = content.push(action_card(action, a_idx, &state.reporting));
                }
            }
        }
        Tab::Scheduled => {
            if state.scheduled_actions.is_empty() {
                content = content.push(empty_scheduled());
            } else {
                content = content.push(section("Scheduled actions"));
                for action in state.scheduled_actions.iter() {
                    content = content.push(scheduled_card(action));
                }
            }
        }
        Tab::History => {
            if state.history_actions.is_empty() {
                content = content.push(empty_history());
            } else {
                content = content.push(section("History"));
                for action in state.history_actions.iter().rev() {
                    content = content.push(history_card(action));
                }
            }
        }
    }

    scrollable(
        container(content)
            .style(theme::root_style)
            .padding(18)
            .width(Length::Fill)
            .height(Length::Fill),
    )
    .into()
}

fn tab_bar(active: &Tab) -> Element<'_, Message> {
    row![
        tab_button("Pending", Tab::Pending, active),
        tab_button("Scheduled", Tab::Scheduled, active),
        tab_button("History", Tab::History, active),
    ]
    .spacing(8)
    .into()
}

fn empty_pending() -> Element<'static, Message> {
    container(
        text("No pending actions")
            .size(11)
            .font(theme::MONO)
            .color(theme::DIM()),
    )
    .padding(20)
    .center_x(Length::Fill)
    .into()
}

fn empty_history() -> Element<'static, Message> {
    container(
        text("No completed actions yet")
            .size(11)
            .font(theme::MONO)
            .color(theme::DIM()),
    )
    .padding(20)
    .center_x(Length::Fill)
    .into()
}

fn empty_scheduled() -> Element<'static, Message> {
    container(
        text("No scheduled actions")
            .size(11)
            .font(theme::MONO)
            .color(theme::DIM()),
    )
    .padding(20)
    .center_x(Length::Fill)
    .into()
}

fn scheduled_card(action: &PendingAction) -> Element<'_, Message> {
    let payload = serde_json::to_string(&action.item.payload).unwrap_or_else(|_| "{}".into());
    let payload_short = if payload.len() > 80 {
        format!("{}...", &payload[..80])
    } else {
        payload
    };

    let due_text = if action.item.due_at.is_empty() {
        "Due: —".to_string()
    } else {
        format!("Due: {}", action.item.due_at)
    };

    container(
        column![
            text(&action.item.title)
                .size(13)
                .font(theme::MONO)
                .color(theme::TEXT()),
            text(format!("Type: {}", action.item.action_type))
                .size(11)
                .font(theme::MONO)
                .color(theme::DIM()),
            text(format!("Payload: {}", payload_short))
                .size(11)
                .font(theme::MONO)
                .color(theme::DIM()),
            text(due_text)
                .size(11)
                .font(theme::MONO)
                .color(theme::AMBER()),
        ]
        .spacing(6),
    )
    .style(theme::tile_style)
    .padding(12)
    .width(Length::Fill)
    .into()
}

fn tab_button<'a>(label: &'a str, tab: Tab, active: &'a Tab) -> Element<'a, Message> {
    let color = if active == &tab {
        theme::CYAN()
    } else {
        theme::DIM()
    };
    button(text(label).size(12).font(theme::MONO).color(color))
        .style(theme::button_style)
        .on_press(Message::SwitchTab(tab))
        .into()
}

/// Full-screen action popup shown when pending actions arrive. The window
/// auto-opens on the user's machine and the user must respond before the
/// underlying dashboard is visible again.
fn action_card<'a>(
    action: &'a PendingAction,
    action_idx: usize,
    reporting: &'a Option<String>,
) -> Element<'a, Message> {
    let reporting_this = reporting.as_ref() == Some(&action.item.name);

    let payload = serde_json::to_string(&action.item.payload).unwrap_or_else(|_| "{}".into());
    let payload_short = if payload.len() > 80 {
        format!("{}...", &payload[..80])
    } else {
        payload
    };

    let mut card = column![
        text(&action.item.title)
            .size(13)
            .font(theme::MONO)
            .color(theme::TEXT()),
        text(format!("Type: {}", action.item.action_type))
            .size(11)
            .font(theme::MONO)
            .color(theme::DIM()),
        text(format!("Payload: {}", payload_short))
            .size(11)
            .font(theme::MONO)
            .color(theme::DIM()),
    ]
    .spacing(6);

    if reporting_this {
        card = card.push(
            text("Reporting ...")
                .size(11)
                .font(theme::MONO)
                .color(theme::AMBER()),
        );
    } else {
        let mut buttons = row![].spacing(8);
        for (b_idx, btn_info) in action.buttons.iter().enumerate() {
            let btn = button(
                text(&btn_info.label)
                    .size(11)
                    .font(theme::MONO)
                    .color(theme::BRAND_INK()),
            )
            .style(theme::primary_button_style)
            .on_press(Message::ActionButtonPressed(action_idx, b_idx));
            buttons = buttons.push(btn);
        }
        card = card.push(buttons);
    }

    container(card)
        .style(theme::tile_style)
        .padding(12)
        .width(Length::Fill)
        .into()
}

/// Show a native modal alert for a new pending action, forcing it above other
/// apps the same way the connection-lost/restored alerts do. Only supported on
/// macOS and Windows; on Linux this is a no-op.
#[cfg(any(target_os = "macos", windows))]
async fn action_alert(title: String) {
    use rfd::{MessageButtons, MessageDialog, MessageLevel};

    let _ = tokio::task::spawn_blocking(move || {
        // On macOS, activate the app before showing the modal so the dialog
        // actually appears above other windows instead of behind them.
        // ActivateIgnoringOtherApps is deprecated on macOS 14+, where it has no
        // effect, but keeping the flag preserves the behaviour on older releases.
        #[cfg(target_os = "macos")]
        unsafe {
            use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
            let app = NSRunningApplication::currentApplication();
            #[allow(deprecated)]
            let options = NSApplicationActivationOptions::NSApplicationActivateAllWindows
                | NSApplicationActivationOptions::NSApplicationActivateIgnoringOtherApps;
            let _ = app.activateWithOptions(options);
        }

        MessageDialog::new()
            .set_title("AuditReady — action required")
            .set_description(format!(
                "{}\n\nClick OK to open the dashboard and respond.",
                title
            ))
            .set_level(MessageLevel::Info)
            .set_buttons(MessageButtons::Ok)
            .show();
    })
    .await;
}

#[cfg(not(any(target_os = "macos", windows)))]
async fn action_alert(_title: String) {
    tracing::info!("action required alert not shown on this platform");
}

fn action_popup<'a>(
    action: &'a PendingAction,
    action_idx: usize,
    reporting: &'a Option<String>,
) -> Element<'a, Message> {
    let reporting_this = reporting.as_ref() == Some(&action.item.name);

    let payload = serde_json::to_string(&action.item.payload).unwrap_or_else(|_| "{}".into());
    let payload_text = if payload.len() > 240 {
        format!("{}...", &payload[..240])
    } else {
        payload
    };

    let mut body = column![
        text("Action required")
            .size(12)
            .font(theme::MONO)
            .color(theme::AMBER()),
        text(&action.item.title)
            .size(22)
            .font(theme::MONO)
            .color(theme::TEXT()),
        text(format!("Type: {}", action.item.action_type))
            .size(12)
            .font(theme::MONO)
            .color(theme::DIM()),
    ]
    .spacing(12)
    .align_x(iced::alignment::Horizontal::Center);

    if payload_text != "{}" {
        body = body.push(
            text(format!("Payload: {}", payload_text))
                .size(11)
                .font(theme::MONO)
                .color(theme::DIM()),
        );
    }

    if !action.item.assigned_user.is_empty() {
        body = body.push(
            text(format!("Assigned to: {}", action.item.assigned_user))
                .size(11)
                .font(theme::MONO)
                .color(theme::DIM()),
        );
    }

    if reporting_this {
        body = body.push(
            text("Reporting ...")
                .size(13)
                .font(theme::MONO)
                .color(theme::AMBER()),
        );
    } else {
        let mut buttons = row![].spacing(12);
        for (b_idx, btn_info) in action.buttons.iter().enumerate() {
            let btn = button(
                text(&btn_info.label)
                    .size(13)
                    .font(theme::MONO)
                    .color(theme::BRAND_INK()),
            )
            .style(theme::primary_button_style)
            .padding([10, 18])
            .on_press(Message::ActionButtonPressed(action_idx, b_idx));
            buttons = buttons.push(btn);
        }
        body = body.push(buttons);
    }

    let popup = container(body)
        .style(theme::tile_style)
        .padding(28)
        .width(Length::Fixed(420.0))
        .align_x(iced::alignment::Horizontal::Center);

    container(popup)
        .style(theme::root_style)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center)
        .into()
}

/// Policy popup: header, scrollable PDF/Markdown viewer, then the action
/// buttons. "accept" stays disabled until the user has scrolled to the end.
fn document_popup<'a>(
    action: &'a PendingAction,
    action_idx: usize,
    state: &'a State,
) -> Element<'a, Message> {
    let reporting = state.reporting.as_deref() == Some(action.item.name.as_str());

    let header = column![
        text("Action required").size(12).color(theme::AMBER()),
        text(&action.item.title).size(20).color(theme::TEXT()),
    ]
    .spacing(4);

    let viewer: Element<'a, Message> = match &state.doc {
        DocState::Ready(doc) => doc.view(Message::DocScrolled, |_link| Message::NoOp),
        DocState::Failed(err) => column![
            text(format!("Could not load the document: {err}"))
                .size(13)
                .color(theme::RED()),
            button(text("Retry").size(13).color(theme::TEXT()))
                .style(theme::button_style)
                .on_press(Message::RetryDoc),
        ]
        .spacing(10)
        .into(),
        _ => document::loading_view("Loading document…", theme::DIM()),
    };
    let viewer = container(viewer)
        .style(theme::tile_style)
        .width(Length::Fill)
        .height(Length::Fill);

    let ready = matches!(state.doc, DocState::Ready(_));
    let footer: Element<'a, Message> = if reporting {
        text("Reporting …").size(13).color(theme::AMBER()).into()
    } else {
        let mut buttons = row![].spacing(10);
        for (b_idx, btn_info) in action.buttons.iter().enumerate() {
            let gated = btn_info.command == "accept" && !(ready && state.doc_read);
            let btn = button(text(&btn_info.label).size(13).color(if gated {
                theme::DIM()
            } else {
                theme::BRAND_INK()
            }))
            .style(if gated {
                theme::button_style
            } else {
                theme::primary_button_style
            })
            .padding([8, 16])
            .on_press_maybe((!gated).then_some(Message::ActionButtonPressed(action_idx, b_idx)));
            buttons = buttons.push(btn);
        }
        let hint = if ready && !state.doc_read {
            "Scroll to the end of the document to enable Accept."
        } else {
            ""
        };
        column![buttons, text(hint).size(11).color(theme::DIM())]
            .spacing(6)
            .into()
    };

    container(
        column![header, viewer, footer]
            .spacing(12)
            .height(Length::Fill),
    )
    .style(theme::root_style)
    .padding(16)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

fn history_card(action: &HistoryAction) -> Element<'_, Message> {
    let result_text = serde_json::to_string(&action.result).unwrap_or_else(|_| "{}".into());
    let result_short = if result_text.len() > 80 {
        format!("{}...", &result_text[..80])
    } else {
        result_text
    };

    let status_color = match action.status.as_str() {
        "Failed" => theme::RED(),
        "Completed" => theme::GREEN(),
        _ => theme::AMBER(),
    };

    let mut card = column![
        text(&action.item.title)
            .size(13)
            .font(theme::MONO)
            .color(theme::TEXT()),
        text(format!("Status: {}", action.status))
            .size(11)
            .font(theme::MONO)
            .color(status_color),
        text(
            action
                .completed_at
                .format("%Y-%m-%d %H:%M:%S UTC")
                .to_string()
        )
        .size(11)
        .font(theme::MONO)
        .color(theme::DIM()),
        text(format!("Result: {}", result_short))
            .size(11)
            .font(theme::MONO)
            .color(theme::DIM()),
    ]
    .spacing(6);

    if !action.error_message.is_empty() {
        card = card.push(
            text(format!("Error: {}", action.error_message))
                .size(11)
                .font(theme::MONO)
                .color(theme::RED()),
        );
    }

    container(card)
        .style(theme::tile_style)
        .padding(12)
        .width(Length::Fill)
        .into()
}

/// Connection status rendered like the web dashboard's status chips.
fn status_chip(connected: bool) -> Element<'static, Message> {
    let (label, color) = if connected {
        ("● Connected", theme::GREEN())
    } else {
        ("● Disconnected", theme::RED())
    };
    container(text(label).size(11).font(theme::MONO).color(color))
        .style(theme::chip_style(color))
        .padding([6, 10])
        .into()
}

fn meta_row(label: &'static str, value: String) -> Element<'static, Message> {
    row![
        text(label)
            .size(11)
            .font(theme::MONO)
            .color(theme::DIM())
            .width(Length::Fixed(110.0)),
        text(value).size(11).font(theme::MONO).color(theme::TEXT()),
    ]
    .into()
}

fn section(title: &str) -> Element<'static, Message> {
    text(title.to_string())
        .size(13)
        .font(theme::MONO)
        .color(theme::DIM())
        .into()
}

fn stat_tile(label: &str, value: u64, accent: iced::Color) -> Element<'static, Message> {
    container(
        column![
            text(value.to_string())
                .size(22)
                .font(theme::MONO)
                .color(accent),
            text(label.to_string())
                .size(12)
                .font(theme::MONO)
                .color(theme::DIM()),
        ]
        .spacing(4),
    )
    .style(theme::tile_style)
    .padding([10, 12])
    .width(Length::Fill)
    .into()
}
