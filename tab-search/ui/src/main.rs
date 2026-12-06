//! tab-search-ui: the tab search window (Super+Shift+A).
//!
//! Its own app, separate from the AI Launcher, built the same way: resident
//! (opens instantly, hidden instead of closed), a dark glass panel, and the
//! same card size as the launcher's window previews (224×140, screenshots
//! stored at 2× for HiDPI).
//!
//! - Empty search: every open tab as a screenshot card, YouTube first
//!   (channel + duration), then the rest, most recently used first.
//! - Typing: instant full-text search (title, channel, page text) with the
//!   matching words highlighted in a snippet.
//! - Click (or Enter on a card): Chrome switches to that tab.
//! - Enter in the search box with 2+ matches: all matching tabs move into
//!   one new Chrome window, best match active (as in Tab Manager Plus).
//!   With one match, or an empty search, Enter opens the first card.
//! - Esc or clicking outside hides.
//!
//! Built on shell-kit (shared/shell-kit), the core shared with the AI
//! Launcher: resident app, glass, window raising and the look come from
//! there, so improvements there reach both.
//!
//! Data comes from tab-searchd over its socket (tab_search_proto::Client);
//! screenshots are kept in RAM only. Text from web pages is always shown as
//! plain text (never markup), cleaned of control and bidi characters.

use shell_kit::appearance::{
    TabsEnterAction, on_setting_changed, open_preferences, tabs_columns, tabs_enter_action,
    tabs_highlight_playing, tabs_show_yt_stats,
};
use shell_kit::geometry::{CARD_H, CARD_W, PANEL_RADIUS, THUMB_RADIUS, YT_CARD_H};
use shell_kit::gtk;
use shell_kit::shell::{Glass, Live, Shell};
use gtk::prelude::*;
use gtk::{gdk, gio, glib, pango};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tab_search_proto::{Client, Hit, Reply, Request, StatusInfo, display};

// The proto's screenshot geometry and the shared card size must agree.
const _: () = assert!(tab_search_proto::CARD_W as i32 == CARD_W && tab_search_proto::CARD_H as i32 == CARD_H);
const _: () = assert!(tab_search_proto::YT_CARD_H as i32 == YT_CARD_H);

const APP_ID: &str = "local.tab.search";
const DEFAULT_COLUMNS: u32 = 5;
const CARD_GAP: u32 = 8;
const FORGET_AFTER: Duration = Duration::from_secs(120);
const SEARCH_DELAY: Duration = Duration::from_millis(40);
const LIST_LIMIT: u32 = 200;
const SEARCH_LIMIT: u32 = 60;
/// `.badge` corner radius (stays visible over a live preview).
const BADGE_RADIUS: f64 = 6.0;
const CLOSE_RADIUS: f64 = 11.0;
/// ~2 s: a busy Chrome (or a new window for Gather) can take over 1 s.
const RAISE_TRIES: u32 = 25;
const RAISE_EVERY: Duration = Duration::from_millis(80);
const PLACEHOLDER: &str = "Search your open tabs: titles, channels, everything on the page";

/// Only what is specific to tab search; the rest is shell_kit::style.
const CSS: &str = r#"
.panel { padding: 16px 14px 10px; }
entry.shell-search { margin: 0 4px 6px; }
.filter-bar { margin: 0 4px 6px; }
.filter-pill {
  min-height: 24px; padding: 2px 10px; border-radius: 12px;
  font-size: 11.5px; font-weight: 600;
  color: rgba(255, 255, 255, 0.72);
  background-color: rgba(255, 255, 255, 0.06);
  border: 1px solid rgba(255, 255, 255, 0.08);
  box-shadow: none;
}
.filter-pill:hover { background-color: rgba(255, 255, 255, 0.12); color: rgba(255, 255, 255, 0.94); }
.filter-pill.active {
  background-color: rgba(255, 255, 255, 0.18);
  border-color: rgba(255, 255, 255, 0.28);
  color: rgba(255, 255, 255, 0.98);
}
.filter-pill.playing.active {
  background-color: rgba(34, 197, 94, 0.22);
  border-color: rgba(134, 239, 172, 0.45);
}
.filter-pill.dupe.active {
  background-color: rgba(245, 158, 11, 0.20);
  border-color: rgba(251, 191, 36, 0.45);
}
.pause-all-btn {
  min-height: 24px; padding: 2px 10px; border-radius: 12px;
  font-size: 11.5px; font-weight: 600;
  color: rgba(255, 255, 255, 0.80);
  background-color: rgba(255, 255, 255, 0.06);
  border: 1px solid rgba(255, 255, 255, 0.10);
  box-shadow: none;
}
.pause-all-btn:hover {
  background-color: rgba(255, 255, 255, 0.14);
  border-color: rgba(255, 255, 255, 0.22);
  color: #ffffff;
}
.pause-all-btn.playing {
  background-color: rgba(34, 197, 94, 0.18);
  border-color: rgba(134, 239, 172, 0.42);
  color: rgba(255, 255, 255, 0.96);
}
.pause-all-btn.playing:hover {
  background-color: rgba(34, 197, 94, 0.30);
  border-color: rgba(134, 239, 172, 0.68);
  color: #ffffff;
}
.status-dot {
  min-width: 6px; min-height: 6px; border-radius: 3px;
}
.status-dot.playing { background-color: rgba(134, 239, 172, 0.92); }
.status-dot.muted { background-color: rgba(148, 163, 184, 0.85); }
.status-dot.dupe { background-color: rgba(251, 191, 36, 0.92); }
.status-dot.started { background-color: rgba(248, 113, 113, 0.92); }
progressbar.scan-progress { min-height: 3px; }
progressbar.scan-progress trough {
  min-height: 3px; border-radius: 2px; border: none;
  background-color: rgba(255, 255, 255, 0.10);
}
progressbar.scan-progress progress {
  min-height: 3px; border-radius: 2px; border: none;
  background-color: rgba(96, 165, 250, 0.90);
}
.confirm-bar {
  margin: 0 4px 8px; padding: 8px 12px; border-radius: 14px;
  background-color: rgba(255, 255, 255, 0.08);
  border: 1px solid rgba(255, 255, 255, 0.14);
}
.confirm-text { color: rgba(255, 255, 255, 0.92); font-size: 12.5px; font-weight: 500; }
.confirm-btn {
  min-height: 26px; padding: 2px 10px; border-radius: 10px;
  font-size: 11.5px; font-weight: 600;
  background-color: rgba(255, 255, 255, 0.10);
  color: rgba(255, 255, 255, 0.92);
  border: 1px solid rgba(255, 255, 255, 0.12);
  box-shadow: none;
}
.confirm-btn:hover { background-color: rgba(255, 255, 255, 0.18); }
.confirm-btn.primary { background-color: rgba(96, 165, 250, 0.32); border-color: rgba(147, 197, 253, 0.45); }
.confirm-btn.primary:hover { background-color: rgba(96, 165, 250, 0.46); }
.unread-bar {
  margin: 0 4px 6px; padding: 6px 12px; border-radius: 12px;
  background-color: rgba(255, 255, 255, 0.06);
  border: 1px solid rgba(255, 255, 255, 0.11);
}
.unread-text { color: rgba(255, 255, 255, 0.86); font-size: 12px; font-weight: 500; }
.unread-btn {
  min-height: 24px; padding: 2px 10px; border-radius: 10px;
  font-size: 11.5px; font-weight: 600;
  background-color: rgba(255, 255, 255, 0.10);
  color: rgba(255, 255, 255, 0.92);
  border: 1px solid rgba(255, 255, 255, 0.12);
  box-shadow: none;
}
.unread-btn:hover { background-color: rgba(255, 255, 255, 0.18); }
.unread-btn.primary { background-color: rgba(96, 165, 250, 0.28); border-color: rgba(147, 197, 253, 0.42); }
.unread-btn.primary:hover { background-color: rgba(96, 165, 250, 0.44); }
.gather-btn {
  min-height: 22px; padding: 1px 10px; border-radius: 10px;
  font-size: 11.5px; font-weight: 600;
  background-color: rgba(255, 255, 255, 0.08);
  color: rgba(255, 255, 255, 0.88);
  border: 1px solid rgba(255, 255, 255, 0.12);
  box-shadow: none;
}
.gather-btn:hover { background-color: rgba(255, 255, 255, 0.16); color: #ffffff; }
.dedupe-btn {
  min-height: 22px; padding: 1px 10px; border-radius: 10px;
  font-size: 11.5px; font-weight: 600;
  background-color: rgba(245, 158, 11, 0.22);
  color: rgba(255, 255, 255, 0.96);
  border: 1px solid rgba(251, 191, 36, 0.42);
  box-shadow: none;
}
.dedupe-btn:hover { background-color: rgba(245, 158, 11, 0.36); border-color: rgba(251, 191, 36, 0.65); color: #ffffff; }
.yt-sort-group {
  background-color: rgba(255, 255, 255, 0.05);
  border: 1px solid rgba(255, 255, 255, 0.09);
  border-radius: 10px;
  padding: 2px;
}
.yt-sort-btn {
  min-height: 20px; padding: 1px 8px; border-radius: 8px;
  font-size: 11px; font-weight: 600;
  color: rgba(255, 255, 255, 0.60);
  background-color: transparent;
  border: none;
  box-shadow: none;
}
.yt-sort-btn:hover { color: rgba(255, 255, 255, 0.90); background-color: rgba(255, 255, 255, 0.07); }
.yt-sort-btn.active {
  background-color: rgba(255, 255, 255, 0.16);
  color: rgba(255, 255, 255, 0.98);
}
.yt-pin-btn {
  min-height: 24px; padding: 2px 10px; border-radius: 10px;
  font-size: 11px; font-weight: 600;
  color: rgba(255, 255, 255, 0.66);
  background-color: rgba(255, 255, 255, 0.05);
  border: 1px solid rgba(255, 255, 255, 0.09);
  box-shadow: none;
}
.yt-pin-btn:hover { color: rgba(255, 255, 255, 0.92); background-color: rgba(255, 255, 255, 0.09); }
.yt-pin-btn.active {
  background-color: rgba(239, 68, 68, 0.24);
  border-color: rgba(248, 113, 113, 0.45);
  color: rgba(255, 255, 255, 0.98);
}
.yt-pin-btn.playing.active {
  background-color: rgba(34, 197, 94, 0.22);
  border-color: rgba(134, 239, 172, 0.45);
  color: rgba(255, 255, 255, 0.98);
}
.section-head { padding: 10px 8px 8px; min-height: 22px; }
.card { padding: 6px 6px 4px; }
flowboxchild.card-playing {
  background-color: rgba(34, 197, 94, 0.11);
  box-shadow: inset 0 0 0 1px rgba(134, 239, 172, 0.34), 0 4px 16px rgba(34, 197, 94, 0.10);
  transition: background-color 120ms ease-out, box-shadow 120ms ease-out;
}
flowboxchild.card-playing:hover {
  background-color: rgba(34, 197, 94, 0.16);
  box-shadow: inset 0 0 0 1px rgba(134, 239, 172, 0.48), 0 6px 20px rgba(34, 197, 94, 0.16);
}
flowboxchild.card-playing:focus-visible, flowboxchild.card-playing:selected {
  background-color: rgba(34, 197, 94, 0.20);
  box-shadow: inset 0 0 0 1.5px rgba(134, 239, 172, 0.72), 0 6px 22px rgba(34, 197, 94, 0.22);
}
flowboxchild.card-playing .thumb {
  box-shadow: 0 0 0 1.5px rgba(134, 239, 172, 0.50), 0 6px 18px rgba(0, 0, 0, 0.42);
}
flowboxchild.card-playing .card-title { color: rgba(255, 255, 255, 0.96); }
.placeholder { color: rgba(255, 255, 255, 0.30); font-size: 40px; font-weight: 700; }
.placeholder-site { color: rgba(255, 255, 255, 0.35); font-size: 11.5px; }
.card-snip { color: rgba(255, 255, 255, 0.62); font-size: 11.5px; }
.audible-badge {
  min-height: 20px; margin: 6px; padding: 1px 7px; border-radius: 6px;
  background-color: rgba(10, 10, 12, 0.82);
  border: 1px solid rgba(134, 239, 172, 0.34);
  color: rgba(134, 239, 172, 0.96); font-size: 10.5px; font-weight: 600;
  box-shadow: none;
}
.audible-badge:hover {
  background-color: rgba(34, 197, 94, 0.28);
  border-color: rgba(134, 239, 172, 0.65);
  color: #ffffff;
}
.audible-badge.muted {
  border-color: rgba(148, 163, 184, 0.35);
  color: rgba(226, 232, 240, 0.86);
}
.audible-badge.muted:hover {
  background-color: rgba(148, 163, 184, 0.24);
  border-color: rgba(226, 232, 240, 0.60);
  color: #ffffff;
}
.dupe-badge {
  min-height: 20px; margin: 6px; padding: 1px 7px; border-radius: 6px;
  background-color: rgba(10, 10, 12, 0.82);
  border: 1px solid rgba(251, 191, 36, 0.35);
  color: rgba(253, 224, 71, 0.95); font-size: 10.5px; font-weight: 600;
  box-shadow: none;
}
.dupe-badge:hover {
  background-color: rgba(245, 158, 11, 0.30);
  border-color: rgba(251, 191, 36, 0.68);
  color: #ffffff;
}
.card-close {
  min-width: 22px; min-height: 22px; padding: 0; margin: 5px; border-radius: 11px;
  background-color: rgba(10, 10, 12, 0.78);
  color: rgba(255, 255, 255, 0.88);
  border: 1px solid rgba(255, 255, 255, 0.12);
  box-shadow: none; opacity: 0.0;
  transition: opacity 100ms ease-out, background-color 100ms ease-out;
}
flowboxchild:hover .card-close, flowboxchild:focus-within .card-close, .card-close:hover { opacity: 1.0; }
.card-close:hover { background-color: rgba(220, 38, 38, 0.85); color: #ffffff; }
.yt-progress-track { min-height: 3px; background-color: rgba(0, 0, 0, 0.55); }
.yt-progress-fill { min-height: 3px; background-color: #ff2e2e; }
.footer-bar {
  border-top: 1px solid rgba(255, 255, 255, 0.07);
  margin: 6px 4px 0; padding: 6px 4px 0;
}
.footer-hint { color: rgba(255, 255, 255, 0.46); font-size: 11px; }
.settings-btn {
  min-height: 22px; padding: 1px 8px; border-radius: 9px;
  font-size: 11px; font-weight: 600;
  color: rgba(255, 255, 255, 0.62);
  background-color: transparent;
  border: 1px solid transparent;
  box-shadow: none;
}
.settings-btn:hover {
  color: rgba(255, 255, 255, 0.94);
  background-color: rgba(255, 255, 255, 0.08);
  border-color: rgba(255, 255, 255, 0.12);
}
.note { padding: 28px 12px; }
"#;

type Shared = Arc<Mutex<Option<Client>>>;

/// Runs `f` with a connected client; reconnects once if the daemon restarted.
fn with_client<R>(shared: &Shared, f: impl Fn(&mut Client) -> std::io::Result<R>) -> Option<R> {
    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
    for _ in 0..2 {
        if g.is_none() {
            *g = Client::connect().ok();
        }
        let c = g.as_mut()?;
        match f(c) {
            Ok(r) => return Some(r),
            Err(_) => *g = None,
        }
    }
    None
}

enum Fetched {
    Hits(Vec<Hit>, Option<StatusInfo>),
    NotRunning,
    NoBrowser,
}

fn fetch(shared: &Shared, query: &str) -> Fetched {
    let q = query.trim().to_string();
    let hits = with_client(shared, |c| if q.is_empty() { c.list(LIST_LIMIT) } else { c.search(&q, SEARCH_LIMIT) });
    let Some(hits) = hits else { return Fetched::NotRunning };
    let status = with_client(shared, |c| c.call(&Request::Status)).and_then(|r| match r {
        Reply::Status { status } => Some(status),
        _ => None,
    });
    if hits.is_empty() && q.is_empty() && !status.as_ref().is_some_and(|s| s.browser_connected) {
        return Fetched::NoBrowser;
    }
    Fetched::Hits(hits, status)
}

fn fetch_thumbnail(shared: &Shared, key: &str) -> Option<glib::Bytes> {
    let reply = with_client(shared, |c| c.call(&Request::Thumbnail { key: key.to_string() }))?;
    let Reply::Thumbnail { image_base64: Some(b64) } = reply else { return None };
    Some(glib::Bytes::from_owned(glib::base64_decode(&b64)))
}

/// The title to show: YouTube's "(6) " unread-count prefix and " - YouTube"
/// suffix removed (Chrome's tab titles carry them; the card says YouTube).
fn card_title(h: &Hit) -> String {
    let mut t = display::clean(&h.title, 300);
    if is_youtube(h) {
        if let Some(rest) = t.strip_prefix('(') {
            if let Some((n, after)) = rest.split_once(") ") {
                if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '+') {
                    t = after.to_string();
                }
            }
        }
        if let Some(x) = t.strip_suffix(" - YouTube") {
            t = x.to_string();
        }
    }
    t
}

/// "0:00" is what YouTube shows before the video has loaded: not a length.
fn is_zero_duration(d: &str) -> bool {
    d.chars().all(|c| c == '0' || c == ':' || c.is_whitespace())
}

fn is_youtube(h: &Hit) -> bool {
    h.site == "youtube.com" || h.site.ends_with(".youtube.com")
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    YouTube,
    Audible,
    Duplicates,
}

fn duplicate_extra_count(hits: &[Hit]) -> usize {
    hits.iter().map(|h| h.duplicate_tab_ids.len()).sum()
}

fn duplicate_tab_ids_to_close(hits: &[Hit]) -> Vec<i64> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for h in hits {
        for &id in &h.duplicate_tab_ids {
            if seen.insert(id) {
                out.push(id);
            }
        }
    }
    out
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum YtSort {
    #[default]
    Default,
    Views,
    Likes,
    Popular,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct UiPrefs {
    sort: YtSort,
    started_first: bool,
    playing_first: bool,
}

fn format_prefs(p: UiPrefs) -> String {
    let sort = match p.sort {
        YtSort::Default => "default",
        YtSort::Views => "views",
        YtSort::Likes => "likes",
        YtSort::Popular => "popular",
    };
    format!(
        "sort={sort}\nstarted_first={}\nplaying_first={}\n",
        u8::from(p.started_first),
        u8::from(p.playing_first),
    )
}

fn parse_prefs(raw: &str) -> UiPrefs {
    let mut out = UiPrefs::default();
    for line in raw.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim() {
            "sort" => {
                out.sort = match v {
                    "views" => YtSort::Views,
                    "likes" => YtSort::Likes,
                    "popular" => YtSort::Popular,
                    _ => YtSort::Default,
                };
            }
            "started_first" => out.started_first = v == "1" || v == "true",
            "playing_first" => out.playing_first = v == "1" || v == "true",
            _ => {}
        }
    }
    out
}

fn prefs_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()).map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("tab-search").join("ui-prefs"))
}

