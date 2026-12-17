//! `chrome.debugger` for extensions that declare the `debugger` permission (Claude's page control).
//!
//! The shim (`assets/ext-compat.js`) opens `runtime.connectNative("hush.debugger")`; that reserved application id is
//! answered here, in-process, before any native-messaging host lookup. Over that one message port the shim sends
//! `{id, op: attach | detach | cmd, tabId, ...}` and gets `{id, ok, result | error}` back; Hush pushes
//! `{ev: "event", tabId, method, params}` and `{ev: "detach", tabId, reason}` on the same port.
//!
//! A tiny subset of the Chrome DevTools Protocol is mapped onto WKWebView: screenshots (`takeSnapshot`),
//! `Runtime.evaluate` (`callAsyncJavaScript` in the page world), real mouse and key events (synthesized `NSEvent`s
//! delivered to the web view, so pages see `isTrusted` events), JavaScript dialogs, and no-ops for the rest of what
//! Claude enables. Anything else is answered with a CDP "method not found" error.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, Bool};
use objc2::{msg_send, sel, DefinedClass, Message};
use objc2_foundation::{MainThreadMarker, NSObjectProtocol};
use objc2_app_kit::{
    NSApplication, NSBitmapImageFileType, NSBitmapImageRep, NSEvent, NSEventModifierFlags, NSEventType, NSImage,
    NSImageCompressionFactor,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSData, NSDictionary, NSError, NSNumber, NSProcessInfo, NSString, NSTimer};
use objc2_web_kit::{WKContentWorld, WKSnapshotConfiguration, WKWebExtensionMessagePort, WKWebView};
use serde_json::{json, Value};

use crate::tab::HushTab;

/// Reserved native application id of the debugger bridge.
pub const APP: &str = "hush.debugger";
/// Tabs that can be attached at once.
pub const MAX_ATTACHED: usize = 8;

// ------------------------------------------------------------------ pure parts

/// A CDP error: the `{code, message}` pair Chrome puts in `lastError.message` as JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct CdpErr {
    pub code: i64,
    pub message: String,
}

fn err(code: i64, message: impl Into<String>) -> CdpErr {
    CdpErr { code, message: message.into() }
}

fn not_found(method: &str) -> CdpErr {
    err(-32601, format!("'{method}' wasn't found"))
}

fn bad_params(what: &str) -> CdpErr {
    err(-32602, format!("Invalid parameters: {what}"))
}

/// What the shim knows about the tab (from `tabs.get` and `windows.getAll`).
#[derive(Debug, Default, Clone)]
pub struct Hint {
    pub index: Option<usize>,
    pub url: Option<String>,
    pub title: Option<String>,
    pub active: Option<bool>,
    /// Position of the tab's window in `windows.getAll()`.
    pub window: Option<usize>,
}

/// A tab Hush has, as the lookup sees it.
#[derive(Debug, Clone)]
pub struct Cand {
    pub window: usize,
    pub index: usize,
    pub url: String,
    pub title: String,
    pub active: bool,
}

#[derive(Debug, PartialEq)]
pub enum PickError {
    NotFound,
    Ambiguous,
}

/// Which of the tabs the extension's tab id stands for. WebKit hands out its own tab ids and never tells the
/// embedder which is which, so the id is resolved by what `tabs.get` reports: the index in the window and the URL
/// narrow it down, then the window's position, whether it is the active tab, and the title. Two tabs that stay
/// indistinguishable are refused rather than guessed (the wrong page would be controlled).
pub fn pick(cands: &[Cand], h: &Hint) -> Result<usize, PickError> {
    let mut left: Vec<usize> = (0..cands.len()).collect();
    let steps: [&dyn Fn(&Cand) -> bool; 5] = [
        &|c| h.index.is_none_or(|i| c.index == i),
        &|c| h.url.as_ref().is_none_or(|u| u.is_empty() || &c.url == u),
        &|c| h.window.is_none_or(|w| c.window == w),
        &|c| h.active.is_none_or(|a| c.active == a),
        &|c| h.title.as_ref().is_none_or(|t| t.is_empty() || &c.title == t),
    ];
    for (n, keep) in steps.iter().enumerate() {
        let next: Vec<usize> = left.iter().copied().filter(|&i| keep(&cands[i])).collect();
        // The window position is a tie-breaker only: WebKit may order its windows differently than Hush does.
        if next.is_empty() && n == 2 {
            continue;
        }
        left = next;
        if left.is_empty() {
            return Err(PickError::NotFound);
        }
    }
    if left.len() == 1 { Ok(left[0]) } else { Err(PickError::Ambiguous) }
}

/// CSS pixels of the viewport -> a point in the web view's own coordinates (`flipped`: y grows downwards).
pub fn css_to_view(x: f64, y: f64, zoom: f64, view_height: f64, flipped: bool) -> (f64, f64) {
    let z = if zoom > 0.0 { zoom } else { 1.0 };
    (x * z, if flipped { y * z } else { view_height - y * z })
}

