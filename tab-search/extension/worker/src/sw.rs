//! Only tabs in normal browser windows are tab search's business. Chrome
//! app windows (ChatGPT, Grok, Claude, Gemini … installed as apps, which
//! the AI Launcher handles) are ignored completely: not reported, not
//! screenshotted, their page text dropped. User decision 2026-11-01.
//! Positive check: a tab counts only if its window is KNOWN to be normal
//! (windows are observed with all window types; Chrome's default filter
//! would hide app windows).
//!
//! Network: the only request is YouTube's cover image for a video tab that
//! has no screenshot yet (CSP `connect-src https://i.ytimg.com`, video ID
//! only, no cookies, no referrer). User asked for it 2026-11-01.
//!
//! The service worker. All listeners are registered synchronously in
//! `main` (Manifest V3 requirement: a woken worker must have its listeners
//! in place before the first event is delivered).

use crate::chrome::*;
use js_sys::{Array, Function, Promise, Uint8Array};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use tab_search_proto::{CARD_H, CARD_W, Extras, Reply, Request, THUMB_SCALE, TabInfo, YT_CARD_H, policy};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};

const HOST: &str = "local.tab_search";
const SCRIPT_ID: &str = "tab-search";
const QUIET_SCRIPT_ID: &str = "tab-search-quiet";
const SCAN_SCRIPT_ID: &str = "tab-search-scan";
const SCAN_RELOAD_WORKERS: usize = 6;
const SCAN_LOADED_WORKERS: usize = 12;
const NOT_RUNNING: &str = r#"{"type":"error","code":"daemon_not_running"}"#;
const CAPTURE_EVERY_MS: f64 = 10_000.0;
const MAX_TEXT_CHARS: usize = 200_000;
const MAX_HEADINGS: usize = 60;

#[derive(Default)]
struct Sw {
    port: Option<JsValue>,
    /// One entry per request sent, answered in order by the daemon.
    pending: VecDeque<Option<Function>>,
    deny: Vec<String>,
    paused: bool,
    youtube_covers: bool,
    policy_known: bool,
    synced: bool,
    host_perm: bool,
    injected: bool,
    last_capture: HashMap<i64, f64>,
    sensitive: HashSet<i64>,
    /// Normal browser windows. A tab is tab search's business only if its
    /// window is known to be one of these (app windows = AI apps, popups,
    /// devtools are not). Positive check: unknown means no.
    normal_windows: HashSet<i64>,
    /// Windows known not to be normal (app, popup, devtools…).
    other_windows: HashSet<i64>,
    /// Outer height of each normal window (for TabInfo::content_top).
    win_height: HashMap<i64, f64>,
    /// Tabs reported to the daemon (so a tab that leaves for an app window
    /// is closed there, without chatter for tabs we never reported).
    reported: HashSet<i64>,
    covers_running: bool,
    covers_scheduled: bool,
    capture_gen: u64,
    retry_ms: i32,
    retry_pending: bool,
    /// Generation counter for background quiet scans (bumped on cancel/restart).
    scan_gen: u64,
    scan_active: bool,
    scanning_tabs: HashSet<i64>,
    scan_received: HashSet<i64>,
    scan_waiters: HashMap<i64, (u64, Function)>,
    waiter_seq: u64,
    scan_done: u32,
    scan_total: u32,
}

thread_local! {
    static S: RefCell<Sw> = RefCell::new(Sw { retry_ms: 2_000, youtube_covers: true, ..Default::default() });
}

fn with<R>(f: impl FnOnce(&mut Sw) -> R) -> R {
    S.with(|s| f(&mut s.borrow_mut()))
}

fn allowed(url: &str) -> bool {
    with(|s| s.policy_known && policy::url_allowed(&s.deny, url))
}

fn is_ours(window_id: i64) -> bool {
    with(|s| s.normal_windows.contains(&window_id))
}

/// Every window type: Chrome's default filter is ['normal', 'popup'], which
/// would hide app windows from us.
fn all_window_types() -> JsValue {
    obj(&[("windowTypes", strs(&["normal", "popup", "panel", "app", "devtools"]))])
}

fn note_window(w: &JsValue) {
    let (Some(id), Some(kind)) = (num_of(w, "id"), str_of(w, "type")) else { return };
    with(|s| {
        let id = id as i64;
        if let Some(h) = num_of(w, "height") {
            s.win_height.insert(id, h);
        }
        if kind == "normal" {
            s.other_windows.remove(&id);
            s.normal_windows.insert(id);
        } else {
            s.normal_windows.remove(&id);
            s.other_windows.insert(id);
        }
    });
}

async fn load_windows() {
    if let Ok(all) = acall(&["windows"], "getAll", &[&all_window_types()]).await {
        for w in Array::from(&all).iter() {
            note_window(&w);
        }
    }
}

fn tab_info(t: &JsValue) -> Option<TabInfo> {
    let url = str_of(t, "url").or_else(|| str_of(t, "pendingUrl"))?;
    Some(TabInfo {
        tab_id: num_of(t, "id")? as i64,
        window_id: num_of(t, "windowId")? as i64,
        url,
        title: str_of(t, "title").unwrap_or_default(),
        active: bool_of(t, "active"),
        discarded: bool_of(t, "discarded"),
        last_accessed: num_of(t, "lastAccessed").unwrap_or(0.0),
        incognito: bool_of(t, "incognito"),
        audible: bool_of(t, "audible"),
        muted: bool_of(&get(t, "mutedInfo"), "muted"),
        content_top: match (num_of(t, "windowId").and_then(|w| with(|s| s.win_height.get(&(w as i64)).copied())), num_of(t, "height")) {
            (Some(wh), Some(th)) if wh > th => wh - th,
            _ => 0.0,
        },
    })
}

fn respond(cb: &Function, s: &str) {
    let _ = cb.call1(&JsValue::NULL, &JsValue::from_str(s));
}

// ------------------------------------------------------------- the port

fn connect() {
    if with(|s| s.port.is_some()) {
        return;
    }
    let Ok(port) = call(&["runtime"], "connectNative", &[&JsValue::from_str(HOST)]) else {
        schedule_retry();
        return;
    };
    listen_on(&get(&port, "onMessage"), |msg, _, _| {
        on_port_message(&msg);
        JsValue::UNDEFINED
    });
    listen_on(&get(&port, "onDisconnect"), |_, _, _| {
        on_disconnect();
        JsValue::UNDEFINED
    });
    with(|s| {
        s.port = Some(port);
        s.synced = false;
    });
}

fn on_disconnect() {
    let pending: Vec<Option<Function>> = with(|s| {
        s.port = None;
        s.synced = false;
        s.scan_gen += 1;
        s.scan_active = false;
        s.scanning_tabs.clear();
        s.pending.drain(..).collect()
    });
    wake_all_scan_waiters();
    spawn_local(unregister_scan_scripts());
    for cb in pending.into_iter().flatten() {
        respond(&cb, NOT_RUNNING);
    }
    schedule_retry();
}