fn pill_with_dot(label: &str, dot_class: &str) -> gtk::Button {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.set_valign(gtk::Align::Center);
    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("status-dot");
    dot.add_css_class(dot_class);
    dot.set_valign(gtk::Align::Center);
    dot.set_halign(gtk::Align::Center);
    row.append(&dot);
    row.append(&gtk::Label::new(Some(label)));
    let b = gtk::Button::new();
    b.set_child(Some(&row));
    b
}

fn format_compact(n: u64) -> String {
    let f = n as f64;
    let fmt = |v: f64, suffix: &str| {
        if v >= 100.0 || (v * 10.0).round() % 10.0 == 0.0 {
            format!("{:.0}{suffix}", v.round())
        } else {
            format!("{v:.1}{suffix}")
        }
    };
    if n >= 999_500_000 {
        fmt(f / 1_000_000_000.0, "B")
    } else if n >= 999_500 {
        fmt(f / 1_000_000.0, "M")
    } else if n >= 1_000 {
        fmt(f / 1_000.0, "K")
    } else {
        n.to_string()
    }
}

fn yt_combo_score(h: &Hit) -> f64 {
    let v = h.views.unwrap_or(0);
    let l = h.likes.unwrap_or(0);
    if v == 0 && l == 0 {
        return -1.0;
    }
    let vf = v as f64;
    let lf = l as f64;
    let view_term = (vf + 1.0).log10();
    let like_term = (lf + 1.0).log10();
    let ratio_bonus = if vf >= 100.0 && l > 0 {
        ((lf / vf).clamp(0.0, 0.25) * 20.0).min(2.5)
    } else {
        0.0
    };
    0.45 * view_term + 0.55 * like_term + 0.65 * ratio_bonus
}

fn parse_yt_time_secs(raw: &str) -> u64 {
    let s = raw.trim();
    if let Ok(v) = s.trim_end_matches('s').parse::<u64>() {
        return v;
    }
    let mut total = 0u64;
    let mut num = 0u64;
    let mut has_digits = false;
    for ch in s.chars() {
        if let Some(d) = ch.to_digit(10) {
            num = num.saturating_mul(10).saturating_add(d as u64);
            has_digits = true;
        } else if has_digits {
            let mult = match ch {
                'h' | 'H' => 3600,
                'm' | 'M' => 60,
                's' | 'S' => 1,
                _ => return 0,
            };
            total = total.saturating_add(num.saturating_mul(mult));
            num = 0;
            has_digits = false;
        } else {
            return 0;
        }
    }
    total.saturating_add(num)
}

fn url_has_nonzero_t(url: &str) -> bool {
    let Some((_, rest)) = url.split_once(['?', '#']) else {
        return false;
    };
    for part in rest.split(['&', '#']) {
        let Some((k, v)) = part.split_once('=') else { continue };
        if (k == "t" || k == "time_continue") && parse_yt_time_secs(v) > 0 {
            return true;
        }
    }
    false
}

fn is_started_video(h: &Hit) -> bool {
    h.audible || h.progress.is_some_and(|p| p > 0.01) || url_has_nonzero_t(&h.url)
}

