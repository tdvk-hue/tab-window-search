#!/bin/sh
# Builds and installs tab-search for the current user:
#   ~/.local/bin/tab-searchd                        daemon + CLI (Rust)
#   ~/.config/systemd/user/tab-searchd.service      sandboxed user service
#   ~/.local/bin/tab-search-host                    Chrome native-messaging host (Rust)
#   ~/.config/google-chrome/NativeMessagingHosts/local.tab_search.json
#   ~/.local/bin/tab-search-ui                      the tab search window (Super+Shift+A, Rust/GTK)
#   ~/.local/share/tab-search/extension/            the Chrome extension (Rust → WASM);
#       load it once: chrome://extensions → Developer mode → Load unpacked
# Safe to run again; the service is restarted on the new build and its
# snapshot survives (it is saved on stop and reloaded on start).
set -e
cd "$(dirname "$0")/.."     # the Cargo workspace (shared with ai-launcher)
BIN="$HOME/.local/bin/tab-searchd"
UNIT="$HOME/.config/systemd/user"

if ! command -v cargo >/dev/null; then
    echo "Needs Rust first:  sudo dnf install cargo" >&2
    exit 1
fi

echo "== Building tab-searchd and tab-search-host"
cargo build --release --locked -p tab-searchd -p tab-search-host -p tab-search-ui

if [ "${REBUILD_EXTENSION:-0}" = "1" ] || [ ! -f tab-search/extension/dist/manifest.json ]; then
    echo "== Building the Chrome extension (Rust → WASM)"
    sh tab-search/extension/build.sh
else
    echo "== Using prebuilt Chrome extension bundle (pass --rebuild-extension via ./install.sh to rebuild WASM)"
fi

if [ "${SKIP_TESTS:-0}" != "1" ]; then
    echo "== Testing (debug build: uses a throwaway key, never your keyring)"
    cargo test --locked -p tab-searchd -p tab-search-proto -p tab-search-host -p tab-search-ui -p tab-search-ext-worker -p shell-kit -q
fi

echo "== Installing"
mkdir -p "$HOME/.local/bin" "$UNIT"
install -m 755 target/release/tab-searchd "$BIN.new"
mv -f "$BIN.new" "$BIN"
install -m 644 tab-search/systemd/tab-searchd.service "$UNIT/tab-searchd.service"
install -m 644 tab-search/systemd/tab-searchd-bus.service "$UNIT/"
install -m 755 target/release/tab-search-host "$HOME/.local/bin/tab-search-host.new"
mv -f "$HOME/.local/bin/tab-search-host.new" "$HOME/.local/bin/tab-search-host"
# Browsers find the host here; only our pinned extension ID may start it.
# Always install for Google Chrome, and also for Chromium/Brave/Vivaldi/Edge if present.
write_nm() {
    mkdir -p "$1"
    cat > "$1/local.tab_search.json" <<JSON
{
  "name": "local.tab_search",
  "description": "tab-search: private full-text search over open tabs",
  "path": "$HOME/.local/bin/tab-search-host",
  "type": "stdio",
  "allowed_origins": ["chrome-extension://hndhjkehfgbfoiilmfgingockdmjjfde/"]
}
JSON
    chmod 644 "$1/local.tab_search.json"
}
write_nm "$HOME/.config/google-chrome/NativeMessagingHosts"
for browser_cfg in \
    "$HOME/.config/chromium" \
    "$HOME/.config/BraveSoftware/Brave-Browser" \
    "$HOME/.config/vivaldi" \
    "$HOME/.config/microsoft-edge"; do
    [ -d "$browser_cfg" ] && write_nm "$browser_cfg/NativeMessagingHosts"
