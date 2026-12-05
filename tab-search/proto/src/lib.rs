//! The IPC contract shared by every part of tab-search and by the AI Launcher.
//!
//! Wire format: a 32-bit native-endian length, then that many bytes of UTF-8
//! JSON. That is exactly Chrome's native-messaging framing, so the host shim
//! can validate and relay frames without re-encoding them.
//!
//! Every message type rejects unknown fields, every string that comes from a
//! web page is length-capped by the daemon, and [`display`] cleans text before
//! any UI shows it.
//!
//! It compiles for wasm32 too (the Chrome extension uses the same types);
//! the socket client is Unix-only.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;

pub const PROTOCOL_VERSION: u32 = 1;

/// Largest frame either side accepts. A screenshot (base64 JPEG/WebP at 2×
/// card size) is well under 1 MB; page text is capped at 200 KB.
pub const MAX_FRAME: usize = 4 * 1024 * 1024;

/// Card geometry shared with the AI Launcher strip, so a tab card and a
/// window card are the same size and the Tabs view can reuse the card code.
pub const CARD_W: u32 = 224;
pub const CARD_H: u32 = 140;
/// Exact 16:9 card height for YouTube videos (`448 × 252` at 2×).
pub const YT_CARD_H: u32 = 126;
/// Screenshots are stored at this multiple of the card size (HiDPI).
pub const THUMB_SCALE: u32 = 2;

/// `$XDG_RUNTIME_DIR/tab-search/sock` (directory is 0700, RAM-backed).
#[cfg(unix)]
pub fn socket_path() -> PathBuf {
    runtime_dir().join("sock")
}

#[cfg(unix)]
pub fn runtime_dir() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe_uid())));
    base.join("tab-search")
}

#[cfg(unix)]
fn unsafe_uid() -> u32 {
    // Only a fallback for a missing XDG_RUNTIME_DIR; read from /proc to stay
    // free of libc in this crate.
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|u| u.parse().ok())
        })
        .unwrap_or(0)
}

// ---------------------------------------------------------------- framing