fn sort_youtube(hits: &mut [Hit], mode: YtSort, started_first: bool, playing_first: bool) {
    match mode {
        YtSort::Default => {}
        YtSort::Views => hits.sort_by(|a, b| {
            let ka = (a.views.is_some(), a.views.unwrap_or(0), a.likes.unwrap_or(0));
            let kb = (b.views.is_some(), b.views.unwrap_or(0), b.likes.unwrap_or(0));
            kb.cmp(&ka)
        }),
        YtSort::Likes => hits.sort_by(|a, b| {
            let ka = (a.likes.is_some(), a.likes.unwrap_or(0), a.views.unwrap_or(0));
            let kb = (b.likes.is_some(), b.likes.unwrap_or(0), b.views.unwrap_or(0));
            kb.cmp(&ka)
        }),
        YtSort::Popular => hits.sort_by(|a, b| yt_combo_score(b).total_cmp(&yt_combo_score(a))),
    }
    if started_first {
        hits.sort_by_key(|h| !is_started_video(h));
    }
    if playing_first {
        hits.sort_by_key(|h| !h.audible);
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PendingEnter {
    #[default]
    None,
    Enter,
    CtrlEnter,
}

#[derive(Default)]
struct Ui {
    win: gtk::ApplicationWindow,
    panel: gtk::Box,
    entry: gtk::SearchEntry,
    filter_bar: gtk::Box,
    unread_bar: gtk::Box,
    unread_label: gtk::Label,
    unread_btn: gtk::Button,
    unread_progress: gtk::ProgressBar,
    confirm_bar: gtk::Box,
    confirm_label: gtk::Label,
    content: gtk::Box,
    scroller: gtk::ScrolledWindow,
    footer: gtk::Label,
}

#[derive(Default)]
struct State {
    ui: RefCell<Option<Ui>>,
    client: Shared,
    /// Separate connection for screenshots, so searches never queue behind them.
    thumb_client: Shared,
    /// Screenshots, RAM only (never written anywhere): key → (revision, texture).
    thumbs: RefCell<HashMap<String, (u64, gdk::Texture)>>,
    pictures: RefCell<HashMap<String, gtk::Picture>>,
    /// Widgets drawn over thumbnails (badges, close button, progress), kept visible over live previews.
    holes: RefCell<HashMap<String, Vec<(gtk::Widget, f64)>>>,
    /// Full fetched hits before quick-filter pills.
    all_hits: RefCell<Vec<Hit>>,
    /// Hits currently shown in display order.
    hits: RefCell<Vec<Hit>>,
    /// The query `all_hits` answer (Enter waits for the current one).
    hits_query: RefCell<String>,
    pending_enter: Cell<PendingEnter>,
    filter: Cell<Filter>,
    yt_sort: Cell<YtSort>,
    yt_started_first: Cell<bool>,
    yt_playing_first: Cell<bool>,
    confirm_gather: Cell<bool>,
    columns: Cell<u32>,
    first: RefCell<Option<gtk::FlowBoxChild>>,
    /// The sections' grids, top to bottom (arrow keys move between them).
    grids: RefCell<Vec<gtk::FlowBox>>,
    generation: Cell<u64>,
    shown: Cell<bool>,
    was_active: Cell<bool>,
    scan_active: Cell<bool>,
    last_indexed_pages: Cell<u32>,
    last_generation: Cell<u64>,
    #[cfg(debug_assertions)]
    snapshot_scheduled: Cell<bool>,
    search_timer: RefCell<Option<glib::SourceId>>,
    scan_poll_timer: RefCell<Option<glib::SourceId>>,
    forget_timer: RefCell<Option<glib::SourceId>>,
    shell: RefCell<Option<Shell>>,
    glass: RefCell<Option<Rc<Glass>>>,
    /// Live previews (shell-side clones) for tabs Chrome is showing.
    live: RefCell<Option<Rc<Live>>>,
    /// Chrome window id → shell window id, learned when titles matched, so
    /// a preview survives a title that changes or was shortened/redacted.
    live_windows: RefCell<HashMap<i64, u64>>,
}

#[derive(Clone, Default)]
struct App(Rc<State>);

impl std::ops::Deref for App {
    type Target = State;
    fn deref(&self) -> &State {
        &self.0
    }
}

impl App {
    fn ui<R>(&self, f: impl FnOnce(&Ui) -> R) -> R {
        f(self.ui.borrow().as_ref().expect("window built at startup"))
    }

    fn load_prefs(&self) {
        let Some(p) = prefs_path() else { return };
        if let Ok(raw) = std::fs::read_to_string(p) {
            let prefs = parse_prefs(&raw);
            self.yt_sort.set(prefs.sort);
            self.yt_started_first.set(prefs.started_first);
            self.yt_playing_first.set(prefs.playing_first);
        }
    }

    fn save_prefs(&self) {
        let Some(path) = prefs_path() else { return };
        let Some(dir) = path.parent() else { return };
        if std::fs::create_dir_all(dir).is_ok() {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            let tmp = dir.join("ui-prefs.tmp");
            let data = format_prefs(UiPrefs {
                sort: self.yt_sort.get(),
                started_first: self.yt_started_first.get(),
                playing_first: self.yt_playing_first.get(),
            });
            if std::fs::write(&tmp, data).is_ok() {
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    fn startup(&self, app: &gtk::Application) {
        self.load_prefs();
        self.columns.set(DEFAULT_COLUMNS);
        shell_kit::style::load(CSS);
        // Panel tint follows the AI Launcher's appearance settings (one stack for both apps).
        shell_kit::appearance::follow("", "");
        *self.shell.borrow_mut() = Some(Shell::new(app));
        self.build(app);
        let this = self.clone();
        on_setting_changed("tabs-enter-action", move || this.update_footer());
        let this = self.clone();
        on_setting_changed("tabs-columns", move || {
            this.sync_layout_to_monitor();
            if this.shown.get() {
                this.render_visible();
            }
        });
        let this = self.clone();
        on_setting_changed("tabs-highlight-playing", move || {
            if this.shown.get() {
                this.render_visible();
            }
        });
        let this = self.clone();
        on_setting_changed("tabs-show-yt-stats", move || {
            if this.shown.get() {
                this.render_visible();
            }
        });
    }

    fn build(&self, app: &gtk::Application) {
        let win = gtk::ApplicationWindow::builder().application(app).decorated(false).title("Tabs").build();
        win.add_css_class("shell-popup");
        win.set_hide_on_close(true);
        let (mw, mh) = shell_kit::geometry::monitor_size(&win);
        win.set_default_size(mw, mh);

        let entry = gtk::SearchEntry::builder().placeholder_text(PLACEHOLDER).search_delay(0).hexpand(true).build();
        entry.add_css_class("shell-search");
        entry.set_key_capture_widget(Some(&win));

        let filter_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        filter_bar.add_css_class("filter-bar");

        let unread_bar = gtk::Box::new(gtk::Orientation::Vertical, 5);
        unread_bar.add_css_class("unread-bar");
        unread_bar.set_visible(false);
        let unread_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let unread_label = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        unread_label.add_css_class("unread-text");
        let unread_btn = gtk::Button::with_label("Load quietly to index");
        unread_btn.set_tooltip_text(Some(
            "Loads unloaded tabs silently in the background (muted, no video/audio autoplay), indexes their text, and puts sleeping tabs back to sleep.",
        ));
        unread_btn.add_css_class("unread-btn");
        unread_btn.add_css_class("primary");
        let this = self.clone();
        unread_btn.connect_clicked(move |_| this.toggle_scan());
        unread_row.append(&unread_label);
        unread_row.append(&unread_btn);
        let unread_progress = gtk::ProgressBar::new();
        unread_progress.add_css_class("scan-progress");
        unread_progress.set_visible(false);
        unread_bar.append(&unread_row);
        unread_bar.append(&unread_progress);

        let confirm_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        confirm_bar.add_css_class("confirm-bar");
        confirm_bar.set_visible(false);
        let confirm_label = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        confirm_label.add_css_class("confirm-text");
        let confirm_go = gtk::Button::with_label("Gather (Enter)");
        confirm_go.add_css_class("confirm-btn");
        confirm_go.add_css_class("primary");
        let this = self.clone();
        confirm_go.connect_clicked(move |_| this.gather_current());
        let confirm_open = gtk::Button::with_label("Open top match");
        confirm_open.add_css_class("confirm-btn");
        let this = self.clone();
        confirm_open.connect_clicked(move |_| {
            this.hide_confirm();
            let first = this.hits.borrow().first().cloned();
            if let Some(h) = first {
                this.open(&h);
            }
        });
        let confirm_cancel = gtk::Button::with_label("Cancel (Esc)");
        confirm_cancel.add_css_class("confirm-btn");
        let this = self.clone();
        confirm_cancel.connect_clicked(move |_| {
            this.hide_confirm();
            this.ui(|u| u.entry.grab_focus());
        });
        confirm_bar.append(&confirm_label);
        confirm_bar.append(&confirm_go);
        confirm_bar.append(&confirm_open);
        confirm_bar.append(&confirm_cancel);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.set_margin_bottom(6);
        let card_w = CARD_W + 12 + CARD_GAP as i32;
        let pref_cols = tabs_columns();
        let cols = if (3..=6).contains(&pref_cols) { pref_cols } else { ((mw - 120) / card_w).clamp(3, 5) as u32 };
        self.columns.set(cols);
        let panel_w = card_w * cols as i32 + 32;
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height((mh as f64 * 0.72) as i32)
            .min_content_width(panel_w - 32)
            .child(&content)
            .build();

        let footer_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        footer_bar.add_css_class("footer-bar");
        let footer = gtk::Label::builder().xalign(0.0).hexpand(true).build();
        footer.add_css_class("footer-hint");
        let settings_row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        settings_row.append(&gtk::Image::from_icon_name("emblem-system-symbolic"));
        settings_row.append(&gtk::Label::new(Some("Settings")));
        let settings_btn = gtk::Button::new();
        settings_btn.set_child(Some(&settings_row));
        settings_btn.add_css_class("settings-btn");
        settings_btn.set_tooltip_text(Some("Customize glass look, shortcuts, columns, and privacy (Ctrl+,)"));
        settings_btn.set_focusable(false);
        let this = self.clone();
        settings_btn.connect_clicked(move |_| {
            this.hide();
            open_preferences();
        });
        footer_bar.append(&footer);
        footer_bar.append(&settings_btn);

        let panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Start)
            .margin_top((mh as f64 * 0.07) as i32)
            .width_request(panel_w)
            .build();
        panel.add_css_class("panel");
        panel.append(&entry);
        panel.append(&filter_bar);
        panel.append(&unread_bar);
        panel.append(&confirm_bar);
        panel.append(&scroller);
        panel.append(&footer_bar);
        win.set_child(Some(&panel));

        // Typing searches (debounced); Enter follows tabs-enter-action;
        // Ctrl+Enter always gathers 2+ matches; ↓ goes into the grid.
        let this = self.clone();
        entry.connect_search_changed(move |e| {
            this.hide_confirm();
            this.pending_enter.set(PendingEnter::None);
            this.schedule_search(e.text().to_string());
        });
        let this = self.clone();
        entry.connect_activate(move |e| {
            this.trigger_enter(e.text().to_string(), PendingEnter::Enter);
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = self.clone();
        keys.connect_key_pressed(move |_, key, _, state| {
            if (key == gdk::Key::Return || key == gdk::Key::KP_Enter)
                && state.contains(gdk::ModifierType::CONTROL_MASK)
            {
                let text = this.ui(|u| u.entry.text().to_string());
                this.trigger_enter(text, PendingEnter::CtrlEnter);
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Down {
                if let Some(c) = this.first.borrow().as_ref() {
                    c.grab_focus();
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        entry.add_controller(keys);

        // Esc: cancel gather prompt, clear the search, or hide; Ctrl+F / '/' jumps to search.
        let wkeys = gtk::EventControllerKey::new();
        wkeys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = self.clone();
        wkeys.connect_key_pressed(move |_, key, _, state| {
            if key == gdk::Key::Escape {
                if this.confirm_gather.get() {
                    this.hide_confirm();
                    this.ui(|u| u.entry.grab_focus());
                    return glib::Propagation::Stop;
                }
                let has_text = this.ui(|u| !u.entry.text().is_empty());
                if has_text {
                    this.ui(|u| {
                        u.entry.set_text("");
                        u.entry.grab_focus();
                    });
                } else {
                    this.hide();
                }
                return glib::Propagation::Stop;
            }
            if (key == gdk::Key::f || key == gdk::Key::F) && state.contains(gdk::ModifierType::CONTROL_MASK) {
                this.ui(|u| {
                    u.entry.grab_focus();
                    u.entry.select_region(0, -1);
                });
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::comma && state.contains(gdk::ModifierType::CONTROL_MASK) {
                this.hide();
                open_preferences();
                return glib::Propagation::Stop;
            }
            if (key == gdk::Key::p || key == gdk::Key::P) && state.contains(gdk::ModifierType::CONTROL_MASK) {
                this.pause_all_media();
                return glib::Propagation::Stop;
            }
            let no_mods = !state.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK
                    | gdk::ModifierType::META_MASK,
            );
            let entry_focused = this.ui(|u| u.entry.has_focus());
            if no_mods && !entry_focused {
                if key == gdk::Key::slash {
                    this.ui(|u| {
                        u.entry.grab_focus();
                        u.entry.select_region(0, -1);
                    });
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::BackSpace {
                    let cur = this.ui(|u| u.entry.text().to_string());
                    if !cur.is_empty() {
                        let mut next = cur;
                        next.pop();
                        this.ui(|u| {
                            u.entry.set_text(&next);
                            u.entry.grab_focus();
                            u.entry.set_position(-1);
                        });
                        return glib::Propagation::Stop;
                    }
                }
            }
            glib::Propagation::Proceed
        });
        win.add_controller(wkeys);

        // Click outside the panel hides.
        let click = gtk::GestureClick::new();
        let this = self.clone();
        click.connect_released(move |_, _, x, y| {
            let inside = this.ui(|u| {
                u.panel.compute_bounds(&u.win).is_some_and(|b| b.contains_point(&gtk::graphene::Point::new(x as f32, y as f32)))
            });
            if !inside {
                this.hide();
            }
        });
        win.add_controller(click);

        // Losing focus (another window clicked) hides, like the launcher.
        let this = self.clone();
        win.connect_is_active_notify(move |w| {
            if w.is_active() {
                this.was_active.set(true);
            } else if this.was_active.get() && this.shown.get() {
                this.hide();
            }
        });

        if let Some(shell) = self.shell.borrow().clone() {
            *self.glass.borrow_mut() = Some(Glass::new(shell.clone(), &win, vec![(panel.clone().upcast(), PANEL_RADIUS)]));
            *self.live.borrow_mut() = Some(Live::new(shell, &win, &scroller, THUMB_RADIUS));
        }
        // Pay GTK's one-time costs (surface, renderer, fonts) now, while
        // hidden, instead of on the first Super+Shift+A after login.
        WidgetExt::realize(&win);
        *self.ui.borrow_mut() = Some(Ui {
            win, panel, entry, filter_bar, unread_bar, unread_label, unread_btn, unread_progress,
            confirm_bar, confirm_label, content, scroller, footer,
        });
        self.update_footer();
    }

    fn update_footer(&self) {
        if self.ui.borrow().is_none() {
            return;
        }
        let hint = match tabs_enter_action() {
            TabsEnterAction::Open => "Enter open · Ctrl+Enter gather · M mute · Del close · Ctrl+, settings · Esc",
            TabsEnterAction::Gather => "Enter gather matches · M mute · Del close · Ctrl+, settings · Esc",
            TabsEnterAction::Ask => "Enter open / ask · Ctrl+Enter gather · M mute · Del close · Ctrl+, settings · Esc",
        };
        self.ui(|u| u.footer.set_text(hint));
    }

    fn sync_layout_to_monitor(&self) {
        let (mw, mh) = self.ui(|u| shell_kit::geometry::active_monitor_size(&u.win));
        let card_w = CARD_W + 12 + CARD_GAP as i32;
        let max_fit = ((mw - 120) / card_w).clamp(3, 6) as u32;
        let pref_cols = tabs_columns();
        let cols = if (3..=6).contains(&pref_cols) { pref_cols.min(max_fit) } else { max_fit.min(5) };
        self.columns.set(cols);
        let panel_w = card_w * cols as i32 + 32;
        self.ui(|u| {
            u.win.set_default_size(mw, mh);
            u.panel.set_width_request(panel_w);
            u.panel.set_margin_top((mh as f64 * 0.07) as i32);
            u.scroller.set_min_content_width(panel_w - 32);
            u.scroller.set_max_content_height((mh as f64 * 0.72) as i32);
        });
    }

    fn hide_confirm(&self) {
        self.confirm_gather.set(false);
        if self.ui.borrow().is_some() {
            self.ui(|u| u.confirm_bar.set_visible(false));
        }
    }

    fn show_confirm(&self, count: usize) {
        self.confirm_gather.set(true);
        self.ui(|u| {
            u.confirm_label.set_text(&format!("Move {count} matching tabs into one new Chrome window?"));
            u.confirm_bar.set_visible(true);
        });
    }

    fn trigger_enter(&self, text: String, mode: PendingEnter) {
        let stale = self.search_timer.borrow().is_some() || *self.hits_query.borrow() != text;
        if stale {
            if let Some(id) = self.search_timer.borrow_mut().take() {
                id.remove();
            }
            self.pending_enter.set(mode);
            self.run_search(text);
        } else {
            self.execute_enter(mode);
        }
    }

    fn toggle(&self) {
        if self.shown.get() { self.hide() } else { self.show() }
    }

    fn show(&self) {
        self.shown.set(true);
        #[cfg(debug_assertions)]
        self.snapshot_scheduled.set(false);
        if let Some(t) = self.forget_timer.borrow_mut().take() {
            t.remove();
        }
        self.was_active.set(false);
        self.filter.set(Filter::All);
        self.hide_confirm();
        self.sync_layout_to_monitor();
        self.update_footer();
        if let Some(g) = self.glass.borrow().as_ref() {
            g.start();
        }
        if let Some(l) = self.live.borrow().as_ref() {
            l.start();
        }
        self.ui(|u| {
            u.entry.set_text("");
            u.scroller.vadjustment().set_value(0.0);
            u.win.maximize();
            u.win.present();
            u.entry.grab_focus();
        });
        self.run_search(String::new());
        // Debug builds only: TAB_SEARCH_UI_QUERY=text types a search (with
        // TAB_SEARCH_UI_SNAPSHOT, a picture of search results).
        #[cfg(debug_assertions)]
        if let Ok(q) = std::env::var("TAB_SEARCH_UI_QUERY") {
            self.ui(|u| u.entry.set_text(&q));
        }
        #[cfg(debug_assertions)]
        if std::env::var_os("TAB_SEARCH_UI_DEBUG").is_some() {
            let this = self.clone();
            glib::timeout_add_local_once(Duration::from_millis(600), move || {
                this.ui(|u| eprintln!("debug: visible={} active={} mapped={}", u.win.is_visible(), u.win.is_active(), u.win.is_mapped()));
            });
        }
    }

    fn hide(&self) {
        self.shown.set(false);
        self.pending_enter.set(PendingEnter::None);
        self.hide_confirm();
        self.stop_scan_poll();
        self.scan_active.set(false);
        if let Some(l) = self.live.borrow().as_ref() {
            l.stop();
        }
        if let Some(g) = self.glass.borrow().as_ref() {
            g.stop();
        }
        self.ui(|u| u.win.set_visible(false));
        // Screenshots stay in this window's memory only briefly while it is
        // hidden (quick reopen), then they're dropped; tab-searchd is the
        // one registry.
        let this = self.clone();
        let id = glib::timeout_add_local_once(FORGET_AFTER, move || {
            this.forget_timer.borrow_mut().take();
            this.thumbs.borrow_mut().clear();
            this.pictures.borrow_mut().clear();
            this.all_hits.borrow_mut().clear();
            this.hits.borrow_mut().clear();
            this.hits_query.borrow_mut().clear();
            this.clear();
        });
        if let Some(old) = self.forget_timer.borrow_mut().replace(id) {
            old.remove();
        }
    }

    fn schedule_search(&self, query: String) {
        if let Some(id) = self.search_timer.borrow_mut().take() {
            id.remove();
        }
        let this = self.clone();
        let id = glib::timeout_add_local_once(SEARCH_DELAY, move || {
            this.search_timer.borrow_mut().take();
            this.run_search(query);
        });
        *self.search_timer.borrow_mut() = Some(id);
    }

    fn run_search(&self, query: String) {
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        let client = self.client.clone();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let q = query.clone();
            let Ok(fetched) = gio::spawn_blocking(move || fetch(&client, &q)).await else { return };
            if this.generation.get() != generation || !this.shown.get() {
                return; // a newer keystroke won, or the window was closed
            }
            this.render(fetched, &query);
        });
    }

    fn clear(&self) {
        self.ui(|u| {
            while let Some(c) = u.content.first_child() {
                u.content.remove(&c);
            }
        });
        self.pictures.borrow_mut().clear();
        self.holes.borrow_mut().clear();
        self.first.borrow_mut().take();
        self.grids.borrow_mut().clear();
    }

    fn note(&self, text: &str) {
        let l = gtk::Label::builder().label(text).wrap(true).justify(gtk::Justification::Center).build();
        l.add_css_class("note");
        self.ui(|u| u.content.append(&l));
    }

    fn update_filters(&self, all: &[Hit]) {
        let yt_count = all.iter().filter(|h| is_youtube(h)).count();
        let aud_count = all.iter().filter(|h| h.audible || h.muted).count();
        let any_audible = all.iter().any(|h| h.audible);
        let dup_pages = all.iter().filter(|h| !h.duplicate_tab_ids.is_empty()).count();
        let dup_extra = duplicate_extra_count(all);
        if (self.filter.get() == Filter::YouTube && yt_count == 0)
            || (self.filter.get() == Filter::Audible && aud_count == 0)
            || (self.filter.get() == Filter::Duplicates && dup_pages == 0)
        {
            self.filter.set(Filter::All);
        }
        let active = self.filter.get();
        self.ui(|u| {
            while let Some(c) = u.filter_bar.first_child() {
                u.filter_bar.remove(&c);
            }
            if all.is_empty() || (yt_count == 0 && aud_count == 0 && dup_pages == 0) {
                u.filter_bar.set_visible(false);
                return;
            }
            u.filter_bar.set_visible(true);
            let add_pill = |label: String, f: Filter, pill_cls: Option<&str>, dot: Option<&str>| {
                let b = match dot {
                    Some(cls) => pill_with_dot(&label, cls),
                    None => gtk::Button::with_label(&label),
                };
                b.add_css_class("filter-pill");
                if let Some(cls) = pill_cls {
                    b.add_css_class(cls);
                }
                if active == f {
                    b.add_css_class("active");
                }
                let this = self.clone();
                b.connect_clicked(move |_| {
                    if this.filter.get() != f {
                        this.filter.set(f);
                        this.hide_confirm();
                        this.render_visible();
                    }
                });
                u.filter_bar.append(&b);
            };
            add_pill(format!("All ({})", all.len()), Filter::All, None, None);
            if yt_count > 0 {
                add_pill(format!("YouTube ({yt_count})"), Filter::YouTube, None, None);
            }
            if aud_count > 0 {
                if any_audible {
                    add_pill(format!("Playing ({aud_count})"), Filter::Audible, Some("playing"), Some("playing"));
                } else {
                    add_pill(format!("Muted ({aud_count})"), Filter::Audible, None, Some("muted"));
                }
            }
            if dup_pages > 0 {
                add_pill(format!("Duplicates ({dup_extra})"), Filter::Duplicates, Some("dupe"), Some("dupe"));
            }
            if yt_count > 0 || aud_count > 0 {
                let spacer = gtk::Box::builder().hexpand(true).build();
                u.filter_bar.append(&spacer);
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
                row.set_valign(gtk::Align::Center);
                row.append(&gtk::Image::from_icon_name("media-playback-pause-symbolic"));
                row.append(&gtk::Label::new(Some("Pause all videos")));
                let pause_btn = gtk::Button::new();
                pause_btn.set_child(Some(&row));
                pause_btn.add_css_class("pause-all-btn");
                if any_audible {
                    pause_btn.add_css_class("playing");
                }
                pause_btn.set_tooltip_text(Some("Pause all playing videos and audio across Chrome tabs (Ctrl+P)"));
                pause_btn.set_focusable(false);
                let this = self.clone();
                pause_btn.connect_clicked(move |_| this.pause_all_media());
                u.filter_bar.append(&pause_btn);
            }
        });
    }

    fn toggle_scan(&self) {
        let cancel = self.scan_active.get();
        let client = self.client.clone();
        let this = self.clone();
        if !cancel {
            self.scan_active.set(true);
            self.ui(|u| {
                u.unread_label.set_text("Loading tabs silently in the background…");
                u.unread_btn.set_label("Stop");
                u.unread_btn.remove_css_class("primary");
                u.unread_btn.set_visible(true);
                u.unread_bar.set_visible(true);
            });
        }
        glib::spawn_future_local(async move {
            let req = if cancel { Request::CancelRead } else { Request::ReadUnread };
            let _ = gio::spawn_blocking(move || with_client(&client, |c| c.call(&req))).await;
            if this.shown.get() {
                if cancel {
                    this.scan_active.set(false);
                }
                this.stop_scan_poll();
                this.poll_status();
            }
        });
    }

    fn stop_scan_poll(&self) {
        if let Some(id) = self.scan_poll_timer.borrow_mut().take() {
            id.remove();
        }
    }

    fn schedule_watch(&self) {
        if self.scan_poll_timer.borrow().is_some() || !self.shown.get() {
            return;
        }
        let ms = if self.scan_active.get() { 300 } else { 1_000 };
        let this = self.clone();
        let id = glib::timeout_add_local_once(Duration::from_millis(ms), move || {
            this.scan_poll_timer.borrow_mut().take();
            if this.shown.get() {
                this.poll_status();
            }
        });
        *self.scan_poll_timer.borrow_mut() = Some(id);
    }

    fn poll_status(&self) {
        let client = self.client.clone();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let reply = gio::spawn_blocking(move || with_client(&client, |c| c.call(&Request::Status))).await;
            if !this.shown.get() {
                return;
            }
            let status = match reply {
                Ok(Some(Reply::Status { status })) => Some(status),
                _ => None,
            };
            let was_active = this.scan_active.get();
            let prev_indexed = this.last_indexed_pages.get();
            let prev_gen = this.last_generation.get();
            this.update_unread_bar(status.as_ref());
            if let Some(s) = status.as_ref() {
                if !this.confirm_gather.get() {
                    let q = this.ui(|u| u.entry.text().to_string());
                    let refresh = if s.scan_active {
                        !q.trim().is_empty() && s.indexed_pages != prev_indexed
                    } else {
                        was_active
                            || s.generation != prev_gen
                            || (q.trim().is_empty() && s.browser_connected && this.all_hits.borrow().is_empty() && s.open_tabs > 0)
                    };
                    if refresh {
                        this.run_search(q);
                    }
                }
            }
            this.schedule_watch();
        });
    }

    fn update_unread_bar(&self, status: Option<&StatusInfo>) {
        if let Some(s) = status {
            self.last_generation.set(s.generation);
            self.last_indexed_pages.set(s.indexed_pages);
        }
        let Some(s) = status.filter(|s| s.browser_connected && !s.paused) else {
            self.scan_active.set(false);
            self.ui(|u| {
                u.unread_progress.set_visible(false);
                u.unread_bar.set_visible(false);
            });
            return;
        };
        if !s.host_permission {
            self.scan_active.set(false);
            self.ui(|u| {
                u.unread_label.set_text(
                    "Chrome extension needs permission to read page text — click the tab-search icon in Chrome's toolbar and press Allow",
                );
                u.unread_btn.set_visible(false);
                u.unread_progress.set_visible(false);
                u.unread_bar.set_visible(true);
            });
            return;
        }
        self.scan_active.set(s.scan_active);
        if s.scan_active {
            self.ui(|u| {
                let left = if s.unread_tabs > 0 {
                    format!(" ({} left)", s.unread_tabs)
                } else {
                    String::new()
                };
                u.unread_label.set_text(&format!(
                    "Loading & indexing silently in the background: {}/{}{}",
                    s.scan_done, s.scan_total, left
                ));
                u.unread_btn.set_label("Stop");
                u.unread_btn.remove_css_class("primary");
                u.unread_btn.set_visible(true);
                if s.scan_total > 0 {
                    u.unread_progress.set_fraction((s.scan_done as f64 / s.scan_total as f64).clamp(0.03, 1.0));
                    u.unread_progress.set_visible(true);
                } else {
                    u.unread_progress.set_visible(false);
                }
                u.unread_bar.set_visible(true);
            });
        } else {
            if s.unread_tabs > 0 {
                let n = s.unread_tabs;
                let (verb, pron) = if n == 1 { ("tab isn't", "it") } else { ("tabs aren't", "them") };
                self.ui(|u| {
                    u.unread_label.set_text(&format!(
                        "{n} {verb} loaded yet — load silently in the background (no audio/video) to search inside {pron}"
                    ));
                    u.unread_btn.set_label("Load quietly to index");
                    u.unread_btn.add_css_class("primary");
                    u.unread_btn.set_visible(true);
                    u.unread_progress.set_visible(false);
                    u.unread_bar.set_visible(true);
                });
            } else {
                self.ui(|u| {
                    u.unread_progress.set_visible(false);
                    u.unread_bar.set_visible(false);
                });
            }
        }
    }

    fn render(&self, fetched: Fetched, query: &str) {
        let same_query = *self.hits_query.borrow() == query;
        let prev_scroll = self.ui(|u| u.scroller.vadjustment().value());
        self.clear();
        let pending = self.pending_enter.replace(PendingEnter::None);
        *self.hits_query.borrow_mut() = query.to_string();
        let (hits, status) = match fetched {
            Fetched::NotRunning => {
                self.all_hits.borrow_mut().clear();
                self.hits.borrow_mut().clear();
                self.update_filters(&[]);
                self.update_unread_bar(None);
                self.note("tab-searchd isn't running.\nStart it with:  systemctl --user start tab-searchd");
                self.schedule_watch();
                return;
            }
            Fetched::NoBrowser => {
                self.all_hits.borrow_mut().clear();
                self.hits.borrow_mut().clear();
                self.update_filters(&[]);
                self.update_unread_bar(None);
                self.note("Chrome isn't connected.\nOpen Chrome (with the tab-search extension loaded) and try again.");
                self.schedule_watch();
                return;
            }
            Fetched::Hits(h, s) => (h, s),
        };
        self.update_unread_bar(status.as_ref());
        self.schedule_watch();
        if query.trim().is_empty() {
            // The full list is every open tab: drop screenshots of tabs that
            // closed since, and screenshots replaced by the daemon.
            let open: std::collections::HashSet<&str> = hits.iter().map(|h| h.key.as_str()).collect();
            let current: HashMap<&str, u64> = hits.iter().filter(|h| h.has_thumbnail).map(|h| (h.key.as_str(), h.thumb_rev)).collect();
            self.thumbs.borrow_mut().retain(|k, (rev, _)| open.contains(k.as_str()) && current.get(k.as_str()) == Some(rev));
        }
        *self.all_hits.borrow_mut() = hits;
        self.render_visible();
        if same_query && prev_scroll > 0.0 {
            let this = self.clone();
            glib::idle_add_local_once(move || {
                if this.shown.get() {
                    this.ui(|u| u.scroller.vadjustment().set_value(prev_scroll));
                }
            });
        }
        if pending != PendingEnter::None {
            self.execute_enter(pending);
        }
        #[cfg(debug_assertions)]
        self.debug_snapshot();
    }

    fn render_visible(&self) {
        self.clear();
        let all = self.all_hits.borrow().clone();
        self.update_filters(&all);
        let active = self.filter.get();
        let mut filtered: Vec<Hit> = all
            .into_iter()
            .filter(|h| match active {
                Filter::All => true,
                Filter::YouTube => is_youtube(h),
                Filter::Audible => h.audible || h.muted,
                Filter::Duplicates => !h.duplicate_tab_ids.is_empty(),
            })
            .collect();
        let searching = !self.hits_query.borrow().trim().is_empty();
        let sort_mode = self.yt_sort.get();
        let started_first = self.yt_started_first.get();
        let playing_first = self.yt_playing_first.get();
        let ordered: Vec<Hit> = if searching {
            let yt_hits = filtered.iter().filter(|h| is_youtube(h)).count();
            if yt_hits >= 2 && (sort_mode != YtSort::Default || started_first || playing_first) {
                let (mut yt, other): (Vec<Hit>, Vec<Hit>) = filtered.into_iter().partition(is_youtube);
                sort_youtube(&mut yt, sort_mode, started_first, playing_first);
                filtered = yt.into_iter().chain(other).collect();
            }
            if filtered.is_empty() {
                self.note("No open tab matches.");
            } else {
                let n = filtered.len();
                let title = format!("{n} match{}", if n == 1 { "" } else { "es" });
                self.section_with_hint(&title, None, &filtered, true, n > 1, yt_hits >= 2, active == Filter::Duplicates);
            }
            filtered
        } else if filtered.is_empty() {
            self.note("No open tabs.");
            filtered
        } else if active == Filter::Duplicates {
            let extra = duplicate_extra_count(&filtered);
            let note = format!(
                "{} page{} · {extra} extra",
                filtered.len(),
                if filtered.len() == 1 { "" } else { "s" }
            );
            self.section_with_hint("Duplicate tabs", Some(&note), &filtered, false, false, false, true);
            filtered
        } else {
            let (mut yt, rest): (Vec<Hit>, Vec<Hit>) = filtered.into_iter().partition(is_youtube);
            if yt.len() >= 2 && (sort_mode != YtSort::Default || started_first || playing_first) {
                sort_youtube(&mut yt, sort_mode, started_first, playing_first);
            }
            if !yt.is_empty() {
                let note = yt.len().to_string();
                self.section_with_hint("YouTube", Some(&note), &yt, false, false, yt.len() >= 2, false);
            }
            if !rest.is_empty() {
                self.section(if yt.is_empty() { "Open tabs" } else { "Other tabs" }, Some(rest.len()), &rest, false);
            }
            yt.into_iter().chain(rest).collect()
        };
        self.update_live(&ordered);
        *self.hits.borrow_mut() = ordered;
        self.load_thumbnails();
    }

    /// Debug builds only: TAB_SEARCH_UI_SNAPSHOT=/path.png renders the panel
    /// to a PNG 1.5 s after results arrive (visual checks without a screen
    /// grab). Release builds don't contain this.
    #[cfg(debug_assertions)]
    fn debug_snapshot(&self) {
        if self.snapshot_scheduled.replace(true) {
            return;
        }
        let Ok(path) = std::env::var("TAB_SEARCH_UI_SNAPSHOT") else { return };
        let this = self.clone();
        glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            this.ui(|u| {
                let (w, h) = (u.panel.width() as f64, u.panel.height() as f64);
                let paintable = gtk::WidgetPaintable::new(Some(&u.panel));
                let snap = gtk::Snapshot::new();
                paintable.snapshot(&snap, w, h);
                match (snap.to_node(), u.panel.native().and_then(|n| n.renderer())) {
                    (Some(node), Some(r)) => {
                        if let Err(e) = r.render_texture(&node, None).save_to_png(&path) {
                            eprintln!("debug: snapshot failed: {e}");
                        }
                    }
                    (node, r) => eprintln!("debug: no snapshot (node {}, renderer {}, {w}x{h})", node.is_some(), r.is_some()),
                }
            });
        });
    }

    fn section(&self, title: &str, count: Option<usize>, hits: &[Hit], with_snippet: bool) {
        let n = count.map(|n| n.to_string());
        self.section_with_hint(title, n.as_deref(), hits, with_snippet, false, false, false)
    }

    /// A section whose header has a muted note after the title (plus optional
    /// YouTube sort segmented control, Gather button, and Close duplicates button on the right).
    #[allow(clippy::too_many_arguments)]
    fn section_with_hint(
        &self,
        title: &str,
        note: Option<&str>,
        hits: &[Hit],
        with_snippet: bool,
        show_gather: bool,
        show_sort: bool,
        show_dedupe: bool,
    ) {
        let cols = self.columns.get().max(1);
        let dedupe_ids = if show_dedupe { duplicate_tab_ids_to_close(hits) } else { Vec::new() };
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        head.add_css_class("section-head");
        let t = gtk::Label::new(Some(title));
        t.add_css_class("section-title");
        head.append(&t);
        if let Some(note) = note {
            let c = gtk::Label::new(Some(note));
            c.add_css_class("section-count");
            head.append(&c);
        }
        if show_sort || show_gather || !dedupe_ids.is_empty() {
            let spacer = gtk::Box::builder().hexpand(true).build();
            head.append(&spacer);
        }
        if show_sort {
            if hits.iter().any(|h| is_youtube(h) && h.audible) || self.yt_playing_first.get() {
                let play_pin = pill_with_dot("Playing first", "playing");
                play_pin.add_css_class("yt-pin-btn");
                play_pin.add_css_class("playing");
                if self.yt_playing_first.get() {
                    play_pin.add_css_class("active");
                }
                play_pin.set_tooltip_text(Some("Keep currently playing videos at the very front while keeping your sort order within each group"));
                let this = self.clone();
                play_pin.connect_clicked(move |_| {
                    this.yt_playing_first.set(!this.yt_playing_first.get());
                    this.save_prefs();
                    this.render_visible();
                });
                head.append(&play_pin);
            }
            if hits.iter().any(|h| is_youtube(h) && is_started_video(h)) || self.yt_started_first.get() {
                let pin = pill_with_dot("Started first", "started");
                pin.add_css_class("yt-pin-btn");
                if self.yt_started_first.get() {
                    pin.add_css_class("active");
                }
                pin.set_tooltip_text(Some("Keep videos you've started watching at the top while keeping the chosen sort within each group"));
                let this = self.clone();
                pin.connect_clicked(move |_| {
                    this.yt_started_first.set(!this.yt_started_first.get());
                    this.save_prefs();
                    this.render_visible();
                });
                head.append(&pin);
            }
            let group = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            group.add_css_class("yt-sort-group");
            let active = self.yt_sort.get();
            for (mode, label, tip) in [
                (YtSort::Default, "Default", "Recent tab order"),
                (YtSort::Views, "Views", "Most viewed videos first"),
                (YtSort::Likes, "Likes", "Most liked videos first"),
                (YtSort::Popular, "Popular", "Combined score from views, likes, and like ratio"),
            ] {
                let b = gtk::Button::with_label(label);
                b.add_css_class("yt-sort-btn");
                b.set_tooltip_text(Some(tip));
                if active == mode {
                    b.add_css_class("active");
                }
                let this = self.clone();
                b.connect_clicked(move |_| {
                    if this.yt_sort.get() != mode {
                        this.yt_sort.set(mode);
                        this.save_prefs();
                        this.render_visible();
                    }
                });
                group.append(&b);
            }
            head.append(&group);
        }
        if !dedupe_ids.is_empty() {
            let n = dedupe_ids.len();
            let dedupe_btn = gtk::Button::with_label(&format!("Close {n} duplicate{}", if n == 1 { "" } else { "s" }));
            dedupe_btn.add_css_class("dedupe-btn");
            dedupe_btn.set_tooltip_text(Some("Keep the active or most recent copy of each page and close older duplicate tabs"));
            let this = self.clone();
            let ids = dedupe_ids;
            dedupe_btn.connect_clicked(move |_| this.close_duplicates(ids.clone()));
            head.append(&dedupe_btn);
        }
        if show_gather {
            let gather_btn = gtk::Button::with_label(&format!("Gather {} tabs", hits.len()));
            gather_btn.add_css_class("gather-btn");
            gather_btn.set_tooltip_text(Some("Move all matching tabs into one new Chrome window (Ctrl+Enter)"));
            let this = self.clone();
            gather_btn.connect_clicked(move |_| this.gather_current());
            head.append(&gather_btn);
        }
        let grid = gtk::FlowBox::builder()
            .homogeneous(true)
            .max_children_per_line(cols)
            .min_children_per_line(cols)
            .selection_mode(gtk::SelectionMode::None)
            .activate_on_single_click(true)
            .column_spacing(CARD_GAP)
            .row_spacing(CARD_GAP)
            .valign(gtk::Align::Start)
            .build();
        let hl_playing = tabs_highlight_playing();
        for h in hits {
            let child = gtk::FlowBoxChild::new();
            if h.audible && hl_playing {
                child.add_css_class("card-playing");
            }
            child.set_child(Some(&self.card(h, with_snippet)));
            grid.append(&child);
        }
        let owned: Vec<Hit> = hits.to_vec();
        let this = self.clone();
        grid.connect_child_activated(move |_, child| {
            if let Some(h) = owned.get(child.index() as usize) {
                this.open(h);
            }
        });
        let owned_keys: Vec<Hit> = hits.to_vec();
        let this = self.clone();
        let gkeys = gtk::EventControllerKey::new();
        let grid_weak = grid.downgrade();
        gkeys.connect_key_pressed(move |_, key, _, state| {
            let close_key = key == gdk::Key::Delete
                || ((key == gdk::Key::w || key == gdk::Key::W) && state.contains(gdk::ModifierType::CONTROL_MASK));
            let no_mods = !state.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK
                    | gdk::ModifierType::META_MASK,
            );
            let mute_key = no_mods && (key == gdk::Key::m || key == gdk::Key::M);
            if close_key || mute_key {
                if let Some(g) = grid_weak.upgrade() {
                    if let Some(child) = g.focus_child().and_then(|c| c.downcast::<gtk::FlowBoxChild>().ok()) {
                        if let Some(h) = owned_keys.get(child.index() as usize) {
                            if close_key {
                                this.close_tab(h.tab_id);
                            } else {
                                this.toggle_mute(h.tab_id, !h.muted);
                            }
                            return glib::Propagation::Stop;
                        }
                    }
                }
            }
            glib::Propagation::Proceed
        });
        grid.add_controller(gkeys);
        if self.first.borrow().is_none() {
            *self.first.borrow_mut() = grid.child_at_index(0);
        }
        // ↑ past the top row: back to the search box (or the section above);
        // ↓ past the bottom row: into the next section, same column.
        let this = self.clone();
        grid.connect_keynav_failed(move |g, dir| {
            let grids = this.grids.borrow().clone();
            let Some(i) = grids.iter().position(|x| x == g) else { return glib::Propagation::Proceed };
            let c = cols as i32;
            let col = g.focus_child().and_then(|ch| ch.downcast::<gtk::FlowBoxChild>().ok()).map_or(0, |ch| ch.index() % c);
            let target = match dir {
                gtk::DirectionType::Up if i == 0 => {
                    this.ui(|u| u.entry.grab_focus());
                    return glib::Propagation::Stop;
                }
                gtk::DirectionType::Up => grids.get(i - 1).map(|p| {
                    let n = count_children(p);
                    let last_row = (n - 1) / c * c;
                    (p.clone(), (last_row + col).min(n - 1))
                }),
                gtk::DirectionType::Down => grids.get(i + 1).map(|nx| (nx.clone(), col.min(count_children(nx) - 1))),
                _ => None,
            };
            match target.and_then(|(g, idx)| g.child_at_index(idx)) {
                Some(ch) => {
                    ch.grab_focus();
                    glib::Propagation::Stop
                }
                None => glib::Propagation::Proceed,
            }
        });
        self.grids.borrow_mut().push(grid.clone());
        self.ui(|u| {
            u.content.append(&head);
            u.content.append(&grid);
        });
    }

    fn card(&self, h: &Hit, with_snippet: bool) -> gtk::Box {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 5);
        card.add_css_class("card");
        let card_h = if is_youtube(h) { YT_CARD_H } else { CARD_H };

        let thumb = gtk::Overlay::new();
        thumb.add_css_class("thumb");
        thumb.set_overflow(gtk::Overflow::Hidden);
        thumb.set_size_request(CARD_W, card_h);
        // Placeholder until (or unless) there is a screenshot.
        let ph = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .valign(gtk::Align::Center)
            .halign(gtk::Align::Center)
            .spacing(2)
            .build();
        let letter: String = h.site.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "•".into());
        let pl = gtk::Label::new(Some(&letter));
        pl.add_css_class("placeholder");
        let ps = gtk::Label::new(Some(&display::clean(&h.site, 40)));
        ps.add_css_class("placeholder-site");
        ph.append(&pl);
        ph.append(&ps);
        thumb.set_child(Some(&ph));
        let pic = gtk::Picture::builder().content_fit(gtk::ContentFit::Cover).can_shrink(true).build();
        pic.set_size_request(CARD_W, card_h);
        // Only what the daemon still has, at the same revision: a deleted
        // screenshot is never shown from this window's memory.
        if let Some((rev, t)) = self.thumbs.borrow().get(&h.key) {
            if h.has_thumbnail && *rev == h.thumb_rev {
                pic.set_paintable(Some(t));
            }
        }
        thumb.add_overlay(&pic);

        let mut card_holes: Vec<(gtk::Widget, f64)> = Vec::new();
        let tab_id = h.tab_id;
        if h.audible || h.muted {
            let muted = h.muted;
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            row.set_valign(gtk::Align::Center);
            row.append(&gtk::Image::from_icon_name(if muted { "audio-volume-muted-symbolic" } else { "audio-volume-high-symbolic" }));
            row.append(&gtk::Label::new(Some(if muted { "Muted" } else { "Playing" })));
            let aud = gtk::Button::new();
            aud.set_child(Some(&row));
            aud.set_halign(gtk::Align::Start);
            aud.set_valign(gtk::Align::Start);
            aud.add_css_class("audible-badge");
            if muted {
                aud.add_css_class("muted");
            }
            aud.set_tooltip_text(Some(if muted { "Unmute tab (M)" } else { "Mute tab (M)" }));
            aud.set_focusable(false);
            let this = self.clone();
            aud.connect_clicked(move |_| this.toggle_mute(tab_id, !muted));
            thumb.add_overlay(&aud);
            card_holes.push((aud.upcast::<gtk::Widget>(), BADGE_RADIUS));
        }
        if !h.duplicate_tab_ids.is_empty() {
            let n = h.duplicate_tab_ids.len();
            let dup = gtk::Button::with_label(&format!("×{}", 1 + n));
            dup.add_css_class("dupe-badge");
            dup.set_halign(gtk::Align::Start);
            dup.set_valign(gtk::Align::End);
            if h.progress.is_some_and(|p| p > 0.01) {
                dup.set_margin_bottom(8);
            }
            dup.set_tooltip_text(Some(&format!(
                "{} copies open — click to close {} duplicate{}",
                1 + n,
                n,
                if n == 1 { "" } else { "s" }
            )));
            dup.set_focusable(false);
            let ids = h.duplicate_tab_ids.clone();
            let this = self.clone();
            dup.connect_clicked(move |_| this.close_duplicates(ids.clone()));
            thumb.add_overlay(&dup);
            card_holes.push((dup.upcast::<gtk::Widget>(), BADGE_RADIUS));
        }
        if let Some(d) = h.duration.as_ref().filter(|d| !is_zero_duration(d)) {
            let b = gtk::Label::builder().label(display::clean(d, 12)).halign(gtk::Align::End).valign(gtk::Align::End).build();
            b.add_css_class("badge");
            if h.progress.is_some_and(|p| p > 0.01) {
                b.set_margin_bottom(8);
            }
            thumb.add_overlay(&b);
            card_holes.push((b.upcast::<gtk::Widget>(), BADGE_RADIUS));
        }
        if let Some(p) = h.progress.filter(|&p| p > 0.01) {
            let track = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .halign(gtk::Align::Fill)
                .valign(gtk::Align::End)
                .build();
            track.add_css_class("yt-progress-track");
            track.set_size_request(CARD_W, 3);
            let fill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            fill.add_css_class("yt-progress-fill");
            let fill_w = ((p.clamp(0.0, 1.0) * CARD_W as f32).round() as i32).max(4);
            fill.set_size_request(fill_w, 3);
            track.append(&fill);
            thumb.add_overlay(&track);
            card_holes.push((track.upcast::<gtk::Widget>(), 0.0));
        }
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("card-close");
        close.set_halign(gtk::Align::End);
        close.set_valign(gtk::Align::Start);
        close.set_tooltip_text(Some("Close tab (Del / middle-click)"));
        close.set_focusable(false);
        let this = self.clone();
        close.connect_clicked(move |_| this.close_tab(tab_id));
        thumb.add_overlay(&close);
        card_holes.push((close.upcast::<gtk::Widget>(), CLOSE_RADIUS));

        self.holes.borrow_mut().insert(h.key.clone(), card_holes);
        card.append(&thumb);
        self.pictures.borrow_mut().insert(h.key.clone(), pic);

        let mid = gtk::GestureClick::builder().button(2).build();
        let this = self.clone();
        mid.connect_released(move |g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            this.close_tab(tab_id);
        });
        card.add_controller(mid);

        let title = gtk::Label::builder()
            .label(card_title(h))
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .lines(2)
            .ellipsize(pango::EllipsizeMode::End)
            .max_width_chars(28)
            .width_chars(28)
            .build();
        title.add_css_class("card-title");
        card.append(&title);

        let mut meta = Vec::new();
        if let Some(c) = &h.channel {
            meta.push(display::clean(c, 60));
        }
        if h.channel.is_none() || !is_youtube(h) {
            meta.push(display::clean(&h.site, 60));
        }
        if is_youtube(h) && tabs_show_yt_stats() {
            let views_s = h.views.filter(|&v| v > 0).map(|v| format!("{} views", format_compact(v)));
            let likes_s = h.likes.filter(|&l| l > 0).map(|l| format!("{} likes", format_compact(l)));
            match self.yt_sort.get() {
                YtSort::Likes => {
                    if let Some(s) = likes_s { meta.push(s); }
                    if let Some(s) = views_s { meta.push(s); }
                }
                _ => {
                    if let Some(s) = views_s { meta.push(s); }
                    if let Some(s) = likes_s { meta.push(s); }
                }
            }
        }
        if !h.has_text {
            meta.push((if h.discarded { "not loaded yet" } else { "title only" }).into());
        }
        let m = gtk::Label::builder().label(meta.join(" · ")).xalign(0.0).ellipsize(pango::EllipsizeMode::End).max_width_chars(36).build();
        m.add_css_class("card-meta");
        card.append(&m);

        if with_snippet && !h.snippet.is_empty() {
            card.append(&snippet_label(h));
        }
        card.set_tooltip_text(Some(&display::clean(&h.url, 300)));
        card
    }

    /// Screenshots arrive sequentially in display order on one bounded worker.
    fn load_thumbnails(&self) {
        let keys: Vec<(String, u64)> = {
            let thumbs = self.thumbs.borrow();
            self.hits
                .borrow()
                .iter()
                .filter(|h| h.has_thumbnail && thumbs.get(&h.key).is_none_or(|(rev, _)| *rev != h.thumb_rev))
                .map(|h| (h.key.clone(), h.thumb_rev))
                .collect()
        };
        if keys.is_empty() {
            return;
        }
        let generation = self.generation.get();
        let client = self.thumb_client.clone();
        let this = self.clone();
        glib::spawn_future_local(async move {
            for (key, rev) in keys {
                if this.generation.get() != generation || !this.shown.get() {
                    break;
                }
                let c = client.clone();
                let k = key.clone();
                let Ok(Some(bytes)) = gio::spawn_blocking(move || fetch_thumbnail(&c, &k)).await else { continue };
                let Ok(tex) = gdk::Texture::from_bytes(&bytes) else { continue };
                this.thumbs.borrow_mut().insert(key.clone(), (rev, tex.clone()));
                if this.generation.get() == generation && this.shown.get() {
                    if let Some(p) = this.pictures.borrow().get(&key) {
                        p.set_paintable(Some(&tex));
                    }
                }
            }
        });
    }

    /// Like GNOME's window previews: a tab Chrome is showing (the active tab
    /// of its window) is shown live, so a playing video moves. The shell
    /// draws a clone of that Chrome window over the card, cropped below the
    /// toolbar; nothing is captured. Other tabs keep their screenshot.
    fn update_live(&self, hits: &[Hit]) {
        let Some(live) = self.live.borrow().clone() else { return };
        let wanted: Vec<(String, i64, String, f64)> = hits
            .iter()
            .filter(|h| h.active && !h.discarded)
            .map(|h| {
                let t = if h.tab_title.is_empty() { &h.title } else { &h.tab_title };
                (h.key.clone(), h.window_id, page_part(&display::clean(t, 500)), h.content_top)
            })
            .collect();
        // Cards were just rebuilt: put the previews on the new cards right
        // away from what we already know, so they don't blink out while
        // the shell is asked for the window list.
        let targets = self.live_targets(&wanted);
        live.set_with_holes(targets);
        let Some(shell) = self.shell.borrow().clone() else { return };
        if wanted.is_empty() {
            return;
        }
        let chrome_windows = self.all_hits.borrow().iter().map(|h| h.window_id).collect::<std::collections::HashSet<_>>().len();
        let this = self.clone();
        let generation = self.generation.get();
        shell.list(move |wins| {
            if this.generation.get() != generation || !this.shown.get() {
                return;
            }
            let chrome: Vec<(u64, String)> =
                wins.iter().filter(|w| !w.minimized && is_chrome(w)).map(|w| (w.id, page_part(&w.title))).collect();
            let want: Vec<(i64, String)> = wanted.iter().map(|(_, w, t, _)| (*w, t.clone())).collect();
            let found = match_windows(&want, &chrome, &this.live_windows.borrow(), chrome_windows);
            *this.live_windows.borrow_mut() = found;
            let targets = this.live_targets(&wanted);
            #[cfg(debug_assertions)]
            if std::env::var_os("TAB_SEARCH_UI_DEBUG").is_some() {
                eprintln!("debug: live {} of {} visible tabs ({} chrome windows)", targets.len(), wanted.len(), chrome.len());
            }
            live.set_with_holes(targets);
        });
    }

    /// Live targets for the cards of these tabs whose Chrome window is known.
    fn live_targets(&self, wanted: &[(String, i64, String, f64)]) -> Vec<(gtk::Widget, u64, f64, Vec<(gtk::Widget, f64)>)> {
        let pictures = self.pictures.borrow();
        let holes_map = self.holes.borrow();
        let map = self.live_windows.borrow();
        wanted
            .iter()
            .filter_map(|(key, win, _, crop)| {
                let id = *map.get(win)?;
                let holes = holes_map.get(key).cloned().unwrap_or_default();
                Some((pictures.get(key)?.clone().upcast::<gtk::Widget>(), id, *crop, holes))
            })
            .collect()
    }

    fn execute_enter(&self, mode: PendingEnter) {
        let searching = !self.hits_query.borrow().trim().is_empty();
        let hits = self.hits.borrow().clone();
        let Some(first) = hits.first() else { return };
        if self.confirm_gather.get() && mode == PendingEnter::Enter {
            self.gather_current();
            return;
        }
        if !searching || hits.len() == 1 {
            self.open(first);
            return;
        }
        if mode == PendingEnter::CtrlEnter {
            self.gather(first, hits.iter().map(|h| h.tab_id).collect());
            return;
        }
        match tabs_enter_action() {
            TabsEnterAction::Open => self.open(first),
            TabsEnterAction::Gather => self.gather(first, hits.iter().map(|h| h.tab_id).collect()),
            TabsEnterAction::Ask => self.show_confirm(hits.len()),
        }
    }

    fn gather_current(&self) {
        self.hide_confirm();
        let hits = self.hits.borrow().clone();
        if let Some(first) = hits.first() {
            self.gather(first, hits.iter().map(|h| h.tab_id).collect());
        }
    }

    fn gather(&self, first: &Hit, tab_ids: Vec<i64>) {
        let tab_title = if first.tab_title.is_empty() { first.title.clone() } else { first.tab_title.clone() };
        self.switch_and_raise(first.tab_id, tab_title, Request::Gather { tab_ids });
    }

    fn open(&self, h: &Hit) {
        let tab_title = if h.tab_title.is_empty() { h.title.clone() } else { h.tab_title.clone() };
        self.switch_and_raise(h.tab_id, tab_title, Request::Activate { tab_id: h.tab_id });
    }

    fn capture_focus_pos(&self) -> Option<(usize, i32)> {
        self.grids.borrow().iter().enumerate().find_map(|(gi, g)| {
            g.focus_child()
                .and_then(|c| c.downcast::<gtk::FlowBoxChild>().ok())
                .map(|c| (gi, c.index()))
        })
    }

    fn restore_focus_and_scroll(&self, focus_pos: Option<(usize, i32)>, prev_scroll: f64) {
        let this = self.clone();
        glib::idle_add_local_once(move || {
            if !this.shown.get() {
                return;
            }
            if prev_scroll > 0.0 {
                this.ui(|u| u.scroller.vadjustment().set_value(prev_scroll));
            }
            if let Some((gi, ci)) = focus_pos {
                let grids = this.grids.borrow();
                let target = grids
                    .get(gi)
                    .or_else(|| grids.last())
                    .and_then(|g| {
                        let n = count_children(g);
                        (n > 0).then(|| g.child_at_index(ci.min(n - 1))).flatten()
                    })
                    .or_else(|| grids.first().and_then(|g| g.child_at_index(0)));
                if let Some(ch) = target {
                    ch.grab_focus();
                } else {
                    this.ui(|u| u.entry.grab_focus());
                }
            }
        });
    }

    fn send_daemon_action(&self, req: Request) {
        let client = self.client.clone();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let r = gio::spawn_blocking(move || with_client(&client, |c| c.call(&req))).await;
            if !matches!(r, Ok(Some(Reply::Ok))) && this.shown.get() {
                let q = this.ui(|u| u.entry.text().to_string());
                this.run_search(q);
            }
        });
    }

    fn close_tab(&self, tab_id: i64) {
        let focus_pos = self.capture_focus_pos();
        let prev_scroll = self.ui(|u| u.scroller.vadjustment().value());
        let prev_len = self.all_hits.borrow().len();
        self.all_hits.borrow_mut().retain(|h| h.tab_id != tab_id);
        if self.all_hits.borrow().len() != prev_len {
            self.render_visible();
            self.restore_focus_and_scroll(focus_pos, prev_scroll);
        }
        self.send_daemon_action(Request::CloseTab { tab_id });
    }

    fn toggle_mute(&self, tab_id: i64, muted: bool) {
        let focus_pos = self.capture_focus_pos();
        let prev_scroll = self.ui(|u| u.scroller.vadjustment().value());
        let mut changed = false;
        for h in self.all_hits.borrow_mut().iter_mut() {
            if h.tab_id == tab_id {
                h.muted = muted;
                if muted {
                    h.audible = false;
                }
                changed = true;
            }
        }
        if changed {
            self.render_visible();
            self.restore_focus_and_scroll(focus_pos, prev_scroll);
        }
        self.send_daemon_action(Request::SetMuted { tab_id, muted });
    }

    fn close_duplicates(&self, tab_ids: Vec<i64>) {
        if tab_ids.is_empty() {
            return;
        }
        let drop: std::collections::HashSet<i64> = tab_ids.iter().copied().collect();
        let focus_pos = self.capture_focus_pos();
        let prev_scroll = self.ui(|u| u.scroller.vadjustment().value());
        let mut changed = false;
        {
            let mut all = self.all_hits.borrow_mut();
            let before = all.len();
            all.retain(|h| !drop.contains(&h.tab_id));
            if all.len() != before {
                changed = true;
            }
            for h in all.iter_mut() {
                let d_before = h.duplicate_tab_ids.len();
                h.duplicate_tab_ids.retain(|id| !drop.contains(id));
                if h.duplicate_tab_ids.len() != d_before {
                    changed = true;
                }
            }
        }
        if changed {
            self.render_visible();
            self.restore_focus_and_scroll(focus_pos, prev_scroll);
        }
        self.send_daemon_action(Request::CloseTabs { tab_ids });
    }

    fn pause_all_media(&self) {
        let focus_pos = self.capture_focus_pos();
        let prev_scroll = self.ui(|u| u.scroller.vadjustment().value());
        let mut changed = false;
        for h in self.all_hits.borrow_mut().iter_mut() {
            if h.audible {
                h.audible = false;
                changed = true;
            }
        }
        if changed {
            self.render_visible();
            self.restore_focus_and_scroll(focus_pos, prev_scroll);
        }
        self.send_daemon_action(Request::PauseAllMedia);
    }

    /// Hides, asks Chrome (through tab-searchd) to switch, then raises the
    /// Chrome window through the shell: Wayland won't let Chrome raise
    /// itself, which only gets the "Chrome is ready" notification. The
    /// window list is taken *before* the switch so the window Chrome changed
    /// can be found even when its title isn't the one we know (YouTube adds
    /// "(3) " once the tab is shown; Gather makes a brand-new window).
    fn switch_and_raise(&self, target_tab_id: i64, fallback_title: String, req: Request) {
        self.hide();
        let Some(shell) = self.shell.borrow().clone() else { return };
        let client = self.client.clone();
        shell.clone().list(move |before| {
            let before: HashMap<u64, String> =
                before.into_iter().filter(|w| is_chrome(w)).map(|w| (w.id, w.title)).collect();
            glib::spawn_future_local(async move {
                let res = gio::spawn_blocking(move || {
                    let fresh_title = with_client(&client, |c| c.list(LIST_LIMIT))
                        .and_then(|hits| {
                            hits.into_iter().find(|h| h.tab_id == target_tab_id).map(|h| {
                                if h.tab_title.is_empty() { h.title } else { h.tab_title }
                            })
                        })
                        .unwrap_or(fallback_title);
                    let reply = with_client(&client, |c| c.call(&req));
                    (reply, fresh_title)
                }).await;
                if let Ok((Some(Reply::Ok), title)) = res {
                    raise_chrome(&shell, display::clean(&title, 500), before);
                }
            });
        });
    }
}

