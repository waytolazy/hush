//! A browser window: layout, tabs, navigation, toolbar state.

use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::c_void;
use std::ptr;
use std::sync::Once;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAppearance, NSAppearanceCustomization, NSAppearanceNameDarkAqua, NSAutoresizingMaskOptions,
    NSBackingStoreType, NSButton, NSColor, NSControl, NSControlTextEditingDelegate, NSEvent,
    NSEventModifierFlags, NSImageView, NSMenu, NSMenuItem, NSModalResponseOK, NSOpenPanel, NSResponder,
    NSTextField, NSTextFieldDelegate, NSTextView, NSView, NSWindow, NSWindowDelegate,
    NSWindowOrderingMode, NSWindowStyleMask, NSWindowTitleVisibility, NSWorkspace,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSArray, NSError, NSKeyValueObservingOptions, NSNotification,
    NSObjectNSKeyValueObserverRegistration, NSPoint, NSRect, NSSize, NSString, NSTimer, NSURLRequest, NSURLRequestCachePolicy, NSURL,
};
use objc2_web_kit::{
    WKContentWorld, WKDownload, WKFindConfiguration, WKFindResult, WKFrameInfo, WKMediaCaptureType, WKNavigation,
    WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate, WKNavigationResponse,
    WKNavigationResponsePolicy, WKNavigationType, WKOpenPanelParameters, WKPermissionDecision,
    WKSecurityOrigin, WKUIDelegate, WKWebExtensionContext, WKWebExtensionTab, WKWebExtensionWindow,
    WKWebExtensionWindowState, WKWebExtensionWindowType, WKWebView, WKWebViewConfiguration,
    WKWindowFeatures,
};

use crate::bookmarkbar::BookmarkBar;
use crate::store::{self, Bookmark};
use crate::tab::{now_secs, HushTab};
use crate::tabstrip::{TabDraw, TabStrip};
use crate::ui::{self, c, rect, rgb, FlippedView};
use crate::urlbar::{Row, SuggestView, UrlField, ROW_H};
use crate::urlutil;

const KVO_KEYS: [&str; 6] = ["title", "URL", "loading", "estimatedProgress", "canGoBack", "canGoForward"];
const TOP_H: f64 = 30.0;
const BAR_H: f64 = 30.0;
const INSET: f64 = 3.0;
/// Pause in typing before the address bar queries history for suggestions.
const SUGGEST_DEBOUNCE: f64 = 0.07;

#[derive(Default)]
pub struct WinIvars {
    pub private: Cell<bool>,
    pub window: OnceCell<Retained<NSWindow>>,
    pub tabs: RefCell<Vec<Retained<HushTab>>>,
    pub active: Cell<usize>,
    config: OnceCell<Retained<WKWebViewConfiguration>>,
    root: OnceCell<Retained<FlippedView>>,
    strip: OnceCell<Retained<TabStrip>>,
    url_box: OnceCell<Retained<FlippedView>>,
    url_icon: OnceCell<Retained<NSImageView>>,
    url_field: OnceCell<Retained<UrlField>>,
    shield: OnceCell<Retained<NSButton>>,
    back: OnceCell<Retained<NSButton>>,
    fwd: OnceCell<Retained<NSButton>>,
    reload: OnceCell<Retained<NSButton>>,
    star: OnceCell<Retained<NSButton>>,
    menu_btn: OnceCell<Retained<NSButton>>,
    dl_btn: OnceCell<Retained<NSButton>>,
    pub ext_buttons: RefCell<Vec<(Retained<NSButton>, String)>>,
    bar: OnceCell<Retained<BookmarkBar>>,
    content: OnceCell<Retained<FlippedView>>,
    progress: OnceCell<Retained<NSView>>,
    suggest: OnceCell<Retained<SuggestView>>,
    find_box: OnceCell<Retained<FlippedView>>,
    find_field: OnceCell<Retained<NSTextField>>,
    closed: RefCell<Vec<(String, Option<Retained<AnyObject>>)>>,
    url_editing: Cell<bool>,
    typed: RefCell<String>,
    suggest_timer: RefCell<Option<Retained<NSTimer>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HushWindow"]
    #[ivars = WinIvars]
    pub struct HushWindow;

    unsafe impl NSObjectProtocol for HushWindow {}

    unsafe impl NSWindowDelegate for HushWindow {
        #[unsafe(method(windowDidResize:))]
        fn did_resize(&self, _n: &NSNotification) { self.relayout(); }

        #[unsafe(method(windowDidEnterFullScreen:))]
        fn did_enter_fs(&self, _n: &NSNotification) { self.relayout(); }

        #[unsafe(method(windowDidExitFullScreen:))]
        fn did_exit_fs(&self, _n: &NSNotification) { self.relayout(); }

        #[unsafe(method(windowDidBecomeKey:))]
        fn did_become_key(&self, _n: &NSNotification) {
            crate::app::window_focused(self);
            crate::ext::window_focused(self);
        }

        #[unsafe(method(windowWillClose:))]
        fn will_close(&self, _n: &NSNotification) { self.teardown(); }
    }

    unsafe impl NSControlTextEditingDelegate for HushWindow {
        #[unsafe(method(control:textView:doCommandBySelector:))]
        fn do_command(&self, control: &NSControl, _tv: &NSTextView, cmd: Sel) -> bool {
            self.text_command(control, cmd)
        }

        #[unsafe(method(controlTextDidChange:))]
        fn text_did_change(&self, n: &NSNotification) {
            let is_find = n.object().map(|o| self.is_find_field(&o)).unwrap_or(false);
            if is_find { self.find(false); } else { self.url_text_changed(); }
        }

        #[unsafe(method(controlTextDidEndEditing:))]
        fn text_did_end(&self, n: &NSNotification) {
            let is_find = n.object().map(|o| self.is_find_field(&o)).unwrap_or(false);
            if !is_find { self.url_focus_changed(false); }
        }
    }

    unsafe impl NSTextFieldDelegate for HushWindow {}

    unsafe impl WKNavigationDelegate for HushWindow {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_action(&self, wv: &WKWebView, action: &WKNavigationAction, decide: &block2::DynBlock<dyn Fn(WKNavigationActionPolicy)>) {
            let p = self.policy_for_action(wv, action);
            decide.call((p,));
        }

        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        fn decide_response(&self, wv: &WKWebView, resp: &WKNavigationResponse, decide: &block2::DynBlock<dyn Fn(WKNavigationResponsePolicy)>) {
            self.note_referrer_header(wv, resp);
            decide.call((policy_for_response(resp),));
        }

        #[unsafe(method(webView:navigationAction:didBecomeDownload:))]
        fn action_download(&self, _wv: &WKWebView, _a: &WKNavigationAction, d: &WKDownload) { crate::app::track_download(d); }

        #[unsafe(method(webView:navigationResponse:didBecomeDownload:))]
        fn response_download(&self, _wv: &WKWebView, _r: &WKNavigationResponse, d: &WKDownload) { crate::app::track_download(d); }

        #[unsafe(method(webView:didCommitNavigation:))]
        fn did_commit(&self, wv: &WKWebView, n: Option<&WKNavigation>) {
            crate::bench::on_commit(wv);
            if let Some((_, tab)) = self.tab_for(wv) {
                let url = webview_url(wv);
                // The header can't be changed, but a <meta name="referrer"> overrides it (isolated world).
                let weak = tab.ivars().weak_referrer.borrow_mut().take();
                if weak.as_deref().map(urlutil::without_fragment) == Some(urlutil::without_fragment(&url)) {
                    let js = NSString::from_str(include_str!("../assets/referrer-header-floor.js"));
                    unsafe { wv.evaluateJavaScript_inFrame_inContentWorld_completionHandler(&js, None, &WKContentWorld::defaultClientWorld(self.mtm()), None) };
                }
                let host = urlutil::host_of(&url);
                *tab.ivars().favicon.borrow_mut() = crate::favicon::cached(&host);
                *tab.ivars().url.borrow_mut() = url.clone();
                // Our own error / warning page for this URL is not a visit to it.
                let sim = tab.ivars().simulated.borrow_mut().take();
                let simulated = matches!((&sim, n), (Some(s), Some(n)) if ptr::eq(&**s, n));
                tab.ivars().on_simulated.set(simulated);
                if !self.ivars().private.get() && !simulated {
                    let title = unsafe { wv.title() }.map(|t| t.to_string()).unwrap_or_default();
                    store::record_visit(&url, &title);
                }
                self.tab_changed(&tab);
            }
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, wv: &WKWebView, _n: Option<&WKNavigation>) {
            crate::bench::on_finish(wv);
            if let Some((_, tab)) = self.tab_for(wv) {
                *tab.ivars().upgraded.borrow_mut() = None;
                if !tab.ivars().on_simulated.get() { self.load_favicon(&tab, wv); }
            }
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(&self, wv: &WKWebView, _n: Option<&WKNavigation>, err: &NSError) {
            crate::bench::on_fail(wv, err);
            self.load_failed(wv, err);
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(&self, wv: &WKWebView, _n: Option<&WKNavigation>, err: &NSError) {
            crate::bench::on_fail(wv, err);
            self.load_failed(wv, err);
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn process_died(&self, wv: &WKWebView) {
            // Reload the tab if it is visible; otherwise it reloads on next activation.
            if let Some((i, tab)) = self.tab_for(wv) {
                if i == self.ivars().active.get() { unsafe { wv.reload() }; } else { tab.ivars().needs_reload.set(true); }
            }
        }
    }

    unsafe impl WKUIDelegate for HushWindow {
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_webview(&self, _wv: &WKWebView, cfg: &WKWebViewConfiguration, action: &WKNavigationAction, _f: &WKWindowFeatures) -> Option<Retained<WKWebView>> {
            let url = unsafe { action.request().URL() }.and_then(|u| u.absoluteString()).map(|s| s.to_string()).unwrap_or_default();
            let tab = self.insert_tab(&url, "", Some(self.ivars().active.get() + 1));
            let wv = self.ensure_webview(&tab, Some(cfg));
            if let Some(i) = self.index_of(&tab) { self.activate(i); }
            Some(wv)
        }

        #[unsafe(method(webViewDidClose:))]
        fn webview_did_close(&self, wv: &WKWebView) {
            if let Some((i, _)) = self.tab_for(wv) { self.close_tab(i); }
        }

        #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn js_alert(&self, wv: &WKWebView, msg: &NSString, frame: &WKFrameInfo, done: &block2::DynBlock<dyn Fn()>) {
            if crate::cdp::intercept_alert(wv, &msg.to_string(), done) { return; }
            self.alert(&frame_host(frame), &msg.to_string(), &["OK"]);
            done.call(());
        }

        #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn js_confirm(&self, wv: &WKWebView, msg: &NSString, frame: &WKFrameInfo, done: &block2::DynBlock<dyn Fn(objc2::runtime::Bool)>) {
            if crate::cdp::intercept_confirm(wv, &msg.to_string(), done) { return; }
            let ok = self.alert(&frame_host(frame), &msg.to_string(), &["OK", "Cancel"]) == 0;
            done.call((objc2::runtime::Bool::new(ok),));
        }

        #[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
        fn js_prompt(&self, wv: &WKWebView, prompt: &NSString, default: Option<&NSString>, frame: &WKFrameInfo, done: &block2::DynBlock<dyn Fn(*mut NSString)>) {
            if crate::cdp::intercept_prompt(wv, &prompt.to_string(), &default.map(|d| d.to_string()).unwrap_or_default(), done) { return; }
            let mtm = self.mtm();
            let alert = NSAlert::new(mtm);
            alert.setMessageText(&NSString::from_str(&format!("{} says", frame_host(frame))));
            alert.setInformativeText(prompt);
            alert.addButtonWithTitle(ns_string!("OK"));
            alert.addButtonWithTitle(ns_string!("Cancel"));
            let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(0.0, 0.0, 300.0, 24.0));
            if let Some(d) = default { field.setStringValue(d); }
            alert.setAccessoryView(Some(&field));
            alert.window().setInitialFirstResponder(Some(&field));
            if alert.runModal() == NSAlertFirstButtonReturn {
                let s = field.stringValue();
                done.call((Retained::as_ptr(&s) as *mut NSString,));
            } else {
                done.call((ptr::null_mut(),));
            }
        }

