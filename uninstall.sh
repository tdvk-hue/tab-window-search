#!/bin/sh
# Uninstalls Tab & Window Search components cleanly.
# Pass --purge to also remove ~/.config/tab-search and ~/.local/state/tab-search.
set -e

PURGE=0
for arg in "$@"; do
    case "$arg" in
        --purge) PURGE=1 ;;
        -h|--help)
            echo "Usage: ./uninstall.sh [--purge]"
            echo "  --purge   Also delete indexed tab data and config files."
            exit 0 ;;
        *) echo "Unknown option: $arg" >&2; exit 1 ;;
    esac
done

UUID="tab-window-search@tdvk-hue"

pkill -x ai-launcher 2>/dev/null || true
pkill -x tab-search-ui 2>/dev/null || true

systemctl --user stop tab-searchd.service tab-searchd-bus.service 2>/dev/null || true
systemctl --user disable tab-searchd.service 2>/dev/null || true

gnome-extensions disable "$UUID" 2>/dev/null || true
rm -rf "$HOME/.local/share/gnome-shell/extensions/$UUID"

rm -f "$HOME/.local/bin/ai-launcher" \
      "$HOME/.local/bin/tab-searchd" \
      "$HOME/.local/bin/tab-search-host" \
      "$HOME/.local/bin/tab-search-ui" \
      "$HOME/.config/systemd/user/tab-searchd.service" \
      "$HOME/.config/systemd/user/tab-searchd-bus.service" \
      "$HOME/.local/share/dbus-1/services/local.tab.search.service" \
      "$HOME/.config/autostart/tab-search-ui.desktop" \
      "$HOME/.local/share/applications/local.tab.search.desktop"

for nm_dir in \
    "$HOME/.config/google-chrome/NativeMessagingHosts" \
    "$HOME/.config/chromium/NativeMessagingHosts" \
    "$HOME/.config/BraveSoftware/Brave-Browser/NativeMessagingHosts" \
    "$HOME/.config/vivaldi/NativeMessagingHosts" \
    "$HOME/.config/microsoft-edge/NativeMessagingHosts"; do
    rm -f "$nm_dir/local.tab_search.json"
done

rm -rf "$HOME/.local/share/tab-search/extension"

systemctl --user daemon-reload 2>/dev/null || true
update-desktop-database "$HOME/.local/share/applications" 2>/dev/null || true

if [ "$PURGE" = "1" ]; then
    rm -rf "$HOME/.config/tab-search" "$HOME/.local/state/tab-search"
    echo "Uninstalled Tab & Window Search and purged tab-search config/state."
else
    echo "Uninstalled Tab & Window Search (pass --purge to remove ~/.config/tab-search and ~/.local/state/tab-search)."
fi