fn count_children(g: &gtk::FlowBox) -> i32 {
    let mut n = 0;
    while g.child_at_index(n).is_some() {
        n += 1;
    }
    n
}

fn is_chrome(w: &shell_kit::shell::Win) -> bool {
    w.wm_class.to_lowercase().contains("chrome")
}

/// A Chrome window title reduced to the page title: without " - Google
/// Chrome" and a leading notification count like "(3) ".
fn page_part(window_title: &str) -> String {
    let t = display::clean(window_title, 600);
    let t = t.strip_suffix(" - Google Chrome").unwrap_or(&t);
    let t = match t.strip_prefix('(').and_then(|r| r.split_once(") ")) {
        Some((n, rest)) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit() || c == '+') => rest,
        _ => t,
    };
    t.to_string()
}

/// Pairs Chrome windows (by the title of the tab they show) with shell
/// windows. In order: same title; the same title allowing for what
/// tab-searchd changed in it (cut at 300 characters with "…", parts
/// replaced by "[redacted]"); the window this Chrome window was paired with
/// before (its title changed since); and, when every Chrome window is
/// accounted for, the one window left for the one tab left.
fn match_windows(
    wanted: &[(i64, String)],
    chrome: &[(u64, String)],
    before: &HashMap<i64, u64>,
    chrome_windows: usize,
) -> HashMap<i64, u64> {
    let mut found: HashMap<i64, u64> = HashMap::new();
    let mut taken: std::collections::HashSet<u64> = std::collections::HashSet::new();
    type Rule = fn(&str, &str) -> bool;
    let rules: [Rule; 2] = [|a, b| a == b, title_matches];
    for rule in rules {
        for (win, title) in wanted {
            if found.contains_key(win) {
                continue;
            }
            let hits: Vec<u64> = chrome.iter().filter(|(id, t)| !taken.contains(id) && rule(title, t)).map(|(id, _)| *id).collect();
            if let [id] = hits.as_slice() {
                found.insert(*win, *id);
                taken.insert(*id);
            }
        }
    }
    for (win, _) in wanted {
        if found.contains_key(win) {
            continue;
        }
        if let Some(id) = before.get(win).filter(|id| !taken.contains(id) && chrome.iter().any(|(c, _)| c == *id)) {
            found.insert(*win, *id);
            taken.insert(*id);
        }
    }
    let left: Vec<&i64> = wanted.iter().map(|(w, _)| w).filter(|w| !found.contains_key(w)).collect();
    let free: Vec<u64> = chrome.iter().map(|(id, _)| *id).filter(|id| !taken.contains(id)).collect();
    if let ([win], [id]) = (left.as_slice(), free.as_slice()) {
        if chrome.len() == chrome_windows {
            found.insert(**win, *id);
        }
    }
    found
}

