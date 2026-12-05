//! What the daemon knows: the open tabs and one page record per open URL.
//! Rule (decided 2026-11-01): only open tabs exist. When no open tab has a
//! URL any more (tab closed or navigated away), that page's text and
//! screenshot are deleted immediately.
//!
//! Everything from the browser is cleaned here, at the boundary: URLs are
//! scrubbed, text is length-capped, made display-safe and redacted.

use crate::index::{FIELDS, Field, Index};
use crate::policy::Policy;
use crate::scrub;
use crate::store::{DocRec, Key, SNAPSHOT_VERSION, Snapshot};
use crate::text;
use std::collections::{HashMap, HashSet};
use tab_search_proto::{Extras, Hit, Span, TabInfo, display};
use zeroize::Zeroize;

pub const MAX_TEXT_CHARS: usize = 200_000;
pub const MAX_TITLE_CHARS: usize = 300;
pub const MAX_FIELD_CHARS: usize = 2_000;
pub const MAX_HEADINGS: usize = 60;
pub const MAX_TABS: usize = 5_000;
/// Must stay under Chrome's 1 MB native-messaging limit (a 448×280 JPEG is ~40 KB).
pub const MAX_THUMB_B64: usize = 900_000;
const SNIPPET_BEFORE: usize = 70;
const SNIPPET_AFTER: usize = 110;

#[derive(Debug, PartialEq)]
pub enum Rejected {
    UnknownTab,
    UrlMismatch,
    Denied,
    Paused,
    BadImage,
    TooMany,
}

