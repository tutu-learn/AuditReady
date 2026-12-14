#!/usr/bin/env bash
set -euo pipefail

# Update an existing AuditReady installation on macOS to the latest (or a
# given) release. Keeps the existing configuration and LaunchDaemon; only
# replaces the binary and helper scripts.
#
# Two install styles are handled:
#
#   * root agent + system client — installed by `sudo ./install-macos.sh`:
#     /usr/local/bin/auditready, /etc/auditready, /Library/LaunchDaemons and
#     /Library/LaunchAgents (run this script with sudo).
#   * per-user client only — installed by Thruster / `auditready service
#     install` with no admin rights: ~/Library/LaunchAgents/com.auditready.client.plist.
#     Running this script without sudo updates that install instead.
#
# Run it directly:
#   sudo ./update-macos.sh
#   VERSION=nightly-2026-08-28-120000 sudo ./update-macos.sh
#
# Like the Windows updater it re-runs detached in a new session when started by
# the agent, so stopping/restarting the services cannot kill the update halfway.

REPO="${REPO:-tutu-learn/AuditReady}"
VERSION="${VERSION:-latest}"
INSTALL_DIR="${INSTALL_DIR:-/usr/local/bin}"
CONFIG_DIR="${CONFIG_DIR:-/etc/auditready}"
CONFIG_FILE="${CONFIG_FILE:-${CONFIG_DIR}/appsettings.json}"
PLIST_LABEL="com.auditready.agent"
PLIST_PATH="${PLIST_PATH:-/Library/LaunchDaemons/${PLIST_LABEL}.plist}"
CLIENT_LABEL="com.auditready.client"
SYSTEM_CLIENT_PLIST="/Library/LaunchAgents/${CLIENT_LABEL}.plist"

# ── Small helpers ───────────────────────────────────────────────────────────

console_user() {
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

# Re-run the update in a new session and exit. macOS has no setsid(1), but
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
    echo "AuditReady update detached; log: $log_file" >&2
}

should_detach() {
    [ -n "${AUDITREADY_UPDATE_DETACHED:-}" ] && return 1
    [ ! -t 1 ] && return 0
    local parent
    parent=$(ps -o comm= -p "$PPID" 2>/dev/null || true)
    case "$(basename "${parent:-}")" in
        auditready) return 0 ;;
    esac
    return 1
}

default_log_file() {
    if [ "$EUID" -eq 0 ]; then
        printf '%s\n' "/var/log/auditready-update.log"
    else
        printf '%s\n' "${HOME}/Library/Logs/AuditReady/update.log"
    fi
}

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

# Download update-client-macos.sh from the matching tag, falling back to main
# when a store build version is not a GitHub tag (older builds shipped no
# client helper inside the zip).
fetch_client_helper() {
    local dest="$1" ref="$VERSION"
    [ "$ref" = "latest" ] && ref="main"
    if curl -fsSL "https://raw.githubusercontent.com/${REPO}/${ref}/scripts/update-client-macos.sh" \
            -o "$dest" 2>/dev/null; then
        return 0
    fi
    curl -fsSL "https://raw.githubusercontent.com/${REPO}/main/scripts/update-client-macos.sh" -o "$dest"
}

