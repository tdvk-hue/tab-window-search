// Dark, translucent "folder" of the installed AI apps, opened by a shortcut
// (Super+Alt+A by default, or bound to the Copilot key). Esc, a click outside
// or focus going elsewhere hides it; pressing the key again while it is
// open hides it too.
//
// It stays resident: the first run builds everything, later runs only ask
// the running copy (over D-Bus, as a GtkApplication) to show itself, which
// takes a few milliseconds. `ai-launcher --background` starts it hidden, so
// even the first press after login is fast.
//
// Open windows of those apps are shown as previews in a strip above the
// folder: all of them, most recent first (when the launcher is opened from
// one of the apps, that app's windows come first, the one you were in marked,
// and the keyboard starts on its tile), until the pointer rests on an app
// (then only that app's, plus a "New window" card; for an app with no
// windows the strip stays empty and the tile itself says "No open windows",
// since the tile opens it). Pointing away goes back to
// all. Many windows wrap into rows that stack upward, the first row nearest
// the folder. Nothing is highlighted on open. The window list, previews, switching
// and hiding this window from the taskbar come from the
// tab-window-search@tdvk-hue shell extension; without it the folder
// still works as a plain launcher.
//
// Claude Code is a tile too: it opens a terminal running `claude`, and its
// windows are the Ptyxis windows whose title Claude Code has set. Each of
// those cards says whether that session is working (amber, pulsing) or has
// finished since you last looked at it (green); the tile's dots use the
// same colours. The extension tracks "since you last looked"; without it,
// the title alone still shows working.
//
//   tile click, Enter, 1-9    go to the app's latest window, or start it
//   Ctrl+Enter, Ctrl+1-9,     open a new window of the app
//     middle click on a tile
//   Up / Down                 move between the folder and the rows of previews
//   preview click, Enter      go to that window
//   preview x, Delete,        close that window
//     middle click
//   typing                    search apps, open windows, past Claude Code
//                             conversations and project folders; Up/Down pick, Enter opens,
//                             Esc clears. The previews follow the selected
//                             result: an app shows its windows (as hovering
//                             its tile does), anything else the windows that
//                             match

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod search;

use gtk::prelude::*;
use gtk::{gdk, gio, glib, graphene};
use regex::{Regex, RegexBuilder};

const APP_ID: &str = "local.ai.launcher";

// Matched against app names; also sets the order in the folder.
const AI_APPS: &[&str] = &[
    "ChatGPT", "Claude", "Gemini", "Grok", "Perplexity", "Copilot", "Mistral",
    "Le Chat", "DeepSeek", "NotebookLM", "Meta AI", "Poe", "Cursor",
];
const SHORT_NAMES: &[(&str, &str)] = &[("Google Gemini", "Gemini")];

const BUS_NAME: &str = "local.AiLauncher.Windows";
const OBJECT_PATH: &str = "/local/AiLauncher/Windows";

// preview size in the strip: shared with tab search's screenshots
const THUMB_W: i32 = shell_kit::geometry::CARD_W;
const THUMB_RADIUS: f64 = shell_kit::geometry::THUMB_RADIUS;
const THUMB_H: i32 = shell_kit::geometry::CARD_H;
const CARD_GAP: i32 = 6;
const MAX_CARDS_PER_ROW: usize = 5; // more wrap into rows above
const STRIP_CHROME: i32 = 64; // strip header and padding around the cards
const ROOT_SPACING: i32 = 14; // between strip, folder and spacer
const SCREEN_MARGIN: i32 = 24; // kept free above the strip and below the folder
const SEARCH_GAP: i32 = 8; // between the search bar and its results
const SEARCH_RESULTS_MIN: i32 = 3 * 52; // room kept for at least 3 results
const SEARCH_RADIUS: f64 = 18.0;
const RESULTS_RADIUS: f64 = 20.0;
const SEARCH_PLACEHOLDER: &str = "Search apps, windows and Claude Code projects";
const HOVER_DELAY: Duration = Duration::from_millis(120);
const REVERT_DELAY: Duration = Duration::from_millis(350);
const THUMBS_AFTER_OPEN: Duration = Duration::from_millis(200);
const PANEL_RADIUS: f64 = shell_kit::geometry::PANEL_RADIUS; // the glass is cut to match
const STRIP_RADIUS: f64 = 24.0;
const POINTER_ARM_PX: f64 = 6.0; // hover counts only once the pointer moved,
                                 // not because the folder opened under it

// Claude Code titles its terminal "<spinner or ✳> <topic>", which Ptyxis
// may follow with " — claude".
const CLAUDE_CODE_TITLE: &str = r"^\s*[✳✻✽✶✢·◐◓◑◒]|\bclaude\b";

const CSS: &str = r#"
window.ai-launcher, window.ai-launcher > * { background: transparent; }
.backdrop { background-color: transparent; }
.panel, .strip {
  background-color: rgba(22, 22, 27, 0.74);
  background-image: linear-gradient(to bottom,
      rgba(255, 255, 255, 0.06), rgba(255, 255, 255, 0) 40%);
  border: 1px solid rgba(255, 255, 255, 0.09);
  border-radius: 28px;
  padding: 14px;
  box-shadow: 0 24px 64px rgba(0, 0, 0, 0.45),
              0 2px 8px rgba(0, 0, 0, 0.30);
}
.strip { border-radius: 24px; padding: 10px 10px 8px; }
flowboxchild {
  padding: 0; border-radius: 18px; outline: none;
  transition: background-color 120ms ease-out;
}
flowboxchild:hover { background-color: rgba(255, 255, 255, 0.06); }
flowboxchild:focus-visible {
  background-color: rgba(255, 255, 255, 0.08);
  box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.07);
}
.tile { padding: 14px 12px 10px; min-width: 92px; }
.icon-plate {
  border-radius: 16px;
  background-color: rgba(255, 255, 255, 0.07);
  box-shadow: 0 6px 18px rgba(0, 0, 0, 0.40),
              inset 0 0 0 1px rgba(255, 255, 255, 0.05);
}
.tile-name {
  color: rgba(255, 255, 255, 0.90);
  font-size: 12.5px; font-weight: 500;
}
.tile-key {
  color: rgba(255, 255, 255, 0.28);
  font-size: 10px; font-weight: 600;
}
.term-badge {
  margin: 0 -5px -5px 0; padding: 1px 4px; border-radius: 6px;
  background-color: rgba(16, 16, 20, 0.92);
  box-shadow: 0 0 0 1px rgba(255, 255, 255, 0.14);
  color: rgba(255, 255, 255, 0.92);
  font-family: monospace; font-size: 9.5px; font-weight: 700;
}
.dots { min-height: 5px; }
.dot {
  min-width: 5px; min-height: 5px; border-radius: 99px;
  background-color: rgba(255, 255, 255, 0.78);
}
.strip-head { padding: 2px 8px 8px; min-height: 22px; }
.strip-title {
  color: rgba(255, 255, 255, 0.90);
  font-size: 13px; font-weight: 600;
}
.strip-count { color: rgba(255, 255, 255, 0.40); font-size: 12px; }
.card {
  padding: 6px 6px 4px; border-radius: 16px; outline: none;
  transition: background-color 120ms ease-out, opacity 160ms ease-out;
}
.card:hover { background-color: rgba(255, 255, 255, 0.06); }
.card:focus-visible {
  background-color: rgba(255, 255, 255, 0.09);
  box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.08);
}
.card.closing { opacity: 0.35; }
.thumb {
  border-radius: 12px;
  background-color: rgba(255, 255, 255, 0.05);
  box-shadow: 0 6px 18px rgba(0, 0, 0, 0.40),
              inset 0 0 0 1px rgba(255, 255, 255, 0.05);
}
.card-title {
  color: rgba(255, 255, 255, 0.85);
  font-size: 12px; font-weight: 500;
}
.minimized .card-title { color: rgba(255, 255, 255, 0.50); }
button.card-close {
  min-width: 22px; min-height: 22px; padding: 0; margin: 6px;
  border-radius: 99px; border: none; box-shadow: none;
  background: rgba(16, 16, 20, 0.80); color: rgba(255, 255, 255, 0.85);
  opacity: 0; transition: opacity 120ms ease-out;
}
.card:hover button.card-close, .card:focus-visible button.card-close {
  opacity: 1;
}
button.card-close:hover { background: rgba(200, 50, 50, 0.90); color: white; }
button.show-all {
  min-height: 0; padding: 2px 10px; border-radius: 99px;
  background: rgba(255, 255, 255, 0.07); box-shadow: none; border: none;
  color: rgba(255, 255, 255, 0.70); font-size: 11.5px; font-weight: 500;
}
button.show-all:hover { background: rgba(255, 255, 255, 0.13); }
.new-card .thumb {
  background-color: rgba(255, 255, 255, 0.025);
  border: 1px dashed rgba(255, 255, 255, 0.20);
  box-shadow: none;
}
.new-card .new-icon { color: rgba(255, 255, 255, 0.55); }
/* Claude Code sessions: a chip on the preview, colour on the tile's dots */
.status {
  margin: 7px; padding: 2px 9px 2px 7px; border-radius: 99px;
  background-color: rgba(16, 16, 20, 0.82);
}
.status.working { box-shadow: inset 0 0 0 1px rgba(242, 166, 90, 0.50); }
.status.done { box-shadow: inset 0 0 0 1px rgba(74, 222, 128, 0.55),
                           0 0 12px rgba(74, 222, 128, 0.25); }
.status-dot { min-width: 7px; min-height: 7px; border-radius: 99px; }
.status.working .status-dot {
  background-color: #F2A65A;
  transition: opacity 400ms ease-in-out;
}
/* toggled every 700 ms while open: a few frames per beat, not 60 a second
   (each frame also re-blurs the glass behind) */
