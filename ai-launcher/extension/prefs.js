// Preferences of the AI Launcher: which apps it shows (and in what order),
// the Claude Code tile, the shortcut and how it behaves. Everything is
// stored in org.gnome.shell.extensions.ai-launcher, which the running
// launcher follows live.
import Adw from 'gi://Adw';
import Gdk from 'gi://Gdk';
import Gio from 'gi://Gio';
import GioUnix from 'gi://GioUnix';
import GLib from 'gi://GLib';
import Gtk from 'gi://Gtk';

import {ExtensionPreferences} from 'resource:///org/gnome/Shell/Extensions/js/extensions/prefs.js';

Gio._promisify(Gio.SocketClient.prototype, 'connect_async', 'connect_finish');
Gio._promisify(Gio.OutputStream.prototype, 'write_all_async', 'write_all_finish');
Gio._promisify(Gio.InputStream.prototype, 'read_bytes_async', 'read_bytes_finish');
Gio._promisify(Gio.IOStream.prototype, 'close_async', 'close_finish');

const SCHEMA = 'org.gnome.shell.extensions.ai-launcher';
const CLAUDE_CODE = 'claude-code';
const TERMINALS = [
    {nick: 'ptyxis', name: 'Ptyxis', program: 'ptyxis'},
    {nick: 'gnome-terminal', name: 'GNOME Terminal', program: 'gnome-terminal'},
    {nick: 'kgx', name: 'Console', program: 'kgx'},
];
const TAB_SEARCH_MAX_FRAME = 4 * 1024 * 1024;
const TEXT_ENC = new TextEncoder();
const TEXT_DEC = new TextDecoder();

/** Lightweight async client for tab-searchd over $XDG_RUNTIME_DIR/tab-search/sock. */
async function tabSearchCall(req) {
    const sockPath = GLib.build_filenamev([GLib.get_user_runtime_dir(), 'tab-search', 'sock']);
    const client = new Gio.SocketClient();
    const conn = await client.connect_async(GioUnix.SocketAddress.new(sockPath), null);
    const out = conn.get_output_stream();
    const inp = conn.get_input_stream();

    const readExact = async n => {
        const outBuf = new Uint8Array(n);
        let got = 0;
        while (got < n) {
            const chunk = await inp.read_bytes_async(n - got, GLib.PRIORITY_DEFAULT, null);
            const arr = chunk.toArray();
            if (!arr.length)
                throw new Error('tab-searchd closed connection');
            outBuf.set(arr, got);
            got += arr.length;
        }
        return outBuf;
    };

    const sendMsg = async obj => {
        const body = TEXT_ENC.encode(JSON.stringify(obj));
        const hdr = new Uint8Array(new Uint32Array([body.length]).buffer);
        const frame = new Uint8Array(4 + body.length);
        frame.set(hdr, 0);
        frame.set(body, 4);
        await out.write_all_async(frame, GLib.PRIORITY_DEFAULT, null);
    };

    const readMsg = async () => {
        const hdr = await readExact(4);
        const len = new DataView(hdr.buffer).getUint32(0, true);
        if (len > TAB_SEARCH_MAX_FRAME)
            throw new Error('frame too large');
        const body = await readExact(len);
        return JSON.parse(TEXT_DEC.decode(body));
    };

    try {
        await sendMsg({type: 'hello', version: 1, role: 'viewer'});
        const welcome = await readMsg();
        if (welcome.type !== 'welcome')
            throw new Error(`unexpected greeting: ${welcome.type}`);
        await sendMsg(req);
        return await readMsg();
    } finally {
        try {
            await conn.close_async(GLib.PRIORITY_DEFAULT, null);
        } catch {
            // already closed
        }
    }
}

/** Connects to settings for as long as `widget` lives. (connectObject is
 *  only available inside GNOME Shell, not in the preferences process.) */
function connectWhile(settings, widget, signals) {
    const ids = Object.entries(signals).map(([signal, cb]) => settings.connect(signal, cb));
    widget.connect('destroy', () => ids.forEach(id => settings.disconnect(id)));
}

function installedApps() {
    return Gio.AppInfo.get_all()
        .filter(a => a.should_show() && a.get_id())
        .sort((a, b) => a.get_display_name().localeCompare(b.get_display_name()));
}

function hasProgram(name) {
    return GLib.find_program_in_path(name) !== null ||
        GLib.file_test(GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', name]),
            GLib.FileTest.IS_EXECUTABLE);
}

/** The apps the launcher shows right now: the saved list, or what it
 *  detects by name when the list is empty. Same rules as the launcher. */
