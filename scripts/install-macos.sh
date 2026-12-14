#!/usr/bin/env bash
set -euo pipefail

# Install the AuditReady agent on macOS.
#
# System install (root LaunchDaemon; also the per-user client LaunchAgent):
#   curl -fsSL -o install-macos.sh https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/install-macos.sh
#   chmod +x install-macos.sh
#   sudo ./install-macos.sh
#
# Or pipe directly:
#   curl -fsSL https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/install-macos.sh | sudo bash
#
# Non-interactive / automated installs:
#   sudo DOMAIN=api.example.com TOKEN=abc123 ./install-macos.sh
#   sudo DOMAIN=api.example.com TOKEN=abc123 MODE=client ./install-macos.sh
#
# Per-user client install (Thruster-style, no admin rights) — installs into
# ~/Applications/AuditReady with a LaunchAgent in ~/Library/LaunchAgents and the
# config in ~/Library/Application Support/AuditReady:
#   DOMAIN=api.example.com TOKEN=abc123 MODE=client ./install-macos.sh
#
# Running as root is required for the root LaunchDaemon and DNS traffic
# capture (tcpdump on port 53). Client mode alone does not need root.

REPO="${REPO:-tutu-learn/AuditReady}"
VERSION="${VERSION:-latest}"
MODE="${MODE:-agent}"

if [ "$MODE" != "agent" ] && [ "$MODE" != "client" ]; then
    echo "MODE must be 'agent' or 'client' (got '${MODE}')." >&2
    exit 1
fi

# Decide between a system install (root) and a per-user client install.
PER_USER=0
if [ "$EUID" -ne 0 ]; then
    if [ "$MODE" != "client" ]; then
        echo "The root agent must be installed as root (try with sudo)." >&2
        echo "For a per-user client-only install run: MODE=client $0" >&2
        exit 1
    fi
    PER_USER=1
fi

if [ "$PER_USER" = "1" ]; then
    INSTALL_DIR="${INSTALL_DIR:-$HOME/Applications/AuditReady}"
    CONFIG_DIR="${CONFIG_DIR:-$HOME/Library/Application Support/AuditReady}"
    CLIENT_PLIST_LABEL="com.auditready.client"
    CLIENT_PLIST_PATH="${CLIENT_PLIST_PATH:-$HOME/Library/LaunchAgents/${CLIENT_PLIST_LABEL}.plist}"
else
    INSTALL_DIR="${INSTALL_DIR:-/usr/local/bin}"
    CONFIG_DIR="${CONFIG_DIR:-/etc/auditready}"
    PLIST_LABEL="com.auditready.agent"
    PLIST_PATH="${PLIST_PATH:-/Library/LaunchDaemons/${PLIST_LABEL}.plist}"
    CLIENT_PLIST_LABEL="com.auditready.client"
    CLIENT_PLIST_PATH="${CLIENT_PLIST_PATH:-/Library/LaunchAgents/${CLIENT_PLIST_LABEL}.plist}"
fi

CONFIG_FILE="${CONFIG_FILE:-${CONFIG_DIR}/appsettings.json}"

# Detect architecture.
ARCH=$(uname -m)
case "$ARCH" in
    x86_64)
        TARGET="x86_64-apple-darwin"
        ;;
    arm64)
        TARGET="aarch64-apple-darwin"
        ;;
    *)
        echo "Unsupported architecture: $ARCH" >&2
        exit 1
        ;;
esac

