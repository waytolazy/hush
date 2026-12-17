//! WebExtensions via WebKit's WKWebExtension API (Chrome-format MV3/MV2 extensions).

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::rc::Rc;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, DefinedClass, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSButton, NSEvent, NSEventMask, NSEventModifierFlags, NSControlStateValueOn, NSMenu, NSMenuItem, NSModalResponseOK, NSOpenPanel, NSPopover, NSPopoverBehavior,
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

use crate::store::{self, SiteAccess};
use crate::tab::HushTab;
use crate::window::HushWindow;

struct Loaded {
    id: String,
    name: String,
    ctx: Retained<WKWebExtensionContext>,
    /// Whether it gets every site unless the user chose otherwise (see `default_all_sites`).
    default_all: bool,
    /// Whether it asks for access to every site, so that choosing between all and some matters.
    broad: bool,
}

thread_local! {
    static CTRL: OnceCell<Retained<WKWebExtensionController>> = const { OnceCell::new() };
    static DELEGATE: OnceCell<Retained<ExtDelegate>> = const { OnceCell::new() };
    static LOADED: RefCell<Vec<Loaded>> = const { RefCell::new(Vec::new()) };
    static LAST_PROPS: RefCell<HashMap<u64, (String, String, bool)>> = RefCell::new(HashMap::new());
    static LOADS: RefCell<LoadGate> = RefCell::new(LoadGate::default());
}

/// Work waiting for extension loads to end, run by whoever gets to it first (the last load or a timer).
type Waiter = Rc<RefCell<Option<Box<dyn FnOnce()>>>>;

fn run_waiter(job: &Waiter) {
    let f = job.borrow_mut().take();
    if let Some(f) = f {
        f();
    }
}

/// How many extensions are loading, and the work waiting for none to be.
#[derive(Default)]
struct LoadGate {
    loading: usize,
    waiting: Vec<Waiter>,
}

impl LoadGate {
    fn started(&mut self) {
        self.loading += 1;
    }

    /// One load is over. If it was the last, the work that was waiting for them.
    fn finished(&mut self) -> Vec<Waiter> {
        self.loading = self.loading.saturating_sub(1);
        if self.loading == 0 { std::mem::take(&mut self.waiting) } else { Vec::new() }
    }

    /// Whether `job` has to wait: it is kept for the last load to end. False if none is loading.
    fn wait(&mut self, job: &Waiter) -> bool {
        let busy = self.loading > 0;
        if busy {
            self.waiting.push(job.clone());
        }
        busy
    }
}

/// Ends one extension load when dropped, whichever way the load's completion handler returns.
struct LoadEnd;

impl Drop for LoadEnd {
    fn drop(&mut self) {
        let done = LOADS.with(|l| l.borrow_mut().finished());
        done.iter().for_each(run_waiter);
    }
}

/// Run `f` once the extensions that are loading have loaded, or after `max_secs`, whichever is first
/// (at once if none is loading). A page that starts loading before an extension is there misses its
/// content scripts at document start.
pub fn when_loaded(max_secs: f64, f: impl FnOnce() + 'static) {
    let job: Waiter = Rc::new(RefCell::new(Some(Box::new(f))));
    if !LOADS.with(|l| l.borrow_mut().wait(&job)) {
        return run_waiter(&job);
    }
    let timer = RcBlock::new(move |_t: NonNull<objc2_foundation::NSTimer>| {
        if job.borrow().is_some() {
            eprintln!("hush: extensions still loading after {max_secs} s; going on without them");
            run_waiter(&job);
        }
    });
    unsafe { objc2_foundation::NSTimer::scheduledTimerWithTimeInterval_repeats_block(max_secs, false, &timer) };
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
    install_key_monitor();
    dev_sites(mtm);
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

/// Route the extension's background through Hush's compat shim, and limit its content scripts to
/// the sites in `access` (see "site access" below). Idempotent.
fn prepare(dir: &Path, access: &SiteAccess) {
    let mpath = dir.join("manifest.json");
    let Ok(bytes) = std::fs::read(&mpath) else { return };
    let Ok(mut m) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return };
    let dev = std::env::var("HUSH_DEV_SCRIPT").is_ok();
    let mut changed = limit_content_scripts(&mut m, access);
    let chrome_id = dir.file_name().and_then(|n| n.to_str()).filter(|n| is_chrome_id(n)).map(|n| format!("globalThis.__hushChromeId = \"{n}\";\n")).unwrap_or_default();
    let compat = format!("{}{}{}{COMPAT_JS}", sites_config(access), chrome_id, if dev { format!("{DEV_LOG_JS}\n") } else { String::new() });
    write_atomic(&dir.join("hush-compat.js"), compat.as_bytes());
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
            write_atomic(&dir.join("hush-bg.js"), wrapper.as_bytes());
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
    changed |= add_bridge_permission(&mut m);
    if changed {
        if let Ok(out) = serde_json::to_vec_pretty(&m) { write_atomic(&mpath, &out); }
    }
    // Every page of the extension gets the same shim before its own scripts: the popup and options pages,
    // but also onboarding, approval and MV2 background pages, which the manifest doesn't always name.
    // (Phantom's onboarding.html rendered nothing without it.) The ones the manifest names get it
    // whatever they look like; other files only when they are whole documents, not HTML fragments
    // a script reads as text.
    let named: Vec<std::path::PathBuf> = [
        m.pointer("/action/default_popup"),
        m.pointer("/browser_action/default_popup"),
        m.pointer("/options_page"),
        m.pointer("/options_ui/page"),
        m.pointer("/side_panel/default_path"),
        m.pointer("/background/page"),
    ]
    .into_iter()
    .flatten()
    .filter_map(|v| v.as_str())
    .map(|page| dir.join(page.trim_start_matches('/').split(['?', '#']).next().unwrap_or("")))
    .collect();
    let found = html_files(dir, 3);
    let pages = found.iter().filter(|p| !named.contains(p)).map(|p| (p, false)).chain(named.iter().map(|p| (p, true)));
    for (path, is_named) in pages {
        let Ok(html) = std::fs::read_to_string(path) else { continue };
        if html.contains("hush-compat.js") || !(is_named || is_document(&html)) {
            continue;
        }
        write_atomic(path, with_shim_tag(&html, "<script src=\"/hush-compat.js\"></script>").as_bytes());
    }
}

/// The .html files under `dir`, at most `depth` folders down, except Hush's own (`hush-*`).
fn html_files(dir: &Path, depth: u32) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() {
            if depth > 0 && !name.starts_with('.') && name != "node_modules" {
                out.extend(html_files(&path, depth - 1));
            }
        } else if kind.is_file() && !name.starts_with("hush-") && !name.starts_with('.') && name.to_ascii_lowercase().ends_with(".html") {
            out.push(path);
        }
    }
    out
}

/// Whether `html` is a whole page (has a doctype, `<html>` or `<head>`) and not a fragment.
fn is_document(html: &str) -> bool {
    let l = html.to_ascii_lowercase();
    // `<head` must end there: a fragment with a `<header>` is still a fragment.
    l.contains("<!doctype") || l.contains("<html") || l.match_indices("<head").any(|(i, _)| matches!(l.as_bytes().get(i + 5), Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')))
}

/// Replace `path` with `bytes` all at once: a crash part way leaves the old file, never half a
/// manifest (which would stop the extension from loading, and lose the content scripts it shipped
/// with while `_hush_content_scripts` holds them).
fn write_atomic(path: &Path, bytes: &[u8]) {
    let Some(name) = path.file_name() else { return };
    let tmp = path.with_file_name(format!(".{}.hush-tmp", name.to_string_lossy()));
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        use std::io::Write;
        f.write_all(bytes)?;
        f.sync_all()
    });
    if written.is_ok() && std::fs::rename(&tmp, path).is_ok() {
        return;
    }
    std::fs::remove_file(&tmp).ok();
}

/// `html` with `tag` first in its `<head>` (any case, any attributes). A page without a `<head>` tag
/// gets it right after the doctype: anything in front of the doctype puts the page in quirks mode.
fn with_shim_tag(html: &str, tag: &str) -> String {
    let lower = html.to_ascii_lowercase(); // same byte offsets as `html`
    let end_of_tag = |from: usize| lower[from..].find('>').map(|i| from + i + 1);
    let head = lower
        .match_indices("<head")
        .map(|(i, _)| i)
        .find(|&i| matches!(lower.as_bytes().get(i + 5), Some(b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | b'\x0c')));
    let at = head.and_then(end_of_tag).or_else(|| lower.find("<!doctype").and_then(end_of_tag)).unwrap_or(0);
    format!("{}{tag}{}", &html[..at], &html[at..])
}

pub fn load(dir: &Path, id: &str) {
    load_then(dir, id, None, None);
}

/// Load the extension in `dir`, at place `at` in the list of loaded ones (the end if none). `then` runs
/// once it is loaded.
fn load_then(dir: &Path, id: &str, at: Option<usize>, then: Option<Box<dyn FnOnce()>>) {
    LOADS.with(|l| l.borrow_mut().started());
    let default_all = default_all_sites(dir);
    let access = effective_access(store::settings().ext_site_access.get(id), default_all);
    prepare(dir, &access);
    let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&dir.to_string_lossy()), true);
    let id = id.to_string();
    let then = RefCell::new(then);
    let block = RcBlock::new(move |ext: *mut WKWebExtension, err: *mut NSError| {
        let _end = LoadEnd;
        let Some(ext) = (unsafe { ext.as_ref() }) else {
            let msg = unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_default();
            eprintln!("hush: extension {id} failed to load: {msg}");
            return;
        };
        let Some(ctrl) = controller() else { return };
        // Disabled while it was loading (the menu lists it, loaded or not), or loaded again meanwhile
        // (disabled and enabled while a site-access change was loading it): leave it.
        if store::settings().disabled_extensions.contains(&id) || find(&id).is_some() {
            eprintln!("hush: extension {id} disabled or already loaded while loading; not loading it");
            return;
        }
        let dev = std::env::var("HUSH_DEV_SCRIPT").is_ok();
        unsafe {
            let ctx = WKWebExtensionContext::contextForExtension(ext);
            // The identifier is the extension's `runtime.id` and the host of its pages; extensions match their
            // own pages with it (Grammarly's popup never initialised while the two differed). It must be set,
            // with the base URL, before the context loads. Storage written under the old UUID is moved first.
            let host = ext_host(&id);
            migrate_storage(&id, &host);
            ctx.setUniqueIdentifier(&NSString::from_str(&host));
            if let Some(u) = NSURL::URLWithString(&NSString::from_str(&format!("webkit-extension://{host}/"))) {
                ctx.setBaseURL(&u);
            }
            // The user chose to install these, so grant what they ask for up front.
            for p in ext.requestedPermissions().iter() {
                ctx.setPermissionStatus_forPermission(WKWebExtensionContextPermissionStatus::GrantedExplicitly, &p);
            }
            // `nativeMessaging` is optional in some manifests (Bitwarden's Chrome build), yet its code reads
            // `runtime.sendNativeMessage` without asking: WebKit hides the function until it is granted, and
            // the build then looped on the TypeError at 100% CPU. `unlimitedStorage` lifts the 10 MB
            // `storage.local` quota (NewsGuard exceeded it).
            for p in ext.optionalPermissions().iter() {
                if Some(&*p) == objc2_web_kit::WKWebExtensionPermissionNativeMessaging {
                    ctx.setPermissionStatus_forPermission(WKWebExtensionContextPermissionStatus::GrantedExplicitly, &p);
                }
            }
            if let Some(p) = objc2_web_kit::WKWebExtensionPermissionUnlimitedStorage {
                ctx.setPermissionStatus_forPermission(WKWebExtensionContextPermissionStatus::GrantedExplicitly, p);
            }
            for mp in ext.allRequestedMatchPatterns().iter() {
                ctx.setPermissionStatus_forMatchPattern(WKWebExtensionContextPermissionStatus::GrantedExplicitly, &mp);
            }
            // chrome.debugger runs over a native message port ("hush.debugger", see cdp.rs), and WebKit only lets an
            // extension with the nativeMessaging permission open one. Real hosts stay gated by the manifest check.
            if declares(&id, "debugger") && !declares(&id, "nativeMessaging") {
                ctx.setPermissionStatus_forPermission(WKWebExtensionContextPermissionStatus::GrantedExplicitly, &NSString::from_str("nativeMessaging"));
            }
            if !access.all {
                eprintln!("hush: extension {id} runs content scripts only on allowed sites ({} allowed)", access.hosts.len());
            }
            // Limited to some sites, it still asks for all of them (in the manifest it was shipped with).
            let broad = !access.all || ext.allRequestedMatchPatterns().iter().any(|mp| is_broad(&mp));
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
            LOADED.with(|l| {
                let mut l = l.borrow_mut();
                let at = at.unwrap_or(l.len()).min(l.len());
                l.insert(at, Loaded { id: id.clone(), name, ctx: ctx.clone(), default_all, broad });
            });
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
        if let Some(f) = then.borrow_mut().take() { f(); }
    });
    unsafe { WKWebExtension::extensionWithResourceBaseURL_completionHandler(&url, &block, MainThreadMarker::new().unwrap()) };
}