/// Whether a page title as tab-searchd keeps it fits a live window title:
/// it may be cut ("…" at the end) and have parts replaced by "[redacted]".
fn title_matches(stored: &str, actual: &str) -> bool {
    if stored == actual {
        return true;
    }
    let (stored, cut) = match stored.strip_suffix('…') {
        Some(s) => (s.trim_end(), true),
        None => (stored, false),
    };
    let parts: Vec<&str> = stored.split("[redacted]").collect();
    if parts.len() == 1 {
        return cut && stored.chars().count() >= 20 && actual.starts_with(stored);
    }
    let Some(mut rest) = actual.strip_prefix(parts[0]) else { return false };
    for (i, p) in parts.iter().enumerate().skip(1) {
        let last = i == parts.len() - 1;
        if last && !cut {
            return rest.len() > p.len() && rest.ends_with(p);
        }
        // A redacted piece is never empty.
        let skip = rest.chars().next().map_or(0, char::len_utf8);
        let Some(at) = rest[skip..].find(p) else { return false };
        rest = &rest[skip + at + p.len()..];
    }
    true
}

/// Polls until Chrome has switched, then raises its window. In order: the
/// window showing our tab's title (count prefix ignored), a new window
/// (Gather), or the one window whose title changed. On the last try, a
/// window whose title starts like ours.
fn raise_chrome(shell: &Shell, tab_title: String, before: HashMap<u64, String>) {
    let want = page_part(&tab_title);
    shell_kit::shell::raise_window(shell, RAISE_TRIES, RAISE_EVERY, move |wins, last| {
        let chrome: Vec<_> = wins.iter().filter(|w| is_chrome(w)).collect();
        if let Some(w) = chrome.iter().find(|w| page_part(&w.title) == want) {
            return Some(w.id);
        }
        // Without a "before" list (shell busy) only the title can tell.
        if before.is_empty() {
            return None;
        }
        if let Some(w) = chrome.iter().find(|w| !before.contains_key(&w.id)) {
            return Some(w.id);
        }
        let changed: Vec<_> = chrome.iter().filter(|w| before.get(&w.id).is_some_and(|t| *t != w.title)).collect();
        if let [w] = changed.as_slice() {
            return Some(w.id);
        }
        if last {
            let head: String = want.chars().take(40).collect();
            return chrome.iter().find(|w| !head.is_empty() && page_part(&w.title).starts_with(&head)).map(|w| w.id);
        }
        None
    })
}