        #[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
        fn open_panel(&self, _wv: &WKWebView, params: &WKOpenPanelParameters, _f: &WKFrameInfo, done: &block2::DynBlock<dyn Fn(*mut NSArray<NSURL>)>) {
            let panel = NSOpenPanel::openPanel(self.mtm());
            unsafe {
                panel.setAllowsMultipleSelection(params.allowsMultipleSelection());
                panel.setCanChooseDirectories(params.allowsDirectories());
            }
            panel.setCanChooseFiles(true);
            if panel.runModal() == NSModalResponseOK {
                let urls = panel.URLs();
                done.call((Retained::as_ptr(&urls) as *mut NSArray<NSURL>,));
            } else {
                done.call((ptr::null_mut(),));
            }
        }

        #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
        fn media_permission(&self, _wv: &WKWebView, origin: &WKSecurityOrigin, _f: &WKFrameInfo, kind: WKMediaCaptureType, decide: &block2::DynBlock<dyn Fn(WKPermissionDecision)>) {
            let what = match kind {
                WKMediaCaptureType::Camera => "your camera",
                WKMediaCaptureType::Microphone => "your microphone",
                _ => "your camera and microphone",
            };
            let host = unsafe { origin.host() }.to_string();
            let allow = self.alert(&host, &format!("{host} wants to use {what}."), &["Allow", "Don't Allow"]) == 0;
            decide.call((if allow { WKPermissionDecision::Grant } else { WKPermissionDecision::Deny },));
        }
    }

    unsafe impl WKWebExtensionWindow for HushWindow {
        #[unsafe(method_id(tabsForWebExtensionContext:))]
        fn ext_tabs(&self, _c: &WKWebExtensionContext) -> Retained<NSArray<ProtocolObject<dyn WKWebExtensionTab>>> {
            let tabs: Vec<Retained<ProtocolObject<dyn WKWebExtensionTab>>> =
                self.ivars().tabs.borrow().iter().map(|t| ProtocolObject::from_retained(t.clone())).collect();
            NSArray::from_retained_slice(&tabs)
        }

        #[unsafe(method_id(activeTabForWebExtensionContext:))]
        fn ext_active_tab(&self, _c: &WKWebExtensionContext) -> Option<Retained<ProtocolObject<dyn WKWebExtensionTab>>> {
            self.active_tab().map(ProtocolObject::from_retained)
        }

        #[unsafe(method(windowTypeForWebExtensionContext:))]
        fn ext_type(&self, _c: &WKWebExtensionContext) -> WKWebExtensionWindowType { WKWebExtensionWindowType::Normal }

        #[unsafe(method(windowStateForWebExtensionContext:))]
        fn ext_state(&self, _c: &WKWebExtensionContext) -> WKWebExtensionWindowState {
            let w = self.window();
            if w.isMiniaturized() { WKWebExtensionWindowState::Minimized }
            else if w.styleMask().contains(NSWindowStyleMask::FullScreen) { WKWebExtensionWindowState::Fullscreen }
            else { WKWebExtensionWindowState::Normal }
        }

        #[unsafe(method(isPrivateForWebExtensionContext:))]
        fn ext_private(&self, _c: &WKWebExtensionContext) -> bool { self.ivars().private.get() }

        #[unsafe(method(frameForWebExtensionContext:))]
        fn ext_frame(&self, _c: &WKWebExtensionContext) -> NSRect { self.window().frame() }

        #[unsafe(method(screenFrameForWebExtensionContext:))]
        fn ext_screen_frame(&self, _c: &WKWebExtensionContext) -> NSRect {
            self.window().screen().map(|s| s.frame()).unwrap_or(NSRect::ZERO)
        }

        #[unsafe(method(focusForWebExtensionContext:completionHandler:))]
        fn ext_focus(&self, _c: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            self.window().makeKeyAndOrderFront(None);
            done.call((ptr::null_mut(),));
        }

        #[unsafe(method(closeForWebExtensionContext:completionHandler:))]
        fn ext_close(&self, _c: &WKWebExtensionContext, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
            self.window().performClose(None);
            done.call((ptr::null_mut(),));
        }
    }

    // KVO, menu actions and button actions.
    impl HushWindow {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe(&self, key: Option<&NSString>, obj: Option<&AnyObject>, _change: Option<&AnyObject>, _ctx: *mut c_void) {
            let (Some(key), Some(obj)) = (key, obj) else { return };
            let Ok(wv) = obj.downcast_ref::<WKWebView>().ok_or(()) else { return };
            let Some((i, tab)) = self.tab_for(wv) else { return };
            let key = key.to_string();
            unsafe {
                match key.as_str() {
                    "title" => {
                        let t = wv.title().map(|t| t.to_string()).unwrap_or_default();
                        if !self.ivars().private.get() && !tab.ivars().on_simulated.get() { store::update_title(&tab.url(), &t); }
                        *tab.ivars().title.borrow_mut() = t;
                    }
                    "URL" => {
                        let u = webview_url(wv);
                        if !u.is_empty() { *tab.ivars().url.borrow_mut() = u; }
                    }
                    "loading" => tab.ivars().loading.set(wv.isLoading()),
                    "estimatedProgress" => {
                        // Ticks often: skip tiny steps, and repaint only this tab (and the line, if it is the active one).
                        let p = wv.estimatedProgress();
                        if (p - tab.ivars().progress.get()).abs() < 0.05 && p != 0.0 && p != 1.0 { return; }
                        tab.ivars().progress.set(p);
                        if i == self.ivars().active.get() { self.layout_progress(); }
                        self.ivars().strip.get().unwrap().invalidate_tab(i);
                        return;
                    }
                    _ => {}
                }
            }
            self.tab_changed(&tab);
        }

        #[unsafe(method(newTab:))]
        fn a_new_tab(&self, _s: Option<&AnyObject>) { self.new_tab_action(); }

        #[unsafe(method(closeTab:))]
        fn a_close_tab(&self, _s: Option<&AnyObject>) { self.close_tab(self.ivars().active.get()); }

        #[unsafe(method(reopenClosedTab:))]
        fn a_reopen(&self, _s: Option<&AnyObject>) { self.reopen_closed(); }

        #[unsafe(method(focusLocation:))]
        fn a_focus_location(&self, _s: Option<&AnyObject>) { self.focus_url(); }

        #[unsafe(method(hushReload:))]
        fn a_reload(&self, _s: Option<&AnyObject>) { self.reload(false); }

        #[unsafe(method(hushHardReload:))]
        fn a_hard_reload(&self, _s: Option<&AnyObject>) { self.reload(true); }

        #[unsafe(method(hushBack:))]
        fn a_back(&self, _s: Option<&AnyObject>) { if let Some(wv) = self.active_webview() { unsafe { wv.goBack() }; } }

        #[unsafe(method(hushForward:))]
        fn a_forward(&self, _s: Option<&AnyObject>) { if let Some(wv) = self.active_webview() { unsafe { wv.goForward() }; } }

        #[unsafe(method(nextTab:))]
        fn a_next_tab(&self, _s: Option<&AnyObject>) { self.cycle_tab(1); }

        #[unsafe(method(previousTab:))]
        fn a_prev_tab(&self, _s: Option<&AnyObject>) { self.cycle_tab(-1); }

