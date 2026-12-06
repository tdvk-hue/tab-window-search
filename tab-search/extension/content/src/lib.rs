//! tab-search content script, Rust compiled to WebAssembly. It runs in each
//! web page's isolated world (top frame only) and sends the page's visible
//! text to the extension's service worker. Nothing else: no network, no
//! storage, no access to page scripts.
//!
//! What is read: visible text nodes. What is skipped:
//! - form fields and anything editable (drafts you are typing),
//! - scripts, styles, hidden and aria-hidden content,
//! - on YouTube watch pages, the recommendations column (so a video isn't
//!   found by the names of *other* videos), and the player's own text
//!   (clock, captions, menus).
//! The whole page is skipped (sensitive) when it shows a card-number or
//! one-time-code field (they show real digits; password fields show dots).
//!
//! When: once the page is idle, again after in-page navigation (YouTube,
//! SPAs), and a few times in the first minute for lazy-loaded content. At
//! most once per 10 s, and only if the text changed.

use js_sys::{Array, Function, Object, Reflect};
use std::cell::RefCell;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{Document, Element, Node};

const MAX_CHARS: usize = 200_000;
const MAX_NODES: usize = 60_000;
const MAX_HEADINGS: usize = 60;
const MIN_INTERVAL_MS: f64 = 10_000.0;
const FIRST_RUN_MS: i32 = 150;
const AFTER_NAV_MS: i32 = 1_500;
const MUTATION_DEBOUNCE_MS: i32 = 2_500;
const MUTATION_WINDOW_MS: f64 = 60_000.0;
const MAX_MUTATION_RUNS: u32 = 4;

const SKIP_TAGS: &[&str] = &[
    "SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "SVG", "CANVAS", "IFRAME", "FRAME", "OBJECT", "EMBED",
    "INPUT", "TEXTAREA", "SELECT", "OPTION", "VIDEO", "AUDIO", "IMG", "PICTURE", "MATH", "HEAD",
    "LINK", "META", "DIALOG",
    // YouTube chrome around the video: menus, the guide, recommendations.
    "YTD-MASTHEAD", "TP-YT-APP-DRAWER", "YTD-MINI-GUIDE-RENDERER", "YTD-GUIDE-RENDERER",
    "YTD-WATCH-NEXT-SECONDARY-RESULTS-RENDERER", "YTD-POPUP-CONTAINER",
];

/// Fields that show real digits on screen: card numbers and one-time codes.
/// Password fields only ever show dots, so login pages are not skipped.
const SENSITIVE: &str = "input[autocomplete^='cc-'], input[autocomplete='one-time-code'], \
    input[name*='cvc' i], input[name*='cardnumber' i]";

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = ["chrome", "runtime"], js_name = sendMessage, catch)]
    fn send_message(msg: &JsValue) -> Result<js_sys::Promise, JsValue>;
    #[wasm_bindgen(js_namespace = ["chrome", "runtime", "onMessage"], js_name = addListener)]
    fn on_message(cb: &Function);
}

#[derive(Default)]
struct St {
    scheduled: bool,
    last_sent: f64,
    last_hash: u64,
    started: f64,
    mutation_runs: u32,
    stopped: bool,
}