/// CDP modifier bits (Alt 1, Ctrl 2, Meta 4, Shift 8) -> `NSEventModifierFlags` bits.
pub fn mod_flags(m: i64) -> usize {
    let mut f = 0usize;
    if m & 1 != 0 { f |= 1 << 19 }
    if m & 2 != 0 { f |= 1 << 18 }
    if m & 4 != 0 { f |= 1 << 20 }
    if m & 8 != 0 { f |= 1 << 17 }
    f
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MouseKind {
    Pressed,
    Released,
    Moved,
    Wheel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Button {
    None,
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone)]
pub struct Mouse {
    pub kind: MouseKind,
    pub x: f64,
    pub y: f64,
    pub button: Button,
    pub clicks: i64,
    pub modifiers: i64,
    pub dx: f64,
    pub dy: f64,
}

pub fn parse_mouse(p: &Value) -> Result<Mouse, CdpErr> {
    let kind = match p.get("type").and_then(Value::as_str) {
        Some("mousePressed") => MouseKind::Pressed,
        Some("mouseReleased") => MouseKind::Released,
        Some("mouseMoved") => MouseKind::Moved,
        Some("mouseWheel") => MouseKind::Wheel,
        _ => return Err(bad_params("'type' for Input.dispatchMouseEvent")),
    };
    let num = |k: &str| p.get(k).and_then(Value::as_f64);
    let (Some(x), Some(y)) = (num("x"), num("y")) else { return Err(bad_params("'x' and 'y' are required")) };
    if !x.is_finite() || !y.is_finite() {
        return Err(bad_params("'x' and 'y' must be finite"));
    }
    let button = match p.get("button").and_then(Value::as_str).unwrap_or("none") {
        "left" => Button::Left,
        "middle" => Button::Middle,
        "right" => Button::Right,
        "none" | "back" | "forward" => Button::None,
        _ => return Err(bad_params("'button'")),
    };
    Ok(Mouse {
        kind,
        x,
        y,
        button,
        clicks: p.get("clickCount").and_then(Value::as_i64).unwrap_or(if matches!(kind, MouseKind::Pressed | MouseKind::Released) { 1 } else { 0 }),
        modifiers: p.get("modifiers").and_then(Value::as_i64).unwrap_or(0),
        dx: num("deltaX").unwrap_or(0.0),
        dy: num("deltaY").unwrap_or(0.0),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum KeyKind {
    Down,
    RawDown,
    Up,
    Char,
}

#[derive(Debug, Clone)]
pub struct Key {
    pub kind: KeyKind,
    pub key: String,
    pub code: String,
    pub text: String,
    pub modifiers: i64,
    pub repeat: bool,
    pub commands: Vec<String>,
}

pub fn parse_key(p: &Value) -> Result<Key, CdpErr> {
    let kind = match p.get("type").and_then(Value::as_str) {
        Some("keyDown") => KeyKind::Down,
        Some("rawKeyDown") => KeyKind::RawDown,
        Some("keyUp") => KeyKind::Up,
        Some("char") => KeyKind::Char,
        _ => return Err(bad_params("'type' for Input.dispatchKeyEvent")),
    };
    let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Ok(Key {
        kind,
        key: s("key"),
        code: s("code"),
        text: s("text"),
        modifiers: p.get("modifiers").and_then(Value::as_i64).unwrap_or(0),
        repeat: p.get("autoRepeat").and_then(Value::as_bool).unwrap_or(false),
        commands: p.get("commands").and_then(Value::as_array).map(|a| a.iter().filter_map(|c| c.as_str().map(String::from)).collect()).unwrap_or_default(),
    })
}

/// macOS virtual key code for a DOM `code` on a US keyboard.
pub fn key_code(code: &str) -> Option<u16> {
    let n = match code {
        "KeyA" => 0, "KeyS" => 1, "KeyD" => 2, "KeyF" => 3, "KeyH" => 4, "KeyG" => 5, "KeyZ" => 6, "KeyX" => 7,
        "KeyC" => 8, "KeyV" => 9, "KeyB" => 11, "KeyQ" => 12, "KeyW" => 13, "KeyE" => 14, "KeyR" => 15, "KeyY" => 16,
        "KeyT" => 17, "KeyO" => 31, "KeyU" => 32, "KeyI" => 34, "KeyP" => 35, "KeyL" => 37, "KeyJ" => 38, "KeyK" => 40,
        "KeyN" => 45, "KeyM" => 46,
        "Digit1" => 18, "Digit2" => 19, "Digit3" => 20, "Digit4" => 21, "Digit5" => 23, "Digit6" => 22, "Digit7" => 26,
        "Digit8" => 28, "Digit9" => 25, "Digit0" => 29,
        "Equal" => 24, "Minus" => 27, "BracketRight" => 30, "BracketLeft" => 33, "Quote" => 39, "Semicolon" => 41,
        "Backslash" => 42, "Comma" => 43, "Slash" => 44, "Period" => 47, "Backquote" => 50,
        "Enter" | "NumpadEnter" => 36, "Tab" => 48, "Space" => 49, "Backspace" => 51, "Escape" => 53,
        "Delete" => 117, "Home" => 115, "End" => 119, "PageUp" => 116, "PageDown" => 121,
        "ArrowLeft" => 123, "ArrowRight" => 124, "ArrowDown" => 125, "ArrowUp" => 126,
        "F1" => 122, "F2" => 120, "F3" => 99, "F4" => 118, "F5" => 96, "F6" => 97, "F7" => 98, "F8" => 100,
        "F9" => 101, "F10" => 109, "F11" => 103, "F12" => 111,
        _ => return None,
    };
    Some(n)
}

/// The character AppKit reports for a non-printing key (function keys live in the Unicode private-use area).
pub fn special_chars(key: &str) -> Option<&'static str> {
    Some(match key {
        "Enter" => "\r",
        "Tab" => "\t",
        "Backspace" => "\u{7f}",
        "Escape" => "\u{1b}",
        "Delete" => "\u{f728}",
        "ArrowUp" => "\u{f700}",
        "ArrowDown" => "\u{f701}",
        "ArrowLeft" => "\u{f702}",
        "ArrowRight" => "\u{f703}",
        "Home" => "\u{f729}",
        "End" => "\u{f72b}",
        "PageUp" => "\u{f72c}",
        "PageDown" => "\u{f72d}",
        _ => return None,
    })
}

/// A key that only changes a modifier: nothing to deliver, the modifiers ride on the other events.
pub fn is_modifier_key(key: &str) -> bool {
    matches!(key, "Shift" | "Control" | "Alt" | "Meta" | "AltGraph" | "CapsLock" | "Fn")
}

/// Editing shortcut -> the AppKit action it stands for.
pub fn shortcut_action(key: &str, modifiers: i64) -> Option<&'static str> {
    if modifiers & 4 == 0 || modifiers & 3 != 0 {
        return None;
    }
    match (key.to_ascii_lowercase().as_str(), modifiers & 8 != 0) {
        ("a", false) => Some("selectAll:"),
        ("c", false) => Some("copy:"),
        ("x", false) => Some("cut:"),
        ("v", false) => Some("paste:"),
        ("z", false) => Some("undo:"),
        ("z", true) => Some("redo:"),
        _ => None,
    }
}

/// The allow-listed `commands` of `Input.dispatchKeyEvent`.
pub fn command_action(name: &str) -> Option<&'static str> {
    Some(match name {
        "selectAll" => "selectAll:",
        "copy" => "copy:",
        "cut" => "cut:",
        "paste" => "paste:",
        "undo" => "undo:",
        "redo" => "redo:",
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Shot {
    pub jpeg: bool,
    pub quality: f64,
    pub clip: Option<Clip>,
}

pub fn parse_screenshot(p: &Value) -> Result<Shot, CdpErr> {
    let jpeg = match p.get("format").and_then(Value::as_str).unwrap_or("png") {
        "jpeg" => true,
        "png" | "webp" => false,
        _ => return Err(bad_params("'format'")),
    };
    let quality = p.get("quality").and_then(Value::as_f64).unwrap_or(80.0).clamp(0.0, 100.0);
    let clip = match p.get("clip") {
        None | Some(Value::Null) => None,
        Some(c) => {
            let n = |k: &str| c.get(k).and_then(Value::as_f64);
            let (Some(x), Some(y), Some(width), Some(height)) = (n("x"), n("y"), n("width"), n("height")) else {
                return Err(bad_params("'clip' needs x, y, width, height"));
            };
            if !(width > 0.0 && height > 0.0 && width.is_finite() && height.is_finite() && x.is_finite() && y.is_finite()) {
                return Err(bad_params("'clip' must be a non-empty rectangle"));
            }
            Some(Clip { x, y, width, height, scale: n("scale").filter(|s| *s > 0.0 && *s <= 8.0).unwrap_or(1.0) })
        }
    };
    Ok(Shot { jpeg, quality, clip })
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Pixel size from a PNG's IHDR (None if it is not one).
#[cfg(test)]
pub fn png_size(d: &[u8]) -> Option<(u32, u32)> {
    if d.len() < 24 || &d[..8] != b"\x89PNG\r\n\x1a\n" || &d[12..16] != b"IHDR" {
        return None;
    }
    Some((u32::from_be_bytes(d[16..20].try_into().ok()?), u32::from_be_bytes(d[20..24].try_into().ok()?)))
}

/// The prelude of every evaluated script: turns a value or an exception into a CDP RemoteObject (as JSON text).
const EVAL_PRELUDE: &str = r#"
const __ser = (v, byValue) => {
  const t = typeof v;
  if (v === undefined) return { type: "undefined" };
  if (v === null) return { type: "object", subtype: "null", value: null, description: "null" };
  if (t === "number") {
    if (Number.isNaN(v)) return { type: "number", unserializableValue: "NaN", description: "NaN" };
    if (v === Infinity || v === -Infinity) return { type: "number", unserializableValue: String(v), description: String(v) };
    if (Object.is(v, -0)) return { type: "number", unserializableValue: "-0", description: "0" };
    return { type: "number", value: v, description: String(v) };
  }
  if (t === "string" || t === "boolean") return { type: t, value: v };
  if (t === "bigint") return { type: "bigint", unserializableValue: v + "n", description: v + "n" };
  if (t === "symbol") return { type: "symbol", description: String(v) };
  if (t === "function") return { type: "function", className: "Function", description: String(v) };
  if (byValue) {
    let s;
    try { s = JSON.stringify(v); } catch (e) { return { __fail: "Object reference chain is too long" }; }
    return s === undefined ? { type: "undefined" } : { type: "object", value: JSON.parse(s) };
  }
  let cn = "Object";
  try { cn = (v.constructor && v.constructor.name) || "Object"; } catch (e) {}
  return { type: "object", className: cn, description: cn, subtype: Array.isArray(v) ? "array" : undefined };
};
const __exc = (e) => {
  if (e instanceof Error) return { type: "object", subtype: "error", className: e.name || "Error", description: (e.name || "Error") + ": " + e.message + (e.stack ? "\n" + e.stack : "") };
  return __ser(e, true);
};
"#;

/// Script text for `Runtime.evaluate`: first as an expression (no `eval`, so a page's CSP cannot block it), and
/// when that is not one, as statements through an indirect `eval` (`arguments`: `__src`, `__aw`).
pub fn eval_body(expr: &str, by_value: bool, as_statements: bool) -> String {
    let bv = if by_value { "true" } else { "false" };
    if as_statements {
        format!(
            "{EVAL_PRELUDE}try {{ const __r = (0, eval)(__src); const __v = (__aw && __r && typeof __r.then === 'function') ? await __r : __r; return JSON.stringify({{ ok: __ser(__v, {bv}) }}); }} catch (e) {{ return JSON.stringify({{ thrown: __exc(e) }}); }}"
        )
    } else {
        format!(
            "{EVAL_PRELUDE}try {{ const __v = await (async () => (\n{expr}\n))(); return JSON.stringify({{ ok: __ser(__v, {bv}) }}); }} catch (e) {{ return JSON.stringify({{ thrown: __exc(e) }}); }}"
        )
    }
}

/// The JSON text the script above returned -> the result of `Runtime.evaluate`.
pub fn eval_result(text: &str) -> Result<Value, CdpErr> {
    let v: Value = serde_json::from_str(text).map_err(|_| err(-32000, "Could not read the result of the script"))?;
    if v.get("restricted").is_some() {
        return Err(err(-32000, "Cannot access contents of this page."));
    }
    if let Some(t) = v.get("thrown") {
        return Ok(json!({
            "result": t,
            "exceptionDetails": { "exceptionId": 1, "text": "Uncaught", "lineNumber": 0, "columnNumber": 0, "exception": t }
        }));
    }
    let ok = v.get("ok").cloned().unwrap_or(Value::Null);
    if let Some(m) = ok.get("__fail").and_then(Value::as_str) {
        return Err(err(-32000, m));
    }
    Ok(json!({ "result": ok }))
}

// ------------------------------------------------------------------ runtime state

enum Done {
    Alert(RcBlock<dyn Fn()>),
    Confirm(RcBlock<dyn Fn(Bool)>),
    Prompt(RcBlock<dyn Fn(*mut NSString)>),
}

struct Dialog {
    done: Done,
}

struct Att {
    tab: Weak<HushTab>,
    /// The extension's id for the tab.
    ext_tab: i64,
    port: u64,
    wv: usize,
    /// The web process last seen (0: none yet).
    pid: Cell<i32>,
    page: bool,
    pressed: Cell<bool>,
    typed: Cell<bool>,
    dialog: RefCell<Option<Dialog>>,
}

struct PortEnt {
    port: Retained<WKWebExtensionMessagePort>,
    /// The extension's folder name, and the host of its own pages.
    ext: String,
    own: String,
    /// extension tab id -> Hush tab id
    tabs: HashMap<i64, u64>,
}

thread_local! {
    static PORTS: RefCell<HashMap<u64, PortEnt>> = RefCell::new(HashMap::new());
    static ATT: RefCell<HashMap<u64, Att>> = RefCell::new(HashMap::new());
    static NEXT_PORT: Cell<u64> = const { Cell::new(1) };
    static TIMER: RefCell<Option<Retained<NSTimer>>> = const { RefCell::new(None) };
}

fn dev() -> bool {
    std::env::var("HUSH_DEV_SCRIPT").is_ok()
}

fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("main thread")
}

pub fn attached_count() -> usize {
    ATT.with(|a| a.borrow().len())
}

fn send(port: u64, v: &Value) {
    let Some(p) = PORTS.with(|p| p.borrow().get(&port).map(|e| e.port.clone())) else { return };
    let Some(obj) = serde_json::to_vec(v).ok().and_then(|b| crate::nativemsg::json_to_object(&b)) else { return };
    unsafe { p.sendMessage_completionHandler(Some(&obj), None) };
}

fn reply(port: u64, id: &Value, r: Result<Value, CdpErr>) {
    let m = match r {
        Ok(result) => json!({ "id": id, "ok": true, "result": result }),
        Err(e) => json!({ "id": id, "ok": false, "error": json!({ "code": e.code, "message": e.message }).to_string() }),
    };
    send(port, &m);
}

fn emit(port: u64, tab: i64, method: &str, params: Value) {
    send(port, &json!({ "ev": "event", "tabId": tab, "method": method, "params": params }));
}

/// `runtime.connectNative("hush.debugger")` from extension `ext` (whose pages are at `own`), which declares `debugger`.
pub fn connect(port: &WKWebExtensionMessagePort, ext: &str, own: &str, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
    let id = NEXT_PORT.with(|n| { let v = n.get(); n.set(v + 1); v });
    let on_message = RcBlock::new(move |msg: *mut AnyObject, _e: *mut NSError| {
        let Some(v) = (unsafe { msg.as_ref() }).and_then(crate::nativemsg::object_to_json).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return };
        handle(id, &v);
    });
    let on_disconnect = RcBlock::new(move |_e: *mut NSError| drop_port(id));
    unsafe {
        port.setMessageHandler(Some(&on_message));
        port.setDisconnectHandler(Some(&on_disconnect));
    }
    PORTS.with(|p| p.borrow_mut().insert(id, PortEnt { port: port.retain(), ext: ext.to_string(), own: own.to_ascii_lowercase(), tabs: HashMap::new() }));
    done.call((std::ptr::null_mut(),));
}

/// Ends the connections of an extension that is being unloaded (its attachments with them).
pub fn cancel_for(ext: &str) {
    let ports: Vec<(u64, Retained<WKWebExtensionMessagePort>)> =
        PORTS.with(|p| p.borrow().iter().filter(|(_, e)| e.ext == ext).map(|(k, e)| (*k, e.port.clone())).collect());
    for (id, port) in ports {
        drop_port(id);
        unsafe { port.disconnect() };
    }
}

/// Pages no debugger may read or drive, as Chrome keeps it off chrome:// pages and other extensions' pages:
/// Hush's own `hush://` pages (their main world reaches the browser's message bridge) and any extension page but
/// the debugging extension's own (`own`, its host).
pub fn restricted(url: &str, own: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    match u.scheme() {
        "hush" => true,
        "webkit-extension" | "safari-web-extension" | "chrome-extension" => !u.host_str().is_some_and(|h| h.eq_ignore_ascii_case(own)),
        _ => false,
    }
}

/// The same test, run by the page itself as `Runtime.evaluate`'s first statement: the web view's URL can already
/// name the next page while the current one is still there.
fn restricted_guard(own: &str) -> String {
    let own = serde_json::to_string(own).unwrap_or_else(|_| "\"\"".into());
    format!("if (location.protocol === 'hush:' || (/^(webkit|safari-web|chrome)-extension:$/.test(location.protocol) && location.host.toLowerCase() !== {own})) return JSON.stringify({{ restricted: true }});\n")
}

fn drop_port(id: u64) {
    let owned: Vec<u64> = ATT.with(|a| a.borrow().iter().filter(|(_, x)| x.port == id).map(|(k, _)| *k).collect());
    for t in owned {
        release(t, None);
    }
    PORTS.with(|p| p.borrow_mut().remove(&id));
}

fn handle(port: u64, m: &Value) {
    let id = m.get("id").cloned().unwrap_or(Value::Null);
    let Some(tab) = m.get("tabId").and_then(Value::as_i64) else { return reply(port, &id, Err(bad_params("tabId"))) };
    match m.get("op").and_then(Value::as_str) {
        Some("attach") => {
            let h = m.get("hint");
            let hint = Hint {
                index: h.and_then(|h| h.get("index")).and_then(Value::as_u64).map(|n| n as usize),
                url: h.and_then(|h| h.get("url")).and_then(Value::as_str).map(String::from),
                title: h.and_then(|h| h.get("title")).and_then(Value::as_str).map(String::from),
                active: h.and_then(|h| h.get("active")).and_then(Value::as_bool),
                window: h.and_then(|h| h.get("window")).and_then(Value::as_i64).filter(|n| *n >= 0).map(|n| n as usize),
            };
            reply(port, &id, attach(port, tab, &hint).map(|_| json!({})));
        }
        Some("detach") => {
            let hid = PORTS.with(|p| p.borrow().get(&port).and_then(|e| e.tabs.get(&tab).copied()));
            if let Some(h) = hid {
                release(h, None);
            }
            reply(port, &id, Ok(json!({})));
        }
        Some("cmd") => {
            let method = m.get("method").and_then(Value::as_str).unwrap_or("").to_string();
            let params = m.get("params").cloned().unwrap_or_else(|| json!({}));
            let Some(hid) = PORTS.with(|p| p.borrow().get(&port).and_then(|e| e.tabs.get(&tab).copied())) else {
                return reply(port, &id, Err(err(-32000, format!("Debugger is not attached to the tab with id: {tab}."))));
            };
            let Some((t, wv)) = ATT.with(|a| a.borrow().get(&hid).and_then(|x| x.tab.load()).and_then(|t| t.webview().map(|w| (t, w)))) else {
                release(hid, Some("target_closed"));
                return reply(port, &id, Err(err(-32000, "Cannot access the tab: it was closed.")));
            };
            if dev() { eprintln!("hush: cdp tab {tab} {method}"); }
            let own = PORTS.with(|p| p.borrow().get(&port).map(|e| e.own.clone())).unwrap_or_default();
            let url = url_of(&wv);
            if restricted(&url, &own) && (matches!(method.as_str(), "Runtime.evaluate" | "Page.captureScreenshot") || method.starts_with("Input.")) {
                return reply(port, &id, Err(err(-32000, format!("Cannot access contents of url \"{url}\"."))));
            }
            run(hid, t, wv, &own, &method, params, Box::new(move |r| reply(port, &id, r)));
        }
        _ => reply(port, &id, Err(err(-32601, "unknown operation"))),
    }
}

/// Hush's tabs, in the window order extensions see (`windows.getAll()`: the private windows left out, the front
/// window first, as `ext.rs`'s `openWindowsForExtensionContext` lists them), so that `Hint::window` means the same.
fn candidates() -> (Vec<Cand>, Vec<Retained<HushTab>>) {
    let (mut cands, mut tabs) = (Vec::new(), Vec::new());
    let mut wins: Vec<_> = crate::app::windows().into_iter().filter(|w| !w.is_private()).collect();
    if let Some(f) = crate::app::front_window() {
        wins.sort_by_key(|w| !std::ptr::eq(&**w, &*f));
    }
    for (wi, w) in wins.iter().enumerate() {
        let active = w.active_tab();
        for (ti, t) in w.tabs().into_iter().enumerate() {
            cands.push(Cand { window: wi, index: ti, url: t.url(), title: t.title(), active: active.as_ref().is_some_and(|a| std::ptr::eq(&**a, &*t)) });
            tabs.push(t);
        }
    }
    (cands, tabs)
}

fn web_pid(wv: &WKWebView) -> i32 {
    if wv.respondsToSelector(sel!(_webProcessIdentifier)) {
        unsafe { msg_send![wv, _webProcessIdentifier] }
    } else {
        0
    }
}

fn attach(port: u64, ext_tab: i64, hint: &Hint) -> Result<(), CdpErr> {
    let Some(own) = PORTS.with(|p| p.borrow().get(&port).map(|e| (!e.tabs.contains_key(&ext_tab)).then(|| e.own.clone()))) else {
        return Err(err(-32000, "The debugger connection closed."));
    };
    let Some(own) = own else { return Err(err(-32000, format!("Another debugger is already attached to the tab with id: {ext_tab}."))) };
    let (cands, tabs) = candidates();
    let i = pick(&cands, hint).map_err(|e| match e {
        PickError::NotFound => err(-32000, format!("No tab with id: {ext_tab}.")),
        PickError::Ambiguous => err(-32000, format!("Cannot attach to the tab with id: {ext_tab}: several tabs look the same to Hush.")),
    })?;
    let tab = &tabs[i];
    if restricted(&tab.url(), &own) {
        return Err(err(-32000, format!("Cannot access contents of url \"{}\".", tab.url())));
    }
    let hid = tab.ivars().id;
    if ATT.with(|a| a.borrow().contains_key(&hid)) {
        return Err(err(-32000, format!("Another debugger is already attached to the tab with id: {ext_tab}.")));
    }
    if attached_count() >= MAX_ATTACHED {
        return Err(err(-32000, "Too many tabs are being debugged at once."));
    }
    let Some(wv) = tab.webview() else { return Err(err(-32000, format!("Cannot attach to the tab with id: {ext_tab}: it is not loaded."))) };
    ATT.with(|a| {
        a.borrow_mut().insert(hid, Att {
            tab: Weak::new(tab),
            ext_tab,
            port,
            wv: Retained::as_ptr(&wv) as usize,
            pid: Cell::new(web_pid(&wv)),
            page: false,
            pressed: Cell::new(false),
            typed: Cell::new(false),
            dialog: RefCell::new(None),
        })
    });
    PORTS.with(|p| p.borrow_mut().get_mut(&port).map(|e| e.tabs.insert(ext_tab, hid)));
    start_timer();
    if dev() { eprintln!("hush: cdp attached tab {ext_tab} (hush tab {hid})"); }
    Ok(())
}

/// Ends an attachment. With `reason`, tells the extension (`debugger.onDetach`).
fn release(hid: u64, reason: Option<&str>) {
    let Some(att) = ATT.with(|a| a.borrow_mut().remove(&hid)) else { return };
    // A dialog nobody answered: let the page go on.
    if let Some(d) = att.dialog.borrow_mut().take() {
        match d.done {
            Done::Alert(f) => f.call(()),
            Done::Confirm(f) => f.call((Bool::NO,)),
            Done::Prompt(f) => f.call((std::ptr::null_mut(),)),
        }
    }
    PORTS.with(|p| p.borrow_mut().get_mut(&att.port).map(|e| e.tabs.remove(&att.ext_tab)));
    if let Some(r) = reason {
        send(att.port, &json!({ "ev": "detach", "tabId": att.ext_tab, "reason": r }));
    }
    if ATT.with(|a| a.borrow().is_empty()) {
        if let Some(t) = TIMER.with(|t| t.borrow_mut().take()) {
            t.invalidate();
        }
    }
    if dev() { eprintln!("hush: cdp detached tab {} ({:?})", att.ext_tab, reason); }
}

fn start_timer() {
    if TIMER.with(|t| t.borrow().is_some()) {
        return;
    }
    let block = RcBlock::new(|_t: std::ptr::NonNull<NSTimer>| sweep());
    let t = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0, true, &block) };
    TIMER.with(|x| *x.borrow_mut() = Some(t));
}

/// Detaches what is gone: a closed or discarded tab, or one whose web process went away (a crash). A new web
/// process alone (WebKit swaps processes on cross-site navigations) keeps the debugger attached, as in Chrome.
fn sweep() {
    let gone: Vec<u64> = ATT.with(|a| {
        a.borrow().iter().filter(|(_, x)| {
            let Some(t) = x.tab.load() else { return true };
            let in_window = t.window().is_some_and(|w| w.index_of(&t).is_some());
            let Some(wv) = t.webview() else { return true };
            let pid = web_pid(&wv);
            let crashed = pid == 0 && x.pid.get() != 0;
            if pid != 0 { x.pid.set(pid); }
            !in_window || Retained::as_ptr(&wv) as usize != x.wv || crashed
        }).map(|(k, _)| *k).collect()
    });
    for h in gone {
        release(h, Some("target_closed"));
    }
}

// ------------------------------------------------------------------ dialogs (called from the web view's UI delegate)

fn attached_for(wv: &WKWebView) -> Option<u64> {
    let p = wv as *const WKWebView as usize;
    ATT.with(|a| a.borrow().iter().find(|(_, x)| x.wv == p && x.page && x.dialog.borrow().is_none()).map(|(k, _)| *k))
}

fn open_dialog(hid: u64, kind: &str, msg: &str, default: &str, url: &str, done: Done) {
    let Some((port, tab)) = ATT.with(|a| a.borrow().get(&hid).map(|x| {
        *x.dialog.borrow_mut() = Some(Dialog { done });
        (x.port, x.ext_tab)
    })) else { return };
    emit(port, tab, "Page.javascriptDialogOpening", json!({ "url": url, "message": msg, "type": kind, "hasBrowserHandler": true, "defaultPrompt": default }));
}

fn url_of(wv: &WKWebView) -> String {
    unsafe { wv.URL() }.and_then(|u| u.absoluteString()).map(|s| s.to_string()).unwrap_or_default()
}

/// `alert()` on a page a debugger watches (`Page.enable`d): held for `Page.handleJavaScriptDialog` instead of shown.
pub fn intercept_alert(wv: &WKWebView, msg: &str, done: &block2::DynBlock<dyn Fn()>) -> bool {
    let Some(h) = attached_for(wv) else { return false };
    open_dialog(h, "alert", msg, "", &url_of(wv), Done::Alert(done.copy()));
    true
}

pub fn intercept_confirm(wv: &WKWebView, msg: &str, done: &block2::DynBlock<dyn Fn(Bool)>) -> bool {
    let Some(h) = attached_for(wv) else { return false };
    open_dialog(h, "confirm", msg, "", &url_of(wv), Done::Confirm(done.copy()));
    true
}

pub fn intercept_prompt(wv: &WKWebView, msg: &str, default: &str, done: &block2::DynBlock<dyn Fn(*mut NSString)>) -> bool {
    let Some(h) = attached_for(wv) else { return false };
    open_dialog(h, "prompt", msg, default, &url_of(wv), Done::Prompt(done.copy()));
    true
}

fn handle_dialog(hid: u64, p: &Value) -> Result<Value, CdpErr> {
    let accept = p.get("accept").and_then(Value::as_bool).ok_or_else(|| bad_params("'accept'"))?;
    let text = p.get("promptText").and_then(Value::as_str).unwrap_or("").to_string();
    let Some((d, port, tab)) = ATT.with(|a| a.borrow().get(&hid).and_then(|x| x.dialog.borrow_mut().take().map(|d| (d, x.port, x.ext_tab)))) else {
        return Err(err(-32000, "No dialog is showing"));
    };
    match d.done {
        Done::Alert(f) => f.call(()),
        Done::Confirm(f) => f.call((Bool::new(accept),)),
        Done::Prompt(f) => {
            if accept {
                let s = NSString::from_str(&text);
                f.call((Retained::as_ptr(&s) as *mut NSString,));
            } else {
                f.call((std::ptr::null_mut(),));
            }
        }
    }
    emit(port, tab, "Page.javascriptDialogClosed", json!({ "result": accept, "userInput": text }));
    Ok(json!({}))
}

// ------------------------------------------------------------------ commands

type Finish = Box<dyn FnOnce(Result<Value, CdpErr>)>;

fn run(hid: u64, tab: Retained<HushTab>, wv: Retained<WKWebView>, own: &str, method: &str, p: Value, done: Finish) {
    match method {
        "Page.enable" | "Page.disable" => {
            ATT.with(|a| a.borrow_mut().get_mut(&hid).map(|x| x.page = method == "Page.enable"));
            done(Ok(json!({})))
        }
        "Runtime.enable" | "Runtime.disable" | "Runtime.runIfWaitingForDebugger" | "Page.setLifecycleEventsEnabled"
        | "Page.startScreencast" | "Page.stopScreencast" | "Page.screencastFrameAck" | "Input.cancelDragging"
        | "Page.setInterceptFileChooserDialog" | "Page.addScriptToEvaluateOnNewDocument" | "Log.enable" | "Log.disable"
        | "DOM.enable" | "DOM.disable" | "Security.enable" | "Performance.enable" | "Performance.disable" => done(Ok(json!({}))),
        m if m.starts_with("Network.") => done(Ok(if m == "Network.getCookies" { json!({ "cookies": [] }) } else { json!({}) })),
        m if m.starts_with("Emulation.") => done(Ok(json!({}))),
        "Page.getFrameTree" => frame_tree(hid, &wv, done),
        "Page.bringToFront" => done(bring_to_front(&tab, &wv).map(|_| json!({}))),
        "Page.captureScreenshot" => match parse_screenshot(&p) {
            Ok(s) => screenshot(&wv, s, done),
            Err(e) => done(Err(e)),
        },
        "Runtime.evaluate" => evaluate(&wv, own, &p, done),
        "Input.dispatchMouseEvent" => match parse_mouse(&p) {
            Ok(m) => mouse(hid, &wv, m, done),
            Err(e) => done(Err(e)),
        },
        "Input.dispatchKeyEvent" => match parse_key(&p).and_then(|k| key(hid, &wv, k)) {
            Ok(()) => settle(&wv, done),
            Err(e) => done(Err(e)),
        },
        "Input.insertText" => match p.get("text").and_then(Value::as_str) {
            Some(t) => match insert_text(&wv, t) {
                Ok(()) => settle(&wv, done),
                Err(e) => done(Err(e)),
            },
            None => done(Err(bad_params("'text'"))),
        },
        "Page.handleJavaScriptDialog" => done(handle_dialog(hid, &p)),
        _ => done(Err(not_found(method))),
    }
}

fn frame_tree(hid: u64, wv: &WKWebView, done: Finish) {
    let url = url_of(wv);
    let origin = url::Url::parse(&url).ok().map(|u| u.origin().ascii_serialization()).filter(|o| o != "null").unwrap_or_default();
    let done = RefCell::new(Some(done));
    // `performance.timeOrigin` differs for every document: it makes the loader id change with each navigation.
    let block = RcBlock::new(move |res: *mut AnyObject, _e: *mut NSError| {
        let loader = unsafe { res.as_ref() }.and_then(|o| o.downcast_ref::<NSString>()).map(|s| s.to_string()).unwrap_or_else(|| "0".into());
        if let Some(d) = done.borrow_mut().take() {
            d(Ok(json!({ "frameTree": { "frame": {
                "id": format!("hush-frame-{hid}"), "loaderId": loader, "url": url, "domainAndRegistry": "",
                "securityOrigin": origin, "mimeType": "text/html", "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated", "gatedAPIFeatures": []
            } } })));
        }
    });
    unsafe { wv.evaluateJavaScript_completionHandler(&NSString::from_str("String(performance.timeOrigin)"), Some(&block)) };
}

fn bring_to_front(tab: &HushTab, wv: &WKWebView) -> Result<(), CdpErr> {
    let Some(w) = tab.window() else { return Err(err(-32000, "The tab has no window.")) };
    let Some(i) = w.index_of(tab) else { return Err(err(-32000, "The tab was closed.")) };
    w.activate(i);
    if let Some(win) = wv.window() {
        win.makeKeyAndOrderFront(None);
    }
    Ok(())
}

fn screenshot(wv: &WKWebView, s: Shot, done: Finish) {
    let zoom = unsafe { wv.pageZoom() };
    let zoom = if zoom > 0.0 { zoom } else { 1.0 };
    let cfg = unsafe { WKSnapshotConfiguration::new(mtm()) };
    let backing = wv.window().map(|w| w.backingScaleFactor()).unwrap_or(2.0).max(1.0);
    let bounds = wv.bounds();
    // One pixel of the picture per CSS pixel (times the clip's scale): snapshotWidth is in points, and a point is
    // `backing` pixels on screen.
    let (css_w, rect) = match &s.clip {
        Some(c) => (c.width, Some(CGRect::new(CGPoint::new(c.x * zoom, c.y * zoom), CGSize::new(c.width * zoom, c.height * zoom)))),
        None => (bounds.size.width / zoom, None),
    };
    let scale = s.clip.as_ref().map_or(1.0, |c| c.scale);
    unsafe {
        if let Some(r) = rect {
            cfg.setRect(r);
        }
        cfg.setSnapshotWidth(Some(&NSNumber::new_f64(css_w * scale / backing)));
    }
    let done = RefCell::new(Some(done));
    let block = RcBlock::new(move |img: *mut NSImage, e: *mut NSError| {
        let Some(d) = done.borrow_mut().take() else { return };
        let Some(img) = (unsafe { img.as_ref() }) else {
            let m = unsafe { e.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_else(|| "no image".into());
            return d(Err(err(-32000, format!("Failed to capture screenshot: {m}"))));
        };
        match encode(img, &s) {
            Some(b) => d(Ok(json!({ "data": base64(&b) }))),
            None => d(Err(err(-32000, "Failed to encode the screenshot"))),
        }
    });
    unsafe { wv.takeSnapshotWithConfiguration_completionHandler(Some(&cfg), &block) };
}

fn encode(img: &NSImage, s: &Shot) -> Option<Vec<u8>> {
    let tiff = img.TIFFRepresentation()?;
    let rep = NSBitmapImageRep::imageRepWithData(&tiff)?;
    let (ty, props): (NSBitmapImageFileType, Retained<NSDictionary<_, AnyObject>>) = if s.jpeg {
        let q = NSNumber::new_f64(s.quality / 100.0);
        let q: &AnyObject = &q;
        (NSBitmapImageFileType::JPEG, NSDictionary::from_slices(&[unsafe { NSImageCompressionFactor }], &[q]))
    } else {
        (NSBitmapImageFileType::PNG, NSDictionary::new())
    };
    let data: Retained<NSData> = unsafe { rep.representationUsingType_properties(ty, &props) }?;
    Some(data.to_vec())
}

/// The page's Content-Security-Policy refused the `eval` (the script text, as `eval_body` returned it).
pub fn is_csp_eval_block(text: &str) -> bool {
    serde_json::from_str::<Value>(text).ok().is_some_and(|v| {
        let t = &v["thrown"];
        t["className"] == "EvalError" && t["description"].as_str().is_some_and(|d| d.contains("Content Security Policy"))
    })
}

fn evaluate(wv: &WKWebView, own: &str, p: &Value, done: Finish) {
    let Some(expr) = p.get("expression").and_then(Value::as_str) else { return done(Err(bad_params("'expression'"))) };
    let by_value = p.get("returnByValue").and_then(Value::as_bool).unwrap_or(false);
    let await_promise = p.get("awaitPromise").and_then(Value::as_bool).unwrap_or(false);
    let expr = expr.to_string();
    let guard = restricted_guard(own);
    let done = RefCell::new(Some(done));
    let finish = std::rc::Rc::new(move |text: Result<String, String>| {
        if let Some(d) = done.borrow_mut().take() {
            d(match text {
                Ok(t) => eval_result(&t),
                Err(m) => Err(err(-32000, m)),
            });
        }
    });
    // Statements, the way a console runs them: through `eval`. A strict page refuses that, and then the script runs
    // in a world of its own instead (it sees the DOM, but not the page's own variables, nor Hush's scripts).
    let run_stmts = {
        let (wv, expr, finish, guard) = (wv.retain(), expr.clone(), finish.clone(), guard.clone());
        move || {
            let args = |expr: &str| -> Retained<NSDictionary<NSString, AnyObject>> {
                let src = NSString::from_str(expr);
                let aw = NSNumber::new_bool(await_promise);
                let (s, a): (&AnyObject, &AnyObject) = (&src, &aw);
                NSDictionary::from_slices(&[&*NSString::from_str("__src"), &*NSString::from_str("__aw")], &[s, a])
            };
            let body = format!("{guard}{}", eval_body(&expr, by_value, true));
            let (wv2, a2, body2, finish2) = (wv.clone(), args(&expr), body.clone(), finish.clone());
            call_async(&wv, &body, Some(&args(&expr)), false, move |r| match r {
                Ok(t) if is_csp_eval_block(&t) => call_async(&wv2, &body2, Some(&a2), true, move |r| finish2(r.map_err(|e| e.1))),
                r => finish(r.map_err(|e| e.1)),
            });
        }
    };
    let (finish2, wv2) = (finish.clone(), wv.retain());
    call_async(&wv2, &format!("{guard}{}", eval_body(&expr, by_value, false)), None, false, move |r| match r {
        Ok(t) => finish2(Ok(t)),
        // Not an expression (a script, or a `{ ... }` block).
        Err((true, _)) => run_stmts(),
        Err((false, m)) => finish2(Err(m)),
    });
}

/// Runs `body` as an async function in the page world (or, `client`, in `hush-cdp`: a world only these scripts use,
/// not the default client world, where Hush's own scripts run). The callback gets the string it
/// returned, or `(was a JavaScript exception, message)`: with our own try/catch around it, one means the script
/// did not parse.
fn call_async(wv: &WKWebView, body: &str, args: Option<&NSDictionary<NSString, AnyObject>>, client: bool, f: impl FnOnce(Result<String, (bool, String)>) + 'static) {
    let f = RefCell::new(Some(f));
    let block = RcBlock::new(move |res: *mut AnyObject, e: *mut NSError| {
        let Some(f) = f.borrow_mut().take() else { return };
        if let Some(e) = unsafe { e.as_ref() } {
            let info = e.userInfo();
            let js_msg = info.objectForKey(&NSString::from_str("WKJavaScriptExceptionMessage")).and_then(|o| o.downcast::<NSString>().ok()).map(|s| s.to_string());
            return f(Err(match js_msg {
                Some(m) => (true, m),
                None => (false, "Execution context was destroyed.".into()),
            }));
        }
        match unsafe { res.as_ref() }.and_then(|o| o.downcast_ref::<NSString>()).map(|s| s.to_string()) {
            Some(s) => f(Ok(s)),
            None => f(Err((false, "The script returned nothing.".into()))),
        }
    });
    unsafe {
        let world = if client { WKContentWorld::worldWithName(&NSString::from_str("hush-cdp"), mtm()) } else { WKContentWorld::pageWorld(mtm()) };
        wv.callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(&NSString::from_str(body), args, None, &world, Some(&block));
    }
}

// ------------------------------------------------------------------ input

fn now() -> f64 {
    NSProcessInfo::processInfo().systemUptime()
}

fn focus(wv: &WKWebView) {
    if let Some(w) = wv.window() {
        let wv_ptr = wv as *const WKWebView as *const AnyObject;
        let current = w.firstResponder().map(|r| Retained::as_ptr(&r) as *const AnyObject);
        if current != Some(wv_ptr) {
            w.makeFirstResponder(Some(wv));
        }
    }
}

fn visible_window(wv: &WKWebView) -> Result<isize, CdpErr> {
    wv.window().map(|w| w.windowNumber()).ok_or_else(|| err(-32000, "The tab is not showing. Bring it to the front first."))
}

fn mouse(hid: u64, wv: &WKWebView, m: Mouse, done: Finish) {
    let win = match visible_window(wv) {
        Ok(n) => n,
        Err(e) => return done(Err(e)),
    };
    let zoom = unsafe { wv.pageZoom() };
    let (vx, vy) = css_to_view(m.x, m.y, zoom, wv.bounds().size.height, wv.isFlipped());
    let loc = wv.convertPoint_toView(CGPoint::new(vx, vy), None);
    let flags = NSEventModifierFlags(mod_flags(m.modifiers));
    let pressed = ATT.with(|a| a.borrow().get(&hid).map(|x| x.pressed.get())).unwrap_or(false);
    // Wheel and right-click have no safe native route (a native context menu would block the app), so the page
    // gets script-made events for those.
    if m.kind == MouseKind::Wheel && native_wheel(wv, loc, &m) {
        return settle(wv, done);
    }
    if m.kind == MouseKind::Wheel || m.button == Button::Right {
        return script_pointer(wv, &m, done);
    }
    let ev = |ty: NSEventType, clicks: i64| {
        NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
            ty, loc, flags, now(), win, None, 0, clicks as isize, if matches!(ty, NSEventType::LeftMouseUp | NSEventType::OtherMouseUp | NSEventType::MouseMoved) { 0.0 } else { 1.0 },
        )
    };
    let result = match (m.kind, m.button) {
        (MouseKind::Pressed, b) => {
            focus(wv);
            let (down, other) = if b == Button::Middle { (NSEventType::OtherMouseDown, true) } else { (NSEventType::LeftMouseDown, false) };
            ATT.with(|a| a.borrow().get(&hid).map(|x| x.pressed.set(true)));
            ev(down, m.clicks.max(1)).map(|e| if other { wv.otherMouseDown(&e) } else { wv.mouseDown(&e) })
        }
        (MouseKind::Released, b) => {
            let (up, other) = if b == Button::Middle { (NSEventType::OtherMouseUp, true) } else { (NSEventType::LeftMouseUp, false) };
            ATT.with(|a| a.borrow().get(&hid).map(|x| x.pressed.set(false)));
            ev(up, m.clicks.max(1)).map(|e| if other { wv.otherMouseUp(&e) } else { wv.mouseUp(&e) })
        }
        (MouseKind::Moved, _) if pressed => ev(NSEventType::LeftMouseDragged, 1).map(|e| wv.mouseDragged(&e)),
        _ => ev(NSEventType::MouseMoved, 0).map(|e| wv.mouseMoved(&e)),
    };
    match result {
        Some(()) => settle(wv, done),
        None => done(Err(err(-32000, "Could not create the mouse event."))),
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventCreateScrollWheelEvent2(source: *const std::ffi::c_void, units: u32, wheel_count: u32, w1: i32, w2: i32, w3: i32) -> *mut std::ffi::c_void;
    fn CGEventSetLocation(e: *mut std::ffi::c_void, p: CGPoint);
}
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(p: *const std::ffi::c_void);
}

/// A real scroll-wheel event (pixels) at `loc` (window coordinates). AppKit gives an event made from a CGEvent no
/// window, so its `locationInWindow` is its screen position; WebKit reads that as a window point, so the event is
/// made at the screen point that reads as `loc`. False if it did not come out that way.
fn native_wheel(wv: &WKWebView, loc: CGPoint, m: &Mouse) -> bool {
    let Some(main) = objc2_app_kit::NSScreen::screens(mtm()).firstObject() else { return false };
    let top_left = CGPoint::new(loc.x, main.frame().size.height - loc.y);
    let ev: Option<Retained<NSEvent>> = unsafe {
        let cg = CGEventCreateScrollWheelEvent2(std::ptr::null(), 0, 2, (-m.dy).round() as i32, (-m.dx).round() as i32, 0);
        if cg.is_null() {
            return false;
        }
        CGEventSetLocation(cg, top_left);
        let ev = msg_send![objc2::class!(NSEvent), eventWithCGEvent: cg];
        CFRelease(cg);
        ev
    };
    let Some(ev) = ev else { return false };
    let at = ev.locationInWindow();
    if (at.x - loc.x).abs() > 1.0 || (at.y - loc.y).abs() > 1.0 {
        return false;
    }
    wv.scrollWheel(&ev);
    true
}

/// Wheel scrolling and right-clicks as script events at the point: a `wheel` / `contextmenu` event is
/// dispatched, and if the page lets it through, the nearest scrollable element scrolls.
fn script_pointer(wv: &WKWebView, m: &Mouse, done: Finish) {
    let js = if m.kind == MouseKind::Wheel {
        format!(
            "(()=>{{const x={x},y={y},dx={dx},dy={dy};let el=document.elementFromPoint(x,y)||document.documentElement;const ev=new WheelEvent('wheel',{{clientX:x,clientY:y,deltaX:dx,deltaY:dy,bubbles:true,cancelable:true,view:window}});if(!el.dispatchEvent(ev))return 0;while(el&&el!==document.documentElement&&el!==document.body){{const s=getComputedStyle(el);const sy=/(auto|scroll)/.test(s.overflowY)&&el.scrollHeight>el.clientHeight;const sx=/(auto|scroll)/.test(s.overflowX)&&el.scrollWidth>el.clientWidth;if((dy&&sy)||(dx&&sx)){{el.scrollBy(dx,dy);return 1}}el=el.parentElement}}window.scrollBy(dx,dy);return 1}})()",
            x = m.x, y = m.y, dx = m.dx, dy = m.dy
        )
    } else {
        format!(
            "(()=>{{const x={x},y={y};const el=document.elementFromPoint(x,y)||document.documentElement;for(const t of ['mousedown','mouseup','contextmenu'])el.dispatchEvent(new MouseEvent(t,{{clientX:x,clientY:y,button:2,buttons:t==='mouseup'?0:2,bubbles:true,cancelable:true,view:window}}));return 1}})()",
            x = m.x, y = m.y
        )
    };
    // Right button: act on release only, so a press/release pair is one right-click.
    if m.button == Button::Right && m.kind != MouseKind::Released {
        return done(Ok(json!({})));
    }
    let done = RefCell::new(Some(done));
    let block = RcBlock::new(move |_r: *mut AnyObject, _e: *mut NSError| {
        if let Some(d) = done.borrow_mut().take() {
            d(Ok(json!({})));
        }
    });
    unsafe { wv.evaluateJavaScript_completionHandler(&NSString::from_str(&js), Some(&block)) };
}

/// Answers once the web process has handled the event just delivered. AppKit hands key events on a turn later,
/// and the web process takes them in its own time, so the answer waits a turn of the run loop and then for a
/// round trip to the page (which queues behind the event): commands sent after it see its effect, in order.
fn settle(wv: &WKWebView, done: Finish) {
    let wv = wv.retain();
    let done = RefCell::new(Some(done));
    let block = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
        let Some(d) = done.borrow_mut().take() else { return };
        let d = RefCell::new(Some(d));
        let ack = RcBlock::new(move |_r: *mut AnyObject, _e: *mut NSError| {
            if let Some(d) = d.borrow_mut().take() {
                d(Ok(json!({})));
            }
        });
        unsafe { wv.evaluateJavaScript_completionHandler(&NSString::from_str("0"), Some(&ack)) };
    });
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.02, false, &block) };
}