        #[unsafe(method(selectTabByTag:))]
        fn a_select_tab(&self, sender: Option<&NSMenuItem>) {
            let n = self.tab_count();
            let tag = sender.map(|s| s.tag()).unwrap_or(1);
            let i = if tag >= 9 { n.saturating_sub(1) } else { (tag as usize).saturating_sub(1) };
            if i < n { self.activate(i); }
        }

        #[unsafe(method(zoomIn:))]
        fn a_zoom_in(&self, _s: Option<&AnyObject>) { self.zoom(Some(0.1)); }

        #[unsafe(method(zoomOut:))]
        fn a_zoom_out(&self, _s: Option<&AnyObject>) { self.zoom(Some(-0.1)); }

        #[unsafe(method(zoomReset:))]
        fn a_zoom_reset(&self, _s: Option<&AnyObject>) { self.zoom(None); }

        #[unsafe(method(bookmarkPage:))]
        fn a_bookmark(&self, _s: Option<&AnyObject>) { self.toggle_bookmark(); }

        #[unsafe(method(toggleBookmarksBar:))]
        fn a_toggle_bar(&self, _s: Option<&AnyObject>) {
            store::update_settings(|s| s.show_bookmarks_bar = !s.show_bookmarks_bar);
            crate::app::bookmarks_changed();
        }

        #[unsafe(method(findInPage:))]
        fn a_find(&self, _s: Option<&AnyObject>) { self.show_find(); }

        #[unsafe(method(findNextMatch:))]
        fn a_find_next(&self, _s: Option<&AnyObject>) { self.find(false); }

        #[unsafe(method(findPreviousMatch:))]
        fn a_find_prev(&self, _s: Option<&AnyObject>) { self.find(true); }

        #[unsafe(method(copyPageURL:))]
        fn a_copy_url(&self, _s: Option<&AnyObject>) {
            if let Some(t) = self.active_tab() {
                let pb = objc2_app_kit::NSPasteboard::generalPasteboard();
                pb.clearContents();
                unsafe { pb.setString_forType(&NSString::from_str(&t.url()), objc2_app_kit::NSPasteboardTypeString) };
            }
        }

        #[unsafe(method(toggleShield:))]
        fn a_shield(&self, _s: Option<&AnyObject>) {
            let Some(t) = self.active_tab() else { return };
            let host = urlutil::host_of(&t.url());
            if host.is_empty() { return; }
            crate::privacy::toggle_allow(&host);
            self.sync_toolbar();
        }

        #[unsafe(method(backClicked:))]
        fn b_back(&self, _s: Option<&AnyObject>) { if let Some(wv) = self.active_webview() { unsafe { wv.goBack() }; } }

        #[unsafe(method(forwardClicked:))]
        fn b_forward(&self, _s: Option<&AnyObject>) { if let Some(wv) = self.active_webview() { unsafe { wv.goForward() }; } }

        #[unsafe(method(reloadClicked:))]
        fn b_reload(&self, _s: Option<&AnyObject>) {
            let loading = self.active_tab().map(|t| t.ivars().loading.get()).unwrap_or(false);
            if loading {
                if let Some(wv) = self.active_webview() { unsafe { wv.stopLoading() }; }
            } else {
                let shift = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Shift);
                self.reload(shift);
            }
        }

        #[unsafe(method(starClicked:))]
        fn b_star(&self, _s: Option<&AnyObject>) { self.toggle_bookmark(); }

        #[unsafe(method(menuClicked:))]
        fn b_menu(&self, sender: &NSButton) {
            let menu = crate::app::overflow_menu(self.mtm(), self.ivars().private.get());
            let f = sender.frame();
            menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(0.0, f.size.height + 4.0), Some(sender));
        }

        #[unsafe(method(dlClicked:))]
        fn b_downloads(&self, sender: &NSButton) {
            let menu = crate::app::downloads_menu(self.mtm());
            let f = sender.frame();
            menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(0.0, f.size.height + 4.0), Some(sender));
        }

        #[unsafe(method(extClicked:))]
        fn b_ext(&self, sender: &NSButton) {
            let id = self.ivars().ext_buttons.borrow().iter().find(|(b, _)| ptr::eq(&**b, sender)).map(|(_, id)| id.clone());
            if let (Some(id), Some(tab)) = (id, self.active_tab()) { crate::ext::perform_action(&id, &tab); }
        }

        #[unsafe(method(findClose:))]
        fn b_find_close(&self, _s: Option<&AnyObject>) { self.hide_find(); }
    }
);

fn webview_url(wv: &WKWebView) -> String {
    unsafe { wv.URL() }.and_then(|u| u.absoluteString()).map(|s| s.to_string()).unwrap_or_default()
}

fn frame_host(f: &WKFrameInfo) -> String {
    let h = unsafe { f.securityOrigin().host() }.to_string();
    if h.is_empty() { "This page".into() } else { h }
}

fn policy_for_response(resp: &WKNavigationResponse) -> WKNavigationResponsePolicy {
    unsafe {
        if !resp.canShowMIMEType() {
            return WKNavigationResponsePolicy::Download;
        }
        if resp.isForMainFrame() {
            let r = resp.response();
            if let Ok(http) = r.downcast::<objc2_foundation::NSHTTPURLResponse>() {
                if let Some(cd) = http.valueForHTTPHeaderField(ns_string!("Content-Disposition")) {
                    if cd.to_string().to_ascii_lowercase().starts_with("attachment") {
                        return WKNavigationResponsePolicy::Download;
                    }
                }
            }
        }
    }
    WKNavigationResponsePolicy::Allow
}

fn button(mtm: MainThreadMarker, symbol: &str, size: f64, target: &HushWindow, action: Sel, tip: &str) -> Retained<NSButton> {
    let b = NSButton::new(mtm);
    b.setBordered(false);
    b.setTitle(ns_string!(""));
    if let Some(img) = ui::symbol(symbol, size, c::ICON) { b.setImage(Some(&img)); }
    unsafe {
        b.setTarget(Some(target));
        b.setAction(Some(action));
    }
    b.setToolTip(Some(&NSString::from_str(tip)));
    b.setRefusesFirstResponder(true);
    b
}

fn set_icon(b: &NSButton, symbol: &str, size: f64, color: u32) {
    if let Some(img) = ui::symbol(symbol, size, color) { b.setImage(Some(&img)); }
}

impl HushWindow {
    pub fn new(mtm: MainThreadMarker, private: bool) -> Retained<Self> {
        watch_memory_pressure();
        let this = Self::alloc(mtm).set_ivars(WinIvars::default());
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.ivars().private.set(private);
        let _ = this.ivars().config.set(crate::app::web_config(private));
        this.build(mtm);
        this
    }

