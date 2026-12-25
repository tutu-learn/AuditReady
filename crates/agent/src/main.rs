mod client;
mod cmd;
mod collector;
mod config;
mod deployments;
mod enrollment;
mod iis;
mod jobs;
mod models;
mod network_monitor;
mod pending_updates;
mod process_monitor;
mod publisher;
mod script;
mod service;
mod tunnel;
#[cfg(windows)]
mod wua;

use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let args: Vec<String> = std::env::args().collect();

    // Parse a subset of CLI arguments manually to avoid adding a dependency.
    let mut config_path: Option<String> = None;
    let mut enrollment_path: Option<String> = None;
    let mut mode_flag: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--config" && i + 1 < args.len() {
            config_path = Some(args[i + 1].clone());
            i += 2;
        } else if args[i] == "--enrollment" && i + 1 < args.len() {
            enrollment_path = Some(args[i + 1].clone());
            i += 2;
        } else if args[i] == "--mode" && i + 1 < args.len() {
            mode_flag = Some(args[i + 1].clone());
            i += 2;
        } else {
            i += 1;
        }
    }

    // Subcommands used by Thruster's install flow:
    //   auditready enroll --config ... --enrollment ...
    //   auditready service install|uninstall|start|stop --config ...
    let subcommand = args
        .get(1)
        .filter(|value| !value.starts_with("--"))
        .cloned();
    let effective_config = std::path::PathBuf::from(
        config_path
            .clone()
            .unwrap_or_else(|| "appsettings.json".to_string()),
    );
    if let Some(command) = subcommand.as_deref() {
        match command {
            "enroll" => {
                let enrollment = enrollment_path
                    .as_deref()
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| enrollment::enrollment_path_for(&effective_config));
                enrollment::enroll(&effective_config, &enrollment)?;
                return Ok(());
            }
            "service" => {
                let action = args.get(2).map(String::as_str).unwrap_or("");
                match action {
                    "install" => {
                        if let Some(enrollment) = enrollment_path.as_deref() {
                            enrollment::enroll(
                                &effective_config,
                                std::path::Path::new(enrollment),
                            )?;
                        }
                        service::install(&effective_config)?;
                    }
                    "uninstall" => service::uninstall()?,
                    "start" => service::start()?,
                    "stop" => service::stop()?,
                    other => anyhow::bail!(
                        "unknown service action {:?}; expected install, uninstall, start or stop",
                        other
                    ),
                }
                return Ok(());
            }
            other => anyhow::bail!("unknown subcommand {:?}", other),
        }
    }

    // --demo-dashboard: open the client dashboard with sample data (no config,
    // no server connection) so the UI can be previewed.
    if args.iter().any(|a| a == "--demo-dashboard") {
        return demo_dashboard();
    }

    // A pending enrollment file is exchanged before loading settings, so the
    // agent starts with a real token on the first run.
    if enrollment::has_pending(&effective_config) {
        enrollment::enroll_if_pending(&effective_config)?;
    }

    // Load appsettings.json if present; otherwise use defaults.
    // A --config argument overrides the default file path.
    // Environment variables override config file values.
    let mut settings = match config_path {
        Some(path) if std::path::Path::new(&path).exists() => config::load(&path)?,
        Some(_) => config::AppSettings::default(),
        None if std::path::Path::new("appsettings.json").exists() => {
            config::load("appsettings.json")?
        }
        None => config::AppSettings::default(),
    };
    // Per-user variables from the Sebrus Apps assignment. Apply them before
    // the AUDITREADY_* overrides so those still behave as the final word.
    for (key, value) in &settings.env {
        std::env::set_var(key, value);
    }
    settings.apply_env_overrides();
    // Mode precedence: --mode flag beats AUDITREADY_MODE beats the config file.
    let mode = mode_flag
        .or(settings.mode.clone())
        .unwrap_or_else(|| "agent".to_string());
    if mode != "agent" && mode != "client" {
        tracing::warn!("unknown mode '{}', expected 'agent' or 'client'", mode);
    }

    // --print-network: collect and print the network snapshot as JSON, then exit
    if args.iter().any(|a| a == "--print-network") {
        let snapshot = network_monitor::snapshot(None);
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
        return Ok(());
    }

    // --print-dns: capture live DNS traffic for a few seconds, print the
    // captured queries as JSON, then exit. Requires root (packet capture).
    if args.iter().any(|a| a == "--print-dns") {
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(async {
            let capture = network_monitor::DnsCapture::start();
            // Give the capture thread a moment to attach before traffic arrives.
            tokio::time::sleep(Duration::from_secs(2)).await;
            println!("Capturing DNS traffic for 10 seconds (generate some lookups)...");
            tokio::time::sleep(Duration::from_secs(10)).await;
            let queries = capture.drain();
            println!("{}", serde_json::to_string_pretty(&queries)?);
            Ok(())
        });
    }

    // --software: print the full inventory and exit
    if args.iter().any(|a| a == "--software") {
        let report = collector::collect()?;
        println!("AuditReady — Installed Software");
        println!("Host    : {}", report.hostname);
        println!("OS      : {} {}", report.os, report.os_version);
        println!(
            "Scanned : {}",
            report.scanned_at.format("%Y-%m-%d %H:%M:%S UTC")
        );
        println!("Total   : {} packages", report.software_count);
        println!("{}", "─".repeat(72));
        println!("Disks");
        for d in &report.disks {
            println!(
                "{:<30} {:>10.1} GiB free of {:.1} GiB  {}",
                truncate(&d.mount_point, 29),
                d.available_bytes as f64 / (1 << 30) as f64,
                d.total_bytes as f64 / (1 << 30) as f64,
                d.name
            );
        }
        println!("{}", "─".repeat(72));
        println!("{:<45} {:<20} Source", "Name", "Version");
        println!("{}", "─".repeat(72));
        for sw in &report.software {
            println!(
                "{:<45} {:<20} {}",
                truncate(&sw.name, 44),
                sw.version.as_deref().unwrap_or("—"),
                sw.source
            );
        }
        println!("{}", "─".repeat(72));
        return Ok(());
    }

    // --print-updates: collect and print pending OS updates as JSON, then exit
    if args.iter().any(|a| a == "--print-updates") {
        let updates = pending_updates::collect()?;
        println!("{}", serde_json::to_string_pretty(&updates)?);
        return Ok(());
    }

    // Client mode on Windows runs as a per-user background monitor started
    // by Task Scheduler, which gives the console app its own window on the
    // user's desktop. Closing that window kills the agent (CTRL_CLOSE_EVENT),
    // silently stopping monitoring. Detach when we own the console so the
    // window closes itself at startup; when started from an existing terminal
    // (shared console) stay attached so debug output remains visible.
    #[cfg(windows)]
    if mode == "client" {
        detach_owned_console();
    }

    // Capture domain/token for the frontend UI before settings is moved into
    // async_setup.
    let frontend_domain = settings.server.domain.clone();
    let frontend_token = settings.server.token.clone();

    // Everything from here on needs an async runtime to spawn tasks, but the
    // tray icon (below) must run on the real OS main thread with no Tokio
    // runtime entered on it — iced's own (tokio-backed) executor panics with
    // "Cannot start a runtime from within a runtime" otherwise. So: drive
    // setup and all background tasks to completion inside `block_on`, then
    // drop back to this bare thread for the UI. `rt` is kept alive across
    // that so the already-spawned background tasks keep running.
    let rt = tokio::runtime::Runtime::new()?;
    let client_bundle = rt.block_on(async_setup(settings, mode))?;

    // Client mode: run the tray icon + stats dashboard on this thread (the
    // real process main thread, required by the tray icon on macOS). This
    // blocks until the user quits from the tray menu.
    if let Some((client_stats, client_actions)) = client_bundle {
        if let Err(e) = client::frontend::run(
            client_stats,
            client_actions,
            frontend_domain.unwrap_or_default(),
            frontend_token.unwrap_or_default(),
        ) {
            tracing::error!("client frontend UI failed: {}", e);
        }
    }

    Ok(())
}

