//! Live previews (SetLive). On GNOME the shell draws a clone of each window
//! over the caller's cards. Hyprland has no clones, so this draws the windows
//! itself: a click-through overlay above everything, showing fresh captures of
//! each target window (`grim -T`, ~40 ms each) at the places the caller gave.
//! As on GNOME the caller never gets the pixels.
use gtk::prelude::*;
use gtk::{cairo, glib};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};

pub type Rect = (f64, f64, f64, f64);
/// (window id, card, visible part of the card, crop from the window's top,
/// corner radius, holes (x, y, w, h, radius)): as the D-Bus method gets them.
pub type Item = (u64, Rect, Rect, f64, f64, Vec<(f64, f64, f64, f64, f64)>);

/// What the capture thread works through: (window id, toplevel identifier).
type Targets = Arc<(Mutex<Vec<(u64, String)>>, Condvar)>;

struct Frame {
    surface: cairo::ImageSurface,
    width: f64,
    height: f64,
}

struct Group {
    items: Vec<Item>,
    /// Where the caller's window is on the monitor (its rects are relative to it).
    origin: (f64, f64),
}

pub struct Overlay {
    window: gtk::Window,
    area: gtk::DrawingArea,
    groups: RefCell<HashMap<&'static str, Group>>,
    /// Logical height of each target window, to turn the crop into image px.
    heights: RefCell<HashMap<u64, f64>>,
    frames: RefCell<HashMap<u64, Frame>>,
    targets: Targets,
    started: Cell<bool>,
}

thread_local! {
    static OVERLAY: RefCell<Option<Rc<Overlay>>> = const { RefCell::new(None) };
}

fn rounded(cr: &cairo::Context, (x, y, w, h): Rect, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    use std::f64::consts::PI;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 1.5 * PI);
    cr.close_path();
}

impl Overlay {
    /// The one overlay, made on first use. None when there is no layer shell.
    pub fn get() -> Option<Rc<Overlay>> {
        if let Some(o) = OVERLAY.with_borrow(|o| o.clone()) {
            return Some(o);
        }
        if !gtk::is_initialized() && gtk::init().is_err() {
            return None;
        }
        if !gtk4_layer_shell::is_supported() {
            return None;
        }
        let window = gtk::Window::new();
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_namespace(Some("tws-live"));
        window.set_keyboard_mode(KeyboardMode::None);
        window.set_exclusive_zone(-1);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
        }
        window.set_decorated(false);
        let css = gtk::CssProvider::new();
        css.load_from_data("window.tws-live { background: transparent; }");
        window.add_css_class("tws-live");
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
        let area = gtk::DrawingArea::new();
        window.set_child(Some(&area));
        // Clicks go through to the pop-up underneath.
        window.connect_map(|w| {
            if let Some(surface) = w.surface() {
                surface.set_input_region(Some(&cairo::Region::create()));
            }
        });

