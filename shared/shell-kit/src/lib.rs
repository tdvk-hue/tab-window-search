//! shell-kit: the shared core of this PC's pop-up windows: the AI Launcher
//! (Copilot key) and tab search (Super+Shift+A). Separate apps, one feel.
//! Anything that makes one of them better and applies to the other belongs
//! here, so both get it. Rules: ../README.md.
//!
//! - [`resident`]: the always-loaded GtkApplication pattern (instant open,
//!   hide instead of close, `--background` at login, no error bell).
//! - [`shell::Shell`]: the AI Launcher's GNOME extension over D-Bus: frosted
//!   glass behind panes (`SetGlass`), listing and raising windows.
//! - [`shell::Glass`]: keeps the glass under a set of widgets while shown.
//! - [`shell::raise_window`]: polls the window list and raises a match
//!   (e.g. Chrome after switching tabs; Wayland won't let apps raise
//!   themselves).
//! - [`style`]: the shared look (glass panel, search entry, cards, thumbs).
//! - [`appearance`]: the shared design settings (tint, screen dim; the
//!   extension applies the glass ones), live, so both always look the same.
//! - [`geometry`]: card size shared with window previews and tab screenshots.

pub use gtk;

pub mod geometry {
    /// A preview card's picture, in logical pixels. Window previews (AI
    /// Launcher) and tab screenshots (tab search; captured at 2× for HiDPI)
    /// use the same size. Must equal tab_search_proto::CARD_W/CARD_H.
    pub const CARD_W: i32 = 224;
    pub const CARD_H: i32 = 140;
    /// Exact 16:9 card height for YouTube tabs. Must equal tab_search_proto::YT_CARD_H.
    pub const YT_CARD_H: i32 = 126;
    pub const PANEL_RADIUS: f64 = 28.0;
    /// A preview card's picture corners (BASE_CSS `.thumb`).
    pub const THUMB_RADIUS: f64 = 12.0;

    use gtk::prelude::*;

    /// The size of the (first) monitor, for full-screen transparent windows.
    pub fn monitor_size(widget: &impl IsA<gtk::Widget>) -> (i32, i32) {
        WidgetExt::display(widget)
            .monitors()
            .item(0)
            .and_then(|m| m.downcast::<gtk::gdk::Monitor>().ok())
            .map(|m| (m.geometry().width(), m.geometry().height()))
            .unwrap_or((1600, 1000))
    }

    /// Size of the monitor currently holding `widget`, falling back to `monitor_size`.
    pub fn active_monitor_size(widget: &impl IsA<gtk::Widget>) -> (i32, i32) {
        let display = WidgetExt::display(widget);
        if let Some(surface) = widget.native().and_then(|n| n.surface()) {
            if let Some(m) = display.monitor_at_surface(&surface) {
                let g = m.geometry();
                return (g.width(), g.height());
            }
        }
        monitor_size(widget)
    }
}

