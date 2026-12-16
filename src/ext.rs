//! WebExtensions via WebKit's WKWebExtension API (Chrome-format MV3/MV2 extensions).

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSButton, NSControlStateValueOn, NSMenu, NSMenuItem, NSModalResponseOK, NSOpenPanel, NSPopover, NSPopoverBehavior,
    NSPopoverDelegate, NSView, NSViewController,
};
use objc2_foundation::NSRectEdge;
use objc2_foundation::{
    ns_string, MainThreadMarker, NSArray, NSDate, NSError, NSNotification, NSPoint, NSRect, NSSet, NSSize, NSString, NSURLRequest, NSUUID,
    NSURL,
};
use objc2_web_kit::{
    WKWebExtension, WKWebExtensionAction, WKWebExtensionContext, WKWebExtensionContextPermissionStatus,
    WKWebExtensionController, WKWebExtensionControllerConfiguration, WKWebExtensionControllerDelegate,
    WKWebExtensionMatchPattern, WKWebExtensionPermission, WKWebExtensionTab, WKWebExtensionTabChangedProperties,
    WKUIDelegate, WKWebExtensionTabConfiguration, WKWebExtensionWindow, WKWebExtensionWindowConfiguration, WKWebView,
};

use crate::store;
use crate::tab::HushTab;
use crate::window::HushWindow;

struct Loaded {
    id: String,
    name: String,
    ctx: Retained<WKWebExtensionContext>,
}

thread_local! {
    static CTRL: OnceCell<Retained<WKWebExtensionController>> = const { OnceCell::new() };
    static DELEGATE: OnceCell<Retained<ExtDelegate>> = const { OnceCell::new() };
    static LOADED: RefCell<Vec<Loaded>> = const { RefCell::new(Vec::new()) };
    static LAST_PROPS: RefCell<HashMap<u64, (String, String, bool)>> = RefCell::new(HashMap::new());
}

pub fn ext_dir() -> PathBuf {
    let d = store::profile_dir().join("extensions");
    std::fs::create_dir_all(&d).ok();
    d
}

pub fn controller() -> Option<Retained<WKWebExtensionController>> {
    CTRL.with(|c| c.get().cloned())
}

fn private_window(w: Option<&HushWindow>) -> bool {
    w.map(|w| w.is_private()).unwrap_or(true)
}

fn tab_obj(t: &HushTab) -> &ProtocolObject<dyn WKWebExtensionTab> {
    ProtocolObject::from_ref(t)
}

pub fn init(mtm: MainThreadMarker) {
    let id = store::settings().extension_store_id.unwrap_or_else(|| {
        let id = NSUUID::new().UUIDString().to_string();
        store::update_settings(|s| s.extension_store_id = Some(id.clone()));
        id
    });
    let uuid = NSUUID::initWithUUIDString(NSUUID::alloc(), &NSString::from_str(&id)).unwrap_or_default();
    unsafe {
        let cfg = WKWebExtensionControllerConfiguration::configurationWithIdentifier(&uuid, mtm);
        cfg.setDefaultWebsiteDataStore(Some(&crate::app::data_store()));
        // Same Safari user agent as tabs, so extensions detect a Safari/WebKit host.
        let wvc = cfg.webViewConfiguration();
        wvc.setApplicationNameForUserAgent(Some(&NSString::from_str(&std::env::var("HUSH_EXT_UA").unwrap_or_else(|_| crate::app::safari_ua_suffix()))));
        cfg.setWebViewConfiguration(Some(&wvc));
        let ctrl = WKWebExtensionController::initWithConfiguration(WKWebExtensionController::alloc(mtm), &cfg);
        let del: Retained<ExtDelegate> = msg_send![ExtDelegate::alloc(mtm), init];
        ctrl.setDelegate(Some(ProtocolObject::from_ref(&*del)));
        CTRL.with(|c| { let _ = c.set(ctrl); });
        DELEGATE.with(|d| { let _ = d.set(del); });
    }
    sync_app_extensions();
    let disabled = store::settings().disabled_extensions;
    if let Ok(rd) = std::fs::read_dir(ext_dir()) {
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().to_string();
            if e.path().join("manifest.json").exists() && !disabled.contains(&id) {
                load(&e.path(), &id);
            }
        }
    }
}

/// Safari web extensions bundled in installed Mac apps (e.g. Bitwarden.app's safari.appex) are
/// plain unpacked WebKit extensions under Contents/Resources. Copy each into the profile as
/// `appex.<App>.<plugin>` and refresh the copy when the app ships a new version.
fn sync_app_extensions() {
    let Ok(apps) = std::fs::read_dir("/Applications") else { return };
    for app in apps.flatten() {
        let Ok(plugins) = std::fs::read_dir(app.path().join("Contents/PlugIns")) else { continue };
        for p in plugins.flatten() {
            let src = p.path().join("Contents/Resources");
            let Some(ver) = manifest_version(&src) else { continue };
            let stem = |x: &Path| x.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let dst = ext_dir().join(format!("appex.{}.{}", stem(&app.path()), stem(&p.path())));
            let stamp = dst.join(".hush-src-version");
            if std::fs::read_to_string(&stamp).ok().as_deref() == Some(ver.as_str()) {
                continue;
            }
            let first = !dst.exists();
            std::fs::remove_dir_all(&dst).ok();
            if crate::import::copy_dir(&src, &dst).is_ok() {
                std::fs::write(&stamp, &ver).ok();
                // Found, not chosen: start off until enabled from the Extensions menu.
                let id = dst.file_name().unwrap().to_string_lossy().to_string();
                if first {
                    store::update_settings(|s| if !s.disabled_extensions.contains(&id) { s.disabled_extensions.push(id) });
                }
            }
        }
    }
}

fn manifest_version(dir: &Path) -> Option<String> {
    let m: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).ok()?).ok()?;
    m.get("version")?.as_str().map(String::from)
}