thread_local! {
    static ST: RefCell<St> = RefCell::new(St::default());
    /// One reusable rejection handler (no closure leaked per message).
    static NOOP: Closure<dyn FnMut(JsValue)> = Closure::new(|_: JsValue| {});
    /// Watches the page for lazy-loaded content; connected only while it's
    /// useful (the first minute after a load or navigation).
    static OBS: RefCell<Option<web_sys::MutationObserver>> = const { RefCell::new(None) };
    static WATCHING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Starts watching the page for changes (if not already).
fn watch() {
    if WATCHING.with(|w| w.get()) || ST.with(|st| st.borrow().stopped) {
        return;
    }
    let Some(body) = window().document().and_then(|d| d.body()) else { return };
    OBS.with(|o| {
        if let Some(obs) = o.borrow().as_ref() {
            let init = web_sys::MutationObserverInit::new();
            init.set_child_list(true);
            init.set_subtree(true);
            if obs.observe_with_options(&body, &init).is_ok() {
                WATCHING.with(|w| w.set(true));
            }
        }
    });
}

/// Stops watching: a playing video or a ticking clock then costs nothing.
fn unwatch() {
    if WATCHING.with(|w| w.replace(false)) {
        OBS.with(|o| {
            if let Some(obs) = o.borrow().as_ref() {
                obs.disconnect();
            }
        });
    }
}

fn window() -> web_sys::Window {
    web_sys::window().expect("window")
}

fn now() -> f64 {
    window().performance().map(|p| p.now()).unwrap_or(0.0)
}

fn later(ms: i32, f: impl FnOnce() + 'static) {
    let cb = Closure::once_into_js(f);
    let _ = window().set_timeout_with_callback_and_timeout_and_arguments_0(cb.unchecked_ref(), ms);
}

fn get(o: &JsValue, k: &str) -> JsValue {
    Reflect::get(o, &JsValue::from_str(k)).unwrap_or(JsValue::UNDEFINED)
}

fn set(o: &Object, k: &str, v: impl Into<JsValue>) {
    let _ = Reflect::set(o, &JsValue::from_str(k), &v.into());
}

fn fnv(h: &mut u64, s: &str) {
    for b in s.bytes().chain([0xff]) {
        *h ^= b as u64;
        *h = h.wrapping_mul(0x100000001b3);
    }
}

/// `el.checkVisibility()` where the browser has it (layout is already done at
/// document_idle, so this doesn't force a reflow).
fn visible(el: &Element) -> bool {
    let f = get(el, "checkVisibility");
    match f.dyn_ref::<Function>() {
        Some(f) => {
            let opts = Object::new();
            set(&opts, "visibilityProperty", true);
            set(&opts, "opacityProperty", true);
            f.call1(el, &opts).map(|v| v.as_bool().unwrap_or(true)).unwrap_or(true)
        }
        None => true,
    }
}

fn skip(el: &Element) -> bool {
    let tag = el.tag_name().to_ascii_uppercase();
    if SKIP_TAGS.contains(&tag.as_str()) {
        return true;
    }
    if el.has_attribute("hidden") || el.has_attribute("inert") {
        return true;
    }
    if el.get_attribute("aria-hidden").as_deref() == Some("true") {
        return true;
    }
    if let Some(ce) = el.get_attribute("contenteditable") {
        if ce != "false" {
            return true;
        }
    }
    if matches!(el.get_attribute("role").as_deref(), Some("textbox" | "searchbox" | "combobox")) {
        return true;
    }
    // The recommendations column, and the player (its clock "0:00 / 9:06",
    // captions and menus aren't the page's text).
    if matches!(el.id().as_str(), "secondary" | "movie_player") && is_youtube() {
        return true;
    }
    !visible(el)
}

/// On a YouTube video page: where the player is, as fractions of the
/// visible page (x, y, w, h), so the screenshot shows the video rather than
/// the whole page shrunk to a card. None if it isn't (fully) on screen.
fn player_crop() -> Option<[f64; 4]> {
    if !is_youtube() {
        return None;
    }
    let w = window();
    let doc = w.document()?;
    let el = doc.query_selector("#movie_player").ok().flatten()?;
    let r = el.get_bounding_client_rect();
    let vw = w.inner_width().ok()?.as_f64()?;
    let vh = w.inner_height().ok()?.as_f64()?;
    let (x, y, pw, ph) = (r.x(), r.y(), r.width(), r.height());
    let inside = x >= -1.0 && y >= -1.0 && x + pw <= vw + 1.0 && y + ph <= vh + 1.0;
    (inside && pw >= 200.0 && ph >= 120.0 && vw > 0.0 && vh > 0.0)
        .then(|| [x.max(0.0) / vw, y.max(0.0) / vh, pw.min(vw) / vw, ph.min(vh) / vh])
}

fn is_youtube() -> bool {
    let h = window().location().hostname().unwrap_or_default();
    h == "www.youtube.com" || h == "youtube.com" || h == "m.youtube.com"
}

fn is_youtube_watch() -> bool {
    is_youtube()
        && window()
            .location()
            .pathname()
            .is_ok_and(|p| p.starts_with("/watch") || p.starts_with("/shorts/"))
}

fn is_sensitive(doc: &Document) -> bool {
    let Ok(list) = doc.query_selector_all(SENSITIVE) else { return false };
    (0..list.length()).filter_map(|i| list.get(i)).filter_map(|n| n.dyn_into::<Element>().ok()).any(|e| visible(&e))
}

fn text_of(doc: &Document, selectors: &[&str]) -> Option<String> {
    for sel in selectors {
        if let Ok(Some(el)) = doc.query_selector(sel) {
            let t = el.text_content().unwrap_or_default();
            let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
            if !t.is_empty() {
                return Some(t.chars().take(300).collect());
            }
        }
    }
    None
}

fn meta(doc: &Document, selectors: &[&str]) -> Option<String> {
    for sel in selectors {
        if let Ok(Some(el)) = doc.query_selector(sel) {
            if let Some(c) = el.get_attribute("content").filter(|c| !c.trim().is_empty()) {
                return Some(c.trim().chars().take(2000).collect());
            }
        }
    }
    None
}

struct Page {
    sensitive: bool,
    title: String,
    text: String,
    channel: Option<String>,
    description: Option<String>,
    duration: Option<String>,
    progress: Option<f32>,
    views: Option<u64>,
    likes: Option<u64>,
    headings: Vec<String>,
}

fn parse_count(raw: &str) -> Option<u64> {
    let head = raw.split(['•', '·']).next()?.trim();
    let chars: Vec<(usize, char)> = head.char_indices().collect();
    let start_idx = chars.iter().position(|(_, c)| c.is_ascii_digit())?;
    let mut i = start_idx;
    let mut num_end = start_idx;
    while i < chars.len() {
        let (pos, c) = chars[i];
        if c.is_ascii_digit() {
            num_end = pos + c.len_utf8();
            i += 1;
        } else if matches!(c, ',' | '.' | ' ' | '\u{00A0}' | '\u{202F}')
            && i + 1 < chars.len()
            && chars[i + 1].1.is_ascii_digit()
        {
            i += 1;
        } else {
            break;
        }
    }
    let num_str = &head[chars[start_idx].0..num_end];
    let tail = head[num_end..].trim_start_matches(|c: char| c.is_whitespace() || c == '\u{00A0}' || c == '\u{202F}');
    let tail_word: String = tail
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_ascii_lowercase();
    let mult: f64 = match tail_word.as_str() {
        "k" | "tusen" => 1e3,
        "m" | "mill" | "million" | "millions" | "mn" => 1e6,
        "b" | "bn" | "mrd" | "md" | "billion" | "billions" | "milliard" | "milliarder" => 1e9,
        _ => 1.0,
    };
    if mult > 1.0 {
        let cleaned: String = num_str
            .chars()
            .filter(|&c| c.is_ascii_digit() || c == '.' || c == ',')
            .map(|c| if c == ',' { '.' } else { c })
            .collect();
        let v: f64 = cleaned.parse().ok()?;
        Some((v * mult).round().clamp(0.0, u64::MAX as f64) as u64)
    } else {
        let digits: String = num_str.chars().filter(|c| c.is_ascii_digit()).collect();
        digits.parse::<u64>().ok()
    }
}

fn youtube_stats(doc: &Document) -> (Option<u64>, Option<u64>) {
    let views = [
        "ytd-watch-metadata ytd-watch-info-text #tooltip",
        "ytd-watch-metadata ytd-watch-info-text #info",
        "ytd-watch-metadata #info span",
        "ytd-video-view-count-renderer .view-count",
        "ytd-video-view-count-renderer .short-view-count",
        "#view-count",
    ]
    .iter()
    .find_map(|sel| {
        doc.query_selector(sel)
            .ok()
            .flatten()
            .and_then(|el| parse_count(&el.text_content().unwrap_or_default()))
    })
    .or_else(|| {
        doc.query_selector("meta[itemprop='interactionCount']")
            .ok()
            .flatten()
            .and_then(|el| el.get_attribute("content"))
            .and_then(|c| parse_count(&c))
    });

    let likes = [
        "like-button-view-model button[aria-label]",
        "ytd-watch-metadata #segmented-like-button button[aria-label]",
        "ytd-watch-metadata #top-level-buttons-computed ytd-toggle-button-renderer button[aria-label]",
        "ytd-reel-video-renderer[is-active] #like-button button[aria-label]",
    ]
    .iter()
    .find_map(|sel| {
        doc.query_selector(sel)
            .ok()
            .flatten()
            .and_then(|el| el.get_attribute("aria-label"))
            .and_then(|a| parse_count(&a))
    })
    .or_else(|| {
        [
            "like-button-view-model .yt-spec-button-shape-next__button-text-content",
            "ytd-watch-metadata #segmented-like-button .yt-spec-button-shape-next__button-text-content",
            "ytd-reel-video-renderer[is-active] #like-button .yt-spec-button-shape-next__button-text-content",
        ]
        .iter()
        .find_map(|sel| {
            doc.query_selector(sel)
                .ok()
                .flatten()
                .and_then(|el| parse_count(&el.text_content().unwrap_or_default()))
        })
    });

    (views, likes)
}

fn format_duration(secs: f64) -> Option<String> {
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    format_seconds(secs.round() as u64)
}

fn format_seconds(total: u64) -> Option<String> {
    if total == 0 {
        return None;
    }
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        Some(format!("{h}:{m:02}:{s:02}"))
    } else {
        Some(format!("{m}:{s:02}"))
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
struct YtInlineData {
    title: Option<String>,
    channel: Option<String>,
    duration: Option<String>,
    views: Option<u64>,
    likes: Option<u64>,
    description: Option<String>,
    keywords: Vec<String>,
}

fn json_unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('b') => out.push('\u{0008}'),
            Some('f') => out.push('\u{000c}'),
            Some('u') => {
                let mut hex = String::with_capacity(4);
                for _ in 0..4 {
                    if let Some(&d) = chars.peek() {
                        if d.is_ascii_hexdigit() {
                            hex.push(chars.next().unwrap());
                        } else {
                            break;
                        }
                    }
                }
                if hex.len() == 4 {
                    if let Ok(code) = u32::from_str_radix(&hex, 16) {
                        if (0xD800..=0xDBFF).contains(&code) {
                            let mut low_ok = false;
                            let clone = chars.clone();
                            let look: String = clone.take(6).collect();
                            if look.starts_with("\\u") && look.len() == 6 && look[2..].chars().all(|x| x.is_ascii_hexdigit()) {
                                if let Ok(low) = u32::from_str_radix(&look[2..], 16) {
                                    if (0xDC00..=0xDFFF).contains(&low) {
                                        for _ in 0..6 {
                                            chars.next();
                                        }
                                        let cp = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                                        if let Some(ch) = char::from_u32(cp) {
                                            out.push(ch);
                                            low_ok = true;
                                        }
                                    }
                                }
                            }
                            if !low_ok {
                                out.push('\u{FFFD}');
                            }
                        } else if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
            }
            Some(other) => out.push(other),
            None => break,
        }
    }
    out
}

fn json_string_end(s: &str, start_after_quote: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = start_after_quote;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn json_object_after<'a>(src: &'a str, key: &str, max_bytes: usize) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let mut off = 0usize;
    while let Some(rel) = src[off..].find(&needle) {
        let mut idx = off + rel + needle.len();
        while let Some(&b) = src.as_bytes().get(idx) {
            if b.is_ascii_whitespace() {
                idx += 1;
            } else {
                break;
            }
        }
        if src.as_bytes().get(idx) != Some(&b':') {
            off = idx;
            continue;
        }
        idx += 1;
        while let Some(&b) = src.as_bytes().get(idx) {
            if b.is_ascii_whitespace() {
                idx += 1;
            } else {
                break;
            }
        }
        if src.as_bytes().get(idx) != Some(&b'{') {
            off = idx;
            continue;
        }
        let start = idx;
        let limit = floor_char_boundary(src, start.saturating_add(max_bytes));
        let bytes = src.as_bytes();
        let mut depth = 0i32;
        let mut i = start;
        while i < limit {
            match bytes[i] {
                b'"' => {
                    i = match json_string_end(src, i + 1) {
                        Some(end) => end + 1,
                        None => return Some(&src[start..limit]),
                    };
                }
                b'{' => {
                    depth += 1;
                    i += 1;
                }
                b'}' => {
                    depth -= 1;
                    i += 1;
                    if depth <= 0 {
                        return Some(&src[start..i]);
                    }
                }
                _ => i += 1,
            }
        }
        return Some(&src[start..limit]);
    }
    None
}