pub mod style {
    /// The shared look. Each app adds its own CSS after this one.
    /// Window: add class "shell-popup". Panes: "panel" (+ "glass" is added
    /// automatically while the shell's blur is behind it).
    pub const BASE_CSS: &str = r#"
/* :not(.panel): a pane may sit directly in the window and keep its tint. */
window.shell-popup, window.shell-popup > *:not(.panel) { background: transparent; }
.panel {
  background-color: rgba(22, 22, 27, 0.90);
  background-image: linear-gradient(to bottom,
      rgba(255, 255, 255, 0.06), rgba(255, 255, 255, 0) 40%);
  border: 1px solid rgba(255, 255, 255, 0.09);
  border-radius: 28px;
  box-shadow: 0 24px 64px rgba(0, 0, 0, 0.45), 0 2px 8px rgba(0, 0, 0, 0.30);
  transition: background-color 120ms ease-out;
}
/* With the shell's blur behind it the tint can be lighter. */
.panel.glass { background-color: rgba(22, 22, 27, 0.74); }
/* Hyprland: GTK asks the compositor for blur only under a backdrop-filter,
   so every pane that has glass asks here. On GNOME the shell extension draws
   the glass itself and this is not used. */
.glass { backdrop-filter: blur(20px); }
/* Search field: same as the AI Launcher's search bar (40 px, 18 px
   radius, 14 px text, soft white focus border, no blue ring). */
entry.shell-search, searchentry.shell-search {
  min-height: 40px; padding: 0 14px;
  border-radius: 18px;
  border: 1px solid rgba(255, 255, 255, 0.10);
  background-color: rgba(255, 255, 255, 0.06);
  box-shadow: none; outline: none;
  color: rgba(255, 255, 255, 0.94); font-size: 14px;
}
entry.shell-search:focus-within, searchentry.shell-search:focus-within {
  border-color: rgba(255, 255, 255, 0.22); box-shadow: none; outline: none;
}
flowboxchild {
  padding: 0; border-radius: 16px; outline: none;
  transition: background-color 120ms ease-out;
}
flowboxchild:hover { background-color: rgba(255, 255, 255, 0.06); }
flowboxchild:focus-visible, flowboxchild:selected {
  background-color: rgba(255, 255, 255, 0.10);
  box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.10);
}
.thumb {
  border-radius: 12px;
  background-color: rgba(255, 255, 255, 0.05);
  box-shadow: 0 6px 18px rgba(0, 0, 0, 0.40), inset 0 0 0 1px rgba(255, 255, 255, 0.05);
}
.badge {
  margin: 6px; padding: 1px 6px; border-radius: 6px;
  background-color: rgba(10, 10, 12, 0.82);
  color: rgba(255, 255, 255, 0.95); font-size: 11px; font-weight: 600;
}
.card-title { color: rgba(255, 255, 255, 0.85); font-size: 12px; font-weight: 500; }
.card-meta { color: rgba(255, 255, 255, 0.48); font-size: 11.5px; }
.section-title { color: rgba(255, 255, 255, 0.90); font-size: 13px; font-weight: 600; }
.section-count { color: rgba(255, 255, 255, 0.40); font-size: 12px; }
.note { color: rgba(255, 255, 255, 0.55); font-size: 13px; }
scrollbar { background: transparent; }
"#;

    /// Loads BASE_CSS, then the app's own CSS on top.
    pub fn load(app_css: &str) {
        use gtk::prelude::*;
        let Some(display) = gtk::gdk::Display::default() else { return };
        for css in [BASE_CSS, app_css] {
            let p = gtk::CssProvider::new();
            p.load_from_string(css);
            gtk::style_context_add_provider_for_display(&display, &p, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
        let _ = display.is_composited();
    }
}

/// The design settings both pop-ups share: one settings stack, so they
/// always look the same. They live in the AI Launcher extension's schema
/// (its Settings → Appearance page), next to the glass keys the extension
/// already applies to both: blur, liquid edges, vibrancy. This module applies
/// the keys the apps draw themselves (tint and screen dim), and updates them
/// live when they change.
pub mod appearance {
    use gtk::prelude::*;
    use gtk::{gio, glib};
    use std::cell::RefCell;

    pub const SCHEMA_ID: &str = "org.gnome.shell.extensions.ai-launcher";
    pub const EXTENSION_UUID: &str = "tab-window-search@tdvk-hue";
    /// Schema defaults, used when the extension isn't installed.
    pub const DEFAULT_TINT: f64 = 0.74;
    pub const DEFAULT_DIM: f64 = 0.0;

    thread_local! {
        static SETTINGS: RefCell<Option<Option<gio::Settings>>> = const { RefCell::new(None) };
    }

    /// The shared settings (one object per process), or None without the
    /// extension. Its schema usually lives in the extension's own folder,
    /// not where GSettings looks by default.
    pub fn settings() -> Option<gio::Settings> {
        SETTINGS.with(|c| c.borrow_mut().get_or_insert_with(find).clone())
    }

    fn find() -> Option<gio::Settings> {
        let default = gio::SettingsSchemaSource::default();
        let new = |schema: &gio::SettingsSchema| Some(gio::Settings::new_full(schema, None::<&gio::SettingsBackend>, None));
        if let Some(schema) = default.as_ref().and_then(|d| d.lookup(SCHEMA_ID, true)) {
            return new(&schema);
        }
        let mut dirs = vec![glib::user_data_dir()];
        dirs.extend(glib::system_data_dirs());
        for dir in dirs {
            let dir = dir.join("gnome-shell/extensions").join(EXTENSION_UUID).join("schemas");
            if let Ok(src) = gio::SettingsSchemaSource::from_directory(&dir, default.as_ref(), false) {
                if let Some(schema) = src.lookup(SCHEMA_ID, false) {
                    return new(&schema);
                }
            }
        }
        eprintln!("shell-kit: settings schema {SCHEMA_ID} not found, using default look");
        None
    }

    /// Tint (0.3–1, how opaque the panes are) and screen dim (0–0.6).
    pub fn read() -> (f64, f64) {
        settings().map_or((DEFAULT_TINT, DEFAULT_DIM), |s| (s.double("panel-opacity"), s.double("screen-dim")))
    }

    /// The CSS for a tint and dim. `.panel` is always tinted; `panes` adds an
    /// app's own pane selectors (comma-separated), `backdrop` is the selector
    /// that dims the screen ("" for none).
    pub fn css(panes: &str, backdrop: &str, tint: f64, dim: f64) -> String {
        let a = tint.clamp(0.3, 1.0);
        let d = dim.clamp(0.0, 0.6);
        let extra = if panes.is_empty() { String::new() } else { format!(", {panes}") };
        let mut css = format!(".panel, .panel.glass{extra} {{ background-color: rgba(22, 22, 27, {a:.3}); }}\n");
        if !backdrop.is_empty() {
            css += &format!("{backdrop} {{ background-color: rgba(0, 0, 0, {d:.3}); }}\n");
        }
        css
    }

    /// Applies the shared tint and dim now and whenever they change. Call
    /// once at startup, after `style::load`.
    pub fn follow(panes: &'static str, backdrop: &'static str) {
        let Some(display) = gtk::gdk::Display::default() else { return };
        let provider = gtk::CssProvider::new();
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1);
        let apply = move |p: &gtk::CssProvider| {
            let (tint, dim) = read();
            p.load_from_string(&css(panes, backdrop, tint, dim));
        };
        apply(&provider);
        if let Some(s) = settings() {
            s.connect_changed(None, move |_, key| {
                if matches!(key, "panel-opacity" | "screen-dim") {
                    apply(&provider);
                }
            });
        }
    }

    /// What pressing Enter in Tab Search does when 2+ tabs match.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum TabsEnterAction {
        Open,
        Gather,
        Ask,
    }

    pub fn tabs_enter_action() -> TabsEnterAction {
        let Some(s) = settings() else { return TabsEnterAction::Open };
        let has_key = s.settings_schema().is_some_and(|sc| sc.has_key("tabs-enter-action"));
        if !has_key {
            return TabsEnterAction::Open;
        }
        match s.string("tabs-enter-action").as_str() {
            "gather" => TabsEnterAction::Gather,
            "ask" => TabsEnterAction::Ask,
            _ => TabsEnterAction::Open,
        }
    }

    /// 0 = automatic for monitor width (3..=5); 3..=6 = fixed column count.
    pub fn tabs_columns() -> u32 {
        let Some(s) = settings() else { return 0 };
        if !s.settings_schema().is_some_and(|sc| sc.has_key("tabs-columns")) {
            return 0;
        }
        s.int("tabs-columns").clamp(0, 6) as u32
    }

    pub fn tabs_highlight_playing() -> bool {
        let Some(s) = settings() else { return true };
        if !s.settings_schema().is_some_and(|sc| sc.has_key("tabs-highlight-playing")) {
            return true;
        }
        s.boolean("tabs-highlight-playing")
    }

    pub fn tabs_show_yt_stats() -> bool {
        let Some(s) = settings() else { return true };
        if !s.settings_schema().is_some_and(|sc| sc.has_key("tabs-show-yt-stats")) {
            return true;
        }
        s.boolean("tabs-show-yt-stats")
    }

    pub fn open_preferences() {
        let _ = std::process::Command::new("gnome-extensions").args(["prefs", EXTENSION_UUID]).spawn();
    }

    /// Runs `cb` when the given key changes in the shared settings schema.
    pub fn on_setting_changed(key: &'static str, cb: impl Fn() + 'static) {
        if let Some(s) = settings() {
            s.connect_changed(Some(key), move |_, _| cb());
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn css_clamps_and_lists_panes() {
            let c = super::css(".strip, .results", ".backdrop", 0.82, 0.9);
            assert!(c.contains(".panel, .panel.glass, .strip, .results { background-color: rgba(22, 22, 27, 0.820); }"));
            assert!(c.contains(".backdrop { background-color: rgba(0, 0, 0, 0.600); }"));
            assert!(!super::css("", "", 0.1, 0.0).contains("rgba(0, 0, 0"));
            assert!(super::css("", "", 0.1, 0.0).contains("0.300"));
        }
    }
}