# Resolve version.
if [ "$VERSION" = "latest" ]; then
    VERSION=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" | grep '"tag_name":' | sed -E 's/.*"([^"]+)".*/\1/')
    if [ -z "$VERSION" ]; then
        echo "Failed to determine latest version" >&2
        exit 1
    fi
fi

# Releases package macOS builds as .zip (see release.yml).
ASSET="auditready-${TARGET}.zip"
URL="https://github.com/${REPO}/releases/download/${VERSION}/${ASSET}"

if [ "$PER_USER" = "1" ]; then
    echo "Installing AuditReady ${VERSION} for ${TARGET} as a per-user client..."
else
    echo "Installing AuditReady ${VERSION} for ${TARGET}..."
fi

TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/auditready-install.XXXXXX")
trap 'rm -rf "$TMP_DIR"' EXIT

curl -fsSL "$URL" -o "$TMP_DIR/$ASSET"
unzip -q "$TMP_DIR/$ASSET" -d "$TMP_DIR"

NEW_BIN="$TMP_DIR/auditready/auditready"
if [ ! -f "$NEW_BIN" ]; then
    NEW_BIN=$(find "$TMP_DIR" -type f -name auditready | head -n 1)
fi
if [ -z "$NEW_BIN" ] || [ ! -f "$NEW_BIN" ]; then
    echo "The release archive does not contain an auditready binary." >&2
    exit 1
fi

# Install binary (atomic swap so a re-run cannot leave a partial file).
mkdir -p "$INSTALL_DIR"
install -m 755 "$NEW_BIN" "${INSTALL_DIR}/auditready.new"
mv -f "${INSTALL_DIR}/auditready.new" "${INSTALL_DIR}/auditready"
echo "Installed auditready to ${INSTALL_DIR}/auditready"

# Install helper scripts if present in the release archive. A system install
# gets the friendly auditready-* names; a per-user install keeps the original
# names next to the binary so its own updater can find them.
install_helper() {
    # install_helper <source-name> <destination-name>
    local source="$TMP_DIR/auditready/$1" name="$2"
    [ -f "$source" ] || return 0
    install -m 755 "$source" "${INSTALL_DIR}/${name}"
    echo "Installed ${INSTALL_DIR}/${name}"
}
if [ "$PER_USER" = "1" ]; then
    install_helper restart-macos.sh restart-macos.sh
    install_helper update-macos.sh update-macos.sh
    install_helper update-client-macos.sh update-client-macos.sh
else
    # (update.sh is Linux-only — systemd and .tar.gz assets — so it is never
    # bundled into or installed from the macOS zip.)
    install_helper restart-macos.sh auditready-restart
    install_helper update-macos.sh auditready-update
    install_helper update-client-macos.sh auditready-update-client
fi

# Older releases did not bundle update-client-macos.sh. Fetch it from the
# matching tag (falling back to main when the version is a store build number
# rather than a GitHub tag) so the client helper always exists afterwards.
fetch_client_helper() {
    local dest="$1" ref="$VERSION"
    [ "$ref" = "latest" ] && ref="main"
    if curl -fsSL "https://raw.githubusercontent.com/${REPO}/${ref}/scripts/update-client-macos.sh" \
            -o "$dest" 2>/dev/null; then
        return 0
    fi
    curl -fsSL "https://raw.githubusercontent.com/${REPO}/main/scripts/update-client-macos.sh" -o "$dest"
}
CLIENT_HELPER_NAME="auditready-update-client"
[ "$PER_USER" = "1" ] && CLIENT_HELPER_NAME="update-client-macos.sh"
if [ ! -f "${INSTALL_DIR}/${CLIENT_HELPER_NAME}" ]; then
    if fetch_client_helper "${INSTALL_DIR}/${CLIENT_HELPER_NAME}"; then
        chmod 755 "${INSTALL_DIR}/${CLIENT_HELPER_NAME}"
        echo "Installed ${INSTALL_DIR}/${CLIENT_HELPER_NAME}"
    else
        echo "Warning: could not install ${CLIENT_HELPER_NAME}." >&2
    fi
fi

# Prepare config directory.
mkdir -p "$CONFIG_DIR"

# Interactive configuration.
echo ""
echo "Configure the agent (press Enter to keep suggested value):"
echo ""

if [ -z "${DOMAIN:-}" ]; then
    if [ ! -t 0 ] && [ ! -r /dev/tty ]; then
        echo "A backend domain is required (set DOMAIN=... for a non-interactive install)." >&2
        exit 1
    fi
    read -rp "Backend domain or URL (e.g. api.example.com or localhost:8000): " DOMAIN < /dev/tty
    if [ -z "$DOMAIN" ]; then
        echo "A backend domain is required." >&2
        exit 1
    fi
fi

# Strip scheme if the user pasted a full URL; the agent builds ws/wss from the domain.
DOMAIN=$(echo "$DOMAIN" | sed -E 's|^https?://||' | sed -E 's|/$||')

if [ -z "${TOKEN:-}" ]; then
    if [ ! -t 0 ] && [ ! -r /dev/tty ]; then
        echo "An agent token is required (set TOKEN=... for a non-interactive install)." >&2
        exit 1
    fi
    read -rsp "Agent token: " TOKEN < /dev/tty
    echo "" > /dev/tty
    if [ -z "$TOKEN" ]; then
        echo "An agent token is required." >&2
        exit 1
    fi
fi

if [ "$PER_USER" = "1" ]; then
    ROOT_HOME="$HOME"
else
    ROOT_HOME="/var/root"
fi

cat > "$CONFIG_FILE" <<EOF
{
  "server": {
    "domain": "${DOMAIN}",
    "token": "${TOKEN}",
    "interval_seconds": 10,
    "tunnel_enabled": true,
    "tunnel_shell": null,
    "tunnel_cwd": "${ROOT_HOME}"
  }
}
EOF
chmod 600 "$CONFIG_FILE"
echo "Wrote configuration to ${CONFIG_FILE}"

# ── Root LaunchDaemon (system install only) ─────────────────────────────────

if [ "$PER_USER" = "0" ]; then
    cat > "$PLIST_PATH" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${PLIST_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>${INSTALL_DIR}/auditready</string>
    </array>
    <key>WorkingDirectory</key>
    <string>${CONFIG_DIR}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>${CONFIG_DIR}/auditready.log</string>
    <key>StandardErrorPath</key>
    <string>${CONFIG_DIR}/auditready.log</string>
</dict>
</plist>
EOF
    chmod 644 "$PLIST_PATH"
    echo "Created LaunchDaemon at ${PLIST_PATH}"

    # Load and start the service.
    if launchctl list "$PLIST_LABEL" >/dev/null 2>&1; then
        launchctl unload "$PLIST_PATH" >/dev/null 2>&1 || true
    fi
    launchctl load -w "$PLIST_PATH"
fi

# ── Client mode LaunchAgent (both install styles) ───────────────────────────
#
# Client mode runs as a per-user instance: clipboard and frontmost-app access
# require the user's GUI session, which the root LaunchDaemon cannot do.
# LaunchAgents run inside the GUI session of the logged-in user.

if [ "$MODE" = "client" ]; then
    CLIENT_LOG="${CONFIG_DIR}/auditready-client.log"
    mkdir -p "$(dirname "$CLIENT_PLIST_PATH")"
    cat > "$CLIENT_PLIST_PATH" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${CLIENT_PLIST_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>${INSTALL_DIR}/auditready</string>
        <string>--config</string>
        <string>${CONFIG_FILE}</string>
        <string>--mode</string>
        <string>client</string>
    </array>
    <key>WorkingDirectory</key>
    <string>${CONFIG_DIR}</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>${CLIENT_LOG}</string>
    <key>StandardErrorPath</key>
    <string>${CLIENT_LOG}</string>
</dict>
</plist>
EOF
    chmod 644 "$CLIENT_PLIST_PATH"
    echo "Created LaunchAgent at ${CLIENT_PLIST_PATH}"

    if [ "$PER_USER" = "1" ]; then
        touch "$CLIENT_LOG"
        chmod 600 "$CLIENT_LOG"
        CLIENT_USER=$(id -un)
        CLIENT_UID=$(id -u)
    else
        # The client runs as the logged-in user, not root, so it cannot read the
        # root-only config or create its log in the root-owned config dir. Make
        # both staff-accessible, or the client exits immediately with EACCES.
        # Note: this makes the agent token readable by any admin (staff) user.
        chgrp staff "$CONFIG_FILE"
        chmod 640 "$CONFIG_FILE"
        touch "$CLIENT_LOG"
        chgrp staff "$CLIENT_LOG"
        chmod 664 "$CLIENT_LOG"

        # Load it into the currently logged-in user's GUI session, if any.
        CLIENT_USER=$(stat -f '%Su' /dev/console 2>/dev/null || true)
        case "$CLIENT_USER" in
            "" | root | loginwindow) CLIENT_USER="" ;;
        esac
        CLIENT_UID=""
        if [ -n "$CLIENT_USER" ]; then
            CLIENT_UID=$(id -u "$CLIENT_USER")
        fi
    fi

    if [ -n "${CLIENT_UID:-}" ]; then
        launchctl bootstrap "gui/${CLIENT_UID}" "$CLIENT_PLIST_PATH" 2>/dev/null || true
        launchctl enable "gui/${CLIENT_UID}/${CLIENT_PLIST_LABEL}" 2>/dev/null || true
        launchctl kickstart -k "gui/${CLIENT_UID}/${CLIENT_PLIST_LABEL}" 2>/dev/null || true
        echo "Started client agent for user ${CLIENT_USER}"
    else
        echo "No user logged in; the client agent will start at next login."
    fi

    echo ""
    echo "NOTE: paste capture (Cmd+V) requires the Accessibility permission."
    echo "  Grant it to ${INSTALL_DIR}/auditready under"
    echo "  System Settings > Privacy & Security > Accessibility."
    echo "  Without it, only clipboard copy events are reported."
    echo ""
    echo "A tray icon should appear in the menu bar for the logged-in user;"
    echo "click it to open the stats dashboard. A connection-lost popup shows"
    echo "if the backend is unreachable for 10 continuous minutes."
fi

# A re-run without MODE=client leaves a previously installed client
# LaunchAgent in place, but the config write above reset it to root-only —
# restore the staff-readable permissions or the client agent dies with EACCES.
if [ "$PER_USER" = "0" ] && [ "$MODE" != "client" ] && [ -f "$CLIENT_PLIST_PATH" ]; then
    chgrp staff "$CONFIG_FILE"
    chmod 640 "$CONFIG_FILE"
    touch "${CONFIG_DIR}/auditready-client.log"
    chgrp staff "${CONFIG_DIR}/auditready-client.log"
    chmod 664 "${CONFIG_DIR}/auditready-client.log"
    echo "Existing client-mode install detected; kept config and client log staff-accessible."
fi

# ── Verify the root daemon is up ────────────────────────────────────────────

if [ "$PER_USER" = "1" ]; then
    echo ""
    echo "AuditReady client ${VERSION} is installed and running for $(id -un)."
    echo "  Logs:    tail -f ${CONFIG_DIR}/auditready-client.log"
    echo "  Restart: ${INSTALL_DIR}/restart-macos.sh"
    echo "  Update:  ${INSTALL_DIR}/update-client-macos.sh"
elif launchctl start "$PLIST_LABEL" 2>/dev/null; then
    echo ""
    echo "AuditReady is installed and running as root."
    echo "  Status:  sudo launchctl list ${PLIST_LABEL}"
    echo "  Logs:    sudo tail -f ${CONFIG_DIR}/auditready.log"
    echo "  Restart: sudo auditready-restart"
    echo "  Update:  sudo auditready-update"
else
    echo ""
    echo "AuditReady is installed but failed to start. Check the logs:"
    echo "  sudo tail -n 50 ${CONFIG_DIR}/auditready.log" >&2
    exit 1
fi