function effectiveApps(settings) {
    const saved = settings.get_strv('apps');
    if (saved.length)
        return saved;
    const names = settings.get_strv('detect-names');
    const ranked = [];
    const seen = new Set();
    for (const app of installedApps()) {
        const name = app.get_display_name();
        const lower = name.toLowerCase();
        const rank = names.findIndex(n => n && lower.includes(n.toLowerCase()));
        if (rank < 0 || seen.has(name))
            continue;
        seen.add(name);
        ranked.push({rank, id: app.get_id()});
    }
    ranked.sort((a, b) => a.rank - b.rank);
    const ids = ranked.map(r => r.id);
    // Same condition as the launcher: the command and a terminal exist.
    const program = settings.get_string('claude-code-command').trim().split(/\s+/)[0];
    if (program && hasProgram(program) && TERMINALS.some(t => hasProgram(t.program)))
        ids.push(CLAUDE_CODE);
    return ids;
}

function describe(id, claudeIcon) {
    if (id === CLAUDE_CODE) {
        return {
            name: 'Claude Code',
            subtitle: 'Opens a terminal running Claude Code',
            icon: claudeIcon ?? Gio.ThemedIcon.new('utilities-terminal'),
        };
    }
    const app = GioUnix.DesktopAppInfo.new(id);
    if (!app)
        return {name: id, subtitle: 'Not installed', icon: Gio.ThemedIcon.new('dialog-warning-symbolic')};
    return {
        name: app.get_display_name(),
        subtitle: app.get_description() ?? '',
        icon: app.get_icon() ?? Gio.ThemedIcon.new('application-x-executable'),
    };
}

function iconImage(gicon, size = 32) {
    const image = Gtk.Image.new_from_gicon(gicon);
    image.set_pixel_size(size);
    return image;
}

export default class AiLauncherPreferences extends ExtensionPreferences {
    fillPreferencesWindow(window) {
        const settings = this.getSettings(SCHEMA);
        window._settings = settings; // keep alive with the window
        window.set_default_size(640, 760);
        window.set_search_enabled(true);
        window.add(this._appsPage(window, settings));
        window.add(this._behaviourPage(window, settings));
        window.add(this._appearancePage(settings));
        window.add(this._tabSearchPage(window, settings));
    }

    // ---- Apps -------------------------------------------------------------

    _appsPage(window, settings) {
        const page = new Adw.PreferencesPage({
            title: 'Apps',
            icon_name: 'view-app-grid-symbolic',
        });

        const group = new Adw.PreferencesGroup({
            title: 'Apps in the launcher',
            description: 'Shown in this order. The first nine open with the number keys.',
        });
        const add = new Gtk.Button({
            child: new Adw.ButtonContent({icon_name: 'list-add-symbolic', label: 'Add App…'}),
            valign: Gtk.Align.CENTER,
            css_classes: ['flat'],
        });
        add.connect('clicked', () => this._addAppDialog(window, settings));
        group.set_header_suffix(add);
        page.add(group);

        const list = new Gtk.ListBox({
            selection_mode: Gtk.SelectionMode.NONE,
            css_classes: ['boxed-list'],
        });
        group.add(list);

        const reset = new Adw.ActionRow({
            title: 'Use detected AI apps',
            subtitle: 'Shows installed apps named ChatGPT, Claude, Gemini, Grok… automatically, including ones you install later',
            activatable: true,
        });
        const resetSwitch = new Gtk.Switch({valign: Gtk.Align.CENTER});
        reset.add_suffix(resetSwitch);
        reset.set_activatable_widget(resetSwitch);
        const autoGroup = new Adw.PreferencesGroup();
        autoGroup.add(reset);
        page.add(autoGroup);

        const claudeIcon = () => {
            const claude = installedApps().find(a => a.get_display_name() === 'Claude');
            return claude?.get_icon() ?? null;
        };

        const rebuild = () => {
            let row;
            while ((row = list.get_first_child()))
                list.remove(row);
            const ids = effectiveApps(settings);
            const auto = settings.get_strv('apps').length === 0;
            resetSwitch.set_active(auto);
            const icon = claudeIcon();
            ids.forEach((id, i) => list.append(this._appRow(settings, ids, id, i, icon)));
            if (!ids.length) {
                list.append(new Adw.ActionRow({
                    title: 'No apps yet',
                    subtitle: 'Use “Add App…” to choose what the launcher shows',
                }));
            }
        };
        resetSwitch.connect('notify::active', () => {
            const auto = settings.get_strv('apps').length === 0;
            if (resetSwitch.active && !auto)
                settings.set_strv('apps', []);
            else if (!resetSwitch.active && auto)
                settings.set_strv('apps', effectiveApps(settings)); // freeze the current list
        });
        connectWhile(settings, list, {'changed::apps': rebuild, 'changed::detect-names': rebuild});
        rebuild();

        page.add(this._claudeCodeGroup(settings));
        return page;
    }