pub mod resident {
    use gtk::prelude::*;
    use gtk::{gio, glib};

    /// Runs an always-loaded app: `startup` builds the (hidden) window once,
    /// `toggle` runs when the app is activated (shortcut, D-Bus Activate,
    /// or running the binary again). `--background` only makes sure it runs.
    /// Also: no GNOME error bell (arrow keys at a grid's edge).
    ///
    /// Running the binary while the app already runs only asks the running
    /// copy to toggle, over D-Bus and before GTK loads: a few ms instead of
    /// ~80 for a full GtkApplication remote call.
    pub fn run(app_id: &str, startup: impl Fn(&gtk::Application) + 'static, toggle: impl Fn() + 'static) -> glib::ExitCode {
        let background = std::env::args().skip(1).any(|a| a == "--background");
        if !background && activate_running(app_id) {
            return glib::ExitCode::SUCCESS;
        }
        let app = gtk::Application::builder().application_id(app_id).flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE).build();
        app.connect_startup(move |app| {
            if let Some(s) = gtk::Settings::default() {
                s.set_gtk_error_bell(false);
                // Plain GTK follows the light default theme unless asked;
                // the pop-ups are dark (built-in widgets: entries, scrollbars).
                s.set_gtk_interface_color_scheme(gtk::InterfaceColorScheme::Dark);
            }
            startup(app);
            std::mem::forget(app.hold());
        });
        app.connect_activate(move |_| toggle());
        app.connect_command_line(|app, cmdline| {
            if !cmdline.arguments().iter().skip(1).any(|a| a == "--background") {
                app.activate();
            }
            glib::ExitCode::SUCCESS
        });
        app.run()
    }

    /// Asks a running copy to toggle (org.freedesktop.Application.Activate).
    /// False only when none runs: any other error (a timeout) means it runs
    /// and is busy, and starting a second copy would toggle twice.
    pub fn activate_running(app_id: &str) -> bool {
        let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
            return false;
        };
        let path = format!("/{}", app_id.replace('.', "/"));
        let args = glib::Variant::tuple_from_iter([glib::VariantDict::new(None).end()]);
        match bus.call_sync(
            Some(app_id),
            &path,
            "org.freedesktop.Application",
            "Activate",
            Some(&args),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            1000,
            gio::Cancellable::NONE,
        ) {
            Ok(_) => true,
            Err(e) => !(e.matches(gio::DBusError::ServiceUnknown) || e.matches(gio::DBusError::NameHasNoOwner)),
        }
    }
}

