//! tab-searchd: private full-text search over the tabs open in Chrome.
//!
//!   tab-searchd                 run the daemon (normally via systemd --user)
//!   tab-searchd search WORDS…   search from the terminal
//!   tab-searchd list            open tabs, most recent first
//!   tab-searchd status          what the daemon reports about itself
//!   tab-searchd doctor          status + checks of files and the service sandbox
//!   tab-searchd forget HOST     never index HOST again, delete what is indexed
//!   tab-searchd allow HOST      remove HOST from the denylist
//!   tab-searchd pause|resume    stop / restart indexing
//!   tab-searchd read-unread     load unloaded tabs silently in the background to index them
//!   tab-searchd cancel-read     stop background tab indexing
//!   tab-searchd covers on|off   toggle YouTube cover thumbnails (i.ytimg.com)
//!   tab-searchd wipe            delete everything (RAM, snapshot, keyring key)
//!
//! Design and threat model: ../ARCHITECTURE.md.

mod index;
mod keyring;
mod policy;
mod scrub;
mod server;
mod state;
mod store;
mod text;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use tab_search_harden as sandbox;
use tab_search_proto::{Client, Reply, Request, display};

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/nonexistent"))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| home().join(fallback))
}

/// systemd passes the directories it created (StateDirectory= etc.);
/// otherwise the XDG locations.
fn paths() -> server::Paths {
    let from_env = |v: &str| std::env::var_os(v).map(PathBuf::from);
    server::Paths {
        state_dir: from_env("STATE_DIRECTORY").unwrap_or_else(|| xdg("XDG_STATE_HOME", ".local/state").join("tab-search")),
        config_dir: from_env("CONFIGURATION_DIRECTORY")
            .unwrap_or_else(|| xdg("XDG_CONFIG_HOME", ".config").join("tab-search")),
        runtime_dir: from_env("RUNTIME_DIRECTORY").unwrap_or_else(tab_search_proto::runtime_dir),
    }
}

fn block_signals() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGHUP);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

fn run_daemon() -> ExitCode {
    // 1. Network isolation first, while still single-threaded.
    let network = match sandbox::isolate_network() {
        Ok(how) => how,
        Err(e) => {
            eprintln!("tab-searchd: refusing to run: could not cut off the network ({e})");
            return ExitCode::from(78);
        }
    };
    if let Err(e) = sandbox::drop_privileges() {
        eprintln!("tab-searchd: refusing to run: could not drop privileges ({e})");
        return ExitCode::from(78);
    }

    let paths = paths();
    for d in [&paths.state_dir, &paths.config_dir] {
        if let Err(e) = server::ensure_private_dir(d) {
            eprintln!("tab-searchd: {}: {e}", d.display());
            return ExitCode::from(73);
        }
    }
    // A marker so backup tools (Déjà Dup, restic, borg) skip the directory.
    let tag = paths.state_dir.join("CACHEDIR.TAG");
    if !tag.exists() {
        let _ = policy::write_private(&tag, b"Signature: 8a477f597d28d172789f06886806bc55\n# tab-search: encrypted, rebuilt automatically\n");
    }
    let policy = match policy::Policy::load(&paths.config_dir, &paths.state_dir) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("tab-searchd: reading the denylist failed: {e}");
            return ExitCode::from(78);
        }
    };
    let listener = match server::bind(&paths) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("tab-searchd: {e}");
            return ExitCode::from(75);
        }
    };

    // 2. Filesystem: our three directories read-write, system read-only.
    let ro: Vec<&Path> = ["/usr", "/etc", "/proc", "/var/lib/dbus"]
        .iter()
        .map(Path::new)
        .filter(|p| p.exists())
        .collect();
    let landlock = sandbox::landlock(&[&paths.state_dir, &paths.config_dir, &paths.runtime_dir], &ro);
    let report = sandbox::report(network, landlock);
    if !report.network_isolated {
        eprintln!("tab-searchd: refusing to run: network self-check failed");
        return ExitCode::from(78);
    }
    eprintln!(
        "tab-searchd {}: network {}; landlock {}; dumpable {}",
        env!("CARGO_PKG_VERSION"),
        report.network,
        report.landlock,
        report.dumpable
    );

    let sigset = block_signals();
    let shared = server::Shared::new(state::State::new(policy), paths, report);
    shared.try_keyring();
    {
        let s = shared.clone();
        std::thread::spawn(move || s.writer_loop());
    }
    {
        let s = shared.clone();
        std::thread::spawn(move || {
            let mut sig = 0;
            unsafe { libc::sigwait(&sigset, &mut sig) };
            s.shutting_down.store(true, Ordering::SeqCst);
            s.changed.notify_all();
            s.save_now();
            let _ = std::fs::remove_file(s.paths.socket());
            eprintln!("tab-searchd: stopped (signal {sig}), snapshot saved");
            std::process::exit(0);
        });
    }
    shared.serve(listener);
    ExitCode::SUCCESS
}