const SIDE_PANEL_APP: &str = "hush.sidepanel";

fn reply_copy(reply: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>) -> RcBlock<dyn Fn(*mut AnyObject, *mut NSError)> {
    reply.copy()
}

/// `{path, tabId}` from the shim's `sidePanel.open`: shows that page of the extension in the side-panel popover.
fn side_panel_request(msg: &AnyObject, x: &WKWebExtensionContext) -> bool {
    let Some(id) = LOADED.with(|l| l.borrow().iter().find(|l| ptr::eq(&*l.ctx, x)).map(|l| l.id.clone())) else { return false };
    let Some(path) = ns_dict_string(msg, "path") else { return false };
    let page = path.trim_start_matches('/');
    let file = page.split(['?', '#']).next().unwrap_or("");
    // Only a page inside the extension's own folder.
    if file.is_empty() || file.split('/').any(|c| c == "..") || !ext_dir().join(&id).join(file).is_file() {
        return false;
    }
    show_side_panel(&id, x, page);
    true
}

/// `{op: "launchWebAuthFlow", json, host}` from the shim's `identity` stub: see `identity.rs`.
fn identity_request(msg: &AnyObject, x: &WKWebExtensionContext, reply: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>) {
    let who = LOADED.with(|l| l.borrow().iter().find(|l| ptr::eq(&*l.ctx, x)).map(|l| (l.id.clone(), l.name.clone())));
    // Only an extension that asks for `identity` (any other one with nativeMessaging could reach this id too).
    let (Some((id, name)), Some("launchWebAuthFlow"), Some(json)) = (who.filter(|(id, _)| declares(id, "identity")), ns_dict_string(msg, "op").as_deref(), ns_dict_string(msg, "json")) else {
        let r = reply_copy(reply);
        r.call((ptr::null_mut(), Retained::as_ptr(&crate::nativemsg::ns_error("Unsupported identity request.")) as *mut NSError));
        return;
    };
    crate::identity::launch(&id, &name, &redirect_label(&id, x), &json, reply);
}