pub mod shell {
    //! Client for the AI Launcher's GNOME extension (bus
    //! `local.AiLauncher.Windows`). It answers the owners of
    //! `local.ai.launcher` and `local.tab.search` (more apps: add their id in
    //! the extension). Until GNOME has loaded the extension (next login after
    //! a change) calls fail with AccessDenied, so everything here degrades
    //! gracefully.

    use gtk::prelude::*;
    use gtk::{gio, glib};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::Duration;

    const BUS: &str = "local.AiLauncher.Windows";
    const PATH: &str = "/local/AiLauncher/Windows";

    /// (x, y, width, height, corner radius, opacity) in surface coordinates.
    pub type Pane = (f64, f64, f64, f64, f64, f64);

    /// (x, y, width, height) in the caller's surface coordinates.
    pub type Rect = (f64, f64, f64, f64);

    /// A live preview: (shell window id, card rect, visible part of it,
    /// crop_top, corner radius). crop_top is in the target window's pixels,
    /// cut off its top (e.g. Chrome's toolbar). The clone sits above our
    /// surface, so GTK can't clip it: the visible part keeps it inside the
    /// scrolled area. Holes: (x, y, w, h, corner radius) where the card shows
    /// through to our own drawing (a badge, chip or button on the picture).
    pub type LiveItem = (u64, Rect, Rect, f64, f64, Vec<Hole>);
    pub type Hole = (f64, f64, f64, f64, f64);