    _appRow(settings, ids, id, index, claudeIcon) {
        const {name, subtitle, icon} = describe(id, claudeIcon);
        const row = new Adw.ActionRow({
            title: GLib.markup_escape_text(name, -1),
            subtitle: index < 9 ? `Key ${index + 1}` : '',
        });
        row.set_tooltip_text(subtitle);
        row.add_prefix(iconImage(icon));

        // Editing the detected list turns it into a fixed list.
        const save = next => settings.set_strv('apps', next);
        const move = delta => {
            const next = [...ids];
            const [item] = next.splice(index, 1);
            next.splice(index + delta, 0, item);
            save(next);
        };
        const button = (iconName, tooltip, sensitive, cb) => {
            const b = new Gtk.Button({
                icon_name: iconName,
                tooltip_text: tooltip,
                sensitive,
                valign: Gtk.Align.CENTER,
                css_classes: ['flat', 'circular'],
            });
            b.connect('clicked', cb);
            return b;
        };
        row.add_suffix(button('go-up-symbolic', 'Move up', index > 0, () => move(-1)));
        row.add_suffix(button('go-down-symbolic', 'Move down', index < ids.length - 1, () => move(1)));
        row.add_suffix(button('user-trash-symbolic', 'Remove from the launcher', true,
            () => save(ids.filter(x => x !== id))));
        return row;
    }

    _addAppDialog(window, settings) {
        const current = new Set(effectiveApps(settings));
        const dialog = new Adw.Dialog({
            title: 'Add App',
            content_width: 440,
            content_height: 560,
        });
        const view = new Adw.ToolbarView();
        view.add_top_bar(new Adw.HeaderBar());
        const search = new Gtk.SearchEntry({
            placeholder_text: 'Search apps',
            margin_start: 12, margin_end: 12, margin_top: 6, margin_bottom: 6,
        });
        view.add_top_bar(search);

        const list = new Gtk.ListBox({
            selection_mode: Gtk.SelectionMode.NONE,
            css_classes: ['boxed-list'],
            margin_start: 12, margin_end: 12, margin_top: 6, margin_bottom: 12,
            valign: Gtk.Align.START,
        });
        const add = id => {
            settings.set_strv('apps', [...effectiveApps(settings), id]);
            dialog.close();
        };
        const entries = [];
        if (!current.has(CLAUDE_CODE)) {
            const claude = installedApps().find(a => a.get_display_name() === 'Claude');
            entries.push({id: CLAUDE_CODE, ...describe(CLAUDE_CODE, claude?.get_icon() ?? null)});
        }
        for (const app of installedApps()) {
            if (!current.has(app.get_id())) {
                entries.push({
                    id: app.get_id(),
                    name: app.get_display_name(),
                    subtitle: app.get_description() ?? '',
                    icon: app.get_icon() ?? Gio.ThemedIcon.new('application-x-executable'),
                });
            }
        }
        for (const e of entries) {
            const row = new Adw.ActionRow({
                title: GLib.markup_escape_text(e.name, -1),
                subtitle: GLib.markup_escape_text(e.subtitle.split('\n')[0], -1),
                subtitle_lines: 1,
                activatable: true,
            });
            row.add_prefix(iconImage(e.icon));
            row.add_suffix(new Gtk.Image({icon_name: 'list-add-symbolic'}));
            row.connect('activated', () => add(e.id));
            row._haystack = `${e.name} ${e.subtitle}`.toLowerCase();
            list.append(row);
        }
        list.set_filter_func(row => !search.text ||
            row._haystack.includes(search.text.toLowerCase()));
        search.connect('search-changed', () => list.invalidate_filter());
        search.connect('activate', () => {
            for (let r = list.get_first_child(); r; r = r.get_next_sibling()) {
                if (r.get_child_visible()) {
                    r.activate();
                    break;
                }
            }
        });

        view.set_content(new Gtk.ScrolledWindow({
            hscrollbar_policy: Gtk.PolicyType.NEVER,
            child: list,
            vexpand: true,
        }));
        dialog.set_child(view);
        dialog.present(window);
        search.grab_focus();
    }

