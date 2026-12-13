//! Hyprland stand-in for the GNOME Shell extension. Owns the session-bus name
//! `local.AiLauncher.Windows` and answers the AI Launcher and Tab Search with
//! Hyprland's window list, focus, close and window pictures.
//!
//! Not done here, because Hyprland does it itself:
//!   SetGlass  blur comes from Hyprland window rules (hyprland/tab-window-search.lua)
//!   (nothing else: live previews are drawn by live.rs)
mod hypr;
mod live;
mod sessions;
mod toplevels;

use gio::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const BUS_NAME: &str = "local.AiLauncher.Windows";
const OBJECT_PATH: &str = "/local/AiLauncher/Windows";
const LAUNCHER_ID: &str = "local.ai.launcher";
const TABS_ID: &str = "local.tab.search";

const IFACE: &str = r#"
<node>
  <interface name="local.AiLauncher.Windows">
    <method name="List"><arg type="a(tsssb)" direction="out" name="windows"/></method>
    <method name="Thumbnail">
      <arg type="t" direction="in" name="id"/>
      <arg type="u" direction="in" name="max_width"/>
      <arg type="u" direction="in" name="max_height"/>
      <arg type="s" direction="out" name="path"/>
    </method>
    <method name="Activate"><arg type="t" direction="in" name="id"/></method>
    <method name="Close"><arg type="t" direction="in" name="id"/></method>
    <method name="SetGlass"><arg type="a(dddddd)" direction="in" name="panes"/></method>
    <method name="SetLive"><arg type="a(t(dddd)(dddd)dda(ddddd))" direction="in" name="items"/></method>
    <method name="Focused"><arg type="t" direction="out" name="id"/></method>
    <method name="Sessions"><arg type="a(tuxb)" direction="out" name="sessions"/></method>
    <signal name="SessionsChanged"/>
    <signal name="WindowsChanged"/>
  </interface>
</node>"#;