pub fn read_frame(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_ne_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

pub fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "frame too large"));
    }
    w.write_all(&(payload.len() as u32).to_ne_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

pub fn read_msg<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> io::Result<T> {
    let buf = read_frame(r)?;
    serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn write_msg<T: Serialize>(w: &mut impl Write, msg: &T) -> io::Result<()> {
    let buf = serde_json::to_vec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_frame(w, &buf)
}

// ---------------------------------------------------------------- messages

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The Chrome extension (through the host shim). Sends tabs and text.
    Browser,
    /// The AI Launcher, the CLI, the Chrome popup. Searches and lists.
    Viewer,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TabInfo {
    pub tab_id: i64,
    pub window_id: i64,
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub active: bool,
    /// Chrome unloaded it (Memory Saver); its text is whatever we had.
    #[serde(default)]
    pub discarded: bool,
    /// ms since the epoch, from `tab.lastAccessed`.
    #[serde(default)]
    pub last_accessed: f64,
    #[serde(default)]
    pub incognito: bool,
    /// Playing sound right now (`tab.audible`).
    #[serde(default)]
    pub audible: bool,
    /// Tab is muted (`tab.mutedInfo.muted`).
    #[serde(default)]
    pub muted: bool,
    /// Height of Chrome's tab strip + toolbar above the page, in window
    /// pixels (window height − page height); live previews crop it off.
    #[serde(default)]
    pub content_top: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Extras {
    /// YouTube channel, article author, …
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// "12:34" for videos.
    #[serde(default)]
    pub duration: Option<String>,
    /// Video watch progress (0.0..=1.0).
    #[serde(default)]
    pub progress: Option<f32>,
    #[serde(default)]
    pub views: Option<u64>,
    #[serde(default)]
    pub likes: Option<u64>,
    #[serde(default)]
    pub headings: Vec<String>,
}

/// Client → daemon.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Hello { version: u32, role: Role },

    // ---- browser only
    /// The full, authoritative list of open tabs. Anything indexed for a URL
    /// that no tab has any more is deleted.
    Tabs { tabs: Vec<TabInfo> },
    TabUpdated { tab: TabInfo },
    TabClosed { tab_id: i64, #[serde(default)] window_closing: bool },
    PageText {
        tab_id: i64,
        url: String,
        #[serde(default)]
        title: String,
        text: String,
        #[serde(default)]
        extras: Extras,
    },
    /// Base64 JPEG or WebP from `chrome.tabs.captureVisibleTab` (no data:
    /// prefix). The daemon checks the magic bytes and size but never decodes
    /// it; only the launcher does, through GTK's sandboxed image loaders.
    Screenshot {
        tab_id: i64,
        url: String,
        image_base64: String,
        /// Not a screenshot but a stand-in (YouTube's cover image for the
        /// video) for a tab that hasn't been viewed yet. Never replaces a
        /// real screenshot; a real one always replaces it.
        #[serde(default)]
        fallback: bool,
    },

    /// The page in this tab now shows a password/card/one-time-code field:
    /// drop its text and screenshot (the tab stays, title only).
    Sensitive { tab_id: i64, url: String },
    /// Which open tabs still lack page text / a screenshot (small reply,
    /// unlike List, so it fits Chrome's 1 MB message limit with many tabs).
    Missing,
    /// Progress of reading unloaded/unread tabs in the background.
    ScanProgress { active: bool, done: u32, total: u32 },
    /// Whether the Chrome extension has `<all_urls>` host permission to read pages.
    HostPermission { granted: bool },

    // ---- viewers
    Search { query: String, #[serde(default = "default_limit")] limit: u32 },
    /// Every open tab, most recently used first.
    List { #[serde(default = "default_limit")] limit: u32 },
    Thumbnail { key: String },
    /// Ask Chrome to show this tab.
    Activate { tab_id: i64 },
    /// Ask Chrome to close this tab (normal browser windows only).
    CloseTab { tab_id: i64 },
    /// Ask Chrome to close multiple tabs at once (normal browser windows only).
    CloseTabs { tab_ids: Vec<i64> },
    /// Ask Chrome to mute or unmute this tab (normal browser windows only).
    SetMuted { tab_id: i64, muted: bool },
    /// Ask Chrome to pause playing video/audio in all allowed normal tabs.
    PauseAllMedia,
    /// Move these tabs (in this order) into one new Chrome window and show
    /// it, the first tab active — Tab Manager Plus's "Enter on a search".
    Gather { tab_ids: Vec<i64> },
    Status,
    /// Ask Chrome to quietly load and index tabs that have no page text yet.
    ReadUnread,
    /// Stop an active unread-tab scan.
    CancelRead,

    // ---- privacy controls (any local client)
    GetPolicy,
    /// Never index this site again and delete what is indexed for it now.
    ForgetSite { host: String },
    /// Remove a host from the denylist.
    AllowSite { host: String },
    SetPaused { paused: bool },
    /// Enable or disable fetching YouTube video covers from i.ytimg.com.
    SetYoutubeCovers { enabled: bool },
    /// Delete everything: RAM index, snapshot file and the keyring key.
    Wipe,
}

fn default_limit() -> u32 {
    50
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Span {
    pub text: String,
    /// True for the words that matched the query (draw them highlighted).
    pub hit: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Hit {
    /// Stable id of the page (its scrubbed URL); use it for `Thumbnail`.
    pub key: String,
    pub tab_id: i64,
    pub window_id: i64,
    pub url: String,
    pub title: String,
    /// The tab's title exactly as Chrome shows it (its window is titled
    /// "<tab_title> - Google Chrome" while the tab is active). May differ
    /// from `title`, e.g. YouTube's "(3) …" notification count.
    #[serde(default)]
    pub tab_title: String,
    pub site: String,
    pub channel: Option<String>,
    pub duration: Option<String>,
    /// Video watch progress (0.0..=1.0).
    #[serde(default)]
    pub progress: Option<f32>,
    #[serde(default)]
    pub views: Option<u64>,
    #[serde(default)]
    pub likes: Option<u64>,
    pub snippet: Vec<Span>,
    pub score: f32,
    pub has_thumbnail: bool,
    /// Changes whenever the screenshot changes (cache key for viewers).
    #[serde(default)]
    pub thumb_rev: u64,
    pub has_text: bool,
    pub discarded: bool,
    /// The tab showing in its Chrome window (the only one Chrome draws, so
    /// the only one that can be shown live).
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub audible: bool,
    #[serde(default)]
    pub muted: bool,
    /// Open tab IDs showing this same canonical page URL, excluding `tab_id` (oldest first).
    #[serde(default)]
    pub duplicate_tab_ids: Vec<i64>,
    /// See TabInfo::content_top.
    #[serde(default)]
    pub content_top: f64,
    pub last_accessed: f64,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct StatusInfo {
    pub version: String,
    pub open_tabs: u32,
    pub indexed_pages: u32,
    pub thumbnails: u32,
    pub browser_connected: bool,
    /// Keyring still locked: running RAM-only, nothing is saved yet.
    pub keyring_locked: bool,
    pub paused: bool,
    #[serde(default = "default_true")]
    pub youtube_covers: bool,
    /// Results of the daemon's own startup self-checks.
    pub network_isolated: bool,
    pub landlock: String,
    pub dumpable: bool,
    /// What the daemon's D-Bus connection can reach ("filtered: keyring only").
    #[serde(default)]
    pub session_bus: String,
    /// Open tabs whose page text hasn't been read yet (e.g. unloaded after restart).
    #[serde(default)]
    pub unread_tabs: u32,
    #[serde(default)]
    pub scan_active: bool,
    #[serde(default)]
    pub scan_done: u32,
    #[serde(default)]
    pub scan_total: u32,
    #[serde(default = "default_true")]
    pub host_permission: bool,
    /// Bumped whenever tabs or indexed pages change (lets the UI refresh only on changes).
    #[serde(default)]
    pub generation: u64,
}

/// Daemon → client.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Welcome { version: u32 },
    Ok,
    Error { code: String },
    Results { hits: Vec<Hit> },
    Thumbnail { image_base64: Option<String> },
    Status { status: StatusInfo },
    Policy {
        deny: Vec<String>,
        paused: bool,
        #[serde(default = "default_true")]
        youtube_covers: bool,
    },
    /// Pushed to the browser connection only.
    ActivateTab { tab_id: i64, window_id: i64 },
    /// Pushed to the browser connection only.
    CloseTab { tab_id: i64 },
    /// Pushed to the browser connection only.
    CloseTabs { tab_ids: Vec<i64> },
    /// Pushed to the browser connection only.
    SetMuted { tab_id: i64, muted: bool },
    /// Pushed to the browser connection only: pause playing video/audio in allowed tabs.
    PauseAllMedia,
    /// Pushed to the browser connection only (see Request::Gather).
    GatherTabs { tab_ids: Vec<i64> },
    /// Pushed to the browser connection only: quietly read text for these tabs.
    ReadUnreadTabs { tab_ids: Vec<i64> },
    /// Pushed to the browser connection only: stop reading unread tabs.
    CancelRead,
    /// Answer to Missing: (tab_id, url) of open tabs without page text and
    /// without a screenshot.
    Missing { no_text: Vec<(i64, String)>, no_thumbnail: Vec<(i64, String)> },
}

// ---------------------------------------------------------------- policy

/// The site rules, shared so the extension (WASM) and the daemon decide the
/// same way. The daemon owns the list; the extension gets it on connect.
pub mod policy {
    /// The host of an http(s) URL, lowercased; `None` for anything else.
    pub fn host_of(url: &str) -> Option<String> {
        let (scheme, rest) = url.trim().split_once("://")?;
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        let authority = &rest[..rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len())];
        let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = if hostport.starts_with('[') {
            &hostport[..=hostport.find(']')?]
        } else {
            hostport.rsplit_once(':').map_or(hostport, |(h, _)| h)
        };
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        (!host.is_empty()).then_some(host)
    }

    fn is_ipv4_like(host: &str) -> bool {
        if host.parse::<std::net::Ipv4Addr>().is_ok() {
            return true;
        }
        let mut count = 0usize;
        for part in host.split('.') {
            count += 1;
            if part.is_empty() || count > 4 {
                return false;
            }
            let val = if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
                !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
                    && u64::from_str_radix(hex, 16).is_ok_and(|n| n <= u32::MAX as u64)
            } else if part.starts_with('0') && part.len() > 1 {
                part.bytes().all(|b| (b'0'..=b'7').contains(&b))
                    && u64::from_str_radix(part, 8).is_ok_and(|n| n <= u32::MAX as u64)
            } else {
                part.bytes().all(|b| b.is_ascii_digit())
                    && part.parse::<u64>().is_ok_and(|n| n <= u32::MAX as u64)
            };
            if !val {
                return false;
            }
        }
        (1..=4).contains(&count)
    }

    /// localhost, IP addresses and local-network names are never indexed.
    pub fn is_local(host: &str) -> bool {
        host == "localhost"
            || [".localhost", ".local", ".lan", ".internal", ".home.arpa"].iter().any(|s| host.ends_with(s))
            || host.starts_with('[')
            || is_ipv4_like(host)
    }

    /// A denylist entry covers the host itself and all its subdomains.
    pub fn host_denied(deny: &[String], host: &str) -> bool {
        is_local(host)
            || deny.iter().any(|d| {
                host == d || (host.len() > d.len() && host.ends_with(d.as_str()) && host.as_bytes()[host.len() - d.len() - 1] == b'.')
            })
    }

    pub fn url_allowed(deny: &[String], url: &str) -> bool {
        host_of(url).is_some_and(|h| !host_denied(deny, &h))
    }

    /// Chrome match patterns that keep the content script off denied sites.
    pub fn exclude_patterns(deny: &[String]) -> Vec<String> {
        deny.iter()
            .filter(|d| d.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'))
            .flat_map(|d| [format!("*://{d}/*"), format!("*://*.{d}/*")])
            .collect()
    }
}

// ---------------------------------------------------------------- display

pub mod display {
    /// Makes text from a web page safe to show: drops control characters,
    /// bidi overrides/isolates (U+202A–E, U+2066–9, U+200E/F, U+061C) that
    /// can make a title read differently from what it is, and caps length.
    /// Always render the result as plain text, never as markup.
    pub fn clean(s: &str, max_chars: usize) -> String {
        let mut out = String::with_capacity(s.len().min(max_chars * 4));
        let mut n = 0;
        let mut last_space = true;
        for c in s.chars() {
            if is_unsafe(c) {
                continue;
            }
            let c = if c.is_whitespace() { ' ' } else { c };
            if c == ' ' {
                if last_space {
                    continue;
                }
                last_space = true;
            } else {
                last_space = false;
            }
            if n == max_chars {
                out.push('…');
                break;
            }
            out.push(c);
            n += 1;
        }
        let t = out.trim_end();
        t.to_string()
    }

    /// Only removes unsafe characters; keeps spacing as is. For pieces of
    /// text that are shown next to each other (snippet spans).
    pub fn sanitize(s: &str) -> String {
        s.chars().filter(|&c| !is_unsafe(c)).map(|c| if c.is_whitespace() { ' ' } else { c }).collect()
    }

    fn is_unsafe(c: char) -> bool {
        (c.is_control() && !c.is_whitespace())
            || matches!(c,
                '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' |
                '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{FEFF}' |
                '\u{FFF9}'..='\u{FFFB}')
    }
}

// ---------------------------------------------------------------- client

/// Blocking client for viewers (the AI Launcher, the CLI).
#[cfg(unix)]
pub struct Client {
    stream: UnixStream,
}

#[cfg(unix)]
impl Client {
    pub fn connect() -> io::Result<Client> {
        Self::connect_to(&socket_path())
    }

    pub fn connect_to(path: &std::path::Path) -> io::Result<Client> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let mut c = Client { stream };
        match c.call(&Request::Hello { version: PROTOCOL_VERSION, role: Role::Viewer })? {
            Reply::Welcome { .. } => Ok(c),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    pub fn call(&mut self, req: &Request) -> io::Result<Reply> {
        write_msg(&mut self.stream, req)?;
        read_msg(&mut self.stream)
    }

    pub fn search(&mut self, query: &str, limit: u32) -> io::Result<Vec<Hit>> {
        match self.call(&Request::Search { query: query.into(), limit })? {
            Reply::Results { hits } => Ok(hits),
            Reply::Error { code } => Err(io::Error::other(code)),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }

    pub fn list(&mut self, limit: u32) -> io::Result<Vec<Hit>> {
        match self.call(&Request::List { limit })? {
            Reply::Results { hits } => Ok(hits),
            Reply::Error { code } => Err(io::Error::other(code)),
            other => Err(io::Error::other(format!("unexpected reply {other:?}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip_and_cap() {
        let mut buf = Vec::new();
        write_msg(&mut buf, &Request::Status).unwrap();
        let r: Request = read_msg(&mut &buf[..]).unwrap();
        assert!(matches!(r, Request::Status));

        let mut big = Vec::new();
        big.extend_from_slice(&((MAX_FRAME as u32) + 1).to_ne_bytes());
        assert!(read_frame(&mut &big[..]).is_err());
    }

    #[test]
    fn unknown_fields_rejected() {
        let bad = br#"{"type":"search","query":"x","limit":3,"evil":1}"#;
        assert!(serde_json::from_slice::<Request>(bad).is_err());
        let bad = br#"{"type":"open_url","url":"https://x"}"#;
        assert!(serde_json::from_slice::<Request>(bad).is_err());
    }

    #[test]
    fn policy_rules() {
        let deny = vec!["dnb.no".to_string()];
        assert!(!policy::url_allowed(&deny, "https://netbank.dnb.no/x"));
        assert!(policy::url_allowed(&deny, "https://notdnb.no/"));
        assert!(!policy::url_allowed(&deny, "http://localhost:8080/"));
        assert!(!policy::url_allowed(&deny, "http://10.0.0.1/"));
        assert!(!policy::url_allowed(&deny, "chrome://settings/"));
        assert!(policy::url_allowed(&deny, "https://user:pw@www.YouTube.com:443/watch?v=1"));
        assert_eq!(policy::exclude_patterns(&deny), ["*://dnb.no/*", "*://*.dnb.no/*"]);
    }

    #[test]
    fn display_strips_spoofing() {
        assert_eq!(display::clean("abc\u{202E}gpj.exe", 50), "abcgpj.exe");
        assert_eq!(display::clean("a\x07b\x1b[31m", 50), "ab[31m");
        assert_eq!(display::clean("  many    spaces\n\nhere ", 50), "many spaces here");
        assert_eq!(display::clean("abcdef", 3), "abc…");
        assert_eq!(display::sanitize(" a\u{202E}b "), " ab ");
    }

    #[test]
    fn new_requests_and_legacy_policy_roundtrip() {
        for req in [
            Request::CloseTab { tab_id: 42 },
            Request::CloseTabs { tab_ids: vec![11, 22] },
            Request::SetMuted { tab_id: 42, muted: true },
            Request::PauseAllMedia,
            Request::AllowSite { host: "example.com".into() },
            Request::SetYoutubeCovers { enabled: false },
            Request::ReadUnread,
            Request::CancelRead,
            Request::ScanProgress { active: true, done: 2, total: 5 },
            Request::HostPermission { granted: false },
        ] {
            let mut buf = Vec::new();
            write_msg(&mut buf, &req).unwrap();
            let got: Request = read_msg(&mut &buf[..]).unwrap();
            assert_eq!(serde_json::to_string(&got).unwrap(), serde_json::to_string(&req).unwrap());
        }
        let legacy_policy = br#"{"type":"policy","deny":["dnb.no"],"paused":false}"#;
        let p: Reply = serde_json::from_slice(legacy_policy).unwrap();
        assert!(matches!(p, Reply::Policy { youtube_covers: true, .. }));
        let legacy_status = br#"{"version":"0.1.0","open_tabs":1,"indexed_pages":0,"thumbnails":0,"browser_connected":true,"keyring_locked":false,"paused":false,"network_isolated":true,"landlock":"ok","dumpable":false}"#;
        let s_info: StatusInfo = serde_json::from_slice(legacy_status).unwrap();
        assert!(s_info.youtube_covers && s_info.host_permission && s_info.generation == 0);
        let legacy_tab = br#"{"tab_id":1,"window_id":2,"url":"https://example.com/"}"#;
        let t_info: TabInfo = serde_json::from_slice(legacy_tab).unwrap();
        assert!(!t_info.muted);
        let legacy_hit = br#"{"key":"https://example.com/","tab_id":1,"window_id":2,"url":"https://example.com/","title":"Ex","site":"example.com","channel":null,"duration":null,"snippet":[],"score":0.0,"has_thumbnail":false,"has_text":true,"discarded":false,"last_accessed":1.0}"#;
        let hit: Hit = serde_json::from_slice(legacy_hit).unwrap();
        assert!(!hit.muted && hit.duplicate_tab_ids.is_empty());
        for reply in [
            Reply::CloseTab { tab_id: 9 },
            Reply::CloseTabs { tab_ids: vec![9, 10] },
            Reply::SetMuted { tab_id: 9, muted: true },
            Reply::PauseAllMedia,
            Reply::ReadUnreadTabs { tab_ids: vec![1, 2] },
            Reply::CancelRead,
        ] {
            let s = serde_json::to_vec(&reply).unwrap();
            assert_eq!(serde_json::to_string(&serde_json::from_slice::<Reply>(&s).unwrap()).unwrap(),
                serde_json::to_string(&reply).unwrap());
        }
    }

    #[test]
    fn adversarial_policy_backslash_and_alt_ipv4_bypass() {
        let deny = vec!["dnb.no".to_string()];
        // WHATWG/Chrome treats `\` before `@` or path in authority as authority delimiter,
        // while `host_of` parses up to `/`, `?`, `#`, letting `dnb.no\@evil.com` evade denylist.
        assert!(!policy::url_allowed(&deny, "https://dnb.no\\@evil.com/login"));
        assert!(!policy::url_allowed(&deny, "http://localhost\\@evil.com/"));
        // Alternate IPv4 notations resolved by browsers/libc as 127.0.0.1 bypass is_local.
        assert!(!policy::url_allowed(&deny, "http://0x7f000001/"));
        assert!(!policy::url_allowed(&deny, "http://2130706433/"));
        assert!(!policy::url_allowed(&deny, "http://127.1/"));
    }
}
