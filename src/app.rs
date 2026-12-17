//! Application: delegate, menus, shared WebKit configuration, downloads, session.

use std::cell::{OnceCell, RefCell};
use std::path::PathBuf;
use std::ptr;

use block2::RcBlock;
use objc2::rc::{Allocated, Retained, Weak};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, AnyThread, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSApplicationActivationPolicy, NSApplicationDelegate, NSApplicationTerminateReply,
    NSEventModifierFlags, NSMenu, NSMenuItem, NSScreen, NSWorkspace,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSArray, NSData, NSDistributedNotificationCenter, NSError,
    NSNotification, NSPoint, NSRect, NSSize, NSString, NSTimer, NSURLResponse, NSUUID, NSURL,
};
use objc2_web_kit::{
    WKContentWorld, WKDownload, WKDownloadDelegate, WKScriptMessage, WKScriptMessageHandler, WKURLSchemeHandler,
    WKURLSchemeTask, WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView,
    WKWebViewConfiguration, WKWebsiteDataStore,
};

use crate::store;
use crate::window::HushWindow;

/// User agent suffix identical to the installed Safari's, so Hush blends in with Safari users.
pub fn safari_ua_suffix() -> String {
    thread_local! { static UA: OnceCell<String> = const { OnceCell::new() }; }
    UA.with(|u| u.get_or_init(|| {
        let version = objc2_foundation::NSBundle::bundleWithPath(ns_string!("/Applications/Safari.app"))
            .and_then(|b| b.objectForInfoDictionaryKey(ns_string!("CFBundleShortVersionString")))
            .and_then(|v| v.downcast::<NSString>().ok())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "26.0".into());
        format!("Version/{version} Safari/605.1.15")
    }).clone())
}
const IDLE_DISCARD_SECS: f64 = 20.0 * 60.0;
/// The longest the first pages of a launch wait for the enabled extensions to load.
const EXTENSION_WAIT_SECS: f64 = 0.3;

pub struct Download {
    pub name: String,
    pub path: PathBuf,
    pub done: bool,
    pub failed: bool,
    pub dl: Retained<WKDownload>,
}

#[derive(Default)]
struct State {
    windows: Vec<Retained<HushWindow>>,
    last_focused: Weak<HushWindow>,
    downloads: Vec<Download>,
    pending_urls: Vec<String>,
    launched: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static SHARED: OnceCell<Shared> = const { OnceCell::new() };
}

struct Shared {
    ucc: Retained<WKUserContentController>,
    /// The private windows' own content controller: Hush's scripts and the blocker, none of the
    /// extensions' content scripts (WebKit puts those on the one the tabs of an extension share).
    private_ucc: Retained<WKUserContentController>,
    store: Retained<WKWebsiteDataStore>,
    scheme: Retained<SchemeHandler>,
    downloads: Retained<DownloadDelegate>,
}

pub fn windows() -> Vec<Retained<HushWindow>> {
    STATE.with(|s| s.borrow().windows.clone())
}

pub fn front_window() -> Option<Retained<HushWindow>> {
    STATE.with(|s| {
        let s = s.borrow();
        s.last_focused.load().filter(|w| s.windows.iter().any(|x| ptr::eq(&**x, &**w))).or_else(|| s.windows.last().cloned())
    })
}

pub fn data_store() -> Retained<WKWebsiteDataStore> {
    SHARED.with(|s| s.get().unwrap().store.clone())
}

pub fn user_content() -> Retained<WKUserContentController> {
    SHARED.with(|s| s.get().unwrap().ucc.clone())
}