fn json_val_start(src: &str, key: &str) -> Option<usize> {
    let needle = format!("\"{key}\"");
    let mut off = 0usize;
    while let Some(rel) = src[off..].find(&needle) {
        let mut idx = off + rel + needle.len();
        while let Some(&b) = src.as_bytes().get(idx) {
            if b.is_ascii_whitespace() {
                idx += 1;
            } else {
                break;
            }
        }
        if src.as_bytes().get(idx) == Some(&b':') {
            idx += 1;
            while let Some(&b) = src.as_bytes().get(idx) {
                if b.is_ascii_whitespace() {
                    idx += 1;
                } else {
                    break;
                }
            }
            return Some(idx);
        }
        off = idx;
    }
    None
}

fn json_str_field(src: &str, key: &str) -> Option<String> {
    let idx = json_val_start(src, key)?;
    if src.as_bytes().get(idx) != Some(&b'"') {
        return None;
    }
    let end = json_string_end(src, idx + 1)?;
    let s = json_unescape(&src[idx + 1..end]);
    (!s.trim().is_empty()).then_some(s)
}

fn json_u64_field(src: &str, key: &str) -> Option<u64> {
    let mut idx = json_val_start(src, key)?;
    let bytes = src.as_bytes();
    if bytes.get(idx) == Some(&b'"') {
        idx += 1;
    }
    let start = idx;
    while bytes.get(idx).is_some_and(|b| b.is_ascii_digit()) {
        idx += 1;
    }
    if idx == start {
        return None;
    }
    src[start..idx].parse::<u64>().ok()
}

