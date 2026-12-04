# Tab & Window Search

Instant frosted-glass **Chrome/Chromium tab searcher** and **GNOME Wayland window & AI app searcher** with live window previews, YouTube sorting, and native compositor Dual Kawase blur — written in Rust + GTK4 + GNOME Shell GLSL + Rust→WASM.

> Designed to be instant, lightweight when idle, and privacy-first: indexed tab text stays inside a zero-network, Landlock-sandboxed daemon with an encrypted snapshot (`XChaCha20-Poly1305` + GNOME Keyring).

![Tab Search browse view with playing highlight and YouTube sorting](docs/screenshots/browse.png)

![Tab Search full-text query with snippets and Gather tabs](docs/screenshots/search.png)

---

## Highlights

- **Visual Tab Search (`Super+Shift+A`):**
  - Full-text BM25 search across tab titles, page body text, channels, descriptions, and comments — including prefix & typo matching.
  - **Live window previews** for currently visible Chrome tabs cropped cleanly below Chrome's toolbar, alongside crisp HiDPI screenshots and fallback YouTube cover art.
  - **YouTube sorting & playback focus:**
    - Inline **Default · Views · Likes · Popular** segmented sort control.
    - Independent **Playing first** and **Started first** toggles (persisted across restarts).
    - Frosted emerald frame + outer ring around tabs currently playing audio, plus click-to-mute (`M` or card badge) and one-click **Pause all videos** (`Ctrl+P`).
    - Automatic **Duplicates** filter & one-click cleanup (keeps your active or newest copy of each page and closes older duplicates).
  - **Load quietly to index:** Parallel, event-driven background loader for discarded/unloaded tabs that injects a `MAIN`-world media blocker (`quiet.js`) so videos and audio cannot autoplay while indexing, then restores sleeping tabs back to discarded.
  - **Tab management:** `Enter` opens or gathers (configurable), `Ctrl+Enter` gathers matching tabs into a new Chrome window, `M` mutes/unmutes, `Ctrl+P` pauses all playing videos, `Del` / `Ctrl+W` / middle-click closes tabs instantaneously with preserved scroll & keyboard focus.
- **Per-frame Dual Kawase Frosted Glass (GNOME 50 / 51 Wayland):**
  - Compositor-side 1:1 native-framerate Dual Kawase blur, configurable rim refraction ("liquid glass edges"), vibrancy, panel tint opacity, and backdrop dim — shared live across both Tab Search and AI Launcher.
- **AI App Launcher (`Super+Alt+A`):**
  - Auto-detects installed AI desktop/web apps (ChatGPT, Claude, Gemini, Grok, Perplexity, Cursor, etc.), shows live previews of open windows, and tracks live **Claude Code** terminal sessions (working vs. finished indicators).
- **Hardened local privacy:**
  - `tab-searchd` runs under `PrivateNetwork=yes`, `RestrictAddressFamilies=AF_UNIX`, Landlock, `MemoryDenyWriteExecute=yes`, and `xdg-dbus-proxy` (filtering session D-Bus down to `org.freedesktop.secrets` only).
  - Password/credit-card/OTP pages are dropped automatically; banking/password-manager domains are denylisted by default; secrets/cards in URLs and text are redacted before indexing.

---

## Quick Start

### 1. Prerequisites

**Fedora (41+):**
```sh
sudo dnf install cargo rust gcc pkgconf-pkg-config gtk4-devel glib2-devel xdg-dbus-proxy
```

**Ubuntu / Debian (24.04+):**
```sh
sudo apt install cargo rustc build-essential pkg-config libgtk-4-dev libglib2.0-bin xdg-dbus-proxy
```

**Arch Linux:**
```sh
sudo pacman -S rust pkgconf gtk4 glib2 xdg-dbus-proxy
```

> **Note:** The Chrome extension WASM bundle is prebuilt in `tab-search/extension/dist/`, so you do not need any WebAssembly toolchain to install. If you modify the extension's Rust source and pass `./install.sh --rebuild-extension`, also install `binaryen` (`wasm-opt`), `rustup target add wasm32-unknown-unknown`, and `cargo install wasm-bindgen-cli --version 0.2.130 --locked`.

