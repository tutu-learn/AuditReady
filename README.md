# AuditReady

AuditReady is a lightweight agent written in Rust that audits installed software
on endpoints and reports to a central backend over a WebSocket connection. It
supports Linux, Windows, and macOS, and can optionally expose a remote shell
tunnel for the backend.

## Installation

### Linux (systemd service)

DNS traffic capture on Linux uses an `AF_PACKET` socket and requires the agent
to run as root. The installer creates the systemd service as `root` by default.

Download the installer and run it (recommended, so prompts work interactively):

```bash
wget -q https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/install.sh
chmod +x install.sh
sudo ./install.sh
```

Or pipe it directly:

```bash
curl -fsSL https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/install.sh | sudo bash
```

The installer will:

- Detect your architecture (`x86_64` or `aarch64`) and download the latest
  release binary. The Linux binary is statically linked (musl), so it runs on
  any distribution regardless of glibc version. Prebuilt Linux releases
  currently ship `x86_64` only.
- Install `auditready` and the `auditready-restart` helper to `/usr/local/bin`.
- Prompt for the backend domain and agent token, and write the configuration
  to `/etc/auditready/appsettings.json` (mode `600`).
- Create, enable, and start the `auditready` systemd service as `root`.

For non-interactive / automated installs, pass the values as environment
variables:

```bash
sudo DOMAIN=api.example.com TOKEN=abc123 ./install.sh
```

Optional environment variables: `VERSION` (release tag, default `latest`),
`INSTALL_DIR` (default `/usr/local/bin`), `SERVICE_USER` (default `root`).

> Do not change `SERVICE_USER` away from `root` unless you do not need DNS
> traffic capture; the `AF_PACKET` socket requires root privileges.

Verify the service after installation:

```bash
systemctl status auditready
journalctl -u auditready -f
```

### Windows

The installer must run as Administrator because it creates a scheduled task.

Download and run the installer from an elevated PowerShell window:

**One-line install** (paste into an elevated PowerShell window; the installer
will prompt for domain and token):

```powershell
irm https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/install-windows.ps1 -OutFile $env:TEMP\install-ar.ps1; & $env:TEMP\install-ar.ps1
```

Or pass the values directly:

```powershell
irm https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/install-windows.ps1 -OutFile $env:TEMP\install-ar.ps1; & $env:TEMP\install-ar.ps1 -Domain api.example.com -Token abc123
```

`Domain` also accepts a full URL (`-Url https://api.example.com`) and is
normalized to a bare host. The installer will:

- Download the latest `auditready-x86_64-pc-windows-msvc.zip` release.
- Install `auditready.exe` to `C:\Program Files\AuditReady`.
- Write configuration to `C:\ProgramData\AuditReady\appsettings.json`.
- Create and start the `AuditReady` scheduled task (runs at startup as `SYSTEM`).

To install a specific release:

```powershell
.\install-windows.ps1 -Domain api.example.com -Token abc123 -Version v1.2.3
```

### macOS

DNS traffic capture on macOS uses `tcpdump` and requires the agent to run as
root. The easiest way is to install it as a LaunchDaemon.

> macOS ships `curl` by default. The commands below use `curl`; install
> `wget` with `brew install wget` if you prefer it.

#### Install agent only

```bash
curl -fsSL -o install-macos.sh https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/install-macos.sh
chmod +x install-macos.sh
sudo ./install-macos.sh
```

Or pipe it directly:

```bash
curl -fsSL https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/install-macos.sh | sudo bash
```

The installer will:

- Detect your architecture (`x86_64` or `arm64`) and download the latest
  release binary.
- Install `auditready`, `auditready-restart`, `auditready-update`, and the
  client updater `auditready-update-client` to `/usr/local/bin`.
- Prompt for the backend domain and agent token, and write the configuration
  to `/etc/auditready/appsettings.json` (mode `600`).
- Create, load, and start the `com.auditready.agent` LaunchDaemon as root.
- Register and start the per-user `com.auditready.client` LaunchAgent in the
  logged-in user's GUI session. This process is also required for remote
  desktop support, because it can capture the user's screen and show the local
  consent prompt.