    #[cfg(test)]
    #[test]
    fn live_signature() {
        let items: Vec<LiveItem> = vec![(1, (0.0, 0.0, 1.0, 1.0), (0.0, 0.0, 1.0, 1.0), 0.0, 12.0, vec![])];
        assert_eq!((items,).to_variant().type_().as_str(), "(a(t(dddd)(dddd)dda(ddddd)))");
    }

    /// A window as the shell lists it.
    #[derive(Clone, Debug)]
    pub struct Win {
        pub id: u64,
        pub app_id: String,
        pub wm_class: String,
        pub title: String,
        pub minimized: bool,
    }

    #[derive(Clone)]
    pub struct Shell {
        bus: Option<gio::DBusConnection>,
    }

    impl Shell {
        pub fn new(app: &gtk::Application) -> Shell {
            Shell { bus: app.dbus_connection() }
        }

        fn call(&self, method: &str, args: Option<&glib::Variant>, done: impl FnOnce(Result<glib::Variant, glib::Error>) + 'static) {
            let Some(bus) = &self.bus else {
                done(Err(glib::Error::new(gio::IOErrorEnum::NotConnected, "no session bus")));
                return;
            };
            bus.call(Some(BUS), PATH, BUS, method, args, None, gio::DBusCallFlags::NO_AUTO_START, 1000, gio::Cancellable::NONE, done);
        }

        pub fn set_glass(&self, panes: &[Pane], done: impl FnOnce(bool) + 'static) {
            self.call("SetGlass", Some(&(panes.to_vec(),).to_variant()), move |r| done(r.is_ok()));
        }

        /// Shows these windows live (a shell-side clone: nothing is captured
        /// or sent to us) at these places over our window; empty clears.
        pub fn set_live(&self, items: &[LiveItem]) {
            self.call("SetLive", Some(&(items.to_vec(),).to_variant()), |_| {});
        }

        /// Normal windows, most recently used first.
        pub fn list(&self, done: impl FnOnce(Vec<Win>) + 'static) {
            self.call("List", None, move |r| {
                let wins = r
                    .ok()
                    .and_then(|v| v.get::<(Vec<(u64, String, String, String, bool)>,)>())
                    .map(|(w,)| {
                        w.into_iter()
                            .map(|(id, app_id, wm_class, title, minimized)| Win { id, app_id, wm_class, title, minimized })
                            .collect()
                    })
                    .unwrap_or_default();
                done(wins)
            });
        }

