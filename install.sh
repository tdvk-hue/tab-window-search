#!/bin/sh
# Universal installer for Tab & Window Search:
#   - GNOME Shell Dual Kawase Glass + live previews extension
#   - AI Launcher (GTK4, Super+Alt+A)
#   - Tab Search UI, daemon, host & Chrome/Chromium extension (Super+Shift+A)
set -e
cd "$(dirname "$0")"

MODE=all
SKIP_TESTS=0

usage() {
    cat <<'EOF'
Usage: ./install.sh [OPTIONS]

Options:
  --all             Install GNOME extension, AI Launcher, and Tab Search (default)
  --tabs-only       Install only Tab Search (+ GNOME extension if GTK4 extension deps exist)
  --launcher-only   Install only AI Launcher and the GNOME extension
  --skip-tests      Skip the Rust debug test pass during installation
  -h, --help        Show this help message
EOF
}

for arg in "$@"; do
    case "$arg" in
        --all) MODE=all ;;
        --tabs-only) MODE=tabs ;;
        --launcher-only) MODE=launcher ;;
        --skip-tests) SKIP_TESTS=1 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "Unknown option: $arg" >&2; usage >&2; exit 1 ;;
    esac
done
export SKIP_TESTS

missing=""
need() {
    command -v "$1" >/dev/null 2>&1 || missing="$missing $1"
}

need cargo
need rustc
need pkg-config
need glib-compile-schemas
if [ "$MODE" = "all" ] || [ "$MODE" = "tabs" ]; then
    need wasm-opt
    need xdg-dbus-proxy
fi

if ! pkg-config --exists gtk4 2>/dev/null; then
    missing="$missing gtk4-dev"
fi

WB="${WASM_BINDGEN:-$(command -v wasm-bindgen || echo "$HOME/.cargo/bin/wasm-bindgen")}"
if { [ "$MODE" = "all" ] || [ "$MODE" = "tabs" ]; } && [ ! -x "$WB" ]; then
    missing="$missing wasm-bindgen-cli"
fi

if [ -n "$missing" ]; then
    echo "Missing prerequisites:$missing" >&2
    cat >&2 <<'EOF'

Install system dependencies for your distro:
  Fedora:
    sudo dnf install cargo rust gcc pkgconf-pkg-config gtk4-devel glib2-devel binaryen xdg-dbus-proxy
  Ubuntu / Debian (24.04+):
    sudo apt install cargo rustc build-essential pkg-config libgtk-4-dev libglib2.0-bin binaryen xdg-dbus-proxy
  Arch Linux:
    sudo pacman -S rust pkgconf gtk4 glib2 binaryen xdg-dbus-proxy

Then ensure the WASM target & CLI match Cargo.toml / tab-search/extension/build.sh:
  rustup target add wasm32-unknown-unknown
  cargo install wasm-bindgen-cli --version 0.2.130 --locked
EOF
    exit 1
fi

if [ "$MODE" = "all" ] || [ "$MODE" = "launcher" ]; then
    sh ai-launcher/install.sh
fi

if [ "$MODE" = "all" ] || [ "$MODE" = "tabs" ]; then
    if [ "$MODE" = "tabs" ]; then
        # Still install extension schemas + glass backend if not installed yet
        sh ai-launcher/install.sh
    fi
    sh tab-search/install.sh
fi

echo
echo "=== Tab & Window Search installed ==="
echo "1. Log out and log back in once so GNOME Shell loads the updated glass extension."
echo "2. In Chrome / Chromium / Brave:"
echo "   - Open chrome://extensions"
echo "   - Enable Developer mode (top right)"
echo "   - Click 'Load unpacked' and choose: $HOME/.local/share/tab-search/extension"
echo "   - Click the extension toolbar icon and allow reading page text."
echo "3. Shortcuts:"
echo "   - Super+Shift+A → Tab Search (press Ctrl+, or click Settings inside to customize)"
echo "   - Super+Alt+A   → Window & AI App Searcher"