#### Remote desktop permissions (macOS)

Remote desktop support runs through the per-user client agent. On the client
Mac, grant `${INSTALL_DIR}/auditready` (normally
`/usr/local/bin/auditready`) both permissions under **System Settings →
Privacy & Security**:

- **Screen Recording** — required to capture the remote screen. Without it a
  remote desktop request fails immediately instead of showing a black screen.
- **Accessibility** — required to inject remote keyboard and mouse input and
  to capture paste (`Cmd+V`) events. The agent keeps retrying in the background,
  so input starts working as soon as the permission is enabled, even during an
  open session.

#### Install with client mode

Client mode is a second, per-user instance that monitors clipboard, mouse,
file changes, and pending actions. It shows a tray icon and dashboard in the
logged-in user's menu bar.

```bash
curl -fsSL -o install-macos.sh https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/install-macos.sh
chmod +x install-macos.sh
sudo MODE=client ./install-macos.sh
```

The client-mode installer additionally installs the `auditready-update-client`
helper and registers the `com.auditready.client` LaunchAgent.

A client-only install does not need admin rights. Drop `sudo` and the same
command installs the binary, helpers, and config under the user's own folders
(`~/Applications/AuditReady`, `~/Library/Application Support/AuditReady`) with
the LaunchAgent in `~/Library/LaunchAgents`:

```bash
DOMAIN=api.example.com TOKEN=abc123 MODE=client ./install-macos.sh
```

Remote desktop support, paste capture (Cmd+V), and Accessibility input need
the client agent above. Grant `/usr/local/bin/auditready` **Screen Recording**
and **Accessibility** under **System Settings → Privacy & Security**. Without
Screen Recording, remote desktop requests fail with a permissions error;
without Accessibility, remote input and paste capture stay disabled (copy
events are still reported).

For non-interactive / automated installs, pass the values as environment
variables:

```bash
sudo DOMAIN=api.example.com TOKEN=abc123 ./install-macos.sh
sudo DOMAIN=api.example.com TOKEN=abc123 MODE=client ./install-macos.sh
```

Verify the service after installation:

```bash
sudo launchctl list com.auditready.agent
sudo tail -f /etc/auditready/auditready.log
```

Restart the agent:

```bash
sudo auditready-restart
```

### Install from Thruster / Sebrus Apps

Thruster can install the client agent and enroll it automatically. The agent
receives a short-lived ticket, exchanges it through Sebrus Apps for a normal
AuditReady token, writes its own config, and registers a **per-user**
client-mode service (no admin rights):

- macOS: `~/Library/LaunchAgents/com.auditready.client.plist`
- Windows: current-user `AuditReady-Client` logon task
- Linux: `~/.config/systemd/user/auditready-client.service`

The relevant agent commands are:

```bash
auditready enroll --config <path/appsettings.json> --enrollment <path/enrollment.json>
auditready service install --config <path/appsettings.json> --enrollment <path/enrollment.json>
auditready service uninstall|start|stop
```

`enrollment.json` contains only the Sebrus URL, a 15-minute ticket, the app
name, a machine id and the device signature. It is deleted after a successful
exchange. Raw tokens are written `0600` into `appsettings.json` and are never
logged. Multiple devices under the same Sebrus user enroll as separate Client
Machines (keyed by device signature), and each device receives its own
per-device environment values merged over the user's assignment values.

Updating a Thruster-installed client works the same way as on Windows: the
updater reads the binary and config paths from the user's
`~/Library/LaunchAgents/com.auditready.client.plist`, replaces the binary
atomically, and restarts the LaunchAgent (registering it again if it was
missing). It re-runs detached in a new session first, so restarting the agent
cannot kill the update halfway. Run it as the logged-in user — no sudo:

```bash
~/Applications/AuditReady/update-client-macos.sh
```

`update-macos.sh` detects a machine that has only a per-user client and hands
over to the same client update path.

### Build from source

Requires a stable Rust toolchain (see `rust-toolchain.toml`):