fn json_str_array_field(src: &str, key: &str, max: usize) -> Vec<String> {
    let Some(mut idx) = json_val_start(src, key) else { return Vec::new() };
    let bytes = src.as_bytes();
    if bytes.get(idx) != Some(&b'[') {
        return Vec::new();
    }
    idx += 1;
    let mut out = Vec::new();
    while idx < bytes.len() && out.len() < max {
        match bytes[idx] {
            b']' => break,
            b'"' => {
                let Some(end) = json_string_end(src, idx + 1) else { break };
                let s = json_unescape(&src[idx + 1..end]);
                if !s.trim().is_empty() {
                    out.push(s);
                }
                idx = end + 1;
            }
            _ => idx += 1,
        }
    }
    out
}

fn parse_yt_initial_scripts(scripts: &[&str]) -> YtInlineData {
    let mut data = YtInlineData::default();
    for &raw in scripts {
        if raw.contains("\"videoDetails\"") {
            if let Some(vd) = json_object_after(raw, "videoDetails", 65_536) {
                if data.title.is_none() {
                    data.title = json_str_field(vd, "title").map(|s| s.chars().take(300).collect());
                }
                if data.channel.is_none() {
                    data.channel = json_str_field(vd, "author").map(|s| s.chars().take(300).collect());
                }
                if data.duration.is_none() {
                    data.duration = json_u64_field(vd, "lengthSeconds").and_then(format_seconds);
                }
                if data.views.is_none() {
                    data.views = json_u64_field(vd, "viewCount");
                }
                if data.description.is_none() {
                    data.description = json_str_field(vd, "shortDescription").map(|s| s.chars().take(2_000).collect());
                }
                if data.keywords.is_empty() {
                    data.keywords = json_str_array_field(vd, "keywords", 30);
                }
            }
        }
        if data.likes.is_none() && (raw.contains("ytInitialData") || raw.contains("\"likeCount\"") || raw.contains("likeButtonViewModel")) {
            data.likes = json_u64_field(raw, "likeCount").or_else(|| {
                for marker in ["like this video along with ", "lik denne videoen sammen med "] {
                    if let Some(pos) = raw.find(marker) {
                        let tail = &raw[pos + marker.len()..];
                        let end = tail.find('"').unwrap_or_else(|| floor_char_boundary(tail, 40));
                        if let Some(n) = parse_count(&tail[..end]) {
                            return Some(n);
                        }
                    }
                }
                None
            });
        }
    }
    data
}