/// Reconnect with backoff (2 s … 60 s) while the worker is alive; when it is
/// stopped, the next browser event starts it again and reconnects.
fn schedule_retry() {
    let ms = with(|s| {
        if s.retry_pending {
            return None;
        }
        s.retry_pending = true;
        let ms = s.retry_ms;
        s.retry_ms = (s.retry_ms * 2).min(60_000);
        Some(ms)
    });
    if let Some(ms) = ms {
        later(ms, || {
            with(|s| s.retry_pending = false);
            connect();
        });
    }
}

fn post(req: &Request, cb: Option<Function>) {
    connect();
    let port = with(|s| s.port.clone());
    let sent = port.is_some_and(|p| call_on(&p, "postMessage", &[&to_js(req)]).is_ok());
    if sent {
        with(|s| s.pending.push_back(cb));
    } else if let Some(cb) = cb {
        respond(&cb, NOT_RUNNING);
    }
}

/// Sends a request and waits for its reply.
async fn request(req: Request) -> Option<Reply> {
    let p = Promise::new(&mut |resolve, _reject| post(&req, Some(resolve)));
    let v = JsFuture::from(p).await.ok()?;
    serde_json::from_str(&v.as_string()?).ok()
}

fn on_port_message(msg: &JsValue) {
    let Some(text) = json_of(msg) else { return };
    let Ok(reply) = serde_json::from_str::<Reply>(&text) else { return };
    match reply {
        Reply::Welcome { .. } => {}
        Reply::Policy { deny, paused, youtube_covers } => {
            with(|s| {
                if s.deny != deny {
                    s.injected = false;
                }
                s.deny = deny;
                s.paused = paused;
                s.youtube_covers = youtube_covers;
                s.policy_known = true;
                s.retry_ms = 2_000;
                s.synced = true;
            });
            spawn_local(ensure_content_scripts());
            spawn_local(sync_tabs());
        }
        Reply::ActivateTab { tab_id, window_id } => spawn_local(activate(tab_id, window_id)),
        Reply::CloseTab { tab_id } => spawn_local(close_tab(tab_id)),
        Reply::CloseTabs { tab_ids } => spawn_local(close_tabs(tab_ids)),
        Reply::SetMuted { tab_id, muted } => spawn_local(set_muted(tab_id, muted)),
        Reply::PauseAllMedia => spawn_local(pause_all_media()),
        Reply::GatherTabs { tab_ids } => spawn_local(gather(tab_ids)),
        Reply::ReadUnreadTabs { tab_ids } => start_read_unread(tab_ids),
        Reply::CancelRead => {
            with(|s| {
                s.scan_gen += 1;
                s.scan_active = false;
                s.scanning_tabs.clear();
            });
            wake_all_scan_waiters();
            spawn_local(unregister_scan_scripts());
            post(&Request::ScanProgress { active: false, done: 0, total: 0 }, None);
        }
        Reply::Error { code } if code == "daemon_not_running" || code == "daemon_gone" => {}
        _ => {
            if let Some(Some(cb)) = with(|s| s.pending.pop_front()) {
                respond(&cb, &text);
            }
        }
    }
}

// ------------------------------------------------------------- tabs

async fn sync_tabs() {
    load_windows().await;
    // Normal browser windows only: AI apps in app windows are left alone.
    let q = obj(&[("windowType", "normal".into())]);
    let Ok(all) = acall(&["tabs"], "query", &[&q]).await else { return };
    let tabs: Vec<TabInfo> = Array::from(&all)
        .iter()
        .filter_map(|t| tab_info(&t))
        .filter(|t| !t.incognito && allowed(&t.url) && is_ours(t.window_id))
        .collect();
    with(|s| s.reported = tabs.iter().map(|t| t.tab_id).collect());
    post(&Request::Tabs { tabs }, None);
    schedule_covers();
    // Pages the daemon has no text for (e.g. first run): ask them to send.
    if let Some(Reply::Missing { no_text, .. }) = request(Request::Missing).await {
        for (tab_id, _) in no_text {
            let msg = obj(&[("type", "extract".into()), ("force", true.into())]);
            let _ = acall(&["tabs"], "sendMessage", &[&JsValue::from(tab_id as f64), &msg]).await;
        }
    }
}

fn report_tab(t: &JsValue) {
    if !with(|s| s.synced) {
        return;
    }
    let Some(info) = tab_info(t) else { return };
    let tab_id = info.tab_id;
    let window_id = info.window_id;
    if !info.incognito && with(|s| !s.normal_windows.contains(&window_id) && !s.other_windows.contains(&window_id)) {
        // A window we haven't heard of yet (a tab event can arrive before
        // windows.onCreated): look it up before deciding, so a tab moved
        // into a new normal window isn't mistaken for one that left.
        spawn_local(async move {
            let w = acall(&["windows"], "get", &[&JsValue::from(window_id as f64), &all_window_types()]).await;
            match w {
                Ok(w) => note_window(&w),
                Err(_) => {
                    with(|s| s.other_windows.insert(window_id));
                }
            }
            if let Some(t) = tab_now(tab_id).await {
                if num_of(&t, "windowId") == Some(window_id as f64) {
                    report_tab(&t);
                }
            }
        });
        return;
    }
    if info.incognito || !is_ours(window_id) {
        // Not ours (an AI app window…). If it was before (moved into an app
        // window), the daemon forgets it.
        if with(|s| s.reported.remove(&tab_id)) {
            post(&Request::TabClosed { tab_id, window_closing: false }, None);
        }
        return;
    }
    if allowed(&info.url) {
        with(|s| s.reported.insert(tab_id));
        post(&Request::TabUpdated { tab: info }, None);
    } else {
        with(|s| s.reported.remove(&tab_id));
        // Navigated somewhere we don't index: the daemon forgets the tab.
        post(&Request::TabClosed { tab_id: info.tab_id, window_closing: false }, None);
    }
}

async fn activate(tab_id: i64, window_id: i64) {
    let _ = acall(&["tabs"], "update", &[&JsValue::from(tab_id as f64), &obj(&[("active", true.into())])]).await;
    let _ = acall(&["windows"], "update", &[&JsValue::from(window_id as f64), &obj(&[("focused", true.into())])]).await;
}

async fn close_tab(tab_id: i64) {
    let Some(t) = tab_now(tab_id).await else { return };
    let Some(w) = num_of(&t, "windowId") else { return };
    if !bool_of(&t, "incognito") && is_ours(w as i64) {
        let _ = acall(&["tabs"], "remove", &[&JsValue::from(tab_id as f64)]).await;
    }
}

async fn close_tabs(tab_ids: Vec<i64>) {
    let ids = Array::new();
    for tab_id in tab_ids {
        let Some(t) = tab_now(tab_id).await else { continue };
        let Some(w) = num_of(&t, "windowId") else { continue };
        if !bool_of(&t, "incognito") && is_ours(w as i64) {
            ids.push(&JsValue::from(tab_id as f64));
        }
    }
    if ids.length() > 0 {
        let _ = acall(&["tabs"], "remove", &[&ids]).await;
    }
}