// ------------------------------------------------------------------ CLI

fn client() -> Result<Client, String> {
    Client::connect().map_err(|e| format!("tab-searchd is not running ({e}). Start it: systemctl --user start tab-searchd"))
}

fn call(req: Request) -> Result<Reply, String> {
    client()?.call(&req).map_err(|e| e.to_string())
}

/// The tabs that are playing sound, as JSON, for other programs of the user
/// (the window overview shows them as cards). Each tab's picture is written
/// to a user-only folder in the runtime dir (RAM, gone at logout); pictures of
/// tabs that stopped playing are removed.
fn playing() -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let mut c = client()?;
    let hits = c.list(200).map_err(|e| e.to_string())?;
    let dir = tab_search_proto::runtime_dir().with_file_name("tab-search-playing");
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let mut keep = Vec::new();
    let mut out = Vec::new();
    for h in hits.iter().filter(|h| h.audible && !h.muted) {
        let mut picture = None;
        if h.has_thumbnail {
            let name = format!("{}-{}.jpg", h.tab_id, h.thumb_rev);
            let path = dir.join(&name);
            if !path.exists() {
                if let Ok(Reply::Thumbnail { image_base64: Some(b64) }) = c.call(&Request::Thumbnail { key: h.key.clone() }) {
                    if let Some(bytes) = base64_decode(&b64) {
                        let tmp = dir.join(format!(".{name}.tmp"));
                        let written = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)
                            .and_then(|mut f| std::io::Write::write_all(&mut f, &bytes))
                            .and_then(|_| std::fs::rename(&tmp, &path));
                        if written.is_err() {
                            let _ = std::fs::remove_file(&tmp);
                        }
                    }
                }
            }
            if path.exists() {
                keep.push(name);
                picture = Some(path.to_string_lossy().into_owned());
            }
        }
        out.push(serde_json::json!({
            "tab_id": h.tab_id,
            "title": display::clean(&h.title, 200),
            "tab_title": display::clean(&h.tab_title, 200),
            "channel": h.channel.as_deref().map(|c| display::clean(c, 80)),
            "site": display::clean(&h.site, 80),
            "front": h.active,
            "picture": picture,
        }));
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            if !keep.iter().any(|k| e.file_name() == k.as_str()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    println!("{}", serde_json::Value::Array(out));
    Ok(())
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn print_hits(hits: &[tab_search_proto::Hit]) {
    if hits.is_empty() {
        println!("nothing found");
    }
    for h in hits {
        let title = display::clean(&h.title, 100);
        let extra = match (&h.channel, &h.duration) {
            (Some(c), Some(d)) => format!("  · {} · {}", display::clean(c, 40), d),
            (Some(c), None) => format!("  · {}", display::clean(c, 40)),
            _ => String::new(),
        };
        println!("\x1b[1m{title}\x1b[0m{extra}");
        let snip: String = h
            .snippet
            .iter()
            .map(|s| {
                let t = display::sanitize(&s.text);
                if s.hit { format!("\x1b[33m{t}\x1b[0m") } else { t }
            })
            .collect::<Vec<_>>()
            .join("");
        if !snip.is_empty() {
            println!("   {snip}");
        }
        println!(
            "   \x1b[2m{}{}{}\x1b[0m",
            display::clean(&h.url, 120),
            if h.has_text { "" } else { "  (not loaded yet: title only)" },
            if h.has_thumbnail { "  [screenshot]" } else { "" }
        );
    }
}

fn simple(req: Request, done: &str) -> Result<(), String> {
    match call(req)? {
        Reply::Ok => {
            println!("{done}");
            Ok(())
        }
        Reply::Error { code } => Err(code),
        r => Err(format!("unexpected reply {r:?}")),
    }
}

fn mode_of(p: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).ok().map(|m| m.permissions().mode() & 0o777)
}

