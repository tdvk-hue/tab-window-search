// Which Claude Code sessions are working, and which have finished since you
// last looked at them.
//
// Claude Code puts its state in the terminal title: "◐ topic" / "◑ topic"
// (alternating every second) while it works, "✳ topic" when it is idle.
// The title alone can't tell "just finished, answer waiting" from "idle,
// already read", so the shell, which is always running, remembers it:
//   working → idle while that window isn't focused  = done, unseen
//   focusing the window                             = seen (plain idle)
// Only title changes are watched; the spinner flipping ◐/◑ is the same
// state and costs a string compare.
//
// Ptyxis titles a window after its active tab, so a window that has shown
// Claude Code and now shows another tab is kept, as UNKNOWN: Claude may well
// be running in the tab behind (the launcher checks that a claude process
// still exists).
//
// GNOME turns extensions off while the screen is locked, so the states are
// kept across that: a session that was working before the lock and is idle
// after it finished while you were away, and counts as unseen.
import GLib from 'gi://GLib';

export const UNKNOWN = 0;
export const WORKING = 1;
export const IDLE = 2;

// Same glyphs as the launcher: today's ◐/◑ and ✳, and the spinner frames
// older versions used, so no version flips a session in and out.
const WORKING_GLYPHS = new Set(['◐', '◑', '◓', '◒', '✻', '✽', '✶', '✢', '·']);

function stateOf(title) {
    const first = [...(title ?? '').trimStart()][0];
    if (WORKING_GLYPHS.has(first))
        return WORKING;
    return first === '✳' ? IDLE : UNKNOWN;
}

// survives disable() → enable() (screen lock)
let saved = null;

export class Sessions {
    /** onChange: called when a session changes state or is seen. */
    constructor(onChange) {
        this._onChange = onChange;
        this._states = new Map(); // window id → {state, since (µs), unseen}
        this._before = saved ?? new Map(); // from before the lock
        saved = null;
        global.display.connectObject(
            'window-created', (_d, win) => this._watch(win),
            'notify::focus-window', () => this._focused(), this);
        global.get_window_actors().forEach(a => this._watch(a.meta_window));
        this._before = new Map();
    }

    _watch(win) {
        win.connectObject(
            'notify::title', () => this._update(win),
            'unmanaged', () => {
                win.disconnectObject(this);
                if (this._states.delete(win.get_id()))
                    this._onChange();
            }, this);
        this._update(win, true);
    }

    _update(win, initial = false) {
        const id = win.get_id();
        const state = stateOf(win.get_title());
        const old = this._states.get(id) ?? this._before.get(id);
        if (initial && old && old.state === state) {
            this._states.set(id, old); // unchanged over the lock
            return;
        }
        // Finished during the lock: nobody was looking, focused or not.
        const away = initial && this._before.has(id);
        if (state === UNKNOWN && !old)
            return; // never was Claude Code
        if (old?.state === state)
            return;
        this._states.set(id, {
            state,
            since: GLib.get_monotonic_time(),
            unseen: state === IDLE && old?.state === WORKING && (away || !win.has_focus()),
            // UNKNOWN: another tab is showing
        });
        if (!initial)
            this._onChange();
    }

    _focused() {
        const win = global.display.focus_window;
        const s = win && this._states.get(win.get_id());
        if (s?.unseen) {
            s.unseen = false;
            this._onChange();
        }
    }

    /** [(window id, state, seconds in that state, unseen)]; state UNKNOWN:
     *  it showed Claude Code before, another tab is active now. */
    list() {
        const now = GLib.get_monotonic_time();
        return [...this._states].map(([id, s]) =>
            [id, s.state, Math.round((now - s.since) / 1e6), s.unseen]);
    }

    destroy() {
        global.display.disconnectObject(this);
        global.get_window_actors().forEach(a => a.meta_window.disconnectObject(this));
        saved = this._states;
    }
}