.status.working.dim .status-dot { opacity: 0.30; }
.status.done .status-dot {
  background-color: #4ADE80;
  box-shadow: 0 0 6px rgba(74, 222, 128, 0.9);
}
.status-text { color: rgba(255, 255, 255, 0.94); font-size: 11px; font-weight: 600; }
.status.other { box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.16); }
.status.other .status-dot { background-color: rgba(255, 255, 255, 0.40); }
.status.other .status-text { color: rgba(255, 255, 255, 0.70); font-weight: 500; }
.status-time { color: rgba(255, 255, 255, 0.50); font-size: 11px; font-weight: 500; }
.dot.working { background-color: #F2A65A; }
.dot.done { background-color: #4ADE80; box-shadow: 0 0 5px rgba(74, 222, 128, 0.8); }
/* search bar under the folder, results under it */
.search-bar {
  min-height: 40px; padding: 0 6px 0 14px; border-radius: 18px;
  background-color: rgba(22, 22, 27, 0.74);
  border: 1px solid rgba(255, 255, 255, 0.09);
  box-shadow: 0 12px 32px rgba(0, 0, 0, 0.35);
}
.search-bar:focus-within { border-color: rgba(255, 255, 255, 0.22); }
entry.ai-search {
  min-height: 40px; padding: 0; background: none; border: none; box-shadow: none;
  color: rgba(255, 255, 255, 0.94); font-size: 14px; outline: none;
}

entry.ai-search > image { color: rgba(255, 255, 255, 0.45); }
entry.ai-search > text > placeholder { color: rgba(255, 255, 255, 0.38); }
.results {
  border-radius: 20px; padding: 6px;
  background-color: rgba(22, 22, 27, 0.74);
  border: 1px solid rgba(255, 255, 255, 0.09);
  box-shadow: 0 16px 40px rgba(0, 0, 0, 0.40);
}
.result { padding: 8px 10px; border-radius: 14px; }
.result.selected { background-color: rgba(255, 255, 255, 0.10); }
.result-title { color: rgba(255, 255, 255, 0.94); font-size: 13px; font-weight: 500; }
.result-detail { color: rgba(255, 255, 255, 0.50); font-size: 11.5px; }
.result-tag { color: rgba(255, 255, 255, 0.38); font-size: 11px; font-weight: 600; }
.result.selected .result-tag { color: rgba(255, 255, 255, 0.70); }
.results-empty { color: rgba(255, 255, 255, 0.45); font-size: 12.5px; padding: 10px 12px; }
.result-icon { border-radius: 8px; }
/* the app the search is on */
flowboxchild.search-match {
  background-color: rgba(255, 255, 255, 0.08);
  box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.10);
}
/* the window you were in when the launcher opened */
.card.current .thumb {
  box-shadow: 0 0 0 2px rgba(255, 255, 255, 0.55),
              0 6px 18px rgba(0, 0, 0, 0.40);
}
/* its app: the first dot stretches into a pill, like the dock's */
.current-app .dot:first-child { min-width: 14px; }
.current-app .dot:first-child:not(.working):not(.done) { background-color: white; }
.tile-note {
  color: rgba(255, 255, 255, 0.50);
  font-size: 10.5px; font-weight: 500;
}
"#;

// ---- apps -----------------------------------------------------------------

struct App {
    name: String,
    icon: Option<gio::Icon>,
    info: gio::AppInfo,
    id: Option<String>,
    wm_class: Option<String>,
    // Claude Code: the terminal's app id, whose windows it owns
    terminal: Option<String>,
    // " - Claude" / "Claude - " around web app titles
    title_affixes: Option<(Regex, Regex)>,
}

impl App {
    fn icon(&self, size: i32) -> gtk::Image {
        let image = match &self.icon {
            Some(icon) => gtk::Image::from_gicon(icon),
            None => gtk::Image::from_icon_name("applications-internet"),
        };
        image.set_pixel_size(size);
        image
    }

    fn what(&self) -> &'static str {
        if self.terminal.is_some() { "session" } else { "window" }
    }

    /// 'Claude - Ny økt - Claude' -> 'Ny økt'; '◐ Fix the build — claude' ->
    /// 'Fix the build'. The icon already names the app.
    fn clean_title(&self, title: &str) -> String {
        if self.terminal.is_some() {
            thread_local! {
                static LEAD: Regex = Regex::new(r"^[^\w(\[]+").unwrap();
                static TAIL: Regex = RegexBuilder::new(r"\s*[—–-]\s*claude\s*$")
                    .case_insensitive(true).build().unwrap();
            }
            let t = LEAD.with(|r| r.replace(title, "").into_owned());
            let t = TAIL.with(|r| r.replace(&t, "").into_owned());
            let t = t.trim();
            return if t.is_empty() { self.name.clone() } else { t.to_string() };
        }
        if let Some((suffix, prefix)) = &self.title_affixes {
            let t = suffix.replace(title, "");
            let t = prefix.replace(&t, "");
            let t = t.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        title.to_string()
    }
}

fn short_name(name: &str) -> String {
    SHORT_NAMES
        .iter()
        .find(|(long, _)| *long == name)
        .map(|(_, short)| short.to_string())
        .unwrap_or_else(|| name.to_string())
}

fn title_affixes(name: &str) -> Option<(Regex, Regex)> {
    let sep = r"\s*[-–—|·]\s*";
    let n = regex::escape(name);
    let suffix = RegexBuilder::new(&format!("{sep}{n}$")).case_insensitive(true).build().ok()?;
    let prefix = RegexBuilder::new(&format!("^{n}{sep}")).case_insensitive(true).build().ok()?;
    Some((suffix, prefix))
}

/// StartupWMClass from the app's .desktop file (GDesktopAppInfo's
/// "filename" property), to match windows the shell couldn't map to an app.
fn startup_wm_class(info: &gio::AppInfo) -> Option<String> {
    let obj = info.upcast_ref::<glib::Object>();
    obj.find_property("filename")?;
    let file: Option<String> = obj.property("filename");
    let key_file = glib::KeyFile::new();
    key_file.load_from_file(file?, glib::KeyFileFlags::NONE).ok()?;
    key_file.string("Desktop Entry", "StartupWMClass").ok().map(|s| s.to_string())
}

fn which(program: &str) -> bool {
    glib::find_program_in_path(program).is_some()
        || glib::home_dir().join(".local/bin").join(program).is_file()
}

// ---- settings --------------------------------------------------------------

const CLAUDE_CODE: &str = "claude-code";

/// The settings shared with tab search (see shell_kit::appearance).
fn load_settings() -> Option<gio::Settings> {
    shell_kit::appearance::settings()
}

/// Settings with the schema's defaults when there is no schema.
struct Config {
    apps: Vec<String>,
    detect_names: Vec<String>,
    claude_command: String,
    claude_directory: String,
    terminal: String,
    show_previews: bool,
    show_search: bool,
    hover_delay: Duration,
    number_hints: bool,
    keep_resident: bool,
}

impl Config {
    fn read(s: Option<&gio::Settings>) -> Config {
        let Some(s) = s else {
            return Config {
                apps: Vec::new(),
                detect_names: AI_APPS.iter().map(|n| n.to_string()).collect(),
                claude_command: "claude".into(),
                claude_directory: String::new(),
                terminal: "ptyxis".into(),
                show_previews: true,
                show_search: true,
                hover_delay: HOVER_DELAY,
                number_hints: true,
                keep_resident: true,
            };
        };
        let strv = |k: &str| s.strv(k).iter().map(|x| x.to_string()).collect::<Vec<_>>();
        Config {
            apps: strv("apps"),
            detect_names: strv("detect-names"),
            claude_command: s.string("claude-code-command").to_string(),
            claude_directory: s.string("claude-code-directory").to_string(),
            terminal: s.string("terminal").to_string(),
            show_previews: s.boolean("show-previews"),
            show_search: !s.settings_schema().is_some_and(|k| k.has_key("show-search")) || s.boolean("show-search"),
            hover_delay: Duration::from_millis(s.int("hover-delay").max(0) as u64),
            number_hints: s.boolean("show-number-hints"),
            keep_resident: s.boolean("keep-resident"),
        }
    }
}

/// Terminals Claude Code can open in: (setting nick, program, app id).
const TERMINALS: &[(&str, &str, &str)] = &[
    ("ptyxis", "ptyxis", "org.gnome.Ptyxis.desktop"),
    ("gnome-terminal", "gnome-terminal", "org.gnome.Terminal.desktop"),
    ("kgx", "kgx", "org.gnome.Console.desktop"),
];

/// The Claude Code tile: a terminal running the command, which drops into a
/// shell when it exits instead of closing.
fn claude_code_app(cfg: &Config, icon: Option<gio::Icon>) -> Option<App> {
    let command = cfg.claude_command.trim();
    let program = command.split_whitespace().next()?;
    if !which(program) {
        return None;
    }
    let (_, _, term_id) = TERMINALS
        .iter()
        .find(|(nick, prog, _)| *nick == cfg.terminal && which(prog))
        .or_else(|| TERMINALS.iter().find(|(_, prog, _)| which(prog)))?;
    let info = claude_terminal(cfg, &claude_dir(cfg), command)?;
    Some(App {
        name: "Claude Code".into(),
        icon: icon.or_else(|| Some(gio::ThemedIcon::new("utilities-terminal").upcast())),
        info,
        id: None,
        wm_class: None,
        terminal: Some(term_id.to_string()),
        title_affixes: None,
    })
}

fn claude_dir(cfg: &Config) -> String {
    let home = glib::home_dir();
    let dir = match cfg.claude_directory.trim() {
        "" => home.clone(),
        d if d == "~" => home.clone(),
        d => match d.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(d),
        },
    };
    dir.to_string_lossy().into_owned()
}

/// A terminal running `command` in `dir`, which drops into a shell when it
/// exits instead of closing.
fn claude_terminal(cfg: &Config, dir: &str, command: &str) -> Option<gio::AppInfo> {
    let (_, term, _) = TERMINALS
        .iter()
        .find(|(nick, prog, _)| *nick == cfg.terminal && which(prog))
        .or_else(|| TERMINALS.iter().find(|(_, prog, _)| which(prog)))?;
    let dir = dir.to_string();
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
    let q = |s: &str| glib::shell_quote(s).to_string_lossy().into_owned();
    let script = format!("{command}; exec {}", q(&shell));
    let argv: Vec<String> = match *term {
        "ptyxis" => vec!["ptyxis".into(), "-d".into(), dir, "-x".into(),
                         format!("{shell} -lc {}", q(&script))],
        other => vec![other.into(), format!("--working-directory={dir}"), "--".into(),
                      shell.clone(), "-lc".into(), script],
    };
    // % starts a field code (%f, %u…) in a command line.
    let cmdline = argv.iter().map(|a| q(a)).collect::<Vec<_>>().join(" ").replace('%', "%%");
    gio::AppInfo::create_from_commandline(
        cmdline,
        Some("Claude Code"),
        gio::AppInfoCreateFlags::SUPPORTS_STARTUP_NOTIFICATION,
    )
    .ok()
}

fn web_app(info: gio::AppInfo) -> App {
    let name = short_name(&info.display_name());
    App {
        title_affixes: title_affixes(&name),
        wm_class: startup_wm_class(&info),
        icon: info.icon(),
        id: info.id().map(|s| s.to_string()),
        terminal: None,
        name,
        info,
    }
}

/// The apps to show: the "apps" setting in order, or, when it is empty,
/// installed apps matching "detect-names" followed by Claude Code.
fn find_ai_apps(cfg: &Config) -> Vec<App> {
    let all: Vec<gio::AppInfo> = gio::AppInfo::all().into_iter().filter(|a| a.should_show()).collect();
    let claude_icon = || {
        all.iter().find(|a| a.display_name() == "Claude").and_then(|a| a.icon())
    };
    if !cfg.apps.is_empty() {
        return cfg
            .apps
            .iter()
            .filter_map(|id| {
                if id == CLAUDE_CODE {
                    claude_code_app(cfg, claude_icon())
                } else {
                    all.iter().find(|a| a.id().as_deref() == Some(id.as_str())).cloned().map(web_app)
                }
            })
            .collect();
    }

    let names: Vec<String> = cfg.detect_names.iter().map(|n| n.to_lowercase()).collect();
    let mut found: Vec<(usize, String, gio::AppInfo)> = Vec::new();
    for info in &all {
        let name = info.display_name().to_string();
        let lower = name.to_lowercase();
        let Some(rank) = names.iter().position(|n| !n.is_empty() && lower.contains(n.as_str())) else {
            continue;
        };
        if found.iter().any(|(_, n, _)| *n == name) {
            continue;
        }
        found.push((rank, name, info.clone()));
    }
    found.sort_by_key(|(rank, _, _)| *rank);
    let mut apps: Vec<App> = found.into_iter().map(|(_, _, info)| web_app(info)).collect();
    apps.extend(claude_code_app(cfg, claude_icon()));
    apps
}

// ---- shell extension client -----------------------------------------------

#[derive(Clone, PartialEq, Debug)]
struct Win {
    id: u64,
    app: usize,
    title: String,
    minimized: bool,
    // Claude Code: working (title starts ◐/◑) or idle (✳)
    busy: Option<bool>,
}

/// A Claude Code session as shown: working, finished since you last
/// looked at it, or idle.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Session {
    Working,
    Done,
    Idle,
    // the window shows another tab; Claude's state can't be seen
    OtherTab,
}

/// How many Claude Code processes run in a terminal (process name
/// "claude", stdin a pty). A /proc scan, done only when a window shows
/// another tab.
fn claude_in_terminals() -> usize {
    let Ok(dir) = std::fs::read_dir("/proc") else { return usize::MAX };
    dir.flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .filter(|e| std::fs::read(e.path().join("comm")).is_ok_and(|c| c.trim_ascii_end() == b"claude"))
        .filter(|e| std::fs::read_link(e.path().join("fd/0")).is_ok_and(|t| t.starts_with("/dev/pts/")))
        .count()
}

/// Every call fails soft: no extension means no windows.
fn call_sync(
    bus: &gio::DBusConnection,
    method: &str,
    args: Option<&glib::Variant>,
    reply: Option<&str>,
) -> Option<glib::Variant> {
    let reply_type = reply.map(|r| glib::VariantTy::new(r).unwrap());
    bus.call_sync(
        Some(BUS_NAME),
        OBJECT_PATH,
        BUS_NAME,
        method,
        args,
        reply_type,
        gio::DBusCallFlags::NO_AUTO_START,
        1000,
        gio::Cancellable::NONE,
    )
    .ok()
}

