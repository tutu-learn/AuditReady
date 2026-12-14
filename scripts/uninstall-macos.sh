#!/usr/bin/env bash
set -euo pipefail

# Uninstall AuditReady from macOS.
# Removes the LaunchDaemon, LaunchAgent, binary, helper scripts, and config.
#
# Download and run:
#   wget -q https://raw.githubusercontent.com/tutu-learn/AuditReady/main/scripts/uninstall-macos.sh
#   chmod +x uninstall-macos.sh
#   sudo ./uninstall-macos.sh

INSTALL_DIR="${INSTALL_DIR:-}"
CONFIG_DIR="${CONFIG_DIR:-}"
PLIST_LABEL="com.auditready.agent"
PLIST_PATH="/Library/LaunchDaemons/${PLIST_LABEL}.plist"
CLIENT_PLIST_LABEL="com.auditready.client"
CLIENT_PLIST_PATH="/Library/LaunchAgents/${CLIENT_PLIST_LABEL}.plist"

# Per-user client install (installed without sudo, e.g. by install-macos.sh
# MODE=client as a normal user, or by Thruster): remove only this user's
# LaunchAgent, binary and config. System installs still need sudo.
if [ "$EUID" -ne 0 ]; then
    USER_PLIST="$HOME/Library/LaunchAgents/${CLIENT_PLIST_LABEL}.plist"
    USER_INSTALL_DIR="${INSTALL_DIR:-$HOME/Applications/AuditReady}"
    USER_CONFIG_DIR="${CONFIG_DIR:-$HOME/Library/Application Support/AuditReady}"

    if [ -f "$USER_PLIST" ]; then
        launchctl bootout "gui/$(id -u)" "$USER_PLIST" >/dev/null 2>&1 || true
        rm -f "$USER_PLIST"
        echo "Removed ${USER_PLIST}"
    fi
    rm -f "${USER_INSTALL_DIR}/auditready" \
        "${USER_INSTALL_DIR}/auditready-restart" \
        "${USER_INSTALL_DIR}/auditready-update" \
        "${USER_INSTALL_DIR}/auditready-update-client" \
        "${USER_INSTALL_DIR}/restart-macos.sh" \
        "${USER_INSTALL_DIR}/update-macos.sh" \
        "${USER_INSTALL_DIR}/update-client-macos.sh"
    rmdir "$USER_INSTALL_DIR" >/dev/null 2>&1 || true
    rm -rf "$USER_CONFIG_DIR"
    echo "Removed ${USER_INSTALL_DIR} and ${USER_CONFIG_DIR}"
    echo ""
    echo "AuditReady has been uninstalled for $(id -un)."
    exit 0
fi

INSTALL_DIR="${INSTALL_DIR:-/usr/local/bin}"
CONFIG_DIR="${CONFIG_DIR:-/etc/auditready}"

# Stop and remove the root LaunchDaemon.
if [ -f "$PLIST_PATH" ]; then
    if launchctl list "$PLIST_LABEL" >/dev/null 2>&1; then
        launchctl unload "$PLIST_PATH" >/dev/null 2>&1 || true
    fi
    rm -f "$PLIST_PATH"
    echo "Removed ${PLIST_PATH}"
fi

# Stop and remove the per-user LaunchAgent.
if [ -f "$CLIENT_PLIST_PATH" ]; then
    CONSOLE_USER=$(stat -f '%Su' /dev/console 2>/dev/null || true)
    if [ -n "$CONSOLE_USER" ] && [ "$CONSOLE_USER" != "root" ]; then
        CONSOLE_UID=$(id -u "$CONSOLE_USER")
        launchctl bootout "gui/${CONSOLE_UID}" "$CLIENT_PLIST_PATH" >/dev/null 2>&1 || true
    fi
    rm -f "$CLIENT_PLIST_PATH"
    echo "Removed ${CLIENT_PLIST_PATH}"
fi

# Remove binary and helper scripts.
rm -f "${INSTALL_DIR}/auditready"
rm -f "${INSTALL_DIR}/auditready-restart"
rm -f "${INSTALL_DIR}/auditready-update"
rm -f "${INSTALL_DIR}/auditready-update-client"
echo "Removed binaries from ${INSTALL_DIR}"

# Remove config and logs.
rm -rf "$CONFIG_DIR"
echo "Removed ${CONFIG_DIR}"

echo ""
echo "AuditReady has been uninstalled."