impl Rejected {
    pub fn code(&self) -> &'static str {
        match self {
            Rejected::UnknownTab => "unknown_tab",
            Rejected::UrlMismatch => "url_mismatch",
            Rejected::Denied => "denied_by_policy",
            Rejected::Paused => "paused",
            Rejected::BadImage => "bad_image",
            Rejected::TooMany => "too_many_tabs",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Keyring {
    Pending,
    Ready,
    Locked,
    Unavailable,
}

pub struct State {
    pub tabs: HashMap<i64, TabInfo>,
    docs: HashMap<String, DocRec>,
    ids: HashMap<String, u32>,
    keys: HashMap<u32, String>,
    next_id: u32,
    index: Index,
    pub policy: Policy,
    /// The browser sent its tab list this session (its view is authoritative).
    pub browser_synced: bool,
    pub key: Option<Key>,
    pub keyring: Keyring,
    /// Bumped on every change; the writer saves when it differs from what it saved.
    pub generation: u64,
    /// A page was deleted since the last save: save now, not in up to 60 s,
    /// so a closed tab is gone from the encrypted file too.
    pub deletion_pending: bool,
    /// Tabs of a window that just closed: hidden at once, deleted a few
    /// seconds later unless the browser went away meanwhile (then Chrome was
    /// quitting, not closing them, and they're kept for its restore).
    closing: HashMap<i64, TabInfo>,
    /// Bumped by wipe(): a keyring answer from before the wipe is discarded.
    pub epoch: u64,
    /// Background unread-tab reading status (transient, never saved to disk).
    pub scan_active: bool,
    pub scan_done: u32,
    pub scan_total: u32,
    pub host_permission: bool,
}

fn clean_opt(s: Option<String>, max: usize) -> Option<String> {
    s.map(|s| display::clean(&s, max)).filter(|s| !s.is_empty())
}

/// Page text cleaned and redacted, ready to store. Built without holding the
/// state lock, so a big page never delays a search.
pub struct Prepared {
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

impl Prepared {
    pub fn new(title: &str, text: &str, extras: Extras) -> Prepared {
        Prepared {
            title: scrub::redact(&display::clean(title, MAX_TITLE_CHARS)),
            text: scrub::redact(&display::clean(text, MAX_TEXT_CHARS)),
            channel: clean_opt(extras.channel, 200).map(|s| scrub::redact(&s)),
            description: clean_opt(extras.description, MAX_FIELD_CHARS).map(|s| scrub::redact(&s)),
            duration: clean_opt(extras.duration, 16),
            progress: extras.progress.filter(|v| v.is_finite() && *v > 0.0 && *v <= 1.0),
            views: extras.views,
            likes: extras.likes,
            headings: extras
                .headings
                .into_iter()
                .take(MAX_HEADINGS)
                .map(|h| scrub::redact(&display::clean(&h, 300)))
                .filter(|h| !h.is_empty())
                .collect(),
        }
    }
}

impl State {
    pub fn new(policy: Policy) -> State {
        State {
            tabs: HashMap::new(),
            docs: HashMap::new(),
            ids: HashMap::new(),
            keys: HashMap::new(),
            next_id: 0,
            index: Index::default(),
            policy,
            browser_synced: false,
            key: None,
            keyring: Keyring::Pending,
            generation: 0,
            deletion_pending: false,
            closing: HashMap::new(),
            epoch: 0,
            scan_active: false,
            scan_done: 0,
            scan_total: 0,
            host_permission: true,
        }
    }

    fn touch(&mut self) {
        self.generation += 1;
    }

    pub fn thumb_count(&self) -> usize {
        self.docs.values().filter(|d| d.thumb.is_some()).count()
    }

    pub fn text_count(&self) -> usize {
        self.docs.values().filter(|d| d.has_text).count()
    }

    /// Scrubs and checks a tab from the browser. `None` = not kept at all
    /// (incognito, non-web, denylisted).
    fn admit(&self, mut t: TabInfo) -> Option<TabInfo> {
        if t.incognito || !self.policy.allows(&t.url) {
            return None;
        }
        t.url = scrub::scrub_url(&t.url)?;
        t.title = scrub::redact(&display::clean(&t.title, MAX_TITLE_CHARS));
        Some(t)
    }

    fn reindex(&mut self, key: &str) {
        let Some(d) = self.docs.get(key) else { return };
        let id = *self.ids.entry(key.to_string()).or_insert_with(|| {
            self.next_id += 1;
            self.next_id
        });
        self.keys.insert(id, key.to_string());
        let site = d.site.replace('.', " ");
        let headings = d.headings.join(" \n ");
        let mut fields: [&str; FIELDS] = [""; FIELDS];
        fields[Field::Title as usize] = &d.title;
        fields[Field::Channel as usize] = d.channel.as_deref().unwrap_or("");
        fields[Field::Site as usize] = &site;
        fields[Field::Headings as usize] = &headings;
        fields[Field::Description as usize] = d.description.as_deref().unwrap_or("");
        fields[Field::Body as usize] = &d.text;
        self.index.insert(id, fields);
    }

    fn drop_doc(&mut self, key: &str) {
        if self.docs.remove(key).is_some() {
            self.deletion_pending = true; // DocRec zeroes its text on drop
        }
        if let Some((mut k, id)) = self.ids.remove_entry(key) {
            k.zeroize();
            if let Some(mut k2) = self.keys.remove(&id) {
                k2.zeroize();
            }
            self.index.remove(id);
        }
    }

    /// Every open tab has a record (at least title + site, so tabs Chrome
    /// never loaded are still findable); every record without an open tab
    /// is deleted.
    fn reconcile(&mut self) {
        let open: HashSet<String> = self.tabs.values().chain(self.closing.values()).map(|t| t.url.clone()).collect();
        let gone: Vec<String> = self.docs.keys().filter(|k| !open.contains(*k)).cloned().collect();
        for k in gone {
            self.drop_doc(&k);
        }
        let mut changed = Vec::new();
        for t in self.tabs.values() {
            match self.docs.get_mut(&t.url) {
                None => {
                    let host = scrub::host(&t.url).unwrap_or_default();
                    let mut d = DocRec::default();
                    d.key = t.url.clone();
                    d.url = t.url.clone();
                    d.title = t.title.clone();
                    d.site = scrub::site_label(&host).to_string();
                    self.docs.insert(t.url.clone(), d);
                    changed.push(t.url.clone());
                }
                // Chrome's tab title only stands in until the page itself
                // reported its (cleaner) title, e.g. YouTube's heading
                // without "(3) … - YouTube".
                Some(d) if !d.has_text && !t.title.is_empty() && d.title != t.title => {
                    d.title = t.title.clone();
                    changed.push(t.url.clone());
                }
                _ => {}
            }
        }
        for k in changed {
            self.reindex(&k);
        }
    }

    pub fn set_tabs(&mut self, tabs: Vec<TabInfo>) -> Result<(), Rejected> {
        if tabs.len() > MAX_TABS {
            return Err(Rejected::TooMany);
        }
        let mut admitted: HashMap<i64, TabInfo> = tabs.into_iter().filter_map(|t| self.admit(t)).map(|t| (t.tab_id, t)).collect();
        if self.policy.paused {
            // Paused: nothing new gets in; what's already known may stay.
            admitted.retain(|_, t| self.docs.contains_key(&t.url));
        }
        self.tabs = admitted;
        self.closing.clear(); // the browser's list is authoritative
        self.browser_synced = true;
        self.reconcile();
        self.touch();
        Ok(())
    }

    pub fn tab_updated(&mut self, tab: TabInfo) -> Result<(), Rejected> {
        let id = tab.tab_id;
        match self.admit(tab) {
            // Paused: only removals; a new tab or a new page isn't recorded.
            Some(t) if self.policy.paused && self.tabs.get(&id).is_none_or(|old| old.url != t.url) => {
                self.tabs.remove(&id);
            }
            Some(t) => {
                if !self.tabs.contains_key(&id) && self.tabs.len() >= MAX_TABS {
                    return Err(Rejected::TooMany);
                }
                // One active tab per window: Chrome only reports the newly
                // active one.
                if t.active {
                    let w = t.window_id;
                    for o in self.tabs.values_mut().filter(|o| o.window_id == w && o.tab_id != id) {
                        o.active = false;
                    }
                }
                self.tabs.insert(id, t);
            }
            // Navigated to a denied site (or incognito): forget the tab.
            None => {
                self.tabs.remove(&id);
            }
        }
        self.reconcile();
        self.touch();
        Ok(())
    }

    /// A tab closed. Returns true if it was parked in `closing` (its window
    /// closed): the caller expires it after a grace period.
    pub fn tab_closed(&mut self, tab_id: i64, window_closing: bool) -> bool {
        let Some(t) = self.tabs.remove(&tab_id) else { return false };
        if window_closing {
            self.closing.insert(tab_id, t);
        }
        self.reconcile();
        self.touch();
        window_closing
    }

    /// Grace period over and the browser is still running: the window was
    /// really closed, delete its tabs.
    pub fn expire_closing(&mut self, ids: &[i64]) {
        let mut any = false;
        for id in ids {
            any |= self.closing.remove(id).is_some();
        }
        if any {
            self.reconcile();
            self.touch();
        }
    }

    /// The browser disconnected: tabs of a window closed just before were
    /// Chrome quitting. Keep them for its session restore (the next sync
    /// deletes whatever doesn't come back).
    pub fn browser_gone(&mut self) {
        self.scan_active = false;
        self.scan_done = 0;
        self.scan_total = 0;
        self.host_permission = true;
        if self.closing.is_empty() {
            return;
        }
        let parked: Vec<TabInfo> = self.closing.drain().map(|(_, t)| t).collect();
        for t in parked {
            if self.policy.allows(&t.url) {
                self.tabs.entry(t.tab_id).or_insert(t);
            }
        }
        self.touch();
    }

    pub fn set_scan_progress(&mut self, active: bool, done: u32, total: u32) {
        self.scan_active = active;
        self.scan_done = done;
        self.scan_total = total;
    }

    /// Open tabs whose page text has not been read yet (excluding sensitive pages),
    /// deduplicated by URL and ordered most recently used first.
    pub fn unread_tab_ids(&self) -> Vec<i64> {
        let mut tabs: Vec<&TabInfo> = self.tabs.values().collect();
        tabs.sort_by(|a, b| b.last_accessed.total_cmp(&a.last_accessed));
        let mut seen = HashSet::new();
        tabs.into_iter()
            .filter(|t| seen.insert(t.url.clone()))
            .filter(|t| self.docs.get(&t.url).is_some_and(|d| !d.has_text && !d.sensitive))
            .map(|t| t.tab_id)
            .collect()
    }

    pub fn unread_count(&self) -> usize {
        self.unread_tab_ids().len()
    }

    /// The page now shows a password/card field: drop its text and
    /// screenshot (the tab stays findable by title).
    pub fn sensitive(&mut self, tab_id: i64, url: &str) -> Result<(), Rejected> {
        let tab = self.tabs.get(&tab_id).ok_or(Rejected::UnknownTab)?;
        if scrub::scrub_url(url).as_deref() != Some(tab.url.as_str()) {
            return Err(Rejected::UrlMismatch);
        }
        let key = tab.url.clone();
        let Some(d) = self.docs.get_mut(&key) else { return Ok(()) };
        let was_sensitive = d.sensitive;
        d.sensitive = true;
        if !d.has_text && d.thumb.is_none() {
            if !was_sensitive {
                self.touch();
            }
            return Ok(());
        }
        d.text.zeroize();
        d.text.clear();
        d.has_text = false;
        if let Some(mut t) = d.thumb.take() {
            t.zeroize();
        }
        d.thumb_fallback = false;
        d.thumb_rev += 1;
        for h in d.headings.iter_mut() {
            h.zeroize();
        }
        d.headings.clear();
        if let Some(mut c) = d.channel.take() {
            c.zeroize();
        }
        if let Some(mut x) = d.description.take() {
            x.zeroize();
        }
        d.progress = None;
        d.views = None;
        d.likes = None;
        self.reindex(&key);
        self.deletion_pending = true;
        self.touch();
        Ok(())
    }

    /// Open tabs without page text / without a screenshot.
    pub fn missing(&self) -> (Vec<(i64, String)>, Vec<(i64, String)>) {
        let mut no_text = Vec::new();
        let mut no_thumb = Vec::new();
        for t in self.tabs.values() {
            if let Some(d) = self.docs.get(&t.url) {
                if !d.has_text && !t.discarded {
                    no_text.push((t.tab_id, t.url.clone()));
                }
                if d.thumb.is_none() {
                    no_thumb.push((t.tab_id, t.url.clone()));
                }
            }
        }
        (no_text, no_thumb)
    }

    /// The URL the page reports must be the URL its tab currently has, so a
    /// page can't write text into another tab's record.
    fn key_for(&self, tab_id: i64, url: &str) -> Result<String, Rejected> {
        let tab = self.tabs.get(&tab_id).ok_or(Rejected::UnknownTab)?;
        if !self.policy.allows(url) {
            return Err(Rejected::Denied);
        }
        let key = scrub::scrub_url(url).ok_or(Rejected::Denied)?;
        if key != tab.url {
            return Err(Rejected::UrlMismatch);
        }
        if self.policy.paused {
            return Err(Rejected::Paused);
        }
        Ok(key)
    }

    #[cfg(test)]
    pub fn page_text(&mut self, tab_id: i64, url: &str, title: &str, text: &str, extras: Extras) -> Result<(), Rejected> {
        self.page_text_prepared(tab_id, url, Prepared::new(title, text, extras))
    }

    pub fn page_text_prepared(&mut self, tab_id: i64, url: &str, p: Prepared) -> Result<(), Rejected> {
        let key = self.key_for(tab_id, url)?;
        let Some(d) = self.docs.get_mut(&key) else { return Err(Rejected::UnknownTab) };
        if !p.title.is_empty() {
            d.title.zeroize();
            d.title = p.title;
        }
        d.text.zeroize();
        d.text = p.text;
        d.has_text = true;
        d.sensitive = false;
        d.channel = p.channel;
        d.description = p.description;
        d.duration = p.duration;
        d.progress = p.progress;
        d.views = p.views;
        d.likes = p.likes;
        d.headings = p.headings;
        self.reindex(&key);
        self.touch();
        Ok(())
    }

    pub fn screenshot(&mut self, tab_id: i64, url: &str, image_base64: String, fallback: bool) -> Result<(), Rejected> {
        let key = self.key_for(tab_id, url)?;
        let ok_magic = image_base64.starts_with("/9j/") || image_base64.starts_with("UklGR");
        let ok_chars = image_base64.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=');
        if image_base64.len() > MAX_THUMB_B64 || !ok_magic || !ok_chars {
            return Err(Rejected::BadImage);
        }
        let Some(d) = self.docs.get_mut(&key) else { return Err(Rejected::UnknownTab) };
        if fallback && d.thumb.is_some() && !d.thumb_fallback {
            return Ok(()); // keep the real screenshot
        }
        d.thumb_fallback = fallback;
        if let Some(old) = d.thumb.as_mut() {
            old.zeroize();
        }
        d.thumb = Some(image_base64);
        d.thumb_rev += 1;
        self.touch();
        Ok(())
    }

    pub fn thumbnail(&self, key: &str) -> Option<String> {
        self.docs.get(key).and_then(|d| d.thumb.clone())
    }

    /// Primary tab for a page: active > audible > most recently accessed.
    fn cmp_primary(a: &TabInfo, b: &TabInfo) -> std::cmp::Ordering {
        (a.active, a.audible)
            .cmp(&(b.active, b.audible))
            .then_with(|| a.last_accessed.total_cmp(&b.last_accessed))
            .then_with(|| a.tab_id.cmp(&b.tab_id))
    }

    /// Best open tab showing this page (kept first when deduplicating).
    fn best_tab(&self, key: &str) -> Option<&TabInfo> {
        self.tabs.values().filter(|t| t.url == key).max_by(|a, b| Self::cmp_primary(a, b))
    }

    fn hit(&self, d: &DocRec, t: &TabInfo, score: f32, snippet: Vec<Span>) -> Hit {
        let mut dupes: Vec<&TabInfo> = self
            .tabs
            .values()
            .filter(|o| o.url == d.key && o.tab_id != t.tab_id)
            .collect();
        dupes.sort_by(|a, b| a.last_accessed.total_cmp(&b.last_accessed).then_with(|| a.tab_id.cmp(&b.tab_id)));
        let duplicate_tab_ids = dupes.into_iter().map(|o| o.tab_id).collect();
        Hit {
            key: d.key.clone(),
            tab_id: t.tab_id,
            window_id: t.window_id,
            url: d.url.clone(),
            title: if d.title.is_empty() { d.url.clone() } else { d.title.clone() },
            tab_title: t.title.clone(),
            site: d.site.clone(),
            channel: d.channel.clone(),
            duration: d.duration.clone(),
            progress: d.progress,
            views: d.views,
            likes: d.likes,
            snippet,
            score,
            has_thumbnail: d.thumb.is_some(),
            thumb_rev: d.thumb_rev,
            has_text: d.has_text,
            discarded: t.discarded,
            active: t.active,
            audible: t.audible,
            muted: t.muted,
            duplicate_tab_ids,
            content_top: t.content_top,
            last_accessed: t.last_accessed,
        }
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<Hit> {
        let limit = limit.clamp(1, 200);
        let mut out = Vec::new();
        for f in self.index.search(query, limit) {
            let Some(key) = self.keys.get(&f.id) else { continue };
            let (Some(d), Some(t)) = (self.docs.get(key), self.best_tab(key)) else { continue };
            // Only scan text where the match actually is.
            let snippet = (if f.in_field(Field::Body) { snippet(&d.text, &f.matched) } else { None })
                .or_else(|| {
                    f.in_field(Field::Description)
                        .then(|| d.description.as_deref().and_then(|s| snippet(s, &f.matched)))
                        .flatten()
                })
                .unwrap_or_default();
            out.push(self.hit(d, t, f.score, snippet));
        }
        out
    }

    pub fn list(&self, limit: usize) -> Vec<Hit> {
        let mut tabs: Vec<&TabInfo> = self.tabs.values().collect();
        tabs.sort_by(|a, b| b.last_accessed.total_cmp(&a.last_accessed));
        let mut seen = HashSet::new();
        tabs.into_iter()
            .filter(|t| seen.insert(t.url.clone()))
            .filter_map(|t| {
                let d = self.docs.get(&t.url)?;
                let best = self.best_tab(&t.url).unwrap_or(t);
                Some(self.hit(d, best, 0.0, Vec::new()))
            })
            .take(limit.clamp(1, MAX_TABS))
            .collect()
    }

    pub fn window_of(&self, tab_id: i64) -> Option<i64> {
        self.tabs.get(&tab_id).map(|t| t.window_id)
    }

    /// Adds the host to the denylist and deletes everything indexed for it.
    pub fn forget_site(&mut self, host: &str) -> std::io::Result<Option<String>> {
        let added = self.policy.add(host)?;
        if added.is_some() {
            let policy = &self.policy;
            self.tabs.retain(|_, t| policy.allows(&t.url));
            self.closing.retain(|_, t| policy.allows(&t.url));
            self.reconcile();
            self.touch();
        }
        Ok(added)
    }

    /// Removes the host from the denylist so it may be indexed again.
    pub fn allow_site(&mut self, host: &str) -> std::io::Result<Option<String>> {
        let removed = self.policy.remove(host)?;
        if removed.is_some() {
            self.touch();
        }
        Ok(removed)
    }

    pub fn wipe(&mut self) {
        self.epoch += 1;
        self.browser_synced = false; // the browser resends everything
        self.scan_active = false;
        self.scan_done = 0;
        self.scan_total = 0;
        self.host_permission = true;
        self.closing.clear();
        self.tabs.clear();
        self.docs.clear();
        self.ids.clear();
        self.keys.clear();
        self.index.clear();
        self.key = None;
        self.keyring = Keyring::Pending;
        self.touch();
    }

    /// The snapshot as JSON, serialized straight from the live data (no
    /// copy of all page text). Zeroized by the caller after encryption.
    pub fn snapshot_json(&self) -> zeroize::Zeroizing<Vec<u8>> {
        #[derive(serde::Serialize)]
        struct SnapshotRef<'a> {
            version: u32,
            tabs: Vec<&'a TabInfo>,
            docs: Vec<&'a DocRec>,
        }
        let r = SnapshotRef { version: SNAPSHOT_VERSION, tabs: self.tabs.values().collect(), docs: self.docs.values().collect() };
        zeroize::Zeroizing::new(serde_json::to_vec(&r).expect("serializing plain data"))
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            version: SNAPSHOT_VERSION,
            tabs: self.tabs.values().cloned().collect(),
            docs: self.docs.values().cloned().collect(),
        }
    }

    /// Merges a snapshot read at startup (or once the keyring unlocked).
    /// If the browser already told us what is open, only pages it still has
    /// open are taken from the snapshot; otherwise the snapshot's tabs stand
    /// in until the browser connects and reconciles.
    pub fn restore(&mut self, snap: Snapshot) {
        if !self.browser_synced {
            for t in snap.tabs {
                if let Some(t) = self.admit(t) {
                    self.tabs.entry(t.tab_id).or_insert(t);
                }
            }
        }
        let open: HashSet<String> = self.tabs.values().map(|t| t.url.clone()).collect();
        for mut d in snap.docs {
            if !open.contains(&d.key) || !self.policy.allows(&d.url) {
                continue;
            }
            let better = match self.docs.get(&d.key) {
                None => true,
                Some(cur) => !cur.sensitive && !cur.has_text && d.has_text,
            };
            if better {
                if d.thumb.is_none() {
                    if let Some(cur) = self.docs.get(&d.key) {
                        if cur.thumb.is_some() {
                            d.thumb = cur.thumb.clone();
                            d.thumb_fallback = cur.thumb_fallback;
                            d.thumb_rev = cur.thumb_rev;
                        }
                    }
                }
                let key = d.key.clone();
                self.docs.insert(key.clone(), d);
                self.reindex(&key);
            }
        }
        self.reconcile();
        self.touch();
    }
}

/// A window of text around the first matched word, matched words marked.
fn snippet(text: &str, matched: &HashSet<String>) -> Option<Vec<Span>> {
    let first = text::tokens(text).find(|t| matched.contains(&t.term))?;
    let mut start = first.start.saturating_sub(SNIPPET_BEFORE);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (first.end + SNIPPET_AFTER).min(text.len());
    while !text.is_char_boundary(end) {
        end += 1;
    }
    // Don't start or end mid-word.
    if start > 0 {
        if let Some(sp) = text[start..first.start].find(' ') {
            start += sp + 1;
        }
    }
    if end < text.len() {
        if let Some(sp) = text[first.end..end].rfind(' ') {
            end = first.end + sp;
        }
    }
    let window = &text[start..end];
    let mut spans = Vec::new();
    let mut pos = 0;
    if start > 0 {
        spans.push(Span { text: "… ".into(), hit: false });
    }
    for t in text::tokens(window) {
        if matched.contains(&t.term) {
            if t.start > pos {
                spans.push(Span { text: window[pos..t.start].into(), hit: false });
            }
            spans.push(Span { text: window[t.start..t.end].into(), hit: true });
            pos = t.end;
        }
    }
    if pos < window.len() {
        spans.push(Span { text: window[pos..].into(), hit: false });
    }
    if end < text.len() {
        spans.push(Span { text: " …".into(), hit: false });
    }
    Some(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(id: i64, url: &str, title: &str) -> TabInfo {
        TabInfo {
            tab_id: id,
            window_id: 1,
            url: url.into(),
            title: title.into(),
            active: false,
            discarded: false,
            last_accessed: id as f64,
            incognito: false,
            audible: false,
            muted: false,
            content_top: 0.0,
        }
    }

    const YT: &str = "https://www.youtube.com/watch?v=abc123";

    #[test]
    fn one_active_tab_per_window() {
        let mut s = State::new(Policy::defaults());
        s.tab_updated(TabInfo { active: true, ..tab(1, "https://a.example/", "A") }).unwrap();
        s.tab_updated(TabInfo { active: true, window_id: 2, ..tab(3, "https://c.example/", "C") }).unwrap();
        // Switching to tab 2 in window 1: Chrome reports only tab 2.
        s.tab_updated(TabInfo { active: true, ..tab(2, "https://b.example/", "B") }).unwrap();
        let active: Vec<i64> = s.tabs.values().filter(|t| t.active).map(|t| t.tab_id).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        assert_eq!(active, vec![2, 3]);
    }

    fn state() -> State {
        let mut s = State::new(Policy::defaults());
        s.set_tabs(vec![
            tab(1, YT, "He reacts to the new patch - YouTube"),
            tab(2, "https://news.example.org/a", "Some article"),
            tab(3, "https://www.dnb.no/privat", "DNB"),
            TabInfo { incognito: true, ..tab(4, "https://secret.example/", "Incognito") },
        ])
        .unwrap();
        s
    }

    #[test]
    fn finds_channel_field() {
        let mut s = state();
        assert!(s.search("techtalk", 10).is_empty());
        s.page_text(1, YT, "", "Comments: great video", Extras {
            channel: Some("TechTalk Lab".into()),
            ..Default::default()
        })
        .unwrap();
        let hits = s.search("techtalk", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].tab_id, 1);
        assert_eq!(hits[0].channel.as_deref(), Some("TechTalk Lab"));
    }

    #[test]
    fn page_title_survives_tab_title_updates() {
        let mut s = state();
        s.page_text(1, YT, "He reacts to the new patch", "body", Extras::default()).unwrap();
        s.tab_updated(tab(1, YT, "(3) He reacts to the new patch - YouTube")).unwrap();
        assert_eq!(s.search("patch", 10)[0].title, "He reacts to the new patch");
        assert_eq!(s.search("patch", 10)[0].tab_title, "(3) He reacts to the new patch - YouTube");
    }

    #[test]
    fn denied_and_incognito_never_kept() {
        let s = state();
        assert_eq!(s.tabs.len(), 2);
        assert!(s.search("dnb", 10).is_empty());
        assert!(s.search("incognito", 10).is_empty());
    }

    #[test]
    fn unloaded_tabs_found_by_title() {
        let s = state();
        assert_eq!(s.search("article", 10)[0].tab_id, 2);
        assert!(!s.search("article", 10)[0].has_text);
    }

    #[test]
    fn closing_deletes_text_and_screenshot() {
        let mut s = state();
        s.page_text(2, "https://news.example.org/a", "", "zebracanary text", Extras::default()).unwrap();
        s.screenshot(2, "https://news.example.org/a", "/9j/AAAA".into(), false).unwrap();
        assert_eq!(s.search("zebracanary", 10).len(), 1);
        s.tab_closed(2, false);
        assert!(s.search("zebracanary", 10).is_empty());
        assert!(s.thumbnail("https://news.example.org/a").is_none());
        let snap = serde_json::to_string(&s.snapshot()).unwrap();
        assert!(!snap.contains("zebracanary"));
    }

    #[test]
    fn window_close_vs_chrome_quit() {
        // Window closed, browser still there after the grace period: deleted.
        let mut s = state();
        s.page_text(2, "https://news.example.org/a", "", "closedwindowtext", Extras::default()).unwrap();
        assert!(s.tab_closed(2, true));
        assert!(s.search("closedwindowtext", 10).is_empty(), "hidden at once");
        s.expire_closing(&[2]);
        assert!(!serde_json::to_string(&s.snapshot()).unwrap().contains("closedwindowtext"));

        // Chrome quit (browser gone during the grace period): kept for restore.
        let mut s = state();
        s.page_text(2, "https://news.example.org/a", "", "restoretext", Extras::default()).unwrap();
        s.tab_closed(2, true);
        s.browser_gone();
        assert_eq!(s.search("restoretext", 10).len(), 1);
    }

    #[test]
    fn sensitive_page_drops_text_and_screenshot() {
        let mut s = state();
        let u = "https://news.example.org/a";
        s.page_text(2, u, "", "secretformtext", Extras::default()).unwrap();
        s.screenshot(2, u, "/9j/AAAA".into(), false).unwrap();
        s.sensitive(2, u).unwrap();
        assert!(s.search("secretformtext", 10).is_empty());
        assert!(s.thumbnail(u).is_none());
        assert_eq!(s.search("article", 10).len(), 1, "still findable by title");
        assert_eq!(s.sensitive(2, "https://other.example/"), Err(Rejected::UrlMismatch));
    }

    #[test]
    fn paused_records_nothing_new() {
        let mut s = state();
        s.policy.paused = true;
        s.tab_updated(tab(7, "https://new.example.com/", "Brand new")).unwrap();
        assert!(s.search("brand", 10).is_empty());
        s.tab_updated(tab(2, "https://news.example.org/other", "Moved on")).unwrap();
        assert!(s.search("moved", 10).is_empty(), "navigation while paused isn't recorded");
        s.tab_closed(1, false); // removals still work
        assert!(s.tabs.get(&1).is_none());
    }

    #[test]
    fn titles_and_headings_are_redacted() {
        let mut s = state();
        let sample_key = format!("Key {}_{}_{}", "sk", "live", "51H8abcDEFghiJKLmnoPQRstuVWXyz0123");
        s.page_text(2, "https://news.example.org/a", "Card 4111 1111 1111 1111", "x", Extras {
            headings: vec![sample_key],
            ..Default::default()
        })
        .unwrap();
        let snap = serde_json::to_string(&s.snapshot()).unwrap();
        assert!(!snap.contains("4111") && !snap.contains("sk_live"));
    }

    #[test]
    fn navigating_away_deletes_old_page() {
        let mut s = state();
        s.page_text(2, "https://news.example.org/a", "", "oldpagetext", Extras::default()).unwrap();
        s.tab_updated(tab(2, "https://news.example.org/b", "B")).unwrap();
        assert!(s.search("oldpagetext", 10).is_empty());
    }

    #[test]
    fn page_cannot_write_into_other_tab() {
        let mut s = state();
        assert_eq!(
            s.page_text(1, "https://news.example.org/a", "", "x", Extras::default()),
            Err(Rejected::UrlMismatch)
        );
        assert_eq!(s.page_text(99, YT, "", "x", Extras::default()), Err(Rejected::UnknownTab));
        assert_eq!(s.page_text(3, "https://www.dnb.no/privat", "", "x", Extras::default()), Err(Rejected::UnknownTab));
    }

    #[test]
    fn paused_ignores_text() {
        let mut s = state();
        s.policy.paused = true;
        assert_eq!(s.page_text(1, YT, "", "x", Extras::default()), Err(Rejected::Paused));
    }

    #[test]
    fn screenshots_validated_not_decoded() {
        let mut s = state();
        assert_eq!(s.screenshot(1, YT, "PHN2Zz4=".into(), false), Err(Rejected::BadImage)); // "<svg>"
        assert_eq!(s.screenshot(1, YT, "/9j/<script>".into(), false), Err(Rejected::BadImage));
        assert!(s.screenshot(1, YT, "/9j/4AAQSkZJRg==".into(), false).is_ok());
        // a stand-in never replaces a real screenshot; a real one replaces a stand-in
        assert!(s.screenshot(1, YT, "/9j/COVER".into(), true).is_ok());
        assert_eq!(s.thumbnail("https://www.youtube.com/watch?v=abc123").unwrap(), "/9j/4AAQSkZJRg==");
    }

    #[test]
    fn text_is_redacted_and_cleaned() {
        let mut s = state();
        s.page_text(2, "https://news.example.org/a", "T\u{202E}itle", "pay 4111 1111 1111 1111 now\u{0007}", Extras::default())
            .unwrap();
        let snap = serde_json::to_string(&s.snapshot()).unwrap();
        assert!(!snap.contains("4111"));
        assert!(!snap.contains("\\u202e") && !snap.contains('\u{202E}'));
    }

    #[test]
    fn snippet_marks_hits() {
        let mut s = state();
        let text = format!("{} the quick brown fox jumps {}", "pad ".repeat(40), "tail ".repeat(40));
        s.page_text(2, "https://news.example.org/a", "", &text, Extras::default()).unwrap();
        let h = &s.search("fox", 10)[0];
        let hits: Vec<_> = h.snippet.iter().filter(|s| s.hit).map(|s| s.text.as_str()).collect();
        assert_eq!(hits, ["fox"]);
        assert!(h.snippet.first().unwrap().text.starts_with('…'));
    }

    #[test]
    fn forget_site_deletes_existing() {
        let mut s = state();
        s.page_text(2, "https://news.example.org/a", "", "forgetme", Extras::default()).unwrap();
        s.forget_site("example.org").unwrap();
        assert!(s.search("forgetme", 10).is_empty());
        assert!(s.tabs.get(&2).is_none());
    }

    #[test]
    fn restore_keeps_only_open_pages() {
        let mut s = state();
        s.page_text(1, YT, "", "restoredtext", Extras::default()).unwrap();
        s.page_text(2, "https://news.example.org/a", "", "closedtext", Extras::default()).unwrap();
        let snap = s.snapshot();

        let mut fresh = State::new(Policy::defaults());
        // Chrome restarted: new tab ids, only the YouTube tab is still open.
        fresh.set_tabs(vec![tab(10, YT, "He reacts")]).unwrap();
        fresh.restore(snap);
        assert_eq!(fresh.search("restoredtext", 10)[0].tab_id, 10);
        assert!(fresh.search("closedtext", 10).is_empty());
    }

    #[test]
    fn progress_sanitized_and_allow_site() {
        let mut s = state();
        s.page_text(1, YT, "", "video", Extras { progress: Some(f32::NAN), ..Default::default() }).unwrap();
        assert_eq!(s.list(10)[0].progress, None);
        s.page_text(1, YT, "", "video", Extras { progress: Some(1.5), ..Default::default() }).unwrap();
        assert_eq!(s.list(10)[0].progress, None);
        s.page_text(1, YT, "", "video", Extras { progress: Some(0.42), views: Some(1_234_567), likes: Some(48_231), ..Default::default() }).unwrap();
        let hit = &s.search("video", 10)[0];
        assert!((hit.progress.unwrap() - 0.42).abs() < 1e-5);
        assert_eq!(hit.views, Some(1_234_567));
        assert_eq!(hit.likes, Some(48_231));
        let listed = s.list(10).into_iter().find(|h| h.tab_id == 1).unwrap();
        assert_eq!(listed.views, Some(1_234_567));
        assert_eq!(listed.likes, Some(48_231));

        s.forget_site("example.org").unwrap();
        assert!(!s.policy.allows("https://news.example.org/a"));
        assert_eq!(s.allow_site("example.org").unwrap().as_deref(), Some("example.org"));
        assert!(s.policy.allows("https://news.example.org/a"));
    }

    #[test]
    fn unread_tab_ids_excludes_indexed_and_sensitive() {
        let mut s = State::new(Policy::defaults());
        let mut t1 = tab(1, YT, "Indexed");
        t1.last_accessed = 100.0;
        let mut t2 = tab(2, "https://news.example.org/b", "Discarded unread");
        t2.discarded = true;
        t2.last_accessed = 200.0;
        let mut t3 = tab(3, "https://news.example.org/c", "Sensitive");
        t3.last_accessed = 300.0;
        let mut t4 = tab(4, "https://news.example.org/b", "Duplicate unread");
        t4.last_accessed = 400.0;
        s.set_tabs(vec![t1, t2, t3, t4]).unwrap();
        s.page_text(1, YT, "", "hello", Extras::default()).unwrap();
        s.sensitive(3, "https://news.example.org/c").unwrap();
        // t2 and t4 share a URL; t4 is more recent, t1 is already read, t3 is sensitive.
        assert_eq!(s.unread_tab_ids(), vec![4]);
        assert_eq!(s.unread_count(), 1);
    }

    #[test]
    fn duplicate_tabs_prefer_active_or_audible_and_track_extras() {
        let mut s = State::new(Policy::defaults());
        let mut t1 = tab(1, "https://example.com/a?utm_source=x", "Old active");
        t1.active = true;
        t1.last_accessed = 10.0;
        let mut t2 = tab(2, "https://example.com/a", "Muted older");
        t2.muted = true;
        t2.last_accessed = 20.0;
        let mut t3 = tab(3, "https://example.com/a?fbclid=99", "Newest background");
        t3.last_accessed = 30.0;
        let mut t4 = tab(4, "https://other.example/b", "Other muted");
        t4.muted = true;
        t4.last_accessed = 40.0;
        s.set_tabs(vec![t1, t2, t3, t4]).unwrap();

        let listed = s.list(20);
        assert_eq!(listed.len(), 2);
        let dup_hit = listed.iter().find(|h| h.key == "https://example.com/a").unwrap();
        assert_eq!(dup_hit.tab_id, 1, "active tab is kept as primary");
        assert_eq!(dup_hit.duplicate_tab_ids, vec![2, 3]);

        let other_hit = listed.iter().find(|h| h.key == "https://other.example/b").unwrap();
        assert!(other_hit.muted);
        assert!(other_hit.duplicate_tab_ids.is_empty());
    }

    #[test]
    fn adversarial_forget_site_purges_closing_tabs_and_blocks_resurrection() {
        let mut s = state();
        s.page_text(2, "https://news.example.org/a", "", "bankstatementcanary", Extras::default()).unwrap();
        assert!(s.tab_closed(2, true));
        s.forget_site("news.example.org").unwrap();
        s.browser_gone();
        assert!(s.search("bankstatementcanary", 10).is_empty(), "forgotten site resurrected from self.closing");
        assert!(!serde_json::to_string(&s.snapshot()).unwrap().contains("bankstatementcanary"));
    }

    #[test]
    fn adversarial_restore_must_not_resurrect_sensitive_page() {
        let mut s = state();
        s.page_text(2, "https://news.example.org/a", "", "oldpublictext", Extras::default()).unwrap();
        let snap = s.snapshot();

        let mut fresh = State::new(Policy::defaults());
        fresh.set_tabs(vec![tab(20, "https://news.example.org/a", "Login")]).unwrap();
        fresh.sensitive(20, "https://news.example.org/a").unwrap();
        fresh.restore(snap);
        assert!(fresh.search("oldpublictext", 10).is_empty(), "restore overwrote sensitive page with cached text");
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// cargo test --release -p tab-searchd -- --ignored --nocapture bench
    #[test]
    #[ignore]
    fn bench_2000_pages() {
        let words: Vec<String> = (0..30_000).map(|i| format!("w{:x}ord{}", i * 7919 % 65_521, i % 97)).collect();
        let mut s = State::new(Policy::defaults());
        let tabs: Vec<TabInfo> = (0..2000)
            .map(|i| TabInfo {
                tab_id: i,
                window_id: 1,
                url: format!("https://site{}.example.org/page/{i}", i % 50),
                title: format!("Page {i} about {}", words[i as usize * 13 % words.len()]),
                active: false,
                discarded: false,
                last_accessed: i as f64,
                incognito: false,
                audible: false,
                muted: false,
                content_top: 0.0,
            })
            .collect();
        let t = std::time::Instant::now();
        let mut prep = std::time::Duration::ZERO;
        s.set_tabs(tabs.clone()).unwrap();
        for tab in &tabs {
            // ~20 KB of text per page, Zipf-ish word mix
            let mut text = String::with_capacity(20_000);
            let mut x = tab.tab_id as usize * 2654435761 % 1_000_003;
            while text.len() < 20_000 {
                x = (x * 1103515245 + 12345) % 2_147_483_648;
                let r = x % 1000;
                let idx = if r < 600 { r % 300 } else { x % words.len() };
                text.push_str(&words[idx]);
                text.push(' ');
            }
            if tab.tab_id == 1234 {
                text.push_str(" techtalk explains ");
            }
            let t0 = std::time::Instant::now();
            let p = Prepared::new("", &text, Extras::default());
            prep += t0.elapsed();
            s.page_text_prepared(tab.tab_id, &tab.url, p).unwrap();
        }
        println!("indexed 2000 pages × 20 KB in {:?} (cleaning+redaction outside the lock: {prep:?})", t.elapsed());
        let queries = ["techtalk", "techt", "techtakl", "page", "w1ord1 w2", "about", "nothingmatches"];
        for q in queries {
            let t = std::time::Instant::now();
            let n = 50;
            let mut hits = 0;
            for _ in 0..n {
                hits = s.search(q, 50).len();
            }
            println!("{q:>16}: {:>7.2} ms/search, {hits} hits", t.elapsed().as_secs_f64() * 1000.0 / n as f64);
        }
        let rss = std::fs::read_to_string("/proc/self/status").unwrap();
        println!("{}", rss.lines().find(|l| l.starts_with("VmRSS")).unwrap());
    }
}