/// The snippet as plain text, matched words bold and tinted (Pango
/// attributes on byte ranges: page text is never parsed as markup).
fn snippet_label(h: &Hit) -> gtk::Label {
    let mut text = String::new();
    let attrs = pango::AttrList::new();
    for s in &h.snippet {
        let t = display::sanitize(&s.text);
        let start = text.len() as u32;
        text.push_str(&t);
        if s.hit {
            let end = text.len() as u32;
            let mut w = pango::AttrInt::new_weight(pango::Weight::Bold);
            w.set_start_index(start);
            w.set_end_index(end);
            attrs.insert(w);
            let mut c = pango::AttrColor::new_foreground(0xfd00, 0xe600, 0x8a00);
            c.set_start_index(start);
            c.set_end_index(end);
            attrs.insert(c);
        }
    }
    let l = gtk::Label::builder()
        .label(text.as_str())
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .lines(2)
        .ellipsize(pango::EllipsizeMode::End)
        .max_width_chars(28)
        .width_chars(28)
        .attributes(&attrs)
        .build();
    l.add_css_class("card-snip");
    l
}

fn main() -> glib::ExitCode {
    let state = App::default();
    let (a, b) = (state.clone(), state.clone());
    shell_kit::resident::run(APP_ID, move |app| a.startup(app), move || b.toggle())
}

