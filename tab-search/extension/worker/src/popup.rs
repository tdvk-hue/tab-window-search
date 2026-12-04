//! The popup (toolbar button / Alt+Shift+F): a search box over your open
//! tabs. All text from pages is put in the DOM with textContent only; the
//! page CSS can't reach in here, and Trusted Types forbid HTML strings.

use crate::chrome::*;
use std::cell::{Cell, RefCell};
use tab_search_proto::{Hit, Reply, display, policy};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Document, Element, HtmlInputElement, KeyboardEvent};

thread_local! {
    static HITS: RefCell<Vec<Hit>> = const { RefCell::new(Vec::new()) };
    static SEL: Cell<usize> = const { Cell::new(0) };
    static GEN: Cell<u64> = const { Cell::new(0) };
    static PAUSED: Cell<bool> = const { Cell::new(false) };
}

fn doc() -> Document {
    web_sys::window().and_then(|w| w.document()).expect("document")
}

fn by_id(id: &str) -> Element {
    doc().get_element_by_id(id).expect(id)
}

fn el(tag: &str, class: &str, text: Option<&str>) -> Element {
    let e = doc().create_element(tag).expect("create");
    if !class.is_empty() {
        e.set_class_name(class);
    }
    if let Some(t) = text {
        e.set_text_content(Some(t));
    }
    e
}

fn show(id: &str, on: bool) {
    let e = by_id(id);
    let _ = if on { e.remove_attribute("hidden") } else { e.set_attribute("hidden", "") };
}

async fn ask(msg: JsValue) -> Option<Reply> {
    let r = acall(&["runtime"], "sendMessage", &[&msg]).await.ok()?;
    serde_json::from_str(&r.as_string()?).ok()
}

fn set_note(text: &str) {
    by_id("note").set_text_content(Some(text));
    show("note", !text.is_empty());
}

fn handle_error(code: &str) {
    set_note(match code {
        "daemon_not_running" => "tab-searchd isn't running. Start it with: systemctl --user start tab-searchd",
        "paused" => "Indexing is paused.",
        _ => "Something went wrong talking to tab-searchd.",
    });
}

fn favicon(url: &str) -> String {
    let base = call(&["runtime"], "getURL", &[&JsValue::from_str("/_favicon/")]).ok().and_then(|v| v.as_string()).unwrap_or_default();
    format!("{base}?pageUrl={}&size=32", String::from(js_sys::encode_uri_component(url)))
}

fn render(hits: Vec<Hit>, query: &str) {
    let list = by_id("results");
    list.set_text_content(None);
    if hits.is_empty() && !query.trim().is_empty() {
        list.append_child(&el("li", "empty", Some("No open tab matches."))).ok();
    }
    for (i, h) in hits.iter().enumerate() {
        let li = el("li", if i == 0 { "hit sel" } else { "hit" }, None);
        let img: web_sys::HtmlImageElement = el("img", "fav", None).unchecked_into();
        img.set_src(&favicon(&h.url));
        img.set_alt("");
        li.append_child(&img).ok();
        let main = el("div", "main", None);
        main.append_child(&el("div", "title", Some(&display::clean(&h.title, 160)))).ok();
        let mut meta: Vec<String> = Vec::new();
        if let Some(c) = &h.channel {
            meta.push(display::clean(c, 60));
        }
        if let Some(d) = &h.duration {
            meta.push(display::clean(d, 12));
        }
        meta.push(display::clean(&h.site, 60));
        if !h.has_text {
            meta.push("title only".into());
        }
        main.append_child(&el("div", "meta", Some(&meta.join(" · ")))).ok();
        if !h.snippet.is_empty() {
            let snip = el("div", "snip", None);
            for s in &h.snippet {
                let t = display::sanitize(&s.text);
                let node: web_sys::Node = if s.hit { el("mark", "", Some(&t)).into() } else { doc().create_text_node(&t).into() };
                snip.append_child(&node).ok();
            }
            main.append_child(&snip).ok();
        }
        li.append_child(&main).ok();
        let cb = Closure::<dyn FnMut()>::new(move || open(i));
        li.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref()).ok();
        cb.forget();
        list.append_child(&li).ok();
    }
    HITS.with(|x| *x.borrow_mut() = hits);
    SEL.set(0);
}

fn select(delta: i32) {
    let n = HITS.with(|h| h.borrow().len());
    if n == 0 {
        return;
    }
    let i = ((SEL.get() as i32 + delta).rem_euclid(n as i32)) as usize;
    SEL.set(i);
    let items = by_id("results").get_elements_by_class_name("hit");
    for k in 0..items.length() {
        if let Some(e) = items.item(k) {
            let _ = e.class_list().toggle_with_force("sel", k as usize == i);
            if k as usize == i {
                e.scroll_into_view_with_bool(false);
            }
        }
    }
}

