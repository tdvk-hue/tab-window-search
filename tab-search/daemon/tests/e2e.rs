//! End-to-end: runs the real daemon binary in temporary XDG directories and
//! talks to it over its socket as a fake browser and as a viewer.
//!
//! Debug builds only: they use a throwaway test key (TAB_SEARCH_TEST_KEY,
//! which release builds ignore) so tests never touch the real keyring.
//! TAB_SEARCH_KEYRING=off is set as a second guard.
#![cfg(debug_assertions)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tab_search_proto::*;

const KEY_A: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
const KEY_B: &str = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";
const CANARY: &str = "zqxcanary7731";
const YT: &str = "https://www.youtube.com/watch?v=abc123&si=tracker";

struct Env {
    _root: tempfile::TempDir,
    state: PathBuf,
    config: PathBuf,
    runtime: PathBuf,
}

impl Env {
    fn new() -> Env {
        let root = tempfile::tempdir().unwrap();
        let p = root.path().to_path_buf();
        Env { state: p.join("state"), config: p.join("config"), runtime: p.join("run"), _root: root }
    }
    fn sock(&self) -> PathBuf {
        self.runtime.join("tab-search/sock")
    }
    fn start(&self, key: &str) -> Child {
        let child = Command::new(env!("CARGO_BIN_EXE_tab-searchd"))
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("TAB_SEARCH_TEST_KEY", key)
            .env("TAB_SEARCH_KEYRING", "off")
            .env_remove("STATE_DIRECTORY")
            .env_remove("CONFIGURATION_DIRECTORY")
            .env_remove("RUNTIME_DIRECTORY")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let t = Instant::now();
        while UnixStream::connect(self.sock()).is_err() {
            assert!(t.elapsed() < Duration::from_secs(10), "daemon did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }
    fn viewer(&self) -> Client {
        Client::connect_to(&self.sock()).unwrap()
    }
}

fn stop(c: Child) -> String {
    unsafe { libc_kill(c.id() as i32, 15) };
    let out = c.wait_with_output().unwrap();
    assert!(out.status.success(), "daemon exit {:?}", out.status);
    String::from_utf8_lossy(&out.stderr).into_owned()
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

struct Browser(UnixStream);

impl Browser {
    fn connect(env: &Env) -> Browser {
        let mut s = UnixStream::connect(env.sock()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write_msg(&mut s, &Request::Hello { version: PROTOCOL_VERSION, role: Role::Browser }).unwrap();
        assert!(matches!(read_msg::<Reply>(&mut s).unwrap(), Reply::Welcome { .. }));
        assert!(matches!(read_msg::<Reply>(&mut s).unwrap(), Reply::Policy { .. }));
        Browser(s)
    }
    fn send(&mut self, r: Request) -> Reply {
        write_msg(&mut self.0, &r).unwrap();
        read_msg(&mut self.0).unwrap()
    }
}

fn tab(id: i64, url: &str, title: &str) -> TabInfo {
    TabInfo {
        tab_id: id,
        window_id: 7,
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

fn all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() { all_files(&p, out) } else { out.push(p) }
        }
    }
}

fn assert_no_plaintext(env: &Env, needles: &[&str]) {
    let mut files = Vec::new();
    all_files(env._root.path(), &mut files);
    for f in files {
        let Ok(data) = std::fs::read(&f) else { continue };
        let lower = String::from_utf8_lossy(&data).to_lowercase();
        for n in needles {
            assert!(!lower.contains(&n.to_lowercase()), "{n} found in plaintext in {}", f.display());
        }
    }
}

/// Decrypts a snapshot file with a test key (same format as store.rs) and
/// says whether it contains `needle`.
fn decrypt_has(data: &[u8], key_hex: &str, needle: &str) -> Option<bool> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    let key: Vec<u8> = (0..64).step_by(2).map(|i| u8::from_str_radix(&key_hex[i..i + 2], 16).unwrap()).collect();
    let c = chacha20poly1305::XChaCha20Poly1305::new(key.as_slice().into());
    let plain = c
        .decrypt(chacha20poly1305::XNonce::from_slice(&data[4..28]), Payload { msg: &data[28..], aad: b"TSS1" })
        .ok()?;
    Some(String::from_utf8_lossy(&plain).contains(needle))
}

#[test]
fn full_lifecycle() {
    let env = Env::new();
    let daemon = env.start(KEY_A);

    // --- sandbox self-report
    let mut v = env.viewer();
    let Reply::Status { status } = v.call(&Request::Status).unwrap() else { panic!() };
    assert!(status.network_isolated, "{status:?}");
    assert!(!status.dumpable);
    assert_eq!(status.landlock, "fully enforced");

    // --- browser sends tabs and page text
    let mut b = Browser::connect(&env);
    assert!(matches!(
        b.send(Request::Tabs { tabs: vec![
            tab(1, YT, "He reacts to the new patch - YouTube"),
            tab(2, "https://news.example.org/a", "Some article"),
            tab(3, "https://www.dnb.no/", "DNB nettbank"),
        ]}),
        Reply::Ok
    ));
    let r = b.send(Request::PageText {
        tab_id: 1,
        url: YT.into(),
        title: String::new(),
        text: format!("Comments section {CANARY} card 4111 1111 1111 1111"),
        extras: Extras {
            channel: Some("TechTalk Lab".into()),
            duration: Some("12:34".into()),
            progress: Some(0.35),
            ..Default::default()
        },
    });
    assert!(matches!(r, Reply::Ok), "{r:?}");
    assert!(matches!(
        b.send(Request::Screenshot { tab_id: 1, url: YT.into(), image_base64: "/9j/4AAQSkZJRgABAQ==".into(), fallback: false }),
        Reply::Ok
    ));
    // denylisted site: rejected
    let r = b.send(Request::PageText {
        tab_id: 3, url: "https://www.dnb.no/".into(), title: String::new(),
        text: "balance".into(), extras: Extras::default(),
    });
    assert!(matches!(r, Reply::Error { .. }));

    // --- viewer searches
    let hits = v.search("techtalk", 10).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].tab_id, 1);
    assert!(hits[0].has_thumbnail);
    assert!((hits[0].progress.unwrap() - 0.35).abs() < 1e-5);
    assert_eq!(hits[0].url, "https://www.youtube.com/watch?v=abc123"); // tracker stripped
    assert_eq!(v.search(CANARY, 10).unwrap().len(), 1);
    assert!(v.search("4111", 10).unwrap().is_empty(), "card number must be redacted");
    assert!(v.search("nettbank", 10).unwrap().is_empty());
    assert_eq!(v.search("article", 10).unwrap().len(), 1);
    assert_eq!(v.list(50).unwrap().len(), 2);

    // --- viewer may not feed the index
    let r = v.call(&Request::PageText {
        tab_id: 2, url: "https://news.example.org/a".into(), title: String::new(),
        text: "injected".into(), extras: Extras::default(),
    }).unwrap();
    assert!(matches!(r, Reply::Error { ref code } if code == "forbidden"));

    // --- activate goes to the browser connection
    assert!(matches!(v.call(&Request::Activate { tab_id: 1 }).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(pushed, Reply::ActivateTab { tab_id: 1, window_id: 7 }), "{pushed:?}");

    // --- gather: unknown and repeated tabs are dropped, order kept
    assert!(matches!(v.call(&Request::Gather { tab_ids: vec![2, 999, 1, 2] }).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(&pushed, Reply::GatherTabs { tab_ids } if tab_ids == &[2, 1]), "{pushed:?}");
    let r = v.call(&Request::Gather { tab_ids: vec![999] }).unwrap();
    assert!(matches!(r, Reply::Error { ref code } if code == "unknown_tab"), "{r:?}");

    // --- close_tab pushes to browser
    assert!(matches!(v.call(&Request::CloseTab { tab_id: 2 }).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(pushed, Reply::CloseTab { tab_id: 2 }), "{pushed:?}");
    assert!(matches!(v.call(&Request::CloseTab { tab_id: 999 }).unwrap(), Reply::Error { ref code } if code == "unknown_tab"));

    // --- set_muted, pause_all_media, and close_tabs push to browser
    assert!(matches!(v.call(&Request::SetMuted { tab_id: 1, muted: true }).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(pushed, Reply::SetMuted { tab_id: 1, muted: true }), "{pushed:?}");
    assert!(matches!(v.call(&Request::SetMuted { tab_id: 999, muted: false }).unwrap(), Reply::Error { ref code } if code == "unknown_tab"));

    assert!(matches!(v.call(&Request::PauseAllMedia).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(pushed, Reply::PauseAllMedia), "{pushed:?}");

    assert!(matches!(v.call(&Request::CloseTabs { tab_ids: vec![2, 999, 1, 2] }).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(&pushed, Reply::CloseTabs { tab_ids } if tab_ids == &[2, 1]), "{pushed:?}");
    assert!(matches!(v.call(&Request::CloseTabs { tab_ids: vec![999] }).unwrap(), Reply::Error { ref code } if code == "unknown_tab"));

    // --- read_unread, host_permission & scan_progress
    assert!(matches!(b.send(Request::HostPermission { granted: false }), Reply::Ok));
    let Reply::Status { status: st0 } = v.call(&Request::Status).unwrap() else { panic!() };
    assert!(!st0.host_permission, "{st0:?}");
    let mut updated = tab(1, YT, "Next autoplayed video - YouTube");
    updated.active = true;
    assert!(matches!(b.send(Request::TabUpdated { tab: updated }), Reply::Ok));
    let Reply::Status { status: st1 } = v.call(&Request::Status).unwrap() else { panic!() };
    assert!(st1.generation > st0.generation, "generation should bump on tab title change: {st0:?} -> {st1:?}");
    assert!(matches!(v.call(&Request::ReadUnread).unwrap(), Reply::Error { ref code } if code == "no_host_permission"));
    assert!(matches!(b.send(Request::HostPermission { granted: true }), Reply::Ok));

    let Reply::Status { status } = v.call(&Request::Status).unwrap() else { panic!() };
    assert!(status.unread_tabs >= 1 && status.host_permission, "{status:?}");
    assert!(matches!(v.call(&Request::ReadUnread).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(&pushed, Reply::ReadUnreadTabs { tab_ids } if !tab_ids.is_empty()), "{pushed:?}");
    let Reply::Status { status } = v.call(&Request::Status).unwrap() else { panic!() };
    assert!(status.scan_active && status.scan_total >= 1, "{status:?}");
    assert!(matches!(b.send(Request::ScanProgress { active: true, done: 0, total: 1 }), Reply::Ok));
    let Reply::Status { status } = v.call(&Request::Status).unwrap() else { panic!() };
    assert!(status.scan_active && status.scan_total == 1, "{status:?}");
    assert!(matches!(v.call(&Request::CancelRead).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(pushed, Reply::CancelRead), "{pushed:?}");
    let Reply::Status { status } = v.call(&Request::Status).unwrap() else { panic!() };
    assert!(!status.scan_active, "{status:?}");

    // --- allow_site & youtube_covers push updated policy to browser
    assert!(matches!(v.call(&Request::SetYoutubeCovers { enabled: false }).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(pushed, Reply::Policy { youtube_covers: false, .. }), "{pushed:?}");
    let Reply::Status { status } = v.call(&Request::Status).unwrap() else { panic!() };
    assert!(!status.youtube_covers);

    assert!(matches!(v.call(&Request::AllowSite { host: "dnb.no".into() }).unwrap(), Reply::Ok));
    let pushed: Reply = read_msg(&mut b.0).unwrap();
    assert!(matches!(pushed, Reply::Policy { ref deny, .. } if !deny.iter().any(|h| h == "dnb.no")), "{pushed:?}");

    // --- malformed input closes the connection
    let mut raw = UnixStream::connect(env.sock()).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    raw.write_all(&(u32::MAX).to_ne_bytes()).unwrap();
    let mut buf = [0u8; 1];
    assert!(matches!(std::io::Read::read(&mut raw, &mut buf), Ok(0) | Err(_)));
    let mut raw = UnixStream::connect(env.sock()).unwrap();
    write_frame(&mut raw, br#"{"type":"open_url","url":"https://evil"}"#).unwrap();
    assert!(matches!(std::io::Read::read(&mut raw, &mut buf), Ok(0) | Err(_)));

    // --- stop: snapshot written, encrypted, nothing readable anywhere
    drop(b);
    let log = stop(daemon);
    assert!(!log.to_lowercase().contains("techtalk") && !log.contains(CANARY) && !log.contains("youtube"),
        "logs must not contain page data: {log}");
    let store = env.state.join("tab-search/store.bin");
    assert_eq!(&std::fs::read(&store).unwrap()[..4], b"TSS1");
    assert_no_plaintext(&env, &[CANARY, "techtalk", "youtube", "news.example", "abc123"]);

    // --- restart: restored before Chrome reconnects
    let daemon = env.start(KEY_A);
    let mut v = env.viewer();
    let t = Instant::now();
    while v.search(CANARY, 10).unwrap().is_empty() {
        assert!(t.elapsed() < Duration::from_secs(5), "snapshot not restored");
        std::thread::sleep(Duration::from_millis(20));
    }
    let restored_hits = v.search(CANARY, 10).unwrap();
    assert!((restored_hits[0].progress.unwrap() - 0.35).abs() < 1e-5);
    // Chrome reconnects; the YouTube tab was closed meanwhile → deleted.
    let mut b = Browser::connect(&env);
    assert!(matches!(b.send(Request::Tabs { tabs: vec![tab(20, "https://news.example.org/a", "Some article")] }), Reply::Ok));
    assert!(v.search(CANARY, 10).unwrap().is_empty());
    assert!(v.search("techtalk", 10).unwrap().is_empty());
    // ...and the encrypted file is rewritten right away, not in up to 60 s.
    let t = Instant::now();
    loop {
        let snap = std::fs::read(&store).unwrap();
        if decrypt_has(&snap, KEY_A, CANARY) == Some(false) {
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(3), "deleted page still in the snapshot file");
        std::thread::sleep(Duration::from_millis(20));
    }
    let Reply::Thumbnail { image_base64 } = v.call(&Request::Thumbnail { key: "https://www.youtube.com/watch?v=abc123".into() }).unwrap() else { panic!() };
    assert!(image_base64.is_none());
    drop(b);
    stop(daemon);

    // --- wrong key: the snapshot is useless and gets discarded
    let daemon = env.start(KEY_B);
    let mut v = env.viewer();
    std::thread::sleep(Duration::from_millis(300));
    assert!(v.list(50).unwrap().is_empty());
    let log = stop(daemon);
    assert!(log.contains("snapshot unreadable"), "{log}");
}

#[test]
fn second_instance_refuses() {
    let env = Env::new();
    let first = env.start(KEY_A);
    let out = Command::new(env!("CARGO_BIN_EXE_tab-searchd"))
        .env("XDG_STATE_HOME", &env.state)
        .env("XDG_CONFIG_HOME", &env.config)
        .env("XDG_RUNTIME_DIR", &env.runtime)
        .env("TAB_SEARCH_TEST_KEY", KEY_A)
        .env("TAB_SEARCH_KEYRING", "off")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already running"));
    stop(first);
}

#[test]
fn adversarial_idle_viewers_starve_browser_connection() {
    let env = Env::new();
    let daemon = env.start(KEY_A);
    let viewers: Vec<Client> = (0..16).map(|_| env.viewer()).collect();
    let mut b = UnixStream::connect(env.sock()).unwrap();
    b.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    write_msg(&mut b, &Request::Hello { version: PROTOCOL_VERSION, role: Role::Browser }).unwrap();
    let reply: Result<Reply, _> = read_msg(&mut b);
    drop(viewers);
    stop(daemon);
    assert!(
        matches!(reply, Ok(Reply::Welcome { .. })),
        "16 idle viewers starved Chrome browser connection: {reply:?}"
    );
}