// ---------------- delegate ----------------

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushAppDelegate"]
    pub struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(applicationWillFinishLaunching:))]
        fn will_finish(&self, _n: &NSNotification) {
            let mtm = self.mtm();
            build_main_menu(mtm);
        }

        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish(&self, _n: &NSNotification) {
            let mtm = self.mtm();
            init_shared(mtm);
            if std::env::var("HUSH_NO_BLOCK").is_err() {
                crate::privacy::install(&user_content());
                // Never keep the windows away for good if WebKit doesn't answer.
                let give_up = RcBlock::new(|_t: std::ptr::NonNull<NSTimer>| crate::privacy::set_ready());
                unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(30.0, false, &give_up) };
            } else {
                crate::privacy::set_ready();
            }
            crate::ext::init(mtm);
            if !store::settings().imported_helium {
                crate::import::run_first_time(mtm);
            }
            // Load the first pages only once the blocker is attached (lookup or compile is async), and the
            // extensions are loaded (briefly waited for): a page that starts loading before an extension
            // is there misses its content scripts at document start.
            crate::privacy::when_ready(move || {
                crate::ext::when_loaded(EXTENSION_WAIT_SECS, move || {
                    restore_session(mtm);
                    let pending: Vec<String> = STATE.with(|s| { let mut s = s.borrow_mut(); s.launched = true; std::mem::take(&mut s.pending_urls) });
                    for u in pending { open_url_anywhere(mtm, &u); }
                    crate::bench::start();
                });
            });
            start_timers(mtm);
            dev_script();
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        }

        #[unsafe(method(application:openURLs:))]
        fn open_urls(&self, _app: &NSApplication, urls: &NSArray<NSURL>) {
            let mtm = self.mtm();
            for u in urls.iter() {
                let Some(s) = u.absoluteString() else { continue };
                let s = s.to_string();
                let launched = STATE.with(|st| st.borrow().launched);
                if launched { open_url_anywhere(mtm, &s); } else { STATE.with(|st| st.borrow_mut().pending_urls.push(s)); }
            }
        }

        #[unsafe(method(applicationShouldHandleReopen:hasVisibleWindows:))]
        fn reopen(&self, _app: &NSApplication, visible: bool) -> bool {
            if !visible && windows().is_empty() { new_window(self.mtm(), false, true); }
            true
        }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn quit_on_last(&self, _app: &NSApplication) -> bool { false }

        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, app: &NSApplication) -> NSApplicationTerminateReply {
            save_session();
            if !store::settings().clear_on_quit {
                return NSApplicationTerminateReply::TerminateNow;
            }
            // Clear non-kept site data, then quit. Never hang: give up after 5s.
            let replied = std::rc::Rc::new(std::cell::Cell::new(false));
            let reply = {
                let app = app.retain();
                let replied = replied.clone();
                move || if !replied.replace(true) { app.replyToApplicationShouldTerminate(true) }
            };
            let reply2 = reply.clone();
            crate::privacy::clear_unkept_site_data(reply);
            let timeout = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| reply2());
            unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(5.0, false, &timeout) };
            NSApplicationTerminateReply::TerminateLater
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _n: &NSNotification) { save_session(); }
    }

    impl AppDelegate {
        #[unsafe(method(newTab:))]
        fn a_new_tab(&self, _s: Option<&AnyObject>) {
            match front_window() { Some(w) => w.new_tab_action(), None => { new_window(self.mtm(), false, true); } }
        }

        #[unsafe(method(newWindow:))]
        fn a_new_window(&self, _s: Option<&AnyObject>) { new_window(self.mtm(), false, true); }

        #[unsafe(method(newPrivateWindow:))]
        fn a_new_private(&self, _s: Option<&AnyObject>) { new_window(self.mtm(), true, true); }

        #[unsafe(method(makeDefaultBrowser:))]
        fn a_default(&self, _s: Option<&AnyObject>) { make_default_browser(); }

        #[unsafe(method(restartHush:))]
        fn a_restart(&self, _s: Option<&AnyObject>) { restart(self.mtm()); }

        #[unsafe(method(importHelium:))]
        fn a_import(&self, _s: Option<&AnyObject>) { crate::import::run_interactive(self.mtm()); }

        #[unsafe(method(clearBrowsingData:))]
        fn a_clear(&self, _s: Option<&AnyObject>) { clear_browsing_data(self.mtm()); }

        #[unsafe(method(showDownloadsFolder:))]
        fn a_downloads(&self, _s: Option<&AnyObject>) {
            NSWorkspace::sharedWorkspace().openURL(&NSURL::fileURLWithPath(&NSString::from_str(&downloads_dir().to_string_lossy())));
        }

        #[unsafe(method(revealDownload:))]
        fn a_reveal(&self, sender: &NSMenuItem) {
            let i = sender.tag() as usize;
            let path = STATE.with(|s| s.borrow().downloads.get(i).map(|d| d.path.clone()));
            if let Some(p) = path {
                let url = NSURL::fileURLWithPath(&NSString::from_str(&p.to_string_lossy()));
                NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
            }
        }

        #[unsafe(method(toggleExtension:))]
        fn a_toggle_ext(&self, sender: &NSMenuItem) {
            if let Some(obj) = sender.representedObject() {
                if let Ok(s) = obj.downcast::<NSString>() { crate::ext::toggle_enabled(&s.to_string()); }
            }
        }

        #[unsafe(method(openExtensionOptions:))]
        fn a_ext_options(&self, sender: &NSMenuItem) {
            if let Some(obj) = sender.representedObject() {
                if let Ok(s) = obj.downcast::<NSString>() { crate::ext::open_options(&s.to_string()); }
            }
        }

        #[unsafe(method(installExtensionFolder:))]
        fn a_install_ext(&self, _s: Option<&AnyObject>) { crate::ext::install_from_folder(self.mtm()); }

        // ---- Privacy menu ----
        #[unsafe(method(toggleHttpsOnly:))]
        fn a_https_only(&self, _s: Option<&AnyObject>) { store::update_settings(|s| s.https_only = !s.https_only); }

        #[unsafe(method(toggleGoogleAds:))]
        fn a_google_ads(&self, _s: Option<&AnyObject>) {
            store::update_settings(|s| s.block_google_ads = !s.block_google_ads);
            crate::privacy::install(&user_content());
        }

        #[unsafe(method(toggleWebRTC:))]
        fn a_webrtc(&self, _s: Option<&AnyObject>) { store::update_settings(|s| s.allow_webrtc = !s.allow_webrtc); }

        #[unsafe(method(toggleClearOnQuit:))]
        fn a_clear_on_quit(&self, _s: Option<&AnyObject>) { store::update_settings(|s| s.clear_on_quit = !s.clear_on_quit); }

        #[unsafe(method(toggleKeepSite:))]
        fn a_keep_site(&self, _s: Option<&AnyObject>) {
            let Some(site) = current_site() else { return };
            store::update_settings(|s| {
                if let Some(i) = s.keep_site_data.iter().position(|k| *k == site) { s.keep_site_data.remove(i); } else { s.keep_site_data.push(site.clone()); s.keep_site_data.sort(); }
            });
        }

        #[unsafe(method(removeKeptSite:))]
        fn a_remove_kept(&self, sender: &NSMenuItem) {
            let site = sender.representedObject().and_then(|o| o.downcast::<NSString>().ok()).map(|s| s.to_string());
            if let Some(site) = site { store::update_settings(|s| s.keep_site_data.retain(|k| *k != site)); }
        }

        #[unsafe(method(validateMenuItem:))]
        fn validate(&self, item: &NSMenuItem) -> objc2::runtime::Bool {
            let s = store::settings();
            let on = |b: bool| if b { objc2_app_kit::NSControlStateValueOn } else { objc2_app_kit::NSControlStateValueOff };
            match item.action().map(|a| a.name().to_str().unwrap_or("").to_string()).as_deref() {
                Some("toggleHttpsOnly:") => item.setState(on(s.https_only)),
                Some("toggleGoogleAds:") => item.setState(on(s.block_google_ads)),
                Some("toggleWebRTC:") => item.setState(on(s.allow_webrtc)),
                Some("toggleClearOnQuit:") => item.setState(on(s.clear_on_quit)),
                Some("toggleKeepSite:") => {
                    let site = current_site();
                    item.setTitle(&NSString::from_str(&match &site { Some(h) => format!("Keep Data for {h} on Quit"), None => "Keep Data for This Site on Quit".into() }));
                    item.setState(on(site.as_ref().map(|h| s.keep_site_data.contains(h)).unwrap_or(false)));
                    return objc2::runtime::Bool::new(site.is_some());
                }
                _ => {}
            }
            objc2::runtime::Bool::YES
        }
    }
);

impl AppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

