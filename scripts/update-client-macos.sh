#!/usr/bin/env bash
set -euo pipefail

# Update only the AuditReady client-mode agent on macOS.
#
# Works for both ways the client can be installed:
#
#   * system client  — installed by `sudo MODE=client ./install-macos.sh`:
#                      /usr/local/bin/auditready,
#                      /etc/auditready/appsettings.json,
#                      /Library/LaunchAgents/com.auditready.client.plist
#   * per-user client — installed by Thruster / `auditready service install`
#                      with no admin rights: the binary and config live in a
#                      user-owned folder and the LaunchAgent is
#                      ~/Library/LaunchAgents/com.auditready.client.plist.
#
# Run it with sudo for a system client, or as the logged-in user (no sudo) for
# a per-user client. Paths are read from the LaunchAgent, so a Thruster install
# is updated in place without knowing its folder up front. INSTALL_DIR,
# CONFIG_FILE and PLIST_PATH override the detected paths.
#
# Safe to run from the agent itself (Thruster / server-pushed job): the script
# re-runs detached in a new session first, so restarting the LaunchAgent cannot
# kill the updater halfway through — the same fix the Windows scripts use.
#
# Run it directly:
#   sudo ./update-client-macos.sh                 # system client
#   ./update-client-macos.sh                      # per-user client
#   VERSION=nightly-2026-08-28-120000 sudo ./update-client-macos.sh

REPO="${REPO:-tutu-learn/AuditReady}"
VERSION="${VERSION:-latest}"
LABEL="com.auditready.client"
SYSTEM_PLIST="/Library/LaunchAgents/${LABEL}.plist"

# ── Small helpers ───────────────────────────────────────────────────────────

console_user() {
    # The user owning the GUI session, if anybody is logged in.
    local user
    user=$(stat -f '%Su' /dev/console 2>/dev/null || true)
    case "$user" in
        "" | root | loginwindow) return 1 ;;
    esac
    printf '%s\n' "$user"
}

user_home() {
    # The current user's HOME is authoritative (it may be a sandbox/test value
    # or `sudo -H`), so prefer it over the directory service record.
    if [ "$1" = "$(id -un)" ] && [ -n "${HOME:-}" ]; then
        printf '%s\n' "$HOME"
        return 0
    fi
    local home
    home=$(dscl . -read "/Users/$1" NFSHomeDirectory 2>/dev/null | awk '{print $2}') || true
    if [ -z "$home" ]; then
        home=$(eval echo "~$1" 2>/dev/null) || true
    fi
    printf '%s\n' "${home:-$HOME}"
}

target_user() {
    if [ "$EUID" -eq 0 ]; then
        if [ -n "${SUDO_USER:-}" ] && [ "$SUDO_USER" != "root" ]; then
            printf '%s\n' "$SUDO_USER"
        else
            console_user || true
        fi
    else
        id -un
    fi
}

# Re-run this update in a new session and exit. macOS has no setsid(1), but
# /usr/bin/perl ships with every install, so use POSIX::setsid there.
detach_update() {
    local log_file="$1"
    shift
    export AUDITREADY_UPDATE_DETACHED=1

    # The agent runs server-pushed scripts from a temp file it deletes as soon
    # as this process exits, so detach onto a stable private copy.
    local script="$0"
    if [ -f "$0" ]; then
        local dir="${TMPDIR:-/tmp}/auditready-updates"
        mkdir -p "$dir" 2>/dev/null || dir="${TMPDIR:-/tmp}"
        find "$dir" -maxdepth 1 -name '*.sh' -mtime +2 -delete 2>/dev/null || true
        local copy="$dir/$(basename "$0" .sh)-$(date +%Y%m%d-%H%M%S)-$$.sh"
        if cp "$0" "$copy" 2>/dev/null; then
            chmod 700 "$copy" 2>/dev/null || true
            script="$copy"
        fi
    fi
    if [ ! -f "$script" ]; then
        echo "Cannot detach the update: $0 is not a file." >&2
        return 1
    fi

    mkdir -p "$(dirname "$log_file")" 2>/dev/null || true
    if command -v setsid >/dev/null 2>&1; then
        setsid bash "$script" "$@" >>"$log_file" 2>&1 </dev/null &
    else
        /usr/bin/perl -e 'use POSIX (); POSIX::setsid(); exec @ARGV; die "exec failed: $!"' \
            bash "$script" "$@" >>"$log_file" 2>&1 </dev/null &
    fi
    disown 2>/dev/null || true
    echo "AuditReady client update detached; log: $log_file" >&2
}

