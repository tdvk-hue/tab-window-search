//! Hyprland's two sockets: requests (`.socket.sock`) and events (`.socket2.sock`).
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

fn dir() -> Option<PathBuf> {
    let sig = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let run = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(run).join("hypr").join(sig))
}

/// One request, the whole reply.
pub fn request(cmd: &str) -> Option<String> {
    let mut s = UnixStream::connect(dir()?.join(".socket.sock")).ok()?;
    s.write_all(cmd.as_bytes()).ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    Some(out)
}

pub fn json(cmd: &str) -> Option<serde_json::Value> {
    serde_json::from_str(&request(&format!("j/{cmd}"))?).ok()
}

/// "0x55d0…" → number. Events give it without the prefix.
pub fn parse_address(s: &str) -> Option<u64> {
    u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

pub struct Win {
    pub id: u64,
    pub class: String,
    pub title: String,
    pub minimized: bool,
    pub order: i64,
    /// Logical position and size on its monitor's layout.
    pub at: (f64, f64),
    pub size: (f64, f64),
}

/// Mapped windows, most recently used first.
pub fn windows() -> Vec<Win> {
    let Some(serde_json::Value::Array(list)) = json("clients") else { return Vec::new() };
    let mut wins: Vec<Win> = list
        .iter()
        .filter(|w| w["mapped"].as_bool().unwrap_or(false))
        .filter_map(|w| {
            let workspace = w["workspace"]["name"].as_str().unwrap_or("");
            Some(Win {
                id: parse_address(w["address"].as_str()?)?,
                class: w["class"].as_str().unwrap_or("").to_owned(),
                title: w["title"].as_str().unwrap_or("").to_owned(),
                minimized: w["hidden"].as_bool().unwrap_or(false) || workspace == "special:minimized",
                order: w["focusHistoryID"].as_i64().unwrap_or(i64::MAX),
                at: (w["at"][0].as_f64().unwrap_or(0.0), w["at"][1].as_f64().unwrap_or(0.0)),
                size: (w["size"][0].as_f64().unwrap_or(0.0), w["size"][1].as_f64().unwrap_or(0.0)),
            })
        })
        .collect();
    wins.sort_by_key(|w| w.order);
    wins
}

pub fn focused() -> u64 {
    json("activewindow").and_then(|w| parse_address(w["address"].as_str()?)).unwrap_or(0)
}

fn dispatch(lua: &str) -> bool {
    request(&format!("dispatch {lua}")).is_some_and(|r| r.trim() == "ok")
}

pub fn activate(id: u64) -> bool {
    dispatch(&format!("hl.dsp.focus({{ window = \"address:0x{id:x}\" }})"))
}

pub fn close(id: u64) -> bool {
    dispatch(&format!("hl.dsp.window.close({{ window = \"address:0x{id:x}\" }})"))
}

/// Calls `on_event(name, data)` for every compositor event, on this thread.
pub fn events(mut on_event: impl FnMut(&str, &str)) {
    let Some(path) = dir().map(|d| d.join(".socket2.sock")) else { return };
    let Ok(stream) = UnixStream::connect(path) else { return };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        if let Some((name, data)) = line.split_once(">>") {
            on_event(name, data);
        }
    }
}
