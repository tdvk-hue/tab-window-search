#!/bin/sh
# Builds and installs the AI Launcher for the current user:
#   ~/.local/bin/ai-launcher                         the launcher (Rust, GTK 4)
#   ~/.local/share/gnome-shell/extensions/$UUID/     the GNOME extension:
#       window previews, shortcut, preferences, settings schema
# Needs: cargo and the GTK 4 headers (sudo dnf install cargo gtk4-devel).
# Safe to run again after changes; the running launcher is restarted.
# A newly installed extension is only loaded at the next login.
set -e
cd "$(dirname "$0")"
UUID=tab-window-search@tdvk-hue
EXT="$HOME/.local/share/gnome-shell/extensions/$UUID"
BIN="$HOME/.local/bin/ai-launcher"

if ! command -v cargo >/dev/null || ! pkg-config --exists gtk4; then
    echo "Needs Rust and the GTK 4 headers first:  sudo dnf install cargo gtk4-devel" >&2
    exit 1
fi

echo "== Building the launcher (the first build takes a minute or two)"
# The launcher is part of the Cargo workspace one level up (shared with
# tab-search: one lockfile, one release profile).
(cd .. && cargo build --release --locked -p ai-launcher)

echo "== Installing"
mkdir -p "$HOME/.local/bin" "$EXT/schemas"
# New file + rename, so a running copy keeps working until it restarts.
install -m 755 ../target/release/ai-launcher "$BIN.new"
mv -f "$BIN.new" "$BIN"
install -m 644 extension/extension.js extension/glass.js extension/sessions.js extension/live.js extension/prefs.js extension/metadata.json "$EXT/"
install -m 644 extension/schemas/*.gschema.xml "$EXT/schemas/"
glib-compile-schemas --strict "$EXT/schemas"

# Enable the extension (just adding it to the list when GNOME doesn't know
# it yet, i.e. before the next login).
if ! gnome-extensions enable "$UUID" 2>/dev/null; then
    current=$(gsettings get org.gnome.shell enabled-extensions)
    case "$current" in
        *"'$UUID'"*) ;;
        *) gsettings set org.gnome.shell enabled-extensions "$(printf '%s' "$current" |
               python3 -c "import ast,sys; l=ast.literal_eval(sys.stdin.read().replace('@as ','')); print(l+['$UUID'])")" ;;
    esac
fi

if [ "$(gsettings get org.gnome.shell disable-user-extensions)" = "true" ]; then
    echo "Note: user extensions are switched off (Extensions app → “Extensions” switch)." >&2
    echo "      Without the extension there are no window previews, shortcut or settings." >&2
fi

# Restart the resident launcher on the new build.
if pkill -x ai-launcher; then
    sleep 0.3
fi
if [ -n "$WAYLAND_DISPLAY$DISPLAY" ]; then
    setsid "$BIN" --background >/dev/null 2>&1 < /dev/null &
fi

echo "Done. The launcher runs the new build now. GNOME loads extension changes at the next login."
echo "Settings: Extensions app → AI Launcher → ⚙"