should_detach() {
    [ -n "${AUDITREADY_UPDATE_DETACHED:-}" ] && return 1
    # Not a terminal: launched by the agent (stdout is a log file) or a job.
    [ ! -t 1 ] && return 0
    # Interactive, but the parent is still the agent.
    local parent
    parent=$(ps -o comm= -p "$PPID" 2>/dev/null || true)
    case "$(basename "${parent:-}")" in
        auditready) return 0 ;;
    esac
    return 1
}

default_log_file() {
    if [ "$EUID" -eq 0 ]; then
        printf '%s\n' "/var/log/auditready-update-client.log"
    else
        printf '%s\n' "${HOME}/Library/Logs/AuditReady/update-client.log"
    fi
}

# Print the ProgramArguments entries of a LaunchAgent plist, one per line.
plist_argv() {
    local plist="$1"
    local index=0
    local value
    while value=$(/usr/libexec/PlistBuddy -c "Print :ProgramArguments:${index}" "$plist" 2>/dev/null); do
        printf '%s\n' "$value"
        index=$((index + 1))
    done
}

plist_program() {
    plist_argv "$1" | head -n 1
}

plist_config() {
    plist_argv "$1" | awk 'previous == "--config" { print; exit } { previous = $0 }'
}

plist_log() {
    /usr/libexec/PlistBuddy -c "Print :StandardOutPath" "$1" 2>/dev/null || true
}

write_plist() {
    # write_plist <plist> <binary> <config> <log>
    local plist="$1" binary="$2" config="$3" log="$4"
    mkdir -p "$(dirname "$plist")" 2>/dev/null || true
    cat > "$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>${LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>${binary}</string>
        <string>--config</string>
        <string>${config}</string>
        <string>--mode</string>
        <string>client</string>
    </array>
    <key>WorkingDirectory</key>
    <string>$(dirname "$config")</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>${log}</string>
    <key>StandardErrorPath</key>
    <string>${log}</string>
</dict>
</plist>
EOF
    chmod 644 "$plist" 2>/dev/null || true
}

CLIENT_RUNNING=1

restart_client() {
    # restart_client <plist> <uid> <owner>
    local plist="$1" uid="$2" owner="$3"
    [ -f "$plist" ] || return 0
    if [ -z "$uid" ]; then
        CLIENT_RUNNING=0
        echo "No logged-in GUI user; the client agent starts at the next login."
        return 0
    fi
    local domain="gui/${uid}/${LABEL}"
    if launchctl print "$domain" >/dev/null 2>&1; then
        launchctl kickstart -k "$domain" >/dev/null 2>&1 || true
    else
        # kickstart only works on a loaded job; bootstrap it back first.
        launchctl bootstrap "gui/${uid}" "$plist" >/dev/null 2>&1 || true
        launchctl enable "$domain" >/dev/null 2>&1 || true
        launchctl kickstart -k "$domain" >/dev/null 2>&1 || true
    fi
    if launchctl print "$domain" 2>/dev/null | grep -q 'state = running'; then
        CLIENT_RUNNING=1
        echo "Client agent restarted for ${owner:-the logged-in user}."
        echo "Its tray icon should reappear in the menu bar within a few seconds."
    else
        CLIENT_RUNNING=0
        echo "Warning: the client agent for ${owner:-the logged-in user} is not running." >&2
        echo "It will start at the next login; check ${LOG_FILE:-its log} for errors." >&2
    fi
}