const COMPAT_JS: &str = include_str!("../assets/ext-compat.js");
// The `.catch` matters: a blocked log request (extension CSP `connect-src`, or no log server) rejects,
// and without it that rejection fired `unhandledrejection` below, which logged again: an endless loop
// at 100% CPU that looked like the extension itself spinning. `keepalive` lets the last message out
// when a background script throws at startup and its worker is torn down at once.
const DEV_LOG_JS: &str = r#"(() => { const send = (k, m) => { try { fetch('http://127.0.0.1:8765/' + k + '?' + encodeURIComponent(String(m).slice(0, 1500)), { keepalive: true }).catch(() => {}); } catch (e) {} };
globalThis.addEventListener('error', (e) => send('error', (e.message || e) + ' @ ' + e.filename + ':' + e.lineno));
globalThis.addEventListener('unhandledrejection', (e) => send('rejection', (e.reason && (e.reason.stack || e.reason.message)) || e.reason));
globalThis.__hushDev = (m) => send('dbg', m);
send('start', ((globalThis.chrome && chrome.runtime && chrome.runtime.id) || 'unknown') + ' ' + (globalThis.location && location.pathname)); })();
"#;

/// Route the extension's background through Hush's compat shim. Idempotent.
fn prepare(dir: &Path) {
    let mpath = dir.join("manifest.json");
    let Ok(bytes) = std::fs::read(&mpath) else { return };
    let Ok(mut m) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return };
    let dev = std::env::var("HUSH_DEV_SCRIPT").is_ok();
    let compat = if dev { format!("{DEV_LOG_JS}\n{COMPAT_JS}") } else { COMPAT_JS.to_string() };
    std::fs::write(dir.join("hush-compat.js"), &compat).ok();
    let mut changed = false;
    if let Some(bg) = m.get_mut("background").and_then(|b| b.as_object_mut()) {
        if let Some(sw) = bg.get("service_worker").and_then(|v| v.as_str()).map(String::from) {
            let orig = bg.get("_hush_sw").and_then(|v| v.as_str()).map(String::from).unwrap_or(sw.clone());
            let module = bg.get("type").and_then(|v| v.as_str()) == Some("module");
            let stamp = {
                let mut h: u64 = 0xcbf29ce484222325;
                for b in compat.bytes() { h = (h ^ b as u64).wrapping_mul(0x100000001b3); }
                format!("// hush-compat {h:016x}\n")
            };
            let wrapper = stamp + &(if module {
                format!("import '/hush-compat.js';\nimport '/{}';\n", orig.trim_start_matches('/'))
            } else {
                format!("try {{ importScripts('/hush-compat.js'); }} catch (e) {{}}\nimportScripts('/{}');\n", orig.trim_start_matches('/'))
            });
            std::fs::write(dir.join("hush-bg.js"), wrapper).ok();
            if sw != "hush-bg.js" {
                bg.insert("_hush_sw".into(), serde_json::json!(orig));
                bg.insert("service_worker".into(), serde_json::json!("hush-bg.js"));
                changed = true;
            }
        } else if let Some(scripts) = bg.get_mut("scripts").and_then(|v| v.as_array_mut()) {
            if scripts.first().and_then(|v| v.as_str()) != Some("hush-compat.js") {
                scripts.insert(0, serde_json::json!("hush-compat.js"));
                changed = true;
            }
        }
    }
    if changed {
        if let Ok(out) = serde_json::to_vec_pretty(&m) { std::fs::write(&mpath, out).ok(); }
    }
    // Extension UI pages (popup, options) get the same shim before their own scripts.
    let pages = [
        m.pointer("/action/default_popup"),
        m.pointer("/browser_action/default_popup"),
        m.pointer("/options_page"),
        m.pointer("/options_ui/page"),
        m.pointer("/side_panel/default_path"),
    ];
    for page in pages.into_iter().flatten().filter_map(|v| v.as_str()) {
        let path = dir.join(page.trim_start_matches('/').split(['?', '#']).next().unwrap_or(""));
        let Ok(html) = std::fs::read_to_string(&path) else { continue };
        if html.contains("hush-compat.js") {
            continue;
        }
        let tag = "<script src=\"/hush-compat.js\"></script>";
        let patched = match html.find("<head>") {
            Some(i) => format!("{}{}{}", &html[..i + 6], tag, &html[i + 6..]),
            None => format!("{tag}{html}"),
        };
        std::fs::write(&path, patched).ok();
    }
}

pub fn load(dir: &Path, id: &str) {
    prepare(dir);
    let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&dir.to_string_lossy()), true);
    let id = id.to_string();
    let block = RcBlock::new(move |ext: *mut WKWebExtension, err: *mut NSError| {
        let Some(ext) = (unsafe { ext.as_ref() }) else {
            let msg = unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_default();
            eprintln!("hush: extension {id} failed to load: {msg}");
            return;
        };
        let Some(ctrl) = controller() else { return };
        let dev = std::env::var("HUSH_DEV_SCRIPT").is_ok();
        unsafe {
            let ctx = WKWebExtensionContext::contextForExtension(ext);
            ctx.setUniqueIdentifier(&NSString::from_str(&stable_uuid(&id)));
            // The user chose to install these, so grant what they ask for up front.
            for p in ext.requestedPermissions().iter() {
                ctx.setPermissionStatus_forPermission(WKWebExtensionContextPermissionStatus::GrantedExplicitly, &p);
            }
            for mp in ext.allRequestedMatchPatterns().iter() {
                ctx.setPermissionStatus_forMatchPattern(WKWebExtensionContextPermissionStatus::GrantedExplicitly, &mp);
            }
            ctx.setHasAccessToPrivateData(false);
            if let Err(e) = ctrl.loadExtensionContext_error(&ctx) {
                eprintln!("hush: extension {id} context failed: {}", e.localizedDescription());
                return;
            }
            for e in ext.errors().iter() {
                eprintln!("hush: extension {id} warning: {}", e.localizedDescription());
            }
            if dev {
                eprintln!("hush: extension {id} context loaded, loading background");
                ctx.setInspectable(true);
                let id3 = id.clone();
                let bg = RcBlock::new(move |e: *mut NSError| {
                    match e.as_ref() {
                        Some(e) => eprintln!("hush: extension {id3} background failed: {} {:?}", e.localizedDescription(), e.userInfo()),
                        None => eprintln!("hush: extension {id3} background ok"),
                    }
                });
                ctx.loadBackgroundContentWithCompletionHandler(&bg);
            }
            let name = ext.displayName().map(|s| s.to_string()).unwrap_or_else(|| id.clone());
            LOADED.with(|l| l.borrow_mut().push(Loaded { id: id.clone(), name, ctx: ctx.clone() }));
            // Tell the extension about windows/tabs that already exist.
            for w in crate::app::windows().iter().filter(|w| !w.is_private()) {
                ctrl.didOpenWindow(ProtocolObject::from_ref(&**w));
                for t in w.tabs() { ctrl.didOpenTab(tab_obj(&t)); }
                if let Some(t) = w.active_tab() { ctrl.didActivateTab_previousActiveTab(tab_obj(&t), None); }
            }
            if let Some(w) = crate::app::front_window() {
                if !w.is_private() { ctrl.didFocusWindow(Some(ProtocolObject::from_ref(&*w))); }
            }
        }
        for w in crate::app::windows() { refresh_buttons(&w); }
    });
    unsafe { WKWebExtension::extensionWithResourceBaseURL_completionHandler(&url, &block, MainThreadMarker::new().unwrap()) };
}