        pub fn activate(&self, id: u64) {
            self.call("Activate", Some(&(id,).to_variant()), |_| {});
        }
    }

    /// Polls the window list (`tries` × `every`) and raises the first window
    /// `pick` chooses. `pick` gets the list and whether this is the last try
    /// (allow looser matches only then).
    pub fn raise_window(shell: &Shell, tries: u32, every: Duration, pick: impl Fn(&[Win], bool) -> Option<u64> + 'static) {
        fn attempt(shell: Shell, n: u32, tries: u32, every: Duration, pick: Rc<dyn Fn(&[Win], bool) -> Option<u64>>) {
            let s = shell.clone();
            shell.list(move |wins| {
                let last = n + 1 >= tries;
                if let Some(id) = pick(&wins, last) {
                    s.activate(id);
                } else if !last {
                    glib::timeout_add_local_once(every, move || attempt(s, n + 1, tries, every, pick));
                }
            });
        }
        attempt(shell.clone(), 0, tries, every, Rc::new(pick));
    }

    /// Keeps the shell's frosted glass under some widgets while the window
    /// is shown: after each painted frame it checks where they are and
    /// sends only changes (nothing runs while nothing is drawn: no tick
    /// callback, which would keep GTK drawing 60 times a second). A pane
    /// that is hidden or fully transparent gets no glass. Adds CSS class
    /// "glass" to the panes while the blur is really there.
    pub struct Glass {
        shell: Shell,
        window: gtk::Window,
        panes: Vec<(gtk::Widget, f64)>,
        sent: Rc<RefCell<Vec<Pane>>>,
        painted: RefCell<Option<(gtk::gdk::FrameClock, glib::SignalHandlerId)>>,
        realized: RefCell<Option<glib::SignalHandlerId>>,
    }

    impl Glass {
        /// `panes`: (widget, corner radius).
        pub fn new(shell: Shell, window: &impl IsA<gtk::Window>, panes: Vec<(gtk::Widget, f64)>) -> Rc<Glass> {
            Rc::new(Glass {
                shell,
                window: window.clone().upcast(),
                panes,
                sent: Rc::default(),
                painted: RefCell::default(),
                realized: RefCell::default(),
            })
        }

        fn rects(&self) -> Vec<Pane> {
            let (ox, oy) = self.window.surface_transform();
            self.panes
                .iter()
                .filter(|(w, _)| w.is_visible() && w.opacity() > 0.01)
                .filter_map(|(w, r)| {
                    let b = w.compute_bounds(&self.window)?;
                    Some((b.x() as f64 + ox, b.y() as f64 + oy, b.width() as f64, b.height() as f64, *r, w.opacity()))
                })
                .collect()
        }

        fn send(self: &Rc<Self>, rects: Vec<Pane>) {
            let same = {
                let s = self.sent.borrow();
                s.len() == rects.len()
                    && s.iter().zip(&rects).all(|(a, b)| {
                        [a.0 - b.0, a.1 - b.1, a.2 - b.2, a.3 - b.3].iter().all(|d| d.abs() < 0.5) && (a.5 - b.5).abs() < 0.01
                    })
            };
            if same {
                return; // (also: nothing then and nothing now)
            }
            *self.sent.borrow_mut() = rects.clone();
            let me = self.clone();
            self.shell.set_glass(&rects, move |ok| {
                for (w, _) in &me.panes {
                    if ok { w.add_css_class("glass") } else { w.remove_css_class("glass") }
                }
            });
        }