    _claudeCodeGroup(settings) {
        const group = new Adw.PreferencesGroup({
            title: 'Claude Code',
            description: 'The Claude Code tile opens a terminal with this command. Its terminal windows show as previews like the other apps.',
        });

        const command = new Adw.EntryRow({title: 'Command'});
        settings.bind('claude-code-command', command, 'text', Gio.SettingsBindFlags.DEFAULT);
        group.add(command);

        const folder = new Adw.EntryRow({title: 'Start in folder (empty: home folder)'});
        settings.bind('claude-code-directory', folder, 'text', Gio.SettingsBindFlags.DEFAULT);
        const pick = new Gtk.Button({
            icon_name: 'folder-open-symbolic',
            tooltip_text: 'Choose folder',
            valign: Gtk.Align.CENTER,
            css_classes: ['flat'],
        });
        pick.connect('clicked', () => {
            const chooser = new Gtk.FileDialog({title: 'Folder for Claude Code'});
            chooser.select_folder(folder.get_root(), null, (d, res) => {
                try {
                    const file = d.select_folder_finish(res);
                    if (file)
                        settings.set_string('claude-code-directory', file.get_path());
                } catch {
                    // cancelled
                }
            });
        });
        folder.add_suffix(pick);
        group.add(folder);

        const available = TERMINALS.filter(t => hasProgram(t.program));
        const shown = available.length ? available : TERMINALS;
        const terminal = new Adw.ComboRow({
            title: 'Terminal',
            model: Gtk.StringList.new(shown.map(t => t.name)),
        });
        const sync = () => {
            const i = shown.findIndex(t => t.nick === settings.get_string('terminal'));
            terminal.set_selected(Math.max(0, i));
        };
        sync();
        terminal.connect('notify::selected', () => {
            const t = shown[terminal.selected];
            if (t && t.nick !== settings.get_string('terminal'))
                settings.set_string('terminal', t.nick);
        });
        connectWhile(settings, terminal, {'changed::terminal': sync});
        group.add(terminal);
        return group;
    }

    // ---- Behaviour --------------------------------------------------------

    _behaviourPage(window, settings) {
        const page = new Adw.PreferencesPage({
            title: 'Behaviour',
            icon_name: 'preferences-system-symbolic',
        });

        const opening = new Adw.PreferencesGroup({title: 'Opening'});
        opening.add(this._shortcutRow(window, settings));
        const resident = new Adw.SwitchRow({
            title: 'Open instantly',
            subtitle: 'Keeps the launcher loaded in the background (about 100 MB of memory)',
        });
        settings.bind('keep-resident', resident, 'active', Gio.SettingsBindFlags.DEFAULT);
        opening.add(resident);
        page.add(opening);

        const previews = new Adw.PreferencesGroup({title: 'Window previews'});
        const show = new Adw.SwitchRow({
            title: 'Show open windows',
            subtitle: 'Previews of the apps’ windows above the launcher',
        });
        settings.bind('show-previews', show, 'active', Gio.SettingsBindFlags.DEFAULT);
        previews.add(show);
        const delay = new Adw.SpinRow({
            title: 'Hover delay',
            subtitle: 'How long the pointer rests on an app before only its windows show (ms)',
            adjustment: new Gtk.Adjustment({lower: 0, upper: 1000, step_increment: 10, page_increment: 100}),
        });
        settings.bind('hover-delay', delay, 'value', Gio.SettingsBindFlags.DEFAULT);
        settings.bind('show-previews', delay, 'sensitive', Gio.SettingsBindFlags.GET);
        previews.add(delay);
        page.add(previews);

        const status = new Adw.PreferencesGroup({title: 'Program'});
        const found = ['ai-launcher'].some(hasProgram);
        status.add(new Adw.ActionRow({
            title: found ? 'Launcher program installed' : 'Launcher program not found',
            subtitle: found
                ? 'ai-launcher'
                : 'Install ai-launcher into ~/.local/bin (see install.sh)',
            css_classes: found ? [] : ['error'],
        }));
        page.add(status);
        return page;
    }

    // ---- Appearance -------------------------------------------------------

