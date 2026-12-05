//! The Unix socket at $XDG_RUNTIME_DIR/tab-search/sock (directory 0700,
//! socket 0600, RAM-backed). Every connection is checked with SO_PEERCRED:
//! only processes of the same user get in. The first message must be
//! `hello`; anything malformed closes the connection.

use crate::keyring::{self, KeyState};
use tab_search_harden::Report;
use crate::state::{Keyring, State};
use crate::store::{self, Loaded};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tab_search_proto::{PROTOCOL_VERSION, Reply, Request, Role, StatusInfo, read_msg, write_msg};

const MAX_VIEWERS: usize = 16;
const MAX_SOCKETS: usize = 24;
const VIEWER_IDLE: Duration = Duration::from_secs(120);
/// Ordinary changes (new text, screenshots) are saved at most this often.
const SAVE_DELAY: Duration = Duration::from_secs(180);
/// Deletions are saved this soon, so a closed tab is gone from the file
/// within seconds; closing several tabs gives one write.
const DELETE_SAVE_DELAY: Duration = Duration::from_secs(2);
const KEYRING_RETRY: Duration = Duration::from_secs(30);
/// A closed window's tabs are deleted after this, unless the browser
/// disconnected meanwhile (Chrome quitting: they're kept for its restore).
/// Most tabs one Gather moves.
const GATHER_MAX: usize = 500;
const CLOSE_GRACE: Duration = Duration::from_secs(8);
/// Chrome must read what we push within this, or the push fails.
const BROWSER_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Paths {
    pub state_dir: PathBuf,
    pub config_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl Paths {
    pub fn store(&self) -> PathBuf {
        self.state_dir.join("store.bin")
    }
    pub fn socket(&self) -> PathBuf {
        self.runtime_dir.join("sock")
    }
}

type Writer = Arc<Mutex<UnixStream>>;

pub struct Shared {
    pub state: Mutex<State>,
    pub changed: Condvar,
    pub paths: Paths,
    pub report: Report,
    browser: Mutex<Option<(u64, Writer)>>,
    connections: AtomicUsize,
    viewers: AtomicUsize,
    next_conn: AtomicU64,
    keyring_busy: AtomicBool,
    keyring_last: Mutex<Option<Instant>>,
    pub shutting_down: AtomicBool,
    /// One snapshot write at a time (writer thread vs. shutdown).
    save_lock: Mutex<()>,
    session_bus: Mutex<String>,
}

pub fn peer_uid(s: &UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(dir)?;
    if meta.uid() != unsafe { libc::getuid() } {
        return Err(io::Error::other(format!("{} is not owned by us", dir.display())));
    }
    Ok(())
}

/// Binds the socket. Refuses to steal it from a daemon that is running.
pub fn bind(paths: &Paths) -> io::Result<UnixListener> {
    ensure_private_dir(&paths.runtime_dir)?;
    let sock = paths.socket();
    if sock.exists() {
        if UnixStream::connect(&sock).is_ok() {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, "tab-searchd is already running"));
        }
        std::fs::remove_file(&sock)?;
    }
    let l = UnixListener::bind(&sock)?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