set_client_interval() {
    # set_client_interval <config> <system-client:0|1> <owner>
    local file="$1" system_client="$2" owner="$3"
    [ -f "$file" ] || return 0
    local rewrite_ok=0
    if command -v jq >/dev/null 2>&1; then
        if jq '.client.report_interval_seconds = 300' "$file" > "${file}.tmp" 2>/dev/null; then
            mv "${file}.tmp" "$file"
            rewrite_ok=1
        else
            rm -f "${file}.tmp"
        fi
    elif command -v python3 >/dev/null 2>&1; then
        if python3 - "$file" <<'PY'
import json, sys
path = sys.argv[1]
with open(path) as f:
    data = json.load(f)
data.setdefault("client", {})["report_interval_seconds"] = 300
with open(path, "w") as f:
    json.dump(data, f, indent=2)
    f.write("\n")
PY
        then
            rewrite_ok=1
        fi
    fi
    if [ "$rewrite_ok" = "1" ]; then
        echo "Set client.report_interval_seconds = 300 (5 minutes) in ${file}"
    else
        # Non-fatal: the binary is already swapped; don't strand the agent.
        echo "Config rewrite failed; keeping ${file} as-is." >&2
        echo "Set \"client\": { \"report_interval_seconds\": 300 } manually if needed." >&2
    fi
    # The jq/python rewrite replaces the file wholesale, so ownership and mode
    # must be (re)applied or the client agent dies with EACCES.
    if [ "$EUID" -eq 0 ] && [ -n "$owner" ] && [ "$owner" != "root" ]; then
        chown "$owner" "$file" 2>/dev/null || true
    fi
    if [ "$system_client" = "1" ]; then
        # The system client runs as the logged-in user; keep it staff-readable.
        chgrp staff "$file" 2>/dev/null || true
        chmod 640 "$file" 2>/dev/null || true
    else
        chmod 600 "$file" 2>/dev/null || true
    fi
}

# ── Detach before doing anything ────────────────────────────────────────────

if should_detach; then
    LOG_FILE="${LOG_FILE:-$(default_log_file)}"
    mkdir -p "$(dirname "$LOG_FILE")" 2>/dev/null || true
    if ! touch "$LOG_FILE" 2>/dev/null; then
        LOG_FILE="${TMPDIR:-/tmp}/auditready-update-client.log"
        touch "$LOG_FILE" 2>/dev/null || true
    fi
    if detach_update "$LOG_FILE" "$@"; then
        exit 0
    fi
    # Piped execution (`curl ... | bash`) has no file to copy; continue inline
    # rather than failing the update just because it could not detach.
    echo "Continuing without detaching." >&2
fi

# ── Resolve who and what we are updating ────────────────────────────────────

TARGET_USER=$(target_user || true)
TARGET_UID=""
if [ -n "$TARGET_USER" ]; then
    TARGET_UID=$(id -u "$TARGET_USER" 2>/dev/null || true)
fi
TARGET_HOME=""
if [ -n "$TARGET_USER" ]; then
    TARGET_HOME=$(user_home "$TARGET_USER")
fi
[ -n "$TARGET_HOME" ] || TARGET_HOME="$HOME"

# Pick the LaunchAgent to update. An explicit PLIST_PATH wins; otherwise prefer
# the system client when root (script installs) and the user's own agent when
# running unprivileged (Thruster installs).
CLIENT_PLIST="${PLIST_PATH:-}"
if [ -z "$CLIENT_PLIST" ]; then
    if [ "$EUID" -eq 0 ] && [ -f "$SYSTEM_PLIST" ]; then
        CLIENT_PLIST="$SYSTEM_PLIST"
    elif [ -f "${TARGET_HOME}/Library/LaunchAgents/${LABEL}.plist" ]; then
        CLIENT_PLIST="${TARGET_HOME}/Library/LaunchAgents/${LABEL}.plist"
    elif [ -f "$SYSTEM_PLIST" ]; then
        CLIENT_PLIST="$SYSTEM_PLIST"
    else
        # Not registered yet, but a client config may still exist (Thruster
        # wrote it before `service install` failed). Create it after updating.
        CLIENT_PLIST="${TARGET_HOME}/Library/LaunchAgents/${LABEL}.plist"
    fi