/// Seconds to wait before answering a native message whose `command` only asks the app to wait.
fn native_sleep_secs(command: Option<&str>) -> Option<f64> {
    (command == Some("sleep")).then_some(10.0)
}

/// Deterministic UUID-shaped id per extension so its storage survives restarts.
fn stable_uuid(id: &str) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for b in id.bytes() {
        h1 = (h1 ^ b as u64).wrapping_mul(0x100000001b3);
        h2 = (h2 ^ b as u64).wrapping_mul(0x100000001b3).rotate_left(7);
    }
    let s = format!("{h1:016X}{h2:016X}");
    format!("{}-{}-4{}-8{}-{}", &s[0..8], &s[8..12], &s[13..16], &s[17..20], &s[20..32])
}

/// Web view configuration for loading an extension's own pages (webkit-extension://…).
pub fn config_for_url(url: &str) -> Option<Retained<objc2_web_kit::WKWebViewConfiguration>> {
    if !url.starts_with("webkit-extension://") {
        return None;
    }
    let ctrl = controller()?;
    let u = NSURL::URLWithString(&NSString::from_str(url))?;
    unsafe { ctrl.extensionContextForURL(&u)?.webViewConfiguration() }
}

/// Dev: print the state of an extension's popup web view (or the open side-panel popover).
pub fn debug_popup(id: &str, tab: &HushTab) {
    let Some(ctx) = find(id) else { return };
    let panel = PANEL.with(|p| p.borrow().as_ref().and_then(|p| p.pop.contentViewController()).map(|vc| vc.view()));
    let panel = panel.and_then(|v| v.subviews().firstObject()).and_then(|v| v.downcast::<WKWebView>().ok());
    let popup = || unsafe { ctx.actionForTab(Some(tab_obj(tab))).and_then(|a| a.popupWebView()) };
    let in_panel = panel.is_some();
    let Some(wv) = panel.or_else(popup) else { eprintln!("hush: popup {id}: no web view"); return };
    let closed: bool = unsafe { msg_send![&*wv, _isClosed] };
    eprintln!("hush: popup {id}: in_panel={in_panel} closed={closed} frame={:?}", wv.frame().size);
    let id = id.to_string();
    let url = unsafe { wv.URL() }.and_then(|u| u.absoluteString()).map(|s| s.to_string());
    let loading = unsafe { wv.isLoading() };
    eprintln!("hush: popup {id}: url={url:?} loading={loading} progress={}", unsafe { wv.estimatedProgress() });
    let block = RcBlock::new(move |res: *mut AnyObject, err: *mut NSError| {
        let r = unsafe { res.as_ref() }.and_then(|o| o.downcast_ref::<NSString>()).map(|s| s.to_string());
        let e = unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string());
        eprintln!("hush: popup {id}: url={url:?} loading={loading} js={r:?} err={e:?}");
    });
    let js = "(() => { try { return String(document.readyState + ' | ' + document.title + ' | size ' + innerWidth + 'x' + innerHeight + ' | elements ' + document.querySelectorAll('*').length + ' | ' + (document.body ? (document.body.innerText.slice(0, 200) || document.body.innerHTML.slice(0, 600)) : 'nobody')); } catch (e) { return 'error ' + e; } })()";
    unsafe { wv.evaluateJavaScript_completionHandler(&NSString::from_str(js), Some(&block)) };
}

fn find(id: &str) -> Option<Retained<WKWebExtensionContext>> {
    LOADED.with(|l| l.borrow().iter().find(|x| x.id == id).map(|x| x.ctx.clone()))
}

// ---------------- toolbar ----------------

pub fn refresh_buttons(w: &HushWindow) {
    let mtm = w.mtm();
    if w.is_private() {
        return;
    }
    let tab = w.active_tab();
    let entries: Vec<(String, Retained<WKWebExtensionAction>)> = LOADED.with(|l| {
        l.borrow()
            .iter()
            .filter_map(|x| unsafe {
                let action = x.ctx.actionForTab(tab.as_deref().map(tab_obj))?;
                Some((x.id.clone(), action))
            })
            .collect()
    });
    let same = {
        let b = w.ivars().ext_buttons.borrow();
        b.len() == entries.len() && b.iter().zip(&entries).all(|((_, a), (b, _))| a == b)
    };
    if !same {
        for (b, _) in w.ivars().ext_buttons.borrow_mut().drain(..) {
            b.removeFromSuperview();
        }
        let root = w.window().contentView().unwrap();
        for (id, _) in &entries {
            let b = NSButton::new(mtm);
            b.setBordered(false);
            b.setTitle(ns_string!(""));
            b.setRefusesFirstResponder(true);
            unsafe {
                b.setTarget(Some(w));
                b.setAction(Some(sel!(extClicked:)));
            }
            root.addSubview(&b);
            w.ivars().ext_buttons.borrow_mut().push((b, id.clone()));
        }
        w.relayout();
    }
    for ((b, _), (_, action)) in w.ivars().ext_buttons.borrow().iter().zip(&entries) {
        unsafe {
            if let Some(img) = action.iconForSize(NSSize::new(16.0, 16.0)) {
                img.setSize(NSSize::new(16.0, 16.0));
                b.setImage(Some(&img));
            }
            let badge = action.badgeText().to_string();
            let label = action.label().to_string();
            b.setToolTip(Some(&NSString::from_str(&if badge.is_empty() { label } else { format!("{label} ({badge})") })));
            b.setEnabled(action.isEnabled());
            b.setAlphaValue(if action.isEnabled() { 1.0 } else { 0.4 });
        }
    }
}