    _appearancePage(settings) {
        const page = new Adw.PreferencesPage({
            title: 'Appearance',
            icon_name: 'applications-graphics-symbolic',
        });

        const glass = new Adw.PreferencesGroup({
            title: 'Glass',
            description: 'Drawn by GNOME Shell behind the panel and the previews, so what is behind stays out of the way. Shared with tab search, so both pop-ups look the same. Changes show the next time a pop-up opens.',
        });
        const resetAppearance = new Gtk.Button({
            label: 'Reset defaults',
            valign: Gtk.Align.CENTER,
            css_classes: ['flat'],
        });
        resetAppearance.connect('clicked', () => {
            for (const k of [
                'glass-blur', 'glass-blur-radius', 'glass-edges', 'glass-edge-strength',
                'glass-vibrancy', 'panel-opacity', 'screen-dim', 'show-search', 'show-number-hints',
            ])
                settings.reset(k);
        });
        glass.set_header_suffix(resetAppearance);
        const blur = new Adw.SwitchRow({
            title: 'Blur the background',
            subtitle: 'Frosted glass: what is behind the launcher is softened',
        });
        settings.bind('glass-blur', blur, 'active', Gio.SettingsBindFlags.DEFAULT);
        glass.add(blur);
        const radius = this._sliderRow(settings, 'glass-blur-radius', {
            title: 'Blur strength', lower: 4, upper: 100, step: 2, integer: true,
            format: v => `${Math.round(v)} px`, marks: [[36, 'Default']],
        });
        settings.bind('glass-blur', radius, 'sensitive', Gio.SettingsBindFlags.GET);
        glass.add(radius);
        const edges = new Adw.SwitchRow({
            title: 'Liquid glass edges',
            subtitle: 'The rim bends what is behind it and catches the light',
        });
        settings.bind('glass-edges', edges, 'active', Gio.SettingsBindFlags.DEFAULT);
        glass.add(edges);
        const edge = this._sliderRow(settings, 'glass-edge-strength', {
            title: 'Edge strength', lower: 0.1, upper: 1, step: 0.05,
            format: v => `${Math.round(v * 100)} %`, marks: [[0.6, 'Default']],
        });
        settings.bind('glass-edges', edge, 'sensitive', Gio.SettingsBindFlags.GET);
        glass.add(edge);
        glass.add(this._sliderRow(settings, 'glass-vibrancy', {
            title: 'Colour vibrancy', subtitle: 'Saturation of what shows through',
            lower: 1, upper: 2, step: 0.05,
            format: v => `${Math.round(v * 100)} %`, marks: [[1.4, 'Default']],
        }));
        page.add(glass);

        const see = new Adw.PreferencesGroup({
            title: 'Transparency',
            description: 'Tint is shared with tab search; both update right away.',
        });
        see.add(this._sliderRow(settings, 'panel-opacity', {
            title: 'Tint', subtitle: 'How dark the panel and previews are; lower is more see-through',
            lower: 0.3, upper: 1, step: 0.02,
            format: v => `${Math.round(v * 100)} %`, marks: [[0.74, 'Default']],
        }));
        see.add(this._sliderRow(settings, 'screen-dim', {
            title: 'Dim the screen behind', subtitle: 'Darkens everything around the launcher (launcher only)',
            lower: 0, upper: 0.6, step: 0.02,
            format: v => (v < 0.005 ? 'Off' : `${Math.round(v * 100)} %`),
        }));
        page.add(see);

        const layout = new Adw.PreferencesGroup({title: 'Layout'});
        const searchBar = new Adw.SwitchRow({
            title: 'Search bar',
            subtitle: 'Type to find apps, windows, Chrome tabs and Claude Code projects',
        });
        settings.bind('show-search', searchBar, 'active', Gio.SettingsBindFlags.DEFAULT);
        layout.add(searchBar);
        const hints = new Adw.SwitchRow({title: 'Show number keys under the apps'});
        settings.bind('show-number-hints', hints, 'active', Gio.SettingsBindFlags.DEFAULT);
        layout.add(hints);
        page.add(layout);
        return page;
    }

    // ---- Tab Search -------------------------------------------------------