fn send_action(wv: &WKWebView, name: &str) {
    let sel = objc2::runtime::Sel::register(&std::ffi::CString::new(name).unwrap());
    unsafe { NSApplication::sharedApplication(mtm()).sendAction_to_from(sel, Some(wv), None) };
}

fn key(hid: u64, wv: &WKWebView, k: Key) -> Result<(), CdpErr> {
    let win = visible_window(wv)?;
    if is_modifier_key(&k.key) {
        return Ok(());
    }
    focus(wv);
    let down = matches!(k.kind, KeyKind::Down | KeyKind::RawDown);
    // Editing shortcuts are menu commands in AppKit, not key events.
    if down {
        let mut acted = false;
        for c in &k.commands {
            if let Some(a) = command_action(c) {
                send_action(wv, a);
                acted = true;
            }
        }
        if !acted {
            if let Some(a) = shortcut_action(&k.key, k.modifiers) {
                send_action(wv, a);
                acted = true;
            }
        }
        if acted {
            return Ok(());
        }
    }
    if k.kind == KeyKind::Char {
        let had = ATT.with(|a| a.borrow().get(&hid).map(|x| x.typed.replace(false))).unwrap_or(false);
        return if had || k.text.is_empty() { Ok(()) } else { insert_text(wv, &k.text) };
    }
    let special = special_chars(&k.key);
    let printable = k.key.chars().count() == 1;
    let text = if !k.text.is_empty() {
        k.text.clone()
    } else if let Some(s) = special {
        s.to_string()
    } else if printable && k.modifiers & 6 == 0 {
        k.key.clone()
    } else {
        String::new()
    };
    let chars = if text.is_empty() && printable { k.key.clone() } else { text.clone() };
    let code = key_code(&k.code).or_else(|| if printable { key_code(&format!("Key{}", k.key.to_uppercase())) } else { None }).unwrap_or(0);
    let flags = NSEventModifierFlags(mod_flags(k.modifiers));
    let ty = if k.kind == KeyKind::Up { NSEventType::KeyUp } else { NSEventType::KeyDown };
    let (s, u) = (NSString::from_str(&chars), NSString::from_str(&if printable { k.key.to_lowercase() } else { chars.clone() }));
    let Some(ev) = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        ty, CGPoint::new(0.0, 0.0), flags, now(), win, None, &s, &u, k.repeat, code,
    ) else { return Err(err(-32000, "Could not create the key event.")) };
    if k.kind == KeyKind::Up {
        // A keyDown that typed its text and had no `char` after it must not swallow a later `char`.
        ATT.with(|a| a.borrow().get(&hid).map(|x| x.typed.set(false)));
        wv.keyUp(&ev);
    } else {
        if !text.is_empty() && special.is_none() {
            ATT.with(|a| a.borrow().get(&hid).map(|x| x.typed.set(true)));
        }
        wv.keyDown(&ev);
    }
    Ok(())
}