async fn set_muted(tab_id: i64, muted: bool) {
    let Some(t) = tab_now(tab_id).await else { return };
    let Some(w) = num_of(&t, "windowId") else { return };
    if !bool_of(&t, "incognito") && is_ours(w as i64) {
        let _ = acall(&["tabs"], "update", &[&JsValue::from(tab_id as f64), &obj(&[("muted", muted.into())])]).await;
    }
}

async fn pause_all_media() {
    load_windows().await;
    let q = obj(&[("windowType", "normal".into())]);
    let Ok(all) = acall(&["tabs"], "query", &[&q]).await else { return };
    let deny = with(|s| s.deny.clone());
    for t in Array::from(&all).iter() {
        let (Some(id), Some(w), Some(url)) = (num_of(&t, "id"), num_of(&t, "windowId"), str_of(&t, "url")) else {
            continue;
        };
        if bool_of(&t, "incognito") || bool_of(&t, "discarded") || !is_ours(w as i64) || !policy::url_allowed(&deny, &url) {
            continue;
        }
        let tab_id = id as i64;
        spawn_local(async move {
            let target = obj(&[
                ("target", obj(&[("tabId", JsValue::from(tab_id as f64)), ("allFrames", true.into())])),
                ("files", strs(&["pause.js"])),
                ("world", "MAIN".into()),
                ("injectImmediately", true.into()),
            ]);
            let _ = acall(&["scripting"], "executeScript", &[&target]).await;
        });
    }
}

/// Moves the tabs into one new window, in the given order (best match
/// first, active), pinned tabs staying pinned; the window opens maximized if
/// the first tab's window was. Only tabs in normal browser windows move: AI
/// app windows are never touched. If the tabs already are exactly one
/// window, that window is just shown.
async fn gather(tab_ids: Vec<i64>) {
    let mut tabs: Vec<(i64, i64, bool)> = Vec::new(); // (tab, window, pinned)
    for id in tab_ids {
        if let Some(t) = tab_now(id).await {
            let (Some(tab), Some(win)) = (num_of(&t, "id"), num_of(&t, "windowId")) else { continue };
            if !bool_of(&t, "incognito") && is_ours(win as i64) {
                tabs.push((tab as i64, win as i64, bool_of(&t, "pinned")));
            }
        }
    }
    let Some(&(first, first_win, first_pinned)) = tabs.first() else { return };
    if tabs.len() == 1 {
        return activate(first, first_win).await;
    }
    // Already gathered (Enter pressed twice): nothing to move.
    if tabs.iter().all(|t| t.1 == first_win) {
        let q = obj(&[("windowId", JsValue::from(first_win as f64))]);
        let in_window = acall(&["tabs"], "query", &[&q]).await.map(|v| Array::from(&v).length() as usize).unwrap_or(0);
        if in_window == tabs.len() {
            return activate(first, first_win).await;
        }
    }
    let maximized = acall(&["windows"], "get", &[&JsValue::from(first_win as f64)])
        .await
        .ok()
        .and_then(|w| str_of(&w, "state"))
        .is_some_and(|st| st == "maximized");
    let mut spec = vec![("tabId", JsValue::from(first as f64)), ("focused", true.into())];
    if maximized {
        spec.push(("state", "maximized".into()));
    }
    let Ok(w) = acall(&["windows"], "create", &[&obj(&spec)]).await else { return };
    let Some(new_win) = num_of(&w, "id") else { return };
    note_window(&w);
    let new_win = new_win as i64;
    let mut pinned_at = 0;
    if first_pinned {
        let _ = acall(&["tabs"], "update", &[&JsValue::from(first as f64), &obj(&[("pinned", true.into())])]).await;
        pinned_at = 1;
    }
    for &(tab, _, pinned) in &tabs[1..] {
        // Pinned tabs go after the other pinned ones, the rest at the end.
        let index = if pinned { pinned_at } else { -1 };
        let spec = obj(&[("windowId", JsValue::from(new_win as f64)), ("index", JsValue::from(index))]);
        if acall(&["tabs"], "move", &[&JsValue::from(tab as f64), &spec]).await.is_ok() && pinned {
            let _ = acall(&["tabs"], "update", &[&JsValue::from(tab as f64), &obj(&[("pinned", true.into())])]).await;
            pinned_at += 1;
        }
    }
    activate(first, new_win).await;
}

// ------------------------------------------------------------- content script

async fn ensure_content_scripts() {
    let perm = acall(&["permissions"], "contains", &[&obj(&[("origins", strs(&["<all_urls>"]))])])
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let (paused, known, deny, synced) = with(|s| {
        s.host_perm = perm;
        (s.paused, s.policy_known, s.deny.clone(), s.synced)
    });
    if synced {
        post(&Request::HostPermission { granted: perm }, None);
    }
    let ids = obj(&[("ids", strs(&[SCRIPT_ID]))]);
    let registered = acall(&["scripting"], "getRegisteredContentScripts", &[&ids])
        .await
        .map(|v| Array::from(&v).length() > 0)
        .unwrap_or(false);
    if !perm || paused || !known {
        if registered {
            let _ = acall(&["scripting"], "unregisterContentScripts", &[&ids]).await;
        }
        return;
    }
    if !with(|s| s.scan_active) {
        unregister_scan_scripts().await;
    }
    let patterns = policy::exclude_patterns(&deny);
    let spec = obj(&[
        ("id", SCRIPT_ID.into()),
        ("js", strs(&["content.js"])),
        ("matches", strs(&["http://*/*", "https://*/*"])),
        ("excludeMatches", patterns.iter().map(|p| JsValue::from_str(p)).collect::<Array>().into()),
        ("runAt", "document_idle".into()),
        ("allFrames", false.into()),
        ("persistAcrossSessions", true.into()),
        ("world", "ISOLATED".into()),
    ]);
    let list: JsValue = Array::of1(&spec).into();
    let method = if registered { "updateContentScripts" } else { "registerContentScripts" };
    let _ = acall(&["scripting"], method, &[&list]).await;

    // Pages that were already open before the script was registered.
    if !with(|s| std::mem::replace(&mut s.injected, true)) {
        load_windows().await;
        let q = obj(&[("url", strs(&["http://*/*", "https://*/*"])), ("windowType", "normal".into())]);
        if let Ok(all) = acall(&["tabs"], "query", &[&q]).await {
            for t in Array::from(&all).iter() {
                let Some(info) = tab_info(&t) else { continue };
                if !is_ours(info.window_id) {
                    continue;
                }
                if info.discarded || info.incognito || str_of(&t, "status").as_deref() != Some("complete") || !allowed(&info.url) {
                    continue;
                }
                let target = obj(&[
                    ("target", obj(&[("tabId", JsValue::from(info.tab_id as f64))])),
                    ("files", strs(&["content.js"])),
                ]);
                let _ = acall(&["scripting"], "executeScript", &[&target]).await;
            }
        }
    }
}