#[derive(Default)]
struct State {
    bus: Option<gio::DBusConnection>,
    sessions: sessions::Sessions,
    focused: u64,
    desktop_ids: HashMap<String, String>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn emit(signal: &str) {
    let bus = STATE.with_borrow(|s| s.bus.clone());
    if let Some(bus) = bus {
        let _ = bus.emit_signal(None, OBJECT_PATH, BUS_NAME, signal, None);
    }
}

/// The desktop file a window class belongs to ("claude.desktop"), or "".
fn desktop_id(class: &str) -> String {
    if class.is_empty() {
        return String::new();
    }
    if let Some(id) = STATE.with_borrow(|s| s.desktop_ids.get(class).cloned()) {
        return id;
    }
    let name = format!("{class}.desktop");
    let mut dirs = vec![glib::user_data_dir()];
    dirs.extend(glib::system_data_dirs());
    let id = if dirs.iter().any(|d| d.join("applications").join(&name).is_file()) { name } else { String::new() };
    STATE.with_borrow_mut(|s| s.desktop_ids.insert(class.to_owned(), id.clone()));
    id
}

fn own_window(class: &str) -> bool {
    class == LAUNCHER_ID || class == TABS_ID
}

fn list() -> Vec<(u64, String, String, String, bool)> {
    hypr::windows()
        .into_iter()
        .filter(|w| !own_window(&w.class))
        .map(|w| (w.id, desktop_id(&w.class), w.class, w.title, w.minimized))
        .collect()
}

fn name_owner(bus: &gio::DBusConnection, name: &str) -> Option<String> {
    let reply = bus
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            Some(&(name,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            500,
            gio::Cancellable::NONE,
        )
        .ok()?;
    reply.get::<(String,)>().map(|(owner,)| owner)
}

/// Only the AI Launcher may use the window service (it can capture, switch to
/// and close any window); Tab Search may use the methods marked `tabs`.
fn allowed(bus: &gio::DBusConnection, sender: Option<&str>, tabs: bool) -> bool {
    let Some(sender) = sender else { return false };
    if name_owner(bus, LAUNCHER_ID).as_deref() == Some(sender) {
        return true;
    }
    tabs && name_owner(bus, TABS_ID).as_deref() == Some(sender)
}

fn thumb_dir() -> PathBuf {
    glib::user_runtime_dir().join("ai-launcher-thumbs")
}

/// Captures window `id` scaled to fit, and returns the PNG's path.
fn thumbnail(id: u64, max_width: u32, max_height: u32) -> Result<String, String> {
    let win = hypr::windows().into_iter().find(|w| w.id == id).ok_or_else(|| format!("No window with id {id}"))?;
    let top = toplevels::list()
        .into_iter()
        .find(|t| t.app_id == win.class && t.title == win.title)
        .ok_or_else(|| format!("Window {id} has nothing to capture"))?;
    let dir = thumb_dir();
    let raw = dir.join(format!("{id}.raw.png"));
    let status = std::process::Command::new("grim")
        .args(["-T", &top.identifier, "-l", "0"])
        .arg(&raw)
        .status()
        .map_err(|e| format!("grim: {e}"))?;
    if !status.success() {
        return Err(format!("grim could not capture window {id}"));
    }
    let result = scale(&raw, &dir.join(format!("{id}.png")), max_width, max_height);
    let _ = std::fs::remove_file(&raw);
    result
}

fn scale(raw: &Path, path: &Path, max_width: u32, max_height: u32) -> Result<String, String> {
    let (_, width, height) = gdk_pixbuf::Pixbuf::file_info(raw).ok_or("unreadable capture")?;
    let factor = (max_width as f64 / width as f64).min(max_height as f64 / height as f64).min(1.0);
    let (w, h) = (((width as f64 * factor).round() as i32).max(1), ((height as f64 * factor).round() as i32).max(1));
    let pixbuf = gdk_pixbuf::Pixbuf::from_file_at_scale(raw, w, h, false).map_err(|e| e.to_string())?;
    // Write then rename, so the launcher never reads a half-written file.
    let tmp = path.with_extension("png.tmp");
    pixbuf.savev(&tmp, "png", &[("compression", "1")]).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

/// (id, Wayland identifier, logical height) of these windows. A window is
/// found by class and title; when its title is just changing, by class alone
/// if that leaves one candidate.
fn resolve(ids: &[u64]) -> Vec<(u64, String, f64)> {
    let all = hypr::windows();
    let tops = toplevels::list();
    let mut found = Vec::new();
    for w in all.iter().filter(|w| ids.contains(&w.id) && !own_window(&w.class) && !w.minimized) {
        let exact = tops.iter().find(|t| t.app_id == w.class && t.title == w.title);
        let same_class: Vec<_> = tops.iter().filter(|t| t.app_id == w.class).collect();
        let top = exact.or(if same_class.len() == 1 { Some(same_class[0]) } else { None });
        if let Some(t) = top {
            found.push((w.id, t.identifier.clone(), w.size.1));
        }
    }
    found
}

/// Shows these windows live over the caller's cards; empty clears them.
fn set_live(caller: &'static str, items: Vec<live::Item>) {
    let Some(overlay) = live::Overlay::get() else { return };
    let mut origin = (0.0, 0.0);
    let mut windows = Vec::new();
    if !items.is_empty() {
        if let Some(own) = hypr::windows().iter().find(|w| w.class == caller) {
            origin = own.at;
        }
        let ids: Vec<u64> = items.iter().map(|i| i.0).collect();
        windows = resolve(&ids);
    }
    overlay.set(caller, items, origin, windows);
}

fn method_call(bus: &gio::DBusConnection, sender: Option<&str>, method: &str, params: &glib::Variant, invocation: gio::DBusMethodInvocation) {
    let tabs = matches!(method, "List" | "SetGlass" | "SetLive" | "Activate");
    if !allowed(bus, sender, tabs) {
        invocation.return_dbus_error("org.freedesktop.DBus.Error.AccessDenied", "Only the AI Launcher may use this service");
        return;
    }
    let fail = |invocation: gio::DBusMethodInvocation, message: &str| {
        invocation.return_dbus_error("org.freedesktop.DBus.Error.Failed", message);
    };
    match method {
        "List" => invocation.return_value(Some(&(list(),).to_variant())),
        "Focused" => invocation.return_value(Some(&(hypr::focused(),).to_variant())),
        "Sessions" => {
            let sessions = STATE.with_borrow(|s| s.sessions.list());
            invocation.return_value(Some(&(sessions,).to_variant()));
        }
        "SetGlass" => invocation.return_value(None),
        "SetLive" => {
            let Some((items,)) = params.get::<(Vec<live::Item>,)>() else { return fail(invocation, "bad arguments") };
            let caller = if name_owner(bus, LAUNCHER_ID).as_deref() == sender { LAUNCHER_ID } else { TABS_ID };
            set_live(caller, items);
            invocation.return_value(None);
        }
        "Activate" | "Close" => {
            let Some((id,)) = params.get::<(u64,)>() else { return fail(invocation, "bad arguments") };
            let ok = if method == "Activate" { hypr::activate(id) } else { hypr::close(id) };
            if ok { invocation.return_value(None) } else { fail(invocation, &format!("No window with id {id}")) }
        }
        "Thumbnail" => {
            let Some((id, w, h)) = params.get::<(u64, u32, u32)>() else { return fail(invocation, "bad arguments") };
            glib::MainContext::default().spawn_local(async move {
                match gio::spawn_blocking(move || thumbnail(id, w, h)).await {
                    Ok(Ok(path)) => invocation.return_value(Some(&(path,).to_variant())),
                    Ok(Err(e)) => fail(invocation, &e),
                    Err(_) => fail(invocation, "capture failed"),
                }
            });
        }
        _ => fail(invocation, "unknown method"),
    }
}

/// One compositor event, on the main thread.
fn on_event(name: &str, data: &str) {
    match name {
        "openwindow" => {
            let mut parts = data.splitn(4, ',');
            let id = parts.next().and_then(hypr::parse_address);
            let title = parts.nth(2).unwrap_or("");
            if let Some(id) = id {
                let changed = STATE.with_borrow_mut(|s| { let focused = s.focused == id; s.sessions.title(id, title, focused) });
                if changed {
                    emit("SessionsChanged");
                }
            }
            emit("WindowsChanged");
        }
        "closewindow" => {
            if let Some(id) = hypr::parse_address(data) {
                let _ = std::fs::remove_file(thumb_dir().join(format!("{id}.png")));
                if STATE.with_borrow_mut(|s| s.sessions.closed(id)) {
                    emit("SessionsChanged");
                }
            }
            emit("WindowsChanged");
        }
        "windowtitlev2" => {
            if let Some((address, title)) = data.split_once(',') {
                if let Some(id) = hypr::parse_address(address) {
                    let changed = STATE.with_borrow_mut(|s| { let focused = s.focused == id; s.sessions.title(id, title, focused) });
                    if changed {
                        emit("SessionsChanged");
                    }
                }
            }
        }
        "activewindowv2" => {
            let id = hypr::parse_address(data).unwrap_or(0);
            let changed = STATE.with_borrow_mut(|s| { s.focused = id; s.sessions.focused(id) });
            if changed {
                emit("SessionsChanged");
            }
        }
        _ => {}
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--list") {
        for (id, app, class, title, minimized) in list() {
            println!("{id:x}\t{app}\t{class}\t{title}\t{}", if minimized { "minimized" } else { "" });
        }
        return;
    }
    let _ = std::fs::create_dir_all(thumb_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(thumb_dir(), std::fs::Permissions::from_mode(0o700));
    }

    // Sessions that are already open when we start.
    let focused = hypr::focused();
    STATE.with_borrow_mut(|s| {
        s.focused = focused;
        for w in hypr::windows() {
            s.sessions.title(w.id, &w.title, true);
        }
    });

    let node = gio::DBusNodeInfo::for_xml(IFACE).expect("interface xml");
    let iface = node.lookup_interface(BUS_NAME).expect("interface");
    let main_loop = glib::MainLoop::new(None, false);
    let quit = main_loop.clone();
    let _owner = gio::bus_own_name(
        gio::BusType::Session,
        BUS_NAME,
        gio::BusNameOwnerFlags::NONE,
        move |bus, _| {
            let registered = bus
                .register_object(OBJECT_PATH, &iface)
                .method_call(|bus, sender, _path, _iface, method, params, invocation| {
                    method_call(&bus, sender, method, &params, invocation);
                })
                .build();
            if let Err(e) = registered {
                eprintln!("tws-hypr-helper: {e}");
            }
            STATE.with_borrow_mut(|s| s.bus = Some(bus));
        },
        |_, _| {},
        move |_, _| {
            eprintln!("tws-hypr-helper: could not own {BUS_NAME} (already running?)");
            quit.quit();
        },
    );

    for id in [LAUNCHER_ID, TABS_ID] {
        gio::bus_watch_name(gio::BusType::Session, id, gio::BusNameWatcherFlags::NONE, |_, _, _| {}, move |_, _| set_live(id, Vec::new()));
    }

    // A window whose Wayland name was not found when its card was set (its
    // title was changing) is looked for again until it is.
    glib::timeout_add_local(std::time::Duration::from_millis(400), || {
        if let Some(overlay) = live::Overlay::existing() {
            let missing = overlay.unresolved();
            if !missing.is_empty() {
                overlay.add_windows(resolve(&missing));
            }
        }
        glib::ControlFlow::Continue
    });

    let context = glib::MainContext::default();
    std::thread::spawn(move || {
        hypr::events(|name, data| {
            let (name, data) = (name.to_owned(), data.to_owned());
            context.invoke(move || on_event(&name, &data));
        });
        // Hyprland went away: so do we (systemd restarts us with the session).
        std::process::exit(0);
    });
    main_loop.run();
}
