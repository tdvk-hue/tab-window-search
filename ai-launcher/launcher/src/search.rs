//! What the search bar looks through besides the apps and open windows:
//! Claude Code's past conversations (its logs in ~/.claude/projects) and
//! the folders they worked in.
//!
//! The logs are large (tens of MB) but only ever grow at the end, so the
//! index remembers how far it read each file and later reads only what was
//! added. It runs off the UI thread; the launcher searches whatever it has.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A past Claude Code conversation.
#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub title: String,
    /// Where it was started: `claude --resume` must run there.
    pub launch_dir: String,
    /// Every folder it worked in.
    pub dirs: Vec<String>,
    pub modified: SystemTime,
}

/// A folder worth starting Claude Code in: one sessions worked in that
/// looks like a project (a git repo or a build/manifest file), not every
/// `src` or `build` they passed through.
#[derive(Clone, Debug)]
pub struct Project {
    pub dir: String,
    pub name: String,
    pub modified: SystemTime,
}

const PROJECT_MARKERS: &[&str] = &[
    ".git", "Cargo.toml", "package.json", "pyproject.toml", "go.mod", "meson.build",
    "CMakeLists.txt", "Makefile", "install.sh", "setup.sh", "metadata.json",
];

fn is_project(dir: &str) -> bool {
    let p = Path::new(dir);
    p.is_dir() && PROJECT_MARKERS.iter().any(|m| p.join(m).exists())
}

/// Session ids are UUIDs; anything else is not offered (it goes into a
/// shell command).
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

#[derive(Default)]
struct FileState {
    read_to: u64,
    title: Option<String>,
    launch_dir: Option<String>,
    dirs: BTreeSet<String>,
    modified: Option<SystemTime>,
}

#[derive(Default)]
pub struct Index {
    files: HashMap<PathBuf, FileState>,
    // folder → (exists, is a project), looked up once, off the UI thread
    dirs: HashMap<String, (bool, bool)>,
}

fn projects_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".claude").join("projects")
}

impl Index {
    /// Reads what was added to the logs since the last call.
    pub fn update(&mut self) {
        let mut seen = BTreeSet::new();
        let Ok(projects) = std::fs::read_dir(projects_dir()) else { return };
        for project in projects.flatten() {
            let Ok(files) = std::fs::read_dir(project.path()) else { continue };
            for file in files.flatten() {
                let path = file.path();
                if path.extension().is_none_or(|e| e != "jsonl") {
                    continue;
                }
                let Ok(meta) = file.metadata() else { continue };
                seen.insert(path.clone());
                let state = self.files.entry(path.clone()).or_default();
                if meta.len() < state.read_to {
                    *state = FileState::default(); // rewritten
                }
                state.modified = meta.modified().ok();
                if meta.len() > state.read_to {
                    read_new(&path, state);
                }
            }
        }
        self.files.retain(|p, _| seen.contains(p));
        for s in self.files.values() {
            for d in s.dirs.iter().chain(s.launch_dir.iter()) {
                if !self.dirs.contains_key(d) {
                    let exists = Path::new(d).is_dir();
                    self.dirs.insert(d.clone(), (exists, exists && is_project(d)));
                }
            }
        }
    }

    /// Project folders, one per name (the most recently used), newest first.
    pub fn projects(&self, home: &str) -> Vec<Project> {
        let mut by_name: HashMap<String, Project> = HashMap::new();
        for s in self.files.values() {
            let modified = s.modified.unwrap_or(SystemTime::UNIX_EPOCH);
            for d in &s.dirs {
                if d == home || d.contains("/.") || !self.dirs.get(d).is_some_and(|x| x.1) {
                    continue;
                }
                let name = Path::new(d).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let e = by_name.entry(name.clone()).or_insert(Project { dir: d.clone(), name, modified });
                if modified > e.modified {
                    e.dir = d.clone();
                    e.modified = modified;
                }
            }
        }
        let mut out: Vec<Project> = by_name.into_values().collect();
        out.sort_by(|a, b| b.modified.cmp(&a.modified));
        out
    }