/// The `<label>` of the extension's `https://<label>.chromiumapp.org/` redirect, decided by Hush and never taken
/// from the message (an extension could otherwise name another extension's id and be handed its sign-in codes):
/// its Chrome id (which is also its runtime id, what `getRedirectURL` uses); else its runtime id; but for a folder
/// named like a Chrome id whose manifest `key` stands for another one, the id of that key (the folder name is not
/// to be trusted there).
fn redirect_label(id: &str, x: &WKWebExtensionContext) -> String {
    if let Some(cid) = chrome_id_of(x) { return cid; }
    if !is_chrome_id(id) { return ext_host(id); }
    let key = std::fs::read_to_string(ext_dir().join(id).join("manifest.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|m| m.get("key").and_then(|k| k.as_str()).map(String::from));
    // An unreadable key: no label, and `launch` refuses the flow.
    key.and_then(|k| crate::nativemsg::id_from_key(&k)).unwrap_or_default()
}

fn ns_dict_string(msg: &AnyObject, key: &str) -> Option<String> {
    let d = msg.downcast_ref::<objc2_foundation::NSDictionary>()?;
    let d: &objc2_foundation::NSDictionary<NSString, AnyObject> = unsafe { &*(d as *const objc2_foundation::NSDictionary as *const _) };
    d.objectForKey(&NSString::from_str(key)).and_then(|o| o.downcast::<NSString>().ok()).map(|s| s.to_string())
}

/// Whether the extension's manifest asks for `perm` (the manifest on disk, so that permissions WebKit does not
/// know, like `clipboardRead`, count too).
fn declares(id: &str, perm: &str) -> bool {
    std::fs::read_to_string(ext_dir().join(id).join("manifest.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|m| manifest_declares(&m, perm))
}

fn manifest_declares(m: &serde_json::Value, perm: &str) -> bool {
    // What `add_bridge_permission` put there is Hush's, not something the extension asked for.
    !string_list(m, "_hush_added_permissions").iter().any(|p| p == perm) && string_list(m, "permissions").iter().any(|p| p == perm)
}

/// WebKit gives an extension `runtime.sendNativeMessage` only with the `nativeMessaging` permission, and Hush
/// answers its own calls (`hush.identity`) over it. An extension that asks for `identity` gets the permission
/// added, noted in `_hush_added_permissions` so that `declares` still says what it really asked for, and
/// real native messaging hosts stay out of its reach. True when the manifest changed.
fn add_bridge_permission(m: &mut serde_json::Value) -> bool {
    let asked = |m: &serde_json::Value| string_list(m, "permissions");
    if !asked(m).iter().any(|p| p == "identity") || asked(m).iter().any(|p| p == "nativeMessaging") {
        return false;
    }
    let Some(o) = m.as_object_mut() else { return false };
    if let Some(serde_json::Value::Array(perms)) = o.get_mut("permissions") {
        perms.push(serde_json::json!("nativeMessaging"));
        o.insert("_hush_added_permissions".into(), serde_json::json!(["nativeMessaging"]));
        return true;
    }
    false
}

/// Whether extension `id` may use native messaging: it asks for `nativeMessaging`, outright or as an optional
/// permission (which `load_then` grants up front, as WebKit only shows the API once it is granted).
fn may_message_natively(id: &str) -> bool {
    std::fs::read_to_string(ext_dir().join(id).join("manifest.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|m| manifest_declares(&m, "nativeMessaging") || string_list(&m, "optional_permissions").iter().any(|p| p == "nativeMessaging"))
}

/// Answers for an extension with no real host behind it (a Safari app extension; Hush loads those without
/// their container app). Bitwarden's vault-timeout loop awaits a `sleep` answer the app gives after 10 s, and
/// its clipboard helpers send `copyToClipboard` / `readFromClipboard`; those two work through the system
/// pasteboard when the extension declares clipboardWrite / clipboardRead. Anything else fails after a second.
fn stand_in(msg: &AnyObject, x: &WKWebExtensionContext, reply: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>) {
    let cmd = ns_dict_string(msg, "command");
    let id = LOADED.with(|l| l.borrow().iter().find(|l| ptr::eq(&*l.ctx, x)).map(|l| l.id.clone())).unwrap_or_default();
    let reply = reply_copy(reply);
    let fail = |r: &RcBlock<dyn Fn(*mut AnyObject, *mut NSError)>| {
        // Chrome's text, which extensions match ("not found") to tell that no host is installed.
        let err = crate::nativemsg::ns_error(&crate::nativemsg::NmError::NotFound.message());
        r.call((ptr::null_mut(), Retained::as_ptr(&err) as *mut NSError));
    };
    match cmd.as_deref() {
        Some("copyToClipboard") if declares(&id, "clipboardWrite") => {
            let text = ns_dict_string(msg, "data").unwrap_or_default();
            unsafe {
                let pb = objc2_app_kit::NSPasteboard::generalPasteboard();
                pb.clearContents();
                pb.setString_forType(&NSString::from_str(&text), objc2_app_kit::NSPasteboardTypeString);
            }
            reply.call((ptr::null_mut(), ptr::null_mut()));
        }
        Some("readFromClipboard") if declares(&id, "clipboardRead") => {
            let text = unsafe { objc2_app_kit::NSPasteboard::generalPasteboard().stringForType(objc2_app_kit::NSPasteboardTypeString) }.unwrap_or_default();
            reply.call((Retained::as_ptr(&text) as *mut AnyObject, ptr::null_mut()));
        }
        other => {
            let (secs, ok) = native_reply(other);
            let later = RcBlock::new(move |_t: NonNull<objc2_foundation::NSTimer>| {
                if ok { reply.call((ptr::null_mut(), ptr::null_mut())) } else { fail(&reply) }
            });
            unsafe { objc2_foundation::NSTimer::scheduledTimerWithTimeInterval_repeats_block(secs, false, &later) };
        }
    }
}

/// Seconds to wait before answering a native message, and whether the answer is success. A `sleep`
/// command only asks the app to wait, which it does for 10 s. Everything else is unsupported, and
/// failing at once would send an extension that retries without pausing (Bitwarden's native-message
/// loop) round and round at full speed, so that failure comes after a second.
fn native_reply(command: Option<&str>) -> (f64, bool) {
    if command == Some("sleep") { (10.0, true) } else { (1.0, false) }
}

// ---------------- site access ----------------
//
// An extension asks for the sites it runs on with match patterns. A content script injected into
// every frame of every page (Phantom: 2.5 MB of JavaScript at document start) costs each page load
// a quarter of a second plus a tenth of one for every frame. So such an extension starts out
// limited to the sites the user allows, and every other extension keeps all sites. The Extensions
// menu switches either way, per extension.
//
// Only where content scripts run is limited. The extension is still granted everything it asks
// for: denying its requests for all sites would also take away the exemption from cross-origin
// checks that its own pages and background rely on. Instead `prepare` narrows the manifest's
// `content_scripts` to the allowed hosts before WebKit reads it, and the compat shim does the same
// for content scripts the extension registers while it runs. Changing the choice loads the
// extension again. A script the extension registered once and left registered (Phantom registers
// its own at every start, which is why this works for it) keeps the patterns it was registered with.

/// An extension whose static content scripts put this many bytes of JavaScript into every frame of
/// every site at document start starts out limited to allowed sites.
const HEAVY_INJECTION_BYTES: u64 = 1_000_000;

/// How long after the background of an extension loaded again for a changed choice its page is loaded
/// again: time to register the content scripts it adds while it runs (Phantom does within 0.15 s).
const SETTLE_SECS: f64 = 0.8;

/// Whether a match pattern covers every host (`<all_urls>`, `*://*/*`, `https://*/*`). For a live
/// pattern WebKit answers the same question (`is_broad`); this one reads the text in a manifest.
fn broad_pattern(p: &str) -> bool {
    p == "<all_urls>" || p.split_once("://").is_some_and(|(_, rest)| rest.split('/').next() == Some("*"))
}

fn string_list(v: &serde_json::Value, key: &str) -> Vec<String> {
    let list = v.get(key).and_then(|v| v.as_array());
    list.map(|l| l.iter().filter_map(|s| s.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// The manifest's content scripts as the extension shipped them. While they are narrowed
/// (`limit_content_scripts`), `content_scripts` holds the narrowed list and this the original.
fn original_content_scripts(manifest: &serde_json::Value) -> Option<&serde_json::Value> {
    manifest.get("_hush_content_scripts").or_else(|| manifest.get("content_scripts"))
}

/// Bytes of JavaScript the manifest's content scripts inject into every frame of every site at
/// document start. `size` gives the length of a file in the extension's folder.
fn all_frame_start_bytes(manifest: &serde_json::Value, size: impl Fn(&str) -> u64) -> u64 {
    let Some(scripts) = original_content_scripts(manifest).and_then(|c| c.as_array()) else { return 0 };
    scripts
        .iter()
        .filter(|s| s.get("all_frames").and_then(|v| v.as_bool()) == Some(true))
        .filter(|s| s.get("run_at").and_then(|v| v.as_str()) == Some("document_start"))
        .filter(|s| string_list(s, "matches").iter().any(|p| broad_pattern(p)))
        .flat_map(|s| string_list(s, "js"))
        .map(|f| size(&f))
        .sum()
}

/// Whether an extension in `dir` starts out with access to all sites: all but the heavy injectors.
fn default_all_sites(dir: &Path) -> bool {
    let manifest = std::fs::read(dir.join("manifest.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let size = |f: &str| std::fs::metadata(dir.join(f.trim_start_matches('/'))).map(|m| m.len()).unwrap_or(0);
    manifest.is_none_or(|m| all_frame_start_bytes(&m, size) < HEAVY_INJECTION_BYTES)
}

/// What an extension may do: the user's choice if there is one, else the default for its kind.
fn effective_access(saved: Option<&SiteAccess>, default_all: bool) -> SiteAccess {
    saved.cloned().unwrap_or(SiteAccess { all: default_all, hosts: Vec::new() })
}

fn toggled_host(mut a: SiteAccess, host: &str) -> SiteAccess {
    match a.hosts.iter().position(|h| h == host) {
        Some(i) => {
            a.hosts.remove(i);
        }
        None => a.hosts.push(host.to_string()),
    }
    a
}

fn toggled_all(mut a: SiteAccess) -> SiteAccess {
    a.all = !a.all;
    a
}

/// A hostname that can go in a `*://host/*` pattern, with `*.` in front for its subdomains too.
/// settings.json can be edited by hand, so nothing else is let through.
fn valid_host(h: &str) -> bool {
    let h = h.strip_prefix("*.").unwrap_or(h);
    !h.is_empty() && h.split('.').all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
}

/// The host of an http(s) address, the only kind of site an extension can be allowed on.
fn site_host(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str().filter(|_| matches!(u.scheme(), "http" | "https"))?;
    Some(host.to_string()).filter(|h| valid_host(h))
}

/// The patterns of a content script that may run on `hosts` only: a pattern for every site becomes
/// one per host with the same scheme and path (`https://*/*` gives `https://host/*`,
/// `*://*/*.pdf` gives `*://host/*.pdf`, none for `file:`), and patterns for particular sites stay.
fn narrowed_matches(matches: &[String], hosts: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in matches {
        let mut add = |q: String| {
            if !out.contains(&q) {
                out.push(q);
            }
        };
        if !broad_pattern(p) {
            add(p.clone());
            continue;
        }
        let (scheme, path) = match p.split_once("://") {
            Some((s, rest)) if p != "<all_urls>" => (s, rest.find('/').map_or("/*", |i| &rest[i..])),
            _ => ("*", "/*"),
        };
        if scheme != "file" {
            hosts.iter().filter(|h| valid_host(h)).for_each(|h| add(format!("{scheme}://{h}{path}")));
        }
    }
    out
}

/// `content_scripts` limited to `hosts`. A script left with nothing to match is dropped: an empty
/// `matches` is not valid.
fn narrowed_content_scripts(original: &serde_json::Value, hosts: &[String]) -> serde_json::Value {
    let Some(list) = original.as_array() else { return original.clone() };
    let narrowed = list.iter().filter_map(|script| {
        let matches = narrowed_matches(&string_list(script, "matches"), hosts);
        let mut script = script.clone();
        script.as_object_mut()?.insert("matches".into(), serde_json::json!(matches));
        (!matches.is_empty()).then_some(script)
    });
    serde_json::Value::Array(narrowed.collect())
}

/// Set the manifest's content scripts for `access`: the ones the extension shipped with, or those
/// cut down to the allowed hosts. While they are cut down the shipped list is kept as
/// `_hush_content_scripts`. With no script left the list goes: WebKit warns about an empty one.
/// Returns whether the manifest changed.
fn limit_content_scripts(m: &mut serde_json::Value, access: &SiteAccess) -> bool {
    let Some(original) = original_content_scripts(m).cloned() else { return false };
    let narrowed = if access.all { original.clone() } else { narrowed_content_scripts(&original, &access.hosts) };
    let nothing_left = narrowed != original && narrowed.as_array().is_some_and(|l| l.is_empty());
    let want = (!nothing_left).then_some(narrowed);
    let mut changed = m.get("content_scripts") != want.as_ref();
    if changed {
        match &want {
            Some(w) => m["content_scripts"] = w.clone(),
            None => {
                m.as_object_mut().map(|o| o.remove("content_scripts"));
            }
        }
    }
    if want.as_ref() == Some(&original) {
        changed |= m.as_object_mut().is_some_and(|o| o.remove("_hush_content_scripts").is_some());
    } else if m.get("_hush_content_scripts") != Some(&original) {
        m["_hush_content_scripts"] = original;
        changed = true;
    }
    changed
}

/// What the compat shim is told about the sites, as the first line of hush-compat.js: the allowed
/// hosts, or nothing for an extension that has all sites.
fn sites_config(access: &SiteAccess) -> String {
    if access.all {
        return String::new();
    }
    let hosts: Vec<&String> = access.hosts.iter().filter(|h| valid_host(h)).collect();
    format!("globalThis.__hushSites = {};\n", serde_json::to_string(&hosts).unwrap_or_else(|_| "[]".into()))
}

fn is_broad(mp: &WKWebExtensionMatchPattern) -> bool {
    unsafe { mp.matchesAllHosts() || mp.matchesAllURLs() }
}

fn access_of(l: &Loaded) -> SiteAccess {
    effective_access(store::settings().ext_site_access.get(&l.id), l.default_all)
}

/// Menu: allow extension `id` on `host`, or stop allowing it.
pub fn toggle_site_host(id: &str, host: &str) {
    if valid_host(host) {
        change_access(id, |a| toggled_host(a, host));
    }
}

/// Menu: switch extension `id` between all sites and only the allowed ones.
pub fn toggle_all_sites(id: &str) {
    change_access(id, toggled_all);
}

fn change_access(id: &str, change: impl FnOnce(SiteAccess) -> SiteAccess) {
    let found = LOADED.with(|l| l.borrow().iter().find(|e| e.id == id).map(|e| (access_of(e), e.default_all)));
    let Some((old, default_all)) = found else { return };
    let new = change(old);
    store::update_settings(|s| {
        if new == effective_access(None, default_all) {
            s.ext_site_access.remove(id);
        } else {
            s.ext_site_access.insert(id.to_string(), new.clone());
        }
    });
    // Content scripts are set up as the extension loads, so load it again (in the same place, so that its
    // button stays where it was), and then the page the user is looking at.
    let page = crate::app::front_window().filter(|w| !w.is_private()).and_then(|w| w.active_webview());
    let at = unload(id);
    let id2 = id.to_string();
    load_then(&ext_dir().join(id), id, at, Some(Box::new(move || reload_after_background(&id2, page))));
}

/// Load `page` again once the background of extension `id` is up (loading it if nothing has yet), and
/// has had `SETTLE_SECS` to register its content scripts.
fn reload_after_background(id: &str, page: Option<Retained<WKWebView>>) {
    let (Some(ctx), Some(page)) = (find(id), page) else { return };
    let up = RcBlock::new(move |_err: *mut NSError| {
        let page = page.clone();
        let reload = RcBlock::new(move |_t: NonNull<objc2_foundation::NSTimer>| unsafe {
            page.reload();
        });
        unsafe { objc2_foundation::NSTimer::scheduledTimerWithTimeInterval_repeats_block(SETTLE_SECS, false, &reload) };
    });
    unsafe { ctx.loadBackgroundContentWithCompletionHandler(&up) };
}

/// The host of the front window's current tab, if it is a site an extension can be allowed on.
fn current_host() -> Option<String> {
    crate::app::front_window().filter(|w| !w.is_private()).and_then(|w| w.active_tab()).and_then(|t| site_host(&t.url()))
}

/// Dev: HUSH_DEV_SITES="open:<url>@<s>;private:<url>@<s>;allow:<id>:<host or current>@<s>;all:<id>@<s>;state:<id>@<s>;blocker:<host>@<s>;menu@<s>;quit@<s>"
/// opens a tab or a private window, runs the Extensions menu's site-access actions, prints an
/// extension's access or the menu, switches the blocker off or on for a host, or quits, `<s>` seconds
/// after launch.
fn dev_sites(mtm: MainThreadMarker) {
    let Ok(script) = std::env::var("HUSH_DEV_SITES") else { return };
    for step in script.split(';').filter(|s| !s.is_empty()) {
        let (what, secs) = step.rsplit_once('@').unwrap_or((step, "12"));
        let what = what.to_string();
        let run = RcBlock::new(move |_t: NonNull<objc2_foundation::NSTimer>| {
            let (cmd, arg) = what.split_once(':').unwrap_or((&what, ""));
            let (id, host) = arg.split_once(':').unwrap_or((arg, ""));
            match cmd {
                "open" => if let Some(w) = crate::app::front_window() { w.open_in_new_tab(arg, true) },
                "blocker" => crate::privacy::toggle_allow(arg),
                "private" => {
                    let w = crate::app::new_window(mtm, true, false);
                    w.open_in_new_tab(arg, true);
                    w.show();
                }
                "allow" => toggle_site_host(id, &if host == "current" { current_host().unwrap_or_default() } else { host.to_string() }),
                "all" => toggle_all_sites(id),
                "state" => print_site_state(id),
                "menu" => {
                    let menu = NSMenu::new(mtm);
                    fill_menu(&menu, mtm);
                    for i in menu.itemArray().iter() {
                        eprintln!("hush: menu [{}] {:?} enabled={}", if i.state() == NSControlStateValueOn { "x" } else { " " }, i.title().to_string(), i.isEnabled());
                    }
                }
                "quit" => objc2_app_kit::NSApplication::sharedApplication(mtm).terminate(None),
                _ => eprintln!("hush: dev sites: unknown step {what}"),
            }
        });
        unsafe { objc2_foundation::NSTimer::scheduledTimerWithTimeInterval_repeats_block(secs.parse().unwrap_or(12.0), false, &run) };
    }
}

fn print_site_state(id: &str) {
    let Some((ctx, access)) = LOADED.with(|l| l.borrow().iter().find(|e| e.id == id).map(|e| (e.ctx.clone(), access_of(e)))) else {
        return eprintln!("hush: site access {id}: not loaded");
    };
    let manifest = std::fs::read(ext_dir().join(id).join("manifest.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let scripts = manifest.as_ref().and_then(|m| m.get("content_scripts")).and_then(|c| c.as_array());
    let matches = scripts.map(|a| a.iter().map(|s| s["matches"].to_string()).collect::<Vec<_>>().join(" | "));
    eprintln!("hush: site access {id}: {access:?} content_scripts matches: {}", matches.unwrap_or_default());
    unsafe {
        for mp in ctx.webExtension().allRequestedMatchPatterns().iter() {
            eprintln!("hush:   requested {} allHosts={} status={:?}", mp.string(), mp.matchesAllHosts(), ctx.permissionStatusForMatchPattern(&mp));
        }
    }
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

/// The identifier of extension `id` as WebKit sees it: its `runtime.id` and the host of its pages. A Chrome
/// extension keeps its Chrome id (32 letters a to p, the folder name), so code that matches its own page
/// addresses against `runtime.id` works; anything else gets a lowercase stable UUID (hosts are lowercase,
/// and `runtime.id` has to equal the host).
fn ext_host(id: &str) -> String {
    if is_chrome_id(id) { id.to_string() } else { stable_uuid(id).to_lowercase() }
}

/// What to do with the storage folders of one extension context, given the names in WebKit's
/// per-controller folder: `Some((from, to))` renames the folder written under the old identifier
/// (`stable_uuid`) to the new one. Nothing happens when the new folder exists already, or when there
/// is no old one. A change of letter case only (appex extensions) is a rename too: the disk
/// ignores case, so `exists("new")` alone would wrongly say it is there already.
fn storage_rename(names: &[String], old: &str, new: &str) -> Option<(String, String)> {
    if old == new || names.iter().any(|n| n == new) {
        return None;
    }
    names.iter().any(|n| n == old).then(|| (old.to_string(), new.to_string()))
}

/// Move extension `id`'s `storage.local` (and its permission state) from the folder of its old
/// identifier to that of `host`, before WebKit opens it. WebKit keeps it at
/// `~/Library/WebKit/<bundle id>/WebExtensions/<controller id>/<identifier>/`. Never deletes anything.
fn migrate_storage(id: &str, host: &str) {
    let (Some(home), Some(bundle)) = (std::env::var_os("HOME"), objc2_foundation::NSBundle::mainBundle().bundleIdentifier()) else { return };
    let Some(store) = store::settings().extension_store_id else { return };
    let dir = PathBuf::from(home).join("Library/WebKit").join(bundle.to_string()).join("WebExtensions").join(store);
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let names: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    if let Some((from, to)) = storage_rename(&names, &stable_uuid(id), host) {
        match std::fs::rename(dir.join(&from), dir.join(&to)) {
            Ok(()) => eprintln!("hush: extension {id}: moved its storage {from} -> {to}"),
            Err(e) => eprintln!("hush: extension {id}: could not move its storage {from} -> {to}: {e}"),
        }
    }
}

/// Add the context-menu items of every loaded extension for `tab` to `menu` (a page's right-click menu).
pub fn add_menu_items(menu: &NSMenu, tab: &HushTab) {
    if private_window(tab.window().as_deref()) {
        return;
    }
    let items: Vec<Retained<NSMenuItem>> = LOADED.with(|l| {
        l.borrow().iter().flat_map(|x| unsafe { x.ctx.menuItemsForTab(tab_obj(tab)).iter().collect::<Vec<_>>() }).collect()
    });
    for (i, item) in items.iter().enumerate() {
        if i == 0 {
            menu.addItem(&NSMenuItem::separatorItem(MainThreadMarker::from(menu)));
        }
        menu.addItem(item);
    }
}

/// Run the command of an extension whose shortcut `event` is (the keys of `commands` in a manifest).
fn perform_command_for_event(event: &NSEvent) -> bool {
    if LOADED.with(|l| l.borrow().is_empty()) {
        return false;
    }
    // Only with a modifier: a bare key is typing, whatever an extension binds it to.
    let mods = event.modifierFlags();
    if !mods.intersects(NSEventModifierFlags::Command | NSEventModifierFlags::Control | NSEventModifierFlags::Option) {
        return false;
    }
    // Extensions don't see private windows: a command there would act on a tab of another window.
    if crate::app::front_window().is_some_and(|w| w.is_private()) {
        return false;
    }
    // Hush's own shortcuts win, as Chrome's do: an extension can't take Cmd+T or Cmd+W.
    let Some(mtm) = MainThreadMarker::new() else { return false };
    let chars = event.charactersIgnoringModifiers().map(|s| s.to_string()).unwrap_or_default();
    let menu = objc2_app_kit::NSApplication::sharedApplication(mtm).mainMenu();
    if menu.is_some_and(|m| menu_has_key(&m, &chars, mods)) {
        return false;
    }
    LOADED.with(|l| l.borrow().iter().any(|x| unsafe { x.ctx.performCommandForEvent(event) }))
}

/// Whether a visible item of `menu` (or of its submenus) has the shortcut `chars` + `mods`.
fn menu_has_key(menu: &NSMenu, chars: &str, mods: NSEventModifierFlags) -> bool {
    menu.itemArray().iter().any(|i| {
        !i.isHidden()
            && (i.submenu().is_some_and(|s| menu_has_key(&s, chars, mods))
                || key_matches(&i.keyEquivalent().to_string(), i.keyEquivalentModifierMask(), chars, mods))
    })
}

/// Whether a menu key equivalent (`key`, `key_mods`) is the key-down `chars` (`charactersIgnoringModifiers`,
/// which keeps Shift's effect) with `mods`. An upper-case letter in a menu means Shift; for other characters
/// Shift is part of the character itself (`{` is Shift+[).
fn key_matches(key: &str, key_mods: NSEventModifierFlags, chars: &str, mods: NSEventModifierFlags) -> bool {
    let four = NSEventModifierFlags::Command | NSEventModifierFlags::Control | NSEventModifierFlags::Option | NSEventModifierFlags::Shift;
    let (mut key_mods, mut mods) = (key_mods & four, mods & four);
    if key.is_empty() || chars.is_empty() {
        return false;
    }
    let mut key = key.to_string();
    if key.chars().count() == 1 && key.chars().all(|c| c.is_alphabetic()) {
        if key.chars().all(|c| c.is_uppercase()) {
            key_mods |= NSEventModifierFlags::Shift;
        }
        key = key.to_lowercase();
    } else {
        key_mods &= !NSEventModifierFlags::Shift;
        mods &= !NSEventModifierFlags::Shift;
    }
    key == chars.to_lowercase() && key_mods == mods
}

/// Let extension keyboard shortcuts through to the extensions before the pages see them (after Hush's menus).
fn install_key_monitor() {
    let block = RcBlock::new(|e: NonNull<NSEvent>| -> *mut NSEvent {
        let event = unsafe { e.as_ref() };
        if perform_command_for_event(event) { ptr::null_mut() } else { e.as_ptr() }
    });
    let monitor = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block) };
    // The monitor lives as long as the app does.
    std::mem::forget(monitor);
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

/// `chrome-extension://<id>/…` as that extension's `webkit-extension://` URL, when it is installed, loaded and
/// enabled. `initiator` is the origin of the web page that started the navigation, None when Hush did (address
/// bar, a tab an extension opened). Then any page of the extension may open; a web page gets only what the
/// extension's web_accessible_resources list for its origin.
pub fn webkit_url_for(url: &str, initiator: Option<&str>) -> Option<String> {
    let (id, rest) = crate::extnav::parse(url)?;
    let mapped = crate::extnav::to_webkit(url)?;
    let ctx = find(&id)?;
    if chrome_id_of(&ctx).as_deref() != Some(&id) || store::settings().disabled_extensions.contains(&id) {
        return None;
    }
    if let Some(origin) = initiator {
        let manifest: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(ext_dir().join(&id).join("manifest.json")).ok()?).ok()?;
        if !crate::extnav::web_accessible(&manifest, &crate::extnav::clean_path(rest)?, origin) {
            return None;
        }
    }
    Some(mapped)
}

/// What the address bar loads for `url`: a `chrome-extension://` page of a loaded extension becomes its
/// `webkit-extension://` page (not in a private window, which has no extensions).
pub fn address_bar_url(url: &str, private: bool) -> String {
    if private { return url.to_string() }
    webkit_url_for(url, None).unwrap_or_else(|| url.to_string())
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

/// The Chrome extension id (32 letters a-p) of a loaded extension, which is its folder name when it came from
/// Chrome. None for Safari app extensions (`appex.*`), anything else, and a folder whose name disagrees with the
/// id its manifest `key` stands for. Native messaging trusts only this, never anything in a message.
fn chrome_id_of(ctx: &WKWebExtensionContext) -> Option<String> {
    let id = LOADED.with(|l| l.borrow().iter().find(|x| ptr::eq(&*x.ctx, ctx)).map(|x| x.id.clone()))?;
    if !is_chrome_id(&id) { return None; }
    let key = std::fs::read_to_string(ext_dir().join(&id).join("manifest.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|m| m.get("key").and_then(|k| k.as_str()).map(String::from));
    match key {
        Some(k) if crate::nativemsg::id_from_key(&k).as_deref() != Some(&id) => None,
        _ => Some(id),
    }
}

fn is_chrome_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// Page-world script that makes `chrome` an alias of `browser` on the web pages the installed extensions
/// accept in `externally_connectable.matches` (WebKit only exposes `browser` there). None if there are none.
pub fn chrome_alias_script() -> Option<String> {
    let mut patterns: Vec<String> = Vec::new();
    let disabled = store::settings().disabled_extensions;
    for e in std::fs::read_dir(ext_dir()).ok()?.flatten() {
        if disabled.contains(&e.file_name().to_string_lossy().to_string()) { continue; }
        let Ok(text) = std::fs::read_to_string(e.path().join("manifest.json")) else { continue };
        let Ok(m) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
        patterns.extend(string_list(&m["externally_connectable"], "matches"));
    }
    patterns.sort();
    patterns.dedup();
    if patterns.is_empty() { return None; }
    Some(include_str!("../assets/chrome-alias.js").replacen("/*PATTERNS*/[]", &serde_json::to_string(&patterns).ok()?, 1))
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
    /// The extension whose page it shows.
    id: String,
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
        PANEL.with(|p| *p.borrow_mut() = Some(Panel { id: id.to_string(), pop, action: action.map(|a| a.retain()), _ui: ui }));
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
    // The site-access items are enabled or not by what they are for, not by their target.
    menu.setAutoenablesItems(false);
    let host = current_host();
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
        let access = LOADED.with(|l| l.borrow().iter().find(|x| x.id == *id && x.broad).map(access_of));
        if let Some(access) = access {
            add_site_items(menu, mtm, id, &access, host.as_deref());
        }
    }
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    let add = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), ns_string!("Install Unpacked Extension…"), Some(sel!(installExtensionFolder:)), &NSString::new())
    };
    menu.addItem(&add);
}

/// Under an extension that asks for every site: allow it on the current site, allow it on all sites.
fn add_site_items(menu: &NSMenu, mtm: MainThreadMarker, id: &str, access: &SiteAccess, host: Option<&str>) {
    let Some(delegate) = DELEGATE.with(|d| d.get().cloned()) else { return };
    let add = |title: String, action: Sel, represents: String, on: bool, enabled: bool| {
        let it = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(&title), Some(action), &NSString::new()) };
        let s = NSString::from_str(&represents);
        unsafe {
            it.setTarget(Some(&delegate));
            it.setRepresentedObject(Some(&*s as &AnyObject));
        }
        it.setEnabled(enabled);
        if on { it.setState(NSControlStateValueOn); }
        menu.addItem(&it);
    };
    // With all sites allowed, the current one is too and there is nothing to choose.
    let here = access.all || host.is_some_and(|h| access.hosts.iter().any(|a| a == h));
    add(format!("    Allow on {}", host.unwrap_or("This Site")), sel!(toggleSiteHost:), format!("{id}\n{}", host.unwrap_or_default()), here, host.is_some() && !access.all);
    add("    Allow on All Sites".into(), sel!(toggleAllSites:), id.to_string(), access.all, true);
}

fn represented(item: &NSMenuItem) -> Option<String> {
    item.representedObject()?.downcast::<NSString>().ok().map(|s| s.to_string())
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
    } else {
        unload(id);
    }
}

/// Unload extension `id`. Returns its place in the list of loaded ones.
fn unload(id: &str) -> Option<usize> {
    let ctx = find(id)?;
    crate::identity::cancel_for(id);
    crate::cdp::cancel_for(id);
    // Close its side-panel popover first, without telling WebKit to close the popup: once the context is
    // unloaded its action is gone, and `closePopup` on it from the popover's close callback crashed.
    let panel = PANEL.with(|p| {
        let mut p = p.borrow_mut();
        if p.as_ref().is_some_and(|x| x.id == id) { p.take() } else { None }
    });
    if let Some(panel) = panel {
        panel.pop.setDelegate(None);
        panel.pop.close();
    }
    let at = LOADED.with(|l| l.borrow().iter().position(|x| x.id == id));
    if let Some(c) = controller() {
        unsafe { let _ = c.unloadExtensionContext_error(&ctx); }
    }
    LOADED.with(|l| l.borrow_mut().retain(|x| x.id != id));
    for w in crate::app::windows() { refresh_buttons(&w); }
    at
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

        /// `runtime.sendNativeMessage(host, message)`. Chrome-build extensions that declare `nativeMessaging`
        /// reach the real host their `allowed_origins` names (see `nativemsg`). `hush.sidepanel` is Hush's
        /// private channel for the shim's `sidePanel.open`. Safari app extensions have no Chrome id and no
        /// container app here, so they get the stand-ins in `stand_in`: Bitwarden's `sleep` pacing and its
        /// clipboard commands.
        #[unsafe(method(webExtensionController:sendMessage:toApplicationWithIdentifier:forExtensionContext:replyHandler:))]
        fn native_message(&self, _c: &WKWebExtensionController, msg: &AnyObject, app: Option<&NSString>, x: &WKWebExtensionContext, reply: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>) {
            let app = app.map(|a| a.to_string());
            if app.as_deref() == Some(SIDE_PANEL_APP) {
                let ok = side_panel_request(msg, x);
                let r = reply_copy(reply);
                if ok { r.call((ptr::null_mut(), ptr::null_mut())) } else { r.call((ptr::null_mut(), Retained::as_ptr(&crate::nativemsg::ns_error("Cannot open that side panel.")) as *mut NSError)) }
                return;
            }
            if app.as_deref() == Some(crate::identity::APP) {
                identity_request(msg, x, reply);
                return;
            }
            // A real host only when one is installed under that name. Otherwise the stand-in answers, paced:
            // Bitwarden's Chrome build runs its Safari code under Hush's Safari user agent and loops on `sleep`
            // to `com.bitwarden.desktop`, which has no host; an instant "not found" spun it at 100% CPU.
            if let Some(cid) = chrome_id_of(x).filter(|id| may_message_natively(id)) {
                if app.as_deref().is_some_and(|name| crate::nativemsg::has_host(name, &cid)) {
                    crate::nativemsg::send_once(msg, app.as_deref(), Some(&cid), reply);
                    return;
                }
            }
            stand_in(msg, x, reply);
        }

        /// `runtime.connectNative(host)`: a long-lived connection to a native messaging host.
        #[unsafe(method(webExtensionController:connectUsingMessagePort:forExtensionContext:completionHandler:))]
        fn native_connect(&self, _c: &WKWebExtensionController, port: &objc2_web_kit::WKWebExtensionMessagePort, x: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            // The debugger bridge is answered in-process, before any host lookup, and only for an extension that
            // declares `debugger`.
            if unsafe { port.applicationIdentifier() }.is_some_and(|a| a.to_string() == crate::cdp::APP) {
                let id = LOADED.with(|l| l.borrow().iter().find(|l| ptr::eq(&*l.ctx, x)).map(|l| l.id.clone())).filter(|id| declares(id, "debugger"));
                if let Some(id) = id {
                    crate::cdp::connect(port, &id, &ext_host(&id), done);
                } else {
                    done.call((Retained::as_ptr(&crate::nativemsg::ns_error("This extension does not have the debugger permission.")) as *mut NSError,));
                }
                return;
            }
            let id = chrome_id_of(x).filter(|id| may_message_natively(id));
            crate::nativemsg::connect(port, id.as_deref(), done);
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

    // Targets of the site-access items in the Extensions menu (see `add_site_items`).
    impl ExtDelegate {
        #[unsafe(method(toggleSiteHost:))]
        fn menu_site_host(&self, sender: &NSMenuItem) {
            if let Some((id, host)) = represented(sender).as_deref().and_then(|s| s.split_once('\n')) {
                toggle_site_host(id, host);
            }
        }

        #[unsafe(method(toggleAllSites:))]
        fn menu_all_sites(&self, sender: &NSMenuItem) {
            if let Some(id) = represented(sender) {
                toggle_all_sites(&id);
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
  // `in` agrees with the property read: made-up events are there, other names are not.
  "onUpdateAvailable" in c.runtime,
  "onHistoryStateUpdated" in c.webNavigation,
  "onclick" in c.runtime,
  "notAnEvent" in c.runtime,
].join(","));
"#
        .replace("__COMPAT__", COMPAT_JS);
        let file = std::env::temp_dir().join(format!("hush-compat-test-{}.js", std::process::id()));
        std::fs::write(&file, harness).unwrap();
        let out = std::process::Command::new(jsc).arg(&file).output().unwrap();
        std::fs::remove_file(&file).ok();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "function,function,true,true,true,bound,undefined,true,update,function,undefined,true,true,false,false",
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Namespaces and members WebKit lacks are filled in, and only when it lacks them.
    #[test]
    fn compat_shim_adds_missing_namespaces_and_members() {
        let jsc = "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";
        if !Path::new(jsc).exists() {
            eprintln!("skipped: no jsc");
            return;
        }
        let harness = r#"
const ev = { addListener() {}, removeListener() {} };
let created = null;
let disconnect = null;
let removed = null;
const ownCommands = { getAll: () => "own" };
const native = {
  runtime: {
    id: "ext", getManifest: () => ({ name: "N", version: "1.2", permissions: ["tabs"] }), onInstalled: ev,
    lastError: null,
    connectNative: () => ({
      error: { message: "Specified native messaging host not found." },
      onDisconnect: { addListener(f) { disconnect = f; }, removeListener(f) { removed = f === disconnect; }, hasListener(f) { return f === disconnect; } },
    }),
  },
  alarms: { create(...a) { created = a; return Promise.resolve(); } },
  tabs: { query() {}, highlight: () => "own highlight" },
  i18n: { getMessage() {} },
  contextMenus: { create() {}, ContextType: "own" },
  scripting: { registerContentScripts() {} },
  action: { setPopup() {} },
  commands: ownCommands,
};
globalThis.chrome = native;
__COMPAT__
const c = globalThis.chrome;
const out = [];
out.push("commands-own=" + (c.commands === ownCommands));
out.push("mgmt=" + JSON.stringify([c.management.getSelf.length >= 0, typeof c.management.uninstallSelf]));
out.push("theme=" + typeof c.theme.update + typeof c.theme.reset);
out.push("cookies=" + typeof c.cookies.getAll + typeof c.cookies.onChanged.addListener);
out.push("privacy=" + typeof c.privacy.services.passwordSavingEnabled.get + typeof c.privacy.network.webRTCIPHandlingPolicy.set + typeof c.privacy.websites.thirdPartyCookiesAllowed.onChange.addListener);
out.push("tabs=" + typeof c.tabs.group + typeof c.tabs.ungroup + c.tabs.highlight());
out.push("detect=" + typeof c.i18n.detectLanguage);
out.push("ctx=" + c.contextMenus.ContextType + "," + c.contextMenus.ItemType.CHECKBOX);
out.push("worlds=" + c.scripting.ExecutionWorld.MAIN + c.scripting.StyleOrigin.USER);
out.push("noreg=" + typeof c.scripting.registerContentScripts);
out.push("settings-in=" + typeof c.action.getUserSettings);
out.push("idle=" + typeof c.idle.queryState);
const jobs = [
  c.management.getSelf().then((s) => out.push("self=" + s.name + s.version + s.id)),
  c.management.uninstallSelf().then(() => out.push("uninstall resolved"), (e) => out.push("uninstall rejected")),
  c.cookies.getAll({}).then((x) => out.push("cookies=" + JSON.stringify(x))),
  c.cookies.get({}).then((x) => out.push("cookie=" + x)),
  c.cookies.set({}).then(() => out.push("set resolved"), () => out.push("set rejected")),
  c.privacy.services.safeBrowsingEnabled.get({}).then((x) => out.push("priv=" + JSON.stringify(x))),
  c.privacy.services.safeBrowsingEnabled.set({ value: true }).then(() => out.push("pset resolved"), () => out.push("pset rejected")),
  c.action.getUserSettings().then((x) => out.push("userSettings=" + JSON.stringify(x))),
  c.runtime.requestUpdateCheck().then((x) => out.push("update=" + x.status)),
  c.idle.queryState(60).then((x) => out.push("idle=" + x)),
  c.i18n.detectLanguage("hi").then((x) => out.push("lang=" + JSON.stringify(x))),
  new Promise((done) => c.alarms.create("a", { delayInMinutes: 1 }, () => { out.push("alarm cb"); done(); })),
];
Promise.all(jobs).then(() => {
  out.push("alarm args=" + JSON.stringify(created));
  const port = c.runtime.connectNative("host");
  const onGone = (p) => out.push("lastError=" + (c.runtime.lastError && c.runtime.lastError.message));
  port.onDisconnect.addListener(onGone);
  out.push("has=" + port.onDisconnect.hasListener(onGone));
  disconnect(port);
  out.push("after=" + c.runtime.lastError);
  port.onDisconnect.removeListener(onGone);
  out.push("removed=" + removed);
  print(out.join("\n"));
});
"#
        .replace("__COMPAT__", COMPAT_JS);
        let file = std::env::temp_dir().join(format!("hush-compat-test2-{}.js", std::process::id()));
        std::fs::write(&file, harness).unwrap();
        let out = std::process::Command::new(jsc).arg(&file).output().unwrap();
        std::fs::remove_file(&file).ok();
        let got = String::from_utf8_lossy(&out.stdout).to_string();
        for want in [
            "commands-own=true",
            "theme=functionfunction",
            "cookies=functionfunction",
            "privacy=functionfunctionfunction",
            "tabs=functionfunctionown highlight",
            "detect=function",
            "ctx=own,CHECKBOX",
            "worlds=MAINUSER",
            "settings-in=function",
            "idle=function",
            "self=N1.2ext",
            "uninstall rejected",
            "cookies=[]",
            "cookie=null",
            "set rejected",
            r#"priv={"value":false,"levelOfControl":"not_controllable"}"#,
            "pset rejected",
            r#"userSettings={"isOnToolbar":true}"#,
            "update=no_update",
            "idle=active",
            r#"lang={"isReliable":false,"languages":[]}"#,
            "alarm cb",
            r#"alarm args=["a",{"delayInMinutes":1}]"#,
            "lastError=Specified native messaging host not found.",
            "after=null",
            "has=true",
            "removed=true",
        ] {
            assert!(got.lines().any(|l| l == want), "missing {want:?} in:\n{got}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
        }
    }

    /// The shim's identity stub: redirect URL, both call forms, Chrome's errors, and what goes to Hush.
    #[test]
    fn compat_shim_identity_flows() {
        let jsc = "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";
        if !Path::new(jsc).exists() {
            eprintln!("skipped: no jsc");
            return;
        }
        let harness = r#"
const sent = [];
globalThis.__hushChromeId = "abcdefghijklmnopabcdefghijklmnop";
const native = {
  runtime: {
    id: "A8456F4D-D9D0-4351-8E53-F474A8681BC5", getManifest: () => ({}), lastError: null,
    connectNative() {},
    sendNativeMessage(app, msg) {
      sent.push(app + " " + JSON.stringify(msg));
      const d = JSON.parse(msg.json);
      return d.url.includes("deny") ? Promise.reject(new Error("Invalid call to runtime.sendNativeMessage(). The user did not approve access.")) : Promise.resolve({ url: "https://abcdefghijklmnopabcdefghijklmnop.chromiumapp.org/cb?code=xyz" });
    },
  },
};
globalThis.chrome = native;
__COMPAT__
const c = globalThis.chrome, out = [];
out.push("redirect=" + c.identity.getRedirectURL("cb") + " " + c.identity.getRedirectURL("/cb/x") + " " + c.identity.getRedirectURL());
(async () => {
  out.push("promise=" + await c.identity.launchWebAuthFlow({ url: "https://idp.example/auth", interactive: true, timeoutMsForNonInteractive: 500 }));
  try { await c.identity.launchWebAuthFlow({ url: "https://idp.example/deny" }); } catch (e) { out.push("rejected=" + e.message); }
  await new Promise((done) => { const r = c.identity.launchWebAuthFlow({ url: "https://idp.example/auth" }, (u) => { out.push("cb=" + u + " lastError=" + c.runtime.lastError); done(); }); out.push("cbReturn=" + r); });
  await new Promise((done) => c.identity.launchWebAuthFlow({ url: "https://idp.example/deny" }, (u) => { out.push("cbErr=" + u + " " + (c.runtime.lastError && c.runtime.lastError.message)); done(); }));
  out.push("after=" + c.runtime.lastError);
  try { await c.identity.getAuthToken({ interactive: true }); } catch (e) { out.push("token=" + e.message); }
  out.push("profile=" + JSON.stringify(await c.identity.getProfileUserInfo()));
  try { await c.identity.launchWebAuthFlow(); } catch (e) { out.push("noargs=" + e.name); }
  out.push(...sent);
  print(out.join("\n"));
})();
"#
        .replace("__COMPAT__", COMPAT_JS);
        let file = std::env::temp_dir().join(format!("hush-compat-test3-{}.js", std::process::id()));
        std::fs::write(&file, harness).unwrap();
        let out = std::process::Command::new(jsc).arg(&file).output().unwrap();
        std::fs::remove_file(&file).ok();
        let got = String::from_utf8_lossy(&out.stdout).to_string();
        let id = "abcdefghijklmnopabcdefghijklmnop";
        for want in [
            format!("redirect=https://{id}.chromiumapp.org/cb https://{id}.chromiumapp.org/cb/x https://{id}.chromiumapp.org/"),
            format!("promise=https://{id}.chromiumapp.org/cb?code=xyz"),
            "rejected=The user did not approve access.".to_string(),
            format!("cb=https://{id}.chromiumapp.org/cb?code=xyz lastError=null"),
            "cbReturn=undefined".to_string(),
            "cbErr=undefined The user did not approve access.".to_string(),
            "after=null".to_string(),
            "token=The user is not signed in.".to_string(),
            r#"profile={"email":"","id":""}"#.to_string(),
            "noargs=TypeError".to_string(),
            r#"hush.identity {"op":"launchWebAuthFlow","json":"{\"url\":\"https://idp.example/auth\",\"interactive\":true,\"timeoutMsForNonInteractive\":500}","host":"abcdefghijklmnopabcdefghijklmnop"}"#.to_string(),
        ] {
            assert!(got.lines().any(|l| l == want), "missing {want:?} in:\n{got}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
        }
    }

    /// Content scripts an extension registers are cut down to the allowed sites by the shim.
    #[test]
    fn compat_shim_limits_registered_content_scripts() {
        let jsc = "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";
        if !Path::new(jsc).exists() {
            eprintln!("skipped: no jsc");
            return;
        }
        let run = |config: &str| {
            let harness = r#"
__CONFIG__
const seen = [];
const native = {
  runtime: { id: "x", getManifest: () => ({}) },
  scripting: {
    registerContentScripts(x) { seen.push(["register", x]); return Promise.resolve(); },
    updateContentScripts(x) { seen.push(["update", x]); return Promise.resolve(); },
  },
};
globalThis.chrome = native;
__COMPAT__
const s = chrome.scripting;
s.registerContentScripts([
  { id: "a", matches: ["file://*/*", "http://*/*", "https://*/*"], js: ["a.js"], world: "MAIN" },
  { id: "b", matches: ["https://*.google.com/*"], js: ["b.js"] },
  { id: "c", matches: ["<all_urls>"], js: ["c.js"] },
  { id: "d", matches: ["file://*/*"], js: ["d.js"] },
  { id: "e", matches: ["https://*/x/*"], js: ["e.js"] },
]);
s.updateContentScripts([{ id: "a", matches: ["https://*/*"] }, { id: "b", js: ["b2.js"] }]);
print(JSON.stringify(seen.map(([k, x]) => [k, x.map((y) => [y.id, y.matches, y.world])])));
"#
            .replace("__CONFIG__", config)
            .replace("__COMPAT__", COMPAT_JS);
            let file = std::env::temp_dir().join(format!("hush-compat-sites-{}.js", std::process::id()));
            std::fs::write(&file, harness).unwrap();
            let out = std::process::Command::new(jsc).arg(&file).output().unwrap();
            std::fs::remove_file(&file).ok();
            assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        // All sites: as registered, except that WebKit has no file: patterns (and nothing left to match is dropped).
        assert_eq!(
            run(""),
            r#"[["register",[["a",["http://*/*","https://*/*"],"MAIN"],["b",["https://*.google.com/*"],null],["c",["<all_urls>"],null],["e",["https://*/x/*"],null]]],["update",[["a",["https://*/*"],null],["b",null,null]]]]"#
        );
        // Some sites: patterns for every site become one per host, the scheme kept; an update that sets no patterns stays so.
        assert_eq!(
            run(r#"globalThis.__hushSites = ["example.com", "*.app.example"];"#),
            r#"[["register",[["a",["http://example.com/*","http://*.app.example/*","https://example.com/*","https://*.app.example/*"],"MAIN"],["b",["https://*.google.com/*"],null],["c",["*://example.com/*","*://*.app.example/*"],null],["e",["https://example.com/x/*","https://*.app.example/x/*"],null]]],["update",[["a",["https://example.com/*","https://*.app.example/*"],null],["b",null,null]]]]"#
        );
        // No site: an address no page has, so the script stays registered under its id.
        assert_eq!(
            run("globalThis.__hushSites = [];"),
            r#"[["register",[["a",["https://hush-no-site.invalid/*"],"MAIN"],["b",["https://*.google.com/*"],null],["c",["https://hush-no-site.invalid/*"],null],["e",["https://hush-no-site.invalid/*"],null]]],["update",[["a",["https://hush-no-site.invalid/*"],null],["b",null,null]]]]"#
        );
    }

    /// WebKit finds the API objects through the `chrome` and `browser` globals when it hands a message, a port
    /// or an event to an extension page or worker. The shim once put proxies in both places, and then nothing
    /// sent to such a page or worker arrived, ever: runtime.sendMessage and runtime.connect reached no listener,
    /// nor did tabs, alarms, storage or action events. It must leave both globals the objects WebKit made and
    /// add what it adds to those. Their properties are read-only, as the fake's are here.
    #[test]
    fn compat_shim_leaves_chrome_and_browser_the_native_objects() {
        let jsc = "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";
        if !Path::new(jsc).exists() {
            eprintln!("skipped: no jsc");
            return;
        }
        let harness = r#"
const seen = [];
const logs = [];
globalThis.__hushDev = (m) => logs.push(m);
const lock = (o, k, v) => Object.defineProperty(o, k, { value: v, writable: false, enumerable: false, configurable: true });
const onMessage = { addListener() {} };
const runtime = {};
lock(runtime, "id", "x");
lock(runtime, "getManifest", () => ({}));
lock(runtime, "sendMessage", function (m) { seen.push(this === runtime ? "send" : "loose"); return Promise.resolve(m); });
lock(runtime, "onMessage", onMessage);
const scripting = {};
lock(scripting, "registerContentScripts", function (x) { seen.push(this === scripting ? "register" : "loose"); return Promise.resolve(); });
const native = {};
lock(native, "runtime", runtime);
lock(native, "scripting", scripting);
globalThis.chrome = native;
globalThis.browser = native;
const keys = Object.keys(native).join();
// Loaded twice, as when a page's shim tag and its background script both bring it in.
__COMPAT__
__COMPAT__
const { sendMessage } = chrome.runtime;
sendMessage(1);
browser.scripting.registerContentScripts([{ id: "a", matches: ["http://*/*"], js: ["a.js"] }]);
print([
  globalThis.chrome === native,
  globalThis.browser === native,
  chrome.runtime === runtime,
  chrome.runtime.onMessage === onMessage,
  chrome.scripting === scripting,
  chrome.runtime.id,
  typeof browser.sidePanel.open,
  chrome.sidePanel === browser.sidePanel,
  typeof chrome.runtime.onUpdateAvailable.addListener,
  Object.keys(native).join() === keys,
  seen.join("+"),
  logs.filter((m) => m.indexOf("fixed up") >= 0).length,
].join(","));
"#
        .replace("__COMPAT__", COMPAT_JS);
        let file = std::env::temp_dir().join(format!("hush-compat-native-{}.js", std::process::id()));
        std::fs::write(&file, harness).unwrap();
        let out = std::process::Command::new(jsc).arg(&file).output().unwrap();
        std::fs::remove_file(&file).ok();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "true,true,true,true,true,x,function,true,function,true,send+register,1",
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// WebKit caches its namespace objects weakly: one nothing references is collected and the next
    /// `chrome.runtime` read is a fresh object (seen in Hush: a service worker lost `runtime.getContexts`
    /// and its made-up events after a few GCs). The shim must keep the ones it fixed up alive.
    #[test]
    fn compat_shim_fix_ups_survive_gc_of_namespace_objects() {
        let jsc = "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc";
        if !Path::new(jsc).exists() {
            eprintln!("skipped: no jsc");
            return;
        }
        let harness = r#"
let ref = null;
const native = {};
Object.defineProperty(native, "runtime", { enumerable: true, get() {
  let o = ref && ref.deref();
  if (!o) { o = { id: "x", getManifest: () => ({}) }; ref = new WeakRef(o); }
  return o;
} });
globalThis.chrome = native;
__COMPAT__
let n = 0;
const tick = () => {
  fullGC();
  for (let i = 0; i < 1e5; i++) ({ i });
  if (++n < 5) return setTimeout(tick, 0);
  print([typeof chrome.runtime.getContexts, typeof chrome.runtime.onUpdateAvailable].join());
};
setTimeout(tick, 0);
"#
        .replace("__COMPAT__", COMPAT_JS);
        let file = std::env::temp_dir().join(format!("hush-compat-gc-{}.js", std::process::id()));
        std::fs::write(&file, harness).unwrap();
        let out = std::process::Command::new(jsc).arg(&file).output().unwrap();
        std::fs::remove_file(&file).ok();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "function,object", "stderr: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn menu_shortcuts_match_key_downs() {
        let (cmd, shift, opt, ctrl) = (NSEventModifierFlags::Command, NSEventModifierFlags::Shift, NSEventModifierFlags::Option, NSEventModifierFlags::Control);
        assert!(key_matches("t", cmd, "t", cmd));
        assert!(!key_matches("t", cmd, "t", cmd | shift), "Cmd+Shift+T is another item");
        assert!(key_matches("t", cmd | shift, "T", cmd | shift));
        assert!(key_matches("L", cmd, "L", cmd | shift), "upper case means Shift");
        assert!(!key_matches("l", cmd, "L", cmd | shift));
        assert!(key_matches("{", cmd, "{", cmd | shift), "Shift is in the character");
        assert!(key_matches("\t", ctrl, "\t", ctrl | NSEventModifierFlags::CapsLock));
        assert!(key_matches("\u{f703}", cmd | opt, "\u{f703}", cmd | opt | NSEventModifierFlags::Function | NSEventModifierFlags::NumericPad));
        assert!(!key_matches("", cmd, "e", cmd));
        // The installed extensions' shortcuts (Bitwarden's Ctrl+Shift+L is Cmd+Shift+L in WebKit) are not Hush's.
        assert!(!key_matches("l", cmd, "L", cmd | shift));
        assert!(!key_matches("p", cmd, "p", opt | shift));
    }

    #[test]
    fn manifest_permissions() {
        let m: serde_json::Value = serde_json::from_str(r#"{"permissions": ["storage", "clipboardWrite", "nativeMessaging"], "optional_permissions": ["clipboardRead"]}"#).unwrap();
        assert!(manifest_declares(&m, "nativeMessaging"));
        assert!(manifest_declares(&m, "clipboardWrite"));
        assert!(!manifest_declares(&m, "clipboardRead"), "only what it asks for outright");
        assert!(is_chrome_id("fcoeoabgfenejglbffodgkkbkcdhcgfn"));
        assert!(!is_chrome_id("appex.Bitwarden.safari") && !is_chrome_id("fcoeoabgfenejglbffodgkkbkcdhcgfq"));
    }

    #[test]
    fn native_replies() {
        // "sleep" is answered like the app does, after 10 s; anything else fails, but not instantly.
        assert_eq!(native_reply(Some("sleep")), (10.0, true));
        assert_eq!(native_reply(Some("copyToClipboard")), (1.0, false));
        assert_eq!(native_reply(None), (1.0, false));
    }

    #[test]
    fn shim_tag_placement() {
        let t = "<S>";
        assert_eq!(with_shim_tag("<!doctype html><head><title>x</title></head>", t), "<!doctype html><head><S><title>x</title></head>");
        assert_eq!(with_shim_tag("<HEAD>x", t), "<HEAD><S>x");
        assert_eq!(with_shim_tag("<html><Head lang=en>x", t), "<html><Head lang=en><S>x");
        assert_eq!(with_shim_tag("<head\n>x", t), "<head\n><S>x");
        // Non-ASCII text in front of the tag does not shift the insertion point.
        assert_eq!(with_shim_tag("<!-- é --><head>x", t), "<!-- é --><head><S>x");
        // `<header>` is not a head. Without one the tag follows the doctype, never precedes it.
        assert_eq!(with_shim_tag("<!DOCTYPE html>\n<header>x</header>", t), "<!DOCTYPE html><S>\n<header>x</header>");
        assert_eq!(with_shim_tag("<body>x</body>", t), "<S><body>x</body>");
        assert_eq!(with_shim_tag("", t), "<S>");
    }

    #[test]
    fn broad_patterns() {
        for p in ["<all_urls>", "*://*/*", "http://*/*", "https://*/*", "file://*/*", "https://*/path"] {
            assert!(broad_pattern(p), "{p}");
        }
        for p in ["https://*.example.com/*", "https://example.com/*", "*://app.example.com/*", "file:///*", "https://*example.com/*", "*", ""] {
            assert!(!broad_pattern(p), "{p}");
        }
    }

    fn scripts(entries: &str) -> serde_json::Value {
        serde_json::from_str(&format!(r#"{{"content_scripts": [{entries}]}}"#)).unwrap()
    }

    #[test]
    fn injected_into_every_frame_at_document_start() {
        let size = |f: &str| match f {
            "a.js" => 600_000,
            "b.js" => 400_000,
            "s.js" => 10,
            _ => 0,
        };
        // Phantom's shape. Every entry counts, and every file in it.
        let phantom = scripts(
            r#"{"matches": ["file://*/*", "http://*/*", "https://*/*"], "js": ["a.js", "b.js"], "run_at": "document_start", "all_frames": true, "world": "MAIN"},
               {"matches": ["https://*/*"], "js": ["s.js"], "run_at": "document_start", "all_frames": true}"#,
        );
        assert_eq!(all_frame_start_bytes(&phantom, size), 1_000_010);
        // Missing one of the conditions: main frame only, after the page loads, some sites, no script.
        for entry in [
            r#"{"matches": ["https://*/*"], "js": ["a.js"], "run_at": "document_start"}"#,
            r#"{"matches": ["https://*/*"], "js": ["a.js"], "all_frames": true}"#,
            r#"{"matches": ["https://*/*"], "js": ["a.js"], "run_at": "document_idle", "all_frames": true}"#,
            r#"{"matches": ["https://*.example.com/*"], "js": ["a.js"], "run_at": "document_start", "all_frames": true}"#,
            r#"{"matches": ["https://*/*"], "css": ["a.css"], "run_at": "document_start", "all_frames": true}"#,
        ] {
            assert_eq!(all_frame_start_bytes(&scripts(entry), size), 0, "{entry}");
        }
        assert_eq!(all_frame_start_bytes(&serde_json::json!({"name": "x"}), size), 0);
    }

    #[test]
    fn heavy_extensions_start_limited_to_allowed_sites() {
        let m = r#"{"content_scripts": [{"matches": ["https://*/*"], "js": ["a.js", "b.js"], "run_at": "document_start", "all_frames": true}]}"#;
        let d = ext("heavy", m, &[]);
        std::fs::write(d.0.join("a.js"), vec![b'x'; 600_000]).unwrap();
        std::fs::write(d.0.join("b.js"), vec![b'x'; 399_999]).unwrap();
        assert!(default_all_sites(&d.0), "999,999 bytes is under the limit");
        std::fs::write(d.0.join("b.js"), vec![b'x'; 400_000]).unwrap();
        assert!(!default_all_sites(&d.0), "1,000,000 bytes is at it");
        // Nothing to read, nothing to limit.
        assert!(default_all_sites(Path::new("/nonexistent/hush")));
        // Once its scripts are cut down to allowed sites, the scripts it shipped with still decide.
        prepare(&d.0, &SiteAccess::default());
        let m: serde_json::Value = serde_json::from_slice(&std::fs::read(d.0.join("manifest.json")).unwrap()).unwrap();
        assert!(m.get("content_scripts").is_none());
        assert!(!default_all_sites(&d.0));
        assert!(std::fs::read_to_string(d.0.join("hush-compat.js")).unwrap().starts_with("globalThis.__hushSites = [];\n"));
        prepare(&d.0, &SiteAccess { all: true, hosts: vec![] });
        let m: serde_json::Value = serde_json::from_slice(&std::fs::read(d.0.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(m["content_scripts"][0]["matches"], serde_json::json!(["https://*/*"]));
        assert!(m.get("_hush_content_scripts").is_none());
        assert!(!std::fs::read_to_string(d.0.join("hush-compat.js")).unwrap().starts_with("globalThis.__hushSites"));
    }

    #[test]
    fn site_access_choices() {
        let none = SiteAccess::default();
        assert_eq!(effective_access(None, true), SiteAccess { all: true, hosts: vec![] });
        assert_eq!(effective_access(None, false), none);
        // A saved choice wins over the default, whichever way the default goes.
        let saved = SiteAccess { all: false, hosts: vec!["example.com".into()] };
        assert_eq!(effective_access(Some(&saved), true), saved);
        let a = toggled_host(none.clone(), "a.example");
        assert_eq!(a.hosts, ["a.example"]);
        assert_eq!(toggled_host(a.clone(), "b.example").hosts, ["a.example", "b.example"]);
        assert_eq!(toggled_host(a, "a.example"), none);
        assert!(toggled_all(none.clone()).all);
        assert_eq!(toggled_all(toggled_all(none.clone())), none);
    }

    #[test]
    fn site_hosts() {
        assert_eq!(site_host("https://app.example.com/path?q=1#x").as_deref(), Some("app.example.com"));
        assert_eq!(site_host("http://127.0.0.1:8977/blank.html").as_deref(), Some("127.0.0.1"));
        assert_eq!(site_host("https://EXAMPLE.com/").as_deref(), Some("example.com"));
        for u in ["hush://newtab", "about:blank", "file:///tmp/x.html", "webkit-extension://abc/popup.html", "https://[::1]/", "", "not a url"] {
            assert_eq!(site_host(u), None, "{u}");
        }
        for h in ["example.com", "*.example.com", "127.0.0.1", "xn--e1afmkfd.xn--p1ai", "my_host"] {
            assert!(valid_host(h), "{h}");
        }
        for h in ["", "*", "*.", "a/b", "a b", "*.*.com", "a..b", ".a", "a.", "exa*mple.com", "http://a.com", "a.com/*"] {
            assert!(!valid_host(h), "{h:?}");
        }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn content_script_patterns_are_cut_down_to_allowed_hosts() {
        let hosts = strings(&["example.com", "*.app.example"]);
        // Phantom's patterns: none for file:, the other schemes kept.
        assert_eq!(
            narrowed_matches(&strings(&["file://*/*", "http://*/*", "https://*/*"]), &hosts),
            strings(&["http://example.com/*", "http://*.app.example/*", "https://example.com/*", "https://*.app.example/*"])
        );
        assert_eq!(narrowed_matches(&strings(&["<all_urls>"]), &hosts), strings(&["*://example.com/*", "*://*.app.example/*"]));
        assert_eq!(narrowed_matches(&strings(&["*://*/*", "https://*/*"]), &strings(&["a.example"])), strings(&["*://a.example/*", "https://a.example/*"]));
        // The path of a pattern for every site stays: only the host is narrowed.
        assert_eq!(narrowed_matches(&strings(&["https://*/checkout/*", "*://*/*.pdf"]), &strings(&["a.example"])), strings(&["https://a.example/checkout/*", "*://a.example/*.pdf"]));
        // Patterns for particular sites stay. Without allowed hosts a pattern for every site leaves nothing.
        assert_eq!(narrowed_matches(&strings(&["https://*.google.com/*", "https://*/*"]), &[]), strings(&["https://*.google.com/*"]));
        assert!(narrowed_matches(&strings(&["https://*/*"]), &[]).is_empty());
        // No repeats, and a host that cannot be in a pattern is left out.
        assert_eq!(narrowed_matches(&strings(&["https://*/*", "https://*/*"]), &strings(&["a.example", "a.example", "b/c"])), strings(&["https://a.example/*"]));
    }

    #[test]
    fn manifest_content_scripts_follow_the_access() {
        let shipped: serde_json::Value = serde_json::from_str(
            r#"{"name": "x", "content_scripts": [
                {"matches": ["file://*/*", "https://*/*"], "js": ["a.js"], "all_frames": true},
                {"matches": ["https://*/*"], "js": ["b.js"]},
                {"matches": ["https://*.google.com/*"], "js": ["g.js"]}]}"#,
        )
        .unwrap();
        let all = SiteAccess { all: true, hosts: vec![] };
        let some = SiteAccess { all: false, hosts: strings(&["example.com"]) };
        let other = SiteAccess { all: false, hosts: strings(&["other.example"]) };
        let none = SiteAccess::default();
        // All sites: the manifest as shipped, and nothing added to it.
        let mut m = shipped.clone();
        assert!(!limit_content_scripts(&mut m, &all));
        assert_eq!(m, shipped);
        // Some sites: scripts for every site narrowed, the rest of their entries and the other scripts kept,
        // the shipped list set aside.
        assert!(limit_content_scripts(&mut m, &some));
        assert_eq!(m["content_scripts"][0], serde_json::json!({"matches": ["https://example.com/*"], "js": ["a.js"], "all_frames": true}));
        assert_eq!(m["content_scripts"][1]["matches"], serde_json::json!(["https://example.com/*"]));
        assert_eq!(m["content_scripts"][2], shipped["content_scripts"][2]);
        assert_eq!(m["_hush_content_scripts"], shipped["content_scripts"]);
        assert!(!limit_content_scripts(&mut m, &some), "the same choice changes nothing");
        // Another choice starts from what was shipped, not from the narrowed list.
        assert!(limit_content_scripts(&mut m, &other));
        assert_eq!(m["content_scripts"][0]["matches"], serde_json::json!(["https://other.example/*"]));
        assert_eq!(m["_hush_content_scripts"], shipped["content_scripts"]);
        // No site: a script with nothing left to match is dropped (an empty `matches` is not valid).
        assert!(limit_content_scripts(&mut m, &none));
        assert_eq!(m["content_scripts"], serde_json::json!([{"matches": ["https://*.google.com/*"], "js": ["g.js"]}]));
        // Back to all sites: the manifest as shipped, exactly.
        assert!(limit_content_scripts(&mut m, &all));
        assert_eq!(m, shipped);
        // With nothing left at all there is no list (WebKit warns about an empty one), and it comes back.
        let every: serde_json::Value = serde_json::from_str(r#"{"name": "z", "content_scripts": [{"matches": ["<all_urls>"], "js": ["a.js"]}]}"#).unwrap();
        let mut z = every.clone();
        assert!(limit_content_scripts(&mut z, &none));
        assert!(z.get("content_scripts").is_none());
        assert_eq!(z["_hush_content_scripts"], every["content_scripts"]);
        assert!(!limit_content_scripts(&mut z, &none));
        assert!(limit_content_scripts(&mut z, &some));
        assert_eq!(z["content_scripts"], serde_json::json!([{"matches": ["*://example.com/*"], "js": ["a.js"]}]));
        assert!(limit_content_scripts(&mut z, &all));
        assert_eq!(z, every);
        // Nothing to limit.
        let mut bare = serde_json::json!({"name": "y"});
        assert!(!limit_content_scripts(&mut bare, &none));
        assert_eq!(bare, serde_json::json!({"name": "y"}));
        let mut list = serde_json::json!({"content_scripts": []});
        assert!(!limit_content_scripts(&mut list, &none));
        assert_eq!(list, serde_json::json!({"content_scripts": []}));
    }

    #[test]
    fn launch_waits_for_extensions_to_load() {
        let log = Rc::new(RefCell::new(vec![]));
        let job = |n: i32| -> Waiter {
            let l = log.clone();
            Rc::new(RefCell::new(Some(Box::new(move || l.borrow_mut().push(n)) as Box<dyn FnOnce()>)))
        };
        let mut g = LoadGate::default();
        assert!(!g.wait(&job(0)), "nothing loading, nothing to wait for");
        g.started();
        g.started();
        let b = job(2);
        assert!(g.wait(&b));
        assert!(g.finished().is_empty(), "one is still loading");
        g.finished().iter().for_each(run_waiter);
        assert_eq!(*log.borrow(), vec![2]);
        // The cap may get there first. The work runs once all the same.
        g.started();
        let c = job(3);
        assert!(g.wait(&c));
        run_waiter(&c);
        g.finished().iter().for_each(run_waiter);
        run_waiter(&c);
        assert_eq!(*log.borrow(), vec![2, 3]);
        assert!(g.finished().is_empty(), "an end with no start does not count below zero");
        assert!(!g.wait(&job(4)));
    }

    #[test]
    fn shim_is_told_the_allowed_hosts() {
        assert_eq!(sites_config(&SiteAccess { all: true, hosts: strings(&["a.example"]) }), "");
        assert_eq!(sites_config(&SiteAccess::default()), "globalThis.__hushSites = [];\n");
        let some = SiteAccess { all: false, hosts: strings(&["a.example", "bad host", "*.b.example"]) };
        assert_eq!(sites_config(&some), "globalThis.__hushSites = [\"a.example\",\"*.b.example\"];\n");
    }

    #[test]
    fn site_access_is_saved_per_extension() {
        let s: store::Settings = serde_json::from_str("{}").unwrap();
        assert!(s.ext_site_access.is_empty());
        let s: store::Settings = serde_json::from_str(r#"{"ext_site_access": {"abc": {"hosts": ["example.com"]}, "def": {"all": true}}}"#).unwrap();
        assert_eq!(s.ext_site_access["abc"], SiteAccess { all: false, hosts: vec!["example.com".into()] });
        assert_eq!(s.ext_site_access["def"], SiteAccess { all: true, hosts: vec![] });
        let back: store::Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.ext_site_access, s.ext_site_access);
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
    fn every_page_of_an_extension_gets_the_shim() {
        let d = ext("pages", r#"{"name": "P", "manifest_version": 2, "background": {"page": "bg.html", "persistent": true}, "browser_action": {"default_popup": "popup.html"}}"#, &[]);
        let page = "<!doctype html><html><head><title>x</title></head><body>hi</body></html>";
        for f in ["bg.html", "popup.html", "onboarding.html", "ui/deep/notification.HTML", "a/b/c/d/too-deep.html", "hush-own.html"] {
            let p = d.0.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, page).unwrap();
        }
        // A fragment a script reads as text stays as it is, a manifest-named page doesn't have to look whole.
        std::fs::write(d.0.join("fragment.html"), "<div>template</div>").unwrap();
        prepare(&d.0, &SiteAccess { all: true, hosts: vec![] });
        let has = |f: &str| std::fs::read_to_string(d.0.join(f)).unwrap().contains("hush-compat.js");
        assert!(has("bg.html") && has("popup.html") && has("onboarding.html") && has("ui/deep/notification.HTML"));
        assert!(!has("fragment.html") && !has("a/b/c/d/too-deep.html") && !has("hush-own.html"));
        // Idempotent: a second run adds nothing.
        let before = std::fs::read_to_string(d.0.join("onboarding.html")).unwrap();
        prepare(&d.0, &SiteAccess { all: true, hosts: vec![] });
        assert_eq!(std::fs::read_to_string(d.0.join("onboarding.html")).unwrap(), before);
        assert_eq!(before.matches("hush-compat.js").count(), 1);
        assert!(before.starts_with("<!doctype html><html><head><script src=\"/hush-compat.js\"></script>"));
    }

    #[test]
    fn identity() {
        assert_eq!(ext_host("bfnaelmomeimhlpmgjnjophhpkkoljpa"), "bfnaelmomeimhlpmgjnjophhpkkoljpa");
        for id in ["appex.Bitwarden.safari", "bfnaelmomeimhlpmgjnjophhpkkoljpq", "short", ""] {
            let h = ext_host(id);
            assert_eq!(h, stable_uuid(id).to_lowercase());
            assert_eq!(h, h.to_lowercase());
        }
    }

    #[test]
    fn storage_moves_with_the_identifier() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let pair = |a: &str, b: &str| Some((a.to_string(), b.to_string()));
        // Chrome id: old UUID folder becomes the id folder.
        assert_eq!(storage_rename(&names(&["CB776307-D36F", "other"]), "CB776307-D36F", "bfnaelmomeimhlpmgjnjophhpkkoljpa"), pair("CB776307-D36F", "bfnaelmomeimhlpmgjnjophhpkkoljpa"));
        // Only the case changes: still a rename (on disk it is the same folder).
        assert_eq!(storage_rename(&names(&["D7405C09-13AB"]), "D7405C09-13AB", "d7405c09-13ab"), pair("D7405C09-13AB", "d7405c09-13ab"));
        // Already moved (or a fresh install): nothing to do, and never overwrite.
        assert_eq!(storage_rename(&names(&["d7405c09-13ab"]), "D7405C09-13AB", "d7405c09-13ab"), None);
        assert_eq!(storage_rename(&names(&["A", "b"]), "A", "b"), None);
        assert_eq!(storage_rename(&names(&["x"]), "A", "b"), None);
        assert_eq!(storage_rename(&names(&["A"]), "A", "A"), None);
    }

    #[test]
    fn identity_extensions_get_the_bridge_permission_but_not_real_native_hosts() {
        let mut m: serde_json::Value = serde_json::from_str(r#"{"permissions": ["storage", "identity"]}"#).unwrap();
        assert!(add_bridge_permission(&mut m));
        assert!(string_list(&m, "permissions").contains(&"nativeMessaging".to_string()));
        assert!(!manifest_declares(&m, "nativeMessaging"), "Hush's own permission must not unlock native hosts");
        assert!(manifest_declares(&m, "identity"));
        // Idempotent, and an extension that really asks for it, or doesn't use identity, is left alone.
        assert!(!add_bridge_permission(&mut m));
        let mut real: serde_json::Value = serde_json::from_str(r#"{"permissions": ["identity", "nativeMessaging"]}"#).unwrap();
        assert!(!add_bridge_permission(&mut real) && manifest_declares(&real, "nativeMessaging"));
        let mut none: serde_json::Value = serde_json::from_str(r#"{"permissions": ["storage"]}"#).unwrap();
        assert!(!add_bridge_permission(&mut none));
        assert!(string_list(&none, "_hush_added_permissions").is_empty());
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