/// A message from a content script. Trust nothing but what Chrome says
/// about the sender (which tab, which frame, which URL).
fn handle_page(msg: &JsValue, sender: &JsValue, tab: &JsValue) {
    if num_of(sender, "frameId") != Some(0.0) || bool_of(tab, "incognito") {
        return;
    }
    let (Some(url), Some(tab_id)) = (str_of(sender, "url"), num_of(tab, "id")) else { return };
    let tab_id = tab_id as i64;
    if !num_of(tab, "windowId").is_some_and(|w| is_ours(w as i64)) {
        return; // not a normal browser window (AI apps etc.): not ours
    }
    if str_of(msg, "type").as_deref() != Some("page") || !allowed(&url) || with(|s| s.paused) {
        return;
    }
    if get(msg, "sensitive").as_bool() == Some(true) {
        with(|s| {
            s.sensitive.insert(tab_id);
            s.scan_received.insert(tab_id);
        });
        wake_scan_waiter(tab_id);
        post(&Request::Sensitive { tab_id, url }, None);
        return;
    }
    with(|s| s.sensitive.remove(&tab_id));
    let cap = |v: Option<String>, n: usize| v.map(|s| s.chars().take(n).collect::<String>());
    let extras_v = get(msg, "extras");
    let headings = get(&extras_v, "headings");
    let headings: Vec<String> = if Array::is_array(&headings) {
        Array::from(&headings).iter().filter_map(|h| h.as_string()).take(MAX_HEADINGS).map(|h| h.chars().take(300).collect()).collect()
    } else {
        Vec::new()
    };
    let count_of = |k: &str| {
        num_of(&extras_v, k)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.round() as u64)
    };
    let extras = Extras {
        channel: cap(str_of(&extras_v, "channel"), 300),
        description: cap(str_of(&extras_v, "description"), 2_000),
        duration: cap(str_of(&extras_v, "duration"), 16),
        progress: num_of(&extras_v, "progress").map(|p| p as f32),
        views: count_of("views"),
        likes: count_of("likes"),
        headings,
    };
    let req = Request::PageText {
        tab_id,
        url,
        title: cap(str_of(msg, "title"), 300).unwrap_or_default(),
        text: cap(str_of(msg, "text"), MAX_TEXT_CHARS).unwrap_or_default(),
        extras,
    };
    post(&req, None);
    with(|s| {
        s.scan_received.insert(tab_id);
    });
    wake_scan_waiter(tab_id);
    if bool_of(tab, "active") {
        if let Some(w) = num_of(tab, "windowId") {
            schedule_capture(tab_id, w as i64, 800);
        }
    }
}

// ------------------------------------------------------------- screenshots

fn schedule_capture(tab_id: i64, window_id: i64, delay: i32) {
    let g = with(|s| {
        if !s.host_perm || s.paused || !s.normal_windows.contains(&window_id) {
            return None;
        }
        s.capture_gen += 1;
        Some(s.capture_gen)
    });
    let Some(g) = g else { return };
    later(delay, move || {
        if with(|s| s.capture_gen) == g {
            spawn_local(async move {
                let _ = capture(tab_id, window_id).await;
            });
        }
    });
}

async fn tab_now(tab_id: i64) -> Option<JsValue> {
    acall(&["tabs"], "get", &[&JsValue::from(tab_id as f64)]).await.ok()
}

async fn capture(tab_id: i64, window_id: i64) -> Result<(), JsValue> {
    let skip = with(|s| {
        s.sensitive.contains(&tab_id) || s.last_capture.get(&tab_id).is_some_and(|t| now() - t < CAPTURE_EVERY_MS)
    });
    if skip {
        return Ok(());
    }
    let Some(t0) = tab_now(tab_id).await else { return Ok(()) };
    let url0 = str_of(&t0, "url").unwrap_or_default();
    if !bool_of(&t0, "active") || str_of(&t0, "status").as_deref() != Some("complete") || !allowed(&url0) {
        return Ok(());
    }
    // Default deny: ask the page itself, right now, whether it shows a
    // card-number or one-time-code field. No answer (no content script, a
    // denied site, an error) means no screenshot.
    let check = obj(&[("type", "check".into())]);
    let answer = acall(&["tabs"], "sendMessage", &[&JsValue::from(tab_id as f64), &check]).await.ok();
    let Some(answer) = answer.filter(|a| str_of(a, "type").as_deref() == Some("checked")) else { return Ok(()) };
    let same_page = str_of(&answer, "href").is_some_and(|h| h.split('#').next() == url0.split('#').next());
    if !same_page {
        return Ok(());
    }
    if bool_of(&answer, "sensitive") {
        with(|s| s.sensitive.insert(tab_id));
        post(&Request::Sensitive { tab_id, url: url0 }, None);
        return Ok(());
    }
    let opts = obj(&[("format", "jpeg".into()), ("quality", 85.into())]);
    let data = acall(&["tabs"], "captureVisibleTab", &[&JsValue::from(window_id as f64), &opts]).await?;
    // Still the same page in front? Otherwise the picture may show another tab.
    let Some(t1) = tab_now(tab_id).await else { return Ok(()) };
    if !bool_of(&t1, "active") || str_of(&t1, "url").as_deref() != Some(url0.as_str()) || with(|s| s.sensitive.contains(&tab_id)) {
        return Ok(());
    }
    let data = data.as_string().unwrap_or_default();
    let Some(bytes) = data.split_once("base64,").and_then(|(_, b)| crate::b64::decode(b)) else { return Ok(()) };

    // A YouTube video page: just the player (the content script says where).
    let crop = get(&answer, "crop");
    let crop = Array::is_array(&crop)
        .then(|| {
            let a = Array::from(&crop);
            let v: Vec<f64> = (0..4).filter_map(|i| a.get(i).as_f64()).filter(|f| f.is_finite() && (0.0..=1.0).contains(f)).collect();
            (v.len() == 4 && v[2] > 0.05 && v[3] > 0.05).then(|| [v[0], v[1], v[2], v[3]])
        })
        .flatten();
    let card_h = if crop.is_some() || youtube_id(&url0).is_some() { YT_CARD_H } else { CARD_H };
    let Some(jpeg) = card_jpeg(&bytes, true, crop, card_h).await? else {
        // A black player (video not drawn yet, or ended): keep what the
        // card has (the video's cover) rather than a black picture.
        return Ok(());
    };
    with(|s| s.last_capture.insert(tab_id, now()));
    post(&Request::Screenshot { tab_id, url: url0, image_base64: crate::b64::encode(&jpeg), fallback: false }, None);
    Ok(())
}