done
# The window: resident app local.tab.search. The shortcut asks D-Bus to
# activate it (instant when it's running; D-Bus starts it otherwise), and it
# is started hidden at login so the first open is instant too.
install -m 755 target/release/tab-search-ui "$HOME/.local/bin/tab-search-ui.new"
mv -f "$HOME/.local/bin/tab-search-ui.new" "$HOME/.local/bin/tab-search-ui"
mkdir -p "$HOME/.local/share/dbus-1/services" "$HOME/.config/autostart"
cat > "$HOME/.local/share/dbus-1/services/local.tab.search.service" <<SVC
[D-BUS Service]
Name=local.tab.search
Exec=$HOME/.local/bin/tab-search-ui --gapplication-service
SVC
cat > "$HOME/.config/autostart/tab-search-ui.desktop" <<DESK
[Desktop Entry]
Type=Application
Name=Tab search (background)
Exec=$HOME/.local/bin/tab-search-ui --background
NoDisplay=true
X-GNOME-Autostart-enabled=true
DESK
# In Activities / the app grid as "Tab search" (D-Bus activated, so GNOME
# hands it focus properly).
mkdir -p "$HOME/.local/share/applications"
cat > "$HOME/.local/share/applications/local.tab.search.desktop" <<DESK
[Desktop Entry]
Type=Application
Name=Tab search
Comment=Search everything in your open Chrome tabs (Super+Shift+A)
Exec=$HOME/.local/bin/tab-search-ui
Icon=system-search
DBusActivatable=true
StartupNotify=true
Categories=Utility;
Keywords=tabs;chrome;search;youtube;
DESK
update-desktop-database "$HOME/.local/share/applications" 2>/dev/null || true
# Super+Shift+A. Preferably bound by the AI Launcher's GNOME extension
# (key `tabs-shortcut`): a shell keybinding opens the window in front, the
# same way the Copilot key opens the launcher. Older extension: fall back to
# a gsd custom keybinding (can open behind the current window).
KB=/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/tab-search/
KBS=/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings
EXT_SCHEMAS="$HOME/.local/share/gnome-shell/extensions/tab-window-search@tdvk-hue/schemas"
LIST=$(dconf read $KBS)
if gsettings --schemadir "$EXT_SCHEMAS" list-keys org.gnome.shell.extensions.ai-launcher 2>/dev/null | grep -qx tabs-shortcut; then
    dconf reset -f "$KB"
    case "$LIST" in
        *"'$KB'"*)
            NEW=$(printf '%s' "$LIST" | sed -e "s#, '$KB'##; s#'$KB', ##; s#'$KB'##")
            [ "$NEW" = "[]" ] && NEW="@as []"
            dconf write $KBS "$NEW" ;;
    esac
    echo "Shortcut: Super+Shift+A is bound by the AI Launcher extension (takes effect after logging in again)"
else
    dconf write "${KB}name" "'Tab search'"
    dconf write "${KB}command" "'gdbus call --session --dest local.tab.search --object-path /local/tab/search --method org.freedesktop.Application.Activate {}'"
    dconf write "${KB}binding" "'<Super><Shift>a'"
    case "$LIST" in
        *"$KB"*) ;;
        ""|"@as []") dconf write $KBS "['$KB']" ;;
        *) dconf write $KBS "${LIST%]}, '$KB']" ;;
    esac
fi
# Wait for the old one to leave the bus: the shell extension tracks the owner.
pkill -x tab-search-ui 2>/dev/null && sleep 1 || true
if [ -n "$WAYLAND_DISPLAY$DISPLAY" ]; then
    setsid "$HOME/.local/bin/tab-search-ui" --background >/dev/null 2>&1 < /dev/null &
fi

EXTDIR="$HOME/.local/share/tab-search/extension"
rm -rf "$EXTDIR"
mkdir -p "$EXTDIR"
cp -r tab-search/extension/dist/. "$EXTDIR/"
systemctl --user daemon-reload
systemctl --user enable tab-searchd.service >/dev/null 2>&1
systemctl --user restart tab-searchd.service

sleep 0.5
echo "== Checking the sandbox"
"$BIN" doctor || { echo "doctor found problems (see above)"; exit 1; }

echo
echo "Chrome extension: $EXTDIR"
echo "  First time: chrome://extensions → Developer mode (top right) → Load unpacked → choose that folder."
echo "  After updates: press ↻ on the tab-search card in chrome://extensions."
echo "Tab search window: Super+Shift+A"