    _tabSearchPage(window, settings) {
        const page = new Adw.PreferencesPage({
            title: 'Tab Search',
            icon_name: 'system-search-symbolic',
        });

        // 1. Status
        const statusGroup = new Adw.PreferencesGroup({title: 'Status'});
        const refreshBtn = new Gtk.Button({
            child: new Adw.ButtonContent({icon_name: 'view-refresh-symbolic', label: 'Refresh'}),
            valign: Gtk.Align.CENTER,
            css_classes: ['flat'],
        });
        statusGroup.set_header_suffix(refreshBtn);
        const statusRow = new Adw.ActionRow({
            title: 'Checking tab-searchd…',
            subtitle: '',
        });
        statusGroup.add(statusRow);
        page.add(statusGroup);

        // 2. Behaviour
        const behaviourGroup = new Adw.PreferencesGroup({title: 'Behaviour'});
        behaviourGroup.add(this._shortcutRow(window, settings, 'tabs-shortcut',
            'Keyboard shortcut', 'Opens and closes Tab Search'));

        const enterModes = [
            {nick: 'open', label: 'Open top match (Ctrl+Enter gathers)'},
            {nick: 'gather', label: 'Gather all matches into one Chrome window'},
            {nick: 'ask', label: 'Ask before gathering'},
        ];
        const enterCombo = new Adw.ComboRow({
            title: 'Enter with multiple matches',
            subtitle: 'What happens when you search and 2+ tabs match',
            model: Gtk.StringList.new(enterModes.map(m => m.label)),
        });
        const syncEnter = () => {
            const cur = settings.get_string('tabs-enter-action');
            const idx = enterModes.findIndex(m => m.nick === cur);
            enterCombo.set_selected(Math.max(0, idx));
        };
        syncEnter();
        enterCombo.connect('notify::selected', () => {
            const m = enterModes[enterCombo.selected];
            if (m && m.nick !== settings.get_string('tabs-enter-action'))
                settings.set_string('tabs-enter-action', m.nick);
        });
        connectWhile(settings, enterCombo, {'changed::tabs-enter-action': syncEnter});
        behaviourGroup.add(enterCombo);

        let syncingDaemon = false;
        const pauseRow = new Adw.SwitchRow({
            title: 'Pause indexing',
            subtitle: 'Stops reading new pages and screenshots until resumed',
        });
        const coversRow = new Adw.SwitchRow({
            title: 'YouTube cover thumbnails',
            subtitle: 'Fetches cover images from i.ytimg.com for unvisited YouTube tabs (video ID only, no cookies or referrer). Turn off for zero network access everywhere.',
        });
        behaviourGroup.add(pauseRow);
        behaviourGroup.add(coversRow);
        page.add(behaviourGroup);

        // 3. Display
        const displayGroup = new Adw.PreferencesGroup({title: 'Display'});
        const colOptions = [
            {val: 0, label: 'Auto (fit monitor)'},
            {val: 3, label: '3 columns'},
            {val: 4, label: '4 columns'},
            {val: 5, label: '5 columns'},
            {val: 6, label: '6 columns'},
        ];
        const colCombo = new Adw.ComboRow({
            title: 'Grid columns',
            subtitle: 'Cards per row in the Tab Search window',
            model: Gtk.StringList.new(colOptions.map(c => c.label)),
        });
        const syncCols = () => {
            const cur = settings.get_int('tabs-columns');
            const idx = colOptions.findIndex(c => c.val === cur);
            colCombo.set_selected(Math.max(0, idx));
        };
        syncCols();
        colCombo.connect('notify::selected', () => {
            const c = colOptions[colCombo.selected];
            if (c && c.val !== settings.get_int('tabs-columns'))
                settings.set_int('tabs-columns', c.val);
        });
        connectWhile(settings, colCombo, {'changed::tabs-columns': syncCols});
        displayGroup.add(colCombo);

        const highlightRow = new Adw.SwitchRow({
            title: 'Highlight playing tab',
            subtitle: 'Draws an emerald frame around any tab currently playing audio',
        });
        settings.bind('tabs-highlight-playing', highlightRow, 'active', Gio.SettingsBindFlags.DEFAULT);
        displayGroup.add(highlightRow);

        const ytStatsRow = new Adw.SwitchRow({
            title: 'Show YouTube views and likes',
            subtitle: 'Displays view and like counts below YouTube video titles',
        });
        settings.bind('tabs-show-yt-stats', ytStatsRow, 'active', Gio.SettingsBindFlags.DEFAULT);
        displayGroup.add(ytStatsRow);
        page.add(displayGroup);

        // 4. Denylist
        const denyGroup = new Adw.PreferencesGroup({
            title: 'Never index these sites',
            description: 'Domains here (and their subdomains) are never read or screenshotted.',
        });
        const addEntry = new Adw.EntryRow({title: 'Add domain to block (e.g. example.com)'});
        const addBtn = new Gtk.Button({
            label: 'Add',
            valign: Gtk.Align.CENTER,
            css_classes: ['flat'],
        });
        addEntry.add_suffix(addBtn);
        denyGroup.add(addEntry);

        const filterEntry = new Gtk.SearchEntry({
            placeholder_text: 'Filter blocked domains',
            margin_top: 8,
            margin_bottom: 6,
        });
        denyGroup.add(filterEntry);

        const denyList = new Gtk.ListBox({
            selection_mode: Gtk.SelectionMode.NONE,
            css_classes: ['boxed-list'],
        });
        denyGroup.add(denyList);
        page.add(denyGroup);

        // 4. Data & Privacy
        const dataGroup = new Adw.PreferencesGroup({title: 'Data & Privacy'});
        const wipeRow = new Adw.ActionRow({
            title: 'Wipe all saved tab data',
            subtitle: 'Clears the search index, encrypted snapshot file, and keyring encryption key',
        });
        const wipeBtn = new Gtk.Button({
            label: 'Wipe All Data…',
            valign: Gtk.Align.CENTER,
            css_classes: ['destructive-action'],
        });
        wipeRow.add_suffix(wipeBtn);
        dataGroup.add(wipeRow);
        page.add(dataGroup);

        let allDenied = [];
        const renderDenyList = () => {
            let child;
            while ((child = denyList.get_first_child()))
                denyList.remove(child);
            const q = filterEntry.text.trim().toLowerCase();
            const shown = q ? allDenied.filter(h => h.includes(q)) : allDenied;
            if (!shown.length) {
                denyList.append(new Adw.ActionRow({
                    title: allDenied.length ? 'No blocked domain matches your filter' : 'No domains in denylist',
                }));
                return;
            }
            for (const host of shown) {
                const row = new Adw.ActionRow({title: GLib.markup_escape_text(host, -1)});
                const del = new Gtk.Button({
                    icon_name: 'user-trash-symbolic',
                    tooltip_text: `Allow ${host} again`,
                    valign: Gtk.Align.CENTER,
                    css_classes: ['flat', 'circular'],
                });
                del.connect('clicked', async () => {
                    del.set_sensitive(false);
                    try {
                        await tabSearchCall({type: 'allow_site', host});
                    } catch {
                        // ignore and refresh
                    }
                    await refresh();
                });
                row.add_suffix(del);
                denyList.append(row);
            }
        };
        filterEntry.connect('search-changed', renderDenyList);

        const refresh = async () => {
            try {
                const [stReply, polReply] = await Promise.all([
                    tabSearchCall({type: 'status'}),
                    tabSearchCall({type: 'get_policy'}),
                ]);
                if (stReply.type === 'status') {
                    const s = stReply.status;
                    const chrome = s.browser_connected ? 'Chrome connected' : 'Chrome not connected';
                    const persistence = s.keyring_locked
                        ? 'Keyring locked (RAM-only: tabs forgotten on restart)'
                        : 'Encrypted snapshot saved to disk';
                    statusRow.set_title(`${s.open_tabs} open tabs · ${s.indexed_pages} pages indexed · ${s.thumbnails} screenshots`);
                    statusRow.set_subtitle(`${chrome} · ${persistence}`);
                    statusRow.set_css_classes(s.keyring_locked ? ['warning'] : []);
                }
                if (polReply.type === 'policy') {
                    syncingDaemon = true;
                    pauseRow.set_active(Boolean(polReply.paused));
                    coversRow.set_active(polReply.youtube_covers !== false);
                    syncingDaemon = false;
                    pauseRow.set_sensitive(true);
                    coversRow.set_sensitive(true);
                    addEntry.set_sensitive(true);
                    addBtn.set_sensitive(true);
                    wipeBtn.set_sensitive(true);
                    allDenied = [...polReply.deny].sort();
                    renderDenyList();
                }
            } catch {
                statusRow.set_title('tab-searchd is not running');
                statusRow.set_subtitle('Start with: systemctl --user start tab-searchd');
                statusRow.set_css_classes(['error']);
                pauseRow.set_sensitive(false);
                coversRow.set_sensitive(false);
                addEntry.set_sensitive(false);
                addBtn.set_sensitive(false);
                wipeBtn.set_sensitive(false);
                allDenied = [];
                renderDenyList();
            }
        };

        pauseRow.connect('notify::active', async () => {
            if (syncingDaemon)
                return;
            try {
                await tabSearchCall({type: 'set_paused', paused: pauseRow.active});
            } catch {
                // refresh restores truth
            }
            await refresh();
        });
        coversRow.connect('notify::active', async () => {
            if (syncingDaemon)
                return;
            try {
                await tabSearchCall({type: 'set_youtube_covers', enabled: coversRow.active});
            } catch {
                // refresh restores truth
            }
            await refresh();
        });

        const addHost = async () => {
            const host = addEntry.get_text().trim();
            if (!host)
                return;
            addBtn.set_sensitive(false);
            try {
                const res = await tabSearchCall({type: 'forget_site', host});
                if (res.type === 'ok')
                    addEntry.set_text('');
            } catch {
                // ignore
            }
            await refresh();
        };
        addBtn.connect('clicked', addHost);
        addEntry.connect('apply', addHost);

        wipeBtn.connect('clicked', () => {
            const dialog = new Adw.AlertDialog({
                heading: 'Wipe all saved tab data?',
                body: 'This immediately clears the search index, deletes the encrypted snapshot file, and removes the encryption key from GNOME Keyring.',
            });
            dialog.add_response('cancel', 'Cancel');
            dialog.add_response('wipe', 'Wipe All Data');
            dialog.set_response_appearance('wipe', Adw.ResponseAppearance.DESTRUCTIVE);
            dialog.set_default_response('cancel');
            dialog.set_close_response('cancel');
            dialog.connect('response', async (_d, resp) => {
                if (resp === 'wipe') {
                    try {
                        await tabSearchCall({type: 'wipe'});
                    } catch {
                        // ignore
                    }
                    await refresh();
                }
            });
            dialog.present(window);
        });

        refreshBtn.connect('clicked', refresh);
        refresh();
        return page;
    }