    pub fn sessions(&self) -> Vec<Session> {
        let mut out: Vec<Session> = self
            .files
            .iter()
            .filter_map(|(path, s)| {
                let id = path.file_stem()?.to_str()?.to_string();
                // Resuming needs its start folder, and a sane id.
                let launch = s.launch_dir.as_ref()?;
                if !valid_id(&id) || !self.dirs.get(launch).is_some_and(|x| x.0) {
                    return None;
                }
                Some(Session {
                    id,
                    title: s.title.clone()?,
                    launch_dir: s.launch_dir.clone()?,
                    dirs: s.dirs.iter().cloned().collect(),
                    modified: s.modified.unwrap_or(SystemTime::UNIX_EPOCH),
                })
            })
            .collect();
        out.sort_by(|a, b| b.modified.cmp(&a.modified));
        out
    }
}

/// Reads whole lines from where it stopped; a line still being written
/// is read next time.
fn read_new(path: &Path, state: &mut FileState) {
    let Ok(mut f) = File::open(path) else { return };
    if f.seek(SeekFrom::Start(state.read_to)).is_err() {
        return;
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return;
    }
    let Some(end) = buf.iter().rposition(|&b| b == b'\n') else { return };
    let text = String::from_utf8_lossy(&buf[..=end]);
    for value in json_values(&text, "\"cwd\":\"") {
        if state.launch_dir.is_none() {
            state.launch_dir = Some(value.clone());
        }
        state.dirs.insert(value);
    }
    if let Some(title) = json_values(&text, "\"aiTitle\":\"").pop() {
        state.title = Some(title); // the latest one
    }
    state.read_to += end as u64 + 1;
}