/// Scales an image to cover a card (2× `CARD_W × card_h`) and
/// encodes it as JPEG. `top`: keep the top (a page starts there); otherwise
/// keep the centre (a video cover). `crop`: only this part of the image
/// (fractions x, y, w, h: a video player), centred; None (no picture) if
/// that part is all but black.
async fn card_jpeg(bytes: &[u8], top: bool, crop: Option<[f64; 4]>, card_h: u32) -> Result<Option<Vec<u8>>, JsValue> {
    let parts = Array::of1(&Uint8Array::from(bytes));
    let bag = web_sys::BlobPropertyBag::new();
    bag.set_type("image/jpeg");
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &bag)?;
    let scope: web_sys::WorkerGlobalScope = js_sys::global().unchecked_into();
    let bmp: web_sys::ImageBitmap = JsFuture::from(scope.create_image_bitmap_with_blob(&blob)?).await?.dyn_into()?;
    let (w, h) = (CARD_W * THUMB_SCALE, card_h * THUMB_SCALE);
    let (iw, ih) = (bmp.width() as f64, bmp.height() as f64);
    let (ox, oy, sw, sh) = match crop {
        Some([x, y, cw, ch]) => (x * iw, y * ih, (cw * iw).min(iw - x * iw), (ch * ih).min(ih - y * ih)),
        None => (0.0, 0.0, iw, ih),
    };
    let top = top && crop.is_none();
    let ratio = w as f64 / h as f64;
    let (cw, ch, cx, cy) = if sw / sh > ratio {
        (sh * ratio, sh, ox + (sw - sh * ratio) / 2.0, oy)
    } else {
        let ch = sw / ratio;
        (sw, ch, ox, oy + if top { 0.0 } else { (sh - ch) / 2.0 })
    };
    let canvas = web_sys::OffscreenCanvas::new(w, h)?;
    let ctx: web_sys::OffscreenCanvasRenderingContext2d =
        canvas.get_context("2d")?.ok_or_else(|| JsValue::from_str("no 2d"))?.dyn_into()?;
    ctx.draw_image_with_image_bitmap_and_sw_and_sh_and_dx_and_dy_and_dw_and_dh(&bmp, cx, cy, cw, ch, 0.0, 0.0, w as f64, h as f64)?;
    bmp.close();
    if crop.is_some() && mostly_black(&ctx, w, h)? {
        return Ok(None);
    }
    let enc = web_sys::ImageEncodeOptions::new();
    enc.set_type("image/jpeg");
    enc.set_quality(0.82);
    let out: web_sys::Blob = JsFuture::from(canvas.convert_to_blob_with_options(&enc)?).await?.dyn_into()?;
    let buf = JsFuture::from(out.array_buffer()).await?;
    Ok(Some(Uint8Array::new(&buf).to_vec()))
}

/// True when the picture is all but black (average brightness under ~6%).
fn mostly_black(ctx: &web_sys::OffscreenCanvasRenderingContext2d, w: u32, h: u32) -> Result<bool, JsValue> {
    let px = ctx.get_image_data(0.0, 0.0, w as f64, h as f64)?.data();
    let (mut sum, mut n) = (0u64, 0u64);
    for p in px.chunks_exact(4).step_by(7) {
        sum += (p[0] as u64 * 3 + p[1] as u64 * 6 + p[2] as u64) / 10;
        n += 1;
    }
    Ok(n == 0 || sum / n < 16)
}

// ------------------------------------------------------------- YouTube covers