        let overlay = Rc::new(Overlay {
            window,
            area,
            groups: RefCell::default(),
            heights: RefCell::default(),
            frames: RefCell::default(),
            targets: Arc::new((Mutex::new(Vec::new()), Condvar::new())),
            started: Cell::new(false),
        });
        let weak = Rc::downgrade(&overlay);
        overlay.area.set_draw_func(move |_, cr, _, _| {
            if let Some(o) = weak.upgrade() {
                o.draw(cr);
            }
        });
        OVERLAY.with_borrow_mut(|o| *o = Some(overlay.clone()));
        Some(overlay)
    }

    /// Replaces one caller's previews. `windows`: (id, identifier, logical
    /// height) of the target windows that exist.
    pub fn set(self: &Rc<Self>, caller: &'static str, items: Vec<Item>, origin: (f64, f64), windows: Vec<(u64, String, f64)>) {
        if items.is_empty() {
            self.groups.borrow_mut().remove(caller);
        } else {
            self.groups.borrow_mut().insert(caller, Group { items, origin });
        }
        {
            let mut heights = self.heights.borrow_mut();
            for (id, _, h) in &windows {
                heights.insert(*id, *h);
            }
        }
        // Capture exactly the windows some card shows.
        let wanted: Vec<u64> = self.groups.borrow().values().flat_map(|g| g.items.iter().map(|i| i.0)).collect();
        {
            let (lock, wake) = &*self.targets;
            let mut targets = lock.lock().unwrap();
            targets.retain(|(id, _)| wanted.contains(id));
            for (id, identifier, _) in windows {
                if wanted.contains(&id) && !targets.iter().any(|(t, _)| *t == id) {
                    targets.push((id, identifier));
                }
            }
            wake.notify_all();
        }
        self.frames.borrow_mut().retain(|id, _| wanted.contains(id));
        if wanted.is_empty() {
            self.window.set_visible(false);
        } else {
            self.start();
            self.window.set_visible(true);
            self.area.queue_draw();
        }
    }

    /// Windows some card shows that are not being captured yet (their
    /// Wayland name was not found when the cards were set).
    pub fn unresolved(&self) -> Vec<u64> {
        let targets = self.targets.0.lock().unwrap();
        let mut ids: Vec<u64> = self.groups.borrow().values().flat_map(|g| g.items.iter().map(|i| i.0)).collect();
        ids.retain(|id| !targets.iter().any(|(t, _)| t == id));
        ids.dedup();
        ids
    }

    /// Starts capturing windows found after the cards were set.
    pub fn add_windows(&self, windows: Vec<(u64, String, f64)>) {
        let (lock, wake) = &*self.targets;
        let mut targets = lock.lock().unwrap();
        for (id, identifier, height) in windows {
            self.heights.borrow_mut().insert(id, height);
            if !targets.iter().any(|(t, _)| *t == id) {
                targets.push((id, identifier));
            }
        }
        wake.notify_all();
    }

    /// The overlay if it has been made.
    pub fn existing() -> Option<Rc<Overlay>> {
        OVERLAY.with_borrow(|o| o.clone())
    }

    fn start(self: &Rc<Self>) {
        if self.started.replace(true) {
            return;
        }
        let targets = self.targets.clone();
        let context = glib::MainContext::default();
        std::thread::spawn(move || loop {
            let list = {
                let (lock, wake) = &*targets;
                let mut list = lock.lock().unwrap();
                while list.is_empty() {
                    list = wake.wait(list).unwrap();
                }
                list.clone()
            };
            for (id, identifier) in list {
                if let Some((width, height, data)) = capture(&identifier) {
                    context.invoke(move || {
                        if let Some(o) = OVERLAY.with_borrow(|o| o.clone()) {
                            o.frame(id, width, height, data);
                        }
                    });
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        });
    }

    fn frame(&self, id: u64, width: i32, height: i32, data: Vec<u8>) {
        let wanted = self.groups.borrow().values().any(|g| g.items.iter().any(|i| i.0 == id));
        if !wanted {
            return;
        }
        let Ok(surface) = cairo::ImageSurface::create_for_data(data, cairo::Format::Rgb24, width, height, width * 4) else { return };
        self.frames.borrow_mut().insert(id, Frame { surface, width: width as f64, height: height as f64 });
        self.area.queue_draw();
    }

    fn draw(&self, cr: &cairo::Context) {
        let frames = self.frames.borrow();
        let heights = self.heights.borrow();
        for group in self.groups.borrow().values() {
            let (ox, oy) = group.origin;
            for (id, card, visible, crop, radius, holes) in &group.items {
                let Some(frame) = frames.get(id) else { continue };
                let card = (card.0 + ox, card.1 + oy, card.2, card.3);
                let _ = cr.save();
                cr.rectangle(visible.0 + ox, visible.1 + oy, visible.2, visible.3);
                cr.clip();
                // The card, rounded, minus the holes where the caller's own
                // badge or button shows through.
                cr.set_fill_rule(cairo::FillRule::EvenOdd);
                rounded(cr, card, *radius);
                for (x, y, w, h, r) in holes {
                    rounded(cr, (x + ox, y + oy, *w, *h), *r);
                }
                cr.clip();
                // Cover fit of the window minus its top crop (a browser's tab
                // strip and toolbar), centred, like GtkPicture's Cover.
                let per_px = heights.get(id).map_or(1.0, |h| frame.height / h.max(1.0));
                let top = (crop.max(0.0) * per_px).min(frame.height - 1.0);
                let (src_w, src_h) = (frame.width, frame.height - top);
                let scale = (card.2 / src_w).max(card.3 / src_h);
                cr.translate(card.0 + (card.2 - src_w * scale) / 2.0, card.1 + (card.3 - src_h * scale) / 2.0 - top * scale);
                cr.scale(scale, scale);
                let _ = cr.set_source_surface(&frame.surface, 0.0, 0.0);
                cr.source().set_filter(cairo::Filter::Good);
                let _ = cr.paint();
                let _ = cr.restore();
            }
        }
    }
}

/// One window as raw pixels: (width, height, cairo RGB24 data).
fn capture(identifier: &str) -> Option<(i32, i32, Vec<u8>)> {
    let mut child = Command::new("grim")
        .args(["-T", identifier, "-t", "ppm", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut ppm = Vec::new();
    child.stdout.take()?.read_to_end(&mut ppm).ok()?;
    if !child.wait().ok()?.success() {
        return None;
    }
    // "P6\n<width> <height>\n255\n" then RGB bytes.
    let mut fields = Vec::new();
    let mut pos = 0;
    while fields.len() < 4 && pos < ppm.len() {
        while pos < ppm.len() && ppm[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let start = pos;
        while pos < ppm.len() && !ppm[pos].is_ascii_whitespace() {
            pos += 1;
        }
        fields.push(std::str::from_utf8(&ppm[start..pos]).ok()?);
    }
    if fields.len() < 4 || fields[0] != "P6" || fields[3] != "255" {
        return None;
    }
    let (width, height): (usize, usize) = (fields[1].parse().ok()?, fields[2].parse().ok()?);
    let rgb = ppm.get(pos + 1..pos + 1 + width * height * 3)?;
    let mut data = vec![0u8; width * height * 4];
    for (px, out) in rgb.chunks_exact(3).zip(data.chunks_exact_mut(4)) {
        out[0] = px[2];
        out[1] = px[1];
        out[2] = px[0];
    }
    Some((width as i32, height as i32, data))
}