```bash
cargo build --release
```

The binary is at `target/release/auditready`. Copy `appsettings.json` next to
it (or into your working directory), set `domain` and `token`, and run it.

## Configuration

The agent reads `appsettings.json` from its working directory. On Linux
installs this is `/etc/auditready/appsettings.json`:

```json
{
  "server": {
    "domain": "api.example.com",
    "token": "your-agent-token",
    "interval_seconds": 10,
    "tunnel_enabled": true,
    "tunnel_shell": null,
    "tunnel_cwd": "/root"
  }
}
```

- `domain` — backend host (with optional port); no `http(s)://` prefix.
- `token` — agent token used to authenticate with the backend.
- `interval_seconds` — how often the agent reports.
- `tunnel_enabled` — allow the backend to open a remote shell tunnel.
- `tunnel_shell` — shell to use for the tunnel (`null` = system default).
- `tunnel_cwd` — working directory for the tunnel shell.

## Client mode

Client mode is a second, per-user instance of the agent (Windows and macOS)
that reports user activity the SYSTEM/root instance cannot see, because
clipboard and foreground-window access require the user's interactive session.
It is started with `--mode client` and reports to
`POST {scheme}://{domain}/audit_ready/client-report` every 5 minutes by
default (the first report goes out immediately at startup). The regular
telemetry loop keeps running in client mode as well — the client report only
adds what telemetry does not cover.

Every period it reports:

- Which files under the user's home directory changed, plus per-folder write
  counts (which folders are being written to and how often).
- Which files were deleted or renamed/moved since the previous report
  (detected by diffing against the previous scan; the first report after
  startup is a baseline and lists none).
- Which processes are running at report time (name, pid, CPU, memory).
- Every clipboard **copy** (with the source program) and **paste** (with the
  destination program), with size.
- Sensitive-data flags over all clipboard text: credit cards (Luhn-verified),
  SA ID numbers, US SSNs, JWTs, API keys, private keys, and password
  assignments. Only masked values (first/last 2 characters) are reported.

Configuration (`appsettings.json`, all optional):

```json
{
  "mode": "client",
  "client": {
    "report_interval_seconds": 300,
    "clipboard_content_threshold_bytes": 51200,
    "scan_root": null,
    "excluded_dirs": ["node_modules", ".git"]
  }
}
```

The mode can also be set with the `AUDITREADY_MODE` environment variable or
the `--mode <agent|client>` CLI flag (flag beats env var beats config file).
`AUDITREADY_CLIENT_REPORT_INTERVAL_SECONDS` and
`AUDITREADY_CLIENT_CLIPBOARD_THRESHOLD_BYTES` override the matching client
settings.

### Local LLM proxy

Client mode also serves a loopback-only, OpenAI-compatible LLM proxy for
local tools (coding assistants, scripts):

```
http://127.0.0.1:8945/v1
```

- `POST /v1/chat/completions` — OpenAI chat-completions shape.
- `GET /v1/models` — mirrors the AI Setup configuration: the router tier
  aliases `normal`, `smart`, `complex` (each showing the model the tier is
  mapped to) plus every model marked **Allowed** in AI Setup. The list is
  pulled from the server at startup and refreshed every 5 minutes, so changes
  made in AI Setup show up without restarting client mode. If the server has
  not been reached yet, the bare tier names are listed as a fallback; the
  server allowlist is always the final authority for chat requests.
- `GET /health` — liveness probe.

Every request is forwarded to the AuditReady server
(`POST /audit_ready/ai-request`) with the machine token, so each call is
attributed to the machine's assigned user, captured in the **AI Request**
register before anything is sent to the provider, checked against the model
allowlist and scanned by the POPIA guard. The provider API key never leaves
the server.

Access is restricted two ways: the listener binds to `127.0.0.1` only, and
requests must carry a per-user proxy token as `Authorization: Bearer <token>`.
The token is generated on first use and stored in a `0600` file next to the
client state (`~/Library/Application Support/AuditReady/llm-token` on macOS,
`%LOCALAPPDATA%\AuditReady\llm-token` on Windows), so only processes running
as the same user can read it.