fn doctor() -> Result<(), String> {
    let mut problems = 0;
    let mut check = |ok: bool, what: &str| {
        println!("  {} {what}", if ok { "\x1b[32m✓\x1b[0m" } else { "\x1b[31m✗\x1b[0m" });
        if !ok {
            problems += 1;
        }
    };
    println!("Daemon (self-report)");
    match call(Request::Status)? {
        Reply::Status { status: s } => {
            check(s.network_isolated, "no network access (own network namespace, TCP refused)");
            check(s.landlock == "fully enforced", &format!("landlock filesystem/TCP sandbox: {}", s.landlock));
            check(!s.dumpable, "not dumpable (no core files, no ptrace by other processes)");
            check(!s.keyring_locked, "keyring key loaded (snapshots are being saved)");
            check(s.session_bus.starts_with("filtered"), &format!("session D-Bus: {}", s.session_bus));
            let unread = if s.unread_tabs > 0 { format!(", {} not indexed yet", s.unread_tabs) } else { String::new() };
            let perm = if s.browser_connected && !s.host_permission { "; page-reading permission MISSING" } else { "" };
            println!(
                "  {} open tabs, {} pages with text{}, {} screenshots; browser {}; indexing {}; YouTube covers {}{}",
                s.open_tabs,
                s.indexed_pages,
                unread,
                s.thumbnails,
                if s.browser_connected { "connected" } else { "not connected" },
                if s.paused { "PAUSED" } else { "on" },
                if s.youtube_covers { "on" } else { "off" },
                perm,
            );
        }
        r => return Err(format!("unexpected reply {r:?}")),
    }
    let p = paths();
    println!("Files");
    check(mode_of(&p.state_dir) == Some(0o700), &format!("{} is 0700", p.state_dir.display()));
    check(mode_of(&p.runtime_dir) == Some(0o700), &format!("{} is 0700", p.runtime_dir.display()));
    check(mode_of(&p.socket()) == Some(0o600), "socket is 0600");
    let store = p.store();
    if store.exists() {
        check(mode_of(&store) == Some(0o600), "store.bin is 0600");
        let head = std::fs::read(&store).map(|d| d.get(..4) == Some(b"TSS1")).unwrap_or(false);
        check(head, "store.bin is encrypted (TSS1 container)");
    } else {
        println!("  · no snapshot written yet");
    }
    if let Ok(entries) = std::fs::read_dir(&p.state_dir) {
        let extra: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !["store.bin", "CACHEDIR.TAG", "paused", "no-youtube-covers"].contains(&n.as_str()))
            .collect();
        check(extra.is_empty(), &format!("no other files in the state directory {extra:?}"));
    }
    println!("Service sandbox (systemd)");
    let out = std::process::Command::new("systemctl")
        .args(["--user", "show", "tab-searchd.service", "-p",
            "PrivateNetwork,RestrictAddressFamilies,NoNewPrivileges,ProtectSystem,ProtectHome,MemoryDenyWriteExecute,LimitCORE,SystemCallFilter,ActiveState"])
        .output();
    match out {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout);
            let get = |k: &str| s.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).unwrap_or("").to_string();
            check(get("ActiveState") == "active", "service is running under systemd");
            check(get("PrivateNetwork") == "yes", "PrivateNetwork=yes");
            check(get("RestrictAddressFamilies") == "AF_UNIX", "RestrictAddressFamilies=AF_UNIX");
            check(get("NoNewPrivileges") == "yes", "NoNewPrivileges=yes");
            check(get("ProtectSystem") == "strict", "ProtectSystem=strict");
            check(get("ProtectHome") == "tmpfs", "ProtectHome=tmpfs");
            check(get("MemoryDenyWriteExecute") == "yes", "MemoryDenyWriteExecute=yes");
            check(get("LimitCORE") == "0", "LimitCORE=0");
            check(!get("SystemCallFilter").is_empty(), "SystemCallFilter set");
            let proxy = std::process::Command::new("systemctl").args(["--user", "is-active", "tab-searchd-bus.service"]).output();
            check(proxy.is_ok_and(|o| o.stdout.starts_with(b"active")), "filtered bus proxy (tab-searchd-bus.service) running");
        }
        Err(e) => println!("  · systemctl not available ({e})"),
    }
    if problems == 0 { Ok(()) } else { Err(format!("{problems} problem(s)")) }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        None | Some("run") => return run_daemon(),
        Some("search") => {
            let q = args[1..].join(" ");
            client().and_then(|mut c| c.search(&q, 20).map_err(|e| e.to_string())).map(|h| print_hits(&h))
        }
        Some("list") => client().and_then(|mut c| c.list(200).map_err(|e| e.to_string())).map(|h| print_hits(&h)),
        Some("status") => call(Request::Status).map(|r| match r {
            Reply::Status { status } => println!("{}", serde_json::to_string_pretty(&status).unwrap()),
            r => println!("{r:?}"),
        }),
        Some("playing") => playing(),
        Some("open") if args.len() == 2 && args[1].parse::<i64>().is_ok() => {
            match call(Request::Activate { tab_id: args[1].parse().unwrap() }) {
                Ok(Reply::ActivateTab { .. }) | Ok(Reply::Ok) => Ok(()),
                Ok(Reply::Error { code }) => Err(code),
                Ok(r) => Err(format!("unexpected reply {r:?}")),
                Err(e) => Err(e),
            }
        }
        Some("doctor") => doctor(),
        Some("forget") if args.len() == 2 => simple(Request::ForgetSite { host: args[1].clone() }, "forgotten; never indexed again"),
        Some("allow") if args.len() == 2 => simple(Request::AllowSite { host: args[1].clone() }, "allowed; removed from denylist"),
        Some("pause") => simple(Request::SetPaused { paused: true }, "indexing paused"),
        Some("resume") => simple(Request::SetPaused { paused: false }, "indexing resumed"),
        Some("read-unread") => simple(Request::ReadUnread, "loading unloaded tabs silently in the background to index them"),
        Some("cancel-read") => simple(Request::CancelRead, "stopped background tab indexing"),
        Some("covers") if args.len() == 2 && args[1] == "on" => simple(Request::SetYoutubeCovers { enabled: true }, "YouTube covers enabled"),
        Some("covers") if args.len() == 2 && args[1] == "off" => simple(Request::SetYoutubeCovers { enabled: false }, "YouTube covers disabled (no network)"),
        Some("wipe") => simple(Request::Wipe, "everything deleted (RAM, snapshot, keyring key)"),
        _ => {
            eprintln!("usage: tab-searchd [run | search WORDS… | list | playing | open TAB_ID | status | doctor | forget HOST | allow HOST | pause | resume | read-unread | cancel-read | covers on|off | wipe]");
            return ExitCode::from(64);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tab-searchd: {e}");
            ExitCode::FAILURE
        }
    }
}