fn youtube_inline_data(doc: &Document) -> YtInlineData {
    let Ok(list) = doc.query_selector_all("script") else {
        return YtInlineData::default();
    };
    let mut buf = Vec::new();
    for i in 0..list.length() {
        let Some(el) = list.get(i).and_then(|n| n.dyn_into::<Element>().ok()) else { continue };
        if el.has_attribute("src") {
            continue;
        }
        let Some(txt) = el.text_content() else { continue };
        if txt.contains("ytInitialPlayerResponse") || txt.contains("ytInitialData") || txt.contains("\"videoDetails\"") {
            buf.push(txt);
        }
    }
    let refs: Vec<&str> = buf.iter().map(String::as_str).collect();
    parse_yt_initial_scripts(&refs)
}

fn youtube_progress(doc: &Document) -> (Option<f32>, Option<String>) {
    let mut prog = None;
    let mut dur_str = None;
    if let Ok(Some(v)) = doc.query_selector("#movie_player video").or_else(|_| doc.query_selector("video")) {
        let cur = Reflect::get(&v, &JsValue::from_str("currentTime")).ok().and_then(|x| x.as_f64());
        let dur = Reflect::get(&v, &JsValue::from_str("duration")).ok().and_then(|x| x.as_f64());
        if let Some(d) = dur.filter(|d| d.is_finite() && *d > 0.0) {
            dur_str = format_duration(d);
            if let Some(c) = cur.filter(|c| c.is_finite() && *c > 0.0) {
                prog = Some((c / d).clamp(0.0, 1.0) as f32);
            }
        }
    }
    if prog.is_none() {
        if let Ok(Some(bar)) = doc.query_selector(".ytp-progress-bar") {
            let now = bar.get_attribute("aria-valuenow").and_then(|s| s.parse::<f64>().ok());
            let max = bar.get_attribute("aria-valuemax").and_then(|s| s.parse::<f64>().ok());
            if let (Some(n), Some(m)) = (now, max) {
                if n.is_finite() && m.is_finite() && m > 0.0 && n > 0.0 {
                    prog = Some((n / m).clamp(0.0, 1.0) as f32);
                }
            }
        }
    }
    (prog, dur_str)
}

fn walk(root: Node, page: &mut Page) {
    let mut stack = vec![root];
    let mut nodes = 0usize;
    while let Some(n) = stack.pop() {
        nodes += 1;
        if nodes > MAX_NODES || page.text.len() >= MAX_CHARS {
            break;
        }
        match n.node_type() {
            Node::TEXT_NODE => {
                if let Some(v) = n.node_value() {
                    let t = v.trim();
                    if !t.is_empty() {
                        if !page.text.is_empty() && !page.text.ends_with([' ', '\n']) {
                            page.text.push(' ');
                        }
                        page.text.push_str(t);
                    }
                }
            }
            Node::ELEMENT_NODE | Node::DOCUMENT_FRAGMENT_NODE => {
                if let Some(el) = n.dyn_ref::<Element>() {
                    if skip(el) {
                        continue;
                    }
                    let tag = el.tag_name().to_ascii_uppercase();
                    if matches!(tag.as_str(), "H1" | "H2" | "H3") && page.headings.len() < MAX_HEADINGS {
                        let h = el.text_content().unwrap_or_default();
                        let h = h.split_whitespace().collect::<Vec<_>>().join(" ");
                        if !h.is_empty() {
                            page.headings.push(h.chars().take(300).collect());
                        }
                    }
                    if !page.text.ends_with('\n') {
                        page.text.push('\n');
                    }
                    if let Some(sr) = el.shadow_root() {
                        stack.push(sr.into());
                    }
                }
                let kids = n.child_nodes();
                for i in (0..kids.length()).rev() {
                    if let Some(k) = kids.get(i) {
                        stack.push(k);
                    }
                }
            }
            _ => {}
        }
    }
    if page.text.len() > MAX_CHARS {
        let mut cut = MAX_CHARS;
        while !page.text.is_char_boundary(cut) {
            cut -= 1;
        }
        page.text.truncate(cut);
    }
}