# Find the per-user client installs (Thruster / `auditready service install`).
per_user_client_plists() {
    local candidate
    for candidate in /Users/*/Library/LaunchAgents/"${CLIENT_LABEL}".plist; do
        [ -f "$candidate" ] || continue
        printf '%s\n' "$candidate"
    done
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
    local domain="gui/${uid}/${CLIENT_LABEL}"
    if launchctl print "$domain" >/dev/null 2>&1; then
        launchctl kickstart -k "$domain" >/dev/null 2>&1 || true
    else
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
        echo "It will start at the next login; check its log for errors." >&2
    fi
}

restart_client_agents() {
    # restart_client_agents <updated-binary>
    local updated_bin="$1"
    local console plist user bin uid
    console=$(console_user || true)
    if [ -f "$SYSTEM_CLIENT_PLIST" ] && [ -n "$console" ]; then
        restart_client "$SYSTEM_CLIENT_PLIST" "$(id -u "$console" 2>/dev/null || true)" "$console"
    fi
    while IFS= read -r plist; do
        [ -n "$plist" ] || continue
        user=$(basename "$(dirname "$(dirname "$(dirname "$plist")")")")
        bin=$(plist_program "$plist" || true)
        # A per-user client can have its own binary (Thruster installs are
        # independent). Only restart the ones that now run the new binary.
        if [ -n "$updated_bin" ] && [ "$bin" != "$updated_bin" ]; then
            echo "${user}'s client agent runs ${bin}; not touched by this update."
            continue
        fi
        uid=$(id -u "$user" 2>/dev/null || true)
        restart_client "$plist" "$uid" "$user"
    done < <(per_user_client_plists)
}

ensure_client_interval() {
    # ensure_client_interval <config> <system-client:0|1>
    local file="$1" system_client="$2"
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
        # macOS ships python3 via the CLT; fall back to it when jq is absent.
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
        # Non-fatal: the binary is already swapped; don't strand the daemon.
        echo "Config rewrite failed; keeping ${file} as-is." >&2
        echo "Set \"client\": { \"report_interval_seconds\": 300 } manually if needed." >&2
    fi
    # The jq rewrite replaces the file wholesale, so group and mode must be
    # (re)applied or the client agent dies with EACCES.
    if [ "$system_client" = "1" ]; then
        chgrp staff "$file" 2>/dev/null || true
        chmod 640 "$file" 2>/dev/null || true
    fi
}

# ── Detach before touching services ─────────────────────────────────────────

if should_detach; then
    LOG_FILE="${LOG_FILE:-$(default_log_file)}"
    mkdir -p "$(dirname "$LOG_FILE")" 2>/dev/null || true
    if ! touch "$LOG_FILE" 2>/dev/null; then
        LOG_FILE="${TMPDIR:-/tmp}/auditready-update.log"
        touch "$LOG_FILE" 2>/dev/null || true
    fi
    if detach_update "$LOG_FILE" "$@"; then
        exit 0
    fi
    # Piped execution (`curl ... | bash`) has no file to copy; continue inline
    # rather than failing the update just because it could not detach.
    echo "Continuing without detaching." >&2
fi

# ── Is there a root installation, or only a per-user client? ────────────────

ROOT_INSTALL=0
if [ -f "$PLIST_PATH" ] || [ -f "${INSTALL_DIR}/auditready" ]; then
    ROOT_INSTALL=1
fi

if [ "$ROOT_INSTALL" != "1" ]; then
    # A Thruster / `auditready service install` machine has no root daemon.
    # Hand over to the client updater, using the copy that ships next to the
    # installed binary or the one from the matching release.
    TARGET_USER="${SUDO_USER:-$(console_user || true)}"
    [ "$TARGET_USER" = "root" ] && TARGET_USER=""
    TARGET_HOME=""
    if [ -n "$TARGET_USER" ]; then
        TARGET_HOME=$(user_home "$TARGET_USER")
    fi
    [ -n "$TARGET_HOME" ] || TARGET_HOME="$HOME"

    HAVE_CLIENT=0
    [ -f "${TARGET_HOME}/Library/LaunchAgents/${CLIENT_LABEL}.plist" ] && HAVE_CLIENT=1
    [ -f "${TARGET_HOME}/Applications/AuditReady/auditready" ] && HAVE_CLIENT=1
    [ -f "${TARGET_HOME}/Applications/auditready" ] && HAVE_CLIENT=1
    [ -f "/Applications/auditready" ] && HAVE_CLIENT=1
    [ -f "${TARGET_HOME}/Library/Application Support/rust-updater/data/AuditReady/appsettings.json" ] && HAVE_CLIENT=1
    [ -n "$(per_user_client_plists)" ] && HAVE_CLIENT=1

    if [ "$HAVE_CLIENT" != "1" ]; then
        echo "No existing AuditReady installation found." >&2
        echo "Use install-macos.sh for a fresh install." >&2
        exit 1
    fi

    HELPER=""
    for candidate in \
        "${TARGET_HOME}/Applications/AuditReady/update-client-macos.sh" \
        "${TARGET_HOME}/Applications/auditready-update-client" \
        "${TARGET_HOME}/Applications/update-client-macos.sh" \
        "/usr/local/bin/auditready-update-client"; do
        if [ -f "$candidate" ]; then
            HELPER="$candidate"
            break
        fi
    done
    if [ -z "$HELPER" ]; then
        # Older releases did not ship update-client-macos.sh inside the zip;
        # fetch the matching script rather than failing the update.
        HELPER=$(mktemp "${TMPDIR:-/tmp}/update-client-macos.XXXXXX")
        echo "Fetching the client updater..."
        fetch_client_helper "$HELPER"
        chmod 700 "$HELPER"
    fi
    echo "No root AuditReady daemon; updating the per-user client with ${HELPER}."
    exec bash "$HELPER" "$@"
fi

# Updating the system daemon requires root.
if [ "$EUID" -ne 0 ]; then
    echo "This script must be run as root to update the system-wide install (try with sudo)." >&2
    exit 1
fi

# ── Download and replace the system binary ──────────────────────────────────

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

# Releases package macOS builds as .zip (see release.yml).
ASSET="auditready-${TARGET}.zip"
URL="https://github.com/${REPO}/releases/download/${VERSION}/${ASSET}"

echo "Updating AuditReady to ${VERSION} for ${TARGET}..."

TMP_DIR=$(mktemp -d "${TMPDIR:-/tmp}/auditready-update.XXXXXX")
DAEMON_STOPPED=0

# Never return with the agent down because the update failed halfway: the
# daemon is unloaded before the binary is replaced, so put it back on any exit.
restore_daemon() {
    if [ "$DAEMON_STOPPED" = "1" ] && [ -f "$PLIST_PATH" ]; then
        launchctl load -w "$PLIST_PATH" >/dev/null 2>&1 || true
    fi
    rm -rf "$TMP_DIR"
}
trap 'status=$?; restore_daemon; exit $status' EXIT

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

# Unload the daemon before replacing the binary.
if [ -f "$PLIST_PATH" ] && launchctl list "$PLIST_LABEL" >/dev/null 2>&1; then
    DAEMON_STOPPED=1
    launchctl unload "$PLIST_PATH" >/dev/null 2>&1 || true
fi

# Atomic swap, so a failed copy can never leave a truncated binary behind.
mkdir -p "$INSTALL_DIR"
install -m 755 "$NEW_BIN" "${INSTALL_DIR}/auditready.new"
mv -f "${INSTALL_DIR}/auditready.new" "${INSTALL_DIR}/auditready"
echo "Updated ${INSTALL_DIR}/auditready"

# Update helper scripts if present in the release archive.
install_helper() {
    # install_helper <source-name> <destination-name>
    local source="$TMP_DIR/auditready/$1" name="$2"
    [ -f "$source" ] || return 0
    install -m 755 "$source" "${INSTALL_DIR}/${name}"
    echo "Updated ${INSTALL_DIR}/${name}"
}
install_helper restart-macos.sh auditready-restart
install_helper update-macos.sh auditready-update
install_helper update-client-macos.sh auditready-update-client

# Older releases did not bundle update-client-macos.sh; fetch it so the client
# helper (used by the portal's "Update agent" action) always exists afterwards.
if [ ! -f "${INSTALL_DIR}/auditready-update-client" ]; then
    if fetch_client_helper "${INSTALL_DIR}/auditready-update-client"; then
        chmod 755 "${INSTALL_DIR}/auditready-update-client"
        echo "Installed ${INSTALL_DIR}/auditready-update-client"
    else
        echo "Warning: could not install auditready-update-client." >&2
    fi
fi

# Enforce a 5-minute client reporting interval. Updating the binary alone never
# touches the config, so an install with a slower interval would keep it
# forever. Rewrites client.report_interval_seconds, preserving all other
# settings.
if [ -f "$CONFIG_FILE" ]; then
    ensure_client_interval "$CONFIG_FILE" "$([ -f "$SYSTEM_CLIENT_PLIST" ] && echo 1 || echo 0)"
elif [ -f "$SYSTEM_CLIENT_PLIST" ]; then
    # Still repair permissions: a previous installer may have left the config
    # root-only, which kills the client agent with EACCES.
    chgrp staff "$CONFIG_FILE" 2>/dev/null || true
    chmod 640 "$CONFIG_FILE" 2>/dev/null || true
fi

# ── Start everything again ──────────────────────────────────────────────────

DAEMON_OK=1
if [ "$DAEMON_STOPPED" = "1" ]; then
    if launchctl load -w "$PLIST_PATH"; then
        DAEMON_STOPPED=0
        echo ""
        echo "AuditReady ${VERSION} is installed and running."
        echo "  Status:  sudo launchctl list ${PLIST_LABEL}"
        echo "  Logs:    sudo tail -f ${CONFIG_DIR}/auditready.log"
        echo "  Restart: sudo auditready-restart"
    else
        DAEMON_STOPPED=0
        DAEMON_OK=0
        echo ""
        echo "Updated, but the daemon failed to load. Check the logs:" >&2
        echo "  sudo tail -n 50 ${CONFIG_DIR}/auditready.log" >&2
    fi
else
    echo "No ${PLIST_LABEL} daemon loaded; binary updated, start the agent manually."
fi

# The client LaunchAgent shares the same binary; kick it so it picks up the
# new version (KeepAlive only restarts it after it exits on its own).
if [ -f "$SYSTEM_CLIENT_PLIST" ]; then
    touch "${CONFIG_DIR}/auditready-client.log" 2>/dev/null || true
    chgrp staff "${CONFIG_DIR}/auditready-client.log" 2>/dev/null || true
    chmod 664 "${CONFIG_DIR}/auditready-client.log" 2>/dev/null || true
fi
restart_client_agents "${INSTALL_DIR}/auditready"

if [ "$DAEMON_OK" != "1" ]; then
    exit 1
fi

echo ""
if [ "$CLIENT_RUNNING" = "1" ]; then
    echo "Client agents sharing ${INSTALL_DIR}/auditready were restarted."
    echo "A tray icon should reappear in the menu bar within a few seconds."
else
    echo "Updated. Client agents that are not running start at the next login."
fi
