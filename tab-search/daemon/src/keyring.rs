//! The snapshot key lives in GNOME Keyring (Secret Service API on the session
//! bus), unlocked by your login password. We never ask the keyring to unlock
//! (that would pop up a password dialog out of nowhere): while it is locked
//! — e.g. after a fingerprint login — the daemon runs RAM-only and tries
//! again when something talks to it.

use crate::store::Key;
use std::collections::HashMap;
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zeroize::Zeroize;

const SVC: &str = "org.freedesktop.secrets";
const PATH: &str = "/org/freedesktop/secrets";
const I_SVC: &str = "org.freedesktop.Secret.Service";
const I_COL: &str = "org.freedesktop.Secret.Collection";
const I_ITEM: &str = "org.freedesktop.Secret.Item";
const DEFAULT_COLLECTION: &str = "/org/freedesktop/secrets/aliases/default";

pub enum KeyState {
    Ready(Key),
    Locked,
    Unavailable(String),
}

type Secret = (OwnedObjectPath, Vec<u8>, Vec<u8>, String);

fn attrs() -> HashMap<&'static str, &'static str> {
    HashMap::from([("application", "tab-search"), ("purpose", "snapshot-key")])
}

pub fn get_or_create() -> KeyState {
    #[cfg(debug_assertions)]
    if let Ok(hex) = std::env::var("TAB_SEARCH_TEST_KEY") {
        // Test builds only; release builds ignore this variable entirely.
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .filter_map(|i| hex.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok()))
            .collect();
        return Key::from_bytes(&bytes).map_or(KeyState::Unavailable("bad test key".into()), KeyState::Ready);
    }
    if std::env::var("TAB_SEARCH_KEYRING").as_deref() == Ok("off") {
        return KeyState::Unavailable("keyring disabled".into());
    }
    match try_get_or_create() {
        Ok(s) => s,
        Err(e) => KeyState::Unavailable(e.to_string()),
    }
}

fn try_get_or_create() -> zbus::Result<KeyState> {
    let conn = Connection::session()?;
    let reply = conn.call_method(Some(SVC), PATH, Some(I_SVC), "OpenSession", &("plain", Value::from("")))?;
    let (_out, session): (OwnedValue, OwnedObjectPath) = reply.body().deserialize()?;
    let result = with_session(&conn, &session);
    let _ = conn.call_method(Some(SVC), session.as_str(), Some("org.freedesktop.Secret.Session"), "Close", &());
    result
}

fn with_session(conn: &Connection, session: &OwnedObjectPath) -> zbus::Result<KeyState> {
    let reply = conn.call_method(Some(SVC), PATH, Some(I_SVC), "SearchItems", &(attrs(),))?;
    let (unlocked, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) = reply.body().deserialize()?;

    if let Some(item) = unlocked.first() {
        let reply = conn.call_method(Some(SVC), PATH, Some(I_SVC), "GetSecrets", &(vec![item.clone()], session))?;
        let mut secrets: HashMap<OwnedObjectPath, Secret> = reply.body().deserialize()?;
        if let Some((_, _, mut value, _)) = secrets.remove(item) {
            let key = Key::from_bytes(&value);
            value.zeroize();
            if let Some(k) = key {
                return Ok(KeyState::Ready(k));
            }
        }
        return Ok(KeyState::Unavailable("key in keyring has the wrong size".into()));
    }
    if !locked.is_empty() {
        return Ok(KeyState::Locked);
    }

    // No key yet: create one, but only in an unlocked collection.
    let reply = conn.call_method(
        Some(SVC),
        DEFAULT_COLLECTION,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(I_COL, "Locked"),
    )?;
    let v: OwnedValue = reply.body().deserialize()?;
    if bool::try_from(v).unwrap_or(true) {
        return Ok(KeyState::Locked);
    }

    let key = Key::random();
    let attr_map: HashMap<String, String> = attrs().into_iter().map(|(k, v)| (k.into(), v.into())).collect();
    let props: HashMap<&str, Value> = HashMap::from([
        ("org.freedesktop.Secret.Item.Label", Value::from("tab-search encryption key")),
        ("org.freedesktop.Secret.Item.Attributes", Value::from(attr_map)),
    ]);
    let secret: (ObjectPath, Vec<u8>, Vec<u8>, &str) =
        (session.as_ref(), Vec::new(), key.bytes().to_vec(), "application/octet-stream");
    let reply = conn.call_method(Some(SVC), DEFAULT_COLLECTION, Some(I_COL), "CreateItem", &(props, secret, true))?;
    let (_item, prompt): (OwnedObjectPath, OwnedObjectPath) = reply.body().deserialize()?;
    if prompt.as_str() != "/" {
        // The keyring wants to ask the user; we never trigger dialogs.
        return Ok(KeyState::Locked);
    }
    Ok(KeyState::Ready(key))
}

/// What the daemon's session bus can reach. Under systemd it's the filtered
/// proxy (keyring only); the real bus would also show systemd, the portal,
/// the shell… which a compromised daemon could misuse.
pub fn session_bus_check() -> String {
    if std::env::var("TAB_SEARCH_KEYRING").as_deref() == Ok("off") {
        return "not checked (keyring off)".into();
    }
    let names = (|| -> zbus::Result<Vec<String>> {
        let conn = Connection::session()?;
        let reply = conn.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ListNames", &())?;
        reply.body().deserialize()
    })();
    match names {
        Err(_) => "unavailable".into(),
        Ok(names) => {
            let risky = ["org.freedesktop.systemd1", "org.gnome.Shell", "org.freedesktop.portal.Desktop", "org.freedesktop.Notifications"];
            if names.iter().any(|n| risky.contains(&n.as_str())) {
                "UNFILTERED (reaches other session services)".into()
            } else {
                "filtered: keyring only".into()
            }
        }
    }
}

/// Removes our key from the keyring (used by `wipe`).
pub fn delete() -> zbus::Result<usize> {
    if std::env::var("TAB_SEARCH_KEYRING").as_deref() == Ok("off") {
        return Ok(0);
    }
    #[cfg(debug_assertions)]
    if std::env::var("TAB_SEARCH_TEST_KEY").is_ok() {
        return Ok(0);
    }
    let conn = Connection::session()?;
    let reply = conn.call_method(Some(SVC), PATH, Some(I_SVC), "SearchItems", &(attrs(),))?;
    let (unlocked, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) = reply.body().deserialize()?;
    let mut n = 0;
    for item in unlocked.iter().chain(&locked) {
        if conn.call_method(Some(SVC), item.as_str(), Some(I_ITEM), "Delete", &()).is_ok() {
            n += 1;
        }
    }
    Ok(n)
}