    /** A row with a slider bound to a number setting. */
    _sliderRow(settings, key, {title, subtitle, lower, upper, step, integer = false, format, marks = []}) {
        const row = new Adw.ActionRow({title, subtitle: subtitle ?? ''});
        const adjustment = new Gtk.Adjustment({lower, upper, step_increment: step, page_increment: step * 5});
        const scale = new Gtk.Scale({
            adjustment,
            draw_value: false,
            hexpand: true,
            width_request: 220,
            valign: Gtk.Align.CENTER,
        });
        for (const [value] of marks)
            scale.add_mark(value, Gtk.PositionType.BOTTOM, null);
        const value = new Gtk.Label({width_chars: 6, xalign: 1, css_classes: ['dim-label', 'numeric']});
        const read = () => (integer ? settings.get_int(key) : settings.get_double(key));
        let syncing = false;
        const sync = () => {
            syncing = true;
            if (Math.abs(adjustment.value - read()) > 1e-6)
                adjustment.value = read();
            syncing = false;
            value.label = format(read());
        };
        adjustment.connect('value-changed', () => {
            if (syncing)
                return; // showing the stored value, not a change
            const v = integer ? Math.round(adjustment.value)
                : Math.round(adjustment.value / step) * step;
            if (Math.abs(v - read()) < 1e-6)
                return;
            if (integer)
                settings.set_int(key, v);
            else
                settings.set_double(key, Math.min(upper, Math.max(lower, v)));
        });
        connectWhile(settings, row, {[`changed::${key}`]: sync});
        sync();
        row.add_suffix(scale);
        row.add_suffix(value);
        return row;
    }

