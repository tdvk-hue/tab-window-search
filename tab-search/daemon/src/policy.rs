//! Which sites may be indexed. One source of truth, owned by the daemon:
//! `~/.config/tab-search/denylist.txt`, one host per line. A host also covers
//! its subdomains. The Chrome extension gets the list on connect, so denied
//! sites never even get the content script; the daemon checks again anyway.

use crate::scrub;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_DENY: &[(&str, &[&str])] = &[
    ("Banking and payments", &[
        "dnb.no", "nordea.no", "nordea.com", "sparebank1.no", "handelsbanken.no", "danskebank.no",
        "sbanken.no", "bulder.no", "storebrand.no", "klp.no", "vipps.no", "bankid.no", "paypal.com",
        "klarna.com", "revolut.com", "wise.com", "nets.eu", "nexi.no",
    ]),
    ("Government and health", &[
        "altinn.no", "nav.no", "skatteetaten.no", "helsenorge.no", "idporten.no", "norge.no",
        "lanekassen.no", "politiet.no", "udi.no", "brreg.no",
    ]),
    ("Mail and messaging", &[
        "mail.google.com", "outlook.live.com", "outlook.office.com", "mail.proton.me",
        "web.whatsapp.com", "messenger.com", "web.telegram.org", "discord.com",
    ]),
    ("Accounts and passwords", &[
        "accounts.google.com", "myaccount.google.com", "passwords.google.com",
        "login.microsoftonline.com", "account.microsoft.com", "login.live.com", "appleid.apple.com",
        "vault.bitwarden.com", "1password.com", "lastpass.com",
    ]),
];

#[derive(Debug, Clone)]
pub struct Policy {
    pub deny: Vec<String>,
    pub paused: bool,
    pub youtube_covers: bool,
    file: Option<PathBuf>,
    paused_file: Option<PathBuf>,
    no_covers_file: Option<PathBuf>,
}

pub fn normalize_host(h: &str) -> Option<String> {
    let h = h.trim().to_ascii_lowercase();
    let h = h.trim_start_matches("*.").trim_start_matches('.').trim_end_matches('.');
    let ok = !h.is_empty()
        && h.len() <= 253
        && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        && (h.contains('.') || h == "localhost");
    ok.then(|| h.to_string())
}

fn file_text() -> String {
    let mut s = String::from(
        "# tab-search: sites that are never indexed (text or screenshots).\n\
         # One host per line; it also covers its subdomains. Lines starting with # are ignored.\n\
         # Local addresses (localhost, IPs, *.local) and non-web pages are always skipped.\n",
    );
    for (group, hosts) in DEFAULT_DENY {
        s.push_str(&format!("\n# {group}\n"));
        for h in *hosts {
            s.push_str(h);
            s.push('\n');
        }
    }
    s
}

impl Policy {
    #[cfg(test)]
    pub fn defaults() -> Policy {
        let deny = DEFAULT_DENY.iter().flat_map(|(_, h)| h.iter().map(|s| s.to_string())).collect();
        Policy { deny, paused: false, youtube_covers: true, file: None, paused_file: None, no_covers_file: None }
    }

    pub fn load(config_dir: &Path, state_dir: &Path) -> io::Result<Policy> {
        let file = config_dir.join("denylist.txt");
        if !file.exists() {
            write_private(&file, file_text().as_bytes())?;
        }
        let text = std::fs::read_to_string(&file)?;
        let deny = text
            .lines()
            .map(|l| l.split('#').next().unwrap_or(""))
            .filter_map(normalize_host)
            .collect();
        let paused_file = state_dir.join("paused");
        let no_covers_file = state_dir.join("no-youtube-covers");
        Ok(Policy {
            deny,
            paused: paused_file.exists(),
            youtube_covers: !no_covers_file.exists(),
            file: Some(file),
            paused_file: Some(paused_file),
            no_covers_file: Some(no_covers_file),
        })
    }

    /// Same rule the extension applies (shared in tab-search-proto).
    pub fn host_denied(&self, host: &str) -> bool {
        tab_search_proto::policy::host_denied(&self.deny, host)
    }

    /// May this URL be listed and indexed at all?
    pub fn allows(&self, url: &str) -> bool {
        match scrub::host(url) {
            Some(h) => !self.host_denied(&h),
            None => false,
        }
    }

