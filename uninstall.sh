#!/usr/bin/env bash
set -euo pipefail

BINARY_NAME="napd"
INSTALL_BIN="/usr/local/bin/$BINARY_NAME"
SERVICE_FILE="$BINARY_NAME.service"
USER_SYSTEMD_DIR="$HOME/.config/systemd/user"

echo "==> Stopping and disabling $BINARY_NAME.service..."
systemctl --user disable --now "$SERVICE_FILE" 2>/dev/null || true

echo "==> Removing systemd user service..."
rm -f "$USER_SYSTEMD_DIR/$SERVICE_FILE"
systemctl --user daemon-reload

echo "==> Removing binary $INSTALL_BIN..."
sudo rm -f "$INSTALL_BIN"

echo "Done."
