#!/usr/bin/env bash
set -euo pipefail

BINARY_NAME="napd"
INSTALL_BIN="/usr/local/bin/$BINARY_NAME"
SERVICE_FILE="$BINARY_NAME.service"
USER_SYSTEMD_DIR="$HOME/.config/systemd/user"

echo "==> Checking build dependencies..."
if ! pkg-config --exists libpipewire-0.3 2>/dev/null; then
    echo "ERROR: libpipewire-0.3 development headers not found."
    echo "Install with:"
    echo "  Debian/Ubuntu: sudo apt install libpipewire-0.3-dev"
    echo "  Fedora:        sudo dnf install pipewire-devel"
    echo "  ALT Linux:     sudo apt-get install libpipewire-devel"
    exit 1
fi

echo "==> Building release binary..."
cargo build --release

echo "==> Installing binary to $INSTALL_BIN..."
sudo install -Dm755 "target/release/$BINARY_NAME" "$INSTALL_BIN"

echo "==> Installing systemd user service..."
mkdir -p "$USER_SYSTEMD_DIR"
cp "$SERVICE_FILE" "$USER_SYSTEMD_DIR/$SERVICE_FILE"

systemctl --user daemon-reload

echo "==> Enabling and starting $BINARY_NAME.service..."
systemctl --user enable --now "$SERVICE_FILE"

echo
echo "Done. Status:"
systemctl --user status "$BINARY_NAME.service" --no-pager || true