/// The video ID in a YouTube watch/shorts/youtu.be URL (11 chars of
/// [A-Za-z0-9_-]), nothing else.
fn youtube_id(url: &str) -> Option<String> {
    let host = policy::host_of(url)?;
    let rest = url.split_once("://")?.1;
    let path_q = &rest[rest.find('/')?..];
    let id = if host == "youtu.be" {
        path_q[1..].split(['?', '#', '/']).next()?
    } else if host == "youtube.com" || host.ends_with(".youtube.com") {
        if let Some(r) = path_q.strip_prefix("/shorts/") {
            r.split(['?', '#', '/']).next()?
        } else {
            path_q.split_once('?')?.1.split('#').next()?.split('&').find_map(|kv| kv.strip_prefix("v="))?
        }
    } else {
        return None;
    };
    (id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')).then(|| id.to_string())
}

fn sleep(ms: i32) -> JsFuture {
    JsFuture::from(Promise::new(&mut |resolve, _| later(ms, move || {
        let _ = resolve.call0(&JsValue::NULL);
    })))
}

/// YouTube's cover image for a video, fetched with nothing but the video ID:
/// no cookies, no referrer. hq720 (1280×720) if the video has one, else
/// mqdefault (320×180, no black bars).
async fn youtube_cover(id: &str) -> Option<Vec<u8>> {
    for name in ["hq720.jpg", "mqdefault.jpg"] {
        let url = format!("https://i.ytimg.com/vi/{id}/{name}");
        let init = obj(&[("credentials", "omit".into()), ("referrerPolicy", "no-referrer".into()), ("redirect", "error".into())]);
        let g = js_sys::global();
        let Ok(p) = call_on(&g, "fetch", &[&JsValue::from_str(&url), &init]) else { continue };
        let Ok(resp) = JsFuture::from(Promise::resolve(&p)).await else { continue };
        if !bool_of(&resp, "ok") {
            continue;
        }
        let Ok(buf) = call_on(&resp, "arrayBuffer", &[]) else { continue };
        let Ok(buf) = JsFuture::from(Promise::resolve(&buf)).await else { continue };
        let bytes = Uint8Array::new(&buf).to_vec();
        if bytes.len() < 2_000_000 && bytes.starts_with(&[0xff, 0xd8]) {
            return card_jpeg(&bytes, false, None, YT_CARD_H).await.ok().flatten();
        }
    }
    None
}

/// Gives YouTube tabs that have no screenshot yet the video's cover, without
/// touching the tabs (no switching, nothing plays). One at a time.
async fn fill_youtube_covers() {
    if with(|s| std::mem::replace(&mut s.covers_running, true)) {
        return;
    }
    if !with(|s| s.paused || !s.policy_known || !s.youtube_covers) {
        if let Some(Reply::Missing { no_thumbnail, .. }) = request(Request::Missing).await {
            for (tab_id, url) in no_thumbnail {
                let Some(id) = youtube_id(&url) else { continue };
                if with(|s| s.paused || !s.youtube_covers) {
                    break;
                }
                if let Some(jpeg) = youtube_cover(&id).await {
                    let req = Request::Screenshot { tab_id, url, image_base64: crate::b64::encode(&jpeg), fallback: true };
                    post(&req, None);
                }
                let _ = sleep(250).await;
            }
        }
    }
    with(|s| s.covers_running = false);
}

fn schedule_covers() {
    let go = with(|s| !std::mem::replace(&mut s.covers_scheduled, true));
    if go {
        later(3_000, || {
            with(|s| s.covers_scheduled = false);
            spawn_local(fill_youtube_covers());
        });
    }
}

// ------------------------------------------------------------- silent unread scan

fn wake_scan_waiter(tab_id: i64) {
    let cb = with(|s| s.scan_waiters.remove(&tab_id).map(|(_, f)| f));
    if let Some(f) = cb {
        let _ = f.call0(&JsValue::NULL);
    }
}

fn wake_scan_waiter_if(tab_id: i64, token: u64) {
    let cb = with(|s| {
        if s.scan_waiters.get(&tab_id).is_some_and(|(t, _)| *t == token) {
            s.scan_waiters.remove(&tab_id).map(|(_, f)| f)
        } else {
            None
        }
    });
    if let Some(f) = cb {
        let _ = f.call0(&JsValue::NULL);
    }
}

fn wake_all_scan_waiters() {
    let all: Vec<Function> = with(|s| s.scan_waiters.drain().map(|(_, (_, f))| f).collect());
    for f in all {
        let _ = f.call0(&JsValue::NULL);
    }
}

async fn wait_for_scan(epoch: u64, tab_id: i64, timeout_ms: i32) -> bool {
    if with(|s| s.scan_gen != epoch || s.scan_received.contains(&tab_id)) {
        return true;
    }
    let mut token = 0u64;
    let promise = Promise::new(&mut |resolve, _| {
        let prev = with(|s| {
            s.waiter_seq += 1;
            token = s.waiter_seq;
            s.scan_waiters.insert(tab_id, (token, resolve)).map(|(_, f)| f)
        });
        if let Some(old) = prev {
            let _ = old.call0(&JsValue::NULL);
        }
        later(timeout_ms, move || wake_scan_waiter_if(tab_id, token));
    });
    let _ = JsFuture::from(promise).await;
    with(|s| {
        if s.scan_waiters.get(&tab_id).is_some_and(|(t, _)| *t == token) {
            s.scan_waiters.remove(&tab_id);
        }
        s.scan_gen != epoch || s.scan_received.contains(&tab_id)
    })
}

async fn unregister_scan_scripts() {
    if with(|s| s.scan_active) {
        return;
    }
    let ids = obj(&[("ids", strs(&[QUIET_SCRIPT_ID, SCAN_SCRIPT_ID]))]);
    let _ = acall(&["scripting"], "unregisterContentScripts", &[&ids]).await;
}

async fn register_scan_scripts() {
    let ids = obj(&[("ids", strs(&[QUIET_SCRIPT_ID, SCAN_SCRIPT_ID]))]);
    let _ = acall(&["scripting"], "unregisterContentScripts", &[&ids]).await;
    let deny = with(|s| s.deny.clone());
    let patterns: JsValue = policy::exclude_patterns(&deny).iter().map(|p| JsValue::from_str(p)).collect::<Array>().into();
    let quiet_spec = obj(&[
        ("id", QUIET_SCRIPT_ID.into()),
        ("js", strs(&["quiet.js"])),
        ("matches", strs(&["http://*/*", "https://*/*"])),
        ("excludeMatches", patterns.clone()),
        ("runAt", "document_start".into()),
        ("allFrames", true.into()),
        ("persistAcrossSessions", false.into()),
        ("world", "MAIN".into()),
    ]);
    let scan_spec = obj(&[
        ("id", SCAN_SCRIPT_ID.into()),
        ("js", strs(&["content.js"])),
        ("matches", strs(&["http://*/*", "https://*/*"])),
        ("excludeMatches", patterns),
        ("runAt", "document_end".into()),
        ("allFrames", false.into()),
        ("persistAcrossSessions", false.into()),
        ("world", "ISOLATED".into()),
    ]);
    let list: JsValue = Array::of2(&quiet_spec, &scan_spec).into();
    let _ = acall(&["scripting"], "registerContentScripts", &[&list]).await;
}

async fn run_pool<T: 'static, F, Fut>(concurrency: usize, items: Vec<T>, worker: F)
where
    F: Fn(T) -> Fut + Clone + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let count = items.len().min(concurrency);
    if count == 0 {
        return;
    }
    let queue = Rc::new(RefCell::new(VecDeque::from(items)));
    let rem = Rc::new(Cell::new(count));
    let done_cb: Rc<RefCell<Option<Function>>> = Rc::new(RefCell::new(None));
    let promise = Promise::new(&mut |resolve, _| {
        *done_cb.borrow_mut() = Some(resolve);
    });
    for _ in 0..count {
        let q = queue.clone();
        let r = rem.clone();
        let cb = done_cb.clone();
        let w = worker.clone();
        spawn_local(async move {
            loop {
                let next = q.borrow_mut().pop_front();
                let Some(item) = next else { break };
                w(item).await;
            }
            let left = r.get().saturating_sub(1);
            r.set(left);
            if left == 0 {
                if let Some(resolve) = cb.borrow_mut().take() {
                    let _ = resolve.call0(&JsValue::NULL);
                }
            }
        });
    }
    let _ = JsFuture::from(promise).await;
}

async fn inject_quiet(tab_id: i64) {
    let target = obj(&[
        ("target", obj(&[("tabId", JsValue::from(tab_id as f64)), ("allFrames", true.into())])),
        ("files", strs(&["quiet.js"])),
        ("world", "MAIN".into()),
        ("injectImmediately", true.into()),
    ]);
    let _ = acall(&["scripting"], "executeScript", &[&target]).await;
}

async fn inject_content(tab_id: i64) {
    let target = obj(&[
        ("target", obj(&[("tabId", JsValue::from(tab_id as f64))])),
        ("files", strs(&["content.js"])),
    ]);
    let _ = acall(&["scripting"], "executeScript", &[&target]).await;
}

fn mark_scan_step_done(epoch: u64) {
    let progress = with(|s| {
        if s.scan_gen != epoch {
            return None;
        }
        s.scan_done += 1;
        Some((s.scan_done, s.scan_total))
    });
    if let Some((done, total)) = progress {
        post(&Request::ScanProgress { active: true, done, total }, None);
    }
}

fn start_read_unread(tab_ids: Vec<i64>) {
    if !with(|s| s.host_perm) {
        post(&Request::HostPermission { granted: false }, None);
        post(&Request::ScanProgress { active: false, done: 0, total: 0 }, None);
        return;
    }
    if tab_ids.is_empty() {
        post(&Request::ScanProgress { active: false, done: 0, total: 0 }, None);
        return;
    }
    let total = tab_ids.len() as u32;
    let epoch = with(|s| {
        s.scan_gen += 1;
        s.scan_active = true;
        s.scan_done = 0;
        s.scan_total = total;
        s.scanning_tabs.clear();
        s.scan_received.clear();
        s.scan_gen
    });
    wake_all_scan_waiters();
    post(&Request::ScanProgress { active: true, done: 0, total }, None);
    spawn_local(run_scan(epoch, tab_ids));
}