fi

IS_SYSTEM_CLIENT=0
if [ "$CLIENT_PLIST" = "$SYSTEM_PLIST" ]; then
    IS_SYSTEM_CLIENT=1
fi

# Root on a headless Mac (no console user) with a per-user install: find the
# user's LaunchAgent so the update still lands on the right binary.
if [ "$EUID" -eq 0 ] && [ -z "$TARGET_USER" ] && [ ! -f "$CLIENT_PLIST" ]; then
    for candidate in /Users/*/Library/LaunchAgents/"${LABEL}".plist; do
        [ -f "$candidate" ] || continue
        CLIENT_PLIST="$candidate"
        TARGET_HOME=$(dirname "$(dirname "$(dirname "$candidate")")")
        TARGET_USER=$(basename "$TARGET_HOME")
        TARGET_UID=$(id -u "$TARGET_USER" 2>/dev/null || true)
        break
    done
fi

# Binary: PLIST_PATH/INSTALL_DIR override, else the LaunchAgent's program, else
# the conventional install locations.
BIN_PATH="${BIN_PATH:-${INSTALL_DIR:+${INSTALL_DIR}/auditready}}"
if [ -z "$BIN_PATH" ] && [ -f "$CLIENT_PLIST" ]; then
    BIN_PATH=$(plist_program "$CLIENT_PLIST" || true)
fi
if [ -z "$BIN_PATH" ]; then
    if [ "$EUID" -eq 0 ]; then
        BIN_CANDIDATES=("/usr/local/bin/auditready" "/Applications/auditready" "${TARGET_HOME}/Applications/auditready" "${TARGET_HOME}/Applications/AuditReady/auditready")
    else
        # Unprivileged: prefer a per-user install over the root-owned binary.
        BIN_CANDIDATES=("${TARGET_HOME}/Applications/auditready" "${TARGET_HOME}/Applications/AuditReady/auditready" "/Applications/auditready" "/usr/local/bin/auditready")
    fi
    for candidate in "${BIN_CANDIDATES[@]}"; do
        if [ -f "$candidate" ]; then
            BIN_PATH="$candidate"
            break
        fi
    done
fi

# Unprivileged re-run on a machine that also has a system install: the system
# binary is root-owned, so there is nothing we can update there. Fall back to
# the user's own (Thruster-style) install if one exists.
if [ "$EUID" -ne 0 ] && [ -n "$BIN_PATH" ] && [ ! -w "$(dirname "$BIN_PATH")" ]; then
    for candidate in \
        "${TARGET_HOME}/Applications/AuditReady/auditready" \
        "${TARGET_HOME}/Applications/auditready" \
        "/Applications/auditready"; do
        if [ -f "$candidate" ] && [ -w "$(dirname "$candidate")" ]; then
            BIN_PATH="$candidate"
            IS_SYSTEM_CLIENT=0
            CLIENT_PLIST="${TARGET_HOME}/Library/LaunchAgents/${LABEL}.plist"
            break
        fi
    done
fi

# Config: PLIST_PATH/CONFIG_FILE override, else the LaunchAgent's --config, else
# the conventional locations (system / Thruster data dir).
CONFIG_FILE="${CONFIG_FILE:-}"
if [ -z "$CONFIG_FILE" ] && [ -f "$CLIENT_PLIST" ]; then
    CONFIG_FILE=$(plist_config "$CLIENT_PLIST" || true)
fi
if [ -z "$CONFIG_FILE" ]; then
    if [ "$EUID" -eq 0 ]; then
        CONFIG_CANDIDATES=("/etc/auditready/appsettings.json" "${TARGET_HOME}/Library/Application Support/rust-updater/data/AuditReady/appsettings.json" "${TARGET_HOME}/Library/Application Support/AuditReady/appsettings.json")
    else
        CONFIG_CANDIDATES=("${TARGET_HOME}/Library/Application Support/rust-updater/data/AuditReady/appsettings.json" "${TARGET_HOME}/Library/Application Support/AuditReady/appsettings.json" "/etc/auditready/appsettings.json")
    fi
    for candidate in "${CONFIG_CANDIDATES[@]}"; do
        if [ -f "$candidate" ]; then
            CONFIG_FILE="$candidate"
            break
        fi
    done
fi
if [ -z "$CONFIG_FILE" ] && [ -n "$BIN_PATH" ] && [ -f "$(dirname "$BIN_PATH")/appsettings.json" ]; then
    CONFIG_FILE="$(dirname "$BIN_PATH")/appsettings.json"
fi

if [ -z "$BIN_PATH" ] || [ ! -f "$BIN_PATH" ]; then
    echo "No existing AuditReady client installation found." >&2
    echo "Checked the LaunchAgent and the usual install folders." >&2
    echo "Use install-macos.sh with MODE=client (or Thruster) for a fresh install." >&2
    exit 1
fi

if [ ! -f "$CLIENT_PLIST" ] && [ -z "$CONFIG_FILE" ]; then
    echo "No client LaunchAgent at ${CLIENT_PLIST} and no appsettings.json found." >&2
    echo "Run install-macos.sh with MODE=client first." >&2
    exit 1
fi

BIN_DIR=$(dirname "$BIN_PATH")
if [ ! -w "$BIN_DIR" ]; then
    echo "Cannot update ${BIN_PATH}: ${BIN_DIR} is not writable by $(id -un)." >&2
    if [ "$EUID" -ne 0 ]; then
        echo "Re-run with sudo (or update the per-user install as its owner)." >&2
    fi
    exit 1
fi

# ── Download and replace the binary ─────────────────────────────────────────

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

if [ "$VERSION" = "latest" ]; then
    VERSION=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" | grep '"tag_name":' | sed -E 's/.*"([^"]+)".*/\1/')
    if [ -z "$VERSION" ]; then
        echo "Failed to determine latest version" >&2
        exit 1
    fi