`"stream": true` is accepted: the proxy fetches the full completion from the
gateway and emits it as a single-chunk OpenAI SSE stream, so streaming
clients work unchanged.

Configuration (`appsettings.json`, all optional):

```json
{
  "client": {
    "llm_server": {
      "enabled": true,
      "port": 8945,
      "bind": "127.0.0.1"
    }
  }
}
```

`AUDITREADY_LLM_ENABLED=0` disables the proxy; `AUDITREADY_LLM_PORT` changes
the port.

Example:

```sh
TOKEN=$(cat ~/Library/Application\ Support/AuditReady/llm-token)
curl -s http://127.0.0.1:8945/v1/chat/completions \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -H "X-Purpose: code review" \
  -d '{"model":"smart","messages":[{"role":"user","content":"hello"}]}'
```

Install client mode alongside the regular agent:

- Windows: `.\install-windows.ps1 -Domain api.example.com -Token abc123 -ClientMode`
  registers the per-user `AuditReady-Client` scheduled task (runs at each user
  logon). The per-user client-mode agent is required for remote desktop
  support; an existing install can add it without reinstalling by running
  `enable-client-mode-windows.ps1` as Administrator. Remote desktop also
  requires the logged-in user to keep the session unlocked and to allow any
  Windows privacy prompts raised for screen capture/input. To add client mode
  to an **existing** install without reinstalling, run from an elevated
  PowerShell window:

  ```powershell
  Invoke-WebRequest `
    -Uri https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/enable-client-mode-windows.ps1 `
    -OutFile enable-client-mode-windows.ps1
  .\enable-client-mode-windows.ps1
  ```

  This only registers and starts the `AuditReady-Client` task; it does not
  touch the binary, configuration, or main task.

  If the client task keeps stopping (tray icon disappears), use the watchdog:

  ```powershell
  Invoke-WebRequest `
    -Uri https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/watchdog-client-windows.ps1 `
    -OutFile watchdog-client-windows.ps1
  .\watchdog-client-windows.ps1 -RegisterTask
  ```

  This creates an `AuditReady-Client-Watchdog` task that restarts the client
  whenever it dies and logs to `%LOCALAPPDATA%\AuditReady\client-watchdog.log`.

  To update or repair just the client-mode binary and task, run
  `update-client-windows.ps1`. It briefly stops and restarts the main agent too,
  because Windows locks the running `.exe`, but leaves its settings and
  configuration untouched:

  ```powershell
  Invoke-WebRequest `
    -Uri https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/update-client-windows.ps1 `
    -OutFile update-client-windows.ps1
  .\update-client-windows.ps1 -RegisterWatchdog
  ```
- macOS: `sudo ./install-macos.sh` installs the root daemon and the
  `com.auditready.client` LaunchAgent in the logged-in user's GUI session.
  Remote desktop support requires the client agent plus **Screen Recording**
  and **Accessibility** permission for the `auditready` binary (System
  Settings → Privacy & Security). The same applies to
  `sudo MODE=client ./install-macos.sh`. Without Accessibility, remote input
  and paste capture are disabled while copy events are still reported.

Remote desktop platform support:

- **macOS**: supported through the per-user `com.auditready.client` LaunchAgent
  (installed by the standard `sudo ./install-macos.sh`). The capture/RDP/input
  path is covered by the end-to-end agent test
  (`desktop_spawn_end_to_end_over_broker_framing`). Grant **Screen Recording**
  and **Accessibility** to `/usr/local/bin/auditready`; without Accessibility
  the session streams the screen but cannot inject keyboard/mouse input.
- **Windows**: supported through the per-user `AuditReady-Client` task running
  in the logged-in, unlocked desktop session. The limited-user client agent can
  control normal applications; Windows UIPI blocks input to elevated
  (Administrator) windows and UAC secure-desktop prompts, and the lock screen
  cannot be captured or controlled.
- **Linux**: X11 only (XTEST); Wayland is not supported.

