//! Minimal access to the `chrome.*` extension APIs from Rust. Values are
//! looked up dynamically on `globalThis.chrome`; promises become futures.

use js_sys::{Array, Function, Object, Promise, Reflect};
use serde::Serialize;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

pub fn get(o: &JsValue, k: &str) -> JsValue {
    if o.is_undefined() || o.is_null() {
        return JsValue::UNDEFINED;
    }
    Reflect::get(o, &JsValue::from_str(k)).unwrap_or(JsValue::UNDEFINED)
}

pub fn ns(path: &[&str]) -> JsValue {
    let mut v = get(&js_sys::global(), "chrome");
    for p in path {
        v = get(&v, p);
    }
    v
}

pub fn call_on(obj: &JsValue, method: &str, args: &[&JsValue]) -> Result<JsValue, JsValue> {
    let f: Function = get(obj, method).dyn_into().map_err(|_| JsValue::from_str(method))?;
    let a = Array::new();
    for x in args {
        a.push(x);
    }
    f.apply(obj, &a)
}

pub fn call(path: &[&str], method: &str, args: &[&JsValue]) -> Result<JsValue, JsValue> {
    call_on(&ns(path), method, args)
}

/// Calls a promise-returning API and waits for it.
pub async fn acall(path: &[&str], method: &str, args: &[&JsValue]) -> Result<JsValue, JsValue> {
    let r = call(path, method, args)?;
    JsFuture::from(Promise::resolve(&r)).await
}

/// `obj.addListener(cb)` for any chrome event; the callback lives forever
/// (listeners are registered once, at startup).
pub fn listen_on(event: &JsValue, cb: impl FnMut(JsValue, JsValue, JsValue) -> JsValue + 'static) {
    let c = Closure::<dyn FnMut(JsValue, JsValue, JsValue) -> JsValue>::new(cb);
    let _ = call_on(event, "addListener", &[c.as_ref()]);
    c.forget();
}

pub fn listen(path: &[&str], cb: impl FnMut(JsValue, JsValue, JsValue) -> JsValue + 'static) {
    listen_on(&ns(path), cb);
}

/// `addListener(cb, filter)`: e.g. windows events, whose default filter
/// leaves out app windows.
pub fn listen_filtered(path: &[&str], filter: &JsValue, cb: impl FnMut(JsValue, JsValue, JsValue) -> JsValue + 'static) {
    let c = Closure::<dyn FnMut(JsValue, JsValue, JsValue) -> JsValue>::new(cb);
    let _ = call_on(&ns(path), "addListener", &[c.as_ref(), filter]);
    c.forget();
}

pub fn obj(pairs: &[(&str, JsValue)]) -> JsValue {
    let o = Object::new();
    for (k, v) in pairs {
        let _ = Reflect::set(&o, &JsValue::from_str(k), v);
    }
    o.into()
}

pub fn strs(items: &[&str]) -> JsValue {
    items.iter().map(|s| JsValue::from_str(s)).collect::<Array>().into()
}

pub fn to_js<T: Serialize>(v: &T) -> JsValue {
    serde_json::to_string(v).ok().and_then(|s| js_sys::JSON::parse(&s).ok()).unwrap_or(JsValue::NULL)
}

pub fn json_of(v: &JsValue) -> Option<String> {
    js_sys::JSON::stringify(v).ok()?.as_string()
}

pub fn str_of(v: &JsValue, k: &str) -> Option<String> {
    get(v, k).as_string()
}

pub fn num_of(v: &JsValue, k: &str) -> Option<f64> {
    get(v, k).as_f64()
}

pub fn bool_of(v: &JsValue, k: &str) -> bool {
    get(v, k).as_bool().unwrap_or(false)
}

pub fn now() -> f64 {
    js_sys::Date::now()
}

/// `setTimeout` on whatever global we're in (service worker or page).
pub fn later(ms: i32, f: impl FnOnce() + 'static) {
    let cb = Closure::once_into_js(f);
    let g = js_sys::global();
    let _ = call_on(&g, "setTimeout", &[&cb, &JsValue::from(ms)]);
}

pub fn extension_id() -> String {
    str_of(&ns(&["runtime"]), "id").unwrap_or_default()
}