fi

# Releases package macOS builds as .zip.
ASSET="auditready-${TARGET}.zip"
URL="https://github.com/${REPO}/releases/download/${VERSION}/${ASSET}"

echo "Updating AuditReady client to ${VERSION} for ${TARGET}..."
echo "  Binary: ${BIN_PATH}"
if [ -n "$CONFIG_FILE" ]; then
    echo "  Config: ${CONFIG_FILE}"
fi

TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/auditready-client-update.XXXXXX")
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

# Atomic swap: a running client keeps its old inode, and a crash or full disk
# can never leave a half-written binary behind.
install -m 755 "$NEW_BIN" "${BIN_PATH}.new"
mv -f "${BIN_PATH}.new" "$BIN_PATH"
if [ "$EUID" -eq 0 ] && [ -n "$TARGET_USER" ] && [ "$TARGET_USER" != "root" ]; then
    chown "$TARGET_USER" "$BIN_PATH" 2>/dev/null || true
fi
echo "Updated ${BIN_PATH}"

# Update helper scripts if present in the release archive: next to the binary
# (so a per-user/Thruster install carries its own updater) and, for a system
# install, under the friendly /usr/local/bin names.
install_helper() {
    # install_helper <source-name> <destination-name> <destination-dir>
    local source="$TMP_DIR/auditready/$1" name="$2" dir="$3"
    [ -f "$source" ] || return 0
    install -m 755 "$source" "$dir/$name"
    echo "Updated ${dir}/${name}"
}
install_helper restart-macos.sh restart-macos.sh "$BIN_DIR"
install_helper update-macos.sh update-macos.sh "$BIN_DIR"
install_helper update-client-macos.sh update-client-macos.sh "$BIN_DIR"
if [ "$EUID" -eq 0 ] && [ "$BIN_DIR" != "/usr/local/bin" ]; then
    install_helper restart-macos.sh auditready-restart /usr/local/bin
    install_helper update-macos.sh auditready-update /usr/local/bin
    install_helper update-client-macos.sh auditready-update-client /usr/local/bin