    _shortcutRow(window, settings, key = 'toggle-shortcut',
        title = 'Keyboard shortcut', subtitle = 'Opens and closes the launcher') {
        const row = new Adw.ActionRow({
            title,
            subtitle,
            activatable: true,
        });
        const label = new Gtk.ShortcutLabel({
            disabled_text: 'Disabled',
            valign: Gtk.Align.CENTER,
        });
        const sync = () => label.set_accelerator(settings.get_strv(key)[0] ?? '');
        sync();
        connectWhile(settings, label, {[`changed::${key}`]: sync});
        const clear = new Gtk.Button({
            icon_name: 'edit-clear-symbolic',
            tooltip_text: 'Disable the shortcut',
            valign: Gtk.Align.CENTER,
            css_classes: ['flat', 'circular'],
        });
        clear.connect('clicked', () => settings.set_strv(key, []));
        row.add_suffix(label);
        row.add_suffix(clear);
        row.connect('activated', () => this._captureShortcut(window, settings, key));
        return row;
    }

    _captureShortcut(window, settings, key) {
        const dialog = new Adw.Dialog({title: 'Set Shortcut', content_width: 400});
        const view = new Adw.ToolbarView();
        view.add_top_bar(new Adw.HeaderBar());
        const status = new Adw.StatusPage({
            icon_name: 'preferences-desktop-keyboard-shortcuts-symbolic',
            title: 'Press the new shortcut',
            description: 'Esc cancels, Backspace disables the shortcut',
        });
        view.set_content(status);
        dialog.set_child(view);

        const keys = new Gtk.EventControllerKey();
        // Before the dialog's own buttons can take Return or Space.
        keys.set_propagation_phase(Gtk.PropagationPhase.CAPTURE);
        keys.connect('key-pressed', (_c, keyval, keycode, state) => {
            let mods = state & Gtk.accelerator_get_default_mod_mask();
            mods &= ~Gdk.ModifierType.LOCK_MASK;
            if (!mods && keyval === Gdk.KEY_Escape) {
                dialog.close();
                return Gdk.EVENT_STOP;
            }
            if (!mods && keyval === Gdk.KEY_BackSpace) {
                settings.set_strv(key, []);
                dialog.close();
                return Gdk.EVENT_STOP;
            }
            const modifierOnly = [
                Gdk.KEY_Shift_L, Gdk.KEY_Shift_R, Gdk.KEY_Control_L, Gdk.KEY_Control_R,
                Gdk.KEY_Alt_L, Gdk.KEY_Alt_R, Gdk.KEY_Super_L, Gdk.KEY_Super_R,
                Gdk.KEY_Meta_L, Gdk.KEY_Meta_R, Gdk.KEY_ISO_Level3_Shift,
            ].includes(keyval);
            if (modifierOnly || !Gtk.accelerator_valid(keyval, mods))
                return Gdk.EVENT_STOP;
            // Without a modifier only F-keys and special keys (XF86…) are
            // allowed; a plain letter, Tab or arrow would be taken from
            // every app.
            const fKey = keyval >= Gdk.KEY_F1 && keyval <= Gdk.KEY_F35;
            const special = (keyval & 0xffff0000) === 0x10080000;
            if (!mods && !fKey && !special) {
                status.set_description('Use at least one modifier (Super, Ctrl, Alt)');
                return Gdk.EVENT_STOP;
            }
            settings.set_strv(key,
                [Gtk.accelerator_name_with_keycode(null, keyval, keycode, mods)]);
            dialog.close();
            return Gdk.EVENT_STOP;
        });
        dialog.add_controller(keys);
        dialog.present(window);
    }
}
