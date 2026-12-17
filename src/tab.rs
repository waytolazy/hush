//! One browser tab. The WKWebView is optional: background tabs can be discarded to save RAM
//! and are rebuilt from their saved interaction state when selected again.

use std::cell::{Cell, RefCell};
use std::ptr;

use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, DefinedClass, MainThreadOnly, Message};
use objc2_app_kit::{NSEvent, NSImage, NSMenu};
use objc2_foundation::{MainThreadMarker, NSError, NSRect, NSString, NSURL};
use objc2_web_kit::{WKNavigation, WKWebExtensionContext, WKWebExtensionTab, WKWebExtensionWindow, WKWebView, WKWebViewConfiguration};

use crate::window::HushWindow;

pub struct TabIvars {
    pub id: u64,
    pub webview: RefCell<Option<Retained<WKWebView>>>,
    pub url: RefCell<String>,
    pub title: RefCell<String>,
    pub favicon: RefCell<Option<Retained<NSImage>>>,
    pub loading: Cell<bool>,
    pub progress: Cell<f64>,
    pub last_active: Cell<f64>,
    pub saved_state: RefCell<Option<Retained<AnyObject>>>,
    pub window: RefCell<Weak<HushWindow>>,
    pub upgraded: RefCell<Option<String>>,
    /// HTTPS-Only warning shown for this http URL; "Continue" is only honored for it.
    pub http_warning: RefCell<Option<String>>,
    /// The next navigation is our own simulated warning page: let it through.
    pub showing_warning: Cell<bool>,
    /// Main-frame response URL whose `Referrer-Policy` header is weak; the floor is added when it commits.
    pub weak_referrer: RefCell<Option<String>>,
    /// The web process died while the tab was in the background: reload it when it is selected.
    pub needs_reload: Cell<bool>,
    /// Navigation of our own error / HTTPS-warning page, until it commits.
    pub simulated: RefCell<Option<Retained<WKNavigation>>>,
    /// The committed page is one of those: not a visit, so no history, title or favicon for it.
    pub on_simulated: Cell<bool>,
}

pub struct WebViewIvars {
    tab: RefCell<Weak<HushTab>>,
}

define_class!(
    /// The page view of a tab: a WKWebView that adds the extensions' context-menu items to its menu.
    #[unsafe(super(WKWebView))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushWebView"]
    #[ivars = WebViewIvars]
    pub struct HushWebView;

    impl HushWebView {
        #[unsafe(method(willOpenMenu:withEvent:))]
        fn will_open_menu(&self, menu: &NSMenu, event: &NSEvent) {
            let _: () = unsafe { msg_send![super(self), willOpenMenu: menu, withEvent: event] };
            let tab = self.ivars().tab.borrow().load();
            if let Some(t) = tab {
                crate::ext::add_menu_items(menu, &t);
            }
        }
    }
);