fi
if [ "$EUID" -eq 0 ] && [ -n "$TARGET_USER" ] && [ "$TARGET_USER" != "root" ] && [ "$BIN_DIR" != "/usr/local/bin" ]; then
    chown "$TARGET_USER" "$BIN_DIR"/auditready-restart "$BIN_DIR"/auditready-update \
        "$BIN_DIR"/auditready-update-client "$BIN_DIR"/restart-macos.sh \
        "$BIN_DIR"/update-macos.sh "$BIN_DIR"/update-client-macos.sh 2>/dev/null || true
fi

# ── Config, LaunchAgent and restart ─────────────────────────────────────────

set_client_interval "$CONFIG_FILE" "$IS_SYSTEM_CLIENT" "$TARGET_USER"

if [ -f "$CLIENT_PLIST" ]; then
    LOG_FILE=$(plist_log "$CLIENT_PLIST" || true)
fi
if [ -z "${LOG_FILE:-}" ]; then
    if [ -n "$CONFIG_FILE" ]; then
        LOG_FILE="$(dirname "$CONFIG_FILE")/auditready-client.log"
    else
        LOG_FILE="${TMPDIR:-/tmp}/auditready-client.log"
    fi
fi

if [ ! -f "$CLIENT_PLIST" ]; then
    # Thruster may have written the config but never registered the agent (for
    # example the service install failed). Register it so the update leaves a
    # running tray app instead of a binary nobody starts.
    write_plist "$CLIENT_PLIST" "$BIN_PATH" "$CONFIG_FILE" "$LOG_FILE"
    if [ "$EUID" -eq 0 ] && [ -n "$TARGET_USER" ] && [ "$TARGET_USER" != "root" ]; then
        chown "$TARGET_USER" "$CLIENT_PLIST" 2>/dev/null || true
    fi
    echo "Created ${CLIENT_PLIST}"
fi

# The client runs as the logged-in user, not root, so it must be able to read
# the config and write its log. Repair installs made before this was handled.
if [ "$IS_SYSTEM_CLIENT" = "1" ]; then
    touch "$LOG_FILE" 2>/dev/null || true
    chgrp staff "$LOG_FILE" 2>/dev/null || true
    chmod 664 "$LOG_FILE" 2>/dev/null || true
else
    mkdir -p "$(dirname "$LOG_FILE")" 2>/dev/null || true
    touch "$LOG_FILE" 2>/dev/null || true
    if [ "$EUID" -eq 0 ] && [ -n "$TARGET_USER" ] && [ "$TARGET_USER" != "root" ]; then
        chown "$TARGET_USER" "$LOG_FILE" 2>/dev/null || true
        [ -n "$CONFIG_FILE" ] && chown "$TARGET_USER" "$CONFIG_FILE" 2>/dev/null || true
        chmod 600 "$LOG_FILE" 2>/dev/null || true
    fi
fi

restart_client "$CLIENT_PLIST" "$TARGET_UID" "$TARGET_USER"

echo ""
if [ "$CLIENT_RUNNING" = "1" ]; then
    echo "AuditReady client ${VERSION} is installed and running."
else
    echo "AuditReady client ${VERSION} is installed; the agent starts at the next login."
fi
echo "  Logs:   tail -f ${LOG_FILE}"
