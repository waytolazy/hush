//! `chrome.identity.launchWebAuthFlow` for extensions.
//!
//! The shim (`assets/ext-compat.js`) sends `{op: "launchWebAuthFlow", json: <details>, host: <redirect label>}` to
//! the reserved native-message application id `hush.identity`; `ext::native_message` hands it to `launch` here.
//! We load `details.url` in a web view on the normal (persistent) data store, so the user's existing logins carry
//! over as they do in Chrome, and watch every navigation, redirects included: one to
//! `https://<extension id>.chromiumapp.org/...` is cancelled and its full URL is the answer.
//!
//! Interactive flows get their own small window that shows where the user is signing in; closing it answers
//! "The user did not approve access.". Non-interactive flows use a web view that is never shown, and fail with
//! "User interaction required." as soon as the page has loaded without redirecting (unless the extension asked
//! to keep waiting), or when the time runs out.
//!
//! The flow web view never gets the extension controller (so no extension content scripts run in it) and
//! uses the private-window content controller (Hush's own scripts only). One flow per extension at a time.

use std::cell::{Cell, RefCell};
use std::ptr;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAppearance, NSAppearanceCustomization, NSAppearanceNameDarkAqua, NSAutoresizingMaskOptions, NSBackingStoreType, NSColor,
    NSTextField, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSDictionary, NSError, NSNotification, NSPoint, NSRect, NSSize, NSString, NSTimer, NSURLRequest, NSURL,
};
use objc2_web_kit::{
    WKNavigation, WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate, WKUIDelegate, WKWebView,
    WKWebViewConfiguration, WKWindowFeatures,
};

/// The reserved native-message application id of the shim's identity calls.
pub const APP: &str = "hush.identity";

pub const ERR_USER: &str = "The user did not approve access.";
pub const ERR_UI: &str = "User interaction required.";
pub const ERR_LOAD: &str = "Authorization page could not be loaded.";
pub const ERR_TIMEOUT: &str = "Page load timed out.";
pub const ERR_URL: &str = "Invalid URL.";
pub const ERR_BUSY: &str = "Authorization page already open.";

/// How long a non-interactive flow may take when the extension doesn't say, and the most it may be given.
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const MAX_TIMEOUT_MS: u64 = 120_000;

/// What `launchWebAuthFlow` was asked.
#[derive(Debug, PartialEq)]
pub struct Options {
    pub url: String,
    pub interactive: bool,
    /// Non-interactive only: fail as soon as the page has loaded without redirecting.
    pub abort_on_load: bool,
    pub timeout_ms: u64,
}

/// Reads the `details` object of `launchWebAuthFlow`. The URL must be http or https.
pub fn parse_options(json: &str) -> Result<Options, &'static str> {
    let v: serde_json::Value = serde_json::from_str(json).map_err(|_| ERR_URL)?;
    let url = v.get("url").and_then(|u| u.as_str()).ok_or(ERR_URL)?;
    let parsed = url::Url::parse(url).map_err(|_| ERR_URL)?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(ERR_URL);
    }
    let flag = |k: &str, default: bool| v.get(k).and_then(|b| b.as_bool()).unwrap_or(default);
    let timeout = v
        .get("timeoutMsForNonInteractive")
        .and_then(|t| t.as_f64())
        .filter(|t| t.is_finite() && *t > 0.0)
        .map(|t| (t as u64).min(MAX_TIMEOUT_MS))
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    Ok(Options { url: parsed.to_string(), interactive: flag("interactive", false), abort_on_load: flag("abortOnLoadForNonInteractive", true), timeout_ms: timeout })
}