/// The string values after every `key` (which ends in the opening quote).
fn json_values(text: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(key) {
        rest = &rest[i + key.len()..];
        let mut value = String::new();
        let mut chars = rest.char_indices().peekable();
        let mut end = rest.len();
        while let Some((j, c)) = chars.next() {
            match c {
                '"' => {
                    end = j + 1;
                    break;
                }
                '\\' => match chars.next() {
                    Some((_, 'n')) => value.push(' '),
                    Some((_, 't' | 'r' | 'b' | 'f')) => value.push(' '),
                    Some((_, 'u')) => {
                        let mut hex = String::with_capacity(4);
                        while hex.len() < 4 {
                            if let Some(&(_, d)) = chars.peek() {
                                if d.is_ascii_hexdigit() {
                                    hex.push(chars.next().unwrap().1);
                                } else {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                        if hex.len() == 4 {
                            if let Ok(code) = u32::from_str_radix(&hex, 16) {
                                if (0xD800..=0xDBFF).contains(&code) {
                                    let mut low_ok = false;
                                    let mut look = chars.clone();
                                    let seq: String = look.by_ref().take(6).map(|(_, c)| c).collect();
                                    if let Some(low_hex) = seq.strip_prefix("\\u") {
                                        if low_hex.len() == 4 && low_hex.chars().all(|d| d.is_ascii_hexdigit()) {
                                            if let Ok(low) = u32::from_str_radix(low_hex, 16) {
                                                if (0xDC00..=0xDFFF).contains(&low) {
                                                    for _ in 0..6 {
                                                        chars.next();
                                                    }
                                                    let cp = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                                                    if let Some(ch) = char::from_u32(cp) {
                                                        value.push(ch);
                                                        low_ok = true;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if !low_ok {
                                        value.push('\u{FFFD}');
                                    }
                                } else if let Some(ch) = char::from_u32(code) {
                                    value.push(ch);
                                }
                            }
                        } else {
                            value.push('u');
                            value.push_str(&hex);
                        }
                    }
                    Some((_, c)) => value.push(c),
                    None => break,
                },
                c => value.push(c),
            }
        }
        rest = &rest[end.min(rest.len())..];
        if !value.is_empty() {
            out.push(value);
        }
    }
    out
}

// ---- results -------------------------------------------------------------

/// What choosing a result does.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Open the app (its latest window, or start it): index into the apps.
    App(usize),
    /// Raise an open window.
    Window(u64),
    /// `claude --resume <id>` in `dir`.
    Resume { dir: String, id: String },
    /// A new Claude Code session in `dir`.
    NewSession { dir: String },
    // Further sources plug in the same way: a variant here, a Group, and
    // their own ranked hits in `Sources`.
}

/// Which group a result belongs to; also its order when scores tie.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    App,
    Window,
    Conversation,
    Project,
}


#[derive(Clone, Debug)]
pub struct Hit {
    pub group: Group,
    pub title: String,
    pub detail: String,
    pub score: i32,
    /// For windows and apps: which app (for the icon).
    pub app: Option<usize>,
    pub action: Action,
}

/// Something to search: the launcher passes what it has open.
pub struct Sources<'a> {
    pub apps: &'a [String],
    /// (window id, app index, title)
    pub windows: &'a [(u64, usize, String)],
    pub sessions: &'a [Session],
    pub projects: &'a [Project],
    pub home: &'a str,
}

const MAX_HITS: usize = 8;

/// All matches, best first. Apps and open windows come before history:
/// what is open is usually what is wanted.
pub fn search(query: &str, src: &Sources) -> Vec<Hit> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for (i, name) in src.apps.iter().enumerate() {
        if let Some(s) = score(q, name) {
            hits.push(Hit {
                group: Group::App,
                title: name.clone(),
                detail: "App".into(),
                score: s + 300,
                app: Some(i),
                action: Action::App(i),
            });
        }
    }
    let mut open_titles = Vec::new();
    for (id, app, title) in src.windows {
        let app_name = src.apps.get(*app).map(String::as_str).unwrap_or("");
        let best = score(q, title).max(score(q, &format!("{app_name} {title}")).map(|s| s - 50));
        if let Some(s) = best {
            hits.push(Hit {
                group: Group::Window,
                title: title.clone(),
                detail: format!("{app_name} · open window"),
                score: s + 200,
                app: Some(*app),
                action: Action::Window(*id),
            });
        }
        open_titles.push(title.to_lowercase());
    }
    let now = SystemTime::now();
    let recency = |t: SystemTime| {
        let days = now.duration_since(t).map(|d| d.as_secs() / 86400).unwrap_or(0) as i32;
        (60 - days * 4).max(0)
    };
    let short = |dir: &str| -> String {
        if dir == src.home {
            "home folder".into()
        } else {
            Path::new(dir).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| dir.into())
        }
    };
    // Past conversations: by title, or by a folder they worked in.
    for session in src.sessions {
        // An open Claude Code window titled like it is that conversation.
        if open_titles.contains(&session.title.to_lowercase()) {
            continue;
        }
        let by_title = score(q, &session.title);
        let by_dir = session
            .dirs
            .iter()
            .filter(|d| *d != src.home)
            .filter_map(|d| score(q, &short(d)))
            .max()
            .map(|s| s - 150);
        if let Some(s) = by_title.max(by_dir) {
            let place = session
                .dirs
                .iter()
                .rev()
                .find(|d| *d != src.home && score(q, &short(d)).is_some())
                .unwrap_or(&session.launch_dir);
            hits.push(Hit {
                group: Group::Conversation,
                title: session.title.clone(),
                detail: format!("Claude Code · {} · {}", short(place), ago(session.modified)),
                score: s + recency(session.modified),
                app: None,
                action: Action::Resume { dir: session.launch_dir.clone(), id: session.id.clone() },
            });
        }
    }
    // Project folders worked in: start a new session there.
    let tilde = |dir: &str| match dir.strip_prefix(&format!("{}/", src.home)) {
        Some(rest) => format!("~/{rest}"),
        None => dir.to_string(),
    };
    for project in src.projects {
        if let Some(s) = score(q, &project.name) {
            hits.push(Hit {
                group: Group::Project,
                title: project.name.clone(),
                detail: format!("New Claude Code session · {}", tilde(&project.dir)),
                score: s - 250 + recency(project.modified) / 2, // resuming ranks above
                app: None,
                action: Action::NewSession { dir: project.dir.clone() },
            });
        }
    }
    hits.sort_by(|a, b| b.score.cmp(&a.score).then(a.group.cmp(&b.group)));
    // At most a few of each kind, so one kind can't crowd out the rest.
    let mut per_group: HashMap<Group, usize> = HashMap::new();
    hits.retain(|h| {
        let n = per_group.entry(h.group).or_default();
        *n += 1;
        *n <= match h.group {
            Group::App => 3,
            Group::Window => 4,
            Group::Conversation => 4,
            Group::Project => 2,
        }
    });
    hits.truncate(MAX_HITS);
    hits
}

/// How well `query` matches `text`, or None. Every word of the query must
/// appear; a whole match beats a start, a word start beats the middle of a
/// word. Initials also match ("cc" → Claude Code).
pub fn score(query: &str, text: &str) -> Option<i32> {
    let text_l = text.to_lowercase();
    let query_l = query.trim().to_lowercase();
    if query_l.is_empty() {
        return None;
    }
    if text_l == query_l {
        return Some(1000);
    }
    let mut total = 0;
    for word in query_l.split_whitespace() {
        let s = if text_l.starts_with(word) {
            800
        } else if let Some(i) = word_start(&text_l, word) {
            600 - (i.min(100) as i32)
        } else if let Some(i) = text_l.find(word).filter(|_| word.chars().count() >= 3) {
            300 - (i.min(100) as i32)
        } else if initials(&text_l).starts_with(word) && word.len() >= 2 {
            250
        } else {
            return None;
        };
        total += s;
    }
    Some(total / query_l.split_whitespace().count().max(1) as i32)
}

fn word_start(text: &str, word: &str) -> Option<usize> {
    text.match_indices(word).map(|(i, _)| i).find(|&i| {
        i == 0 || !text[..i].chars().next_back().is_some_and(char::is_alphanumeric)
    })
}

fn initials(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric()).filter_map(|w| w.chars().next()).collect()
}

/// "4m ago", "3h ago", "2d ago"
pub fn ago(t: SystemTime) -> String {
    let s = SystemTime::now().duration_since(t).map(|d| d.as_secs()).unwrap_or(0);
    match s {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_with_escapes() {
        let t = r#"{"cwd":"/a/b","x":1}{"aiTitle":"Fix \"glass\" æ blur"}"#;
        assert_eq!(json_values(t, "\"cwd\":\""), vec!["/a/b"]);
        assert_eq!(json_values(t, "\"aiTitle\":\""), vec!["Fix \"glass\" æ blur"]);
    }

    #[test]
    fn ranking() {
        assert!(score("grok", "Grok").unwrap() > score("gr", "Grok").unwrap());
        assert!(score("chat", "ChatGPT").unwrap() > score("gpt", "ChatGPT").unwrap());
        assert!(score("cc", "Claude Code").is_some());
        assert!(score("tab search", "tab-window-search/tab-search").is_some());
        assert!(score("xyz", "Claude").is_none());
        assert!(score("gr", "Upgrade Fedora").is_none()); // too short for mid-word
        assert!(score("gra", "Upgrade Fedora").is_some());
    }

    #[test]
    fn groups_and_actions() {
        let apps = vec!["ChatGPT".to_string(), "Claude Code".to_string()];
        let windows = vec![(7, 1, "Fix glass blur".to_string())];
        let sessions = vec![Session {
            id: "abc".into(),
            title: "Tab search daemon".into(),
            launch_dir: "/home/u".into(),
            dirs: vec!["/home/u".into(), "/tmp".into()],
            modified: SystemTime::now(),
        }];
        let projects = vec![Project { dir: "/home/u/code/tab-search".into(), name: "tab-search".into(), modified: SystemTime::now() }];
        let src = Sources { apps: &apps, windows: &windows, sessions: &sessions, projects: &projects, home: "/home/u" };
        let hits = search("chat", &src);
        assert_eq!(hits[0].action, Action::App(0));
        let hits = search("glass", &src);
        assert_eq!(hits[0].action, Action::Window(7));
        let hits = search("daemon", &src);
        assert_eq!(hits[0].action, Action::Resume { dir: "/home/u".into(), id: "abc".into() });
        assert!(search("", &src).is_empty());
        let hits = search("tab-search", &src);
        assert!(hits.iter().any(|h| h.action == Action::NewSession { dir: "/home/u/code/tab-search".into() }
            && h.detail.ends_with("~/code/tab-search")));
        assert!(valid_id("39e77e59-f810-4d7f-ae39-b6d7a829d66f"));
        assert!(!valid_id("x;rm -rf ~"));
    }

    #[test]
    fn adversarial_json_values_surrogate_pair_and_truncated_escape() {
        assert_eq!(
            json_values(r#"{"aiTitle":"Ship \uD83D\uDE80 now"}"#, "\"aiTitle\":\""),
            vec!["Ship 🚀 now"]
        );
        assert_eq!(
            json_values(r#"{"aiTitle":"bad \u12"}{"aiTitle":"next"}"#, "\"aiTitle\":\""),
            vec!["bad u12", "next"]
        );
    }
}