pub fn run() {
    let mtm = MainThreadMarker::new().expect("main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let delegate = AppDelegate::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    app.run();
}

// ---------------- windows & session ----------------

pub fn new_window(mtm: MainThreadMarker, private: bool, with_tab: bool) -> Retained<HushWindow> {
    let w = HushWindow::new(mtm, private);
    STATE.with(|s| s.borrow_mut().windows.push(w.clone()));
    crate::ext::window_opened(&w);
    if with_tab {
        w.new_tab_action();
    }
    w.show();
    w
}

pub fn next_window_frame(mtm: MainThreadMarker) -> NSRect {
    if let Some(w) = front_window() {
        let f = w.window().frame();
        return NSRect::new(NSPoint::new(f.origin.x + 24.0, f.origin.y - 24.0), f.size);
    }
    let screen = NSScreen::mainScreen(mtm).map(|s| s.visibleFrame()).unwrap_or(NSRect::new(NSPoint::ZERO, NSSize::new(1440.0, 900.0)));
    let w = (screen.size.width * 0.86).min(1700.0);
    let h = (screen.size.height * 0.9).min(1100.0);
    NSRect::new(
        NSPoint::new(screen.origin.x + (screen.size.width - w) / 2.0, screen.origin.y + (screen.size.height - h) / 2.0),
        NSSize::new(w, h),
    )
}

pub fn window_focused(w: &HushWindow) {
    STATE.with(|s| s.borrow_mut().last_focused = Weak::from(w));
}

pub fn window_closing(w: &HushWindow) {
    let remaining_normal = windows().iter().filter(|x| !ptr::eq(&***x, w) && !x.is_private()).count();
    if !w.is_private() && remaining_normal == 0 {
        // Last normal window: remember its tabs for next launch.
        write_sessions(vec![w.session_tabs()]);
    }
    STATE.with(|s| s.borrow_mut().windows.retain(|x| !ptr::eq(&**x, w)));
    crate::ext::window_closed(w);
}

fn sessions_path() -> PathBuf {
    store::profile_dir().join("windows.json")
}

fn write_sessions(v: Vec<store::Session>) {
    let data: Vec<serde_json::Value> = v
        .iter()
        .map(|s| serde_json::json!({"active": s.active, "tabs": s.tabs.iter().map(|t| serde_json::json!({"url": t.url, "title": t.title})).collect::<Vec<_>>()}))
        .collect();
    let tmp = sessions_path().with_extension("tmp");
    if std::fs::write(&tmp, serde_json::to_vec(&data).unwrap_or_default()).is_ok() {
        std::fs::rename(tmp, sessions_path()).ok();
    }
}

pub fn save_session() {
    let wins: Vec<store::Session> = windows().iter().filter(|w| !w.is_private() && w.tab_count() > 0).map(|w| w.session_tabs()).collect();
    if !wins.is_empty() {
        write_sessions(wins);
    }
}

fn restore_session(mtm: MainThreadMarker) {
    let saved: Vec<serde_json::Value> = std::fs::read(sessions_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let mut any = false;
    for win in saved {
        let tabs: Vec<(String, String)> = win["tabs"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| (t["url"].as_str().unwrap_or("").to_string(), t["title"].as_str().unwrap_or("").to_string()))
                    .filter(|(u, _)| !u.starts_with("webkit-extension://"))
                    .collect()
            })
            .unwrap_or_default();
        if tabs.is_empty() {
            continue;
        }
        let w = new_window(mtm, false, false);
        for (u, t) in &tabs {
            w.add_lazy_tab(u, t);
        }
        let active = win["active"].as_u64().unwrap_or(0) as usize;
        w.activate(active.min(tabs.len() - 1));
        any = true;
    }
    if !any {
        new_window(mtm, false, true);
    }
}

fn open_url_anywhere(mtm: MainThreadMarker, url: &str) {
    let w = windows().into_iter().rev().find(|w| !w.is_private()).unwrap_or_else(|| new_window(mtm, false, false));
    w.open_in_new_tab(url, true);
    w.show();
}

pub fn bookmarks_changed() {
    for w in windows() {
        w.bookmarks_changed();
    }
}

/// Dev-only: HUSH_DEV_SCRIPT="popup:<ext-id>;open:<url>;sitedata:;quit:" runs after 12s,
/// HUSH_DEV_SCRIPT2 (same steps) after 22s. `wait:<secs>` delays the steps after it,
/// `shot:<path.png>` writes a screenshot of the front window (`devshot`; `shotlast:` the newest window),
/// `size:<w>x<h>` resizes it, `private:<url>` opens a private window.
fn dev_script() {
    for (var, secs) in [("HUSH_DEV_SCRIPT", 12.0), ("HUSH_DEV_SCRIPT2", 22.0)] {
        let Ok(script) = std::env::var(var) else { continue };
        dev_steps_after(secs, script.split(';').map(String::from).collect());
    }
}

fn dev_steps_after(secs: f64, steps: Vec<String>) {
    let steps = RefCell::new(Some(steps));
    let block = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
        if let Some(s) = steps.borrow_mut().take() {
            run_dev_steps(s);
        }
    });
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(secs, false, &block) };
}

fn run_dev_steps(steps: Vec<String>) {
    let mtm = MainThreadMarker::new().unwrap();
    for (i, step) in steps.iter().enumerate() {
        let Some(w) = front_window() else { return };
        match step.split_once(':') {
            Some(("wait", secs)) => return dev_steps_after(secs.parse().unwrap_or(1.0), steps[i + 1..].to_vec()),
            Some((kind @ ("shot" | "shotlast"), path)) => {
                let target = if kind == "shotlast" { windows().last().cloned().unwrap_or(w) } else { w };
                let rest = steps[i + 1..].to_vec();
                return crate::devshot::shot(target.window(), path.to_string(), move || run_dev_steps(rest));
            }
            Some(("private", u)) => {
                let p = new_window(mtm, true, false);
                p.window().setFrame_display(w.window().frame(), true);
                p.open_in_new_tab(u, true);
                p.show();
            }
            Some(("size", wh)) => if let Some((a, b)) = wh.split_once('x').and_then(|(a, b)| Some((a.parse::<f64>().ok()?, b.parse::<f64>().ok()?))) {
                let (nw, f) = (w.window(), w.window().frame());
                nw.setFrame_display(NSRect::new(NSPoint::new(f.origin.x, f.origin.y + f.size.height - b), NSSize::new(a, b)), true);
            },
            Some(("popup", id)) => if let Some(t) = w.active_tab() { crate::ext::perform_action(id, &t) },
            Some(("open", u)) => w.open_in_new_tab(u, true),
            Some(("options", id)) => crate::ext::open_options(id),
            Some(("popupstate", id)) => if let Some(t) = w.active_tab() { crate::ext::debug_popup(id, &t) },
            Some(("sitedata", _)) => crate::privacy::print_site_data(),
            Some(("js", code)) => if let Some(wv) = w.active_webview() {
                let print = RcBlock::new(|r: *mut AnyObject, e: *mut NSError| {
                    let r = unsafe { r.as_ref() }.map(|o| o.downcast_ref::<NSString>().map(|s| s.to_string()).unwrap_or_else(|| format!("{o:?}")));
                    let e = unsafe { e.as_ref() }.map(|e| e.localizedDescription().to_string());
                    eprintln!("hush: js result={r:?} err={e:?}");
                });
                unsafe { wv.evaluateJavaScript_completionHandler(&NSString::from_str(code), Some(&print)) }
            },
            Some(("action", a)) => {
                let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
                let sel = Sel::register(&std::ffi::CString::new(a).unwrap());
                let ok = unsafe { app.sendAction_to_from(sel, None, None) };
                eprintln!("hush: action {a} handled={ok}");
            }
            Some(("menu", _)) => {
                let m = overflow_menu(MainThreadMarker::new().unwrap(), false);
                let privacy = m.itemWithTitle(ns_string!("Privacy")).and_then(|i| i.submenu());
                if let Some(p) = privacy {
                    p.update();
                    for i in p.itemArray().iter() {
                        if i.isSeparatorItem() { continue; }
                        let sub = i.submenu().map(|sm| sm.itemArray().iter().map(|x| x.title().to_string()).collect::<Vec<_>>());
                        eprintln!("hush: menu [{}] {} enabled={} {:?}", if i.state() == objc2_app_kit::NSControlStateValueOn { "x" } else { " " }, i.title(), i.isEnabled(), sub.unwrap_or_default());
                    }
                }
            }
            Some(("quit", _)) => NSApplication::sharedApplication(mtm).terminate(None),
            _ => {}
        }
    }
}