/// Resolves config, spawns every background task (telemetry, patch jobs,
/// tunnel, client-mode monitors, network refresh), and returns the client
/// stats + actions handles for the tray UI — or blocks forever for agent
/// mode, which has no UI of its own. Must run inside a Tokio runtime.
async fn async_setup(
    settings: config::AppSettings,
    mode: String,
) -> Result<Option<(client::stats::SharedStats, client::actions::SharedActions)>> {
    // Shared backend config is required for either push or tunnel.
    let domain = settings
        .server
        .domain
        .clone()
        .ok_or_else(|| anyhow::anyhow!("server.domain is not configured"))?;
    let token = settings
        .server
        .token
        .clone()
        .ok_or_else(|| anyhow::anyhow!("server.token is not configured"))?;

    // Shared cache of pending OS updates, refreshed in the background and
    // reported with every telemetry snapshot.
    let pending_cache = Arc::new(pending_updates::PendingUpdatesCache::new());
    {
        let cache = pending_cache.clone();
        std::thread::spawn(move || pending_updates::run_refresher(cache));
    }

    // Shared cache of the IIS website inventory (Windows only), refreshed in
    // the background and reported with every telemetry snapshot.
    let iis_cache = Arc::new(iis::IisCache::new());
    {
        let cache = iis_cache.clone();
        std::thread::spawn(move || iis::run_refresher(cache));
    }

    // Client mode gets shared stats and actions handles feeding the frontend
    // UI and connection-lost/restored desktop notifications; agent mode has no
    // UI to feed, so it stays None.
    let client_bundle = if mode == "client" {
        Some((client::stats::new_shared(), client::actions::new_shared()))
    } else {
        None
    };

    // Push telemetry. Runs in a blocking task because publisher::run is
    // synchronous and loops forever.
    let push_interval = settings.server.interval_seconds;
    let push_domain = domain.clone();
    let push_token = token.clone();
    let push_cache = pending_cache.clone();
    let push_iis = iis_cache.clone();
    let push_stats = client_bundle.as_ref().map(|(s, _)| s.clone());
    tokio::task::spawn_blocking(move || {
        if let Err(e) = publisher::run(
            &push_domain,
            push_interval,
            Some(&push_token),
            push_cache,
            push_iis,
            push_stats,
        ) {
            tracing::error!("telemetry publisher failed: {}", e);
        }
    });

    // Poll for and execute patch jobs (package/OS updates queued by the
    // server). Synchronous loop on its own blocking task.
    //
    // Client mode runs as a limited per-user instance next to the privileged
    // agent instance, with the same token. Installing OS updates needs
    // elevation, so an unprivileged client must not poll: it would win the
    // race for a job it cannot perform and fail it (Windows Update returns
    // access denied). The privileged instance owns the job queue.
    if mode == "client" && !is_privileged() {
        tracing::info!(
            "client mode without elevation: patch jobs are left to the privileged agent"
        );
    } else {
        let job_domain = domain.clone();
        let job_token = token.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = jobs::run(&job_domain, &job_token) {
                tracing::error!("patch job poller failed: {}", e);
            }
        });
    }

    // Remote shell tunnel if enabled. Dials out to the broker and serves channels.
    if settings.server.tunnel_enabled {
        let broker_url = settings.broker_url().ok_or_else(|| {
            anyhow::anyhow!("tunnel is enabled but server.domain is not configured")
        })?;
        let tunnel_shell = settings.server.tunnel_shell.clone();
        let tunnel_cwd = settings.server.tunnel_cwd.clone();
        let requires_consent = mode == "client" && !is_privileged();
        // The interactive client-mode process runs inside the logged-in user's
        // desktop session. Root/service agents cannot capture the user's GUI or
        // show the consent dialog, so remote desktop traffic is routed only to
        // this class of connection.
        let interactive = requires_consent;
        tokio::spawn(tunnel::run(
            broker_url,
            token.clone(),
            tunnel_shell,
            tunnel_cwd,
            requires_consent,
            interactive,
        ));
    }

    // Dedicated deployment push channel if enabled. Receives script/iis
    // deployments pushed by the server instead of waiting for the 15s patch-job
    // poll. Patch jobs stay on their own poller.
    if settings.server.deployments_enabled {
        let deployments_url = settings.deployments_url().ok_or_else(|| {
            anyhow::anyhow!("deployments is enabled but server.domain is not configured")
        })?;
        tokio::spawn(deployments::run(deployments_url, token.clone()));
    }

    // Client mode: additionally monitor user file changes and clipboard
    // activity, reporting to /audit_ready/client-report. Runs as a separate
    // per-user instance (logon task / LaunchAgent); telemetry keeps working.
    if mode == "client" {
        let client_settings = settings.client.clone();
        let client_domain = domain.clone();
        let client_token = token.clone();
        let client_stats = client_bundle
            .as_ref()
            .map(|(s, _)| s.clone())
            .expect("client_stats set for client mode");
        tokio::task::spawn_blocking(move || {
            if let Err(e) = client::run(
                &client_settings,
                &client_domain,
                &client_token,
                client_stats,
            ) {
                tracing::error!("client mode failed: {}", e);
            }
        });

        // Loopback-only LLM proxy: local tools speak the OpenAI chat API to
        // 127.0.0.1 and every call is forwarded to the AuditReady AI gateway
        // with the machine token, so it lands in the AI Request register.
        let llm_settings = settings.client.llm_server.clone();
        if llm_settings.enabled {
            let llm_domain = domain.clone();
            let llm_token = token.clone();
            tokio::spawn(async move {
                if let Err(e) = client::llm_server::run(llm_domain, llm_token, llm_settings).await {
                    tracing::error!("LLM proxy failed: {}", e);
                }
            });
        }

        // Action push channel: receives interactive actions from the server
        // over a WebSocket and reports results back over the same connection.
        let action_stats = client_bundle
            .as_ref()
            .map(|(s, _)| s.clone())
            .expect("client_stats set for client mode");
        let action_queue = client_bundle
            .as_ref()
            .map(|(_, a)| a.clone())
            .expect("client_actions set for client mode");
        let actions_url = settings
            .actions_url()
            .ok_or_else(|| anyhow::anyhow!("server.domain is not configured"))?;
        let (result_tx, result_rx) =
            tokio::sync::mpsc::unbounded_channel::<client::actions::protocol::ActionMessage>();
        {
            let mut actions = action_queue.lock().unwrap();
            actions.result_tx = Some(result_tx);
        }
        tokio::spawn(client::actions::ws::run(
            actions_url,
            token.clone(),
            action_queue.clone(),
            result_rx,
        ));

        // HTTP fallback: poll occasionally for actions and report results when
        // the websocket result channel is unavailable.
        let action_domain = domain.clone();
        let action_token = token.clone();
        let poll_interval = settings.client.action_poll_interval_seconds.max(5);
        tokio::task::spawn_blocking(move || {
            client::actions::run(
                &action_domain,
                &action_token,
                action_queue,
                action_stats,
                poll_interval.saturating_mul(6),
            );
        });
    }

    // Background network-state refresh, common to both modes.
    tokio::spawn(async {
        let dns_capture = network_monitor::DnsCapture::start();
        loop {
            let _ = network_monitor::snapshot(Some(&dns_capture));
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });

    // Client mode: the frontend UI is run by the caller, on the real process
    // main thread (required on macOS). Hand back the stats handle instead of
    // driving it here.
    if mode == "client" {
        return Ok(client_bundle);
    }

    // Agent mode: no UI, just keep the process (and this runtime) alive.
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// Is this process privileged enough to run patch jobs (root on unix, an
/// elevated token on Windows)?
fn is_privileged() -> bool {
    #[cfg(windows)]
    {
        wua::is_elevated()
    }
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

/// Detach from the console only when this process is the sole process
/// attached to it — i.e. the console was created for us (Task Scheduler
/// launch) and its window would otherwise sit on the user's desktop.
#[cfg(windows)]
fn detach_owned_console() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    unsafe {
        let mut list = [0u32; 2];
        let count = GetConsoleProcessList(&mut list);
        if count == 1 {
            let _ = FreeConsole();
        }
    }
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        &s[..max]
    }
}

