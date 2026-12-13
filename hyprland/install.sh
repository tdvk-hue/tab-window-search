#!/bin/sh
# Installs Tab & Window Search on Hyprland / Omarchy for the current user.
# No root needed. Safe to run again after changes.
#
#   ~/.local/bin/                 ai-launcher, tab-search-ui, tab-searchd, tab-search-host,
#                                 tws-hypr-helper (stands in for the GNOME extension)
#   ~/.config/systemd/user/       tws-hypr-helper, tab-searchd (+ its filtered bus)
#   ~/.config/hypr/tab-window-search.lua   window rules, shortcuts, autostart
#   ~/.local/share/tab-search/extension    the Chrome extension (load unpacked once)
#
# Needs: rust (rustup), gtk4, glib2, xdg-dbus-proxy, grim. All but Rust ship with Omarchy.
set -e
cd "$(dirname "$0")/.."
PATH="$HOME/.cargo/bin:$PATH"
BIN="$HOME/.local/bin"
UNIT="$HOME/.config/systemd/user"

for p in cargo glib-compile-schemas xdg-dbus-proxy grim hyprctl; do
    command -v "$p" >/dev/null || { echo "Missing: $p" >&2; exit 1; }
done

echo "== Building"
cargo build --release -p ai-launcher -p tab-search-ui -p tab-searchd -p tab-search-host -p tws-hypr-helper

echo "== Installing programs"
mkdir -p "$BIN" "$UNIT"
for b in ai-launcher tab-search-ui tab-searchd tab-search-host tws-hypr-helper; do
    install -m 755 "target/release/$b" "$BIN/$b.new"
    mv -f "$BIN/$b.new" "$BIN/$b"
done

echo "== Settings schema (shared look and behaviour)"
SCHEMAS="$HOME/.local/share/glib-2.0/schemas"
mkdir -p "$SCHEMAS"
install -m 644 ai-launcher/extension/schemas/*.gschema.xml "$SCHEMAS/"
glib-compile-schemas --strict "$SCHEMAS"

echo "== Services"
install -m 644 hyprland/tws-hypr-helper.service "$UNIT/"
install -m 644 tab-search/systemd/tab-searchd.service tab-search/systemd/tab-searchd-bus.service "$UNIT/"

# Browsers find the host here; only our pinned extension ID may start it.
write_nm() {
    mkdir -p "$1"
    cat > "$1/local.tab_search.json" <<JSON
{
  "name": "local.tab_search",
  "description": "tab-search: private full-text search over open tabs",
  "path": "$BIN/tab-search-host",
  "type": "stdio",
  "allowed_origins": ["chrome-extension://hndhjkehfgbfoiilmfgingockdmjjfde/"]
}
JSON
    chmod 644 "$1/local.tab_search.json"
}
write_nm "$HOME/.config/google-chrome/NativeMessagingHosts"
for cfg in "$HOME/.config/chromium" "$HOME/.config/BraveSoftware/Brave-Browser" "$HOME/.config/vivaldi" "$HOME/.config/microsoft-edge"; do
    [ -d "$cfg" ] && write_nm "$cfg/NativeMessagingHosts"
done

# The tab search window is D-Bus activated: the shortcut asks the bus, which
# starts it if it is not running.
mkdir -p "$HOME/.local/share/dbus-1/services"
cat > "$HOME/.local/share/dbus-1/services/local.tab.search.service" <<SVC
[D-BUS Service]
Name=local.tab.search
Exec=$BIN/tab-search-ui --gapplication-service
SVC

EXTDIR="$HOME/.local/share/tab-search/extension"
rm -rf "$EXTDIR"
mkdir -p "$EXTDIR"
cp -r tab-search/extension/dist/. "$EXTDIR/"

echo "== Hyprland rules and shortcuts"
HYPR="$HOME/.config/hypr"
install -m 755 hyprland/video-in-window "$BIN/video-in-window"
install -m 755 hyprland/expose-update "$BIN/expose-update"
install -m 644 hyprland/tab-window-search.lua "$HYPR/tab-window-search.lua"
if ! grep -q 'require("hypr.tab-window-search")' "$HYPR/hyprland.lua"; then
    cp "$HYPR/hyprland.lua" "$HYPR/hyprland.lua.bak.$(date +%s)"
    sed -i 's|^require("hypr.autostart")$|require("hypr.autostart")\nrequire("hypr.tab-window-search")|' "$HYPR/hyprland.lua"
fi
hyprctl reload >/dev/null
errors=$(hyprctl configerrors)
[ -z "$errors" ] || { echo "Hyprland config errors: $errors" >&2; exit 1; }

echo "== Starting"
systemctl --user daemon-reload
systemctl --user enable tws-hypr-helper.service tab-searchd.service >/dev/null 2>&1
systemctl --user restart tws-hypr-helper.service tab-searchd.service
pkill -x ai-launcher 2>/dev/null || true
pkill -x tab-search-ui 2>/dev/null || true
sleep 0.5
setsid "$BIN/ai-launcher" --background >/dev/null 2>&1 < /dev/null &
setsid "$BIN/tab-search-ui" --background >/dev/null 2>&1 < /dev/null &

sleep 0.5
echo "== Checking the sandbox"
"$BIN/tab-searchd" doctor || echo "doctor found problems (see above)"

echo
echo "Chrome extension: $EXTDIR"
echo "  First time: chrome://extensions → Developer mode → Load unpacked → that folder,"
echo "  then open its popup and click Allow."
echo "Shortcuts: Super+Alt+A or the Copilot key = AI Launcher; Super+Shift+A or the Settings key = Tab search."