fn extract(doc: &Document) -> Page {
    let mut page = Page {
        sensitive: false,
        title: doc.title(),
        text: String::new(),
        channel: None,
        description: None,
        duration: None,
        progress: None,
        views: None,
        likes: None,
        headings: Vec::new(),
    };
    if is_sensitive(doc) {
        page.sensitive = true;
        return page;
    }
    if is_youtube() {
        let mut dom_title = false;
        page.channel = text_of(doc, &[
            "ytd-watch-metadata ytd-channel-name a",
            "#owner #channel-name a",
            "ytd-video-owner-renderer ytd-channel-name",
            "#channel-header ytd-channel-name #text",
            "yt-page-header-renderer h1",
        ])
        .or_else(|| {
            doc.query_selector("span[itemprop=author] link[itemprop=name]")
                .ok()
                .flatten()
                .and_then(|e| e.get_attribute("content"))
        });
        if let Some(t) = text_of(doc, &["ytd-watch-metadata h1", "h1.ytd-watch-metadata"]) {
            page.title = t;
            dom_title = true;
        }
        // "0:00" until the player has loaded the video: not a length.
        page.duration = text_of(doc, &[".ytp-time-duration"]).filter(|d| d.chars().any(|c| c.is_ascii_digit() && c != '0'));
        let (prog, dur_fallback) = youtube_progress(doc);
        page.progress = prog;
        if page.duration.is_none() {
            page.duration = dur_fallback;
        }
        let (views, likes) = youtube_stats(doc);
        page.views = views;
        page.likes = likes;
        page.description = meta(doc, &["meta[name=description]", "meta[property='og:description']"]);

        let inline = if is_youtube_watch()
            && (!dom_title
                || page.channel.is_none()
                || page.duration.is_none()
                || page.views.is_none()
                || page.likes.is_none()
                || page.description.is_none())
        {
            Some(youtube_inline_data(doc))
        } else {
            None
        };
        if let Some(ref yt) = inline {
            if !dom_title {
                if let Some(t) = &yt.title {
                    page.title = t.clone();
                }
            }
            if page.channel.is_none() {
                page.channel = yt.channel.clone();
            }
            if page.duration.is_none() {
                page.duration = yt.duration.clone();
            }
            if page.views.is_none() {
                page.views = yt.views;
            }
            if page.likes.is_none() {
                page.likes = yt.likes;
            }
            if page.description.is_none() {
                page.description = yt.description.clone();
            }
        }
        if let Some(body) = doc.body() {
            walk(body.into(), &mut page);
        }
        if let Some(yt) = inline {
            for extra in [yt.title.as_deref(), yt.channel.as_deref(), yt.description.as_deref()].into_iter().flatten() {
                let trimmed = extra.trim();
                if !trimmed.is_empty() && !page.text.contains(trimmed) && page.text.len() < MAX_CHARS {
                    if !page.text.is_empty() && !page.text.ends_with('\n') {
                        page.text.push('\n');
                    }
                    page.text.push_str(trimmed);
                }
            }
            if !yt.keywords.is_empty() && page.text.len() < MAX_CHARS {
                if !page.text.is_empty() && !page.text.ends_with('\n') {
                    page.text.push('\n');
                }
                page.text.push_str(&yt.keywords.join(" "));
            }
            if page.text.len() > MAX_CHARS {
                let mut cut = MAX_CHARS;
                while !page.text.is_char_boundary(cut) {
                    cut -= 1;
                }
                page.text.truncate(cut);
            }
        }
        return page;
    } else {
        page.channel = meta(doc, &["meta[name=author]", "meta[property='article:author']", "meta[name='twitter:creator']"]);
    }
    page.description = meta(doc, &["meta[name=description]", "meta[property='og:description']"]);
    if let Some(body) = doc.body() {
        walk(body.into(), &mut page);
    }
    page
}