        /// Call right before `present()`: re-sends the last geometry so the
        /// glass is there on the first frame, then follows changes.
        pub fn start(self: &Rc<Self>) {
            let last = self.sent.borrow().clone();
            if !last.is_empty() {
                self.sent.borrow_mut().clear();
                self.send(last);
            }
            if self.painted.borrow().is_some() {
                return;
            }
            match self.window.frame_clock() {
                Some(clock) => self.follow(clock),
                None if self.realized.borrow().is_none() => {
                    // Not realized yet: follow once it has a frame clock.
                    let me = self.clone();
                    let id = self.window.connect_realize(move |w| {
                        // Read the flag first: holding the borrow while
                        // follow() borrows mutably panics.
                        let idle = me.painted.borrow().is_none();
                        if let (Some(clock), true) = (w.frame_clock(), idle) {
                            me.follow(clock);
                        }
                    });
                    *self.realized.borrow_mut() = Some(id);
                }
                None => {}
            }
        }

        fn follow(self: &Rc<Self>, clock: gtk::gdk::FrameClock) {
            let weak = Rc::downgrade(self);
            let id = clock.connect_after_paint(move |_| {
                if let Some(me) = weak.upgrade() {
                    let r = me.rects();
                    me.send(r);
                }
            });
            *self.painted.borrow_mut() = Some((clock, id));
        }

        /// Call when hiding: removes the glass, remembers where it was.
        pub fn stop(&self) {
            if let Some((clock, id)) = self.painted.borrow_mut().take() {
                clock.disconnect(id);
            }
            if let Some(id) = self.realized.borrow_mut().take() {
                self.window.disconnect(id);
            }
            self.shell.set_glass(&[], |_| {});
        }
    }

    /// Live previews over some widgets (cards' pictures) while the window is
    /// shown, like GNOME's window previews: the shell draws a live clone of
    /// each target window there (nothing is captured; we never get pixels).
    /// Follows scrolling and layout after each painted frame and sends only
    /// changes, like Glass. Clipped to `clip` (the scrolled area).
    type LiveTarget = (glib::WeakRef<gtk::Widget>, u64, f64, Vec<(glib::WeakRef<gtk::Widget>, f64)>);

    pub struct Live {
        shell: Shell,
        window: gtk::Window,
        clip: RefCell<gtk::Widget>,
        radius: f64,
        targets: RefCell<Vec<LiveTarget>>,
        sent: RefCell<Vec<LiveItem>>,
        painted: RefCell<Option<(gtk::gdk::FrameClock, glib::SignalHandlerId)>>,
    }

    impl Live {
        /// `radius`: the widgets' corner radius.
        pub fn new(shell: Shell, window: &impl IsA<gtk::Window>, clip: &impl IsA<gtk::Widget>, radius: f64) -> Rc<Live> {
            Rc::new(Live {
                shell,
                window: window.clone().upcast(),
                clip: RefCell::new(clip.clone().upcast()),
                radius,
                targets: RefCell::default(),
                sent: RefCell::default(),
                painted: RefCell::default(),
            })
        }

        /// Replaces what is shown live: (widget, shell window id, crop_top).
        pub fn set(self: &Rc<Self>, targets: Vec<(gtk::Widget, u64, f64)>) {
            self.set_with_holes(targets.into_iter().map(|(w, id, c)| (w, id, c, Vec::new())).collect());
        }

        /// The scrolled area the previews are clipped to, when the view
        /// that holds them is rebuilt.
        pub fn set_clip(&self, clip: &impl IsA<gtk::Widget>) {
            *self.clip.borrow_mut() = clip.clone().upcast();
        }

        /// As `set`, plus widgets drawn over each picture (badge, status
        /// chip, close button) with their corner radius: the live card leaves
        /// a hole there while they are visible, so they stay on top.
        pub fn set_with_holes(self: &Rc<Self>, targets: Vec<(gtk::Widget, u64, f64, Vec<(gtk::Widget, f64)>)>) {
            *self.targets.borrow_mut() = targets
                .into_iter()
                .map(|(w, id, c, holes)| (w.downgrade(), id, c, holes.into_iter().map(|(h, r)| (h.downgrade(), r)).collect()))
                .collect();
            self.window.queue_draw();
        }