async fn run_scan(epoch: u64, tab_ids: Vec<i64>) {
    register_scan_scripts().await;
    if with(|s| s.scan_gen != epoch || s.paused) {
        unregister_scan_scripts().await;
        return;
    }

    let mut by_id: HashMap<i64, JsValue> = HashMap::new();
    let q = obj(&[("windowType", "normal".into())]);
    if let Ok(all) = acall(&["tabs"], "query", &[&q]).await {
        for t in Array::from(&all).iter() {
            if let Some(id) = num_of(&t, "id") {
                by_id.insert(id as i64, t);
            }
        }
    }

    let mut loaded = Vec::new();
    let mut unloaded = Vec::new();
    for tab_id in tab_ids {
        let Some(t) = by_id.get(&tab_id) else {
            mark_scan_step_done(epoch);
            continue;
        };
        let url = str_of(t, "url").or_else(|| str_of(t, "pendingUrl")).unwrap_or_default();
        if bool_of(t, "incognito") || !num_of(t, "windowId").is_some_and(|w| is_ours(w as i64)) || !allowed(&url) {
            mark_scan_step_done(epoch);
            continue;
        }
        if !bool_of(t, "discarded") && str_of(t, "status").as_deref() == Some("complete") {
            loaded.push(tab_id);
        } else {
            unloaded.push(tab_id);
        }
    }

    let fallback: Rc<RefCell<Vec<i64>>> = Rc::new(RefCell::new(Vec::new()));
    let fb = fallback.clone();
    run_pool(SCAN_LOADED_WORKERS, loaded, move |tab_id| {
        let fb = fb.clone();
        async move {
            if with(|s| s.scan_gen != epoch || s.paused) {
                return;
            }
            with(|s| {
                s.scan_received.remove(&tab_id);
            });
            let msg = obj(&[("type", "extract".into()), ("force", true.into())]);
            if acall(&["tabs"], "sendMessage", &[&JsValue::from(tab_id as f64), &msg]).await.is_err() {
                inject_content(tab_id).await;
            }
            let ok = wait_for_scan(epoch, tab_id, 1_500).await;
            if with(|s| s.scan_gen != epoch || s.paused) {
                return;
            }
            if !ok {
                if let Some(t) = tab_now(tab_id).await {
                    if !bool_of(&t, "active") {
                        fb.borrow_mut().push(tab_id);
                        return;
                    }
                }
            }
            mark_scan_step_done(epoch);
        }
    })
    .await;

    if with(|s| s.scan_gen != epoch || s.paused) {
        unregister_scan_scripts().await;
        return;
    }

    unloaded.extend(fallback.borrow().iter().copied());
    run_pool(SCAN_RELOAD_WORKERS, unloaded, move |tab_id| async move {
        if with(|s| s.scan_gen != epoch || s.paused) {
            return;
        }
        scan_reload_one(epoch, tab_id).await;
        mark_scan_step_done(epoch);
    })
    .await;

    let finished = with(|s| {
        if s.scan_gen != epoch {
            return None;
        }
        s.scan_active = false;
        Some((s.scan_done, s.scan_total))
    });
    if let Some((done, total)) = finished {
        unregister_scan_scripts().await;
        post(&Request::ScanProgress { active: false, done, total }, None);
        schedule_covers();
    }
}

async fn scan_reload_one(epoch: u64, tab_id: i64) {
    if with(|s| s.scan_gen != epoch || s.paused) {
        return;
    }
    let Some(t) = tab_now(tab_id).await else { return };
    let url = str_of(&t, "url").or_else(|| str_of(&t, "pendingUrl")).unwrap_or_default();
    if bool_of(&t, "incognito")
        || !num_of(&t, "windowId").is_some_and(|w| is_ours(w as i64))
        || !allowed(&url)
        || bool_of(&t, "active")
    {
        return;
    }
    let was_discarded = bool_of(&t, "discarded");
    let was_muted = bool_of(&get(&t, "mutedInfo"), "muted");

    with(|s| {
        s.scanning_tabs.insert(tab_id);
        s.scan_received.remove(&tab_id);
    });

    if !was_muted {
        let _ = acall(&["tabs"], "update", &[&JsValue::from(tab_id as f64), &obj(&[("muted", true.into())])]).await;
    }

    if acall(&["tabs"], "reload", &[&JsValue::from(tab_id as f64)]).await.is_ok() {
        let _ = wait_for_scan(epoch, tab_id, 5_000).await;
    }

    with(|s| s.scanning_tabs.remove(&tab_id));
    if let Some(cur) = tab_now(tab_id).await {
        let mut final_id = tab_id;
        if was_discarded && !bool_of(&cur, "active") {
            if let Ok(d) = acall(&["tabs"], "discard", &[&JsValue::from(tab_id as f64)]).await {
                if let Some(id) = num_of(&d, "id") {
                    final_id = id as i64;
                }
            }
        }
        if !was_muted {
            let _ = acall(&["tabs"], "update", &[&JsValue::from(final_id as f64), &obj(&[("muted", false.into())])]).await;
        }
    }
}

// ------------------------------------------------------------- popup requests