pub fn perform_action(id: &str, tab: &HushTab) {
    if let Some(ctx) = find(id) {
        if std::env::var("HUSH_DEV_SCRIPT").is_ok() {
            let a = unsafe { ctx.actionForTab(Some(tab_obj(tab))) };
            eprintln!("hush: perform action {id}: action={} popup={:?} enabled={:?}", a.is_some(),
                a.as_ref().map(|a| unsafe { a.presentsPopup() }), a.as_ref().map(|a| unsafe { a.isEnabled() }));
        }
        unsafe {
            ctx.userGesturePerformedInTab(tab_obj(tab));
            // WebKit has no side panels. An extension that cleared its popup in favor of one
            // (Phantom) would do nothing on click, so show the panel page in a popover instead.
            let presents = ctx.actionForTab(Some(tab_obj(tab))).is_some_and(|a| a.presentsPopup());
            if !presents {
                if let Some(path) = side_panel_path(id) {
                    show_side_panel(id, &ctx, &path);
                    return;
                }
            }
            ctx.performActionForTab(Some(tab_obj(tab)));
        }
    }
}

/// The open side-panel popover, and the extension action whose popup web view it borrowed
/// (if any). AppKit doesn't keep a shown popover alive by itself.
struct Panel {
    pop: Retained<NSPopover>,
    action: Option<Retained<WKWebExtensionAction>>,
    _ui: Option<Retained<PanelUIDelegate>>,
}

define_class!(
    /// UI delegate for WebKit's popup web view while it sits in a side-panel popover. Forwards
    /// everything to WebKit's own delegate except `webViewDidClose:`, so `window.close()` from the
    /// page is ignored, as it is for a side-panel page in its own web view. (Phantom calls it as
    /// soon as its "popup" port disconnects, which would tear down the panel right after it opens.)
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushPanelUIDelegate"]
    #[ivars = Option<Retained<ProtocolObject<dyn WKUIDelegate>>>]
    struct PanelUIDelegate;

    unsafe impl NSObjectProtocol for PanelUIDelegate {}
    unsafe impl WKUIDelegate for PanelUIDelegate {}

    impl PanelUIDelegate {
        #[unsafe(method(respondsToSelector:))]
        fn responds_to(&self, sel: Sel) -> objc2::runtime::Bool {
            if sel == sel!(webViewDidClose:) {
                return false.into();
            }
            let own: bool = unsafe { msg_send![super(self), respondsToSelector: sel] };
            (own || self.ivars().as_ref().is_some_and(|d| d.respondsToSelector(sel))).into()
        }

        #[unsafe(method(forwardingTargetForSelector:))]
        fn forward_target(&self, sel: Sel) -> *mut AnyObject {
            match self.ivars() {
                Some(d) if sel != sel!(webViewDidClose:) && d.respondsToSelector(sel) => Retained::as_ptr(d) as *mut AnyObject,
                _ => ptr::null_mut(),
            }
        }
    }
);

impl PanelUIDelegate {
    fn wrap(web: &WKWebView, mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(unsafe { web.UIDelegate() });
        let d: Retained<Self> = unsafe { msg_send![super(this), init] };
        unsafe { web.setUIDelegate(Some(ProtocolObject::from_ref(&*d))) };
        d
    }
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
}

const PANEL_SIZE: NSSize = NSSize::new(375.0, 600.0);

/// `side_panel.default_path` from a manifest, without a leading slash.
fn side_panel_path_in(manifest: &str) -> Option<String> {
    let m: serde_json::Value = serde_json::from_str(manifest).ok()?;
    m.pointer("/side_panel/default_path")?.as_str().map(|p| p.trim_start_matches('/').to_string())
}

/// `side_panel.default_path` from an installed extension's manifest.
fn side_panel_path(id: &str) -> Option<String> {
    side_panel_path_in(&std::fs::read_to_string(ext_dir().join(id).join("manifest.json")).ok()?)
}

/// Shows an extension's side-panel page in a new web view in a popover under its toolbar button.
fn show_side_panel(id: &str, ctx: &WKWebExtensionContext, path: &str) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(url) = NSURL::URLWithString_relativeToURL(&NSString::from_str(path), Some(&*unsafe { ctx.baseURL() })) else { return };
    let Some(config) = (unsafe { ctx.webViewConfiguration() }) else { return };
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), PANEL_SIZE);
    let web = unsafe { WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &config) };
    unsafe { web.setInspectable(std::env::var("HUSH_DEV_SCRIPT").is_ok()) };
    if show_panel(id, &web, None) {
        unsafe { web.loadRequest(&NSURLRequest::requestWithURL(&url)) };
    }
}

/// Puts `web` in a fixed-size popover under the extension's toolbar button. `action` is set when
/// `web` is WebKit's own popup web view: it is closed through WebKit when the popover closes.
/// Returns false (showing nothing) if the extension has no toolbar button in the front window.
fn show_panel(id: &str, web: &WKWebView, action: Option<&WKWebExtensionAction>) -> bool {
    let Some(mtm) = MainThreadMarker::new() else { return false };
    let Some(w) = crate::app::front_window() else { return false };
    let Some(button) = w.ivars().ext_buttons.borrow().iter().find(|(_, bid)| bid == id).map(|(b, _)| b.clone()) else { return false };
    if let Some(old) = PANEL.with(|p| p.borrow_mut().take()) {
        old.pop.close();
        if let Some(a) = old.action { unsafe { a.closePopup() } };
    }
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), PANEL_SIZE);
    unsafe {
        // WebKit sizes its popup web view to the page's content; a side-panel page has none.
        let wv: &AnyObject = web.as_ref();
        if msg_send![wv, respondsToSelector: sel!(_setSizeToContentAutoSizeMaximumSize:)] {
            let _: () = msg_send![wv, _setSizeToContentAutoSizeMaximumSize: NSSize::new(0.0, 0.0)];
        }
        let ui = action.map(|_| PanelUIDelegate::wrap(web, mtm));
        let container = NSView::initWithFrame(NSView::alloc(mtm), frame);
        web.removeFromSuperview();
        web.setTranslatesAutoresizingMaskIntoConstraints(true);
        web.setFrame(frame);
        web.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        container.addSubview(web);
        let vc = NSViewController::new(mtm);
        vc.setView(&container);
        let pop = NSPopover::new(mtm);
        pop.setContentViewController(Some(&vc));
        pop.setContentSize(PANEL_SIZE);
        pop.setBehavior(NSPopoverBehavior::Transient);
        pop.setAppearance(objc2_app_kit::NSAppearance::appearanceNamed(objc2_app_kit::NSAppearanceNameDarkAqua).as_deref());
        DELEGATE.with(|d| if let Some(d) = d.get() { pop.setDelegate(Some(ProtocolObject::from_ref(&**d))) });
        pop.showRelativeToRect_ofView_preferredEdge(button.bounds(), &button, NSRectEdge::MaxY);
        PANEL.with(|p| *p.borrow_mut() = Some(Panel { pop, action: action.map(|a| a.retain()), _ui: ui }));
    }
    true
}