/// Populates fake stats/actions and runs the real dashboard UI on them.
fn demo_dashboard() -> Result<()> {
    use chrono::{Duration as D, Utc};
    use client::actions::{ActionItem, HistoryAction, PendingAction};
    use serde_json::json;

    std::env::set_var("AUDITREADY_DEMO", "1");
    let stats = client::stats::new_shared();
    {
        let mut s = stats.lock().unwrap();
        s.last_report_at = Some(Utc::now() - D::minutes(3));
        s.next_report_at = Some(Utc::now() + D::minutes(2));
        s.clipboard_events = 128;
        s.mouse_events = 5421;
        s.files_scanned = 9312;
        s.sensitive_hits = 4;
        s.total_processes = 214;
        s.flagged_processes = 0;
        s.network_connections = 57;
    }
    let item = |name: &str, title: &str, due: String| ActionItem {
        name: name.into(),
        title: title.into(),
        action_type: "notice".into(),
        status: "Pending".into(),
        payload: json!({}),
        action_plan: json!([
            {"label": "Acknowledge", "command": "ack", "style": "primary"},
            {"label": "Remind me later", "command": "snooze", "style": "secondary"}
        ]),
        assigned_user: "demo.user".into(),
        due_at: due,
    };
    let actions = client::actions::new_shared();
    // Pending actions replace the dashboard with a full-screen popup, so only
    // add one when asked (`--demo-dashboard --popup`).
    if std::env::args().any(|a| a == "--popup") {
        client::actions::push_action(
            &actions,
            PendingAction::from_item(item(
                "A-1",
                "Review updated acceptable use policy",
                String::new(),
            )),
        );
    }
    client::actions::push_action(
        &actions,
        PendingAction::from_item(item(
            "A-2",
            "Quarterly security awareness check",
            (Utc::now() + D::days(2)).to_rfc3339(),
        )),
    );
    client::actions::push_action(
        &actions,
        PendingAction::from_item(item(
            "A-3",
            "Confirm USB storage policy",
            (Utc::now() + D::days(5)).to_rfc3339(),
        )),
    );
    // `--policy md|pdf`: a policy-acceptance action whose document is served by
    // `python3 -m http.server 8765` from the demo folder.
    let argv: Vec<String> = std::env::args().collect();
    if let Some(i) = argv.iter().position(|a| a == "--policy") {
        let file = if argv.get(i + 1).map(String::as_str) == Some("pdf") {
            "policy.pdf"
        } else {
            "policy.md"
        };
        let mut policy = item("P-1", "Acceptable Use Policy v3.2", String::new());
        policy.action_type = "policy".into();
        policy.payload = json!({ "document_url": format!("http://localhost:8765/{file}") });
        policy.action_plan = json!([
            {"label": "Accept", "command": "accept", "style": "primary"},
            {"label": "Remind me later", "command": "snooze", "style": "secondary"}
        ]);
        client::actions::push_action(&actions, PendingAction::from_item(policy));
    }
    {
        let mut st = actions.lock().unwrap();
        st.history.push(HistoryAction {
            item: item("A-0", "Install pending OS updates", String::new()),
            status: "Completed".into(),
            result: json!({}),
            error_message: String::new(),
            completed_at: Utc::now() - D::hours(5),
        });
        st.history.push(HistoryAction {
            item: item("A--1", "Run endpoint scan", String::new()),
            status: "Failed".into(),
            result: json!({}),
            error_message: "Scanner service unavailable".into(),
            completed_at: Utc::now() - D::days(1),
        });
    }
    client::frontend::run(stats, actions, String::new(), String::new())
        .map_err(|e| anyhow::anyhow!("dashboard failed: {e}"))
}