        fn items(&self) -> Vec<LiveItem> {
            let (ox, oy) = self.window.surface_transform();
            // Each card is clipped to the scrolled view it sits in, and to
            // `clip` while that is on screen (a view being rebuilt may leave
            // it pointing at an old copy).
            let outer = {
                let clip = self.clip.borrow();
                if clip.is_mapped() { clip.compute_bounds(&self.window) } else { None }
            };
            self.targets
                .borrow()
                .iter()
                .filter_map(|(w, id, crop, holes)| {
                    let w = w.upgrade()?;
                    if !w.is_mapped() {
                        return None;
                    }
                    let b = w.compute_bounds(&self.window)?;
                    let mut v = b;
                    if let Some(scroll) = w.ancestor(gtk::ScrolledWindow::static_type()) {
                        v = v.intersection(&scroll.compute_bounds(&self.window)?)?;
                    }
                    if let Some(outer) = &outer {
                        v = v.intersection(outer)?;
                    }
                    if v.width() < 1.0 || v.height() < 1.0 {
                        return None;
                    }
                    let r = |b: &gtk::graphene::Rect| (b.x() as f64 + ox, b.y() as f64 + oy, b.width() as f64, b.height() as f64);
                    let holes = holes
                        .iter()
                        .filter_map(|(h, radius)| {
                            let h = h.upgrade()?;
                            if !h.is_mapped() || h.opacity() < 0.01 {
                                return None;
                            }
                            let (x, y, w, hh) = r(&h.compute_bounds(&self.window)?);
                            Some((x, y, w, hh, *radius))
                        })
                        .collect();
                    Some((*id, r(&b), r(&v), *crop, self.radius, holes))
                })
                .collect()
        }

        fn send(&self, items: Vec<LiveItem>) {
            let same = {
                let s = self.sent.borrow();
                s.len() == items.len()
                    && s.iter().zip(&items).all(|(a, b)| {
                        let (r1, r2) = ((a.1, a.2), (b.1, b.2));
                        a.0 == b.0
                            && a.5.len() == b.5.len()
                            && a.5.iter().zip(&b.5).all(|(h1, h2)| {
                                [h1.0 - h2.0, h1.1 - h2.1, h1.2 - h2.2, h1.3 - h2.3, h1.4 - h2.4].iter().all(|d| d.abs() < 0.5)
                            })
                            && [r1.0 .0 - r2.0 .0, r1.0 .1 - r2.0 .1, r1.0 .2 - r2.0 .2, r1.0 .3 - r2.0 .3,
                                r1.1 .0 - r2.1 .0, r1.1 .1 - r2.1 .1, r1.1 .2 - r2.1 .2, r1.1 .3 - r2.1 .3, a.3 - b.3]
                                .iter()
                                .all(|d| d.abs() < 0.5)
                    })
            };
            if same {
                return;
            }
            self.shell.set_live(&items);
            *self.sent.borrow_mut() = items;
        }

        /// Call when showing the window.
        pub fn start(self: &Rc<Self>) {
            if self.painted.borrow().is_some() {
                return;
            }
            let Some(clock) = self.window.frame_clock() else { return };
            let weak = Rc::downgrade(self);
            let id = clock.connect_after_paint(move |_| {
                if let Some(me) = weak.upgrade() {
                    let items = me.items();
                    me.send(items);
                }
            });
            *self.painted.borrow_mut() = Some((clock, id));
        }

        /// Call when hiding: removes every live preview.
        pub fn stop(&self) {
            if let Some((clock, id)) = self.painted.borrow_mut().take() {
                clock.disconnect(id);
            }
            self.targets.borrow_mut().clear();
            self.sent.borrow_mut().clear();
            self.shell.set_live(&[]);
        }
    }
}
