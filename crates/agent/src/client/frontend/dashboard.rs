//! iced-based stats dashboard window.

use iced::widget::{button, column, container, image, row, scrollable, text, text_editor};
use iced::window;
use iced::{Alignment, Element, Length, Subscription, Task};
use std::time::Duration;

use crate::client::actions::{
    approval_id_of, ApprovalItem, HistoryAction, PendingAction, SharedActions,
};
use crate::client::frontend::document::{self, Document, Loaded};
use crate::client::frontend::{icon, theme, tray};
use crate::client::stats::{self, ClientStats, SharedStats};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tab {
    Pending,
    Waiting,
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
    /// Open a notification's document in the full-window reader.
    OpenAction(String),
    CloseAction,
    /// Policy document finished downloading/rendering for the named action.
    DocLoaded(String, Result<Loaded, String>),
    /// Vertical scroll position of the document viewer (0.0..=1.0).
    DocScrolled(f32),
    RetryDoc,
    /// The reviewer typed in the notes box.
    NotesEdited(text_editor::Action),
    /// Open a document from the "Waiting Approval" tab.
    OpenApproval(i64),
    CloseApproval,
    /// Approve (`true`) or reject (`false`) the approval with the current notes.
    Decide(i64, bool),
    Decided(Result<(), String>),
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
    logo_light: image::Handle,
    logo_dark: image::Handle,
    dashboard: Option<window::Id>,
    snapshot: ClientStats,
    pending_actions: Vec<PendingAction>,
    scheduled_actions: Vec<PendingAction>,
    history_actions: Vec<HistoryAction>,
    reporting: Option<String>,
    last_action_count: usize,
    last_approval_count: usize,
    /// Name of the notification whose document is open in the full-window reader.
    open_action: Option<String>,
    current_tab: Tab,
    doc_name: Option<String>,
    doc: DocState,
    doc_read: bool,
    approvals: Vec<ApprovalItem>,
    open_approval: Option<ApprovalItem>,
    notes: text_editor::Content,
    deciding: bool,
    decision_error: Option<String>,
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
        logo_light: icon::logo_light(),
        logo_dark: icon::logo_dark(),
        dashboard: None,
        snapshot: ClientStats::default(),
        pending_actions: Vec::new(),
        scheduled_actions: Vec::new(),
        history_actions: Vec::new(),
        reporting: None,
        last_action_count: 0,
        last_approval_count: 0,
        open_action: None,
        current_tab: Tab::Pending,
        doc_name: None,
        doc: DocState::None,
        doc_read: false,
        approvals: Vec::new(),
        open_approval: None,
        notes: text_editor::Content::new(),
        deciding: false,
        decision_error: None,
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
            state.approvals = action_state.approvals;
            let new_approvals = state.approvals.len();
            let approvals_up = new_approvals > state.last_approval_count;
            state.last_approval_count = new_approvals;
            // A request that was decided elsewhere (or superseded) disappears.
            if let Some(open) = &state.open_approval {
                if !state.approvals.iter().any(|a| a.id == open.id) && !state.deciding {
                    state.open_approval = None;
                }
            }
            // Close the reader when its notification was handled elsewhere.
            if let Some(open) = &state.open_action {
                if !state.pending_actions.iter().any(|a| &a.item.name == open) {
                    state.open_action = None;
                }
            }

            // Start downloading the document that is open: the approval under
            // review first, then a notification the user asked to read.
            let mut doc_task = Task::none();
            let front = state
                .open_approval
                .as_ref()
                .map(|ap| {
                    (
                        format!("approval:{}", ap.id),
                        Some(ap.document_url.clone()).filter(|u| !u.is_empty()),
                    )
                })
                .or_else(|| {
                    state.open_action.as_ref().and_then(|name| {
                        state
                            .pending_actions
                            .iter()
                            .find(|a| &a.item.name == name)
                            .map(|a| (a.item.name.clone(), document_url(a)))
                    })
                });
            match front {
                Some((name, Some(url))) if state.doc_name.as_deref() != Some(name.as_str()) => {
                    state.doc_name = Some(name.clone());
                    state.doc = DocState::Loading;
                    state.doc_read = false;
                    state.notes = text_editor::Content::new();
                    state.decision_error = None;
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

            // A document sent for approval is important enough to force a
            // native modal — but only once per new request, never for each
            // item in a bulk policy push. New notifications still bring the
            // dashboard forward the first time something arrives, then stay
            // in the Notifications tab.
            let was_quiet = state.last_action_count == 0;
            let notifications_up = new_count > state.last_action_count;
            state.last_action_count = new_count;

            if approvals_up && state.reporting.is_none() {
                let title = state
                    .approvals
                    .first()
                    .map(|ap| format!("“{}” is waiting for your approval.", ap.title))
                    .unwrap_or_else(|| "A document is waiting for your approval.".to_string());
                return Task::batch([
                    doc_task,
                    Task::done(Message::OpenDashboard),
                    Task::perform(action_alert(title), |_| Message::NoOp),
                ]);
            }

            if notifications_up && was_quiet {
                return Task::batch([doc_task, Task::done(Message::OpenDashboard)]);
            }

            doc_task
        }
        Message::NoOp => Task::none(),
        Message::NotesEdited(action) => {
            state.notes.perform(action);
            Task::none()
        }
        Message::OpenApproval(id) => {
            state.open_action = None;
            state.open_approval = state.approvals.iter().find(|a| a.id == id).cloned();
            state.notes = text_editor::Content::new();
            state.decision_error = None;
            // Force a (re)download of the document for this approval.
            state.doc_name = None;
            state.doc = DocState::None;
            Task::none()
        }
        Message::CloseApproval => {
            state.open_approval = None;
            state.doc_name = None;
            state.doc = DocState::None;
            state.doc_read = false;
            state.decision_error = None;
            Task::none()
        }
        Message::OpenAction(name) => {
            state.open_approval = None;
            state.open_action = Some(name);
            // Force a (re)download of the document for this notification.
            state.doc_name = None;
            state.doc = DocState::None;
            state.doc_read = false;
            Task::none()
        }
        Message::CloseAction => {
            state.open_action = None;
            state.doc_name = None;
            state.doc = DocState::None;
            state.doc_read = false;
            Task::none()
        }
        Message::Decide(id, approve) => {
            let notes = state.notes.text().trim().to_string();
            if !approve && notes.is_empty() {
                state.decision_error = Some("Add a note explaining the rejection.".into());
                return Task::none();
            }
            state.deciding = true;
            state.decision_error = None;
            let (actions, domain, token) =
                (state.actions.clone(), state.domain.clone(), state.token.clone());
            Task::perform(
                async move {
                    tokio::task::spawn_blocking(move || {
                        crate::client::actions::send_decision(
                            &domain, &token, &actions, id, approve, &notes,
                        )
                    })
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r.map_err(|e| e.to_string()))
                },
                Message::Decided,
            )
        }
        Message::Decided(result) => {
            state.deciding = false;
            match result {
                Ok(()) => {
                    state.open_approval = None;
                    state.notes = text_editor::Content::new();
                    state.doc_name = None;
                    state.doc = DocState::None;
                }
                Err(e) => state.decision_error = Some(e),
            }
            Task::none()
        }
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
                icon: icon::window_icon(),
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
            // Approve / Reject carry the reviewer's notes and go to the
            // approval endpoint instead of the generic action result.
            if let Some(id) = approval_id_of(&action.item) {
                match button.command.as_str() {
                    "approve" => return Task::done(Message::Decide(id, true)),
                    "reject" => return Task::done(Message::Decide(id, false)),
                    _ => {}
                }
            }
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
    // The dashboard is always the home screen. Opening a notification or an
    // approval request replaces it until the user goes Back.
    if let Some(ap) = &state.open_approval {
        return approval_screen(ap, state);
    }
    if let Some(name) = &state.open_action {
        if let Some((idx, action)) = state
            .pending_actions
            .iter()
            .enumerate()
            .find(|(_, a)| &a.item.name == name)
        {
            if document_url(action).is_some() {
                return document_popup(action, idx, state);
            }
            return action_popup(action, idx, &state.reporting);
        }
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

    let logo = if theme::is_dark() {
        &state.logo_dark
    } else {
        &state.logo_light
    };
    let mut content = column![
        row![
            image(logo.clone())
                .width(Length::Fixed(147.0))
                .height(Length::Fixed(30.0)),
            text("Client").size(16).color(theme::DIM()),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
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

    content = content.push(tab_bar(
        &state.current_tab,
        state.pending_actions.len(),
        state.approvals.len(),
    ));

    match state.current_tab {
        Tab::Pending => {
            if state.pending_actions.is_empty() {
                content = content.push(empty_pending());
            } else {
                content = content.push(section("Notifications"));
                for (a_idx, action) in state.pending_actions.iter().enumerate() {
                    content = content.push(action_card(action, a_idx, &state.reporting));
                }
            }
        }
        Tab::Waiting => {
            if state.approvals.is_empty() {
                content = content.push(empty_waiting());
            } else {
                content = content.push(section("Needs approval"));
                for ap in state.approvals.iter() {
                    content = content.push(approval_card(ap));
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

fn tab_bar(active: &Tab, notifications: usize, approvals: usize) -> Element<'_, Message> {
    row![
        tab_button(tab_label("Notifications", notifications), Tab::Pending, active),
        tab_button(tab_label("Needs approval", approvals), Tab::Waiting, active),
        tab_button("Scheduled".to_string(), Tab::Scheduled, active),
        tab_button("History".to_string(), Tab::History, active),
    ]
    .spacing(8)
    .into()
}

/// Tab caption with a count, so a busy queue is visible before you open it.
fn tab_label(name: &str, count: usize) -> String {
    if count == 0 {
        name.to_string()
    } else {
        format!("{name} ({count})")
    }
}

fn empty_pending() -> Element<'static, Message> {
    container(
        text("No notifications")
            .size(11)
            .font(theme::MONO)
            .color(theme::DIM()),
    )
    .padding(20)
    .center_x(Length::Fill)
    .into()
}

fn empty_waiting() -> Element<'static, Message> {
    container(
        text("Nothing needs your approval")
            .size(11)
            .font(theme::MONO)
            .color(theme::DIM()),
    )
    .padding(20)
    .center_x(Length::Fill)
    .into()
}

/// One policy/SOP in the "Waiting Approval" tab, with a button to open it.
fn approval_card(ap: &ApprovalItem) -> Element<'_, Message> {
    let kind = if ap.document_type == "Policy Document" { "Policy" } else { "SOP" };
    let mut card = column![
        text(&ap.title).size(13).font(theme::MONO).color(theme::TEXT()),
        text(format!(
            "{}{}",
            kind,
            if ap.version.is_empty() { String::new() } else { format!(" · v{}", ap.version) }
        ))
        .size(11)
        .font(theme::MONO)
        .color(theme::DIM()),
        text(format!(
            "Sent {}{}",
            ap.requested_at.get(..10).unwrap_or(&ap.requested_at),
            if ap.requested_by.is_empty() || ap.requested_by == "system" {
                String::new()
            } else {
                format!(" by {}", ap.requested_by)
            }
        ))
        .size(11)
        .font(theme::MONO)
        .color(theme::DIM()),
    ]
    .spacing(6);
    if !ap.reminder_times.is_empty() {
        card = card.push(
            text(format!("Reminders daily at {}", ap.reminder_times.replace(',', ", ")))
                .size(11)
                .font(theme::MONO)
                .color(theme::AMBER()),
        );
    }
    card = card.push(
        button(
            text("Open and review")
                .size(11)
                .font(theme::MONO)
                .color(theme::BRAND_INK()),
        )
        .style(theme::primary_button_style)
        .on_press(Message::OpenApproval(ap.id)),
    );
    container(card)
        .style(theme::tile_style)
        .padding(12)
        .width(Length::Fill)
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

fn tab_button(label: String, tab: Tab, active: &Tab) -> Element<'static, Message> {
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
        if document_url(action).is_some() {
            card = card.push(
                button(
                    text("Read document")
                        .size(11)
                        .font(theme::MONO)
                        .color(theme::TEXT()),
                )
                .style(theme::button_style)
                .on_press(Message::OpenAction(action.item.name.clone())),
            );
        }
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

    body = body.push(
        button(text("Back").size(12).font(theme::MONO).color(theme::TEXT()))
            .style(theme::button_style)
            .padding([6, 14])
            .on_press(Message::CloseAction),
    );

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

    let header = row![
        column![
            text("Action required").size(12).color(theme::AMBER()),
            text(&action.item.title).size(20).color(theme::TEXT()),
        ]
        .spacing(4)
        .width(Length::Fill),
        button(text("Back").size(12).color(theme::TEXT()))
            .style(theme::button_style)
            .on_press(Message::CloseAction),
    ];

    let is_approval = action.item.action_type == "Approve Document";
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
    let footer: Element<'a, Message> = if reporting || state.deciding {
        text("Reporting …").size(13).color(theme::AMBER()).into()
    } else {
        let mut buttons = row![].spacing(10);
        for (b_idx, btn_info) in action.buttons.iter().enumerate() {
            let gated = matches!(btn_info.command.as_str(), "accept" | "approve")
                && !(ready && state.doc_read);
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
            if is_approval {
                "Scroll to the end of the document to enable Approve."
            } else {
                "Scroll to the end of the document to enable Accept."
            }
        } else {
            ""
        };
        column![buttons, text(hint).size(11).color(theme::DIM())]
            .spacing(6)
            .into()
    };

    let mut layout = column![header, viewer].spacing(12).height(Length::Fill);
    if is_approval {
        layout = layout.push(notes_box(state));
    }
    layout = layout.push(footer);

    container(layout)
    .style(theme::root_style)
    .padding(16)
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

/// The reviewer's notes box (multi-line) with any decision error under it.
fn notes_box(state: &State) -> Element<'_, Message> {
    let mut col = column![
        text("Your notes for the author").size(11).color(theme::DIM()),
        text_editor(&state.notes)
            .placeholder("Write your notes here — required when you reject")
            .on_action(Message::NotesEdited)
            .height(Length::Fixed(90.0)),
    ]
    .spacing(4);
    if let Some(err) = &state.decision_error {
        col = col.push(text(err.as_str()).size(11).color(theme::RED()));
    }
    col.into()
}

/// Full-window review of a document opened from the "Waiting Approval" tab.
fn approval_screen<'a>(ap: &'a ApprovalItem, state: &'a State) -> Element<'a, Message> {
    let header = row![
        column![
            text("Needs approval").size(12).color(theme::AMBER()),
            text(&ap.title).size(20).color(theme::TEXT()),
        ]
        .spacing(4)
        .width(Length::Fill),
        button(text("Back").size(12).color(theme::TEXT()))
            .style(theme::button_style)
            .on_press(Message::CloseApproval),
    ];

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

    let ready = matches!(state.doc, DocState::Ready(_)) && state.doc_read;
    let footer: Element<'a, Message> = if state.deciding {
        text("Sending your decision …").size(13).color(theme::AMBER()).into()
    } else {
        let approve = button(text("Approve").size(13).color(if ready {
            theme::BRAND_INK()
        } else {
            theme::DIM()
        }))
        .style(if ready {
            theme::primary_button_style
        } else {
            theme::button_style
        })
        .padding([8, 16])
        .on_press_maybe(ready.then_some(Message::Decide(ap.id, true)));
        let reject = button(text("Reject").size(13).color(theme::RED()))
            .style(theme::button_style)
            .padding([8, 16])
            .on_press(Message::Decide(ap.id, false));
        let hint = if !ready {
            "Scroll to the end of the document to enable Approve."
        } else {
            ""
        };
        column![
            row![approve, reject].spacing(10),
            text(hint).size(11).color(theme::DIM())
        ]
        .spacing(6)
        .into()
    };

    container(
        column![header, viewer, notes_box(state), footer]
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