// ---------------- tab/window events ----------------

fn with_ctrl(f: impl FnOnce(&WKWebExtensionController)) {
    if LOADED.with(|l| l.borrow().is_empty()) {
        return;
    }
    if let Some(c) = controller() {
        f(&c);
    }
}

pub fn window_opened(w: &HushWindow) {
    if !w.is_private() {
        with_ctrl(|c| unsafe { c.didOpenWindow(ProtocolObject::from_ref(w)) });
    }
}

pub fn window_closed(w: &HushWindow) {
    if !w.is_private() {
        with_ctrl(|c| unsafe { c.didCloseWindow(ProtocolObject::from_ref(w)) });
    }
}

pub fn window_focused(w: &HushWindow) {
    if !w.is_private() {
        with_ctrl(|c| unsafe { c.didFocusWindow(Some(ProtocolObject::from_ref(w))) });
    }
}

pub fn tab_opened(t: &HushTab) {
    if !private_window(t.window().as_deref()) {
        with_ctrl(|c| unsafe { c.didOpenTab(tab_obj(t)) });
    }
}

pub fn tab_activated(t: &HushTab, prev: Option<&HushTab>) {
    if !private_window(t.window().as_deref()) {
        with_ctrl(|c| unsafe { c.didActivateTab_previousActiveTab(tab_obj(t), prev.map(tab_obj)) });
    }
}

pub fn tab_closed(t: &HushTab, w: &HushWindow) {
    LAST_PROPS.with(|p| p.borrow_mut().remove(&t.ivars().id));
    if !w.is_private() {
        with_ctrl(|c| unsafe { c.didCloseTab_windowIsClosing(tab_obj(t), false) });
    }
}

/// Only notify when url/title/loading actually changed (progress updates are frequent).
pub fn tab_changed(t: &HushTab) {
    if private_window(t.window().as_deref()) {
        return;
    }
    let now = (t.url(), t.title(), t.ivars().loading.get());
    let changed = LAST_PROPS.with(|p| {
        let mut p = p.borrow_mut();
        let prev = p.insert(t.ivars().id, now.clone());
        match prev {
            None => WKWebExtensionTabChangedProperties::URL | WKWebExtensionTabChangedProperties::Title | WKWebExtensionTabChangedProperties::Loading,
            Some(old) => {
                let mut c = WKWebExtensionTabChangedProperties::None;
                if old.0 != now.0 { c |= WKWebExtensionTabChangedProperties::URL; }
                if old.1 != now.1 { c |= WKWebExtensionTabChangedProperties::Title; }
                if old.2 != now.2 { c |= WKWebExtensionTabChangedProperties::Loading; }
                c
            }
        }
    });
    if changed != WKWebExtensionTabChangedProperties::None {
        with_ctrl(|c| unsafe { c.didChangeTabProperties_forTab(changed, tab_obj(t)) });
    }
}

// ---------------- menu ----------------

pub fn fill_menu(menu: &NSMenu, mtm: MainThreadMarker) {
    let disabled = store::settings().disabled_extensions;
    let mut names: Vec<(String, String)> = vec![];
    if let Ok(rd) = std::fs::read_dir(ext_dir()) {
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().to_string();
            let name = LOADED.with(|l| l.borrow().iter().find(|x| x.id == id).map(|x| x.name.clone())).unwrap_or_else(|| manifest_name(&e.path()).unwrap_or(id.clone()));
            names.push((id, name));
        }
    }
    names.sort_by_key(|a| a.1.to_lowercase());
    if names.is_empty() {
        let it = NSMenuItem::new(mtm);
        it.setTitle(ns_string!("No extensions"));
        it.setEnabled(false);
        menu.addItem(&it);
    }
    for (id, name) in &names {
        let it = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(name), Some(sel!(toggleExtension:)), &NSString::new())
        };
        let s = NSString::from_str(id);
        unsafe { it.setRepresentedObject(Some(&*s as &AnyObject)) };
        if !disabled.contains(id) { it.setState(NSControlStateValueOn); }
        menu.addItem(&it);
        let has_options = find(id).map(|c| unsafe { c.optionsPageURL().is_some() }).unwrap_or(false);
        if has_options {
            let o = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(&format!("    {name} Options…")), Some(sel!(openExtensionOptions:)), &NSString::new())
            };
            unsafe { o.setRepresentedObject(Some(&*s as &AnyObject)) };
            menu.addItem(&o);
        }
    }
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let add = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), ns_string!("Install Unpacked Extension…"), Some(sel!(installExtensionFolder:)), &NSString::new())
    };
    menu.addItem(&add);
}

pub fn manifest_name(dir: &Path) -> Option<String> {
    let m: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).ok()?).ok()?;
    let n = m["name"].as_str()?.to_string();
    if let Some(key) = n.strip_prefix("__MSG_").and_then(|k| k.strip_suffix("__")) {
        let loc = m["default_locale"].as_str().unwrap_or("en");
        let msgs: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("_locales").join(loc).join("messages.json")).ok()?).ok()?;
        let obj = msgs.as_object()?;
        return obj.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).and_then(|(_, v)| v["message"].as_str().map(String::from));
    }
    Some(n)
}