fn start_timers(_mtm: MainThreadMarker) {
    // Every minute: discard idle background tabs; every 30s: save session.
    let discard = RcBlock::new(|_t: std::ptr::NonNull<NSTimer>| {
        for w in windows() {
            w.discard_idle(IDLE_DISCARD_SECS);
        }
    });
    let save = RcBlock::new(|_t: std::ptr::NonNull<NSTimer>| save_session());
    unsafe {
        let t1 = NSTimer::scheduledTimerWithTimeInterval_repeats_block(60.0, true, &discard);
        t1.setTolerance(10.0);
        let t2 = NSTimer::scheduledTimerWithTimeInterval_repeats_block(30.0, true, &save);
        t2.setTolerance(5.0);
    }
}

// ---------------- shared WebKit config ----------------

/// A content controller with Hush's own scripts and message handler. `extensions`: for windows that have
/// extensions (not private ones), with the `chrome` alias their externally connectable pages need.
fn hush_content_controller(mtm: MainThreadMarker, msg: &MessageHandler, extensions: bool) -> Retained<WKUserContentController> {
    let ucc = unsafe { WKUserContentController::new(mtm) };
    unsafe {
        // The browser<->hush:// bridge lives in a private content world, so web pages never see
        // window.webkit (real Safari doesn't expose it; its presence identifies Hush).
        let hush_world = WKContentWorld::worldWithName(ns_string!("hush"), mtm);
        ucc.addScriptMessageHandler_contentWorld_name(ProtocolObject::from_ref(msg), &hush_world, ns_string!("hush"));
        let bridge = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            ns_string!("if(location.protocol==='hush:'){document.addEventListener('hush-msg',e=>{try{window.webkit.messageHandlers.hush.postMessage(JSON.parse(e.detail))}catch(x){}})}"),
            WKUserScriptInjectionTime::AtDocumentStart,
            true,
            &hush_world,
        );
        ucc.addUserScript(&bridge);
        // Global Privacy Control signal for every frame.
        let gpc = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
            WKUserScript::alloc(mtm),
            ns_string!("try{Object.defineProperty(Navigator.prototype,'globalPrivacyControl',{get:()=>true,configurable:true})}catch(e){}"),
            WKUserScriptInjectionTime::AtDocumentStart,
            false,
        );
        ucc.addUserScript(&gpc);
        // Passkeys need an Apple-granted entitlement Hush doesn't have, so WebKit rejects them.
        // Hide WebAuthn so sites offer their password / 2FA sign-in instead of a broken prompt.
        let no_passkeys = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
            WKUserScript::alloc(mtm),
            ns_string!("try{for(const k of ['PublicKeyCredential','AuthenticatorAttestationResponse','AuthenticatorAssertionResponse']){Object.defineProperty(window,k,{value:undefined,configurable:true,writable:true})}}catch(e){}"),
            WKUserScriptInjectionTime::AtDocumentStart,
            false,
        );
        if std::env::var("HUSH_PASSKEYS").is_err() { ucc.addUserScript(&no_passkeys); }
        // Referrer floor, in an isolated world pages can't see.
        let referrer = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(include_str!("../assets/referrer-floor.js")),
            WKUserScriptInjectionTime::AtDocumentStart,
            false,
            &WKContentWorld::defaultClientWorld(mtm),
        );
        ucc.addUserScript(&referrer);
        if let Some(src) = extensions.then(crate::ext::chrome_alias_script).flatten() {
            let alias = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(WKUserScript::alloc(mtm), &NSString::from_str(&src), WKUserScriptInjectionTime::AtDocumentStart, false);
            ucc.addUserScript(&alias);
        }
    }
    ucc
}

fn init_shared(mtm: MainThreadMarker) {
    let msg = MessageHandler::new(mtm);
    let ucc = hush_content_controller(mtm, &msg, true);
    let private_ucc = hush_content_controller(mtm, &msg, false);
    crate::privacy::follow(&private_ucc);
    let id = store::settings().data_store_id.unwrap_or_else(|| {
        let id = NSUUID::new().UUIDString().to_string();
        store::update_settings(|s| s.data_store_id = Some(id.clone()));
        id
    });
    let uuid = NSUUID::initWithUUIDString(NSUUID::alloc(), &NSString::from_str(&id)).unwrap_or_default();
    let store = unsafe { WKWebsiteDataStore::dataStoreForIdentifier(&uuid, mtm) };
    crate::privacy::harden_store(&store);
    let scheme = SchemeHandler::new(mtm);
    let downloads = DownloadDelegate::new(mtm);
    SHARED.with(|s| {
        let _ = s.set(Shared { ucc, private_ucc, store, scheme, downloads });
    });
    std::mem::forget(msg);
}