    fn build(&self, mtm: MainThreadMarker) {
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable
            | NSWindowStyleMask::FullSizeContentView;
        let frame = crate::app::next_window_frame(mtm);
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), frame, style, NSBackingStoreType::Buffered, false)
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitlebarAppearsTransparent(true);
        window.setTitleVisibility(NSWindowTitleVisibility::Hidden);
        window.setBackgroundColor(Some(&NSColor::blackColor()));
        window.setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }).as_deref());
        window.setMinSize(NSSize::new(640.0, 400.0));
        window.setTitle(if self.ivars().private.get() { ns_string!("Hush (Private)") } else { ns_string!("Hush") });
        window.setDelegate(Some(ProtocolObject::from_ref(self)));
        window.setTabbingMode(objc2_app_kit::NSWindowTabbingMode::Disallowed);

        let root = FlippedView::new(mtm, NSRect::new(NSPoint::ZERO, frame.size));
        ui::set_layer_bg(&root, c::BG, 0.0, None);
        window.setContentView(Some(&root));

        let back = button(mtm, "arrow.left", 13.0, self, sel!(backClicked:), "Back");
        let fwd = button(mtm, "arrow.right", 13.0, self, sel!(forwardClicked:), "Forward");
        let reload = button(mtm, "arrow.clockwise", 13.0, self, sel!(reloadClicked:), "Reload");
        for b in [&back, &fwd, &reload] { root.addSubview(b); }

        let url_box = FlippedView::new(mtm, NSRect::ZERO);
        root.addSubview(&url_box);
        let icon = NSImageView::new(mtm);
        if let Some(img) = ui::symbol("magnifyingglass", 11.5, c::TEXT_DIM) { icon.setImage(Some(&img)); }
        url_box.addSubview(&icon);
        let field = UrlField::new(mtm, self);
        unsafe { field.setDelegate(Some(ProtocolObject::from_ref(self))) };
        url_box.addSubview(&field);
        let shield = button(mtm, "shield.lefthalf.filled", 11.5, self, sel!(toggleShield:), "Tracker blocking for this site");
        url_box.addSubview(&shield);

        let strip = TabStrip::new(mtm, self);
        root.addSubview(&strip);

        let star = button(mtm, "star", 13.0, self, sel!(starClicked:), "Bookmark this page (⌘D)");
        let menu_btn = button(mtm, "ellipsis", 13.0, self, sel!(menuClicked:), "Menu");
        menu_btn.setWantsLayer(true);
        ui::set_layer_bg(&menu_btn, c::BG, 7.0, Some((0x2c2c2c, 1.0)));
        let dl = button(mtm, "arrow.down.circle", 13.0, self, sel!(dlClicked:), "Downloads");
        dl.setHidden(true);
        for b in [&star, &menu_btn, &dl] { root.addSubview(b); }

        let bar = BookmarkBar::new(mtm, self);
        root.addSubview(&bar);

        let content = FlippedView::new(mtm, NSRect::ZERO);
        ui::set_layer_bg(&content, c::BG, 9.0, Some((0x1e1e1e, 1.0)));
        if let Some(l) = content.layer() { l.setMasksToBounds(true); }
        root.addSubview(&content);

        let progress = NSView::new(mtm);
        ui::set_layer_bg(&progress, c::ACCENT, 0.0, None);
        progress.setHidden(true);
        content.addSubview(&progress);

        let suggest = SuggestView::new(mtm, self);
        root.addSubview(&suggest);

        let iv = self.ivars();
        let _ = iv.window.set(window);
        let _ = iv.root.set(root);
        let _ = iv.back.set(back);
        let _ = iv.fwd.set(fwd);
        let _ = iv.reload.set(reload);
        let _ = iv.url_box.set(url_box);
        let _ = iv.url_icon.set(icon);
        let _ = iv.url_field.set(field);
        let _ = iv.shield.set(shield);
        let _ = iv.strip.set(strip);
        let _ = iv.star.set(star);
        let _ = iv.menu_btn.set(menu_btn);
        let _ = iv.dl_btn.set(dl);
        let _ = iv.bar.set(bar);
        let _ = iv.content.set(content);
        let _ = iv.progress.set(progress);
        let _ = iv.suggest.set(suggest);
        self.url_focus_changed(false);
        crate::ext::refresh_buttons(self);
        self.relayout();
    }

    pub fn window(&self) -> &NSWindow {
        self.ivars().window.get().unwrap()
    }

    pub fn show(&self) {
        self.window().makeKeyAndOrderFront(None);
    }

    fn config(&self) -> &WKWebViewConfiguration {
        self.ivars().config.get().unwrap()
    }

    pub fn is_private(&self) -> bool {
        self.ivars().private.get()
    }

    // ---------- layout ----------

    pub fn relayout(&self) {
        let iv = self.ivars();
        let Some(root) = iv.root.get() else { return };
        let b = root.bounds();
        let (w, h) = (b.size.width, b.size.height);
        let fullscreen = self.window().styleMask().contains(NSWindowStyleMask::FullScreen);
        let left = if fullscreen { 8.0 } else { 78.0 };
        let y = (TOP_H - 26.0) / 2.0;
        iv.back.get().unwrap().setFrame(rect(left, y, 28.0, 26.0));
        iv.fwd.get().unwrap().setFrame(rect(left + 31.0, y, 28.0, 26.0));
        iv.reload.get().unwrap().setFrame(rect(left + 63.0, y, 28.0, 26.0));

        let url_x = left + 98.0;
        let url_w = (w * 0.24).clamp(220.0, 350.0);
        let url_h = 27.0;
        let url_box = iv.url_box.get().unwrap();
        url_box.setFrame(rect(url_x, (TOP_H - url_h) / 2.0 + 0.5, url_w, url_h));
        iv.url_icon.get().unwrap().setFrame(rect(8.0, (url_h - 16.0) / 2.0, 16.0, 16.0));
        let field = iv.url_field.get().unwrap();
        let fh = 17.0;
        field.setFrame(rect(28.0, (url_h - fh) / 2.0, url_w - 28.0 - 28.0, fh));
        iv.shield.get().unwrap().setFrame(rect(url_w - 26.0, (url_h - 20.0) / 2.0, 22.0, 20.0));

        // right side, from the edge inwards
        let mut x = w - 8.0;
        x -= 30.0;
        iv.menu_btn.get().unwrap().setFrame(rect(x, y, 30.0, 26.0));
        x -= 32.0;
        iv.star.get().unwrap().setFrame(rect(x, y, 30.0, 26.0));
        for (b, _) in iv.ext_buttons.borrow().iter().rev() {
            x -= 30.0;
            b.setFrame(rect(x, y, 28.0, 26.0));
        }
        let dl = iv.dl_btn.get().unwrap();
        if !dl.isHidden() {
            x -= 30.0;
            dl.setFrame(rect(x, y, 28.0, 26.0));
        }
        let strip_x = url_x + url_w + 8.0;
        iv.strip.get().unwrap().setFrame(rect(strip_x, 0.0, (x - 6.0 - strip_x).max(60.0), TOP_H));
        iv.strip.get().unwrap().setNeedsDisplay(true);

        let show_bar = store::settings().show_bookmarks_bar && !self.is_private();
        let bar = iv.bar.get().unwrap();
        bar.setHidden(!show_bar);
        let content_y = if show_bar {
            bar.setFrame(rect(4.0, TOP_H, w - 8.0, BAR_H));
            bar.rebuild();
            TOP_H + BAR_H + 2.0
        } else {
            TOP_H + 3.0
        };
        let content = iv.content.get().unwrap();
        content.setFrame(rect(INSET, content_y, w - INSET * 2.0, h - content_y - INSET));
        let cb = content.bounds();
        if let Some(wv) = self.active_webview() { wv.setFrame(cb); }
        self.layout_progress();
        if let Some(fb) = iv.find_box.get() {
            fb.setFrame(rect(cb.size.width - 330.0, 10.0, 320.0, 34.0));
        }
        self.layout_suggest();
    }

    fn layout_progress(&self) {
        let iv = self.ivars();
        let (Some(p), Some(content)) = (iv.progress.get(), iv.content.get()) else { return };
        let tab = self.active_tab();
        let loading = tab.as_ref().map(|t| t.ivars().loading.get()).unwrap_or(false);
        let prog = tab.as_ref().map(|t| t.ivars().progress.get()).unwrap_or(0.0);
        p.setHidden(!loading || prog >= 1.0);
        p.setFrame(rect(0.0, 0.0, content.bounds().size.width * prog.max(0.08), 2.0));
    }

    // ---------- tabs ----------

    pub fn tab_count(&self) -> usize {
        self.ivars().tabs.borrow().len()
    }

    pub fn active_index(&self) -> usize {
        self.ivars().active.get()
    }

    pub fn active_tab(&self) -> Option<Retained<HushTab>> {
        self.ivars().tabs.borrow().get(self.ivars().active.get()).cloned()
    }

    pub fn active_webview(&self) -> Option<Retained<WKWebView>> {
        self.active_tab().and_then(|t| t.webview())
    }

    pub fn tabs(&self) -> Vec<Retained<HushTab>> {
        self.ivars().tabs.borrow().clone()
    }

    pub fn index_of(&self, tab: &HushTab) -> Option<usize> {
        self.ivars().tabs.borrow().iter().position(|t| ptr::eq(&**t, tab))
    }

    /// Remember a main-frame response whose `Referrer-Policy` header would leak the full URL
    /// cross-site (`did_commit` then adds the floor); any other main-frame response clears it.
    fn note_referrer_header(&self, wv: &WKWebView, resp: &WKNavigationResponse) {
        if !unsafe { resp.isForMainFrame() } { return; }
        let Some((_, tab)) = self.tab_for(wv) else { return };
        let r = unsafe { resp.response() };
        let weak = r.downcast_ref::<objc2_foundation::NSHTTPURLResponse>()
            .and_then(|h| h.valueForHTTPHeaderField(ns_string!("Referrer-Policy")))
            .is_some_and(|v| urlutil::weak_referrer_header(&v.to_string()));
        let url = r.URL().and_then(|u| u.absoluteString()).map(|s| s.to_string());
        *tab.ivars().weak_referrer.borrow_mut() = if weak { url } else { None };
    }

    fn tab_for(&self, wv: &WKWebView) -> Option<(usize, Retained<HushTab>)> {
        let tabs = self.ivars().tabs.borrow();
        tabs.iter().enumerate().find_map(|(i, t)| {
            let same = t.ivars().webview.borrow().as_ref().map(|w| ptr::eq(&**w, wv)).unwrap_or(false);
            same.then(|| (i, t.clone()))
        })
    }

    pub fn tab_snapshot(&self) -> Vec<TabDraw> {
        self.ivars()
            .tabs
            .borrow()
            .iter()
            .map(|t| TabDraw {
                title: t.display_title(),
                favicon: if t.is_newtab() { None } else { t.ivars().favicon.borrow().clone() },
                newtab: t.is_newtab(),
                loading: t.ivars().loading.get(),
                progress: t.ivars().progress.get(),
            })
            .collect()
    }

    pub fn insert_tab(&self, url: &str, title: &str, at: Option<usize>) -> Retained<HushTab> {
        let tab = HushTab::new(self.mtm(), self, url, title);
        let mut shifted = false;
        {
            let mut tabs = self.ivars().tabs.borrow_mut();
            let i = at.unwrap_or(tabs.len()).min(tabs.len());
            tabs.insert(i, tab.clone());
            let a = self.ivars().active.get();
            if tabs.len() > 1 && i <= a { self.ivars().active.set(a + 1); shifted = true; }
        }
        crate::ext::tab_opened(&tab);
        let strip = self.ivars().strip.get().unwrap();
        // A tab opened before the active one pushes it right, maybe out of view.
        if shifted { strip.reveal_active(); } else { strip.setNeedsDisplay(true); }
        tab
    }

    /// Restore a tab without loading it (it loads when first selected).
    pub fn add_lazy_tab(&self, url: &str, title: &str) {
        self.insert_tab(url, title, None);
    }

    pub fn new_tab_action(&self) {
        self.open_in_new_tab(urlutil::NEWTAB, true);
    }

    pub fn open_in_new_tab(&self, url: &str, activate: bool) {
        let at = if url == urlutil::NEWTAB { None } else { Some(self.ivars().active.get() + 1) };
        let tab = self.insert_tab(url, "", at);
        if activate {
            if let Some(i) = self.index_of(&tab) { self.activate(i); }
        } else {
            self.ensure_webview(&tab, None);
            self.load_in_tab(&tab, url);
        }
    }

    pub fn activate(&self, i: usize) {
        let Some(tab) = self.ivars().tabs.borrow().get(i).cloned() else { return };
        let prev = self.active_tab();
        if let Some(p) = &prev {
            if !ptr::eq(&**p, &*tab) {
                if let Some(wv) = p.webview() { wv.removeFromSuperview(); }
                // The idle clock of the tab being left starts now, not when it was last selected.
                p.ivars().last_active.set(now_secs());
            }
        }
        self.ivars().active.set(i);
        let fresh = tab.webview().is_none() && tab.ivars().saved_state.borrow().is_none();
        if fresh {
            let u = tab.url();
            self.load_in_tab(&tab, if u.is_empty() { urlutil::NEWTAB } else { &u });
        }
        let wv = self.ensure_webview(&tab, None);
        // Its web process died in the background: bring the page back now.
        if tab.ivars().needs_reload.replace(false) && unsafe { wv.reload() }.is_none() {
            let u = tab.url();
            if !u.is_empty() { self.load_in_tab(&tab, &u); }
        }
        let content = self.ivars().content.get().unwrap();
        wv.setFrame(content.bounds());
        if unsafe { wv.superview() }.is_none() {
            content.addSubview_positioned_relativeTo(&wv, NSWindowOrderingMode::Below, self.ivars().progress.get().map(|p| &**p));
        }
        tab.ivars().last_active.set(now_secs());
        self.hide_find();
        self.sync_toolbar();
        self.ivars().strip.get().unwrap().reveal_active();
        if tab.is_newtab() {
            self.focus_url();
        } else {
            self.window().makeFirstResponder(Some(&wv));
        }
        crate::ext::tab_activated(&tab, prev.as_deref());
        crate::ext::refresh_buttons(self);
    }

    pub fn ensure_webview(&self, tab: &HushTab, cfg: Option<&WKWebViewConfiguration>) -> Retained<WKWebView> {
        if let Some(wv) = tab.webview() {
            return wv;
        }
        let mtm = self.mtm();
        let frame = self.ivars().content.get().map(|c| c.bounds()).unwrap_or(NSRect::ZERO);
        let config = cfg.unwrap_or_else(|| self.config());
        let wv = crate::tab::HushWebView::create(mtm, frame, config, tab);
        unsafe {
            wv.setNavigationDelegate(Some(ProtocolObject::from_ref(self)));
            wv.setUIDelegate(Some(ProtocolObject::from_ref(self)));
            wv.setAllowsBackForwardNavigationGestures(true);
            wv.setAllowsMagnification(true);
            wv.setUnderPageBackgroundColor(Some(&NSColor::blackColor()));
            for k in KVO_KEYS {
                wv.addObserver_forKeyPath_options_context(self, &NSString::from_str(k), NSKeyValueObservingOptions::New, ptr::null_mut());
            }
        }
        wv.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        *tab.ivars().webview.borrow_mut() = Some(wv.clone());
        if let Some(state) = tab.ivars().saved_state.borrow_mut().take() {
            unsafe { wv.setInteractionState(Some(&state)) };
        }
        crate::ext::tab_changed(tab);
        wv
    }

    fn drop_webview(&self, tab: &HushTab) -> Option<Retained<AnyObject>> {
        let wv = tab.ivars().webview.borrow_mut().take()?;
        let state = unsafe { wv.interactionState() };
        unsafe {
            for k in KVO_KEYS {
                wv.removeObserver_forKeyPath(self, &NSString::from_str(k));
            }
            wv.stopLoading();
            wv.setNavigationDelegate(None);
            wv.setUIDelegate(None);
        }
        wv.removeFromSuperview();
        tab.ivars().loading.set(false);
        tab.ivars().needs_reload.set(false);
        *tab.ivars().simulated.borrow_mut() = None;
        tab.ivars().on_simulated.set(false);
        state
    }

    /// Free a background tab's web process; it comes back on selection.
    pub fn discard(&self, tab: &HushTab) {
        if self.active_tab().map(|t| ptr::eq(&*t, tab)).unwrap_or(true) || tab.webview().is_none() {
            return;
        }
        let state = self.drop_webview(tab);
        *tab.ivars().saved_state.borrow_mut() = state;
    }

    pub fn close_tab(&self, i: usize) {
        let tab = {
            let mut tabs = self.ivars().tabs.borrow_mut();
            if i >= tabs.len() {
                return;
            }
            tabs.remove(i)
        };
        let state = self.drop_webview(&tab).or_else(|| tab.ivars().saved_state.borrow_mut().take());
        if !self.is_private() && !tab.is_newtab() {
            let mut closed = self.ivars().closed.borrow_mut();
            closed.push((tab.url(), state));
            if closed.len() > 25 { closed.remove(0); }
        }
        crate::ext::tab_closed(&tab, self);
        let n = self.tab_count();
        if n == 0 {
            self.window().performClose(None);
            return;
        }
        let a = self.ivars().active.get();
        if i < a {
            // The active tab moved one slot left: it may have slid out of view.
            self.ivars().active.set(a - 1);
            self.ivars().strip.get().unwrap().reveal_active();
        } else if i == a {
            self.ivars().active.set(usize::MAX);
            self.activate(i.min(n - 1));
        } else {
            self.ivars().strip.get().unwrap().setNeedsDisplay(true);
        }
    }

    fn reopen_closed(&self) {
        let Some((url, state)) = self.ivars().closed.borrow_mut().pop() else { return };
        let tab = self.insert_tab(&url, "", Some(self.ivars().active.get() + 1));
        *tab.ivars().saved_state.borrow_mut() = state;
        if let Some(i) = self.index_of(&tab) { self.activate(i); }
    }

    pub fn move_tab(&self, from: usize, to: usize) {
        {
            let mut tabs = self.ivars().tabs.borrow_mut();
            if from >= tabs.len() || to >= tabs.len() {
                return;
            }
            let t = tabs.remove(from);
            tabs.insert(to, t);
        }
        let a = self.ivars().active.get();
        let na = if a == from { to } else if from < a && to >= a { a - 1 } else if from > a && to <= a { a + 1 } else { a };
        self.ivars().active.set(na);
        if let Some(t) = self.ivars().tabs.borrow().get(to).cloned() { crate::ext::tab_changed(&t); }
    }

    fn cycle_tab(&self, d: isize) {
        let n = self.tab_count() as isize;
        if n > 1 {
            self.activate(((self.ivars().active.get() as isize + d).rem_euclid(n)) as usize);
        }
    }

    pub fn tab_context_action(&self, i: usize, op: isize) {
        let Some(tab) = self.ivars().tabs.borrow().get(i).cloned() else { return };
        match op {
            1 => {
                let t = self.insert_tab(urlutil::NEWTAB, "", Some(i + 1));
                if let Some(j) = self.index_of(&t) { self.activate(j); }
            }
            2 => if let Some(wv) = tab.webview() { unsafe { wv.reload() }; },
            3 => {
                let t = self.insert_tab(&tab.url(), &tab.title(), Some(i + 1));
                *t.ivars().saved_state.borrow_mut() = tab.webview().and_then(|w| unsafe { w.interactionState() });
                if let Some(j) = self.index_of(&t) { self.activate(j); }
            }
            4 => self.close_tab(i),
            5 => {
                let keep = tab;
                let others: Vec<_> = self.tabs().into_iter().filter(|t| !ptr::eq(&**t, &*keep)).collect();
                for t in others {
                    if let Some(j) = self.index_of(&t) { self.close_tab(j); }
                }
            }
            _ => {}
        }
    }

    // ---------- loading ----------

    pub fn load_in_tab(&self, tab: &HushTab, url: &str) {
        *tab.ivars().url.borrow_mut() = url.to_string();
        tab.ivars().needs_reload.set(false);
        // Extension pages need their extension's own configuration.
        let ext_cfg = crate::ext::config_for_url(url);
        if ext_cfg.is_some() {
            let was_active = self.active_tab().map(|t| ptr::eq(&*t, tab)).unwrap_or(false);
            self.drop_webview(tab);
            *tab.ivars().saved_state.borrow_mut() = None;
            let wv = self.ensure_webview(tab, ext_cfg.as_deref());
            if was_active {
                let content = self.ivars().content.get().unwrap();
                wv.setFrame(content.bounds());
                content.addSubview_positioned_relativeTo(&wv, NSWindowOrderingMode::Below, self.ivars().progress.get().map(|p| &**p));
            }
        }
        let wv = self.ensure_webview(tab, None);
        if let Some(u) = NSURL::URLWithString(&NSString::from_str(url)) {
            let req = NSURLRequest::requestWithURL(&u);
            unsafe { wv.loadRequest(&req) };
        }
        self.tab_changed(tab);
    }

    pub fn load_in_active(&self, url: &str) {
        match self.active_tab() {
            Some(t) => {
                self.load_in_tab(&t, url);
                if let Some(wv) = t.webview() { self.window().makeFirstResponder(Some(&wv)); }
            }
            None => self.open_in_new_tab(url, true),
        }
    }

    fn reload(&self, hard: bool) {
        if let Some(wv) = self.active_webview() {
            unsafe { if hard { wv.reloadFromOrigin(); } else { wv.reload(); } }
        }
    }

    fn zoom(&self, delta: Option<f64>) {
        if let Some(wv) = self.active_webview() {
            unsafe {
                let z = match delta { Some(d) => (wv.pageZoom() + d).clamp(0.3, 3.0), None => 1.0 };
                wv.setPageZoom(z);
            }
        }
    }

    fn policy_for_action(&self, wv: &WKWebView, action: &WKNavigationAction) -> WKNavigationActionPolicy {
        unsafe {
            if action.shouldPerformDownload() {
                return WKNavigationActionPolicy::Download;
            }
            let req = action.request();
            let Some(url) = req.URL().and_then(|u| u.absoluteString()).map(|s| s.to_string()) else {
                return WKNavigationActionPolicy::Allow;
            };
            if let Some(p) = self.chrome_extension_nav(wv, action, &url) {
                return p;
            }
            let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
            if !matches!(scheme.as_str(), "http" | "https" | "about" | "blob" | "data" | "hush" | "file" | "webkit-extension" | "javascript") {
                // mailto:, tel:, zoommtg:, etc. go to the system, but only for a user-clicked
                // link in the top-level page (new-window links have no target frame yet).
                let top = match action.targetFrame() {
                    Some(f) => f.isMainFrame(),
                    None => action.sourceFrame().map(|f| f.isMainFrame()).unwrap_or(false),
                };
                let clicked = action.navigationType() == WKNavigationType::LinkActivated;
                let open = match urlutil::external_handler(&scheme, top, clicked) {
                    urlutil::External::Open => true,
                    urlutil::External::Confirm => {
                        let alert = NSAlert::new(MainThreadMarker::new().expect("main thread"));
                        alert.setMessageText(&NSString::from_str(&format!("Open this “{scheme}” link in another app?")));
                        alert.setInformativeText(&NSString::from_str(&url.chars().take(200).collect::<String>()));
                        alert.addButtonWithTitle(ns_string!("Open"));
                        alert.addButtonWithTitle(ns_string!("Cancel"));
                        alert.runModal() == NSAlertFirstButtonReturn
                    }
                    urlutil::External::Block => false,
                };
                if open {
                    if let Some(u) = NSURL::URLWithString(&NSString::from_str(&url)) {
                        NSWorkspace::sharedWorkspace().openURL(&u);
                    }
                }
                return WKNavigationActionPolicy::Cancel;
            }
            let main = action.targetFrame().map(|f| f.isMainFrame()).unwrap_or(false);
            let link = action.navigationType() == WKNavigationType::LinkActivated;
            let mods = action.modifierFlags();
            if link && (mods.contains(NSEventModifierFlags::Command) || action.buttonNumber() == 4) {
                let fg = mods.contains(NSEventModifierFlags::Shift);
                self.open_in_new_tab(&url, fg);
                return WKNavigationActionPolicy::Cancel;
            }
            let is_get = req.HTTPMethod().map(|m| m.to_string() == "GET").unwrap_or(true);
            let tab = self.tab_for(wv).map(|(_, t)| t);
            if main {
                if let Some(tab) = &tab {
                    // Our own simulated HTTPS-Only warning page.
                    if tab.ivars().showing_warning.replace(false) {
                        return WKNavigationActionPolicy::Allow;
                    }
                    // "Continue to HTTP site" on the warning page: only for the URL it warned about.
                    if url.starts_with("hush://allow-http") {
                        let warned = tab.ivars().http_warning.borrow_mut().take();
                        if let Some(t) = urlutil::allowed_http(&url, warned.as_deref()) {
                            crate::privacy::remember_http(&urlutil::host_of(&t));
                            self.load_in_tab(tab, &t);
                        }
                        return WKNavigationActionPolicy::Cancel;
                    }
                }
            }
            if main && !is_get && urlutil::block_http_post(&url, store::settings().https_only, crate::privacy::should_upgrade(&url)) {
                if let Some(t) = &tab { self.show_http_warning(t, wv, &url); }
                return WKNavigationActionPolicy::Cancel;
            }
            if main && is_get {
                let mut target = urlutil::strip_tracking(&url);
                let base = target.clone().unwrap_or_else(|| url.clone());
                let host = urlutil::host_of(&base);
                let mut upgrading = false;
                if base.starts_with("http://") {
                    let last = tab.as_ref().and_then(|t| t.ivars().upgraded.borrow().clone());
                    let may = crate::privacy::should_upgrade(&base);
                    match urlutil::http_nav(&base, may, last.as_deref(), store::settings().https_only) {
                        urlutil::HttpNav::Upgrade(up) => {
                            if let Some(t) = &tab { *t.ivars().upgraded.borrow_mut() = Some(up.clone()); }
                            target = Some(up);
                            upgrading = true;
                        }
                        urlutil::HttpNav::Warn => {
                            if let Some(t) = &tab { self.show_http_warning(t, wv, &base); }
                            return WKNavigationActionPolicy::Cancel;
                        }
                        urlutil::HttpNav::RememberHttp => crate::privacy::remember_http(&host),
                        urlutil::HttpNav::Keep => {}
                    }
                }
                if let Some(t) = target {
                    if t != url {
                        if let Some(u) = NSURL::URLWithString(&NSString::from_str(&t)) {
                            // A host with nothing listening on https can hold the connection for a minute
                            // before the http fallback gets its turn.
                            let req = if upgrading {
                                NSURLRequest::requestWithURL_cachePolicy_timeoutInterval(&u, NSURLRequestCachePolicy::UseProtocolCachePolicy, 10.0)
                            } else {
                                NSURLRequest::requestWithURL(&u)
                            };
                            wv.loadRequest(&req);
                            return WKNavigationActionPolicy::Cancel;
                        }
                    }
                }
            }
        }
        WKNavigationActionPolicy::Allow
    }

    /// A navigation (or redirect) to `chrome-extension://<id>/…`, which is what sign-in providers send the browser
    /// back to. Hush's extension pages are `webkit-extension://<id>/…`, so a top-level one is loaded as that when
    /// the page may go there (see `ext::webkit_url_for`). Any other is refused: no other app can open it.
    fn chrome_extension_nav(&self, wv: &WKWebView, action: &WKNavigationAction, url: &str) -> Option<WKNavigationActionPolicy> {
        if !url.get(..17).is_some_and(|s| s.eq_ignore_ascii_case("chrome-extension:")) {
            return None;
        }
        let mapped = (|| unsafe {
            if self.is_private() || !action.targetFrame()?.isMainFrame() {
                return None;
            }
            // A navigation Hush itself started has no origin behind it (address bar, a tab an extension opened);
            // one a page started, by script, link or redirect chain, has that page's.
            let o = action.sourceFrame()?.securityOrigin();
            let initiator = match o.protocol().to_string().as_str() {
                "" => None,
                p @ ("http" | "https") => Some(format!("{p}://{}", o.host())),
                _ => return None,
            };
            crate::ext::webkit_url_for(url, initiator.as_deref())
        })();
        if let (Some(mapped), Some((_, tab))) = (mapped, self.tab_for(wv)) {
            let weak = objc2::rc::Weak::from(self);
            let block = RcBlock::new(move |_t: ptr::NonNull<NSTimer>| {
                if let Some(w) = weak.load() { w.load_in_tab(&tab, &mapped); }
            });
            // Not while the web view is waiting on this decision: loading it replaces the web view.
            unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.0, false, &block) };
        }
        Some(WKNavigationActionPolicy::Cancel)
    }

    fn load_failed(&self, wv: &WKWebView, err: &NSError) {
        let code = err.code();
        let domain = err.domain().to_string();
        // cancelled, or interrupted by a download/policy change
        if code == -999 || (domain == "WebKitErrorDomain" && (code == 102 || code == 204)) {
            return;
        }
        let Some((_, tab)) = self.tab_for(wv) else { return };
        let failing = err.userInfo().objectForKey(ns_string!("NSErrorFailingURLStringKey"))
            .and_then(|o| o.downcast::<NSString>().ok())
            .map(|s| s.to_string())
            .unwrap_or_else(|| tab.url());
        // HTTPS upgrade failed: fall back to http once for this host.
        let upgraded = tab.ivars().upgraded.borrow_mut().take();
        if let Some(http) = urlutil::failed_upgrade(upgraded.as_deref(), &failing) {
            if store::settings().https_only {
                self.show_http_warning(&tab, wv, &http);
            } else {
                crate::privacy::remember_http(&urlutil::host_of(&http));
                self.load_in_tab(&tab, &http);
            }
            return;
        }
        let msg = err.localizedDescription().to_string();
        self.load_simulated(&tab, wv, &failing, &crate::app::error_page(&failing, &msg));
    }

    /// HTTPS-Only: show a warning page for `http_url` instead of loading it insecurely.
    fn show_http_warning(&self, tab: &HushTab, wv: &WKWebView, http_url: &str) {
        *tab.ivars().http_warning.borrow_mut() = Some(http_url.to_string());
        *tab.ivars().upgraded.borrow_mut() = None;
        tab.ivars().showing_warning.set(true);
        self.load_simulated(tab, wv, http_url, &crate::app::https_warning_page(http_url));
    }

    /// Show `html` as if it were `url` (error and warning pages). `did_commit` keeps these out of history.
    fn load_simulated(&self, tab: &HushTab, wv: &WKWebView, url: &str, html: &str) {
        let Some(u) = NSURL::URLWithString(&NSString::from_str(url)) else { return };
        let nav = unsafe { wv.loadSimulatedRequest_responseHTMLString(&NSURLRequest::requestWithURL(&u), &NSString::from_str(html)) };
        *tab.ivars().simulated.borrow_mut() = Some(nav);
    }

    fn load_favicon(&self, tab: &HushTab, wv: &WKWebView) {
        let url = tab.url();
        // Private windows: no favicon fetch, no disk cache, nothing shared with normal windows.
        if self.is_private() || !url.starts_with("http") {
            return;
        }
        let host = urlutil::host_of(&url);
        // A recent icon is already on disk, or this host has none: skip the script and the request.
        if crate::favicon::fresh(&host) || crate::favicon::failed(&host) {
            return;
        }
        let page_url = url.clone();
        let id = tab.ivars().id;
        let weak = objc2::rc::Weak::from(self);
        let js = r#"(() => { const l = [...document.querySelectorAll('link[rel~="icon"],link[rel="shortcut icon"],link[rel="apple-touch-icon"]')];
            const pick = l.find(x => /32|any/.test(x.sizes?.value || '')) || l.find(x => !/apple/.test(x.rel)) || l[0];
            return pick ? pick.href : location.origin + '/favicon.ico'; })()"#;
        let block = RcBlock::new(move |res: *mut AnyObject, _err: *mut NSError| {
            let Some(href) = (unsafe { res.as_ref() }).and_then(|o| o.downcast_ref::<NSString>()).map(|s| s.to_string()) else { return };
            // Page-chosen URL: only same-site https (or inline data:), never trackers or LAN hosts.
            if !urlutil::favicon_allowed(&page_url, &href) {
                return;
            }
            let weak = weak.clone();
            crate::favicon::fetch(host.clone(), &href, move |img| {
                let Some(w) = weak.load() else { return };
                let tab = w.ivars().tabs.borrow().iter().find(|t| t.ivars().id == id).cloned();
                if let Some(t) = tab {
                    *t.ivars().favicon.borrow_mut() = Some(img);
                    w.ivars().strip.get().unwrap().setNeedsDisplay(true);
                    w.ivars().bar.get().unwrap().setNeedsDisplay(true);
                }
            });
        });
        unsafe { wv.evaluateJavaScript_completionHandler(&NSString::from_str(js), Some(&block)) };
    }

    /// Something about a tab changed (title, url, loading state).
    fn tab_changed(&self, tab: &HushTab) {
        self.ivars().strip.get().unwrap().setNeedsDisplay(true);
        if self.active_tab().map(|t| ptr::eq(&*t, tab)).unwrap_or(false) {
            self.sync_toolbar();
        }
        crate::ext::tab_changed(tab);
    }

    pub fn sync_toolbar(&self) {
        let iv = self.ivars();
        let Some(tab) = self.active_tab() else { return };
        let wv = tab.webview();
        let (back, fwd) = wv.as_ref().map(|w| unsafe { (w.canGoBack(), w.canGoForward()) }).unwrap_or((false, false));
        let b = iv.back.get().unwrap();
        b.setEnabled(back);
        set_icon(b, "arrow.left", 13.0, if back { c::ICON } else { c::ICON_OFF });
        let f = iv.fwd.get().unwrap();
        f.setEnabled(fwd);
        set_icon(f, "arrow.right", 13.0, if fwd { c::ICON } else { c::ICON_OFF });
        let loading = tab.ivars().loading.get();
        set_icon(iv.reload.get().unwrap(), if loading { "xmark" } else { "arrow.clockwise" }, 13.0, c::ICON);
        if !iv.url_editing.get() {
            iv.url_field.get().unwrap().setStringValue(&NSString::from_str(&urlutil::display_url(&tab.url())));
        }
        let url = tab.url();
        let bookmarked = store::with_bookmarks(|b| b.contains_url(&url));
        let star = iv.star.get().unwrap();
        set_icon(star, if bookmarked { "star.fill" } else { "star" }, 13.0, if bookmarked { c::ACCENT } else { c::ICON });
        star.setHidden(tab.is_newtab());
        let host = urlutil::host_of(&url);
        let shield = iv.shield.get().unwrap();
        let on = !crate::privacy::is_allowed(&host);
        shield.setHidden(host.is_empty() || iv.url_editing.get());
        set_icon(shield, if on { "shield.lefthalf.filled" } else { "shield.slash" }, 11.5, if on { 0x7a7a7a } else { 0xd08a3a });
        shield.setToolTip(Some(&NSString::from_str(if on { "Trackers blocked on this site. Click to allow." } else { "Blocking is off for this site. Click to turn on." })));
        self.window().setTitle(&NSString::from_str(&tab.display_title()));
        self.layout_progress();
    }

    pub fn show_downloads_button(&self) {
        let dl = self.ivars().dl_btn.get().unwrap();
        if dl.isHidden() {
            dl.setHidden(false);
            self.relayout();
        }
    }

    pub fn bookmarks_changed(&self) {
        self.relayout();
        self.ivars().bar.get().unwrap().rebuild();
        self.sync_toolbar();
    }

    fn toggle_bookmark(&self) {
        let Some(tab) = self.active_tab() else { return };
        let url = tab.url();
        if !url.starts_with("http") {
            return;
        }
        let mut root = store::bookmarks();
        if !root.remove_url(&url) {
            root.children.push(Bookmark { name: tab.display_title(), url: Some(url), children: vec![] });
        }
        store::set_bookmarks(root);
        crate::app::bookmarks_changed();
    }

    // ---------- address bar ----------

    fn focus_url(&self) {
        let f = self.ivars().url_field.get().unwrap();
        self.window().makeFirstResponder(Some(f));
        if let Some(ed) = f.currentEditor() { unsafe { ed.selectAll(None) }; }
    }

    pub fn url_focus_changed(&self, focused: bool) {
        let iv = self.ivars();
        iv.url_editing.set(focused);
        let accent = if self.is_private() { c::PRIVATE } else { c::ACCENT };
        if let Some(b) = iv.url_box.get() {
            if focused {
                ui::set_layer_bg(b, 0x000000, 7.0, Some((accent, 1.5)));
            } else {
                ui::set_layer_bg(b, c::FIELD, 7.0, Some((if self.is_private() { 0x3a2a55 } else { 0x1c1c1c }, 1.0)));
            }
        }
        if !focused {
            self.hide_suggest();
            self.sync_toolbar();
        } else if let Some(s) = iv.shield.get() {
            s.setHidden(true);
        }
    }

    fn url_text_changed(&self) {
        let text = self.ivars().url_field.get().unwrap().stringValue().to_string();
        *self.ivars().typed.borrow_mut() = text.clone();
        let q = text.trim();
        if q.is_empty() {
            self.hide_suggest();
            return;
        }
        // The typed text is the first row at once; the history rows (a database query) follow a pause
        // in typing, and the ones from the last query stay until then.
        let sv = self.ivars().suggest.get().unwrap();
        let mut rows = vec![typed_row(q)];
        if !sv.isHidden() { rows.extend(sv.ivars().rows.borrow().iter().skip(1).cloned()); }
        self.show_suggestions(rows, false);
        self.cancel_history_lookup();
        if !self.is_private() {
            let weak = objc2::rc::Weak::from(self);
            let block = RcBlock::new(move |_t: ptr::NonNull<NSTimer>| {
                if let Some(w) = weak.load() { w.history_suggestions(); }
            });
            *self.ivars().suggest_timer.borrow_mut() =
                Some(unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(SUGGEST_DEBOUNCE, false, &block) });
        }
    }

    /// The history rows for what is typed, once typing pauses. The first row stays.
    fn history_suggestions(&self) {
        let sv = self.ivars().suggest.get().unwrap();
        let text = self.ivars().typed.borrow().clone();
        let q = text.trim();
        if sv.isHidden() || q.is_empty() {
            return;
        }
        let mut rows = vec![typed_row(q)];
        for s in store::suggest(q, 6) {
            let title = if s.title.is_empty() { s.url.clone() } else { s.title.clone() };
            let detail = s.url.split_once("://").map(|x| x.1).unwrap_or(&s.url).trim_end_matches('/').to_string();
            rows.push(Row { icon: "favicon", title, detail, url: s.url });
        }
        // The user may have moved the selection since the last keystroke: it stays where they put it.
        self.show_suggestions(rows, true);
    }

    fn show_suggestions(&self, rows: Vec<Row>, keep_selection: bool) {
        let sv = self.ivars().suggest.get().unwrap();
        sv.set_rows(rows, keep_selection);
        sv.setHidden(false);
        self.layout_suggest();
    }

    fn cancel_history_lookup(&self) {
        if let Some(t) = self.ivars().suggest_timer.borrow_mut().take() { t.invalidate(); }
    }

    fn layout_suggest(&self) {
        let iv = self.ivars();
        let (Some(sv), Some(b)) = (iv.suggest.get(), iv.url_box.get()) else { return };
        if sv.isHidden() {
            return;
        }
        let n = sv.ivars().rows.borrow().len();
        let f = b.frame();
        let w = (f.size.width + 260.0).min(iv.root.get().unwrap().bounds().size.width - f.origin.x - 8.0);
        sv.setFrame(rect(f.origin.x, f.origin.y + f.size.height + 4.0, w, n as f64 * ROW_H + 12.0));
        sv.setNeedsDisplay(true);
    }

    fn hide_suggest(&self) {
        self.cancel_history_lookup();
        if let Some(sv) = self.ivars().suggest.get() { sv.setHidden(true); }
    }

    pub fn suggestion_chosen(&self, url: &str) {
        self.hide_suggest();
        self.load_in_active(url);
    }

    fn text_command(&self, control: &NSControl, cmd: Sel) -> bool {
        if self.is_find_field(control) {
            if cmd == sel!(insertNewline:) {
                let back = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Shift);
                self.find(back);
                return true;
            }
            if cmd == sel!(cancelOperation:) {
                self.hide_find();
                return true;
            }
            return false;
        }
        let sv = self.ivars().suggest.get().unwrap();
        if cmd == sel!(insertNewline:) {
            let typed = self.ivars().url_field.get().unwrap().stringValue().to_string();
            let url = sv.selected_url().unwrap_or_else(|| urlutil::input_to_url(&typed));
            let url = crate::ext::address_bar_url(&url, self.is_private());
            let new_tab = NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Command);
            self.hide_suggest();
            if new_tab { self.open_in_new_tab(&url, true) } else { self.load_in_active(&url) }
            return true;
        }
        if cmd == sel!(cancelOperation:) {
            self.hide_suggest();
            self.ivars().url_editing.set(false);
            self.sync_toolbar();
            self.ivars().url_editing.set(true);
            if let Some(wv) = self.active_webview() {
                if !self.active_tab().map(|t| t.is_newtab()).unwrap_or(true) {
                    self.window().makeFirstResponder(Some(&wv));
                }
            }
            return true;
        }
        if !sv.isHidden() && (cmd == sel!(moveDown:) || cmd == sel!(moveUp:)) {
            sv.move_selection(if cmd == sel!(moveDown:) { 1 } else { -1 });
            return true;
        }
        false
    }

    // ---------- find in page ----------

    fn is_find_field(&self, obj: &AnyObject) -> bool {
        self.ivars().find_field.get().map(|f| ptr::eq(Retained::as_ptr(f) as *const AnyObject, obj)).unwrap_or(false)
    }

    fn show_find(&self) {
        let mtm = self.mtm();
        let iv = self.ivars();
        if iv.find_box.get().is_none() {
            let fb = FlippedView::new(mtm, NSRect::ZERO);
            ui::set_layer_bg(&fb, 0x0e0e0e, 8.0, Some((c::BORDER, 1.0)));
            let field = NSTextField::new(mtm);
            field.setBordered(false);
            field.setBezeled(false);
            field.setDrawsBackground(false);
            field.setFocusRingType(objc2_app_kit::NSFocusRingType::None);
            field.setFont(Some(&ui::font(13.0)));
            field.setTextColor(Some(&rgb(c::TEXT)));
            field.setPlaceholderString(Some(ns_string!("Find in page")));
            unsafe { field.setDelegate(Some(ProtocolObject::from_ref(self))) };
            field.setFrame(rect(12.0, 8.0, 260.0, 18.0));
            fb.addSubview(&field);
            let close = button(mtm, "xmark", 10.0, self, sel!(findClose:), "Close");
            close.setFrame(rect(288.0, 5.0, 24.0, 24.0));
            fb.addSubview(&close);
            iv.content.get().unwrap().addSubview(&fb);
            let _ = iv.find_box.set(fb);
            let _ = iv.find_field.set(field);
            self.relayout();
        }
        iv.find_box.get().unwrap().setHidden(false);
        let f = iv.find_field.get().unwrap();
        self.window().makeFirstResponder(Some(f));
        if let Some(ed) = f.currentEditor() { unsafe { ed.selectAll(None) }; }
    }

    fn hide_find(&self) {
        if let Some(fb) = self.ivars().find_box.get() {
            if !fb.isHidden() {
                fb.setHidden(true);
                if let Some(wv) = self.active_webview() { self.window().makeFirstResponder(Some(&wv)); }
            }
        }
    }

    fn find(&self, backwards: bool) {
        let (Some(field), Some(wv)) = (self.ivars().find_field.get(), self.active_webview()) else { return };
        let q = field.stringValue();
        if q.length() == 0 {
            return;
        }
        let cfg = unsafe { WKFindConfiguration::new(self.mtm()) };
        unsafe {
            cfg.setBackwards(backwards);
            cfg.setWraps(true);
            cfg.setCaseSensitive(false);
        }
        let field = field.clone();
        let block = RcBlock::new(move |res: std::ptr::NonNull<WKFindResult>| {
            let found = unsafe { res.as_ref().matchFound() };
            field.setTextColor(Some(&rgb(if found { c::TEXT } else { 0xe0605a })));
        });
        unsafe { wv.findString_withConfiguration_completionHandler(&q, Some(&cfg), &block) };
    }

    // ---------- misc ----------

    fn alert(&self, title: &str, msg: &str, buttons: &[&str]) -> usize {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str(&format!("{title} says")));
        alert.setInformativeText(&NSString::from_str(msg));
        for b in buttons { alert.addButtonWithTitle(&NSString::from_str(b)); }
        (alert.runModal() - NSAlertFirstButtonReturn) as usize
    }

    pub fn session_tabs(&self) -> store::Session {
        let tabs = self.ivars().tabs.borrow();
        store::Session {
            tabs: tabs
                .iter()
                .filter(|t| !t.url().starts_with("webkit-extension://"))
                .map(|t| store::SessionTab { url: t.url(), title: t.title() })
                .collect(),
            active: self.ivars().active.get().min(tabs.len().saturating_sub(1)),
        }
    }

    fn teardown(&self) {
        crate::app::window_closing(self);
        let tabs: Vec<_> = self.ivars().tabs.borrow_mut().drain(..).collect();
        for t in &tabs {
            self.drop_webview(t);
            crate::ext::tab_closed(t, self);
        }
    }

    /// Periodic RAM saver: discard tabs not looked at for a while.
    pub fn discard_idle(&self, idle_secs: f64) {
        let now = now_secs();
        for t in self.tabs() {
            if now - t.ivars().last_active.get() >= idle_secs { self.discard_if_quiet(&t); }
        }
    }

    /// The system is short of memory: free the web processes of the background tabs unused the longest.
    /// A warning takes the older half of those idle for 2 minutes, critical every one idle for 30 seconds.
    pub fn memory_pressure(&self, critical: bool) {
        let now = now_secs();
        let active = self.active_index();
        let tabs: Vec<_> = self.tabs().into_iter().enumerate().filter(|(i, t)| *i != active && t.webview().is_some()).map(|x| x.1).collect();
        let idle: Vec<f64> = tabs.iter().map(|t| now - t.ivars().last_active.get()).collect();
        let (min_idle, max) = if critical {
            (30.0, tabs.len())
        } else {
            (120.0, idle.iter().filter(|&&s| s >= 120.0).count().div_ceil(2))
        };
        for i in pressure_victims(&idle, min_idle, max) { self.discard_if_quiet(&tabs[i]); }
    }

    /// Discard a background tab unless it is loading, playing media or using the camera or microphone.
    fn discard_if_quiet(&self, t: &Retained<HushTab>) {
        let Some(wv) = t.webview() else { return };
        if self.active_tab().map(|a| ptr::eq(&*a, &**t)).unwrap_or(false) || t.ivars().loading.get() {
            return;
        }
        let weak_self = objc2::rc::Weak::from(self);
        let weak_tab = objc2::rc::Weak::from(&**t);
        let block = RcBlock::new(move |state: objc2_web_kit::WKMediaPlaybackState| {
            if state == objc2_web_kit::WKMediaPlaybackState::None || state == objc2_web_kit::WKMediaPlaybackState::Paused {
                if let (Some(w), Some(t)) = (weak_self.load(), weak_tab.load()) { w.discard(&t); }
            }
        });
        unsafe {
            if wv.cameraCaptureState() != objc2_web_kit::WKMediaCaptureState::None
                || wv.microphoneCaptureState() != objc2_web_kit::WKMediaCaptureState::None {
                return;
            }
            wv.requestMediaPlaybackStateWithCompletionHandler(&block);
        }
    }
}