fn send_page(page: Page, force: bool) {
    let href = window().location().href().unwrap_or_default();
    let mut h = 0xcbf29ce484222325u64;
    for s in [&href, &page.title, &page.text] {
        fnv(&mut h, s);
    }
    fnv(&mut h, if page.sensitive { "1" } else { "0" });
    for s in [&page.channel, &page.description, &page.duration].into_iter().flatten() {
        fnv(&mut h, s);
    }
    if let Some(p) = page.progress {
        fnv(&mut h, &((p * 50.0).round() as u32).to_string());
    }
    for n in [page.views, page.likes].into_iter().flatten() {
        fnv(&mut h, &n.to_string());
    }
    let unchanged = ST.with(|st| {
        let mut st = st.borrow_mut();
        let same = st.last_hash == h && !force;
        if !same {
            st.last_hash = h;
            st.last_sent = now();
        }
        same
    });
    if unchanged {
        return;
    }
    let msg = Object::new();
    set(&msg, "type", "page");
    set(&msg, "sensitive", page.sensitive);
    if !page.sensitive {
        set(&msg, "title", page.title.as_str());
        set(&msg, "text", page.text.as_str());
        let extras = Object::new();
        if let Some(c) = &page.channel {
            set(&extras, "channel", c.as_str());
        }
        if let Some(d) = &page.description {
            set(&extras, "description", d.as_str());
        }
        if let Some(d) = &page.duration {
            set(&extras, "duration", d.as_str());
        }
        if let Some(p) = page.progress {
            set(&extras, "progress", JsValue::from_f64(p as f64));
        }
        if let Some(v) = page.views {
            set(&extras, "views", JsValue::from_f64(v as f64));
        }
        if let Some(l) = page.likes {
            set(&extras, "likes", JsValue::from_f64(l as f64));
        }
        let hs = Array::new();
        for x in &page.headings {
            hs.push(&JsValue::from_str(x));
        }
        set(&extras, "headings", hs);
        set(&msg, "extras", extras);
    }
    // The extension may have been reloaded (context invalidated): ignore.
    if let Ok(p) = send_message(&msg) {
        NOOP.with(|f| {
            let _ = p.catch(f);
        });
    }
}

fn run(force: bool) {
    let doc = match window().document() {
        Some(d) => d,
        None => return,
    };
    send_page(extract(&doc), force);
}

fn try_fast_hidden_run() -> bool {
    let Some(doc) = window().document() else { return false };
    let page = extract(&doc);
    let ready = page.sensitive
        || page.text.trim().len() >= 20
        || (is_youtube_watch()
            && (page.views.is_some() || page.channel.is_some() || page.description.is_some()))
        || doc.ready_state() == "complete";
    if ready {
        send_page(page, false);
    }
    ready
}

/// Runs an extraction soon, respecting the minimum interval.
fn schedule(delay: i32, force: bool) {
    let go = ST.with(|st| {
        let mut st = st.borrow_mut();
        if st.scheduled || st.stopped {
            return false;
        }
        st.scheduled = true;
        true
    });
    if !go {
        return;
    }
    later(delay, move || {
        let wait = ST.with(|st| {
            let mut st = st.borrow_mut();
            st.scheduled = false;
            let since = now() - st.last_sent;
            if st.last_sent > 0.0 && since < MIN_INTERVAL_MS && !force { (MIN_INTERVAL_MS - since) as i32 } else { 0 }
        });
        if wait > 0 {
            schedule(wait, force);
        } else {
            run(force);
        }
    });
}

fn navigated() {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        st.started = now();
        st.mutation_runs = 0;
    });
    watch();
    schedule(AFTER_NAV_MS, false);
}