pub fn toggle_enabled(id: &str) {
    let disabled = store::settings().disabled_extensions.contains(&id.to_string());
    store::update_settings(|s| {
        if disabled { s.disabled_extensions.retain(|x| x != id) } else { s.disabled_extensions.push(id.to_string()) }
    });
    if disabled {
        load(&ext_dir().join(id), id);
    } else if let (Some(ctx), Some(c)) = (find(id), controller()) {
        unsafe { let _ = c.unloadExtensionContext_error(&ctx); }
        LOADED.with(|l| l.borrow_mut().retain(|x| x.id != id));
        for w in crate::app::windows() { refresh_buttons(&w); }
    }
}

pub fn open_options(id: &str) {
    let Some(ctx) = find(id) else { return };
    let Some(url) = (unsafe { ctx.optionsPageURL() }).and_then(|u| u.absoluteString()) else { return };
    if let Some(w) = crate::app::front_window() { w.open_in_new_tab(&url.to_string(), true); }
}

/// Whether `src` can be copied to `dst`. Refuses an existing target, which includes picking the
/// installed copy itself (copying a file onto itself truncates it), and a target inside `src`
/// (the copy would walk into its own output).
fn install_target_free(src: &Path, dst: &Path) -> bool {
    if dst.exists() {
        return false;
    }
    let (Ok(src), Some(parent), Some(name)) = (src.canonicalize(), dst.parent(), dst.file_name()) else { return false };
    let Ok(parent) = parent.canonicalize() else { return false };
    !parent.join(name).starts_with(&src)
}

pub fn install_from_folder(mtm: MainThreadMarker) {
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setMessage(Some(ns_string!("Choose an unpacked extension folder (it contains manifest.json)")));
    if panel.runModal() != NSModalResponseOK {
        return;
    }
    let Some(src) = panel.URL().and_then(|u| u.path()) else { return };
    let src = PathBuf::from(src.to_string());
    if !src.join("manifest.json").exists() {
        return;
    }
    let id: String = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "extension".into());
    let dst = ext_dir().join(&id);
    if install_target_free(&src, &dst) && crate::import::copy_dir(&src, &dst).is_ok() {
        load(&dst, &id);
    }
}