    pub fn add(&mut self, host: &str) -> io::Result<Option<String>> {
        let Some(h) = normalize_host(host) else { return Ok(None) };
        if !self.deny.contains(&h) {
            if let Some(f) = &self.file {
                let mut text = match std::fs::read_to_string(f) {
                    Ok(t) => t,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
                    Err(e) => return Err(e),
                };
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&h);
                text.push('\n');
                write_private(f, text.as_bytes())?;
            }
            self.deny.push(h.clone());
        }
        Ok(Some(h))
    }

    pub fn remove(&mut self, host: &str) -> io::Result<Option<String>> {
        let Some(h) = normalize_host(host) else { return Ok(None) };
        if self.deny.iter().any(|x| x == &h) {
            if let Some(f) = &self.file {
                let text = std::fs::read_to_string(f)?;
                let mut out = String::with_capacity(text.len());
                for line in text.lines() {
                    let entry = line.split('#').next().unwrap_or("");
                    if normalize_host(entry).as_deref() == Some(h.as_str()) {
                        continue;
                    }
                    out.push_str(line);
                    out.push('\n');
                }
                write_private(f, out.as_bytes())?;
            }
            self.deny.retain(|x| x != &h);
        }
        Ok(Some(h))
    }

    pub fn set_paused(&mut self, paused: bool) -> io::Result<()> {
        if let Some(f) = &self.paused_file {
            if paused {
                write_private(f, b"")?;
            } else if f.exists() {
                std::fs::remove_file(f)?;
            }
        }
        self.paused = paused;
        Ok(())
    }

    pub fn set_youtube_covers(&mut self, enabled: bool) -> io::Result<()> {
        if let Some(f) = &self.no_covers_file {
            if !enabled {
                write_private(f, b"")?;
            } else if f.exists() {
                std::fs::remove_file(f)?;
            }
        }
        self.youtube_covers = enabled;
        Ok(())
    }
}

/// Atomically writes a file only the owner can read.
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_defaults_subdomains_and_local() {
        let p = Policy::defaults();
        assert!(!p.allows("https://www.dnb.no/privat"));
        assert!(!p.allows("https://netbank.nordea.no/"));
        assert!(!p.allows("https://mail.google.com/mail/u/0"));
        assert!(!p.allows("http://localhost:3000/"));
        assert!(!p.allows("http://192.168.1.1/"));
        assert!(!p.allows("http://printer.local/"));
        assert!(!p.allows("chrome://settings"));
        assert!(p.allows("https://www.youtube.com/watch?v=x"));
        assert!(p.allows("https://notdnb.no/")); // suffix must be a label boundary
    }

    #[test]
    fn file_roundtrip_add_pause() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = Policy::load(dir.path(), dir.path()).unwrap();
        assert!(!p.allows("https://vipps.no/"));
        assert_eq!(p.add("*.Example.COM").unwrap().as_deref(), Some("example.com"));
        assert!(p.add("not a host").unwrap().is_none());
        p.set_paused(true).unwrap();
        let p2 = Policy::load(dir.path(), dir.path()).unwrap();
        assert!(!p2.allows("https://a.example.com/"));
        assert!(p2.paused);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("denylist.txt")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn remove_preserves_comments_and_covers_persists() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = Policy::load(dir.path(), dir.path()).unwrap();
        assert!(p.youtube_covers);
        p.set_youtube_covers(false).unwrap();
        assert_eq!(p.remove("dnb.no").unwrap().as_deref(), Some("dnb.no"));
        assert!(p.remove("bad host").unwrap().is_none());

        let p2 = Policy::load(dir.path(), dir.path()).unwrap();
        assert!(p2.allows("https://www.dnb.no/"));
        assert!(!p2.youtube_covers);
        let raw = std::fs::read_to_string(dir.path().join("denylist.txt")).unwrap();
        assert!(raw.contains("# Banking and payments"));
        assert!(raw.contains("nordea.no"));
        assert!(!raw.lines().any(|l| l.trim() == "dnb.no"));
    }

    #[test]
    fn adversarial_add_without_trailing_newline_corrupts_denylist() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("denylist.txt"), "dnb.no").unwrap();
        let mut p = Policy::load(dir.path(), dir.path()).unwrap();
        assert!(!p.allows("https://www.dnb.no/"));
        p.add("paypal.com").unwrap();
        let p2 = Policy::load(dir.path(), dir.path()).unwrap();
        assert!(!p2.allows("https://www.dnb.no/"), "appended line merged into dnb.nopaypal.com");
        assert!(!p2.allows("https://paypal.com/"), "paypal.com lost after reload");
    }
}