#[wasm_bindgen]
pub fn content_main() {
    let w = window();
    // Top frame only (also guaranteed by how the script is registered).
    if let Ok(Some(top)) = w.top() {
        if !Object::is(&top, &w) {
            return;
        }
    }
    ST.with(|st| st.borrow_mut().started = now());
    if w.document().is_some_and(|d| d.hidden()) {
        if !try_fast_hidden_run() {
            schedule(FIRST_RUN_MS, false);
        }
    } else {
        schedule(FIRST_RUN_MS, false);
    }

    // From the service worker: re-read after an in-page navigation, or
    // "check" right before a screenshot (is a card or one-time-code field showing?).
    let cb = Closure::<dyn FnMut(JsValue, JsValue, JsValue) -> JsValue>::new(|msg: JsValue, _sender: JsValue, respond: JsValue| {
        match get(&msg, "type").as_string().as_deref() {
            Some("check") => {
                let sensitive = window().document().is_none_or(|d| is_sensitive(&d));
                let answer = Object::new();
                set(&answer, "type", "checked");
                set(&answer, "sensitive", sensitive);
                set(&answer, "href", window().location().href().unwrap_or_default().as_str());
                if let Some(c) = player_crop() {
                    let a = Array::new();
                    for v in c {
                        a.push(&JsValue::from(v));
                    }
                    set(&answer, "crop", a);
                }
                if let Some(f) = respond.dyn_ref::<Function>() {
                    let _ = f.call1(&JsValue::NULL, &answer);
                }
            }
            Some("extract") => {
                if get(&msg, "force").as_bool() == Some(true) {
                    ST.with(|st| st.borrow_mut().last_hash = 0);
                    run(true);
                } else {
                    navigated();
                }
            }
            Some("stop") => {
                ST.with(|st| st.borrow_mut().stopped = true);
                unwatch();
            }
            _ => {}
        }
        JsValue::FALSE // answered synchronously (or not at all)
    });
    on_message(cb.as_ref().unchecked_ref());
    cb.forget();

    if let Some(doc) = w.document() {
        // YouTube's own "page changed" event.
        let nav = Closure::<dyn FnMut()>::new(navigated);
        let _ = doc.add_event_listener_with_callback("yt-navigate-finish", nav.as_ref().unchecked_ref());
        nav.forget();

        // Lazy-loaded content (comments, infinite lists): a few re-reads in
        // the first minute after a load or navigation, then stop listening
        // to changes so a playing video or a ticking clock costs nothing.
        let obs_cb = Closure::<dyn FnMut()>::new(|| {
            enum Next {
                Run,
                Wait,
                Stop,
            }
            let next = ST.with(|st| {
                let mut st = st.borrow_mut();
                if st.stopped || now() - st.started > MUTATION_WINDOW_MS || st.mutation_runs >= MAX_MUTATION_RUNS {
                    return Next::Stop;
                }
                if st.scheduled {
                    return Next::Wait;
                }
                st.mutation_runs += 1;
                Next::Run
            });
            match next {
                Next::Run => schedule(MUTATION_DEBOUNCE_MS, false),
                Next::Wait => {}
                Next::Stop => unwatch(),
            }
        });
        if let Ok(obs) = web_sys::MutationObserver::new(obs_cb.as_ref().unchecked_ref()) {
            OBS.with(|o| *o.borrow_mut() = Some(obs));
            watch();
        }
        obs_cb.forget();
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_count, parse_yt_initial_scripts};

    #[test]
    fn parses_youtube_counts_english_and_norwegian() {
        assert_eq!(parse_count("1,234,567 views • Dec 2, 2026"), Some(1_234_567));
        assert_eq!(parse_count("832\u{00A0}145 visninger • 2. des. 2026"), Some(832_145));
        assert_eq!(parse_count("1.2M views"), Some(1_200_000));
        assert_eq!(parse_count("1,2 mill. visninger"), Some(1_200_000));
        assert_eq!(parse_count("48.5K"), Some(48_500));
        assert_eq!(parse_count("48,5 k"), Some(48_500));
        assert_eq!(parse_count("like this video along with 48,231 other people"), Some(48_231));
        assert_eq!(parse_count("lik denne videoen sammen med 48 231 andre"), Some(48_231));
        assert_eq!(parse_count("2.1B views"), Some(2_100_000_000));
        assert_eq!(parse_count("No views"), None);
    }

    #[test]
    fn parses_yt_inline_initial_scripts() {
        let player = r#"var ytInitialPlayerResponse = {"responseContext":{},"videoDetails":{"videoId":"abc","title":"Rust \u0026 \"GTK4\" Speedrun","lengthSeconds":"3725","keywords":["rust","gtk4","wayland"],"shortDescription":"First line\nSecond line","viewCount":"1240500","author":"GUI Craft"}};"#;
        let initial = r#"var ytInitialData = {"contents":{},"factoid":[{"likeCount":48231}]};"#;
        let parsed = parse_yt_initial_scripts(&[player, initial]);
        assert_eq!(parsed.title.as_deref(), Some("Rust & \"GTK4\" Speedrun"));
        assert_eq!(parsed.channel.as_deref(), Some("GUI Craft"));
        assert_eq!(parsed.duration.as_deref(), Some("1:02:05"));
        assert_eq!(parsed.views, Some(1_240_500));
        assert_eq!(parsed.likes, Some(48_231));
        assert_eq!(parsed.description.as_deref(), Some("First line\nSecond line"));
        assert_eq!(parsed.keywords, vec!["rust", "gtk4", "wayland"]);

        let short_player = r#"var ytInitialPlayerResponse = {"videoDetails":{"title":"Short","lengthSeconds":"95","viewCount":"42","author":"Chan"}};"#;
        let label_initial = r#"var ytInitialData = {"accessibilityData":{"label":"like this video along with 1,234 other people"}};"#;
        let parsed2 = parse_yt_initial_scripts(&[short_player, label_initial]);
        assert_eq!(parsed2.duration.as_deref(), Some("1:35"));
        assert_eq!(parsed2.likes, Some(1_234));
    }

    #[test]
    fn adversarial_yt_video_details_multibyte_utf8_at_64k_boundary_no_panic() {
        let prefix = r#"var ytInitialPlayerResponse = {"videoDetails":{"title":"ok","shortDescription":""#;
        let open_brace = prefix.find(r#"{"title""#).unwrap();
        let pad_len = 65_536 - (prefix.len() - open_brace) - 1;
        let script = format!("{prefix}{}ø{}\" }};", "a".repeat(pad_len), "b".repeat(16));
        let parsed = parse_yt_initial_scripts(&[&script]);
        assert_eq!(parsed.title.as_deref(), Some("ok"));
    }

    #[test]
    fn adversarial_yt_like_marker_multibyte_utf8_at_40_boundary_no_panic() {
        let script = format!("var ytInitialData = {{like this video along with {}øøø}};", "a".repeat(39));
        let _ = parse_yt_initial_scripts(&[&script]);
    }
}
