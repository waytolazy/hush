//! Favicon cache: memory + disk. Fetched with an ephemeral (cookieless) session.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, AnyThread};
use objc2_app_kit::NSImage;
use objc2_foundation::{
    ns_string, NSData, NSDictionary, NSError, NSHTTPURLResponse, NSOperationQueue, NSString, NSURLRequest,
    NSURLResponse, NSURLSession, NSURLSessionConfiguration, NSURLSessionDelegate, NSURLSessionTask, NSURLSessionTaskDelegate, NSURL,
};

thread_local! {
    static MEM: RefCell<HashMap<String, Option<Retained<NSImage>>>> = RefCell::new(HashMap::new());
    static SESSION: RefCell<Option<Retained<NSURLSession>>> = const { RefCell::new(None) };
}

fn dir() -> PathBuf {
    let d = crate::store::profile_dir().join("favicons");
    std::fs::create_dir_all(&d).ok();
    d
}

fn file_for(host: &str) -> PathBuf {
    let safe: String = host.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect();
    dir().join(safe)
}

fn image_from(bytes: &[u8]) -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(bytes);
    let img = NSImage::initWithData(NSImage::alloc(), &data)?;
    if img.size().width < 1.0 {
        return None;
    }
    Some(img)
}

pub fn cached(host: &str) -> Option<Retained<NSImage>> {
    if host.is_empty() {
        return None;
    }
    MEM.with(|m| {
        let mut m = m.borrow_mut();
        if let Some(v) = m.get(host) {
            return v.clone();
        }
        let img = std::fs::read(file_for(host)).ok().and_then(|b| image_from(&b));
        m.insert(host.to_string(), img.clone());
        img
    })
}

define_class!(
    /// Follows a favicon redirect only if it stays on the original request's site over https.
    #[unsafe(super(NSObject))]
    #[name = "HushFaviconRedirectGuard"]
    struct RedirectGuard;

    unsafe impl NSObjectProtocol for RedirectGuard {}
    unsafe impl NSURLSessionDelegate for RedirectGuard {}

    unsafe impl NSURLSessionTaskDelegate for RedirectGuard {
        #[unsafe(method(URLSession:task:willPerformHTTPRedirection:newRequest:completionHandler:))]
        fn redirect(
            &self,
            _s: &NSURLSession,
            task: &NSURLSessionTask,
            _resp: &NSHTTPURLResponse,
            req: &NSURLRequest,
            done: &block2::DynBlock<dyn Fn(*mut NSURLRequest)>,
        ) {
            let from = task.originalRequest().and_then(|r| r.URL()).and_then(|u| u.absoluteString()).map(|s| s.to_string());
            let to = req.URL().and_then(|u| u.absoluteString()).map(|s| s.to_string());
            let ok = matches!((from, to), (Some(f), Some(t)) if crate::urlutil::favicon_allowed(&f, &t));
            done.call((if ok { req as *const NSURLRequest as *mut NSURLRequest } else { std::ptr::null_mut() },));
        }
    }
);

fn session() -> Retained<NSURLSession> {
    SESSION.with(|s| {
        s.borrow_mut()
            .get_or_insert_with(|| unsafe {
                let cfg = NSURLSessionConfiguration::ephemeralSessionConfiguration();
                cfg.setTimeoutIntervalForRequest(8.0);
                // Same user agent as the web views (Safari's), so the request doesn't single Hush out.
                let ua = format!(
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) {}",
                    crate::app::safari_ua_suffix()
                );
                let headers = NSDictionary::from_retained_objects(&[ns_string!("User-Agent")], &[NSString::from_str(&ua)]);
                cfg.setHTTPAdditionalHeaders(Some(&*(&*headers as *const NSDictionary<NSString, NSString> as *const NSDictionary<objc2::runtime::AnyObject, objc2::runtime::AnyObject>)));
                let guard: Retained<RedirectGuard> = objc2::msg_send![RedirectGuard::alloc(), init];
                NSURLSession::sessionWithConfiguration_delegate_delegateQueue(&cfg, Some(ProtocolObject::from_ref(&*guard)), Some(&NSOperationQueue::mainQueue()))
            })
            .clone()
    })
}

/// Fetch `icon_url` for `host`; callers must check `urlutil::favicon_allowed` first. Calls `done` on the main thread when an image is ready.
pub fn fetch(host: String, icon_url: &str, done: impl Fn(Retained<NSImage>) + 'static) {
    let Some(url) = NSURL::URLWithString(&NSString::from_str(icon_url)) else { return };
    let scheme = url.scheme().map(|s| s.to_string()).unwrap_or_default();
    if scheme != "https" && scheme != "http" && scheme != "data" {
        return;
    }
    let block = RcBlock::new(move |data: *mut NSData, _resp: *mut NSURLResponse, _err: *mut NSError| {
        let Some(data) = (unsafe { data.as_ref() }) else { return };
        let bytes = data.to_vec();
        if bytes.is_empty() || bytes.len() > 512 * 1024 {
            return;
        }
        if let Some(img) = image_from(&bytes) {
            std::fs::write(file_for(&host), &bytes).ok();
            MEM.with(|m| m.borrow_mut().insert(host.clone(), Some(img.clone())));
            done(img);
        }
    });
    let task = unsafe { session().dataTaskWithURL_completionHandler(&url, &block) };
    task.resume();
}

pub fn clear() {
    MEM.with(|m| m.borrow_mut().clear());
    std::fs::remove_dir_all(dir()).ok();
}
