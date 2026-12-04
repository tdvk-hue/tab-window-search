import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GdkPixbuf from 'gi://GdkPixbuf';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import {Glass} from './glass.js';
import {Live} from './live.js';
import {Sessions} from './sessions.js';

Gio._promisify(Shell.Screenshot, 'composite_to_stream');

// Shell side of the AI Launcher (the program is ~/.local/bin/ai-launcher):
//  - GTK apps can't see or capture other windows on Wayland, so the shell
//    lists, captures, activates and closes them over D-Bus. Thumbnails are
//    written as PNGs to $XDG_RUNTIME_DIR/ai-launcher-thumbs/<window id>.png.
//  - Keeps the launcher window out of the taskbar and Alt+Tab.
//  - Tracks which Claude Code sessions are working or done (sessions.js).
//  - Blurs what is behind the launcher's panes (glass.js); the launcher
//    tells it where they are with SetGlass. tab-search's pop-up may do the
//    same for its own window, and use List/Activate.
//  - The open/close shortcut, and starting the launcher hidden at login so
//    it opens instantly (setting keep-resident).
// Settings live in the schema org.gnome.shell.extensions.ai-launcher; the
// launcher reads them too.
const BUS_NAME = 'local.AiLauncher.Windows';
const OBJECT_PATH = '/local/AiLauncher/Windows';
const LAUNCHER_ID = 'local.ai.launcher';
// tab-search's own pop-up (tab-search/ui): a separate app that may use
// the glass and List/Activate (to raise Chrome), and is kept out of the
// taskbar like the launcher. Nothing else.
const TABS_ID = 'local.tab.search';
const TABS_PATH = '/local/tab/search';
const LAUNCHER_PATH = '/local/ai/launcher';
const SCHEMA = 'org.gnome.shell.extensions.ai-launcher';
const PREWARM_DELAY_S = 3; // after login, so it doesn't compete with it
const IFACE = `
<node>
  <interface name="local.AiLauncher.Windows">
    <!-- Normal windows, most recently used first:
         (id, app id, wm class, title, minimized) -->
    <method name="List">
      <arg type="a(tsssb)" direction="out" name="windows"/>
    </method>
    <!-- Captures a window, scaled to fit max_width x max_height, and
         returns the PNG's path. -->
    <method name="Thumbnail">
      <arg type="t" direction="in" name="id"/>
      <arg type="u" direction="in" name="max_width"/>
      <arg type="u" direction="in" name="max_height"/>
      <arg type="s" direction="out" name="path"/>
    </method>
    <method name="Activate">
      <arg type="t" direction="in" name="id"/>
    </method>
    <method name="Close">
      <arg type="t" direction="in" name="id"/>
    </method>
    <!-- Where the launcher's glass panes are, in its window's surface
         coordinates: (x, y, width, height, corner radius, opacity).
         Empty: no glass. -->
    <method name="SetGlass">
      <arg type="a(dddddd)" direction="in" name="panes"/>
    </method>
    <!-- Live previews: a live clone of a window per card, drawn by the
         shell above the caller's surface (nothing is captured). Each item:
         (window id from List, (x, y, w, h) card, (x, y, w, h) visible part
         of the card, crop from the window's top in its logical px, corner
         radius, holes (x, y, w, h, radius) where the caller's own drawing
         shows through: a badge or button on the picture, at most 4).
         Coordinates as SetGlass. Empty: none. -->
    <method name="SetLive">
      <arg type="a(t(dddd)(dddd)dda(ddddd))" direction="in" name="items"/>
    </method>
    <!-- Claude Code sessions: (window id, state 1 working / 2 idle /
         0 another tab showing now, seconds in that state, finished since
         last focused) -->
    <!-- The focused window's id, 0 when none (desktop, overview). -->
    <method name="Focused">
      <arg type="t" direction="out" name="id"/>
    </method>
    <method name="Sessions">
      <arg type="a(tuxb)" direction="out" name="sessions"/>
    </method>
    <signal name="SessionsChanged"/>
    <signal name="WindowsChanged"/>
  </interface>
</node>`;