#[cfg(test)]
mod tests {
    use super::{
        UiPrefs, YtSort, duplicate_extra_count, duplicate_tab_ids_to_close, format_compact,
        format_prefs, is_started_video, match_windows, page_part, parse_prefs, sort_youtube, title_matches,
        url_has_nonzero_t, yt_combo_score,
    };
    use std::collections::HashMap;
    use tab_search_proto::Hit;

    fn sample_hit(id: i64, views: Option<u64>, likes: Option<u64>) -> Hit {
        Hit {
            key: format!("https://www.youtube.com/watch?v=id{id}"),
            tab_id: id,
            window_id: 1,
            url: format!("https://www.youtube.com/watch?v=id{id}"),
            title: format!("Video {id}"),
            tab_title: String::new(),
            site: "youtube.com".into(),
            channel: Some("Ch".into()),
            duration: None,
            progress: None,
            views,
            likes,
            snippet: Vec::new(),
            score: 0.0,
            has_thumbnail: false,
            thumb_rev: 0,
            has_text: true,
            discarded: false,
            active: false,
            audible: false,
            muted: false,
            duplicate_tab_ids: Vec::new(),
            content_top: 0.0,
            last_accessed: id as f64,
        }
    }

    #[test]
    fn title_matches_allows_cut_and_redacted() {
        assert!(title_matches("Order 4111 1111 - Shop", "Order 4111 1111 - Shop"));
        assert!(title_matches("Card [redacted] - Bank", "Card 4111 1111 1111 1111 - Bank"));
        assert!(title_matches("[redacted] receipt", "eyJhbGciOi.abcdefgh.ijklmnop receipt"));
        assert!(title_matches("A very long page title that was cut…", "A very long page title that was cut short by the daemon"));
        assert!(!title_matches("Card [redacted] - Bank", "Card - Bank"));
        assert!(!title_matches("Short…", "Short and different"));
        assert!(!title_matches("Inbox", "Inbox (2)"));
        assert!(title_matches("Æøå [redacted] ø", "Æøå 12345678901 ø"));
    }