/// The first suggestion: what was typed, as a search or as a page.
fn typed_row(q: &str) -> Row {
    let first = urlutil::input_to_url(q);
    if first.starts_with(urlutil::SEARCH) {
        Row { icon: "magnifyingglass", title: q.to_string(), detail: "DuckDuckGo".into(), url: first }
    } else if first.starts_with(urlutil::PRIVATE_SEARCH) {
        Row { icon: "magnifyingglass", title: q.to_string(), detail: "Private search".into(), url: first }
    } else {
        Row { icon: "globe", title: q.to_string(), detail: String::new(), url: first }
    }
}

/// Memory pressure: which background tabs to discard. `idle[i]` is how long tab `i` has gone unused;
/// only tabs idle for at least `min_idle` seconds qualify, the longest idle first, at most `max` of them.
fn pressure_victims(idle: &[f64], min_idle: f64, max: usize) -> Vec<usize> {
    let mut v: Vec<usize> = (0..idle.len()).filter(|&i| idle[i] >= min_idle).collect();
    v.sort_by(|&a, &b| idle[b].total_cmp(&idle[a]));
    v.truncate(max);
    v
}

// libdispatch lives in libSystem; no crate we depend on wraps its memory-pressure source.
extern "C" {
    static _dispatch_source_type_memorypressure: u8;
    static _dispatch_main_q: u8;
    fn dispatch_source_create(kind: *const u8, handle: usize, mask: usize, queue: *const u8) -> *mut c_void;
    fn dispatch_set_context(object: *mut c_void, context: *mut c_void);
    fn dispatch_source_set_event_handler_f(source: *mut c_void, handler: extern "C" fn(*mut c_void));
    fn dispatch_source_get_data(source: *mut c_void) -> usize;
    fn dispatch_resume(object: *mut c_void);
}
const MEMORYPRESSURE_WARN: usize = 0x02;
const MEMORYPRESSURE_CRITICAL: usize = 0x04;