/// The one process pool every tab uses, set to keep a spare web content process running: a new tab then
/// takes it instead of waiting for one to launch (about 35 ms off the tab's first commit, for about 8 MB
/// while idle). `_WKProcessPoolConfiguration` is private API, so each selector is checked first. If one
/// is missing, or HUSH_NO_PREWARM is set, this is None and tabs keep WebKit's default pool, as before.
fn prewarming_pool() -> Option<Retained<AnyObject>> {
    thread_local! { static POOL: OnceCell<Option<Retained<AnyObject>>> = const { OnceCell::new() }; }
    POOL.with(|pool| {
        pool.get_or_init(|| {
            if std::env::var_os("HUSH_NO_PREWARM").is_some() {
                return None;
            }
            let config_class = AnyClass::get(c"_WKProcessPoolConfiguration")?;
            let pool_class = AnyClass::get(c"WKProcessPool")?;
            if config_class.instance_method(sel!(setPrewarmsProcessesAutomatically:)).is_none()
                || pool_class.instance_method(sel!(_initWithConfiguration:)).is_none()
            {
                return None;
            }
            unsafe {
                let config: Option<Retained<AnyObject>> = msg_send![config_class, new];
                let config = config?;
                let _: () = msg_send![&*config, setPrewarmsProcessesAutomatically: true];
                let pool: Allocated<AnyObject> = msg_send![pool_class, alloc];
                msg_send![pool, _initWithConfiguration: &*config]
            }
        })
        .clone()
    })
}

pub fn web_config(private: bool) -> Retained<WKWebViewConfiguration> {
    let mtm = MainThreadMarker::new().unwrap();
    SHARED.with(|s| {
        let sh = s.get().expect("shared config");
        unsafe {
            let cfg = WKWebViewConfiguration::new(mtm);
            if let Some(pool) = prewarming_pool() {
                let _: () = msg_send![&*cfg, setProcessPool: &*pool];
            }
            cfg.setUserContentController(if private { &sh.private_ucc } else { &sh.ucc });
            if private {
                let ephemeral = WKWebsiteDataStore::nonPersistentDataStore(mtm);
                crate::privacy::harden_store(&ephemeral);
                cfg.setWebsiteDataStore(&ephemeral);
            } else {
                cfg.setWebsiteDataStore(&sh.store);
                if let Some(c) = crate::ext::controller() { cfg.setWebExtensionController(Some(&c)); }
            }
            cfg.setURLSchemeHandler_forURLScheme(Some(ProtocolObject::from_ref(&*sh.scheme)), ns_string!("hush"));
            cfg.setApplicationNameForUserAgent(Some(&NSString::from_str(&safari_ua_suffix())));
            let prefs = cfg.preferences();
            prefs.setJavaScriptCanOpenWindowsAutomatically(false);
            prefs.setFraudulentWebsiteWarningEnabled(true);
            prefs.setElementFullscreenEnabled(true);
            prefs.setTabFocusesLinks(false);
            crate::privacy::harden(&prefs);
            cfg.defaultWebpagePreferences().setAllowsContentJavaScript(true);
            cfg.setAllowsAirPlayForMediaPlayback(true);
            cfg.setSuppressesIncrementalRendering(false);
            cfg
        }
    })
}

// ---------------- hush:// pages ----------------

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushSchemeHandler"]
    struct SchemeHandler;

    unsafe impl NSObjectProtocol for SchemeHandler {}

    unsafe impl WKURLSchemeHandler for SchemeHandler {
        #[unsafe(method(webView:startURLSchemeTask:))]
        fn start(&self, _wv: &WKWebView, task: &ProtocolObject<dyn WKURLSchemeTask>) {
            unsafe {
                let req = task.request();
                let Some(url) = req.URL() else { return };
                let s = url.absoluteString().map(|s| s.to_string()).unwrap_or_default();
                if let Some(q) = crate::search::query_of(&s) {
                    crate::search::start(task, &url, q);
                    return;
                }
                respond(task, &url, &newtab_html());
            }
        }

        #[unsafe(method(webView:stopURLSchemeTask:))]
        fn stop(&self, _wv: &WKWebView, task: &ProtocolObject<dyn WKURLSchemeTask>) {
            crate::search::stopped(task);
        }
    }
);