fn insert_text(wv: &WKWebView, text: &str) -> Result<(), CdpErr> {
    focus(wv);
    let sel = sel!(insertText:replacementRange:);
    if wv.respondsToSelector(sel) {
        let s = NSString::from_str(text);
        // NSNotFound: replace nothing, insert at the caret.
        let range = objc2_foundation::NSRange { location: isize::MAX as usize, length: 0 };
        unsafe { let _: () = msg_send![wv, insertText: &*s, replacementRange: range]; }
        return Ok(());
    }
    let lit = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    unsafe { wv.evaluateJavaScript_completionHandler(&NSString::from_str(&format!("document.execCommand('insertText',false,{lit})")), None) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(window: usize, index: usize, url: &str, active: bool) -> Cand {
        Cand { window, index, url: url.into(), title: format!("t{index}"), active }
    }

    #[test]
    fn pick_by_index_and_url() {
        let cs = vec![cand(0, 0, "https://a/", true), cand(0, 1, "https://b/", false), cand(1, 0, "https://a/", true)];
        let h = Hint { index: Some(1), url: Some("https://b/".into()), ..Default::default() };
        assert_eq!(pick(&cs, &h), Ok(1));
        let h = Hint { index: Some(0), url: Some("https://a/".into()), window: Some(1), ..Default::default() };
        assert_eq!(pick(&cs, &h), Ok(2));
    }

    #[test]
    fn pick_refuses_a_guess() {
        let cs = vec![cand(0, 0, "https://a/", true), cand(1, 0, "https://a/", true)];
        let h = Hint { index: Some(0), url: Some("https://a/".into()), ..Default::default() };
        assert_eq!(pick(&cs, &h), Err(PickError::Ambiguous));
        let h = Hint { index: Some(5), ..Default::default() };
        assert_eq!(pick(&cs, &h), Err(PickError::NotFound));
    }

    #[test]
    fn pick_window_order_is_only_a_tie_breaker() {
        let cs = vec![cand(0, 2, "https://a/", false), cand(1, 0, "https://b/", true)];
        // WebKit listed the windows the other way round: the window position matches nothing, the rest decides.
        let h = Hint { index: Some(2), url: Some("https://a/".into()), window: Some(1), ..Default::default() };
        assert_eq!(pick(&cs, &h), Ok(0));
    }

    #[test]
    fn pick_without_url_permission_uses_index_and_active() {
        let cs = vec![cand(0, 0, "https://a/", true), cand(1, 0, "https://b/", false)];
        let h = Hint { index: Some(0), url: Some(String::new()), active: Some(false), ..Default::default() };
        assert_eq!(pick(&cs, &h), Ok(1));
    }

    #[test]
    fn css_to_view_maps_zoom_and_flip() {
        assert_eq!(css_to_view(100.0, 50.0, 1.0, 600.0, true), (100.0, 50.0));
        assert_eq!(css_to_view(100.0, 50.0, 1.5, 600.0, true), (150.0, 75.0));
        assert_eq!(css_to_view(100.0, 50.0, 2.0, 600.0, false), (200.0, 500.0));
        assert_eq!(css_to_view(10.0, 10.0, 0.0, 600.0, true), (10.0, 10.0));
    }

    #[test]
    fn modifiers_map_to_appkit_bits() {
        assert_eq!(mod_flags(0), 0);
        assert_eq!(mod_flags(8), 1 << 17);
        assert_eq!(mod_flags(4), 1 << 20);
        assert_eq!(mod_flags(1 | 2), (1 << 19) | (1 << 18));
    }

    #[test]
    fn mouse_params() {
        let m = parse_mouse(&json!({"type":"mousePressed","x":10.5,"y":20,"button":"left","clickCount":2,"modifiers":8})).unwrap();
        assert_eq!((m.kind, m.x, m.y, m.button, m.clicks, m.modifiers), (MouseKind::Pressed, 10.5, 20.0, Button::Left, 2, 8));
        let m = parse_mouse(&json!({"type":"mouseWheel","x":1,"y":2,"deltaX":0,"deltaY":-120})).unwrap();
        assert_eq!((m.kind, m.dy), (MouseKind::Wheel, -120.0));
        assert!(parse_mouse(&json!({"type":"mouseMoved","x":1})).is_err());
        assert!(parse_mouse(&json!({"type":"nope","x":1,"y":1})).is_err());
        assert!(parse_mouse(&json!({"type":"mouseMoved","x":1,"y":1,"button":"wide"})).is_err());
        assert_eq!(parse_mouse(&json!({"type":"mouseMoved","x":1,"y":1})).unwrap().clicks, 0);
    }

    #[test]
    fn key_params_and_codes() {
        let k = parse_key(&json!({"type":"keyDown","key":"a","code":"KeyA","text":"a","modifiers":0})).unwrap();
        assert_eq!((k.kind.clone(), k.text.as_str(), key_code(&k.code)), (KeyKind::Down, "a", Some(0)));
        assert!(parse_key(&json!({"type":"bogus"})).is_err());
        assert_eq!(key_code("Enter"), Some(36));
        assert_eq!(key_code("Nope"), None);
        assert_eq!(special_chars("ArrowLeft"), Some("\u{f702}"));
        assert_eq!(special_chars("a"), None);
        assert!(is_modifier_key("Shift") && !is_modifier_key("a"));
        assert_eq!(shortcut_action("a", 4), Some("selectAll:"));
        assert_eq!(shortcut_action("Z", 4 | 8), Some("redo:"));
        assert_eq!(shortcut_action("a", 2), None);
        assert_eq!(command_action("selectAll"), Some("selectAll:"));
        assert_eq!(command_action("deleteBackward"), None);
    }

    #[test]
    fn screenshot_params() {
        let s = parse_screenshot(&json!({})).unwrap();
        assert_eq!((s.jpeg, s.clip), (false, None));
        let s = parse_screenshot(&json!({"format":"jpeg","quality":60,"clip":{"x":1,"y":2,"width":30,"height":40,"scale":2}})).unwrap();
        assert!(s.jpeg && s.quality == 60.0);
        assert_eq!(s.clip, Some(Clip { x: 1.0, y: 2.0, width: 30.0, height: 40.0, scale: 2.0 }));
        assert!(parse_screenshot(&json!({"format":"gif"})).is_err());
        assert!(parse_screenshot(&json!({"clip":{"x":0,"y":0,"width":0,"height":5}})).is_err());
        assert!(parse_screenshot(&json!({"clip":{"x":0,"y":0}})).is_err());
    }

    #[test]
    fn base64_and_png_header() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((640, 480)));
        assert_eq!(png_size(b"not a png at all, really not one"), None);
    }

    #[test]
    fn eval_results() {
        let r = eval_result(r#"{"ok":{"type":"number","value":2,"description":"2"}}"#).unwrap();
        assert_eq!(r["result"]["value"], 2);
        assert!(r.get("exceptionDetails").is_none());
        let r = eval_result(r#"{"thrown":{"type":"string","value":"boom"}}"#).unwrap();
        assert_eq!(r["exceptionDetails"]["exception"]["value"], "boom");
        assert_eq!(r["result"]["value"], "boom");
        let e = eval_result(r#"{"ok":{"__fail":"Object reference chain is too long"}}"#).unwrap_err();
        assert_eq!(e.code, -32000);
        assert!(eval_result("not json").is_err());
    }

    #[test]
    fn eval_bodies_embed_the_expression() {
        let b = eval_body("1 + 1", true, false);
        assert!(b.contains("\n1 + 1\n") && b.contains("__ser(__v, true)"));
        let b = eval_body("ignored", false, true);
        assert!(!b.contains("ignored") && b.contains("(0, eval)(__src)") && b.contains("__ser(__v, false)"));
    }

    #[test]
    fn csp_eval_block_is_recognized() {
        let blocked = r#"{"thrown":{"type":"object","subtype":"error","className":"EvalError","description":"EvalError: Refused to evaluate a string as JavaScript because 'unsafe-eval' is not an allowed source of script in the following Content Security Policy directive"}}"#;
        assert!(is_csp_eval_block(blocked));
        assert!(!is_csp_eval_block(r#"{"thrown":{"className":"EvalError","description":"EvalError: other"}}"#));
        assert!(!is_csp_eval_block(r#"{"ok":{"type":"number","value":1}}"#));
        assert!(!is_csp_eval_block("garbage"));
    }

    #[test]
    fn hush_pages_and_other_extensions_pages_are_off_limits() {
        let own = "abcdefghijklmnopabcdefghijklmnop";
        assert!(restricted("hush://newtab", own));
        assert!(restricted("hush://search?q=x", own));
        assert!(restricted("webkit-extension://pppppppppppppppppppppppppppppppp/vault.html", own));
        assert!(restricted("webkit-extension://1c2b-3d/popup.html", own));
        assert!(!restricted(&format!("webkit-extension://{own}/sidepanel.html"), own));
        assert!(!restricted(&format!("webkit-extension://{}/x", own.to_uppercase()), own));
        for ok in ["https://example.com/", "http://127.0.0.1:8000/", "about:blank", "data:text/html,x", ""] {
            assert!(!restricted(ok, own), "{ok}");
        }
        let g = restricted_guard(own);
        assert!(g.contains("'hush:'") && g.contains(&format!("\"{own}\"")) && g.ends_with('\n'));
        assert!(eval_result(r#"{"restricted":true}"#).is_err());
    }

    #[test]
    fn errors_have_cdp_shape() {
        let e = not_found("Foo.bar");
        assert_eq!((e.code, e.message.as_str()), (-32601, "'Foo.bar' wasn't found"));
    }
}