fn open(i: usize) {
    let Some(h) = HITS.with(|x| x.borrow().get(i).cloned()) else { return };
    spawn_local(async move {
        let _ = acall(&["tabs"], "update", &[&JsValue::from(h.tab_id as f64), &obj(&[("active", true.into())])]).await;
        let _ = acall(&["windows"], "update", &[&JsValue::from(h.window_id as f64), &obj(&[("focused", true.into())])]).await;
        if let Some(w) = web_sys::window() {
            let _ = w.close();
        }
    });
}

fn run_query(q: String) {
    let g = GEN.get() + 1;
    GEN.set(g);
    spawn_local(async move {
        let msg = if q.trim().is_empty() {
            obj(&[("type", "list".into())])
        } else {
            obj(&[("type", "search".into()), ("query", q.as_str().into())])
        };
        let reply = ask(msg).await;
        if GEN.get() != g {
            return; // a newer keystroke won
        }
        match reply {
            Some(Reply::Results { hits }) => {
                set_note("");
                render(hits, &q);
            }
            Some(Reply::Error { code }) => handle_error(&code),
            _ => handle_error("no_answer"),
        }
    });
}

async fn refresh_status() {
    if let Some(Reply::Status { status }) = ask(obj(&[("type", "status".into())])).await {
        PAUSED.set(status.paused);
        by_id("pause").set_text_content(Some(if status.paused { "Resume indexing" } else { "Pause indexing" }));
        by_id("count").set_text_content(Some(&format!("{} tabs · {} pages read", status.open_tabs, status.indexed_pages)));
    }
}

async fn current_host() -> Option<String> {
    let q = obj(&[("active", true.into()), ("currentWindow", true.into())]);
    let tabs = acall(&["tabs"], "query", &[&q]).await.ok()?;
    let t = js_sys::Array::from(&tabs).get(0);
    policy::host_of(&str_of(&t, "url")?)
}

fn on_click(id: &str, f: impl FnMut() + 'static) {
    let cb = Closure::<dyn FnMut()>::new(f);
    by_id(id).add_event_listener_with_callback("click", cb.as_ref().unchecked_ref()).ok();
    cb.forget();
}

pub fn main() {
    let input: HtmlInputElement = by_id("q").unchecked_into();
    let _ = input.focus();

    {
        let input2 = input.clone();
        let cb = Closure::<dyn FnMut()>::new(move || run_query(input2.value()));
        input.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref()).ok();
        cb.forget();
    }
    let keys = Closure::<dyn FnMut(KeyboardEvent)>::new(|e: KeyboardEvent| match e.key().as_str() {
        "ArrowDown" => {
            e.prevent_default();
            select(1)
        }
        "ArrowUp" => {
            e.prevent_default();
            select(-1)
        }
        "Enter" => open(SEL.get()),
        _ => {}
    });
    doc().add_event_listener_with_callback("keydown", keys.as_ref().unchecked_ref()).ok();
    keys.forget();

    // "Read pages" is optional and asked for here, with a click (Chrome
    // requires a user gesture). Without it only titles/URLs are searchable.
    on_click("allow", || {
        let perms = obj(&[("origins", strs(&["<all_urls>"]))]);
        if let Ok(p) = call(&["permissions"], "request", &[&perms]) {
            spawn_local(async move {
                let ok = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::resolve(&p)).await.ok().and_then(|v| v.as_bool());
                if ok == Some(true) {
                    show("banner", false);
                    let _ = ask(obj(&[("type", "perm_changed".into())])).await;
                }
            });
        }
    });
    on_click("pause", || {
        spawn_local(async {
            let _ = ask(obj(&[("type", "pause".into()), ("paused", (!PAUSED.get()).into())])).await;
            refresh_status().await;
        });
    });
    on_click("forget", || {
        spawn_local(async {
            let Some(host) = current_host().await else {
                set_note("This page isn't a website that can be indexed.");
                return;
            };
            match ask(obj(&[("type", "forget".into()), ("host", host.as_str().into())])).await {
                Some(Reply::Ok) => set_note(&format!("{host} is forgotten and will never be indexed.")),
                Some(Reply::Error { code }) => handle_error(&code),
                _ => handle_error("daemon_not_running"),
            }
        });
    });

    spawn_local(async {
        let perms = obj(&[("origins", strs(&["<all_urls>"]))]);
        let has = acall(&["permissions"], "contains", &[&perms]).await.ok().and_then(|v| v.as_bool()).unwrap_or(false);
        show("banner", !has);
        refresh_status().await;
    });
    run_query(String::new());
}