/// The AI apps' windows, most recent first, and the id of the window that
/// has focus (the first in the shell's list, whatever app it is).
/// `sticky`: terminal windows that showed Claude Code and show another tab
/// now; they stay Claude Code windows.
fn list_windows(
    bus: Option<&gio::DBusConnection>,
    apps: &[App],
    sticky: &HashSet<u64>,
) -> (Vec<Win>, Option<u64>) {
    let Some(bus) = bus else { return (Vec::new(), None) };
    let Some(reply) = call_sync(bus, "List", None, Some("(a(tsssb))")) else {
        return (Vec::new(), None);
    };
    let Some((raw,)) = reply.get::<(Vec<(u64, String, String, String, bool)>,)>() else {
        return (Vec::new(), None);
    };
    let focused = raw.first().filter(|w| !w.4).map(|w| w.0);
    let title_re = RegexBuilder::new(CLAUDE_CODE_TITLE).case_insensitive(true).build().unwrap();
    let mut wins = Vec::new();
    for (id, app_id, wm_class, title, minimized) in raw {
        let app = apps
            .iter()
            .position(|a| {
                a.terminal.as_deref() == Some(app_id.as_str()) && (title_re.is_match(&title) || sticky.contains(&id))
            })
            .or_else(|| {
                if app_id.is_empty() {
                    None
                } else {
                    apps.iter().position(|a| a.id.as_deref() == Some(app_id.as_str()))
                }
            })
            .or_else(|| apps.iter().position(|a| a.wm_class.as_deref() == Some(wm_class.as_str())));
        if let Some(app) = app {
            let busy = apps[app].terminal.as_ref().and_then(|_| match title.trim_start().chars().next() {
                Some('◐' | '◑' | '◓' | '◒' | '✻' | '✽' | '✶' | '✢' | '·') => Some(true),
                Some('✳') => Some(false),
                _ => None,
            });
            let title = apps[app].clean_title(&title);
            wins.push(Win { id, app, title, minimized, busy });
        }
    }
    (wins, focused)
}

// ---- the launcher -----------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Empty,
    Strip,
}

struct Ui {
    win: gtk::ApplicationWindow,
    reveal: gtk::Revealer,
    panel: gtk::Box,
    stack: gtk::Stack,
    empty_page: gtk::Box,
    strip: gtk::Box,
    spacer: gtk::Box,
    search: gtk::SearchEntry,
    search_bar: gtk::Box,
    results: gtk::Box,
    results_list: gtk::Box,
    results_scroll: gtk::ScrolledWindow,
}

#[derive(Default)]
struct Inner {
    app: OnceCell<gtk::Application>,
    ui: OnceCell<Ui>,
    bus: OnceCell<Option<gio::DBusConnection>>,
    settings: OnceCell<Option<gio::Settings>>,
    config: RefCell<Option<Config>>,
    apps: RefCell<Vec<App>>,
    apps_dirty: Cell<bool>,
    grid: RefCell<Option<gtk::FlowBox>>,
    dot_rows: RefCell<Vec<gtk::Box>>,
    // per tile: the number hint, or "No open windows" while it is hovered
    tile_notes: RefCell<Vec<gtk::Stack>>,
    per_line: Cell<usize>,
    windows: RefCell<Vec<Win>>,
    thumbs: RefCell<HashMap<u64, gdk::Texture>>,
    thumb_queue: RefCell<VecDeque<u64>>,
    thumb_busy: Cell<bool>,
    view_app: Cell<Option<usize>>,
    page: Cell<Option<Page>>,
    cards: RefCell<Vec<(gtk::Widget, Option<Win>)>>,
    pictures: RefCell<HashMap<u64, gtk::Picture>>,
    closing: RefCell<HashSet<u64>>,
    strip_h: Cell<i32>,
    // cards per row in the strip, for Up / Down
    strip_cols: Cell<usize>,
    // the window (and its app) that had focus when the launcher opened
    context: Cell<Option<(u64, usize)>>,
    // from the extension: window id → (state, since, finished unseen);
    // state 1 working, 2 idle, 0 another tab of that window is showing
    sessions: RefCell<HashMap<u64, (u32, std::time::Instant, bool)>>,
    // status chips on the cards, updated in place
    chips: RefCell<HashMap<u64, gtk::Box>>,
    chip_src: RefCell<Option<glib::SourceId>>,
    pulse_src: RefCell<Option<glib::SourceId>>,
    // search
    hits: RefCell<Vec<search::Hit>>,
    hit_rows: RefCell<Vec<gtk::Box>>,
    hits_query: RefCell<String>,
    // what the strip shows while searching: the selected app's windows, or
    // (None) only the matching windows
    search_app: Cell<Option<usize>>,
    search_filter: RefCell<Option<Vec<u64>>>,
    selected: Cell<usize>,
    index: Arc<Mutex<search::Index>>,
    indexing: Cell<bool>,
    conversations: RefCell<Vec<search::Session>>,
    projects: RefCell<Vec<search::Project>>,
    // Claude Code processes in terminals, as last counted (usize::MAX: not
    // yet; then windows showing another tab count)
    claude_procs: Cell<usize>,
    counting: Cell<bool>,

    // pointer position (window), and where it was when results were drawn:
    // rows appearing under a still pointer don't steal the selection
    pointer_at: Cell<(f64, f64)>,
    pointer_at_render: Cell<(f64, f64)>,
    pulse_dim: Cell<bool>,
    hover_src: RefCell<Option<glib::SourceId>>,
    revert_src: RefCell<Option<glib::SourceId>>,
    refresh_src: RefCell<Option<glib::SourceId>>,
    prune_src: RefCell<Option<glib::SourceId>>,
    thumb_src: RefCell<Option<glib::SourceId>>,
    // AI_LAUNCHER_TIMING=1: when the current open started
    timing_start: Cell<Option<std::time::Instant>>,
    pointer_tile: Cell<Option<usize>>,
    pointer_live: Cell<bool>,
    pointer_origin: Cell<Option<(f64, f64)>>,
    kbd_nav: Cell<bool>,
    refocusing: Cell<bool>,
    last_tile: Cell<usize>,
    was_active: Cell<bool>,
    shown: Cell<bool>,
    // the shell's frosted glass under the panes (shell-kit)
    glass: OnceCell<Rc<shell_kit::shell::Glass>>,
    // live previews: the shell draws each window's live clone over its card
    live: OnceCell<Rc<shell_kit::shell::Live>>,
    // the strip being built: (thumb, window id, crop, holes) for `live`
    live_targets: RefCell<Vec<(gtk::Widget, u64, f64, Vec<(gtk::Widget, f64)>)>>,
}

#[derive(Clone, Default)]
struct Launcher(Rc<Inner>);

impl std::ops::Deref for Launcher {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

fn cancel(src: &RefCell<Option<glib::SourceId>>) {
    if let Some(id) = src.borrow_mut().take() {
        id.remove();
    }
}

impl Launcher {
    fn ui(&self) -> &Ui {
        self.ui.get().expect("ui built in startup")
    }

    fn bus(&self) -> Option<&gio::DBusConnection> {
        self.bus.get().and_then(|b| b.as_ref())
    }

    fn cfg(&self) -> std::cell::Ref<'_, Config> {
        std::cell::Ref::map(self.config.borrow(), |c| c.as_ref().expect("config read in startup"))
    }

    fn reload_config(&self) {
        let settings = self.settings.get().and_then(|s| s.as_ref());
        *self.config.borrow_mut() = Some(Config::read(settings));
    }

    /// A setting changed in the preferences: follow it right away.
    fn setting_changed(&self, key: &str) {
        self.reload_config();
        match key {
            // tint and dim: shell_kit::appearance::follow
            "keep-resident" => {
                if !self.cfg().keep_resident && !self.shown.get() {
                    self.quit();
                }
            }
            "show-previews" | "hover-delay" => {
                if self.shown.get() {
                    self.apply_previews_visibility();
                    self.show_view(None, true);
                }
            }
            "toggle-shortcut" => {}
            _ => {
                // apps, detect-names, Claude Code, terminal, number hints
                self.apps_dirty.set(true);
                if self.shown.get() {
                    self.reload_apps();
                    self.show_view(None, true);
                }
            }
        }
    }

    fn reload_apps(&self) {
        self.apps_dirty.set(false);
        // Indexes into the old list are meaningless now.
        cancel(&self.hover_src);
        cancel(&self.revert_src);
        self.pointer_tile.set(None);
        self.view_app.set(None);
        self.context.set(None);
        self.last_tile.set(0);
        let apps = find_ai_apps(&self.cfg());
        *self.apps.borrow_mut() = apps;
        self.build_grid();
        let (windows, _) = self.read_windows();
        *self.windows.borrow_mut() = windows;
        self.update_dots();
        self.search_app.set(None);
        self.recompute_search();
    }

    fn apply_previews_visibility(&self) {
        let ui = self.ui();
        let on = self.cfg().show_previews;
        ui.strip.set_visible(on);
    }

    fn quit(&self) {
        if let Some(app) = self.app.get() {
            app.quit();
        }
    }

    fn grid(&self) -> gtk::FlowBox {
        self.grid.borrow().clone().expect("grid built")
    }

    // ---- lifecycle ----------------------------------------------------------

    /// Runs once, in the resident copy: everything that doesn't depend on
    /// what is open right now.
    fn startup(&self, app: &gtk::Application) {
        let _ = self.app.set(app.clone());
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_interface_color_scheme(gtk::InterfaceColorScheme::Dark);
        }
        // The shared look, then the launcher's own rules on top.
        shell_kit::style::load(CSS);
        // Tint and screen dim, shared with tab search, live.
        shell_kit::appearance::follow(".strip, .results, .search-bar", ".backdrop");

        let settings = load_settings();
        if let Some(settings) = &settings {
            let this = self.clone();
            settings.connect_changed(None, move |_, key| this.setting_changed(key));
        }
        let _ = self.settings.set(settings);
        self.reload_config();

        let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok();
        if let Some(bus) = &bus {
            let this = self.clone();
            #[allow(deprecated)]
            bus.signal_subscribe(
                None,
                Some(BUS_NAME),
                Some("WindowsChanged"),
                Some(OBJECT_PATH),
                None,
                gio::DBusSignalFlags::NONE,
                move |_, _, _, _, _, _| this.schedule_refresh(),
            );
            let this = self.clone();
            #[allow(deprecated)]
            bus.signal_subscribe(
                None,
                Some(BUS_NAME),
                Some("SessionsChanged"),
                Some(OBJECT_PATH),
                None,
                gio::DBusSignalFlags::NONE,
                move |_, _, _, _, _, _| this.sessions_changed(),
            );
        }
        let _ = self.bus.set(bus);

        *self.apps.borrow_mut() = find_ai_apps(&self.cfg());
        // Installed apps rarely change; rescan on the next open if they do.
        let monitor = gio::AppInfoMonitor::get();
        let this = self.clone();
        monitor.connect_changed(move |_| this.apps_dirty.set(true));
        // Keep the monitor alive for the life of the process.
        std::mem::forget(monitor);