impl SchemeHandler {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

/// Answer a hush:// scheme task with an HTML page.
pub fn respond(task: &ProtocolObject<dyn WKURLSchemeTask>, url: &NSURL, html: &str) {
    let data = NSData::with_bytes(html.as_bytes());
    unsafe {
        let resp = NSURLResponse::initWithURL_MIMEType_expectedContentLength_textEncodingName(
            NSURLResponse::alloc(), url, Some(ns_string!("text/html")), data.length() as isize, Some(ns_string!("utf-8")));
        task.didReceiveResponse(&resp);
        task.didReceiveData(&data);
        task.didFinish();
    }
}

fn newtab_html() -> String {
    let json = serde_json::to_string(&store::shortcuts()).unwrap_or_else(|_| "[]".into()).replace('<', "\\u003c");
    include_str!("../assets/newtab.html").replace("__SHORTCUTS__", &json)
}

pub fn error_page(url: &str, msg: &str) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    format!(
        r#"<!doctype html><meta charset=utf-8><title>Can't open page</title><style>
        html,body{{margin:0;height:100%;background:#000;color:#ddd;font:14px -apple-system,sans-serif;display:flex;align-items:center;justify-content:center}}
        div{{max-width:520px;padding:24px}} h1{{font-size:20px;font-weight:600;margin:0 0 10px;color:#f2f2f2}}
        p{{color:#8a8a8a;line-height:1.5;word-break:break-all}} a{{color:#8ea6ff}}</style>
        <div><h1>Can't open this page</h1><p>{}</p><p>{}</p><p><a href="{}">Try again</a></p></div>"#,
        esc(msg), esc(url), esc(url)
    )
}

/// HTTPS-Only warning, shown in place of an http page.
pub fn https_warning_page(http_url: &str) -> String {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let cont: String = url::form_urlencoded::byte_serialize(http_url.as_bytes()).collect();
    format!(
        r#"<!doctype html><meta charset=utf-8><title>Not secure</title><style>
        html,body{{margin:0;height:100%;background:#000;color:#ddd;font:14px -apple-system,sans-serif;display:flex;align-items:center;justify-content:center}}
        div{{max-width:540px;padding:24px}} h1{{font-size:20px;font-weight:600;margin:0 0 10px;color:#f2f2f2}}
        p{{color:#8a8a8a;line-height:1.5}} code{{color:#ccc;word-break:break-all}} a{{color:#8ea6ff}}
        .go{{display:inline-block;margin-top:8px;padding:7px 12px;border:1px solid #3a3a3a;border-radius:6px;color:#e0a060;text-decoration:none}}</style>
        <div><h1>This site doesn't support a secure connection</h1>
        <p><code>{}</code></p>
        <p>HTTPS-Only mode is on. Over plain HTTP, anyone on your network (Wi-Fi owner, ISP) can read or change this page, including anything you type.</p>
        <p><a class=go href="hush://allow-http?u={}">Continue to HTTP site</a> &nbsp; <a href="javascript:history.back()">Go back</a></p></div>"#,
        esc(http_url), cont
    )
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushMessageHandler"]
    struct MessageHandler;

    unsafe impl NSObjectProtocol for MessageHandler {}

    unsafe impl WKScriptMessageHandler for MessageHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn receive(&self, _ucc: &WKUserContentController, msg: &WKScriptMessage) {
            unsafe {
                // Only our own hush:// pages may talk to the browser.
                let frame = msg.frameInfo();
                let scheme = frame.request().URL().and_then(|u| u.scheme()).map(|s| s.to_string()).unwrap_or_default();
                if std::env::var("HUSH_DEV_SCRIPT").is_ok() { eprintln!("hush: message from scheme={scheme} main={} body={:?}", frame.isMainFrame(), msg.body()); }
                if scheme != "hush" || !frame.isMainFrame() { return; }
                let body = msg.body();
                let Some(dict) = body.downcast_ref::<objc2_foundation::NSDictionary>() else { return };
                let dict: &objc2_foundation::NSDictionary<NSString, AnyObject> = &*(dict as *const objc2_foundation::NSDictionary as *const objc2_foundation::NSDictionary<NSString, AnyObject>);
                let cmd = dict.objectForKey(ns_string!("cmd")).and_then(|o| o.downcast::<NSString>().ok()).map(|s| s.to_string());
                let data = dict.objectForKey(ns_string!("data")).and_then(|o| o.downcast::<NSString>().ok()).map(|s| s.to_string());
                if cmd.as_deref() == Some("shortcuts") {
                    if let Some(d) = data {
                        if let Ok(v) = serde_json::from_str::<Vec<store::Shortcut>>(&d) {
                            let v: Vec<_> = v.into_iter().filter(|s| s.url.starts_with("http")).take(20).collect();
                            store::set_shortcuts(&v);
                        }
                    }
                }
            }
        }
    }
);

impl MessageHandler {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

// ---------------- downloads ----------------

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushDownloadDelegate"]
    struct DownloadDelegate;

    unsafe impl NSObjectProtocol for DownloadDelegate {}

    unsafe impl WKDownloadDelegate for DownloadDelegate {
        #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
        fn decide(&self, dl: &WKDownload, _resp: &NSURLResponse, name: &NSString, done: &block2::DynBlock<dyn Fn(*mut NSURL)>) {
            let path = unique_path(&sanitize(&name.to_string()));
            let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
            STATE.with(|s| {
                let mut s = s.borrow_mut();
                if let Some(d) = s.downloads.iter_mut().find(|d| ptr::eq(&*d.dl, dl)) {
                    d.name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    d.path = path.clone();
                }
            });
            done.call((Retained::as_ptr(&url) as *mut NSURL,));
        }

        #[unsafe(method(downloadDidFinish:))]
        fn finished(&self, dl: &WKDownload) {
            let path = STATE.with(|s| {
                let mut s = s.borrow_mut();
                s.downloads.iter_mut().find(|d| ptr::eq(&*d.dl, dl)).map(|d| { d.done = true; d.path.clone() })
            });
            if let Some(p) = path {
                // Makes the Dock's Downloads stack bounce, like Safari.
                unsafe {
                    NSDistributedNotificationCenter::defaultCenter().postNotificationName_object(
                        ns_string!("com.apple.DownloadFileFinished"), Some(&NSString::from_str(&p.to_string_lossy())));
                }
            }
        }

        #[unsafe(method(download:didFailWithError:resumeData:))]
        fn failed(&self, dl: &WKDownload, _e: &NSError, _r: Option<&NSData>) {
            STATE.with(|s| {
                if let Some(d) = s.borrow_mut().downloads.iter_mut().find(|d| ptr::eq(&*d.dl, dl)) { d.failed = true; }
            });
        }
    }
);

impl DownloadDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

pub fn track_download(dl: &WKDownload) {
    SHARED.with(|s| unsafe { dl.setDelegate(Some(ProtocolObject::from_ref(&*s.get().unwrap().downloads))) });
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        s.downloads.push(Download { name: "Downloading…".into(), path: PathBuf::new(), done: false, failed: false, dl: dl.retain() });
        if s.downloads.len() > 20 { s.downloads.remove(0); }
    });
    for w in windows() {
        w.show_downloads_button();
    }
}

fn downloads_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("Downloads")
}

fn sanitize(name: &str) -> String {
    let n: String = name.chars().map(|c| if c == '/' || c == ':' || c.is_control() { '_' } else { c }).collect();
    let n = n.trim_start_matches('.').trim().to_string();
    if n.is_empty() { "download".into() } else { n }
}

fn unique_path(name: &str) -> PathBuf {
    let dir = downloads_dir();
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    (1..1000).map(|i| dir.join(format!("{stem} ({i}){ext}"))).find(|p| !p.exists()).unwrap_or(p)
}

pub fn downloads_menu(mtm: MainThreadMarker) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    STATE.with(|s| {
        for (i, d) in s.borrow().downloads.iter().enumerate().rev() {
            let status = if d.failed { "  (failed)" } else if d.done { "" } else { "  (downloading)" };
            let item = menu_item(mtm, &format!("{}{}", d.name, status), Some(sel!(revealDownload:)), "");
            item.setTag(i as isize);
            menu.addItem(&item);
        }
    });
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&menu_item(mtm, "Open Downloads Folder", Some(sel!(showDownloadsFolder:)), ""));
    menu
}

/// Registrable domain of the front tab, if it's a web page.
fn current_site() -> Option<String> {
    let url = front_window()?.active_tab()?.url();
    if !url.starts_with("http") { return None; }
    let host = crate::urlutil::host_of(&url);
    (!host.is_empty()).then(|| crate::urlutil::site_of(&host))
}

/// Privacy settings. Checkmarks are set in `validateMenuItem:`.
fn privacy_menu(parent: &NSMenu, mtm: MainThreadMarker, with_keep_list: bool) {
    let none = NSEventModifierFlags::empty();
    let m = submenu(parent, mtm, "Privacy");
    add(&m, mtm, "HTTPS-Only Mode", "toggleHttpsOnly:", "", none)
        .setToolTip(Some(ns_string!("Warn before loading a site over plain http, which your network can read and change.")));
    add(&m, mtm, "Block Google Ads & Analytics Everywhere", "toggleGoogleAds:", "", none)
        .setToolTip(Some(ns_string!("Block Google's ad and analytics servers on every site, including Google's own.")));
    add(&m, mtm, "Allow WebRTC (new tabs)", "toggleWebRTC:", "", none)
        .setToolTip(Some(ns_string!("Needed for video calls in the browser. Off: sites can't use WebRTC to learn your IP address.")));
    m.addItem(&NSMenuItem::separatorItem(mtm));
    add(&m, mtm, "Clear Site Data on Quit", "toggleClearOnQuit:", "", none)
        .setToolTip(Some(ns_string!("On quit, delete cookies and storage for every site not on the keep-list, so trackers can't remember you.")));
    add(&m, mtm, "Keep Data for This Site on Quit", "toggleKeepSite:", "", none);
    if with_keep_list {
        let kept = store::settings().keep_site_data;
        let list = submenu(&m, mtm, &format!("Sites Kept on Quit ({})", kept.len()));
        if kept.is_empty() {
            let i = menu_item(mtm, "None yet: open a site and choose Keep Data", None, "");
            i.setEnabled(false);
            list.addItem(&i);
        }
        for site in kept {
            let i = menu_item(mtm, &format!("Remove {site}"), Some(sel!(removeKeptSite:)), "");
            unsafe { i.setRepresentedObject(Some(&NSString::from_str(&site))) };
            list.addItem(&i);
        }
    }
}

// ---------------- menus ----------------

fn menu_item(mtm: MainThreadMarker, title: &str, action: Option<Sel>, key: &str) -> Retained<NSMenuItem> {
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(NSMenuItem::alloc(mtm), &NSString::from_str(title), action, &NSString::from_str(key))
    }
}

fn add(menu: &NSMenu, mtm: MainThreadMarker, title: &str, action: &str, key: &str, mods: NSEventModifierFlags) -> Retained<NSMenuItem> {
    let item = menu_item(mtm, title, Some(Sel::register(&std::ffi::CString::new(action).unwrap())), key);
    item.setKeyEquivalentModifierMask(mods);
    menu.addItem(&item);
    item
}

fn submenu(main: &NSMenu, mtm: MainThreadMarker, title: &str) -> Retained<NSMenu> {
    let item = menu_item(mtm, title, None, "");
    let m = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
    item.setSubmenu(Some(&m));
    main.addItem(&item);
    m
}

fn build_main_menu(mtm: MainThreadMarker) {
    let cmd = NSEventModifierFlags::Command;
    let cmd_shift = cmd | NSEventModifierFlags::Shift;
    let cmd_opt = cmd | NSEventModifierFlags::Option;
    let ctrl = NSEventModifierFlags::Control;
    let main = NSMenu::new(mtm);

    let app = submenu(&main, mtm, "Hush");
    add(&app, mtm, "About Hush", "orderFrontStandardAboutPanel:", "", cmd);
    app.addItem(&NSMenuItem::separatorItem(mtm));
    add(&app, mtm, "Make Hush the Default Browser", "makeDefaultBrowser:", "", cmd);
    add(&app, mtm, "Import from Helium…", "importHelium:", "", cmd);
    add(&app, mtm, "Clear Browsing Data…", "clearBrowsingData:", "\u{8}", cmd_shift);
    app.addItem(&NSMenuItem::separatorItem(mtm));
    add(&app, mtm, "Hide Hush", "hide:", "h", cmd);
    add(&app, mtm, "Hide Others", "hideOtherApplications:", "h", cmd_opt);
    add(&app, mtm, "Show All", "unhideAllApplications:", "", cmd);
    app.addItem(&NSMenuItem::separatorItem(mtm));
    add(&app, mtm, "Restart Hush", "restartHush:", "", cmd);
    add(&app, mtm, "Quit Hush", "terminate:", "q", cmd);

    let file = submenu(&main, mtm, "File");
    add(&file, mtm, "New Tab", "newTab:", "t", cmd);
    add(&file, mtm, "New Window", "newWindow:", "n", cmd);
    add(&file, mtm, "New Private Window", "newPrivateWindow:", "n", cmd_shift);
    add(&file, mtm, "Reopen Closed Tab", "reopenClosedTab:", "t", cmd_shift);
    add(&file, mtm, "Open Location…", "focusLocation:", "l", cmd);
    file.addItem(&NSMenuItem::separatorItem(mtm));
    add(&file, mtm, "Close Tab", "closeTab:", "w", cmd);
    add(&file, mtm, "Close Window", "performClose:", "w", cmd_shift);

    let edit = submenu(&main, mtm, "Edit");
    add(&edit, mtm, "Undo", "undo:", "z", cmd);
    add(&edit, mtm, "Redo", "redo:", "z", cmd_shift);
    edit.addItem(&NSMenuItem::separatorItem(mtm));
    add(&edit, mtm, "Cut", "cut:", "x", cmd);
    add(&edit, mtm, "Copy", "copy:", "c", cmd);
    add(&edit, mtm, "Paste", "paste:", "v", cmd);
    add(&edit, mtm, "Paste and Match Style", "pasteAsPlainText:", "v", cmd_opt | NSEventModifierFlags::Shift);
    add(&edit, mtm, "Select All", "selectAll:", "a", cmd);
    edit.addItem(&NSMenuItem::separatorItem(mtm));
    add(&edit, mtm, "Copy Page URL", "copyPageURL:", "c", cmd_shift);
    add(&edit, mtm, "Find…", "findInPage:", "f", cmd);
    add(&edit, mtm, "Find Next", "findNextMatch:", "g", cmd);
    add(&edit, mtm, "Find Previous", "findPreviousMatch:", "g", cmd_shift);

    let view = submenu(&main, mtm, "View");
    add(&view, mtm, "Reload Page", "hushReload:", "r", cmd);
    add(&view, mtm, "Reload Ignoring Cache", "hushHardReload:", "r", cmd_shift);
    view.addItem(&NSMenuItem::separatorItem(mtm));
    add(&view, mtm, "Zoom In", "zoomIn:", "=", cmd);
    add(&view, mtm, "Zoom Out", "zoomOut:", "-", cmd);
    add(&view, mtm, "Actual Size", "zoomReset:", "0", cmd);
    view.addItem(&NSMenuItem::separatorItem(mtm));
    add(&view, mtm, "Toggle Bookmarks Bar", "toggleBookmarksBar:", "b", cmd_shift);
    add(&view, mtm, "Toggle Tracker Blocking for Site", "toggleShield:", "", cmd);
    add(&view, mtm, "Enter Full Screen", "toggleFullScreen:", "f", cmd | ctrl);

    privacy_menu(&main, mtm, false);

    let hist = submenu(&main, mtm, "History");
    add(&hist, mtm, "Back", "hushBack:", "[", cmd);
    add(&hist, mtm, "Forward", "hushForward:", "]", cmd);

    let bm = submenu(&main, mtm, "Bookmarks");
    add(&bm, mtm, "Bookmark This Page", "bookmarkPage:", "d", cmd);

    let win = submenu(&main, mtm, "Window");
    add(&win, mtm, "Minimize", "performMiniaturize:", "m", cmd);
    add(&win, mtm, "Zoom", "performZoom:", "", cmd);
    win.addItem(&NSMenuItem::separatorItem(mtm));
    add(&win, mtm, "Show Next Tab", "nextTab:", "\t", ctrl);
    add(&win, mtm, "Show Previous Tab", "previousTab:", "\t", ctrl | NSEventModifierFlags::Shift);
    add(&win, mtm, "Next Tab", "nextTab:", "}", cmd);
    add(&win, mtm, "Previous Tab", "previousTab:", "{", cmd);
    add(&win, mtm, "Next Tab ", "nextTab:", "\u{f703}", cmd_opt);
    add(&win, mtm, "Previous Tab ", "previousTab:", "\u{f702}", cmd_opt);
    for i in 1..=9 {
        let it = add(&win, mtm, &format!("Tab {i}"), "selectTabByTag:", &i.to_string(), cmd);
        it.setTag(i);
    }
    win.addItem(&NSMenuItem::separatorItem(mtm));
    add(&win, mtm, "Downloads", "showDownloadsFolder:", "j", cmd_opt);

    let app_obj = NSApplication::sharedApplication(mtm);
    app_obj.setMainMenu(Some(&main));
    app_obj.setWindowsMenu(Some(&win));
}

/// The "⋯" toolbar menu.
pub fn overflow_menu(mtm: MainThreadMarker, _private: bool) -> Retained<NSMenu> {
    let none = NSEventModifierFlags::empty();
    let m = NSMenu::new(mtm);
    add(&m, mtm, "New Tab", "newTab:", "", none);
    add(&m, mtm, "New Window", "newWindow:", "", none);
    add(&m, mtm, "New Private Window", "newPrivateWindow:", "", none);
    m.addItem(&NSMenuItem::separatorItem(mtm));
    add(&m, mtm, "Find in Page…", "findInPage:", "", none);
    add(&m, mtm, "Toggle Bookmarks Bar", "toggleBookmarksBar:", "", none);
    add(&m, mtm, "Downloads", "showDownloadsFolder:", "", none);
    let ext = submenu(&m, mtm, "Extensions");
    crate::ext::fill_menu(&ext, mtm);
    privacy_menu(&m, mtm, true);
    m.addItem(&NSMenuItem::separatorItem(mtm));
    add(&m, mtm, "Clear Browsing Data…", "clearBrowsingData:", "", none);
    add(&m, mtm, "Import from Helium…", "importHelium:", "", none);
    add(&m, mtm, "Make Hush the Default Browser", "makeDefaultBrowser:", "", none);
    m.addItem(&NSMenuItem::separatorItem(mtm));
    let profile = menu_item(mtm, &format!("Profile: {}", store::PROFILE), None, "");
    profile.setEnabled(false);
    m.addItem(&profile);
    m
}

// ---------------- system integration ----------------

/// Quit normally (session saved, clear-on-quit honored), then reopen the app bundle,
/// which picks up a newly installed build.
fn restart(mtm: MainThreadMarker) {
    let bundle = objc2_foundation::NSBundle::mainBundle().bundlePath().to_string();
    let script = format!("while kill -0 {} 2>/dev/null; do sleep 0.2; done; open \"$0\"", std::process::id());
    if std::process::Command::new("/bin/sh").args(["-c", &script, &bundle]).spawn().is_ok() {
        NSApplication::sharedApplication(mtm).terminate(None);
    }
}

fn make_default_browser() {
    let ws = NSWorkspace::sharedWorkspace();
    let app_url = objc2_foundation::NSBundle::mainBundle().bundleURL();
    for scheme in ["http", "https"] {
        let block = RcBlock::new(|_e: *mut NSError| {});
        ws.setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(&app_url, &NSString::from_str(scheme), Some(&block));
    }
    let block = RcBlock::new(|_e: *mut NSError| {});
    if let Some(html) = objc2_uniform_type_html() {
        ws.setDefaultApplicationAtURL_toOpenContentType_completionHandler(&app_url, &html, Some(&block));
    }
}

fn objc2_uniform_type_html() -> Option<Retained<objc2_uniform_type_identifiers::UTType>> {
    objc2_uniform_type_identifiers::UTType::typeWithIdentifier(ns_string!("public.html"))
}

fn clear_browsing_data(mtm: MainThreadMarker) {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(ns_string!("Clear browsing data?"));
    alert.setInformativeText(ns_string!("Removes history, cookies, site data, cache and favicons for the root profile. Bookmarks and shortcuts are kept. You will be signed out of websites."));
    alert.addButtonWithTitle(ns_string!("Clear"));
    alert.addButtonWithTitle(ns_string!("Cancel"));
    if alert.runModal() != NSAlertFirstButtonReturn {
        return;
    }
    store::clear_history();
    crate::favicon::clear();
    unsafe {
        let types = WKWebsiteDataStore::allWebsiteDataTypes(mtm);
        let since = objc2_foundation::NSDate::distantPast();
        let done = RcBlock::new(|| {});
        data_store().removeDataOfTypes_modifiedSince_completionHandler(&types, &since, &done);
    }
}