/// A DNS label that can stand for an extension in `https://<label>.chromiumapp.org`.
pub fn valid_label(l: &str) -> bool {
    !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `url` is an address under the extension's redirect URL: https, the exact host
/// `<label>.chromiumapp.org` (no other host that merely contains it), no port, no user info.
pub fn is_redirect(url: &str, label: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    u.scheme() == "https"
        && u.port().is_none()
        && u.username().is_empty()
        && u.password().is_none()
        && u.host_str() == Some(&format!("{label}.chromiumapp.org"))
}

struct Flow {
    id: u64,
    ext: String,
    label: String,
    interactive: bool,
    abort_on_load: bool,
    reply: RcBlock<dyn Fn(*mut AnyObject, *mut NSError)>,
    web: Retained<WKWebView>,
    window: Option<Retained<NSWindow>>,
    field: Option<Retained<NSTextField>>,
    _delegate: Retained<FlowDelegate>,
    timer: Option<Retained<NSTimer>>,
    /// The first page has finished or failed.
    settled: bool,
}

thread_local! {
    static FLOWS: RefCell<Vec<Flow>> = const { RefCell::new(Vec::new()) };
    /// Finished flows, kept a moment: they end from inside their own delegate's methods.
    static GRAVE: RefCell<Vec<Flow>> = const { RefCell::new(Vec::new()) };
    static NEXT: Cell<u64> = const { Cell::new(1) };
}

define_class!(
    /// Navigation, UI and window delegate of one flow (the ivar is the flow's id).
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushIdentityFlowDelegate"]
    #[ivars = u64]
    struct FlowDelegate;

    unsafe impl NSObjectProtocol for FlowDelegate {}

    unsafe impl WKNavigationDelegate for FlowDelegate {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide(&self, _wv: &WKWebView, action: &WKNavigationAction, decide: &block2::DynBlock<dyn Fn(objc2_web_kit::WKNavigationActionPolicy)>) {
            let url = unsafe { action.request().URL() }.and_then(|u| u.absoluteString()).map(|s| s.to_string()).unwrap_or_default();
            let id = *self.ivars();
            let label = FLOWS.with(|f| f.borrow().iter().find(|x| x.id == id).map(|x| x.label.clone()));
            let Some(label) = label else { return decide.call((WKNavigationActionPolicy::Cancel,)) };
            if is_redirect(&url, &label) {
                decide.call((WKNavigationActionPolicy::Cancel,));
                // Only the page itself answers: a frame inside it (an ad, a widget) could otherwise hand the
                // extension a code of its own making.
                if unsafe { action.targetFrame() }.is_some_and(|f| unsafe { f.isMainFrame() }) {
                    finish(id, Ok(url));
                }
            } else if matches!(url.split(':').next(), Some("http" | "https" | "about" | "blob" | "data")) {
                decide.call((WKNavigationActionPolicy::Allow,));
            } else {
                // No other app or scheme is opened from a sign-in page.
                decide.call((WKNavigationActionPolicy::Cancel,));
            }
        }

        #[unsafe(method(webView:didCommitNavigation:))]
        fn did_commit(&self, wv: &WKWebView, _n: Option<&WKNavigation>) { show_address(*self.ivars(), wv); }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, wv: &WKWebView, _n: Option<&WKNavigation>) {
            let id = *self.ivars();
            show_address(id, wv);
            let abort = FLOWS.with(|f| f.borrow_mut().iter_mut().find(|x| x.id == id).map(|x| { x.settled = true; !x.interactive && x.abort_on_load }));
            if abort == Some(true) { finish(id, Err(ERR_UI)); }
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(&self, _wv: &WKWebView, _n: Option<&WKNavigation>, err: &NSError) { self.failed(err); }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(&self, _wv: &WKWebView, _n: Option<&WKNavigation>, err: &NSError) { self.failed(err); }
    }

    unsafe impl WKUIDelegate for FlowDelegate {
        /// A sign-in page that opens a popup gets it in the same view.
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_webview(&self, wv: &WKWebView, _cfg: &WKWebViewConfiguration, action: &WKNavigationAction, _f: &WKWindowFeatures) -> Option<Retained<WKWebView>> {
            let req = unsafe { action.request() };
            unsafe { wv.loadRequest(&req) };
            None
        }
    }

    unsafe impl NSWindowDelegate for FlowDelegate {
        #[unsafe(method(windowWillClose:))]
        fn will_close(&self, _n: &NSNotification) { finish(*self.ivars(), Err(ERR_USER)); }
    }
);

impl FlowDelegate {
    /// A failed first load ends the flow (a cancelled one is our own redirect decision). Later failures
    /// leave the window to the user.
    fn failed(&self, err: &NSError) {
        let id = *self.ivars();
        if err.code() == -999 { return; }
        let first = FLOWS.with(|f| f.borrow_mut().iter_mut().find(|x| x.id == id).map(|x| !std::mem::replace(&mut x.settled, true)));
        if first == Some(true) { finish(id, Err(ERR_LOAD)); }
    }
}

/// Shows the address the flow's page is at, so the user can see where they are signing in.
fn show_address(id: u64, wv: &WKWebView) {
    let url = unsafe { wv.URL() }.and_then(|u| u.absoluteString()).map(|s| s.to_string()).unwrap_or_default();
    FLOWS.with(|f| {
        if let Some(fl) = f.borrow().iter().find(|x| x.id == id) {
            if let Some(field) = &fl.field { field.setStringValue(&NSString::from_str(&url)); }
            if let Some(w) = &fl.window {
                let host = url::Url::parse(&url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default();
                w.setTitle(&NSString::from_str(&format!("Sign in: {host}")));
            }
        }
    });
}

/// Ends flow `id` once: answers the extension, closes the window and drops the web view.
fn finish(id: u64, result: Result<String, &str>) {
    let Some(flow) = FLOWS.with(|f| {
        let mut f = f.borrow_mut();
        f.iter().position(|x| x.id == id).map(|i| f.remove(i))
    }) else { return };
    if let Some(t) = &flow.timer { t.invalidate(); }
    unsafe {
        flow.web.setNavigationDelegate(None);
        flow.web.setUIDelegate(None);
        flow.web.stopLoading();
    }
    if let Some(w) = &flow.window {
        w.setDelegate(None);
        w.close();
    }
    match &result {
        Ok(url) => {
            let (k, v) = (NSString::from_str("url"), NSString::from_str(url));
            let d = NSDictionary::from_slices(&[&*k], &[&*v]);
            flow.reply.call((Retained::as_ptr(&d) as *mut AnyObject, ptr::null_mut()));
        }
        Err(msg) => {
            let e = crate::nativemsg::ns_error(msg);
            flow.reply.call((ptr::null_mut(), Retained::as_ptr(&e) as *mut NSError));
        }
    }
    GRAVE.with(|g| g.borrow_mut().push(flow));
    let sweep = RcBlock::new(|_t: ptr::NonNull<NSTimer>| GRAVE.with(|g| g.borrow_mut().clear()));
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(2.0, false, &sweep) };
}

fn fail(reply: &RcBlock<dyn Fn(*mut AnyObject, *mut NSError)>, msg: &str) {
    let e = crate::nativemsg::ns_error(msg);
    reply.call((ptr::null_mut(), Retained::as_ptr(&e) as *mut NSError));
}

/// Starts a flow for extension `ext` (`name` for the window). `label` is the part of the redirect host before
/// `.chromiumapp.org`, which Hush decides (`ext::redirect_label`), never the extension.
pub fn launch(ext: &str, name: &str, label: &str, json: &str, reply: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>) {
    let reply = reply.copy();
    let label = label.to_string();
    let opts = match parse_options(json) {
        Ok(o) if valid_label(&label) => o,
        Ok(_) => return fail(&reply, ERR_URL),
        Err(e) => return fail(&reply, e),
    };
    let Some(mtm) = MainThreadMarker::new() else { return fail(&reply, ERR_LOAD) };
    if FLOWS.with(|f| f.borrow().iter().any(|x| x.ext == ext)) {
        return fail(&reply, ERR_BUSY);
    }
    let Some(url) = NSURL::URLWithString(&NSString::from_str(&opts.url)) else { return fail(&reply, ERR_URL) };
    let id = NEXT.with(|n| n.replace(n.get() + 1));
    let delegate: Retained<FlowDelegate> = unsafe { msg_send![super(FlowDelegate::alloc(mtm).set_ivars(id)), init] };

    // Hush's own scripts only (the private-window content controller), no extension controller, and the
    // normal data store, so a site the user is already signed in to recognises them.
    let cfg = crate::app::web_config(true);
    unsafe { cfg.setWebsiteDataStore(&crate::app::data_store()) };
    let size = NSSize::new(520.0, 680.0);
    let bar = 28.0;
    let web = unsafe {
        WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(size.width, size.height - bar)), &cfg)
    };
    unsafe {
        web.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        web.setUIDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        web.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
    }

    let (mut window, mut field) = (None, None);
    if opts.interactive {
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable | NSWindowStyleMask::Miniaturizable;
        let w = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), size), style, NSBackingStoreType::Buffered, false) };
        unsafe { w.setReleasedWhenClosed(false) };
        w.setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }).as_deref());
        w.setBackgroundColor(Some(&NSColor::blackColor()));
        w.setMinSize(NSSize::new(380.0, 400.0));
        w.setTitle(&NSString::from_str(&format!("Sign in for {name}")));
        let root = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), size));
        let f = NSTextField::labelWithString(&NSString::from_str(&opts.url), mtm);
        f.setFrame(NSRect::new(NSPoint::new(8.0, size.height - bar + 5.0), NSSize::new(size.width - 16.0, 18.0)));
        f.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
        f.setSelectable(true);
        f.setTextColor(Some(&NSColor::lightGrayColor()));
        root.addSubview(&f);
        root.addSubview(&web);
        w.setContentView(Some(&root));
        w.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        w.center();
        window = Some(w);
        field = Some(f);
    }

    let timer = (!opts.interactive).then(|| {
        let t = RcBlock::new(move |_t: ptr::NonNull<NSTimer>| finish(id, Err(ERR_TIMEOUT)));
        unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(opts.timeout_ms as f64 / 1000.0, false, &t) }
    });
    FLOWS.with(|f| {
        f.borrow_mut().push(Flow { id, ext: ext.to_string(), label, interactive: opts.interactive, abort_on_load: opts.abort_on_load, reply, web: web.clone(), window: window.clone(), field, _delegate: delegate, timer, settled: false })
    });
    unsafe { web.loadRequest(&NSURLRequest::requestWithURL(&url)) };
    if let Some(w) = window {
        w.makeKeyAndOrderFront(None);
        objc2_app_kit::NSApplication::sharedApplication(mtm).activate();
    }
}