        self.build_window(app);
        self.load_cached_thumbs();
        // Lay out the folder and strip once while hidden (icon lookups,
        // fonts, CSS), so the first open costs the same as later ones.
        *self.windows.borrow_mut() = self.read_windows().0;
        self.update_dots();
        self.show_view(None, false);
        let ui = self.ui();
        let _ = ui.reveal.measure(gtk::Orientation::Vertical, -1);
        // Read Claude Code's logs once in the background, so the first
        // search has them (later opens only read what was added).
        let this = self.clone();
        glib::timeout_add_seconds_local_once(4, move || this.refresh_index());
        self.recount_claude();
    }

    fn build_window(&self, app: &gtk::Application) {
        let win = gtk::ApplicationWindow::builder()
            .application(app)
            .decorated(false)
            .title("AI")
            .build();
        win.add_css_class("ai-launcher");
        win.add_css_class("shell-popup");
        win.set_hide_on_close(true);
        // Laid out at the monitor's size from the start (not 0×0 until the
        // first maximize): rows and the folder can't be narrower than they are.
        let display = WidgetExt::display(&win);
        if let Some(m) = display.monitors().item(0).and_then(|m| m.downcast::<gdk::Monitor>().ok()) {
            win.set_default_size(m.geometry().width(), m.geometry().height());
        }

        let panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Center)
            .build();
        panel.add_css_class("panel");

        // Previews sit in a strip above the panel. Everything hangs from the
        // bottom of the screen: the spacer below the panel fixes where the
        // panel is (chosen on each open, see place_panel), so the strip
        // growing or shrinking above never moves it. The glass is outside the stack,
        // which would clip its shadow.
        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .transition_duration(160)
            .vhomogeneous(true)
            .hhomogeneous(false)
            .interpolate_size(true)
            .build();
        let empty_page = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        stack.add_child(&empty_page);
        let strip = gtk::Box::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .build();
        strip.add_css_class("strip");
        strip.append(&stack);
        // Under the folder: the search bar and its results. Its height is
        // the space under the folder (place_panel), so results opening
        // never move anything.
        let spacer = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(SEARCH_GAP)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Fill)
            .overflow(gtk::Overflow::Hidden)
            .build();
        let search = gtk::SearchEntry::builder()
            .placeholder_text(SEARCH_PLACEHOLDER)
            .search_delay(0)
            .hexpand(true)
            .build();
        search.add_css_class("ai-search");
        let search_bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        search_bar.add_css_class("search-bar");
        search_bar.append(&search);
        let results_list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let results_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .propagate_natural_height(true)
            .child(&results_list)
            .build();
        let results = gtk::Box::new(gtk::Orientation::Vertical, 0);
        results.add_css_class("results");
        results.append(&results_scroll);
        results.set_visible(false);
        spacer.append(&search_bar);
        spacer.append(&results);
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(ROOT_SPACING)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .build();
        root.append(&strip);
        root.append(&panel);
        root.append(&spacer);
        // Fills the window: the optional dim behind everything.
        let backdrop = gtk::Box::builder().hexpand(true).vexpand(true).build();
        backdrop.add_css_class("backdrop");
        root.set_hexpand(true);
        backdrop.append(&root);
        let reveal = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .transition_duration(120)
            .child(&backdrop)
            .build();
        win.set_child(Some(&reveal));

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = self.clone();
        keys.connect_key_pressed(move |_, key, _, state| this.on_key(key, state));
        win.add_controller(keys);

        let click = gtk::GestureClick::new();
        let this = self.clone();
        click.connect_pressed(move |_, _, x, y| this.on_click(x, y));
        win.add_controller(click);

        let moved = gtk::EventControllerMotion::new();
        let this = self.clone();
        moved.connect_motion(move |_, x, y| this.on_pointer_motion(x, y));
        win.add_controller(moved);

        let over_strip = gtk::EventControllerMotion::new();
        let this = self.clone();
        over_strip.connect_enter(move |_, _, _| cancel(&this.revert_src));
        let this = self.clone();
        over_strip.connect_leave(move |_| this.schedule_revert());
        strip.add_controller(over_strip);

        let this = self.clone();
        win.connect_is_active_notify(move |w| {
            if w.is_active() {
                this.was_active.set(true);
            } else if this.was_active.get() {
                this.dismiss(); // focus went elsewhere
            }
        });
        let this = self.clone();
        win.connect_close_request(move |_| {
            this.dismiss();
            glib::Propagation::Stop
        });

        // Creates the surface and renderer now, so the first open doesn't
        // pay for them.
        WidgetExt::realize(&win);
        if std::env::var_os("AI_LAUNCHER_TIMING").is_some() {
            if let Some(clock) = win.frame_clock() {
                let this = self.clone();
                clock.connect_after_paint(move |_| {
                    if let Some(t0) = this.timing_start.take() {
                        eprintln!("first frame painted: {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
                    }
                });
            }
        }
        search.set_key_capture_widget(Some(&win));
        // Typing starts in the bar: from the first letter on, every key
        // (Space, BackSpace…) edits the text, never a focused tile or card.
        search.connect_search_started(|e| {
            if !(e.has_focus() || e.focus_child().is_some()) {
                e.grab_focus();
                e.set_position(-1);
            }
        });
        let this = self.clone();
        search.connect_search_changed(move |_| this.run_search());
        let this = self.clone();
        search.connect_activate(move |_| this.activate_hit(this.selected.get()));
        // Frosted glass behind the strip, the folder, the search bar and
        // its results; the shell eases it in, the launcher's own tint and
        // border are painted on top.
        let glass = shell_kit::shell::Glass::new(
            shell_kit::shell::Shell::new(app),
            &win,
            vec![
                (strip.clone().upcast(), STRIP_RADIUS),
                (panel.clone().upcast(), PANEL_RADIUS),
                (search_bar.clone().upcast(), SEARCH_RADIUS),
                (results.clone().upcast(), RESULTS_RADIUS),
            ],
        );
        let _ = self.glass.set(glass);
        // Live previews over the cards (clipped to the strip's scroll area,
        // set per strip).
        let live = shell_kit::shell::Live::new(shell_kit::shell::Shell::new(app), &win, &strip, THUMB_RADIUS);
        let _ = self.live.set(live);
        let _ = self.ui.set(Ui {
            win, reveal, panel, stack, empty_page, strip, spacer, search, search_bar, results, results_list,
            results_scroll,
        });
        self.build_grid();
    }

    /// Key pressed: show, or hide if already showing.
    fn toggle(&self) {
        if self.shown.get() {
            self.dismiss();
        } else {
            self.show();
        }
    }

    fn show(&self) {
        let timing = std::env::var_os("AI_LAUNCHER_TIMING").is_some();
        let t0 = std::time::Instant::now();
        let mark = |what: &str| {
            if timing {
                eprintln!("{what}: {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
            }
        };
        if self.apps_dirty.get() {
            self.reload_apps();
            mark("apps rescanned");
        }
        self.apply_previews_visibility();
        self.apply_search_visibility();
        let (windows, first) = self.read_windows();
        // The focused window (none on the desktop or in the overview); an
        // older extension can't say, then the most recent one counts.
        let focused = match self.bus().and_then(|b| call_sync(b, "Focused", None, Some("(t)"))) {
            Some(v) => v.get::<(u64,)>().map(|(id,)| id).filter(|id| *id != 0),
            None => first,
        };
        // Opened from one of the apps: start there.
        let context = focused.and_then(|id| windows.iter().find(|w| w.id == id)).map(|w| (w.id, w.app));
        self.context.set(context);
        *self.windows.borrow_mut() = windows;
        mark("window list");
        self.forget_gone_thumbs();
        self.update_dots();

        self.view_app.set(None);
        self.strip_h.set(0);
        // Lowest panel while measuring, so the strip may use all the room.
        self.ui().spacer.set_size_request(-1, (SCREEN_MARGIN - ROOT_SPACING).max(0));
        self.show_view(None, false);
        self.place_panel();
        mark("strip built");
        if timing {
            self.timing_start.set(Some(t0));
        }
        let ui = self.ui();
        // Maximized and fully transparent so the panel sits centred and only
        // the panel is visible. (Fullscreen makes GNOME paint black behind.)
        if ui.win.width() <= 0 {
            // First open: lay out at the monitor's size, not 0×0, until the
            // maximized size arrives (the strip can't be narrower than a row).
            let display = WidgetExt::display(&ui.win);
            let monitor = ui.win.surface().and_then(|s| display.monitor_at_surface(&s)).or_else(|| {
                display.monitors().item(0).and_then(|m| m.downcast::<gdk::Monitor>().ok())
            });
            if let Some(m) = monitor {
                ui.win.set_default_size(m.geometry().width(), m.geometry().height());
            }
        }
        ui.win.maximize();
        ui.reveal.set_reveal_child(false);
        self.shown.set(true);
        // Before the window maps, so the shell has the glass ready for its
        // first frame (the layout of the last open; corrected after paint).
        if let Some(glass) = self.glass.get() {
            glass.start();
        }
        if let Some(live) = self.live.get() {
            live.start();
        }
        ui.win.present();
        ui.reveal.set_reveal_child(true);
        let start = self.context.get().map_or(0, |(_, app)| app);
        if let Some(tile) = self.grid().child_at_index(start as i32) {
            tile.grab_focus();
        }
        mark("presented");
        // The chips' "3m" ages; nothing else ticks.
        cancel(&self.chip_src);
        let this = self.clone();
        let id = glib::timeout_add_seconds_local(20, move || {
            this.update_chips();
            glib::ControlFlow::Continue
        });
        *self.chip_src.borrow_mut() = Some(id);
        cancel(&self.pulse_src);
        let this = self.clone();
        let id = glib::timeout_add_local(Duration::from_millis(700), move || {
            this.pulse();
            glib::ControlFlow::Continue
        });
        *self.pulse_src.borrow_mut() = Some(id);
        if self.cfg().show_search {
            self.refresh_index();
        }
        self.recount_claude();
        // Captures run in the shell's main loop; start them once the window
        // is up and faded in, so they never delay its first frames.
        cancel(&self.thumb_src);
        let this = self.clone();
        let id = glib::timeout_add_local_once(THUMBS_AFTER_OPEN, move || {
            this.thumb_src.borrow_mut().take();
            this.queue_thumbs();
        });
        *self.thumb_src.borrow_mut() = Some(id);
    }

    /// Hides and resets, ready for the next press. The process stays.
    fn dismiss(&self) {
        if !self.shown.replace(false) {
            return;
        }
        for src in [&self.hover_src, &self.revert_src, &self.refresh_src, &self.thumb_src, &self.chip_src, &self.pulse_src] {
            cancel(src);
        }
        if let Some(glass) = self.glass.get() {
            glass.stop();
        }
        if let Some(live) = self.live.get() {
            live.stop();
        }
        let ui = self.ui();
        ui.win.set_visible(false);
        ui.win.set_focus_visible(false);
        self.was_active.set(false);
        self.pointer_live.set(false);
        self.pointer_origin.set(None);
        self.pointer_tile.set(None);
        self.kbd_nav.set(false);
        self.last_tile.set(0);
        self.closing.borrow_mut().clear();
        self.thumb_queue.borrow_mut().clear();
        ui.search.set_text("");
        self.hits.borrow_mut().clear();
        self.hits_query.borrow_mut().clear();
        self.search_app.set(None);
        *self.search_filter.borrow_mut() = None;
        for i in 0..self.apps.borrow().len() {
            if let Some(tile) = self.grid().child_at_index(i as i32) {
                tile.remove_css_class("search-match");
            }
        }
        ui.results.set_visible(false);
        if !self.cfg().keep_resident {
            self.quit();
        }
    }

    // ---- Claude Code sessions ------------------------------------------------

    /// The AI apps' windows, with the Claude Code sessions' states read
    /// first (they decide which terminal windows count).
    fn read_windows(&self) -> (Vec<Win>, Option<u64>) {
        self.fetch_sessions();
        let mut sticky: HashSet<u64> =
            self.sessions.borrow().iter().filter(|(_, s)| s.0 == 0).map(|(id, _)| *id).collect();
        // A window showing another tab only counts while there are more
        // Claude Code processes in terminals than windows showing Claude
        // right now: then one of them may well be behind that tab. Once
        // Claude has quit there, those windows are plain terminals again.
        // The /proc scan takes ~10 ms, so opening uses the last count and a
        // fresh one is taken in the background after the window is up
        // (recount_claude).
        if !sticky.is_empty() {
            let showing = self.sessions.borrow().values().filter(|s| s.0 != 0).count();
            if self.claude_procs.get() <= showing {
                sticky.clear();
            }
        }
        list_windows(self.bus(), &self.apps.borrow(), &sticky)
    }

    /// Asks the extension which sessions are working and which finished
    /// unseen. An older extension doesn't know: then only the titles count.
    fn fetch_sessions(&self) {
        let mut map = HashMap::new();
        if let Some(bus) = self.bus() {
            if let Some(reply) = call_sync(bus, "Sessions", None, Some("(a(tuxb))")) {
                if let Some((list,)) = reply.get::<(Vec<(u64, u32, i64, bool)>,)>() {
                    let now = std::time::Instant::now();
                    for (id, state, secs, unseen) in list {
                        let since = now.checked_sub(Duration::from_secs(secs.max(0) as u64)).unwrap_or(now);
                        map.insert(id, (state, since, unseen));
                    }
                }
            }
        }
        *self.sessions.borrow_mut() = map;
    }

    fn session(&self, w: &Win) -> Option<Session> {
        let entry = self.sessions.borrow().get(&w.id).copied();
        match (entry, w.busy) {
            (Some((0, _, _)), _) => Some(Session::OtherTab),
            (Some((1, _, _)), _) => Some(Session::Working),
            (Some((_, _, true)), _) => Some(Session::Done),
            (Some(_), _) => Some(Session::Idle),
            (None, Some(true)) => Some(Session::Working),
            (None, Some(false)) => Some(Session::Idle),
            (None, None) => None,
        }
    }

    /// A session started or finished, or one was looked at.
    /// Windows changed while a search is typed: its results too.
    fn recompute_search(&self) {
        let query = self.ui().search.text().to_string();
        if self.shown.get() && !query.trim().is_empty() {
            self.compute_hits(&query);
        }
    }

    fn sessions_changed(&self) {
        if !self.shown.get() {
            return; // read on the next open
        }
        // The titles changed too: read them, then the states.
        let (windows, _) = self.read_windows();
        let ids: Vec<u64> = self.windows.borrow().iter().map(|w| w.id).collect();
        if windows.iter().map(|w| w.id).collect::<Vec<_>>() == ids {
            *self.windows.borrow_mut() = windows;
        } else {
            // e.g. a terminal just became a Claude Code session
            self.schedule_refresh();
        }
        self.update_dots();
        self.update_chips();
        self.recompute_search();
    }

    fn update_chips(&self) {
        let windows = self.windows.borrow();
        for (id, chip) in self.chips.borrow().iter() {
            if let Some(w) = windows.iter().find(|w| w.id == *id) {
                self.style_chip(chip, w);
            }
        }
    }

    /// The working chips' dots breathe; nothing changes (or redraws) when
    /// none is working.
    fn pulse(&self) {
        let dim = !self.pulse_dim.get();
        self.pulse_dim.set(dim);
        for chip in self.chips.borrow().values() {
            if chip.has_css_class("working") {
                if dim { chip.add_css_class("dim") } else { chip.remove_css_class("dim") }
            }
        }
    }

    fn style_chip(&self, chip: &gtk::Box, w: &Win) {
        let state = self.session(w);
        let since = self.sessions.borrow().get(&w.id).map(|s| s.1);
        let (class, text) = match state {
            Some(Session::Working) => ("working", "Working"),
            Some(Session::Done) => ("done", "Done"),
            Some(Session::OtherTab) => ("other", "Other tab"),
            _ => {
                chip.set_visible(false);
                return;
            }
        };
        chip.set_visible(true);
        chip.set_css_classes(&["status", class]);
        let text_label = chip.first_child().and_then(|d| d.next_sibling());
        if let Some(l) = text_label.as_ref().and_then(|l| l.downcast_ref::<gtk::Label>()) {
            l.set_label(text);
        }
        // How long: shown from a minute on, in the largest unit.
        let since = since.filter(|_| state != Some(Session::OtherTab));
        let age = since.map(|t| t.elapsed().as_secs()).filter(|s| *s >= 60).map(|s| match s {
            s if s < 3600 => format!("{}m", s / 60),
            s if s < 86400 => format!("{}h", s / 3600),
            s => format!("{}d", s / 86400),
        });
        if let Some(l) = text_label.and_then(|l| l.next_sibling()).and_then(|l| l.downcast::<gtk::Label>().ok()) {
            l.set_visible(age.is_some());
            l.set_label(&age.unwrap_or_default());
        }
        chip.set_tooltip_text(Some(match state {
            Some(Session::Working) => "Claude is working in this session",
            Some(Session::OtherTab) => "Another tab is showing in this window; Claude Code's status shows when its tab is active",
            _ => "Claude finished here since you last looked",
        }));
    }

    // ---- search ---------------------------------------------------------------

    fn apply_search_visibility(&self) {
        self.ui().spacer.set_visible(true); // it also places the folder
        let on = self.cfg().show_search;
        let ui = self.ui();
        ui.search_bar.set_visible(on);
        if !on {
            ui.results.set_visible(false);
        }
        ui.search.set_key_capture_widget(if on { Some(&ui.win) } else { None::<&gtk::ApplicationWindow> });
    }

    /// Counts Claude Code processes off the UI thread; if that changes which
    /// terminal windows count as Claude Code, the strip follows.
    fn recount_claude(&self) {
        let any_other_tab = self.sessions.borrow().values().any(|s| s.0 == 0);
        if !any_other_tab || self.counting.replace(true) {
            return;
        }
        let task = gio::spawn_blocking(claude_in_terminals);
        let this = self.clone();
        glib::spawn_future_local(async move {
            if let Ok(n) = task.await {
                let showing = this.sessions.borrow().values().filter(|s| s.0 != 0).count();
                let before = this.claude_procs.get() > showing;
                this.claude_procs.set(n);
                if this.shown.get() && before != (n > showing) {
                    this.schedule_refresh();
                }
            }
            this.counting.set(false);
        });
    }

    /// Reads what Claude Code added to its logs, off the UI thread.
    fn refresh_index(&self) {
        if self.indexing.replace(true) {
            return;
        }
        let index = self.index.clone();
        let home = glib::home_dir().to_string_lossy().into_owned();
        let task = gio::spawn_blocking(move || {
            let mut index = index.lock().unwrap_or_else(|e| e.into_inner());
            index.update();
            (index.sessions(), index.projects(&home))
        });
        let this = self.clone();
        glib::spawn_future_local(async move {
            if let Ok((sessions, projects)) = task.await {
                *this.conversations.borrow_mut() = sessions;
                *this.projects.borrow_mut() = projects;
                if this.shown.get() && !this.ui().search.text().is_empty() {
                    this.run_search();
                }
            }
            this.indexing.set(false);
        });
    }

    /// The query changed.
    fn run_search(&self) {
        let query = self.ui().search.text().to_string();
        if query.trim().is_empty() {
            self.hits.borrow_mut().clear();
            self.render_hits();
            return;
        }
        self.compute_hits(&query);
    }

    fn compute_hits(&self, query: &str) {
        let apps: Vec<String> = self.apps.borrow().iter().map(|a| a.name.clone()).collect();
        let windows: Vec<(u64, usize, String)> =
            self.windows.borrow().iter().map(|w| (w.id, w.app, w.title.clone())).collect();
        let home = glib::home_dir().to_string_lossy().into_owned();
        let hits = {
            let conversations = self.conversations.borrow();
            let projects = self.projects.borrow();
            let src = search::Sources {
                apps: &apps, windows: &windows, sessions: &conversations, projects: &projects, home: &home,
            };
            search::search(query, &src)
        };
        // A new query starts at the best result; recomputing the same query
        // (windows changed) keeps the selection where it is.
        let same_query = self.hits_query.replace(query.to_string()) == query;
        let old = self.hits.borrow().get(self.selected.get()).map(|h| h.action.clone()).filter(|_| same_query);
        let sel = old.and_then(|a| hits.iter().position(|h| h.action == a)).unwrap_or(0);
        *self.hits.borrow_mut() = hits;
        self.selected.set(sel);
        self.render_hits();
    }

    fn hit_icon(&self, hit: &search::Hit) -> gtk::Image {
        let apps = self.apps.borrow();
        let image = match (hit.group, hit.app.and_then(|i| apps.get(i))) {
            (_, Some(app)) => app.icon(28),
            _ => match apps.iter().find(|a| a.terminal.is_some()) {
                Some(claude) => claude.icon(28),
                None => gtk::Image::from_icon_name("utilities-terminal-symbolic"),
            },
        };
        image.set_pixel_size(28);
        image.add_css_class("result-icon");
        image
    }

    fn render_hits(&self) {
        let ui = self.ui();
        while let Some(child) = ui.results_list.first_child() {
            ui.results_list.remove(&child);
        }
        self.hit_rows.borrow_mut().clear();
        self.pointer_at_render.set(self.pointer_at.get());
        let query = ui.search.text();
        ui.results.set_visible(!query.trim().is_empty() && self.cfg().show_search);
        let hits = self.hits.borrow().clone();
        if hits.is_empty() {
            let none = gtk::Label::builder().label("No matches").xalign(0.0).build();
            none.add_css_class("results-empty");
            ui.results_list.append(&none);
            self.sync_strip();
            return;
        }
        for (i, hit) in hits.iter().enumerate() {
            let row = gtk::Box::builder().spacing(12).build();
            row.add_css_class("result");
            if i == self.selected.get() {
                row.add_css_class("selected");
            }
            row.append(&self.hit_icon(hit));
            let text = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(1)
                .hexpand(true)
                .valign(gtk::Align::Center)
                .build();
            let title = gtk::Label::builder()
                .label(&hit.title)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            title.add_css_class("result-title");
            let detail = gtk::Label::builder()
                .label(&hit.detail)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            detail.add_css_class("result-detail");
            text.append(&title);
            text.append(&detail);
            row.append(&text);
            let tag = gtk::Label::new(Some(match hit.action {
                search::Action::App(_) => "Open",
                search::Action::Window(_) => "Switch to",
                search::Action::Resume { .. } => "Resume",
                search::Action::NewSession { .. } => "New session",
            }));
            tag.add_css_class("result-tag");
            row.append(&tag);
            let click = gtk::GestureClick::new();
            let this = self.clone();
            click.connect_released(move |_, _, _, _| this.activate_hit(i));
            row.add_controller(click);
            let motion = gtk::EventControllerMotion::new();
            let this = self.clone();
            let weak = row.downgrade();
            motion.connect_motion(move |_, x, y| {
                // in window coordinates, so it compares with pointer_at
                if let Some(p) = weak.upgrade().and_then(|r| {
                    r.compute_point(&this.ui().win, &graphene::Point::new(x as f32, y as f32))
                }) {
                    this.pointer_at.set((p.x() as f64, p.y() as f64));
                }
                if this.pointer_at.get() != this.pointer_at_render.get() && this.selected.get() != i {
                    this.select_hit(i);
                }
            });
            row.add_controller(motion);
            ui.results_list.append(&row);
            self.hit_rows.borrow_mut().push(row);
        }
        drop(hits);
        self.sync_strip();
    }

    /// The previews follow the search: the selected app's windows, or only
    /// the windows that match; all of them again when the search is empty.
    fn sync_strip(&self) {
        let ui = self.ui();
        let (app, filter) = if ui.search.text().trim().is_empty() {
            (None, None)
        } else {
            let hits = self.hits.borrow();
            match hits.get(self.selected.get()).map(|h| &h.action) {
                Some(search::Action::App(i)) => (Some(*i), None),
                _ => {
                    let ids = hits
                        .iter()
                        .filter_map(|h| match h.action {
                            search::Action::Window(id) => Some(id),
                            _ => None,
                        })
                        .collect();
                    (None, Some(ids))
                }
            }
        };
        let changed = app != self.search_app.get() || filter != *self.search_filter.borrow();
        self.search_app.set(app);
        *self.search_filter.borrow_mut() = filter;
        let grid = self.grid();
        for i in 0..self.apps.borrow().len() {
            if let Some(tile) = grid.child_at_index(i as i32) {
                if Some(i) == app { tile.add_css_class("search-match") } else { tile.remove_css_class("search-match") }
            }
        }
        if changed && self.cfg().show_previews {
            cancel(&self.hover_src);
            cancel(&self.revert_src);
            self.show_view(app, true);
        }
    }

    fn select_hit(&self, i: usize) {
        let rows = self.hit_rows.borrow();
        if let Some(old) = rows.get(self.selected.get()) {
            old.remove_css_class("selected");
        }
        self.selected.set(i);
        if let Some(row) = rows.get(i) {
            row.add_css_class("selected");
            if let Some(b) = row.compute_bounds(&self.ui().results_list) {
                let y = b.y() as f64;
                self.ui().results_scroll.vadjustment().clamp_page(y, y + b.height() as f64);
            }
        }
        drop(rows);
        self.sync_strip();
    }

    fn activate_hit(&self, i: usize) {
        let Some(hit) = self.hits.borrow().get(i).cloned() else { return };
        match hit.action {
            search::Action::App(app) => self.open_app(app),
            search::Action::Window(id) => {
                if self.activate_window(id) {
                    self.dismiss();
                }
            }
            search::Action::Resume { dir, id } => {
                let command = format!("{} --resume {}", self.cfg().claude_command.trim(), id);
                self.start_claude(&dir, &command);
            }
            search::Action::NewSession { dir } => {
                let command = self.cfg().claude_command.trim().to_string();
                self.start_claude(&dir, &command);
            }
        }
    }

    fn start_claude(&self, dir: &str, command: &str) {
        let info = claude_terminal(&self.cfg(), dir, command);
        if let Some(info) = info {
            let ctx = WidgetExt::display(&self.ui().win).app_launch_context();
            if let Err(e) = info.launch(&[], Some(&ctx)) {
                eprintln!("ai-launcher: could not start Claude Code in {dir}: {e}");
            }
        }
        self.dismiss();
    }

    // ---- glass: shell-kit's Glass, set up in build_window -------------------

    // ---- folder -------------------------------------------------------------

    /// The folder: a grid of app tiles.
    fn build_grid(&self) {
        let ui = self.ui();
        if let Some(old) = self.grid.borrow_mut().take() {
            ui.panel.remove(&old);
        }
        while let Some(child) = ui.panel.first_child() {
            ui.panel.remove(&child);
        }
        let apps = self.apps.borrow();
        // One row up to 6 apps, else rows as even as possible.
        let n = apps.len().max(1);
        let per_line = n.div_ceil(n.div_ceil(6));
        self.per_line.set(per_line);
        let grid = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .homogeneous(true)
            .column_spacing(4)
            .row_spacing(4)
            .activate_on_single_click(true)
            .min_children_per_line(per_line as u32)
            .max_children_per_line(per_line as u32)
            .build();
        let mut dot_rows = Vec::new();
        let mut tile_notes = Vec::new();
        for (i, app) in apps.iter().enumerate() {
            let tile = gtk::Box::new(gtk::Orientation::Vertical, 8);
            tile.add_css_class("tile");
            // Same rounded shape for every icon, whatever its own background.
            let plate = gtk::Box::builder()
                .halign(gtk::Align::Center)
                .overflow(gtk::Overflow::Hidden)
                .build();
            plate.add_css_class("icon-plate");
            plate.append(&app.icon(56));
            let icon = gtk::Overlay::builder().halign(gtk::Align::Center).child(&plate).build();
            if app.terminal.is_some() {
                let badge = gtk::Label::builder()
                    .label(">_")
                    .halign(gtk::Align::End)
                    .valign(gtk::Align::End)
                    .build();
                badge.add_css_class("term-badge");
                icon.add_overlay(&badge);
            }
            // One dot per open window (up to 3), like a dock.
            let dots = gtk::Box::builder().halign(gtk::Align::Center).spacing(4).build();
            dots.add_css_class("dots");
            dot_rows.push(dots.clone());
            let top = gtk::Box::new(gtk::Orientation::Vertical, 5);
            top.append(&icon);
            top.append(&dots);
            let label = gtk::Label::builder()
                .label(&app.name)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(11)
                .build();
            label.add_css_class("tile-name");
            tile.append(&top);
            tile.append(&label);
            // Under the name: the number hint, swapped for "No open windows"
            // while this app is shown and has none. Same slot, so nothing
            // moves.
            let note = gtk::Stack::builder()
                .transition_type(gtk::StackTransitionType::Crossfade)
                .transition_duration(160)
                .vhomogeneous(true)
                .hhomogeneous(true)
                .build();
            let key = gtk::Label::builder().halign(gtk::Align::Center).build();
            if i < 9 && self.cfg().number_hints {
                key.set_label(&(i + 1).to_string());
            }
            key.add_css_class("tile-key");
            note.add_named(&key, Some("key"));
            let none = gtk::Label::builder()
                .label(if app.terminal.is_some() { "No open sessions" } else { "No open windows" })
                .halign(gtk::Align::Center)
                .build();
            none.add_css_class("tile-note");
            note.add_named(&none, Some("none"));
            note.set_visible_child_name("key");
            tile.append(&note);
            tile_notes.push(note);
            grid.append(&tile);
            if let Some(child) = grid.child_at_index(i as i32) {
                self.watch_tile(&child, i);
            }
        }
        let this = self.clone();
        grid.connect_child_activated(move |_, c| this.open_app(c.index() as usize));
        ui.panel.append(&grid);
        if apps.is_empty() {
            ui.panel.append(&gtk::Label::new(Some("No AI apps found")));
        }
        *self.dot_rows.borrow_mut() = dot_rows;
        *self.tile_notes.borrow_mut() = tile_notes;
        *self.grid.borrow_mut() = Some(grid);
    }

    fn watch_tile(&self, child: &gtk::FlowBoxChild, index: usize) {
        let motion = gtk::EventControllerMotion::new();
        let this = self.clone();
        motion.connect_motion(move |_, _, _| this.hover_tile(index));
        let this = self.clone();
        motion.connect_leave(move |_| this.unhover_tile(index));
        child.add_controller(motion);
        let focus = gtk::EventControllerFocus::new();
        let this = self.clone();
        focus.connect_enter(move |_| this.focus_tile(index));
        child.add_controller(focus);
        let middle = gtk::GestureClick::builder().button(gdk::BUTTON_MIDDLE).build();
        let this = self.clone();
        middle.connect_released(move |_, _, _, _| this.launch(index));
        child.add_controller(middle);
    }

    fn update_dots(&self) {
        let windows = self.windows.borrow();
        for (i, row) in self.dot_rows.borrow().iter().enumerate() {
            while let Some(child) = row.first_child() {
                row.remove(&child);
            }
            // Most telling first: done, then working, then the rest.
            let mut states: Vec<Option<Session>> =
                windows.iter().filter(|w| w.app == i).map(|w| self.session(w)).collect();
            states.sort_by_key(|s| match s {
                Some(Session::Done) => 0,
                Some(Session::Working) => 1,
                _ => 2,
            });
            let current = self.context.get().is_some_and(|(_, app)| app == i);
            if let Some(tile) = row.ancestor(gtk::FlowBoxChild::static_type()) {
                if current { tile.add_css_class("current-app") } else { tile.remove_css_class("current-app") }
            }
            for state in states.iter().take(3) {
                let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                dot.add_css_class("dot");
                match state {
                    Some(Session::Working) => dot.add_css_class("working"),
                    Some(Session::Done) => dot.add_css_class("done"),
                    _ => {}
                }
                row.append(&dot);
            }
        }
    }

    /// Arms hovering once the pointer really moves. The folder opens under
    /// the pointer, and that alone must not pick an app.
    fn on_pointer_motion(&self, x: f64, y: f64) {
        self.pointer_at.set((x, y));
        if self.pointer_live.get() {
            return;
        }
        match self.pointer_origin.get() {
            None => self.pointer_origin.set(Some((x, y))),
            Some((ox, oy)) => {
                if (x - ox).hypot(y - oy) >= POINTER_ARM_PX {
                    self.pointer_live.set(true);
                }
            }
        }
    }

    fn hover_tile(&self, index: usize) {
        if !self.pointer_live.get() || self.pointer_tile.get() == Some(index) || !self.cfg().show_previews {
            return;
        }
        self.pointer_tile.set(Some(index));
        cancel(&self.hover_src);
        cancel(&self.revert_src);
        let this = self.clone();
        let delay = self.cfg().hover_delay;
        let id = glib::timeout_add_local_once(delay, move || {
            this.hover_src.borrow_mut().take();
            this.show_app(Some(index));
        });
        *self.hover_src.borrow_mut() = Some(id);
    }

    fn unhover_tile(&self, index: usize) {
        if self.pointer_tile.get() == Some(index) {
            self.pointer_tile.set(None);
        }
        cancel(&self.hover_src);
        self.schedule_revert();
    }

    /// Pointing at neither an app nor the strip: back to all windows, unless
    /// the pointer gets to one of them first.
    fn schedule_revert(&self) {
        cancel(&self.revert_src);
        // Back to all windows, or to what the search shows.
        let base = self.search_app.get();
        if self.view_app.get() == base {
            return;
        }
        let this = self.clone();
        let id = glib::timeout_add_local_once(REVERT_DELAY, move || {
            this.revert_src.borrow_mut().take();
            let base = this.search_app.get();
            if this.view_app.get() != base && !this.strip_has_focus() {
                this.show_view(base, true);
            }
        });
        *self.revert_src.borrow_mut() = Some(id);
    }

    fn focus_tile(&self, index: usize) {
        self.last_tile.set(index);
        if self.kbd_nav.get() && self.cfg().show_previews && !self.refocusing.get() {
            // not the initial focus on open
            self.show_app(Some(index));
        }
    }

    /// Strip shows only this app's windows.
    fn show_app(&self, index: Option<usize>) {
        if index != self.view_app.get() {
            self.show_view(index, true);
        }
    }

    /// Go to the app's most recent window, or start it.
    fn open_app(&self, index: usize) {
        let latest = self.windows.borrow().iter().find(|w| w.app == index).map(|w| w.id);
        if let Some(id) = latest {
            if self.activate_window(id) {
                self.dismiss();
                return;
            }
        }
        self.launch(index);
    }

    fn launch(&self, index: usize) {
        let ui = self.ui();
        let ctx = WidgetExt::display(&ui.win).app_launch_context();
        if let Some(app) = self.apps.borrow().get(index) {
            if let Err(e) = app.info.launch(&[], Some(&ctx)) {
                eprintln!("ai-launcher: could not start {}: {e}", app.name);
            }
        }
        self.dismiss();
    }

    fn activate_window(&self, id: u64) -> bool {
        self.bus()
            .and_then(|bus| call_sync(bus, "Activate", Some(&(id,).to_variant()), None))
            .is_some()
    }

    // ---- preview strip ------------------------------------------------------

    /// Shows `app`'s windows in the strip, or all windows if None.
    fn show_view(&self, app: Option<usize>, animate: bool) {
        let mut wins: Vec<Win> = self
            .windows
            .borrow()
            .iter()
            .filter(|w| app.is_none_or(|a| w.app == a))
            .cloned()
            .collect();
        let filter = if app.is_none() { self.search_filter.borrow().clone() } else { None };
        if let Some(ids) = &filter {
            // searching: only the matching windows, best match first
            wins.retain(|w| ids.contains(&w.id));
            wins.sort_by_key(|w| ids.iter().position(|id| *id == w.id));
        } else if let Some((id, current)) = self.context.get() {
            // The window you were in, then the rest of its app's, then the
            // others; each most recent first (the sort is stable).
            wins.sort_by_key(|w| if w.id == id { 0 } else if w.app == current { 1 } else { 2 });
        }
        self.view_app.set(app);
        let refocus = self.strip_has_focus();
        self.cards.borrow_mut().clear();
        self.pictures.borrow_mut().clear();
        self.chips.borrow_mut().clear();
        self.live_targets.borrow_mut().clear();
        let ui = self.ui();
        // An app with no windows: nothing up here, its tile says so.
        let shown = !wins.is_empty();
        for (i, note) in self.tile_notes.borrow().iter().enumerate() {
            note.set_transition_type(if animate {
                gtk::StackTransitionType::Crossfade
            } else {
                gtk::StackTransitionType::None
            });
            note.set_visible_child_name(if app == Some(i) && !shown { "none" } else { "key" });
        }
        let page: gtk::Widget = if shown {
            let page = self.build_strip(app, &wins);
            ui.stack.add_child(&page);
            self.strip_h.set(page.measure(gtk::Orientation::Vertical, -1).1);
            self.page.set(Some(Page::Strip));
            page.upcast()
        } else {
            self.page.set(Some(Page::Empty));
            ui.empty_page.clone().upcast()
        };
        if let Some(live) = self.live.get() {
            live.set_with_holes(self.live_targets.borrow().clone());
        }
        // Keeps the slot's height when the last window goes away.
        ui.empty_page.set_size_request(-1, self.strip_h.get());
        ui.strip.set_opacity(if shown { 1.0 } else { 0.0 });
        ui.stack.set_transition_type(if animate {
            gtk::StackTransitionType::Crossfade
        } else {
            gtk::StackTransitionType::None
        });
        ui.stack.set_visible_child(&page);
        if animate {
            cancel(&self.prune_src);
            let this = self.clone();
            let delay = Duration::from_millis(ui.stack.transition_duration() as u64 + 60);
            let id = glib::timeout_add_local_once(delay, move || {
                this.prune_src.borrow_mut().take();
                this.prune_pages();
            });
            *self.prune_src.borrow_mut() = Some(id);
        } else {
            self.prune_pages();
        }
        if refocus {
            self.refocusing.set(true);
            if !self.focus_card(0) {
                self.focus_grid();
            }
            self.refocusing.set(false);
        }
    }

    fn prune_pages(&self) {
        let ui = self.ui();
        let visible = ui.stack.visible_child();
        let mut child = ui.stack.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            if Some(&c) != visible.as_ref() && c != *ui.empty_page.upcast_ref::<gtk::Widget>() {
                ui.stack.remove(&c);
            }
        }
    }

    fn build_strip(&self, app: Option<usize>, wins: &[Win]) -> gtk::Box {
        let apps = self.apps.borrow();
        let total = self.windows.borrow().len();
        let strip = gtk::Box::new(gtk::Orientation::Vertical, 0);

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        head.add_css_class("strip-head");
        let title = gtk::Label::builder()
            .label(match app.and_then(|a| apps.get(a)) {
                None if self.search_filter.borrow().is_some() => "Matching windows".to_string(),
                None => "Open windows".to_string(),
                Some(a) => a.name.clone(),
            })
            .xalign(0.0)
            .build();
        title.add_css_class("strip-title");
        let n = wins.len();
        let count = gtk::Label::builder()
            .label(match app {
                None => n.to_string(),
                Some(_) if n == 0 => String::new(),
                Some(_) => format!("{n} window{}", if n == 1 { "" } else { "s" }),
            })
            .xalign(0.0)
            .hexpand(true)
            .build();
        count.add_css_class("strip-count");
        head.append(&title);
        head.append(&count);
        if app.is_some() && total > 0 && n < total {
            let show_all = gtk::Button::builder()
                .label(format!("All {total}"))
                .focusable(false)
                .valign(gtk::Align::Center)
                .build();
            show_all.add_css_class("show-all");
            let this = self.clone();
            show_all.connect_clicked(move |_| this.show_view(None, true));
            head.append(&show_all);
        }
        strip.append(&head);

        let mut cards: Vec<gtk::Widget> = Vec::new();
        for w in wins {
            if let Some(a) = apps.get(w.app) {
                cards.push(self.build_card(a, w).upcast());
            }
        }
        if let Some((i, a)) = app.and_then(|i| apps.get(i).map(|a| (i, a))) {
            cards.push(self.build_new_card(a, i).upcast());
        }

        // Rows as even as possible, at most MAX_CARDS_PER_ROW wide. The
        // first cards (the most relevant) sit in the bottom row, nearest the
        // folder; more rows stack upward.
        let n = cards.len().max(1);
        let cols = n.div_ceil(n.div_ceil(MAX_CARDS_PER_ROW));
        self.strip_cols.set(cols);
        let rows = gtk::Box::new(gtk::Orientation::Vertical, CARD_GAP);
        for chunk in cards.chunks(cols).rev() {
            let row = gtk::Box::builder().spacing(CARD_GAP).halign(gtk::Align::Start).build();
            for card in chunk {
                row.append(card);
            }
            rows.append(&row);
        }

        // Taller than the screen allows: scroll, starting at the bottom.
        // External: no sideways scrolling, but the strip's size animation
        // may briefly make it narrower than a row (it clips, no warnings).
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .propagate_natural_width(true)
            .propagate_natural_height(true)
            .child(&rows)
            .build();
        scroll.set_max_content_height(self.strip_max_height());
        // Stays at the bottom through layout changes, unless scrolled up.
        let adj = scroll.vadjustment();
        let pinned = Rc::new(Cell::new(true));
        let p = pinned.clone();
        adj.connect_value_changed(move |a| p.set(a.value() + a.page_size() >= a.upper() - 1.0));
        adj.connect_changed(move |a| {
            if pinned.get() {
                a.set_value(a.upper() - a.page_size());
            }
        });
        if let Some(live) = self.live.get() {
            live.set_clip(&scroll);
        }
        strip.append(&scroll);
        strip
    }

    fn screen_height(&self) -> i32 {
        let ui = self.ui();
        match ui.win.height() {
            h if h > 0 => h,
            _ => ui
                .win
                .surface()
                .and_then(|s| WidgetExt::display(&ui.win).monitor_at_surface(&s))
                .map_or(900, |m| m.geometry().height()),
        }
    }

    /// Height left for the strip above the folder, with the spacer below
    /// it `spacer` tall.
    fn room_above(&self, spacer: i32) -> i32 {
        let panel = self.ui().panel.measure(gtk::Orientation::Vertical, -1).1;
        self.screen_height() - SCREEN_MARGIN - panel - 2 * ROOT_SPACING - spacer
    }

    fn strip_room(&self) -> i32 {
        self.room_above(self.ui().spacer.height_request().max(0))
    }

    /// How tall the rows of previews may get before they scroll.
    fn strip_max_height(&self) -> i32 {
        (self.strip_room() - STRIP_CHROME).max(THUMB_H + 40)
    }

    /// On open: the folder sits centred when the previews fit above it;
    /// with more rows it moves down just enough to make room. It stays put
    /// while the launcher is open (the spacer under it doesn't change), so
    /// hovering never moves the apps.
    fn place_panel(&self) {
        let ui = self.ui();
        let panel = ui.panel.measure(gtk::Orientation::Vertical, -1).1;
        let centred = ((self.screen_height() - panel) / 2 - ROOT_SPACING).max(0);
        let lowest = (SCREEN_MARGIN - ROOT_SPACING).max(0) + self.search_room();
        let spacer = if !ui.strip.is_visible() {
            centred
        } else {
            let strip = ui.strip.measure(gtk::Orientation::Vertical, -1).1;
            if strip <= self.room_above(centred.max(lowest)) {
                centred
            } else {
                (self.room_above(0) - strip).clamp(lowest, centred)
            }
        };
        let centred = centred.max(lowest);
        let spacer = spacer.max(lowest).min(centred.max(lowest));
        ui.spacer.set_size_request(-1, spacer);
        // The bar is as wide as the folder; results scroll in what is left.
        let width = ui.panel.measure(gtk::Orientation::Horizontal, -1).1;
        ui.spacer.set_width_request(width);
        let bar = ui.search_bar.measure(gtk::Orientation::Vertical, -1).1;
        ui.results_scroll.set_max_content_height((spacer - bar - SEARCH_GAP - SCREEN_MARGIN - 12).max(52));
    }

    /// Height the search bar and a few results need under the folder.
    fn search_room(&self) -> i32 {
        let ui = self.ui();
        if !ui.search_bar.is_visible() {
            return 0;
        }
        ui.search_bar.measure(gtk::Orientation::Vertical, -1).1 + SEARCH_GAP + SEARCH_RESULTS_MIN
    }

    /// Rounded thumbnail area of a card; `base` is shown behind.
    fn card_frame(card: &gtk::Box, base: &impl IsA<gtk::Widget>) -> gtk::Overlay {
        let frame = gtk::Overlay::builder().overflow(gtk::Overflow::Hidden).build();
        frame.add_css_class("thumb");
        base.set_size_request(THUMB_W, THUMB_H);
        frame.set_child(Some(base));
        card.append(&frame);
        frame
    }

    fn card_title(card: &gtk::Box, app: &App, text: &str) {
        let row = gtk::Box::builder()
            .spacing(6)
            .margin_top(7)
            .margin_start(2)
            .margin_end(2)
            .build();
        row.append(&app.icon(16));
        let label = gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .max_width_chars(1)
            .build();
        label.add_css_class("card-title");
        row.append(&label);
        card.append(&row);
    }

    fn build_card(&self, app: &App, w: &Win) -> gtk::Box {
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .focusable(true)
            .build();
        card.add_css_class("card");
        if w.minimized {
            card.add_css_class("minimized");
        }
        if self.context.get().is_some_and(|(id, _)| id == w.id) {
            card.add_css_class("current");
            card.set_tooltip_text(Some("The window you were in"));
        }
        if self.closing.borrow().contains(&w.id) {
            card.add_css_class("closing");
        }
        // The app icon until (or if never) the capture arrives.
        let fallback = app.icon(48);
        fallback.set_opacity(0.6);
        let frame = Self::card_frame(&card, &fallback);
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Cover)
            .can_shrink(true)
            .build();
        if let Some(t) = self.thumbs.borrow().get(&w.id) {
            picture.set_paintable(Some(t));
        }
        frame.add_overlay(&picture);
        self.pictures.borrow_mut().insert(w.id, picture);
        let close = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .focusable(false)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .tooltip_text("Close window")
            .build();
        close.add_css_class("card-close");
        let this = self.clone();
        let weak = card.downgrade();
        let id = w.id;
        close.connect_clicked(move |_| {
            if let Some(card) = weak.upgrade() {
                this.close_window(card.upcast_ref(), id);
            }
        });
        frame.add_overlay(&close);
        // The live preview leaves a hole for the button only while it shows:
        // its CSS fade can't be seen from here, so the widget's own opacity
        // follows the card's hover/focus (after the fade-out, when leaving).
        close.set_opacity(0.0);
        let weak_close = close.downgrade();
        card.connect_state_flags_changed(move |card, _| {
            let Some(close) = weak_close.upgrade() else { return };
            let on = |c: &gtk::Box| c.state_flags().intersects(gtk::StateFlags::PRELIGHT | gtk::StateFlags::FOCUS_VISIBLE);
            if on(card) {
                close.set_opacity(1.0);
            } else if close.opacity() > 0.0 {
                let card = card.downgrade();
                let close = close.downgrade();
                glib::timeout_add_local_once(Duration::from_millis(130), move || {
                    if let (Some(card), Some(close)) = (card.upgrade(), close.upgrade()) {
                        if !on(&card) {
                            close.set_opacity(0.0);
                        }
                    }
                });
            }
        });
        let mut holes: Vec<(gtk::Widget, f64)> = vec![(close.clone().upcast(), 11.0)];
        if app.terminal.is_some() {
            let chip = gtk::Box::builder()
                .spacing(6)
                .halign(gtk::Align::Start)
                .valign(gtk::Align::Start)
                .can_target(false)
                .build();
            chip.add_css_class("status");
            let dot = gtk::Box::builder().valign(gtk::Align::Center).build();
            dot.add_css_class("status-dot");
            let text = gtk::Label::new(None);
            text.add_css_class("status-text");
            let age = gtk::Label::new(None);
            age.add_css_class("status-time");
            chip.append(&dot);
            chip.append(&text);
            chip.append(&age);
            frame.add_overlay(&chip);
            holes.push((chip.clone().upcast(), 99.0));
            self.chips.borrow_mut().insert(w.id, chip.clone());
            self.style_chip(&chip, w);
        }
        if !w.minimized && !self.closing.borrow().contains(&w.id) {
            self.live_targets.borrow_mut().push((frame.clone().upcast(), w.id, 0.0, holes));
        }
        Self::card_title(&card, app, if w.title.is_empty() { &app.name } else { &w.title });

        let click = gtk::GestureClick::builder().button(0).build();
        let this = self.clone();
        let weak = card.downgrade();
        click.connect_released(move |g, _, x, y| {
            let Some(card) = weak.upgrade() else { return };
            if !card.contains(x, y) {
                return; // press inside, release outside
            }
            match g.current_button() {
                gdk::BUTTON_MIDDLE => this.close_window(card.upcast_ref(), id),
                gdk::BUTTON_PRIMARY => this.activate_card(card.upcast_ref(), Some(id)),
                _ => {}
            }
        });
        card.add_controller(click);
        self.cards.borrow_mut().push((card.clone().upcast(), Some(w.clone())));
        card
    }

    fn build_new_card(&self, app: &App, index: usize) -> gtk::Box {
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .focusable(true)
            .tooltip_text(format!("New {} {}", app.name, app.what()))
            .build();
        card.add_css_class("card");
        card.add_css_class("new-card");
        let plus = gtk::Image::from_icon_name("list-add-symbolic");
        plus.set_pixel_size(28);
        plus.add_css_class("new-icon");
        Self::card_frame(&card, &plus);
        Self::card_title(&card, app, if app.terminal.is_some() { "New session" } else { "New window" });
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_PRIMARY).build();
        let this = self.clone();
        click.connect_released(move |_, _, _, _| this.launch(index));
        card.add_controller(click);
        self.cards.borrow_mut().push((card.clone().upcast(), None));
        card
    }

    fn activate_card(&self, _card: &gtk::Widget, id: Option<u64>) {
        match id {
            None => {
                if let Some(app) = self.view_app.get() {
                    self.launch(app);
                }
            }
            Some(id) => {
                if !self.closing.borrow().contains(&id) && self.activate_window(id) {
                    self.dismiss();
                }
            }
        }
    }

    fn close_window(&self, card: &gtk::Widget, id: u64) {
        if !self.closing.borrow_mut().insert(id) {
            return;
        }
        // Stays focusable, so the keyboard focus survives the refresh.
        card.add_css_class("closing");
        // Dimmed while it closes: the static picture, not the live one.
        self.live_targets.borrow_mut().retain(|t| t.1 != id);
        if let Some(live) = self.live.get() {
            live.set_with_holes(self.live_targets.borrow().clone());
        }
        if let Some(bus) = self.bus() {
            call_sync(bus, "Close", Some(&(id,).to_variant()), None);
        }
        // The extension signals the change; this is the fallback for a
        // window that asks first ("Leave site?") or ignores the request.
        let this = self.clone();
        glib::timeout_add_local_once(Duration::from_millis(1500), move || this.refresh());
    }

    // ---- window list and thumbnails -----------------------------------------

    fn thumb_dir() -> PathBuf {
        glib::user_runtime_dir().join("ai-launcher-thumbs")
    }

    /// Last captures from earlier runs, shown until fresh ones arrive.
    fn load_cached_thumbs(&self) {
        let Ok(entries) = std::fs::read_dir(Self::thumb_dir()) else { return };
        let mut thumbs = self.thumbs.borrow_mut();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(id) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".png"))
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            if let Ok(t) = gdk::Texture::from_filename(&path) {
                thumbs.insert(id, t);
            }
        }
    }

    /// Drops captures (memory and files) of windows that are gone.
    fn forget_gone_thumbs(&self) {
        let ids: HashSet<u64> = self.windows.borrow().iter().map(|w| w.id).collect();
        self.thumbs.borrow_mut().retain(|id, _| {
            let keep = ids.contains(id);
            if !keep {
                let _ = std::fs::remove_file(Self::thumb_dir().join(format!("{id}.png")));
            }
            keep
        });
    }

    fn queue_thumbs(&self) {
        {
            let mut queue = self.thumb_queue.borrow_mut();
            let thumbs = self.thumbs.borrow();
            for w in self.windows.borrow().iter() {
                // GNOME doesn't draw minimized windows; a capture would
                // replace the last real picture with an empty one.
                if w.minimized && thumbs.contains_key(&w.id) {
                    continue;
                }
                if !queue.contains(&w.id) {
                    queue.push_back(w.id);
                }
            }
        }
        self.next_thumb();
    }

    /// Captures one window at a time, so the shell never stalls.
    fn next_thumb(&self) {
        if self.thumb_busy.get() || !self.shown.get() {
            return;
        }
        let Some(id) = self.thumb_queue.borrow_mut().pop_front() else { return };
        let Some(bus) = self.bus() else { return };
        self.thumb_busy.set(true);
        let scale = self.ui().win.surface().map(|s| s.scale()).unwrap_or(2.0);
        let w = (THUMB_W as f64 * scale).ceil() as u32;
        let h = (THUMB_H as f64 * scale).ceil() as u32;
        let this = self.clone();
        bus.call(
            Some(BUS_NAME),
            OBJECT_PATH,
            BUS_NAME,
            "Thumbnail",
            Some(&(id, w, h).to_variant()),
            Some(glib::VariantTy::new("(s)").unwrap()),
            gio::DBusCallFlags::NO_AUTO_START,
            3000,
            gio::Cancellable::NONE,
            move |result| {
                let path = result.ok().and_then(|v| v.get::<(String,)>()).map(|(p,)| p);
                this.thumb_done(id, path);
            },
        );
    }

    fn thumb_done(&self, id: u64, path: Option<String>) {
        self.thumb_busy.set(false);
        if let Some(texture) = path.and_then(|p| gdk::Texture::from_filename(p).ok()) {
            if let Some(picture) = self.pictures.borrow().get(&id) {
                picture.set_paintable(Some(&texture));
            }
            self.thumbs.borrow_mut().insert(id, texture);
        }
        self.next_thumb();
    }

    fn schedule_refresh(&self) {
        if !self.shown.get() || self.refresh_src.borrow().is_some() {
            return;
        }
        let this = self.clone();
        let id = glib::timeout_add_local_once(Duration::from_millis(150), move || {
            this.refresh_src.borrow_mut().take();
            this.refresh();
        });
        *self.refresh_src.borrow_mut() = Some(id);
    }

    /// Window list changed: update dots, strip and thumbnails.
    fn refresh(&self) {
        if !self.shown.get() {
            return;
        }
        let (windows, _) = self.read_windows();
        if windows == *self.windows.borrow() {
            // Nothing changed (e.g. a close was refused): undo "closing".
            self.closing.borrow_mut().clear();
            for (card, _) in self.cards.borrow().iter() {
                card.remove_css_class("closing");
            }
            return;
        }
        let old_ids: HashSet<u64> = self.windows.borrow().iter().map(|w| w.id).collect();
        let new_ids: Vec<u64> =
            windows.iter().map(|w| w.id).filter(|id| !old_ids.contains(id)).collect();
        {
            let ids: HashSet<u64> = windows.iter().map(|w| w.id).collect();
            self.closing.borrow_mut().retain(|id| ids.contains(id));
        }
        *self.windows.borrow_mut() = windows;
        self.forget_gone_thumbs();
        self.update_dots();
        let focus_index = self.focused_card_index();
        self.show_view(self.view_app.get(), true);
        self.recompute_search();
        if let Some(i) = focus_index {
            let last = self.cards.borrow().len().saturating_sub(1);
            // Moving focus because a card went away isn't a request to look
            // at another app.
            self.refocusing.set(true);
            if !self.focus_card(i.min(last)) {
                self.focus_grid();
            }
            self.refocusing.set(false);
        }
        // New windows only; a minimized one has nothing to capture.
        let minimized: HashSet<u64> =
            self.windows.borrow().iter().filter(|w| w.minimized).map(|w| w.id).collect();
        self.thumb_queue.borrow_mut().extend(new_ids.into_iter().filter(|id| !minimized.contains(id)));
        self.next_thumb();
    }

    // ---- keyboard focus -----------------------------------------------------

    fn focused_card_index(&self) -> Option<usize> {
        let focus = gtk::prelude::GtkWindowExt::focus(&self.ui().win)?;
        self.cards
            .borrow()
            .iter()
            .position(|(card, _)| focus == *card || focus.is_ancestor(card))
    }

    fn strip_has_focus(&self) -> bool {
        self.focused_card_index().is_some()
    }

    fn focus_card(&self, index: usize) -> bool {
        let Some(card) = self.cards.borrow().get(index).map(|(c, _)| c.clone()) else {
            return false;
        };
        if !card.grab_focus() {
            return false;
        }
        Self::scroll_to_card(card, 5);
        true
    }

    /// Scrolls the rows so the card is fully visible. Retries while a new
    /// page isn't laid out yet.
    fn scroll_to_card(card: gtk::Widget, tries: u32) {
        glib::idle_add_local_once(move || {
            let scroll = card.ancestor(gtk::ScrolledWindow::static_type());
            let rows = card.parent().and_then(|row| row.parent());
            let bounds = match (&scroll, &rows) {
                (Some(_), Some(rows)) => card.compute_bounds(rows),
                _ => None,
            };
            match bounds {
                Some(b) if b.height() > 0.0 => {
                    let scroll = scroll.unwrap().downcast::<gtk::ScrolledWindow>().unwrap();
                    let y = b.y() as f64;
                    scroll.vadjustment().clamp_page(y, y + b.height() as f64);
                }
                _ if tries > 0 => {
                    glib::timeout_add_local_once(Duration::from_millis(30), move || {
                        Self::scroll_to_card(card, tries - 1)
                    });
                }
                _ => {}
            }
        });
    }

    fn focus_grid(&self) -> bool {
        let target = self.view_app.get().unwrap_or(self.last_tile.get());
        self.grid()
            .child_at_index(target as i32)
            .is_some_and(|c| c.grab_focus())
    }

    fn grid_focus_index(&self) -> Option<usize> {
        let focus = gtk::prelude::GtkWindowExt::focus(&self.ui().win)?;
        focus.downcast_ref::<gtk::FlowBoxChild>().map(|c| c.index() as usize)
    }

    fn on_key(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        use glib::Propagation::{Proceed, Stop};
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let ui = self.ui();
        let query = ui.search.text();
        if key == gdk::Key::Escape {
            if !query.is_empty() {
                ui.search.set_text(""); // first Esc clears the search
                self.focus_grid();
            } else {
                self.dismiss();
            }
            return Stop;
        }
        let in_search = ui.search.has_focus() || ui.search.is_focus() || ui.search.focus_child().is_some();
        if in_search {
            // Enter right after the last letter: results for this text.
            if *self.hits_query.borrow() != query.as_str() && !query.trim().is_empty() {
                self.compute_hits(&query);
            }
            let n = self.hits.borrow().len();
            let sel = self.selected.get();
            match key {
                gdk::Key::Down => {
                    if n > 0 {
                        self.select_hit((sel + 1).min(n - 1));
                    }
                    return Stop;
                }
                gdk::Key::Up => {
                    if n > 0 && sel > 0 {
                        self.select_hit(sel - 1);
                    } else {
                        self.kbd_nav.set(true);
                        ui.win.set_focus_visible(true);
                        self.focus_grid();
                    }
                    return Stop;
                }
                gdk::Key::Return | gdk::Key::KP_Enter => {
                    self.activate_hit(sel);
                    return Stop;
                }
                _ => return Proceed, // typing, cursor keys in the text
            }
        }
        let digit = key.to_unicode().and_then(|c| c.to_digit(10)).or_else(|| {
            let name = key.name()?;
            name.strip_prefix("KP_")?.parse::<u32>().ok()
        });
        // Number keys open apps; once a search is typed they are text.
        if let Some(d) = digit.filter(|_| query.is_empty()) {
            let n = self.apps.borrow().len();
            if (1..=9).contains(&d) && d as usize <= n {
                let i = d as usize - 1;
                if ctrl { self.launch(i) } else { self.open_app(i) }
                return Stop;
            }
        }

        let card = self.focused_card_index();
        let tile = self.grid_focus_index();
        let nav = [
            gdk::Key::Up, gdk::Key::Down, gdk::Key::Left, gdk::Key::Right,
            gdk::Key::Tab, gdk::Key::ISO_Left_Tab,
        ];
        if nav.contains(&key) {
            if !self.kbd_nav.get() {
                if let Some(t) = tile {
                    // Nothing is highlighted on open, so the first arrow
                    // press shows where the focus is rather than moving it.
                    self.kbd_nav.set(true);
                    self.ui().win.set_focus_visible(true);
                    self.focus_tile(t);
                    return Stop;
                }
            }
            self.kbd_nav.set(true);
        }
        if let Some(c) = card {
            match key {
                gdk::Key::Left => {
                    if c > 0 {
                        self.focus_card(c - 1);
                    }
                    return Stop;
                }
                gdk::Key::Right => {
                    self.focus_card(c + 1);
                    return Stop;
                }
                // Rows stack upward: Up is the next row, Down the previous
                // one, then the folder.
                gdk::Key::Up => {
                    let cols = self.strip_cols.get().max(1);
                    let n = self.cards.borrow().len();
                    if c / cols < (n - 1) / cols {
                        self.focus_card((c + cols).min(n - 1));
                    }
                    return Stop;
                }
                gdk::Key::Down => {
                    let cols = self.strip_cols.get().max(1);
                    if c >= cols {
                        self.focus_card(c - cols);
                    } else {
                        self.focus_grid();
                    }
                    return Stop;
                }
                gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::space if query.is_empty() || key != gdk::Key::space => {
                    let entry = self.cards.borrow().get(c).cloned();
                    if let Some((widget, w)) = entry {
                        self.activate_card(&widget, w.map(|w| w.id));
                    }
                    return Stop;
                }
                // Closing a window from the keyboard only with no search
                // typed: a BackSpace meant for the text never closes one.
                gdk::Key::Delete | gdk::Key::KP_Delete | gdk::Key::BackSpace if query.is_empty() => {
                    let entry = self.cards.borrow().get(c).cloned();
                    if let Some((widget, Some(w))) = entry {
                        self.close_window(&widget, w.id);
                    }
                    return Stop;
                }
                _ => {}
            }
        } else if let Some(t) = tile {
            // Arrow keys move between the apps, up to the previews and down
            // to the search bar; at an edge they do nothing.
            let per = self.per_line.get().max(1);
            let n = self.apps.borrow().len();
            let go = |i: usize| {
                if let Some(c) = self.grid().child_at_index(i as i32) {
                    c.grab_focus();
                }
            };
            match key {
                gdk::Key::Left => {
                    if t % per > 0 {
                        go(t - 1);
                    }
                    return Stop;
                }
                gdk::Key::Right => {
                    if t % per + 1 < per && t + 1 < n {
                        go(t + 1);
                    }
                    return Stop;
                }
                gdk::Key::Up => {
                    if t >= per {
                        go(t - per);
                    } else {
                        self.focus_card(0);
                    }
                    return Stop;
                }
                gdk::Key::Down => {
                    if t + per < n {
                        go(t + per);
                    } else if t / per < (n.max(1) - 1) / per {
                        go(n - 1);
                    } else if ui.spacer.is_visible() {
                        ui.search.grab_focus();
                    }
                    return Stop;
                }
                _ => {}
            }
            if ctrl && (key == gdk::Key::Return || key == gdk::Key::KP_Enter) {
                self.launch(t);
                return Stop;
            }
        }
        Proceed
    }

    /// A click outside the panel and the strip hides the launcher.
    fn on_click(&self, x: f64, y: f64) {
        let ui = self.ui();
        let mut targets: Vec<gtk::Widget> = vec![ui.panel.clone().upcast()];
        if self.page.get() == Some(Page::Strip) {
            targets.push(ui.strip.clone().upcast());
        }
        for widget in targets {
            if let Some(p) = ui.win.compute_point(&widget, &graphene::Point::new(x as f32, y as f32)) {
                if widget.contains(p.x() as f64, p.y() as f64) {
                    return;
                }
            }
        }
        self.dismiss();
    }
}

fn main() -> glib::ExitCode {
    // Resident, toggled by the shortcut / Copilot key / running it again,
    // `--background` at login: shell-kit's pattern, shared with tab search.
    let launcher = Launcher::default();
    let l = launcher.clone();
    let t = launcher.clone();
    shell_kit::resident::run(
        APP_ID,
        move |app| {
            l.startup(app);
            // Scripting/testing hook: app.show-app(i) shows app i's windows
            // in the strip (-1: all), as hovering its tile does.
            let show_app = gio::SimpleAction::new("show-app", Some(glib::VariantTy::INT32));
            let l = l.clone();
            show_app.connect_activate(move |_, arg| {
                if let (true, Some(i)) = (l.shown.get(), arg.and_then(|v| v.get::<i32>())) {
                    let n = l.apps.borrow().len() as i32;
                    l.show_app(if (0..n).contains(&i) { Some(i as usize) } else { None });
                }
            });
            app.add_action(&show_app);
        },
        move || t.toggle(),
    )
}