/// Runs on the main queue, so on the main thread. The context is the source itself.
extern "C" fn on_memory_pressure(source: *mut c_void) {
    let critical = unsafe { dispatch_source_get_data(source) } & MEMORYPRESSURE_CRITICAL != 0;
    for w in crate::app::windows() { w.memory_pressure(critical); }
}

/// Ask the system to tell us when memory runs short, once per process.
fn watch_memory_pressure() {
    static START: Once = Once::new();
    START.call_once(|| unsafe {
        let src = dispatch_source_create(
            ptr::addr_of!(_dispatch_source_type_memorypressure), 0, MEMORYPRESSURE_WARN | MEMORYPRESSURE_CRITICAL, ptr::addr_of!(_dispatch_main_q));
        if src.is_null() { return; }
        dispatch_set_context(src, src);
        dispatch_source_set_event_handler_f(src, on_memory_pressure);
        dispatch_resume(src);
    });
}

#[allow(dead_code)]
fn _unused(_: &NSResponder, _: &NSMenu) {}

#[cfg(test)]
mod tests {
    use super::pressure_victims;

    #[test]
    fn longest_idle_go_first() {
        assert_eq!(pressure_victims(&[200.0, 900.0, 500.0], 120.0, 10), vec![1, 2, 0]);
    }

    #[test]
    fn recently_used_tabs_stay() {
        assert_eq!(pressure_victims(&[5.0, 900.0, 60.0], 120.0, 10), vec![1]);
    }

    #[test]
    fn at_most_max() {
        assert_eq!(pressure_victims(&[300.0, 900.0, 500.0, 400.0], 120.0, 2), vec![1, 2]);
    }

    #[test]
    fn nothing_to_discard() {
        assert!(pressure_victims(&[], 30.0, 5).is_empty());
        assert!(pressure_victims(&[1.0, 2.0], 30.0, 5).is_empty());
        assert!(pressure_victims(&[900.0], 30.0, 0).is_empty());
    }
}
