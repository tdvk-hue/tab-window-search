//! The only thing tab-search writes to disk: one encrypted snapshot of the
//! currently open tabs. XChaCha20-Poly1305 with a random 192-bit nonce per
//! write, authenticated (any change to the file makes it unreadable, not
//! silently wrong). The plaintext buffer is zeroized after use.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;
use tab_search_proto::TabInfo;
use zeroize::Zeroizing;
#[cfg(test)]
use zeroize::Zeroize;

const MAGIC: &[u8; 4] = b"TSS1";
const NONCE_LEN: usize = 24;
pub const SNAPSHOT_VERSION: u32 = 1;

pub struct Key(Zeroizing<[u8; 32]>);

impl Key {
    pub fn random() -> Key {
        let mut k = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(&mut k[..]).expect("kernel random source");
        Key(k)
    }

    pub fn from_bytes(b: &[u8]) -> Option<Key> {
        let arr: [u8; 32] = b.try_into().ok()?;
        Some(Key(Zeroizing::new(arr)))
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct DocRec {
    pub key: String,
    pub url: String,
    pub title: String,
    pub site: String,
    pub channel: Option<String>,
    pub description: Option<String>,
    pub duration: Option<String>,
    #[serde(default)]
    pub progress: Option<f32>,
    #[serde(default)]
    pub views: Option<u64>,
    #[serde(default)]
    pub likes: Option<u64>,
    pub headings: Vec<String>,
    pub text: String,
    pub has_text: bool,
    /// Page showed a password/card/one-time-code field, so text is skipped.
    #[serde(default)]
    pub sensitive: bool,
    pub thumb: Option<String>,
    /// `thumb` is a stand-in (video cover), not a screenshot of the page.
    #[serde(default)]
    pub thumb_fallback: bool,
    /// Counts screenshot changes (viewers cache by it).
    #[serde(default)]
    pub thumb_rev: u64,
}

/// Page text and screenshot are overwritten with zeros when a record is
/// dropped (tab closed, page replaced), not just freed.
impl Drop for DocRec {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.text.zeroize();
        self.title.zeroize();
        self.url.zeroize();
        if let Some(t) = self.thumb.as_mut() {
            t.zeroize();
        }
        if let Some(d) = self.description.as_mut() {
            d.zeroize();
        }
        if let Some(c) = self.channel.as_mut() {
            c.zeroize();
        }
        for h in self.headings.iter_mut() {
            h.zeroize();
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
pub struct Snapshot {
    pub version: u32,
    pub tabs: Vec<TabInfo>,
    pub docs: Vec<DocRec>,
}

pub fn encrypt(key: &Key, plaintext: &[u8]) -> Vec<u8> {
    let cipher = XChaCha20Poly1305::new(key.bytes().into());
    let mut nonce = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut nonce).expect("kernel random source");
    let ct = cipher
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plaintext, aad: MAGIC })
        .expect("encryption cannot fail for in-memory buffers");
    let mut out = Vec::with_capacity(4 + NONCE_LEN + ct.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

pub fn decrypt(key: &Key, data: &[u8]) -> Option<Zeroizing<Vec<u8>>> {
    if data.len() < 4 + NONCE_LEN || &data[..4] != MAGIC {
        return None;
    }
    let cipher = XChaCha20Poly1305::new(key.bytes().into());
    let nonce = XNonce::from_slice(&data[4..4 + NONCE_LEN]);
    cipher
        .decrypt(nonce, Payload { msg: &data[4 + NONCE_LEN..], aad: MAGIC })
        .ok()
        .map(Zeroizing::new)
}

/// Encrypts already-serialized snapshot JSON and writes it atomically.
pub fn save_json(path: &Path, key: &Key, plain: &[u8]) -> io::Result<()> {
    let data = encrypt(key, plain);
    crate::policy::write_private(path, &data)
}

#[cfg(test)]
pub fn save(path: &Path, key: &Key, snap: &Snapshot) -> io::Result<()> {
    let mut plain = serde_json::to_vec(snap).map_err(io::Error::other)?;
    let r = save_json(path, key, &plain);
    plain.zeroize();
    r
}

pub enum Loaded {
    Missing,
    Unreadable,
    Ok(Snapshot),
}

pub fn load(path: &Path, key: &Key) -> Loaded {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Loaded::Missing,
        Err(_) => return Loaded::Unreadable,
    };
    let Some(plain) = decrypt(key, &data) else { return Loaded::Unreadable };
    match serde_json::from_slice::<Snapshot>(&plain) {
        Ok(s) if s.version == SNAPSHOT_VERSION => Loaded::Ok(s),
        _ => Loaded::Unreadable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_tamper() {
        let k = Key::random();
        let ct = encrypt(&k, b"secret canary");
        assert!(!ct.windows(6).any(|w| w == b"canary"));
        assert_eq!(&decrypt(&k, &ct).unwrap()[..], b"secret canary");

        let mut bad = ct.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(decrypt(&k, &bad).is_none());
        assert!(decrypt(&Key::random(), &ct).is_none());
        // same plaintext twice → different files (fresh nonce)
        assert_ne!(encrypt(&k, b"x"), encrypt(&k, b"x"));
    }

    #[test]
    fn save_load_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("store.bin");
        let k = Key::random();
        let snap = Snapshot {
            version: SNAPSHOT_VERSION,
            docs: vec![{
                let mut d = DocRec::default();
                d.key = "k".into();
                d.text = "zebra-canary".into();
                d
            }],
            ..Default::default()
        };
        save(&p, &k, &snap).unwrap();
        let raw = std::fs::read(&p).unwrap();
        assert!(!raw.windows(5).any(|w| w == b"zebra"));
        match load(&p, &k) {
            Loaded::Ok(s) => assert_eq!(s.docs[0].text, "zebra-canary"),
            _ => panic!(),
        }
        assert!(matches!(load(&p, &Key::random()), Loaded::Unreadable));
    }
}
