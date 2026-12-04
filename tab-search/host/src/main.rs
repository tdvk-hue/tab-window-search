//! tab-search-host: the bridge Chrome starts for our extension
//! (native messaging, `chrome.runtime.connectNative("local.tab_search")`).
//!
//! - Accepts only our extension: Chrome passes the caller's origin as the
//!   first argument, and it must be our pinned ID. (The host manifest's
//!   `allowed_origins` already restricts this; we check again.)
//! - Cuts itself off from the network and from the whole filesystem
//!   (own network namespace, no capabilities, Landlock with no rules) right
//!   after connecting to the daemon's socket.
//! - Every frame from Chrome is parsed against the protocol (unknown types or
//!   fields are rejected) and re-serialized, so only well-formed messages ever
//!   reach the daemon. `hello` is ours alone: the extension cannot choose its
//!   role.
//! - Frames to Chrome are capped at Chrome's 1 MB limit.

use std::io::{self, BufReader, BufWriter, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use tab_search_harden as harden;
use tab_search_proto::{PROTOCOL_VERSION, Reply, Request, Role, read_frame, read_msg, write_frame, write_msg};

/// Pinned extension ID (derived from the public key in extension/manifest.json).
pub const EXTENSION_ID: &str = "hndhjkehfgbfoiilmfgingockdmjjfde";
/// Chrome refuses messages from a host larger than this.
const MAX_TO_CHROME: usize = 1024 * 1024;

fn origin_ok(arg: Option<&str>) -> bool {
    arg == Some(&format!("chrome-extension://{EXTENSION_ID}/"))
}

fn send_to_chrome(out: &mut impl Write, reply: &Reply) -> io::Result<()> {
    let buf = serde_json::to_vec(reply).map_err(io::Error::other)?;
    if buf.len() > MAX_TO_CHROME {
        let err = serde_json::to_vec(&Reply::Error { code: "too_large".into() }).map_err(io::Error::other)?;
        return write_frame(out, &err);
    }
    write_frame(out, &buf)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if !origin_ok(args.get(1).map(String::as_str)) {
        eprintln!("tab-search-host: refusing caller (not the tab-search extension)");
        return ExitCode::from(77);
    }
    if let Err(e) = harden::isolate_network().and_then(|_| harden::drop_privileges()) {
        eprintln!("tab-search-host: refusing to run: sandbox setup failed ({e})");
        return ExitCode::from(78);
    }
    let sock = match UnixStream::connect(tab_search_proto::socket_path()) {
        Ok(s) => s,
        Err(_) => {
            // Tell the extension why, then exit; it reconnects later.
            let _ = send_to_chrome(&mut io::stdout().lock(), &Reply::Error { code: "daemon_not_running".into() });
            return ExitCode::from(69);
        }
    };
    // From here on: no filesystem at all, no TCP.
    let landlock = harden::landlock(&[], &[]);
    if !landlock.starts_with("fully") && !landlock.starts_with("partially") {
        eprintln!("tab-search-host: landlock {landlock}");
    }

    let mut to_daemon = match sock.try_clone() {
        Ok(s) => s,
        Err(_) => return ExitCode::from(71),
    };
    let mut from_daemon = BufReader::new(sock);
    if write_msg(&mut to_daemon, &Request::Hello { version: PROTOCOL_VERSION, role: Role::Browser }).is_err() {
        return ExitCode::from(69);
    }

    // Chrome → daemon, validated.
    std::thread::spawn(move || {
        let mut stdin = BufReader::new(io::stdin().lock());
        loop {
            let frame = match read_frame(&mut stdin) {
                Ok(f) => f,
                Err(_) => std::process::exit(0), // Chrome closed the port
            };
            let req: Request = match serde_json::from_slice(&frame) {
                Ok(Request::Hello { .. }) | Err(_) => {
                    // A broken or hostile extension message ends the session.
                    std::process::exit(65);
                }
                Ok(r) => r,
            };
            if write_msg(&mut to_daemon, &req).is_err() {
                std::process::exit(69);
            }
        }
    });

    // daemon → Chrome.
    let mut stdout = BufWriter::new(io::stdout().lock());
    loop {
        let reply: Reply = match read_msg(&mut from_daemon) {
            Ok(r) => r,
            Err(_) => {
                let _ = send_to_chrome(&mut stdout, &Reply::Error { code: "daemon_gone".into() });
                return ExitCode::from(69);
            }
        };
        if send_to_chrome(&mut stdout, &reply).and_then(|_| stdout.flush()).is_err() {
            return ExitCode::SUCCESS;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_extension() {
        assert!(origin_ok(Some("chrome-extension://hndhjkehfgbfoiilmfgingockdmjjfde/")));
        assert!(!origin_ok(Some("chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/")));
        assert!(!origin_ok(Some("https://evil.example/")));
        assert!(!origin_ok(None));
    }

    #[test]
    fn caps_frames_for_chrome() {
        let mut out = Vec::new();
        let big = Reply::Thumbnail { image_base64: Some("A".repeat(MAX_TO_CHROME + 10)) };
        send_to_chrome(&mut out, &big).unwrap();
        let r: Reply = read_msg(&mut &out[..]).unwrap();
        assert!(matches!(r, Reply::Error { code } if code == "too_large"));
    }
}