The client agent also opens a WebSocket to `/audit_ready/actions/ws`. The
server pushes interactive actions to the agent as soon as they are created;
the agent shows them in the dashboard's **Pending** tab. Results are sent back
over the same WebSocket, with the older HTTP poll/result endpoints kept as a
fallback.

When the pushed action is an **Accept Policy Update** for a policy or SOP, the
server includes a `payload.document_url`. The client opens the action window
and renders that PDF in-app (downloaded with the agent's bearer token), and
keeps the Accept button disabled until the document has been scrolled to the
end. A newly pushed policy jumps to the front of the pending queue so its PDF
opens immediately.

The `restart-windows.ps1` and `restart-macos.sh` helpers also restart the
client task/agent when it is installed.

**Unsent reports are kept on disk.** Every client report is written to a
per-user outbox first (`%LOCALAPPDATA%\AuditReady\outbox` on Windows,
`~/Library/Application Support/AuditReady/outbox` on macOS; override the base
with `AUDITREADY_STATE_DIR`) and deleted only after the server accepts it.
Reports survive failed posts, restarts and reboots, and are delivered oldest
first on the next cycle. The queue keeps at most 1000 reports / 100 MB / 7
days. A report the server refuses permanently (HTTP 400/413/422) is dropped
instead of blocking the queue; 401/403/404/5xx and network errors are retried.

**Patch jobs and elevation.** Installing OS updates needs an elevated process,
so a client-mode instance that is not elevated (the per-user logon task) does
not poll for patch jobs; the privileged agent instance owns the job queue.

**Privacy note:** clipboard text never leaves the machine. Events at or above
`clipboard_content_threshold_bytes` (default 50 KB) are flagged `large`; every
event is reported as metadata only (time, program, size, `large`,
masked sensitive-data flags).

### Tray icon, dashboard, and connection alerts (Windows and macOS)

Client mode shows a tray icon in the user's menu bar / notification area, so
it's visible that it's running:

- Left-click the tray icon to open a small dashboard window: connection
  status, last/next report time, cumulative clipboard/mouse/file/
  sensitive-hit counters, the latest running-process/network counts, and an
  **Actions** area with **Pending**, **Scheduled**, and **History** tabs.
  Pending actions show their title, payload summary, and action buttons;
  actions with a future `due_at` appear under Scheduled until they become due;
  completed or failed actions move to the History tab. Right-click for a menu
  with the same "Open Dashboard" option plus "Quit".
- If the client report or telemetry push can't reach the backend for **10
  continuous minutes**, a modal "connection lost" popup appears (the user
  must click OK) — no matter what they're doing, since it's a real dialog
  box rather than a suppressible OS notification banner. Short outages under
  10 minutes never surface a popup. A "connection restored" popup follows
  once reporting resumes, but only if the lost-connection popup actually
  fired.
- Choosing "Quit" from the tray menu exits the process; under the installed
  LaunchAgent (macOS, `KeepAlive`) or scheduled task (Windows), it restarts
  immediately, same as any other unexpected exit.

This is Windows- and macOS-only, same as the clipboard/mouse monitoring
itself: the underlying tray/dialog libraries pull in GTK on Linux, which
doesn't fit the statically-linked musl build the Linux release uses. A
manually-started `--mode client` on Linux runs headless (logs a warning
instead of showing the UI) rather than failing to build or start.

## Managing the agent (Linux)

```bash
# Status and logs
systemctl status auditready
journalctl -u auditready -f

# Restart
sudo auditready-restart

# Update to the latest release (keeps your config, restarts the service)
sudo auditready-update
# or fetch the script directly:
wget -q https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/update.sh
chmod +x update.sh
sudo ./update.sh            # or: sudo VERSION=<tag> ./update.sh

# Update the agent token
wget -q https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/update-token.sh
chmod +x update-token.sh
sudo ./update-token.sh            # prompts for the new token
sudo ./update-token.sh abc123     # or pass it directly
```

## Managing the agent (Windows)

The helper scripts are installed next to the binary at
`C:\Program Files\AuditReady`. Run them from an elevated PowerShell window.

```powershell
# Status
Get-ScheduledTaskInfo AuditReady

# Restart
& "C:\Program Files\AuditReady\restart-windows.ps1"

# Update to the latest release (keeps your config, restarts the task)
& "C:\Program Files\AuditReady\update-windows.ps1"
# or fetch the script directly:
Invoke-WebRequest `
  -Uri https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/update-windows.ps1 `
  -OutFile update-windows.ps1
.\update-windows.ps1            # or: .\update-windows.ps1 -Version v1.2.3

# Update token (prompts interactively)
& "C:\Program Files\AuditReady\update-token-windows.ps1"

# Update token directly
& "C:\Program Files\AuditReady\update-token-windows.ps1" abc123
```

## Managing the agent (macOS)

### Root agent (`com.auditready.agent`)

```bash
# Status and logs
sudo launchctl list com.auditready.agent
sudo tail -f /etc/auditready/auditready.log

# Restart
sudo auditready-restart

# Update to the latest release (keeps config, restarts daemon + client)
sudo auditready-update

# Or fetch the update script directly
curl -fsSL -o update-macos.sh https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/update-macos.sh
chmod +x update-macos.sh
sudo ./update-macos.sh            # or: sudo VERSION=<tag> ./update-macos.sh
```

### Client mode (`com.auditready.client`)

The per-user client agent runs in the logged-in user's GUI session, separate
from the root LaunchDaemon. Replace `$(stat -f '%Su' /dev/console)` with the
actual username when running remotely.

```bash
CONSOLE_USER=$(stat -f '%Su' /dev/console)
CONSOLE_UID=$(id -u "$CONSOLE_USER")

# Restart the client agent
sudo launchctl kickstart -k "gui/${CONSOLE_UID}/com.auditready.client"

# View client logs
tail -f /etc/auditready/auditready-client.log

# Stop the client agent until next login
sudo launchctl bootout "gui/${CONSOLE_UID}" /Library/LaunchAgents/com.auditready.client.plist

# Update only the client agent (keeps config, restarts the per-user LaunchAgent)
sudo auditready-update-client
# or fetch the script directly (add sudo for a system-wide client):
curl -fsSL -o update-client-macos.sh https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/update-client-macos.sh
chmod +x update-client-macos.sh
sudo ./update-client-macos.sh     # or: sudo VERSION=<tag> ./update-client-macos.sh
```

For a per-user client install (Thruster, or `MODE=client` without sudo) run the
updater as that user without `sudo`; it finds the paths in
`~/Library/LaunchAgents/com.auditready.client.plist`:

```bash
~/Applications/AuditReady/update-client-macos.sh
~/Applications/AuditReady/restart-macos.sh
```

`sudo auditready-update` also restarts the client agent when it is installed,
whether it lives in `/Library/LaunchAgents` or in a user's
`~/Library/LaunchAgents`.

## Uninstall (macOS)

```bash
curl -fsSL -o uninstall-macos.sh https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/uninstall-macos.sh
chmod +x uninstall-macos.sh
sudo ./uninstall-macos.sh
```

This removes the LaunchDaemon, LaunchAgent, binaries, helper scripts, and
`/etc/auditready`. Run the same script without `sudo` to remove a per-user
client install (`~/Applications/AuditReady`, its LaunchAgent, and its config);
Thruster-managed installs are removed from Thruster.

## Uninstall (Linux)

```bash
sudo systemctl disable --now auditready.service
sudo rm /etc/systemd/system/auditready.service
sudo systemctl daemon-reload
sudo rm -f /usr/local/bin/auditready /usr/local/bin/auditready-restart
sudo rm -rf /etc/auditready
```

## Uninstall (Windows)

Run from an elevated PowerShell window:

```powershell
Unregister-ScheduledTask -TaskName AuditReady -Confirm:$false
Remove-Item -Path "C:\Program Files\AuditReady" -Recurse -Force
Remove-Item -Path "C:\ProgramData\AuditReady" -Recurse -Force
```

## License

See [LICENSE](LICENSE).