/// Ends the flows of an extension that is being unloaded.
pub fn cancel_for(ext: &str) {
    let ids: Vec<u64> = FLOWS.with(|f| f.borrow().iter().filter(|x| x.ext == ext).map(|x| x.id).collect());
    for id in ids { finish(id, Err(ERR_USER)); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_matches_only_the_extensions_own_https_host() {
        let id = "abcdefghijklmnopabcdefghijklmnop";
        assert!(is_redirect(&format!("https://{id}.chromiumapp.org/cb?code=xyz"), id));
        assert!(is_redirect(&format!("https://{id}.chromiumapp.org"), id));
        assert!(is_redirect(&format!("HTTPS://{}.ChromiumApp.org/x", id.to_uppercase()), id));
        assert!(!is_redirect(&format!("http://{id}.chromiumapp.org/cb"), id));
        assert!(!is_redirect(&format!("https://{id}.chromiumapp.org.evil.com/cb"), id));
        assert!(!is_redirect(&format!("https://evil{id}.chromiumapp.org/cb"), id));
        assert!(!is_redirect(&format!("https://{id}.chromiumapp.org@evil.com/cb"), id));
        assert!(!is_redirect(&format!("https://evil.com/{id}.chromiumapp.org/"), id));
        assert!(!is_redirect(&format!("https://{id}.chromiumapp.org:8443/cb"), id));
        assert!(!is_redirect(&format!("https://user@{id}.chromiumapp.org/cb"), id));
        assert!(!is_redirect("https://other.chromiumapp.org/cb", id));
        assert!(!is_redirect(&format!("chrome-extension://{id}/cb"), id));
        assert!(!is_redirect("not a url", id));
    }

    #[test]
    fn labels() {
        assert!(valid_label("abcdefghijklmnopabcdefghijklmnop"));
        assert!(valid_label("1c2b-3d"));
        for bad in ["", "-a", "a-", "A", "a.b", "a/b", "a b", &"a".repeat(64)] {
            assert!(!valid_label(bad), "{bad:?}");
        }
    }

    #[test]
    fn options() {
        let o = parse_options(r#"{"url": "https://accounts.example.com/auth?x=1"}"#).unwrap();
        assert_eq!(o, Options { url: "https://accounts.example.com/auth?x=1".into(), interactive: false, abort_on_load: true, timeout_ms: DEFAULT_TIMEOUT_MS });
        let o = parse_options(r#"{"url": "http://127.0.0.1:8000/a", "interactive": true, "abortOnLoadForNonInteractive": false, "timeoutMsForNonInteractive": 2500}"#).unwrap();
        assert!(o.interactive && !o.abort_on_load && o.timeout_ms == 2500);
        // The timeout is capped and must be positive.
        assert_eq!(parse_options(r#"{"url": "https://a.com/", "timeoutMsForNonInteractive": 99999999}"#).unwrap().timeout_ms, MAX_TIMEOUT_MS);
        assert_eq!(parse_options(r#"{"url": "https://a.com/", "timeoutMsForNonInteractive": -5}"#).unwrap().timeout_ms, DEFAULT_TIMEOUT_MS);
        for bad in [r#"{}"#, r#"{"url": 3}"#, r#"{"url": "javascript:alert(1)"}"#, r#"{"url": "file:///etc/passwd"}"#, r#"{"url": "chrome-extension://x/y"}"#, r#"{"url": "relative/path"}"#, "not json"] {
            assert_eq!(parse_options(bad), Err(ERR_URL), "{bad}");
        }
    }

    #[test]
    fn error_strings_are_chromes() {
        assert_eq!(ERR_USER, "The user did not approve access.");
        assert_eq!(ERR_UI, "User interaction required.");
        // Claude's own error classification looks for these phrases.
        assert!(ERR_TIMEOUT.contains("timed out") && ERR_LOAD.contains("could not be loaded"));
    }
}