// ---------------- controller delegate ----------------

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushExtDelegate"]
    struct ExtDelegate;

    unsafe impl NSObjectProtocol for ExtDelegate {}

    unsafe impl WKWebExtensionControllerDelegate for ExtDelegate {
        #[unsafe(method_id(webExtensionController:openWindowsForExtensionContext:))]
        fn open_windows(&self, _c: &WKWebExtensionController, _x: &WKWebExtensionContext) -> Retained<NSArray<ProtocolObject<dyn WKWebExtensionWindow>>> {
            let front = crate::app::front_window();
            let mut wins: Vec<Retained<HushWindow>> = crate::app::windows().into_iter().filter(|w| !w.is_private()).collect();
            if let Some(f) = front { wins.sort_by_key(|w| !ptr::eq(&**w, &*f)); }
            let v: Vec<Retained<ProtocolObject<dyn WKWebExtensionWindow>>> = wins.into_iter().map(ProtocolObject::from_retained).collect();
            NSArray::from_retained_slice(&v)
        }

        #[unsafe(method_id(webExtensionController:focusedWindowForExtensionContext:))]
        fn focused(&self, _c: &WKWebExtensionController, _x: &WKWebExtensionContext) -> Option<Retained<ProtocolObject<dyn WKWebExtensionWindow>>> {
            crate::app::front_window().filter(|w| !w.is_private()).map(ProtocolObject::from_retained)
        }

        #[unsafe(method(webExtensionController:openNewTabUsingConfiguration:forExtensionContext:completionHandler:))]
        fn open_tab(&self, _c: &WKWebExtensionController, cfg: &WKWebExtensionTabConfiguration, _x: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut ProtocolObject<dyn WKWebExtensionTab>, *mut NSError)>) {
            let mtm = self.mtm();
            let url = unsafe { cfg.url() }.and_then(|u| u.absoluteString()).map(|s| s.to_string()).unwrap_or_else(|| crate::urlutil::NEWTAB.into());
            let w = crate::app::windows().into_iter().rev().find(|w| !w.is_private()).unwrap_or_else(|| crate::app::new_window(mtm, false, false));
            let active = unsafe { cfg.shouldBeActive() };
            let tab = w.insert_tab(&url, "", None);
            if active {
                if let Some(i) = w.index_of(&tab) { w.activate(i); }
            } else {
                w.load_in_tab(&tab, &url);
            }
            let p: &ProtocolObject<dyn WKWebExtensionTab> = tab_obj(&tab);
            done.call((p as *const _ as *mut _, ptr::null_mut()));
        }

        #[unsafe(method(webExtensionController:openNewWindowUsingConfiguration:forExtensionContext:completionHandler:))]
        fn open_window(&self, _c: &WKWebExtensionController, cfg: &WKWebExtensionWindowConfiguration, _x: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut ProtocolObject<dyn WKWebExtensionWindow>, *mut NSError)>) {
            let mtm = self.mtm();
            let w = crate::app::new_window(mtm, false, false);
            let urls = unsafe { cfg.tabURLs() };
            if urls.count() == 0 {
                w.new_tab_action();
            }
            for u in urls.iter() {
                if let Some(s) = u.absoluteString() { w.open_in_new_tab(&s.to_string(), true); }
            }
            let p: &ProtocolObject<dyn WKWebExtensionWindow> = ProtocolObject::from_ref(&*w);
            done.call((p as *const _ as *mut _, ptr::null_mut()));
        }

        #[unsafe(method(webExtensionController:openOptionsPageForExtensionContext:completionHandler:))]
        fn open_options(&self, _c: &WKWebExtensionController, x: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(u) = unsafe { x.optionsPageURL() }.and_then(|u| u.absoluteString()) {
                if let Some(w) = crate::app::front_window() { w.open_in_new_tab(&u.to_string(), true); }
            }
            done.call((ptr::null_mut(),));
        }

        /// Native messaging (`runtime.sendNativeMessage`). Hush loads Safari web extensions without
        /// their container app, so nothing answers. Bitwarden's Safari build paces its vault-timeout
        /// loop with a "sleep" message the app answers after 10 s; an instant error made that loop
        /// burn a full CPU core. Answer "sleep" the way the app does; everything else is unsupported.
        #[unsafe(method(webExtensionController:sendMessage:toApplicationWithIdentifier:forExtensionContext:replyHandler:))]
        fn native_message(&self, _c: &WKWebExtensionController, msg: &AnyObject, _app: Option<&NSString>, _x: &WKWebExtensionContext, reply: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>) {
            let cmd = msg.downcast_ref::<objc2_foundation::NSDictionary>().and_then(|d| {
                let d: &objc2_foundation::NSDictionary<NSString, AnyObject> = unsafe { &*(d as *const objc2_foundation::NSDictionary as *const _) };
                d.objectForKey(ns_string!("command")).and_then(|o| o.downcast::<NSString>().ok()).map(|s| s.to_string())
            });
            match native_sleep_secs(cmd.as_deref()) {
                Some(secs) => {
                    let reply = reply.copy();
                    let later = RcBlock::new(move |_t: NonNull<objc2_foundation::NSTimer>| reply.call((ptr::null_mut(), ptr::null_mut())));
                    unsafe { objc2_foundation::NSTimer::scheduledTimerWithTimeInterval_repeats_block(secs, false, &later) };
                }
                None => {
                    let err = NSError::new(1, ns_string!("HushNativeMessaging"));
                    reply.call((ptr::null_mut(), Retained::as_ptr(&err) as *mut NSError));
                }
            }
        }

        #[unsafe(method(webExtensionController:promptForPermissions:inTab:forExtensionContext:completionHandler:))]
        fn prompt_perms(&self, _c: &WKWebExtensionController, perms: &NSSet<WKWebExtensionPermission>, _t: Option<&ProtocolObject<dyn WKWebExtensionTab>>, _x: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(NonNull<NSSet<WKWebExtensionPermission>>, *mut NSDate)>) {
            done.call((NonNull::from(perms), ptr::null_mut()));
        }

        #[unsafe(method(webExtensionController:promptForPermissionToAccessURLs:inTab:forExtensionContext:completionHandler:))]
        fn prompt_urls(&self, _c: &WKWebExtensionController, urls: &NSSet<NSURL>, _t: Option<&ProtocolObject<dyn WKWebExtensionTab>>, _x: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(NonNull<NSSet<NSURL>>, *mut NSDate)>) {
            done.call((NonNull::from(urls), ptr::null_mut()));
        }

        #[unsafe(method(webExtensionController:promptForPermissionMatchPatterns:inTab:forExtensionContext:completionHandler:))]
        fn prompt_patterns(&self, _c: &WKWebExtensionController, pats: &NSSet<WKWebExtensionMatchPattern>, _t: Option<&ProtocolObject<dyn WKWebExtensionTab>>, _x: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(NonNull<NSSet<WKWebExtensionMatchPattern>>, *mut NSDate)>) {
            done.call((NonNull::from(pats), ptr::null_mut()));
        }

        #[unsafe(method(webExtensionController:didUpdateAction:forExtensionContext:))]
        fn did_update_action(&self, _c: &WKWebExtensionController, _a: &WKWebExtensionAction, _x: &WKWebExtensionContext) {
            for w in crate::app::windows() { refresh_buttons(&w); }
        }

        #[unsafe(method(webExtensionController:presentPopupForAction:forExtensionContext:completionHandler:))]
        fn present_popup(&self, _c: &WKWebExtensionController, action: &WKWebExtensionAction, x: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            let id = LOADED.with(|l| l.borrow().iter().find(|e| ptr::eq(&*e.ctx, x)).map(|e| e.id.clone()));
            if std::env::var("HUSH_DEV_SCRIPT").is_ok() { eprintln!("hush: present popup for {id:?}"); }
            // A side-panel page as the popup (see the shim's sidePanel stub) fills its window
            // instead of having a size, so WebKit's fit-to-content popover shrinks to nothing.
            // Move WebKit's popup web view (already loading the page) into a fixed-size popover.
            if let Some((id, path)) = id.as_ref().and_then(|id| side_panel_path(id).map(|p| (id, p))) {
                if let Some(wv) = unsafe { action.popupWebView() } {
                    let page = unsafe { wv.URL() }.and_then(|u| u.absoluteString());
                    if page.is_some_and(|u| u.to_string().ends_with(&path)) && show_panel(id, &wv, Some(action)) {
                        done.call((ptr::null_mut(),));
                        return;
                    }
                }
            }
            let w = crate::app::front_window();
            let button = w.as_ref().and_then(|w| {
                w.ivars().ext_buttons.borrow().iter().find(|(_, bid)| Some(bid) == id.as_ref()).map(|(b, _)| b.clone())
            });
            unsafe {
                if let (Some(pop), Some(b)) = (action.popupPopover(), button) {
                    pop.setAppearance(objc2_app_kit::NSAppearance::appearanceNamed(objc2_app_kit::NSAppearanceNameDarkAqua).as_deref());
                    pop.showRelativeToRect_ofView_preferredEdge(b.bounds(), &b, NSRectEdge::MaxY);
                }
            }
            done.call((ptr::null_mut(),));
        }
    }

    unsafe impl NSPopoverDelegate for ExtDelegate {
        /// Side-panel popover closed: let WebKit close the popup whose web view it showed.
        #[unsafe(method(popoverDidClose:))]
        fn popover_did_close(&self, n: &NSNotification) {
            let closed = PANEL.with(|p| {
                let mut p = p.borrow_mut();
                let ours = p.as_ref().is_some_and(|x| n.object().is_some_and(|o| ptr::eq(&*o as *const AnyObject as *const NSPopover, &*x.pop)));
                if ours { p.take() } else { None }
            });
            if std::env::var("HUSH_DEV_SCRIPT").is_ok() { eprintln!("hush: side panel closed (ours={})", closed.is_some()); }
            if let Some(a) = closed.and_then(|x| x.action) {
                unsafe { a.closePopup() };
            }
        }
    }
);

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the compat shim in the system JavaScript engine against a fake WebKit `chrome` object.
    #[test]
    fn compat_shim_fills_chrome_only_apis() {
        let jsc = "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";
        if !Path::new(jsc).exists() {
            eprintln!("skipped: no jsc");
            return;
        }
        let harness = r#"
const ev = { addListener() {} };
const native = {
  runtime: { id: "x", getManifest: () => ({}), onInstalled: ev },
  webNavigation: { onCommitted: ev, getFrame() { return this === native.webNavigation ? "bound" : "unbound"; } },
  action: { setPopup() {} },
};
globalThis.chrome = native;
__COMPAT__
const c = globalThis.chrome;
print([
  typeof c.runtime.onUpdateAvailable.addListener,
  typeof c.webNavigation.onHistoryStateUpdated.addListener,
  c.webNavigation.onHistoryStateUpdated === c.webNavigation.onHistoryStateUpdated,
  c.webNavigation.onCommitted === ev,
  c.runtime.onInstalled === ev,
  c.webNavigation.getFrame(),
  typeof c.webNavigation.notAnEvent,
  c.webNavigation === c.webNavigation,
  c.runtime.OnInstalledReason.UPDATE,
  typeof c.action.setBadgeTextColor,
  typeof c.nothing,
].join(","));
"#
        .replace("__COMPAT__", COMPAT_JS);
        let file = std::env::temp_dir().join(format!("hush-compat-test-{}.js", std::process::id()));
        std::fs::write(&file, harness).unwrap();
        let out = std::process::Command::new(jsc).arg(&file).output().unwrap();
        std::fs::remove_file(&file).ok();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "function,function,true,true,true,bound,undefined,true,update,function,undefined",
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn native_sleep() {
        assert_eq!(native_sleep_secs(Some("sleep")), Some(10.0));
        assert_eq!(native_sleep_secs(Some("copyToClipboard")), None);
        assert_eq!(native_sleep_secs(None), None);
    }

    #[test]
    fn uuid() {
        let a = stable_uuid("bfnaelmomeimhlpmgjnjophhpkkoljpa");
        assert_eq!(a, stable_uuid("bfnaelmomeimhlpmgjnjophhpkkoljpa"));
        assert_ne!(a, stable_uuid("bfnaelmomeimhlpmgjnjophhpkkoljpb"));
        assert_ne!(stable_uuid(""), stable_uuid("a"));
        for id in ["", "a", "appex.Bitwarden.safari", "bfnaelmomeimhlpmgjnjophhpkkoljpa"] {
            let u = stable_uuid(id);
            // Parses as a UUID, version 4 / RFC 4122 variant shaped.
            assert!(NSUUID::from_string(&NSString::from_str(&u)).is_some(), "{u}");
            let parts: Vec<&str> = u.split('-').collect();
            assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
            assert!(parts[2].starts_with('4') && parts[3].starts_with('8'));
        }
        // Pinned: a change would lose every installed extension's storage.
        assert_eq!(stable_uuid("bfnaelmomeimhlpmgjnjophhpkkoljpa"), "CB776307-D36F-4DE6-8BB6-5AE711598643");
    }

    #[test]
    fn side_panel() {
        assert_eq!(side_panel_path_in(r#"{"side_panel": {"default_path": "/popup.html?sidePanel=1"}}"#).as_deref(), Some("popup.html?sidePanel=1"));
        assert_eq!(side_panel_path_in(r#"{"side_panel": {"default_path": "panel.html"}}"#).as_deref(), Some("panel.html"));
        assert_eq!(side_panel_path_in(r#"{"side_panel": {}}"#), None);
        assert_eq!(side_panel_path_in(r#"{"side_panel": {"default_path": 3}}"#), None);
        assert_eq!(side_panel_path_in(r#"{"name": "x"}"#), None);
        assert_eq!(side_panel_path_in("not json"), None);
    }

    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ext(name: &str, manifest: &str, locales: &[(&str, &str)]) -> TempDir {
        let d = std::env::temp_dir().join(format!("hush-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("manifest.json"), manifest).unwrap();
        for (loc, msgs) in locales {
            std::fs::create_dir_all(d.join("_locales").join(loc)).unwrap();
            std::fs::write(d.join("_locales").join(loc).join("messages.json"), msgs).unwrap();
        }
        TempDir(d)
    }

    #[test]
    fn names() {
        let d = ext("plain", r#"{"name": "Dark Mode"}"#, &[]);
        assert_eq!(manifest_name(&d.0).as_deref(), Some("Dark Mode"));
        // Localized, default locale "en"; message keys are case-insensitive.
        let d = ext("en", r#"{"name": "__MSG_extName__"}"#, &[("en", r#"{"EXTNAME": {"message": "Phantom"}}"#)]);
        assert_eq!(manifest_name(&d.0).as_deref(), Some("Phantom"));
        let d = ext("loc", r#"{"name": "__MSG_appName__", "default_locale": "en_GB"}"#, &[("en", r#"{"appName": {"message": "Wrong"}}"#), ("en_GB", r#"{"appName": {"message": "Bitwarden"}}"#)]);
        assert_eq!(manifest_name(&d.0).as_deref(), Some("Bitwarden"));
        // Missing message, missing locale file, missing or broken manifest: None, no panic.
        let d = ext("nokey", r#"{"name": "__MSG_other__"}"#, &[("en", r#"{"appName": {"message": "X"}}"#)]);
        assert_eq!(manifest_name(&d.0), None);
        let d = ext("nofile", r#"{"name": "__MSG_appName__", "default_locale": "fr"}"#, &[]);
        assert_eq!(manifest_name(&d.0), None);
        let d = ext("broken", "{", &[]);
        assert_eq!(manifest_name(&d.0), None);
        assert_eq!(manifest_name(Path::new("/nonexistent/hush")), None);
    }

    #[test]
    fn install_target() {
        let src = ext("inst", r#"{"name": "x"}"#, &[]);
        let fresh = std::env::temp_dir().join(format!("hush-test-{}-install-target", std::process::id()));
        let _ = std::fs::remove_dir_all(&fresh);
        // Picking the installed copy itself, or a folder inside it: refused.
        assert!(!install_target_free(&src.0, &src.0));
        assert!(!install_target_free(&src.0, &src.0.join("sub")));
        // Target already exists (another install with the same id): refused.
        let other = ext("inst-other", r#"{"name": "y"}"#, &[]);
        assert!(!install_target_free(&src.0, &other.0));
        // Fresh target outside the source: allowed.
        assert!(install_target_free(&src.0, &fresh));
    }
}