impl HushWebView {
    pub fn create(mtm: MainThreadMarker, frame: NSRect, config: &WKWebViewConfiguration, tab: &HushTab) -> Retained<WKWebView> {
        let this = mtm.alloc::<Self>().set_ivars(WebViewIvars { tab: RefCell::new(Weak::from_retained(&tab.retain())) });
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame, configuration: config] };
        Retained::into_super(this)
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushTab"]
    #[ivars = TabIvars]
    pub struct HushTab;

    unsafe impl NSObjectProtocol for HushTab {}

    unsafe impl WKWebExtensionTab for HushTab {
        #[unsafe(method_id(windowForWebExtensionContext:))]
        fn ext_window(&self, _c: &WKWebExtensionContext) -> Option<Retained<ProtocolObject<dyn WKWebExtensionWindow>>> {
            self.window().map(ProtocolObject::from_retained)
        }

        #[unsafe(method(indexInWindowForWebExtensionContext:))]
        fn ext_index(&self, _c: &WKWebExtensionContext) -> usize {
            self.window().and_then(|w| w.index_of(self)).unwrap_or(usize::MAX)
        }

        #[unsafe(method_id(webViewForWebExtensionContext:))]
        fn ext_webview(&self, _c: &WKWebExtensionContext) -> Option<Retained<WKWebView>> {
            self.webview()
        }

        #[unsafe(method_id(titleForWebExtensionContext:))]
        fn ext_title(&self, _c: &WKWebExtensionContext) -> Option<Retained<NSString>> {
            Some(NSString::from_str(&self.ivars().title.borrow()))
        }

        #[unsafe(method_id(urlForWebExtensionContext:))]
        fn ext_url(&self, _c: &WKWebExtensionContext) -> Option<Retained<NSURL>> {
            NSURL::URLWithString(&NSString::from_str(&self.ivars().url.borrow()))
        }

        #[unsafe(method(isSelectedForWebExtensionContext:))]
        fn ext_selected(&self, _c: &WKWebExtensionContext) -> bool {
            self.window().map(|w| w.active_tab().map(|t| ptr::eq(&*t, self)).unwrap_or(false)).unwrap_or(false)
        }

        #[unsafe(method(isLoadingCompleteForWebExtensionContext:))]
        fn ext_loaded(&self, _c: &WKWebExtensionContext) -> bool {
            !self.ivars().loading.get()
        }

        #[unsafe(method(shouldGrantPermissionsOnUserGestureForWebExtensionContext:))]
        fn ext_grant_on_gesture(&self, _c: &WKWebExtensionContext) -> bool {
            true
        }

        #[unsafe(method(activateForWebExtensionContext:completionHandler:))]
        fn ext_activate(&self, _c: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(w) = self.window() {
                if let Some(i) = w.index_of(self) { w.activate(i); }
            }
            done.call((ptr::null_mut(),));
        }

        #[unsafe(method(closeForWebExtensionContext:completionHandler:))]
        fn ext_close(&self, _c: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(w) = self.window() {
                if let Some(i) = w.index_of(self) { w.close_tab(i); }
            }
            done.call((ptr::null_mut(),));
        }

        #[unsafe(method(loadURL:forWebExtensionContext:completionHandler:))]
        fn ext_load(&self, url: &NSURL, _c: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            if let (Some(w), Some(s)) = (self.window(), url.absoluteString()) {
                w.load_in_tab(self, &s.to_string());
            }
            done.call((ptr::null_mut(),));
        }

        #[unsafe(method(reloadFromOrigin:forWebExtensionContext:completionHandler:))]
        fn ext_reload(&self, origin: bool, _c: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(wv) = self.webview() {
                unsafe { if origin { wv.reloadFromOrigin(); } else { wv.reload(); } }
            }
            done.call((ptr::null_mut(),));
        }

        #[unsafe(method(goBackForWebExtensionContext:completionHandler:))]
        fn ext_back(&self, _c: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(wv) = self.webview() { unsafe { wv.goBack() }; }
            done.call((ptr::null_mut(),));
        }

        #[unsafe(method(goForwardForWebExtensionContext:completionHandler:))]
        fn ext_forward(&self, _c: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(wv) = self.webview() { unsafe { wv.goForward() }; }
            done.call((ptr::null_mut(),));
        }
    }
);

thread_local! {
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
}

impl HushTab {
    pub fn new(mtm: MainThreadMarker, window: &HushWindow, url: &str, title: &str) -> Retained<Self> {
        let id = NEXT_ID.with(|n| {
            let v = n.get();
            n.set(v + 1);
            v
        });
        let this = Self::alloc(mtm).set_ivars(TabIvars {
            id,
            webview: RefCell::new(None),
            url: RefCell::new(url.to_string()),
            title: RefCell::new(title.to_string()),
            favicon: RefCell::new(crate::favicon::cached(&crate::urlutil::host_of(url))),
            loading: Cell::new(false),
            progress: Cell::new(0.0),
            last_active: Cell::new(now_secs()),
            saved_state: RefCell::new(None),
            window: RefCell::new(Weak::from(window)),
            upgraded: RefCell::new(None),
            http_warning: RefCell::new(None),
            showing_warning: Cell::new(false),
            weak_referrer: RefCell::new(None),
            needs_reload: Cell::new(false),
            simulated: RefCell::new(None),
            on_simulated: Cell::new(false),
        });
        unsafe { msg_send![super(this), init] }
    }

    pub fn webview(&self) -> Option<Retained<WKWebView>> {
        self.ivars().webview.borrow().clone()
    }

    pub fn window(&self) -> Option<Retained<HushWindow>> {
        self.ivars().window.borrow().load()
    }

    pub fn url(&self) -> String {
        self.ivars().url.borrow().clone()
    }

    pub fn title(&self) -> String {
        self.ivars().title.borrow().clone()
    }

    pub fn is_newtab(&self) -> bool {
        let u = self.ivars().url.borrow();
        u.is_empty() || u.starts_with(crate::urlutil::NEWTAB)
    }

    pub fn display_title(&self) -> String {
        let t = self.ivars().title.borrow();
        if !t.is_empty() {
            return t.clone();
        }
        if self.is_newtab() {
            return "New Tab".into();
        }
        let u = self.ivars().url.borrow();
        let h = crate::urlutil::host_of(&u);
        if h.is_empty() { u.clone() } else { h }
    }
}

pub fn now_secs() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}