impl Shared {
    pub fn new(state: State, paths: Paths, report: Report) -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(state),
            changed: Condvar::new(),
            paths,
            report,
            browser: Mutex::new(None),
            connections: AtomicUsize::new(0),
            viewers: AtomicUsize::new(0),
            next_conn: AtomicU64::new(1),
            keyring_busy: AtomicBool::new(false),
            keyring_last: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            save_lock: Mutex::new(()),
            session_bus: Mutex::new("checking".into()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Gets the key from the keyring in the background; loads the snapshot
    /// once it has it. Never blocks a request.
    pub fn try_keyring(self: &Arc<Self>) {
        {
            let st = self.lock();
            if st.key.is_some() || st.keyring == Keyring::Unavailable {
                return;
            }
        }
        {
            let mut last = self.keyring_last.lock().unwrap();
            if last.is_some_and(|t| t.elapsed() < KEYRING_RETRY) {
                return;
            }
            *last = Some(Instant::now());
        }
        if self.keyring_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = self.clone();
        let epoch = self.lock().epoch;
        std::thread::spawn(move || {
            *this.session_bus.lock().unwrap() = keyring::session_bus_check();
            let result = keyring::get_or_create();
            // Decrypt and parse before taking the lock: searches don't stall.
            let loaded = match &result {
                KeyState::Ready(key) => Some(store::load(&this.paths.store(), key)),
                _ => None,
            };
            let mut st = this.lock();
            if st.epoch != epoch {
                // Wiped while we were asking: this key and snapshot are gone.
                drop(st);
                this.keyring_busy.store(false, Ordering::SeqCst);
                return;
            }
            match result {
                KeyState::Ready(key) => {
                    match loaded {
                        Some(Loaded::Ok(snap)) => st.restore(snap),
                        Some(Loaded::Unreadable) => {
                            // Encrypted with a key that no longer exists, or damaged.
                            eprintln!("tab-searchd: snapshot unreadable; discarded");
                            let _ = std::fs::remove_file(this.paths.store());
                        }
                        _ => {}
                    }
                    st.key = Some(key);
                    st.keyring = Keyring::Ready;
                    st.generation += 1;
                    eprintln!("tab-searchd: keyring ready; {} pages restored", st.text_count());
                }
                KeyState::Locked => {
                    if st.keyring != Keyring::Locked {
                        eprintln!("tab-searchd: keyring locked; running RAM-only until it unlocks");
                    }
                    st.keyring = Keyring::Locked;
                }
                KeyState::Unavailable(e) => {
                    eprintln!("tab-searchd: keyring unavailable ({e}); running RAM-only");
                    st.keyring = Keyring::Unavailable;
                }
            }
            drop(st);
            this.changed.notify_all();
            this.keyring_busy.store(false, Ordering::SeqCst);
        });
    }

    /// Writes the snapshot when something changed: at most once per
    /// SAVE_DELAY, and sleeps (no wakeups) while nothing changes.
    pub fn writer_loop(self: &Arc<Self>) {
        let mut saved = 0u64;
        let mut last_save: Option<Instant> = None;
        loop {
            let mut st = self.lock();
            while (st.generation == saved || st.key.is_none()) && !self.shutting_down.load(Ordering::SeqCst) {
                st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if self.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            if st.deletion_pending {
                let (g, _) = self.changed.wait_timeout(st, DELETE_SAVE_DELAY).unwrap_or_else(|e| e.into_inner());
                if self.shutting_down.load(Ordering::SeqCst) {
                    return;
                }
                let generation = g.generation;
                drop(g);
                self.save_now();
                saved = generation;
                last_save = Some(Instant::now());
                continue;
            }
            if let Some(t) = last_save {
                let wait = SAVE_DELAY.saturating_sub(t.elapsed());
                if !wait.is_zero() {
                    let (g, _) = self.changed.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
                    drop(g);
                    continue;
                }
            }
            let generation = st.generation;
            drop(st);
            self.save_now();
            saved = generation;
            last_save = Some(Instant::now());
        }
    }

    pub fn save_now(&self) {
        let _one_at_a_time = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = self.lock();
        let Some(key) = st.key.as_ref().and_then(|k| store::Key::from_bytes(k.bytes())) else { return };
        let json = st.snapshot_json();
        st.deletion_pending = false;
        drop(st);
        if let Err(e) = store::save_json(&self.paths.store(), &key, &json) {
            eprintln!("tab-searchd: saving snapshot failed: {}", e.kind());
        }
    }

    fn status(&self) -> StatusInfo {
        let st = self.lock();
        StatusInfo {
            version: env!("CARGO_PKG_VERSION").into(),
            open_tabs: st.tabs.len() as u32,
            indexed_pages: st.text_count() as u32,
            thumbnails: st.thumb_count() as u32,
            browser_connected: self.browser.lock().unwrap().is_some(),
            keyring_locked: st.key.is_none(),
            paused: st.policy.paused,
            youtube_covers: st.policy.youtube_covers,
            network_isolated: self.report.network_isolated,
            landlock: self.report.landlock.clone(),
            dumpable: self.report.dumpable,
            session_bus: self.session_bus.lock().unwrap().clone(),
            unread_tabs: st.unread_count() as u32,
            scan_active: st.scan_active,
            scan_done: st.scan_done,
            scan_total: st.scan_total,
            host_permission: st.host_permission,
            generation: st.generation,
        }
    }

    fn push_to_browser(&self, reply: &Reply) -> bool {
        let w = self.browser.lock().unwrap().as_ref().map(|(_, w)| w.clone());
        match w {
            Some(w) => write_msg(&mut *w.lock().unwrap(), reply).is_ok(),
            None => false,
        }
    }

    fn policy_reply(&self) -> Reply {
        let st = self.lock();
        Reply::Policy {
            deny: st.policy.deny.clone(),
            paused: st.policy.paused,
            youtube_covers: st.policy.youtube_covers,
        }
    }

    fn browser_conn(&self) -> Option<u64> {
        self.browser.lock().unwrap().as_ref().map(|(id, _)| *id)
    }

    fn handle_request(self: &Arc<Self>, conn: u64, role: Role, req: Request) -> Reply {
        use Request::*;
        let browser_only = matches!(
            req,
            Tabs { .. } | TabUpdated { .. } | TabClosed { .. } | PageText { .. } | Screenshot { .. } | Sensitive { .. } | Missing | ScanProgress { .. } | HostPermission { .. }
        );
        if browser_only && role != Role::Browser {
            return Reply::Error { code: "forbidden".into() };
        }
        let changed = |r: Result<(), crate::state::Rejected>| match r {
            Ok(()) => Reply::Ok,
            Err(e) => Reply::Error { code: e.code().into() },
        };
        let reply = match req {
            Hello { .. } => Reply::Error { code: "already_greeted".into() },
            Tabs { tabs } => changed(self.lock().set_tabs(tabs)),
            TabUpdated { tab } => changed(self.lock().tab_updated(tab)),
            TabClosed { tab_id, window_closing } => {
                let parked = self.lock().tab_closed(tab_id, window_closing);
                if parked {
                    // Still the same browser connection after the grace
                    // period: the window was closed, not Chrome quit.
                    let this = self.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(CLOSE_GRACE);
                        if this.browser_conn() == Some(conn) {
                            this.lock().expire_closing(&[tab_id]);
                            this.changed.notify_all();
                        }
                    });
                }
                Reply::Ok
            }
            Sensitive { tab_id, url } => changed(self.lock().sensitive(tab_id, &url)),
            Missing => {
                let (no_text, no_thumbnail) = self.lock().missing();
                Reply::Missing { no_text, no_thumbnail }
            }
            ScanProgress { active, done, total } => {
                self.lock().set_scan_progress(active, done, total);
                Reply::Ok
            }
            HostPermission { granted } => {
                self.lock().host_permission = granted;
                Reply::Ok
            }
            PageText { tab_id, url, title, text, extras } => {
                let prepared = crate::state::Prepared::new(&title, &text, extras);
                changed(self.lock().page_text_prepared(tab_id, &url, prepared))
            }
            Screenshot { tab_id, url, image_base64, fallback } => {
                changed(self.lock().screenshot(tab_id, &url, image_base64, fallback))
            }
            Search { query, limit } => {
                let q: String = query.chars().take(256).collect();
                Reply::Results { hits: self.lock().search(&q, limit as usize) }
            }
            List { limit } => Reply::Results { hits: self.lock().list(limit as usize) },
            Thumbnail { key } => Reply::Thumbnail { image_base64: self.lock().thumbnail(&key) },
            Activate { tab_id } => {
                let window = self.lock().window_of(tab_id);
                match window {
                    None => Reply::Error { code: "unknown_tab".into() },
                    Some(window_id) => {
                        if self.push_to_browser(&Reply::ActivateTab { tab_id, window_id }) {
                            Reply::Ok
                        } else {
                            Reply::Error { code: "browser_not_connected".into() }
                        }
                    }
                }
            }
            CloseTab { tab_id } => {
                let known = self.lock().window_of(tab_id).is_some();
                if !known {
                    Reply::Error { code: "unknown_tab".into() }
                } else if self.push_to_browser(&Reply::CloseTab { tab_id }) {
                    Reply::Ok
                } else {
                    Reply::Error { code: "browser_not_connected".into() }
                }
            }
            CloseTabs { tab_ids } => {
                let known: Vec<i64> = {
                    let st = self.lock();
                    let mut seen = std::collections::HashSet::new();
                    tab_ids
                        .into_iter()
                        .filter(|id| st.window_of(*id).is_some() && seen.insert(*id))
                        .take(GATHER_MAX)
                        .collect()
                };
                if known.is_empty() {
                    Reply::Error { code: "unknown_tab".into() }
                } else if self.push_to_browser(&Reply::CloseTabs { tab_ids: known }) {
                    Reply::Ok
                } else {
                    Reply::Error { code: "browser_not_connected".into() }
                }
            }
            SetMuted { tab_id, muted } => {
                let known = self.lock().window_of(tab_id).is_some();
                if !known {
                    Reply::Error { code: "unknown_tab".into() }
                } else if self.push_to_browser(&Reply::SetMuted { tab_id, muted }) {
                    Reply::Ok
                } else {
                    Reply::Error { code: "browser_not_connected".into() }
                }
            }
            PauseAllMedia => {
                if self.push_to_browser(&Reply::PauseAllMedia) {
                    Reply::Ok
                } else {
                    Reply::Error { code: "browser_not_connected".into() }
                }
            }
            Gather { tab_ids } => {
                let known: Vec<i64> = {
                    let st = self.lock();
                    let mut seen = std::collections::HashSet::new();
                    tab_ids
                        .into_iter()
                        .filter(|id| st.window_of(*id).is_some() && seen.insert(*id))
                        .take(GATHER_MAX)
                        .collect()
                };
                if known.is_empty() {
                    Reply::Error { code: "unknown_tab".into() }
                } else if self.push_to_browser(&Reply::GatherTabs { tab_ids: known }) {
                    Reply::Ok
                } else {
                    Reply::Error { code: "browser_not_connected".into() }
                }
            }
            Status => Reply::Status { status: self.status() },
            ReadUnread => {
                let (paused, host_permission, ids) = {
                    let st = self.lock();
                    (st.policy.paused, st.host_permission, st.unread_tab_ids())
                };
                if paused {
                    Reply::Error { code: "paused".into() }
                } else if !host_permission {
                    Reply::Error { code: "no_host_permission".into() }
                } else if ids.is_empty() {
                    Reply::Ok
                } else {
                    let total = ids.len() as u32;
                    if self.push_to_browser(&Reply::ReadUnreadTabs { tab_ids: ids }) {
                        self.lock().set_scan_progress(true, 0, total);
                        Reply::Ok
                    } else {
                        Reply::Error { code: "browser_not_connected".into() }
                    }
                }
            }
            CancelRead => {
                self.lock().set_scan_progress(false, 0, 0);
                let _ = self.push_to_browser(&Reply::CancelRead);
                Reply::Ok
            }
            GetPolicy => self.policy_reply(),
            ForgetSite { host } => match { let r = self.lock().forget_site(&host); r } {
                Ok(Some(_)) => {
                    let p = self.policy_reply();
                    self.push_to_browser(&p);
                    Reply::Ok
                }
                Ok(None) => Reply::Error { code: "bad_host".into() },
                Err(_) => Reply::Error { code: "io_error".into() },
            },
            AllowSite { host } => match { let r = self.lock().allow_site(&host); r } {
                Ok(Some(_)) => {
                    let p = self.policy_reply();
                    self.push_to_browser(&p);
                    Reply::Ok
                }
                Ok(None) => Reply::Error { code: "bad_host".into() },
                Err(_) => Reply::Error { code: "io_error".into() },
            },
            SetPaused { paused } => match { let r = self.lock().policy.set_paused(paused); r } {
                Ok(()) => {
                    let p = self.policy_reply();
                    self.push_to_browser(&p);
                    Reply::Ok
                }
                Err(_) => Reply::Error { code: "io_error".into() },
            },
            SetYoutubeCovers { enabled } => match { let r = self.lock().policy.set_youtube_covers(enabled); r } {
                Ok(()) => {
                    let p = self.policy_reply();
                    self.push_to_browser(&p);
                    Reply::Ok
                }
                Err(_) => Reply::Error { code: "io_error".into() },
            },
            Wipe => {
                {
                    // All under the lock: nothing can save or restore in between.
                    let _no_saves = self.save_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let mut st = self.lock();
                    st.wipe();
                    let _ = std::fs::remove_file(self.paths.store());
                    let _ = keyring::delete();
                }
                *self.keyring_last.lock().unwrap() = None;
                // The extension resyncs its tabs when it gets the policy.
                let p = self.policy_reply();
                self.push_to_browser(&p);
                Reply::Ok
            }
        };
        self.changed.notify_all();
        reply
    }