export default class AiLauncherWindows extends Extension {
    enable() {
        this._thumbDir = GLib.build_filenamev(
            [GLib.get_user_runtime_dir(), 'ai-launcher-thumbs']);
        GLib.mkdir_with_parents(this._thumbDir, 0o700);

        this._dbus = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._dbus.export(Gio.DBus.session, OBJECT_PATH);
        this._nameId = Gio.bus_own_name(Gio.BusType.SESSION, BUS_NAME,
            Gio.BusNameOwnerFlags.NONE, null, null, null);
        this._launcherOwner = null;
        this._tabsOwner = null;
        this._tabsWatchId = Gio.bus_watch_name(Gio.BusType.SESSION, TABS_ID,
            Gio.BusNameWatcherFlags.NONE,
            (_c, _name, owner) => {
                this._tabsOwner = owner;
                this._claimWindows(TABS_ID);
            },
            () => {
                this._tabsOwner = null;
                this._tabsGlass?.setRects([]);
                this._tabsLive?.clear();
            });
        this._watchId = Gio.bus_watch_name(Gio.BusType.SESSION, LAUNCHER_ID,
            Gio.BusNameWatcherFlags.NONE,
            (_c, _name, owner) => {
                this._launcherOwner = owner;
                this._claimWindows(LAUNCHER_ID);
            },
            () => {
                // Quit or crashed: its glass goes with it.
                this._launcherOwner = null;
                this._glass?.setRects([]);
                this._live?.clear();
            });

        Shell.WindowTracker.get_default().connectObject(
            'tracked-windows-changed',
            () => this._dbus?.emit_signal('WindowsChanged', null), this);

        this._settings = this.getSettings(SCHEMA);
        this._glass = new Glass(this._settings);
        this._tabsGlass = new Glass(this._settings);
        this._live = new Live();
        this._tabsLive = new Live();
        this._sessions = new Sessions(() => this._dbus?.emit_signal('SessionsChanged', null));

        // The launcher is an overlay, not an app window: keep it out of the
        // taskbar, the dash and Alt+Tab.
        global.display.connectObject('window-created',
            (_display, win) => this._hideLauncher(win), this);
        global.get_window_actors().forEach(a => this._hideLauncher(a.meta_window));

        Main.wm.addKeybinding('toggle-shortcut', this._settings,
            Meta.KeyBindingFlags.IGNORE_AUTOREPEAT,
            Shell.ActionMode.NORMAL | Shell.ActionMode.OVERVIEW,
            () => this._toggleLauncher());
        // Tab search (its own app): opened from here like the launcher, so a
        // key press in the shell gets its window up and focused.
        Main.wm.addKeybinding('tabs-shortcut', this._settings,
            Meta.KeyBindingFlags.IGNORE_AUTOREPEAT,
            Shell.ActionMode.NORMAL | Shell.ActionMode.OVERVIEW,
            () => this._toggleTabs());
        this._settings.connectObject('changed::keep-resident', () => {
            if (this._settings.get_boolean('keep-resident'))
                this._startLauncher(['--background']);
        }, this);
        // Once per login; enable() also runs after every screen unlock.
        if (!this._prewarmed) {
            this._prewarmId = GLib.timeout_add_seconds(GLib.PRIORITY_LOW,
                PREWARM_DELAY_S, () => {
                    this._prewarmed = true;
                    this._prewarmId = 0;
                    if (this._settings?.get_boolean('keep-resident'))
                        this._startLauncher(['--background']);
                    return GLib.SOURCE_REMOVE;
                });
        }
    }

    /** Full path of the launcher program, or null. */
    _launcherProgram() {
        const candidates = [
            GLib.find_program_in_path('ai-launcher'),
            GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', 'ai-launcher']),
            GLib.build_filenamev([this.path, 'bin', 'ai-launcher']),
        ];
        return candidates.find(p => p && GLib.file_test(p, GLib.FileTest.IS_EXECUTABLE)) ?? null;
    }

    _startLauncher(args = []) {
        const program = this._launcherProgram();
        if (!program) {
            console.warn('AI Launcher: program ai-launcher not found');
            return;
        }
        try {
            Gio.Subprocess.new([program, ...args], Gio.SubprocessFlags.NONE);
        } catch (e) {
            console.warn(`AI Launcher: could not start ${program}: ${e.message}`);
        }
    }