    #[test]
    fn match_windows_by_title_then_memory_then_last_left() {
        let none = HashMap::new();
        // Same title.
        let m = match_windows(&[(1, "A".into()), (2, "B".into())], &[(10, "B".into()), (11, "A".into())], &none, 2);
        assert_eq!((m[&1], m[&2]), (11, 10));
        // Title changed since: the window it was paired with before.
        let before = HashMap::from([(1, 11u64)]);
        let m = match_windows(&[(1, "Agent working…x".into()), (2, "B".into())], &[(10, "B".into()), (11, "Agent done".into())], &before, 2);
        assert_eq!(m[&1], 11);
        // Nothing known: one tab and one window left, every Chrome window known.
        let m = match_windows(&[(1, "Google Antigravity".into()), (2, "B".into())], &[(10, "B".into()), (11, "New chat".into())], &none, 2);
        assert_eq!(m[&1], 11);
        // An extra Chrome window we know nothing about (DevTools…): don't guess.
        let m = match_windows(&[(1, "X".into())], &[(11, "Y".into())], &none, 2);
        assert!(m.is_empty());
        // Two windows with the same title: ambiguous, don't guess.
        let m = match_windows(&[(1, "Same".into())], &[(10, "Same".into()), (11, "Same".into())], &none, 3);
        assert!(m.is_empty());
    }

    #[test]
    fn page_part_drops_suffix_and_count() {
        assert_eq!(page_part("(4) Fold 8 Review - YouTube - Google Chrome"), "Fold 8 Review - YouTube");
        assert_eq!(page_part("(99+) Inbox - Google Chrome"), "Inbox");
        assert_eq!(page_part("(Live) Match - Google Chrome"), "(Live) Match");
        assert_eq!(page_part("Fold 8 Review - YouTube"), "Fold 8 Review - YouTube");
    }

    #[test]
    fn compact_counts_and_sorting() {
        assert_eq!(format_compact(942), "942");
        assert_eq!(format_compact(48_500), "48.5K");
        assert_eq!(format_compact(1_200_000), "1.2M");
        assert_eq!(format_compact(2_100_000_000), "2.1B");

        let a = sample_hit(1, Some(1_000_000), Some(10_000)); // 1% like ratio
        let b = sample_hit(2, Some(800_000), Some(80_000));   // 10% like ratio, higher likes
        let c = sample_hit(3, None, None);

        let mut by_views = vec![b.clone(), c.clone(), a.clone()];
        sort_youtube(&mut by_views, YtSort::Views, false, false);
        assert_eq!(by_views.iter().map(|h| h.tab_id).collect::<Vec<_>>(), vec![1, 2, 3]);

        let mut by_likes = vec![a.clone(), c.clone(), b.clone()];
        sort_youtube(&mut by_likes, YtSort::Likes, false, false);
        assert_eq!(by_likes.iter().map(|h| h.tab_id).collect::<Vec<_>>(), vec![2, 1, 3]);

        let mut by_pop = vec![c.clone(), a.clone(), b.clone()];
        sort_youtube(&mut by_pop, YtSort::Popular, false, false);
        assert!(yt_combo_score(&b) > yt_combo_score(&a));
        assert_eq!(by_pop.iter().map(|h| h.tab_id).collect::<Vec<_>>(), vec![2, 1, 3]);
    }

    #[test]
    fn started_videos_float_first_keeping_sort_order() {
        assert!(url_has_nonzero_t("https://www.youtube.com/watch?v=x&t=42s"));
        assert!(url_has_nonzero_t("https://www.youtube.com/watch?v=x&t=1m30s"));
        assert!(url_has_nonzero_t("https://www.youtube.com/watch?v=x#time_continue=12"));
        assert!(!url_has_nonzero_t("https://www.youtube.com/watch?v=x&t=0s"));
        assert!(!url_has_nonzero_t("https://www.youtube.com/watch?v=x"));

        // Unstarted high-view video
        let unstarted_high = sample_hit(1, Some(5_000_000), Some(50_000));
        // Unstarted medium-view video
        let unstarted_mid = sample_hit(2, Some(900_000), Some(20_000));
        // Started via playback progress (not currently audible)
        let mut started_prog = sample_hit(3, Some(200_000), Some(5_000));
        started_prog.progress = Some(0.25);
        // Currently playing video (audible, lower views than unstarted_high and started_url)
        let mut playing_mid = sample_hit(4, Some(800_000), Some(30_000));
        playing_mid.audible = true;
        // Started via t= query param (not currently audible, higher views than playing_mid)
        let mut started_url = sample_hit(5, Some(1_200_000), Some(40_000));
        started_url.url = "https://www.youtube.com/watch?v=id5&t=95s".into();

        assert!(!is_started_video(&unstarted_high));
        assert!(is_started_video(&started_prog));
        assert!(is_started_video(&playing_mid));
        assert!(is_started_video(&started_url));

        // Default + started_first keeps relative order inside started, then unstarted
        let mut by_default = vec![
            unstarted_high.clone(),
            started_prog.clone(),
            unstarted_mid.clone(),
            started_url.clone(),
        ];
        sort_youtube(&mut by_default, YtSort::Default, true, false);
        assert_eq!(by_default.iter().map(|h| h.tab_id).collect::<Vec<_>>(), vec![3, 5, 1, 2]);

        // Views + started_first puts started videos first sorted by views, then unstarted sorted by views
        let mut by_views = vec![
            unstarted_mid.clone(),
            started_url.clone(),
            unstarted_high.clone(),
            playing_mid.clone(),
            started_prog.clone(),
        ];
        sort_youtube(&mut by_views, YtSort::Views, true, false);
        assert_eq!(by_views.iter().map(|h| h.tab_id).collect::<Vec<_>>(), vec![5, 4, 3, 1, 2]);

        // Views + playing_first only puts playing at very front, all non-playing sorted by views
        let mut by_playing = vec![
            unstarted_mid.clone(),
            started_url.clone(),
            unstarted_high.clone(),
            playing_mid.clone(),
            started_prog.clone(),
        ];
        sort_youtube(&mut by_playing, YtSort::Views, false, true);
        assert_eq!(by_playing.iter().map(|h| h.tab_id).collect::<Vec<_>>(), vec![4, 1, 5, 2, 3]);

        // Views + started_first + playing_first gives 3 tiers: playing, paused-started, unstarted
        let mut by_both = vec![
            unstarted_mid,
            started_url,
            unstarted_high,
            playing_mid,
            started_prog,
        ];
        sort_youtube(&mut by_both, YtSort::Views, true, true);
        assert_eq!(by_both.iter().map(|h| h.tab_id).collect::<Vec<_>>(), vec![4, 5, 3, 1, 2]);
    }

    #[test]
    fn prefs_roundtrip_and_invalid_values() {
        for (sort, started, playing) in [
            (YtSort::Default, false, false),
            (YtSort::Views, true, false),
            (YtSort::Likes, false, true),
            (YtSort::Popular, true, true),
        ] {
            let prefs = UiPrefs { sort, started_first: started, playing_first: playing };
            assert!(parse_prefs(&format_prefs(prefs)) == prefs);
        }
        let weird = parse_prefs("sort=unknown\nstarted_first=yes\nplaying_first=1\ngarbage\n");
        assert!(weird.sort == YtSort::Default);
        assert!(!weird.started_first);
        assert!(weird.playing_first);
        assert!(parse_prefs("") == UiPrefs::default());
    }

    #[test]
    fn duplicate_helpers_count_and_dedupe_ids() {
        let mut a = sample_hit(1, None, None);
        a.duplicate_tab_ids = vec![10, 11];
        let b = sample_hit(2, None, None);
        let mut c = sample_hit(3, None, None);
        c.duplicate_tab_ids = vec![11, 12];
        let hits = vec![a, b, c];
        assert_eq!(duplicate_extra_count(&hits), 4);
        assert_eq!(duplicate_tab_ids_to_close(&hits), vec![10, 11, 12]);
    }

    #[test]
    fn adversarial_format_compact_rounding_boundary() {
        assert_eq!(format_compact(999_950), "1M");
        assert_eq!(format_compact(999_950_000), "1B");
    }
}