fn handle_popup(msg: &JsValue, cb: Function) {
    let req = match str_of(msg, "type").as_deref() {
        Some("search") => Request::Search { query: str_of(msg, "query").unwrap_or_default().chars().take(256).collect(), limit: 30 },
        Some("list") => Request::List { limit: 30 },
        Some("status") => Request::Status,
        Some("pause") => Request::SetPaused { paused: bool_of(msg, "paused") },
        Some("forget") => Request::ForgetSite { host: str_of(msg, "host").unwrap_or_default() },
        Some("perm_changed") => {
            spawn_local(ensure_content_scripts());
            respond(&cb, r#"{"type":"ok"}"#);
            return;
        }
        _ => {
            respond(&cb, r#"{"type":"error","code":"bad_request"}"#);
            return;
        }
    };
    post(&req, Some(cb));
}

// ------------------------------------------------------------- main

pub fn main() {
    let ext_id = extension_id();

    listen(&["tabs", "onCreated"], |tab, _, _| {
        report_tab(&tab);
        JsValue::UNDEFINED
    });
    listen(&["tabs", "onUpdated"], |id, change, tab| {
        connect();
        let relevant = ["url", "title", "status", "discarded", "audible", "mutedInfo"].iter().any(|k| !get(&change, k).is_undefined());
        if !relevant {
            return JsValue::UNDEFINED;
        }
        report_tab(&tab);
        let tab_id = id.as_f64().unwrap_or(-1.0) as i64;
        if with(|s| s.scanning_tabs.contains(&tab_id)) {
            if matches!(str_of(&change, "status").as_deref(), Some("loading" | "complete")) {
                spawn_local(inject_quiet(tab_id));
            }
            if str_of(&change, "status").as_deref() == Some("complete")
                && with(|s| !s.scan_received.contains(&tab_id))
            {
                spawn_local(async move {
                    let msg = obj(&[("type", "extract".into()), ("force", true.into())]);
                    if acall(&["tabs"], "sendMessage", &[&JsValue::from(tab_id as f64), &msg]).await.is_err() {
                        inject_content(tab_id).await;
                    }
                });
            }
            if get(&change, "audible").as_bool() == Some(true) {
                spawn_local(async move {
                    let _ = acall(&["tabs"], "update", &[&JsValue::from(tab_id as f64), &obj(&[("muted", true.into())])]).await;
                    inject_quiet(tab_id).await;
                });
            }
        }
        if !get(&change, "url").is_undefined() {
            with(|s| s.sensitive.remove(&tab_id));
            if str_of(&change, "url").and_then(|u| youtube_id(&u)).is_some() {
                schedule_covers();
            }
            // In-page navigation (YouTube, SPAs): ask the page to re-read.
            let msg = obj(&[("type", "extract".into())]);
            let p = call(&["tabs"], "sendMessage", &[&id, &msg]);
            if let Ok(p) = p {
                spawn_local(async move {
                    let _ = JsFuture::from(Promise::resolve(&p)).await;
                });
            }
        }
        if str_of(&change, "status").as_deref() == Some("complete") && bool_of(&tab, "active") {
            if let Some(w) = num_of(&tab, "windowId") {
                schedule_capture(tab_id, w as i64, 1_200);
            }
        }
        JsValue::UNDEFINED
    });
    listen(&["tabs", "onRemoved"], |id, info, _| {
        let tab_id = id.as_f64().unwrap_or(-1.0) as i64;
        with(|s| {
            s.last_capture.remove(&tab_id);
            s.sensitive.remove(&tab_id);
            s.scanning_tabs.remove(&tab_id);
            s.scan_received.remove(&tab_id);
        });
        wake_scan_waiter(tab_id);
        if !with(|s| s.synced) || !with(|s| s.reported.remove(&tab_id)) {
            return JsValue::UNDEFINED;
        }
        // A tab you closed is deleted at once. Tabs of a closing window are
        // hidden at once and deleted after a few seconds, unless Chrome
        // quits meanwhile (then the native port drops and the daemon keeps
        // them for Chrome's session restore).
        post(&Request::TabClosed { tab_id, window_closing: bool_of(&info, "isWindowClosing") }, None);
        JsValue::UNDEFINED
    });
    listen(&["tabs", "onReplaced"], |added, removed, _| {
        if with(|s| s.synced) {
            let added_id = added.as_f64().unwrap_or(-1.0) as i64;
            let removed_id = removed.as_f64().unwrap_or(-1.0) as i64;
            spawn_local(async move {
                // Report the replacement tab before removing the old ID so
                // reconcile() never drops the page's text on discard/replace.
                if let Some(t) = tab_now(added_id).await {
                    report_tab(&t);
                }
                if with(|s| s.reported.remove(&removed_id)) {
                    post(&Request::TabClosed { tab_id: removed_id, window_closing: false }, None);
                }
            });
        }
        JsValue::UNDEFINED
    });
    listen(&["tabs", "onActivated"], |info, _, _| {
        connect();
        let (Some(tab_id), Some(w)) = (num_of(&info, "tabId"), num_of(&info, "windowId")) else {
            return JsValue::UNDEFINED;
        };
        let tid = tab_id as i64;
        if with(|s| s.scanning_tabs.contains(&tid)) {
            wake_scan_waiter(tid);
        }
        spawn_local(async move {
            if let Some(t) = tab_now(tid).await {
                report_tab(&t);
            }
        });
        schedule_capture(tid, w as i64, 1_000);
        JsValue::UNDEFINED
    });
    listen_filtered(&["windows", "onCreated"], &all_window_types(), |w, _, _| {
        note_window(&w);
        JsValue::UNDEFINED
    });
    listen_filtered(&["windows", "onRemoved"], &all_window_types(), |id, _, _| {
        if let Some(id) = id.as_f64() {
            with(|s| {
                s.normal_windows.remove(&(id as i64));
                s.other_windows.remove(&(id as i64));
                s.win_height.remove(&(id as i64));
            });
        }
        JsValue::UNDEFINED
    });
    // Resized, fullscreen (YouTube) or back: the toolbar height changes.
    listen(&["windows", "onBoundsChanged"], |w, _, _| {
        note_window(&w);
        if let Some(id) = num_of(&w, "id") {
            spawn_local(async move {
                let q = obj(&[("active", true.into()), ("windowId", JsValue::from(id))]);
                if let Ok(all) = acall(&["tabs"], "query", &[&q]).await {
                    for t in Array::from(&all).iter() {
                        report_tab(&t);
                    }
                }
            });
        }
        JsValue::UNDEFINED
    });
    // A tab dragged into another window ("Open in app" moves it into an app
    // window): re-check whether it's still ours.
    listen(&["tabs", "onAttached"], |id, _, _| {
        spawn_local(async move {
            if let Some(t) = tab_now(id.as_f64().unwrap_or(-1.0) as i64).await {
                report_tab(&t);
            }
        });
        JsValue::UNDEFINED
    });
    listen(&["windows", "onFocusChanged"], |w, _, _| {
        let Some(w) = w.as_f64().filter(|w| *w >= 0.0) else { return JsValue::UNDEFINED };
        spawn_local(async move {
            let q = obj(&[("active", true.into()), ("windowId", JsValue::from(w))]);
            if let Ok(all) = acall(&["tabs"], "query", &[&q]).await {
                if let Some(t) = Array::from(&all).iter().next() {
                    if let Some(id) = num_of(&t, "id") {
                        schedule_capture(id as i64, w as i64, 1_000);
                    }
                }
            }
        });
        JsValue::UNDEFINED
    });
    listen(&["runtime", "onMessage"], move |msg, sender, send_response| {
        if str_of(&sender, "id").as_deref() != Some(ext_id.as_str()) {
            return false.into();
        }
        // Our own pages (the popup, also when opened in a tab) are told apart
        // from web pages by their URL, which Chrome sets, not the page.
        let own_page = str_of(&sender, "url").is_some_and(|u| u.starts_with(&format!("chrome-extension://{ext_id}/")));
        if own_page {
            return match send_response.dyn_into::<Function>() {
                Ok(cb) => {
                    handle_popup(&msg, cb);
                    true.into() // the answer comes asynchronously
                }
                Err(_) => false.into(),
            };
        }
        let tab = get(&sender, "tab");
        if tab.is_object() {
            handle_page(&msg, &sender, &tab);
        }
        false.into()
    });
    for ev in ["onAdded", "onRemoved"] {
        listen(&["permissions", ev], |_, _, _| {
            spawn_local(ensure_content_scripts());
            JsValue::UNDEFINED
        });
    }
    listen(&["runtime", "onStartup"], |_, _, _| {
        connect();
        JsValue::UNDEFINED
    });

    connect();
}

#[cfg(test)]
mod tests {
    use super::youtube_id;

    #[test]
    fn video_ids() {
        assert_eq!(youtube_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42").as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(youtube_id("https://www.youtube.com/watch?list=x&v=dQw4w9WgXcQ").as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(youtube_id("https://m.youtube.com/shorts/dQw4w9WgXcQ?feature=x").as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(youtube_id("https://youtu.be/dQw4w9WgXcQ").as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(youtube_id("https://www.youtube.com/"), None);
        assert_eq!(youtube_id("https://www.youtube.com/watch?v=short"), None);
        assert_eq!(youtube_id("https://www.youtube.com/watch?v=../../etc/pa"), None);
        assert_eq!(youtube_id("https://evil.com/watch?v=dQw4w9WgXcQ"), None);
        assert_eq!(youtube_id("https://notyoutube.com/watch?v=dQw4w9WgXcQ"), None);
    }
}