    /** Shortcut: asks the running launcher to toggle (a few ms), or starts
     *  it if it isn't running. */
    _toggleLauncher() {
        this._activate(LAUNCHER_ID, LAUNCHER_PATH, () => this._startLauncher());
    }

    /** Shortcut for tab search: same as the launcher's. Started without
     *  arguments, it shows itself on its first activate. */
    _toggleTabs() {
        this._activate(TABS_ID, TABS_PATH, () => {
            const program = [GLib.find_program_in_path('tab-search-ui'),
                GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', 'tab-search-ui'])]
                .find(p => p && GLib.file_test(p, GLib.FileTest.IS_EXECUTABLE));
            if (!program) {
                console.warn('AI Launcher: tab-search-ui not found');
                return;
            }
            try {
                Gio.Subprocess.new([program], Gio.SubprocessFlags.NONE);
            } catch (e) {
                console.warn(`AI Launcher: could not start ${program}: ${e.message}`);
            }
        });
    }

    /** Asks a running app to toggle (a few ms), or starts it with `start`
     *  if it isn't running. */
    _activate(id, path, start) {
        Gio.DBus.session.call(id, path,
            'org.freedesktop.Application', 'Activate',
            new GLib.Variant('(a{sv})', [{}]), null,
            Gio.DBusCallFlags.NO_AUTO_START, 1000, null, (conn, res) => {
                try {
                    conn.call_finish(res);
                } catch (e) {
                    // Only when it isn't running: after a timeout it may
                    // still be handling the request, and starting it again
                    // would toggle twice.
                    if (e.matches(Gio.DBusError, Gio.DBusError.SERVICE_UNKNOWN) ||
                        e.matches(Gio.DBusError, Gio.DBusError.NAME_HAS_NO_OWNER))
                        start();
                }
            });
    }

    _hideLauncher(win) {
        // On Wayland the app id can arrive just after window-created, so
        // check again when it does; one look with an id is enough.
        const check = () => {
            const id = win.get_gtk_application_id?.() ?? win.get_wm_class();
            if (!id)
                return;
            win.disconnectObject(this);
            if (id !== LAUNCHER_ID && id !== TABS_ID)
                return;
            if (!win.is_skip_taskbar())
                win.hide_from_window_list();
            (id === LAUNCHER_ID ? this._glass : this._tabsGlass)?.setWindow(win);
            this._claim(win, id, true);
        };
        win.connectObject('notify::wm-class', check,
            'notify::gtk-application-id', check, this);
        check();
    }

    /** Live previews go into a pop-up's window only once it is known to
     *  belong to the real app: they show other windows' contents. */
    _claim(win, id, focus) {
        const tabs = id === TABS_ID;
        this._ifOwner(win, tabs ? this._tabsOwner : this._launcherOwner, () => {
            (tabs ? this._tabsLive : this._live)?.setWindow(win);
            if (tabs && focus)
                Main.activateWindow(win);
        });
    }

    /** The app's bus name appeared after its window did. */
    _claimWindows(id) {
        global.get_window_actors().map(a => a.meta_window)
            .filter(w => (w.get_gtk_application_id?.() ?? w.get_wm_class()) === id)
            .forEach(w => this._claim(w, id, false));
    }

    /** Runs `then` if `win` belongs to the process that owns the bus name
     *  (an app id alone can be claimed by anyone).
     *  For tab search it also focuses the window: started with no
     *  xdg-activation token, mutter would map it without focus. */
    _ifOwner(win, owner, then) {
        if (!owner)
            return;
        Gio.DBus.session.call('org.freedesktop.DBus', '/org/freedesktop/DBus',
            'org.freedesktop.DBus', 'GetConnectionUnixProcessID',
            new GLib.Variant('(s)', [owner]), new GLib.VariantType('(u)'),
            Gio.DBusCallFlags.NONE, 1000, null, (conn, res) => {
                let pid;
                try {
                    [pid] = conn.call_finish(res).deepUnpack();
                } catch {
                    return;
                }
                if (pid === win.get_pid() && win.get_compositor_private())
                    then();
            });
    }

    disable() {
        // Runs on screen lock too; the launcher itself keeps running.
        Main.wm.removeKeybinding('toggle-shortcut');
        Main.wm.removeKeybinding('tabs-shortcut');
        if (this._prewarmId) {
            GLib.source_remove(this._prewarmId);
            this._prewarmId = 0;
        }
        this._glass?.destroy();
        this._glass = null;
        this._tabsGlass?.destroy();
        this._tabsGlass = null;
        this._live?.destroy();
        this._live = null;
        this._tabsLive?.destroy();
        this._tabsLive = null;
        this._sessions?.destroy();
        this._sessions = null;
        this._settings?.disconnectObject(this);
        this._settings = null;
        global.display.disconnectObject(this);
        global.get_window_actors().forEach(a => a.meta_window.disconnectObject(this));
        Shell.WindowTracker.get_default().disconnectObject(this);
        if (this._nameId) {
            Gio.bus_unown_name(this._nameId);
            this._nameId = 0;
        }
        if (this._tabsWatchId) {
            Gio.bus_unwatch_name(this._tabsWatchId);
            this._tabsWatchId = 0;
        }
        if (this._watchId) {
            Gio.bus_unwatch_name(this._watchId);
            this._watchId = 0;
        }
        this._dbus?.unexport();
        this._dbus = null;
    }

    _findWindow(id) {
        const win = global.get_window_actors()
            .map(actor => actor.meta_window)
            .find(w => w.get_id() === id);
        if (!win)
            throw new Error(`No window with id ${id}`);
        return win;
    }

    _getNameOwner(name) {
        return new Promise(resolve => {
            Gio.DBus.session.call('org.freedesktop.DBus', '/org/freedesktop/DBus',
                'org.freedesktop.DBus', 'GetNameOwner',
                new GLib.Variant('(s)', [name]), new GLib.VariantType('(s)'),
                Gio.DBusCallFlags.NONE, 500, null, (conn, res) => {
                    try {
                        const [owner] = conn.call_finish(res).deepUnpack();
                        resolve(owner || null);
                    } catch {
                        resolve(null);
                    }
                });
        });
    }

    _isAllowedSync(sender, tabs = false) {
        if (this._launcherOwner && sender === this._launcherOwner)
            return true;
        if (tabs && this._tabsOwner && sender === this._tabsOwner)
            return true;
        return false;
    }

    /** Only the launcher may use the window service: it can capture,
     *  switch to and close any window. `tabs`: tab-search's pop-up may use
     *  this method too. Falls back to GetNameOwner on mismatch so a fast
     *  restart never fails while bus_watch_name catches up. */
    async _ensureAllowed(invocation, tabs = false) {
        const sender = invocation.get_sender();
        if (this._isAllowedSync(sender, tabs))
            return true;
        const checks = [[LAUNCHER_ID, '_launcherOwner']];
        if (tabs)
            checks.push([TABS_ID, '_tabsOwner']);
        for (const [busId, prop] of checks) {
            const owner = await this._getNameOwner(busId);
            if (owner !== this[prop]) {
                this[prop] = owner;
                if (owner)
                    this._claimWindows(busId);
            }
        }
        if (this._isAllowedSync(sender, tabs))
            return true;
        invocation.return_dbus_error('org.freedesktop.DBus.Error.AccessDenied',
            'Only the AI Launcher may use this service');
        return false;
    }

    _fail(invocation, e) {
        invocation.return_error_literal(Gio.DBusError, Gio.DBusError.FAILED, e.message);
    }

    async ListAsync(_params, invocation) {
        if (!await this._ensureAllowed(invocation, true))
            return;
        invocation.return_value(new GLib.Variant('(a(tsssb))', [this._list()]));
    }

    _list() {
        const tracker = Shell.WindowTracker.get_default();
        return global.display.get_tab_list(Meta.TabList.NORMAL_ALL, null)
            .filter(w => !w.is_skip_taskbar())
            .map(w => [
                w.get_id(),
                tracker.get_window_app(w)?.get_id() ?? '',
                w.get_wm_class() ?? '',
                w.get_title() ?? '',
                w.minimized,
            ]);
    }

    async ThumbnailAsync([id, maxWidth, maxHeight], invocation) {
        if (!await this._ensureAllowed(invocation))
            return;
        try {
            const path = await this._thumbnail(id, maxWidth, maxHeight);
            invocation.return_value(new GLib.Variant('(s)', [path]));
        } catch (e) {
            this._fail(invocation, e);
        }
    }

    async _thumbnail(id, maxWidth, maxHeight) {
        const win = this._findWindow(id);
        // Minimized windows aren't drawn: the capture would be empty and
        // overwrite the last real one.
        if (win.minimized)
            throw new Error(`Window ${id} is minimized`);
        const content = win.get_compositor_private()?.paint_to_content(null);
        const texture = content?.get_texture();
        if (!texture)
            throw new Error(`Window ${id} has nothing to capture`);

        const stream = Gio.MemoryOutputStream.new_resizable();
        let pixbuf = await Shell.Screenshot.composite_to_stream(texture,
            0, 0, -1, -1, 1, null, 0, 0, 1, stream);
        stream.close(null);

        // The buffer includes client-side shadows; keep only the frame.
        const frame = win.get_frame_rect();
        const buffer = win.get_buffer_rect();
        const sx = pixbuf.get_width() / buffer.width;
        const sy = pixbuf.get_height() / buffer.height;
        const x = Math.max(0, Math.round((frame.x - buffer.x) * sx));
        const y = Math.max(0, Math.round((frame.y - buffer.y) * sy));
        const w = Math.min(pixbuf.get_width() - x, Math.round(frame.width * sx));
        const h = Math.min(pixbuf.get_height() - y, Math.round(frame.height * sy));
        if (w > 0 && h > 0)
            pixbuf = pixbuf.new_subpixbuf(x, y, w, h);

        const scale = Math.min(1, maxWidth / pixbuf.get_width(),
            maxHeight / pixbuf.get_height());
        if (scale < 1) {
            pixbuf = pixbuf.scale_simple(
                Math.max(1, Math.round(pixbuf.get_width() * scale)),
                Math.max(1, Math.round(pixbuf.get_height() * scale)),
                GdkPixbuf.InterpType.BILINEAR);
        }

        // Write then rename, so the launcher never reads a half-written file.
        const path = GLib.build_filenamev([this._thumbDir, `${id}.png`]);
        pixbuf.savev(`${path}.tmp`, 'png', [], []);
        Gio.File.new_for_path(`${path}.tmp`).move(Gio.File.new_for_path(path),
            Gio.FileCopyFlags.OVERWRITE, null, null);
        return path;
    }

    async FocusedAsync(_params, invocation) {
        if (!await this._ensureAllowed(invocation))
            return;
        const win = Main.overview.visible ? null : global.display.focus_window;
        invocation.return_value(new GLib.Variant('(t)', [win?.get_id() ?? 0]));
    }

    async SessionsAsync(_params, invocation) {
        if (!await this._ensureAllowed(invocation))
            return;
        invocation.return_value(new GLib.Variant('(a(tuxb))', [this._sessions?.list() ?? []]));
    }

    async SetGlassAsync([panes], invocation) {
        if (!await this._ensureAllowed(invocation, true))
            return;
        // Each app's glass goes behind its own window.
        const glass = invocation.get_sender() === this._launcherOwner ? this._glass : this._tabsGlass;
        glass?.setRects(panes);
        invocation.return_value(null);
    }

    async SetLiveAsync([items], invocation) {
        if (!await this._ensureAllowed(invocation, true))
            return;
        const live = invocation.get_sender() === this._launcherOwner ? this._live : this._tabsLive;
        // Only windows List offers; Live leaves out the caller's own window
        // and minimized ones.
        const listed = new Map(global.display.get_tab_list(Meta.TabList.NORMAL_ALL, null)
            .filter(w => !w.is_skip_taskbar())
            .map(w => [w.get_id(), w]));
        live?.setItems(items, id => listed.get(id) ?? null);
        invocation.return_value(null);
    }

    async ActivateAsync([id], invocation) {
        if (!await this._ensureAllowed(invocation, true))
            return;
        try {
            Main.activateWindow(this._findWindow(id),
                global.display.get_current_time_roundtrip());
            invocation.return_value(null);
        } catch (e) {
            this._fail(invocation, e);
        }
    }

    async CloseAsync([id], invocation) {
        if (!await this._ensureAllowed(invocation))
            return;
        try {
            this._findWindow(id).delete(global.display.get_current_time_roundtrip());
            invocation.return_value(null);
        } catch (e) {
            this._fail(invocation, e);
        }
    }
}
