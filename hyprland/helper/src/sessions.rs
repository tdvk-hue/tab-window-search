//! Which Claude Code sessions are working, and which finished since you last
//! looked. Same rules as the GNOME extension's sessions.js: Claude Code puts
//! its state first in the terminal title ("◐ topic" working, "✳ topic" idle).
use std::collections::HashMap;
use std::time::Instant;

pub const UNKNOWN: u32 = 0;
pub const WORKING: u32 = 1;
pub const IDLE: u32 = 2;

fn state_of(title: &str) -> u32 {
    match title.trim_start().chars().next() {
        Some('◐' | '◑' | '◓' | '◒' | '✻' | '✽' | '✶' | '✢' | '·') => WORKING,
        Some('✳') => IDLE,
        _ => UNKNOWN,
    }
}

struct Session {
    state: u32,
    since: Instant,
    unseen: bool,
}

#[derive(Default)]
pub struct Sessions {
    states: HashMap<u64, Session>,
}

impl Sessions {
    /// A window's title as it is now. True when its session changed state.
    pub fn title(&mut self, id: u64, title: &str, focused: bool) -> bool {
        let state = state_of(title);
        let old = self.states.get(&id).map(|s| s.state);
        if old == Some(state) || (state == UNKNOWN && old.is_none()) {
            return false;
        }
        let unseen = state == IDLE && old == Some(WORKING) && !focused;
        self.states.insert(id, Session { state, since: Instant::now(), unseen });
        true
    }

    pub fn closed(&mut self, id: u64) -> bool {
        self.states.remove(&id).is_some()
    }

    /// Looking at a window marks its finished session as seen.
    pub fn focused(&mut self, id: u64) -> bool {
        match self.states.get_mut(&id) {
            Some(s) if s.unseen => {
                s.unseen = false;
                true
            }
            _ => false,
        }
    }

    /// (window id, state, seconds in that state, finished and not yet seen)
    pub fn list(&self) -> Vec<(u64, u32, i64, bool)> {
        self.states.iter().map(|(id, s)| (*id, s.state, s.since.elapsed().as_secs() as i64, s.unseen)).collect()
    }
}