### 2. Build & Install

```sh
git clone https://github.com/tdvk-hue/tab-window-search.git
cd tab-window-search
chmod +x install.sh uninstall.sh
./install.sh
```

> Use `./install.sh --tabs-only` or `./install.sh --launcher-only` if you only want one part, and `./install.sh --help` for all options.

### 3. Enable Extension & Load Browser Extension

1. **Log out and log back in once** so GNOME Shell loads `tab-window-search@tdvk-hue` (providing the frosted glass shader, live window previews, global shortcuts, and Settings window).
2. Open Chrome (or Chromium / Brave / Vivaldi / Edge) → go to `chrome://extensions`:
   - Enable **Developer mode** (top right)
   - Click **Load unpacked** and select `~/.local/share/tab-search/extension`
   - Click the **tab-search** toolbar icon and allow page-reading permission.

Run `tab-searchd doctor` anytime to verify all daemon, keyring, Landlock, and systemd sandbox checks.

---

## Customization

Press **`Ctrl+,`** or click **⚙ Settings** in the bottom-right corner of the Tab Search window (or open *Extensions → Tab & Window Search → ⚙*) to customize everything live:

| Setting | What it controls | Live |
|---|---|---|
| **Appearance → Glass** | Toggle background blur, blur radius (`4–100 px`), liquid edges, edge strength, colour vibrancy, and **Reset defaults** | Next open |
| **Appearance → Transparency** | Panel tint opacity (`30–100%`) and backdrop dim (`0–60%`) synced across both windows | Instant |
| **Tab Search → Behaviour** | Global shortcut (`Super+Shift+A`), `Enter` action with multiple matches (`Open`, `Gather`, or `Ask`), pause indexing, toggle cover art | Instant |
| **Tab Search → Display** | Grid columns (`Auto` or `3–6` fixed), emerald **Highlight playing tab** frame, show YouTube views & likes | Instant |
| **Tab Search → Denylist & Data** | Add/remove never-indexed domains (`dnb.no`, `bitwarden.com`, etc.), or wipe all stored data + keyring key | Instant |
| **Apps & Behaviour** | Custom app list & order (`1–9` hotkeys), Claude Code command/terminal/folder, hover preview delay, keep-resident toggle | Instant |

- **Preferences file:** Tab Search remembers your last active YouTube sort (`Default | Views | Likes | Popular`), `Playing first`, and `Started first` toggles in `~/.config/tab-search/ui-prefs`.
- **Styling tweaks:** Panel, pill, badge, and highlight CSS live in [`shared/shell-kit/src/lib.rs`](shared/shell-kit/src/lib.rs) (`BASE_CSS`) and [`tab-search/ui/src/main.rs`](tab-search/ui/src/main.rs) (`CSS`).

---

## Repository Layout

```text
tab-window-search/
├── install.sh                # Universal installer (--all / --tabs-only / --launcher-only)
├── uninstall.sh              # Clean uninstaller (--purge removes index & config)
├── shared/shell-kit/         # Shared GTK4 styles, glass/live IPC, GSettings appearance bindings
├── ai-launcher/
│   ├── launcher/             # AI Launcher GTK4 app + Claude Code session search
│   └── extension/            # GNOME Shell 50/51 extension (Dual Kawase glass, live clones, Adwaita prefs)
└── tab-search/
    ├── proto/                # IPC framing, policy rules, display sanitization
    ├── harden/               # Network namespace, Landlock, seccomp/dumpable hardening
    ├── daemon/               # Encrypted BM25 index & systemd user service
    ├── host/                 # Native messaging bridge for Chrome/Chromium
    ├── ui/                   # Resident GTK4 Tab Search overlay
    ├── extension/            # Rust→WASM content script, service worker, quiet media blocker
    └── tests/chrome-e2e/     # Automated headless Chromium end-to-end test suite
```

## Security & Architecture

For the full threat model, IPC schema, and sandbox breakdown, see [`tab-search/ARCHITECTURE.md`](tab-search/ARCHITECTURE.md).

## License

[MIT](LICENSE)