    fn connection(self: &Arc<Self>, stream: UnixStream) {
        let id = self.next_conn.fetch_add(1, Ordering::SeqCst);
        let writer: Writer = match stream.try_clone() {
            Ok(s) => Arc::new(Mutex::new(s)),
            Err(_) => return,
        };
        let mut reader = stream;
        let _ = reader.set_read_timeout(Some(Duration::from_secs(10)));
        let role = match read_msg::<Request>(&mut reader) {
            Ok(Request::Hello { version, role }) if version == PROTOCOL_VERSION => role,
            Ok(Request::Hello { .. }) => {
                let _ = write_msg(&mut *writer.lock().unwrap(), &Reply::Error { code: "version".into() });
                return;
            }
            _ => return,
        };
        let _viewer_slot = if role == Role::Viewer {
            if self.viewers.fetch_add(1, Ordering::SeqCst) >= MAX_VIEWERS {
                self.viewers.fetch_sub(1, Ordering::SeqCst);
                let _ = write_msg(&mut *writer.lock().unwrap(), &Reply::Error { code: "busy".into() });
                return;
            }
            Some(Slot(&self.viewers))
        } else {
            None
        };
        let _ = reader.set_read_timeout(if role == Role::Browser { None } else { Some(VIEWER_IDLE) });
        if write_msg(&mut *writer.lock().unwrap(), &Reply::Welcome { version: PROTOCOL_VERSION }).is_err() {
            return;
        }
        if role == Role::Browser {
            if let Ok(w) = writer.lock() {
                let _ = w.set_write_timeout(Some(BROWSER_WRITE_TIMEOUT));
            }
            *self.browser.lock().unwrap() = Some((id, writer.clone()));
            let p = self.policy_reply();
            let _ = write_msg(&mut *writer.lock().unwrap(), &p);
        }
        self.try_keyring();
        loop {
            let req = match read_msg::<Request>(&mut reader) {
                Ok(r) => r,
                Err(e) => {
                    if e.kind() == io::ErrorKind::InvalidData {
                        let _ = write_msg(&mut *writer.lock().unwrap(), &Reply::Error { code: "bad_request".into() });
                    }
                    break;
                }
            };
            let reply = self.handle_request(id, role, req);
            if write_msg(&mut *writer.lock().unwrap(), &reply).is_err() {
                break;
            }
            self.try_keyring();
        }
        let was_browser = {
            let mut b = self.browser.lock().unwrap();
            let mine = b.as_ref().is_some_and(|(bid, _)| *bid == id);
            if mine {
                *b = None;
            }
            mine
        };
        if was_browser {
            // Chrome went away right after closing a window: it was quitting.
            self.lock().browser_gone();
            self.changed.notify_all();
        }
    }

    pub fn serve(self: &Arc<Self>, listener: UnixListener) {
        let me = unsafe { libc::getuid() };
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            if peer_uid(&stream) != Some(me) {
                continue; // dropped: not our user
            }
            if self.connections.fetch_add(1, Ordering::SeqCst) >= MAX_SOCKETS {
                self.connections.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            let this = self.clone();
            std::thread::spawn(move || {
                let _guard = Slot(&this.connections);
                this.connection(stream);
            });
        }
    }
}

struct Slot<'a>(&'a AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
