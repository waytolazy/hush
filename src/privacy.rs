//! Built-in tracker/ad blocking (EasyList + EasyPrivacy + Peter Lowe, converted to WebKit
//! content rule lists), per-site allowlist, and HTTPS-upgrade bookkeeping.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::OnceLock;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{msg_send, sel, ClassType, Message};
use objc2_foundation::MainThreadMarker;
use objc2_foundation::{NSArray, NSError, NSString, NSTimer};
use objc2_web_kit::{
    WKContentRuleList, WKContentRuleListStore, WKPreferences, WKUserContentController, WKWebsiteDataRecord, WKWebsiteDataStore,
};
use serde_json::{json, Value};

use crate::store;

/// Bump when the converter changes. (The bundled list files are fingerprinted into the list ids,
/// so updating them needs no bump.)
const LIST_VERSION: u32 = 5;
const CHUNK: usize = 4000;
/// A compile that hasn't answered after this many seconds is given up on (WebKit can stall under
/// memory pressure), so the blocker never stays "compiling" for good.
const COMPILE_TIMEOUT: f64 = 120.0;
/// Compiled allowlist variants of the current lists kept in WebKit's store (shared by every
/// profile of this app): the one in use plus the most recent others.
const MAX_VARIANTS: usize = 3;

thread_local! {
    static HTTP_HOSTS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// The rule lists attached to the shared content controller (and to the followers), sorted by id.
    static ACTIVE: RefCell<Vec<(String, Retained<WKContentRuleList>)>> = const { RefCell::new(Vec::new()) };
    /// Other content controllers that carry the same rule lists: the private windows' own (see `follow`).
    static FOLLOWERS: RefCell<Vec<Retained<WKUserContentController>>> = const { RefCell::new(Vec::new()) };
    /// The compile in flight, if any. `finish` clears it on every way out, including the watchdog.
    static JOB: RefCell<Option<Rc<RefCell<Job>>>> = const { RefCell::new(None) };
    /// Number of `install` calls so far (a cache lookup that a newer call overtook is dropped).
    static INSTALLS: Cell<u64> = const { Cell::new(0) };
    static LAUNCH_GATE: RefCell<Gate> = RefCell::new(Gate::default());
}

type Job0 = Box<dyn FnOnce()>;

/// Work held back until the blocker's rule lists are attached (so the first pages of a launch
/// don't load unblocked). Once open, it stays open.
#[derive(Default)]
struct Gate {
    open: bool,
    queue: Vec<Job0>,
}

impl Gate {
    /// Queue `f`, or hand it back to run now if the gate is already open.
    fn defer(&mut self, f: Job0) -> Option<Job0> {
        if self.open {
            return Some(f);
        }
        self.queue.push(f);
        None
    }

    /// Open the gate and take everything queued so far.
    fn open(&mut self) -> Vec<Job0> {
        self.open = true;
        std::mem::take(&mut self.queue)
    }
}

/// Run `f` once the blocker is attached (immediately if it already is).
pub fn when_ready(f: impl FnOnce() + 'static) {
    if let Some(f) = LAUNCH_GATE.with(|g| g.borrow_mut().defer(Box::new(f))) {
        f();
    }
}

/// Mark the blocker as attached (or skipped) and run the work waiting for it.
pub fn set_ready() {
    let queued = LAUNCH_GATE.with(|g| g.borrow_mut().open());
    for f in queued {
        f();
    }
}

// ---------------- WebKit preferences ----------------

/// Private WebKit setters are only called if this macOS version has them.
unsafe fn responds(obj: &AnyObject, sel: Sel) -> bool {
    msg_send![obj, respondsToSelector: sel]
}

/// Turn a WebKit feature flag (the same flags as Safari's Develop menu) on or off.
unsafe fn set_feature(prefs: &WKPreferences, key: &str, on: bool) {
    let cls = WKPreferences::class();
    let has: bool = msg_send![cls, respondsToSelector: sel!(_features)];
    if !has {
        return;
    }
    let feats: Option<Retained<NSArray<AnyObject>>> = msg_send![cls, _features];
    for f in feats.iter().flat_map(|a| a.iter()) {
        let k: Option<Retained<NSString>> = msg_send![&*f, key];
        if k.map(|k| k.to_string() == key).unwrap_or(false) {
            let _: () = msg_send![prefs, _setEnabled: on, forFeature: &*f];
            return;
        }
    }
}

/// Privacy settings applied to every tab's preferences.
pub fn harden(prefs: &WKPreferences) {
    let s = store::settings();
    unsafe {
        // WebRTC: off unless allowed, so pages can't ask a STUN server for your IP. Local IPs stay hidden either way.
        let p: &AnyObject = prefs.as_ref();
        if responds(p, sel!(_setPeerConnectionEnabled:)) {
            let _: () = msg_send![p, _setPeerConnectionEnabled: s.allow_webrtc];
        }
        set_feature(prefs, "PeerConnectionEnabled", s.allow_webrtc);
        if responds(p, sel!(_setICECandidateFilteringEnabled:)) {
            let _: () = msg_send![p, _setICECandidateFilteringEnabled: true];
        }
        // No speculative DNS lookups or connections to hosts you haven't visited.
        if responds(p, sel!(_setDNSPrefetchingEnabled:)) {
            let _: () = msg_send![p, _setDNSPrefetchingEnabled: false];
        }
        for f in ["LinkDNSPrefetchEnabled", "LinkPreconnect", "LinkPreconnectEarlyHintsEnabled", "LinkPrefetchEnabled", "SpeculationRulesPrefetchEnabled"] {
            set_feature(prefs, f, false);
        }
        if dev() && responds(p, sel!(_dnsPrefetchingEnabled)) {
            let dns: bool = msg_send![p, _dnsPrefetchingEnabled];
            let rtc: bool = msg_send![p, _peerConnectionEnabled];
            eprintln!("hush: prefs dnsPrefetch={dns} peerConnection={rtc}");
        }
    }
}

/// Block all third-party cookies (not only for sites you never interacted with) and keep
/// WebKit's tracking prevention on, so embedded trackers can't follow you across sites.
pub fn harden_store(store: &objc2_web_kit::WKWebsiteDataStore) {
    unsafe {
        let s: &AnyObject = store.as_ref();
        if responds(s, sel!(_setResourceLoadStatisticsEnabled:)) {
            let _: () = msg_send![s, _setResourceLoadStatisticsEnabled: true];
        }
        if responds(s, sel!(_setThirdPartyCookieBlockingMode:onlyOnSitesWithoutUserInteraction:completionHandler:)) {
            let done = block2::RcBlock::new(|| {});
            let _: () = msg_send![s, _setThirdPartyCookieBlockingMode: true, onlyOnSitesWithoutUserInteraction: false, completionHandler: &*done];
        }
    }
}

// ---------------- clear site data on quit ----------------

/// Whether `domain` (a data record's site, e.g. "accounts.google.com" or "google.com") is kept.
pub fn is_kept(domain: &str, keep: &[String]) -> bool {
    let d = domain.trim_start_matches("www.").to_ascii_lowercase();
    keep.iter().any(|k| d == *k || d.ends_with(&format!(".{k}")))
}

/// Delete cookies and storage for every website not on the keep-list, then call `done`.
/// Only records that look like web sites (contain a dot) are touched.
pub fn clear_unkept_site_data(done: impl Fn() + 'static) {
    let keep = store::settings().keep_site_data;
    let mtm = MainThreadMarker::new().unwrap();
    let store = crate::app::data_store();
    let store2 = store.clone();
    let done = Rc::new(done);
    let block = RcBlock::new(move |records: std::ptr::NonNull<NSArray<WKWebsiteDataRecord>>| {
        let records = unsafe { records.as_ref() };
        let doomed: Vec<Retained<WKWebsiteDataRecord>> = records
            .iter()
            .filter(|r| {
                let name = unsafe { r.displayName() }.to_string();
                name.contains('.') && !is_kept(&name, &keep)
            })
            .collect();
        if dev() {
            let names: Vec<String> = doomed.iter().map(|r| unsafe { r.displayName() }.to_string()).collect();
            eprintln!("hush: clearing site data for {names:?}");
        }
        if doomed.is_empty() {
            done();
            return;
        }
        let done = done.clone();
        let finished = RcBlock::new(move || done());
        unsafe {
            store2.removeDataOfTypes_forDataRecords_completionHandler(
                &WKWebsiteDataStore::allWebsiteDataTypes(mtm),
                &NSArray::from_retained_slice(&doomed),
                &finished,
            )
        };
    });
    unsafe { store.fetchDataRecordsOfTypes_completionHandler(&WKWebsiteDataStore::allWebsiteDataTypes(mtm), &block) };
}

/// Dev: print which sites have stored data.
pub fn print_site_data() {
    let mtm = MainThreadMarker::new().unwrap();
    let block = RcBlock::new(|records: std::ptr::NonNull<NSArray<WKWebsiteDataRecord>>| {
        let names: Vec<String> = unsafe { records.as_ref() }.iter().map(|r| unsafe { r.displayName() }.to_string()).collect();
        eprintln!("hush: site data {names:?}");
    });
    unsafe { crate::app::data_store().fetchDataRecordsOfTypes_completionHandler(&WKWebsiteDataStore::allWebsiteDataTypes(mtm), &block) };
}

fn dev() -> bool {
    std::env::var("HUSH_DEV_SCRIPT").is_ok()
}

// ---------------- HTTPS upgrade ----------------

pub fn should_upgrade(url: &str) -> bool {
    let host = crate::urlutil::host_of(url);
    !HTTP_HOSTS.with(|h| h.borrow().contains(&host))
}

pub fn remember_http(host: &str) {
    HTTP_HOSTS.with(|h| h.borrow_mut().insert(host.to_string()));
}

// ---------------- allowlist ----------------

pub fn is_allowed(host: &str) -> bool {
    let h = host.trim_start_matches("www.");
    store::settings().blocker_allowlist.iter().any(|a| a == h)
}

pub fn toggle_allow(host: &str) {
    let h = host.trim_start_matches("www.").to_string();
    store::update_settings(|s| {
        if let Some(i) = s.blocker_allowlist.iter().position(|a| *a == h) {
            s.blocker_allowlist.remove(i);
        } else {
            s.blocker_allowlist.push(h.clone());
        }
    });
    install(&crate::app::user_content());
}

// ---------------- list conversion ----------------

fn esc_host(h: &str) -> String {
    h.replace('.', "\\.")
}

fn pattern_to_regex(p: &str) -> Option<String> {
    let mut s = p;
    let mut out = String::new();
    if !s.is_ascii() || s.contains(['{', '}', '\\']) {
        return None;
    }
    if let Some(rest) = s.strip_prefix("||") {
        // ||host^ or ||host/path
        let host_end = rest.find(['^', '/', '*', ':', '?']).unwrap_or(rest.len());
        let host = &rest[..host_end];
        if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_') {
            return None;
        }
        out.push_str("^[^:]+://+([^:/]+\\.)?");
        out.push_str(&esc_host(host));
        let mut tail = &rest[host_end..];
        if let Some(t) = tail.strip_prefix('^') {
            out.push_str("[:/]");
            tail = t;
        }
        s = tail;
    } else if let Some(rest) = s.strip_prefix('|') {
        out.push('^');
        s = rest;
    } else if s.len() < 5 {
        return None; // too generic
    }
    let end = s.ends_with('|');
    if end {
        s = &s[..s.len() - 1];
    }
    if s.contains('|') {
        return None;
    }
    let n = s.len();
    for (i, ch) in s.char_indices() {
        match ch {
            '*' => out.push_str(".*"),
            '^' => {
                if i + 1 == n && !end {
                    // separator at the very end: match separator or nothing (prefix match)
                } else {
                    out.push_str("[^-.%a-zA-Z0-9_]");
                }
            }
            '.' | '+' | '?' | '(' | ')' | '[' | ']' | '$' => {
                out.push('\\');
                out.push(ch);
            }
            c => out.push(c),
        }
    }
    if end {
        out.push('$');
    }
    while out.starts_with(".*") {
        out.drain(..2);
    }
    if out.is_empty() || out == "^" {
        return None;
    }
    Some(out)
}

fn domains(list: &str) -> Option<(Vec<String>, Vec<String>)> {
    let mut inc = vec![];
    let mut exc = vec![];
    for d in list.split(['|', ',']) {
        let d = d.trim();
        if d.is_empty() {
            continue;
        }
        if d.contains(['/', '*']) || !d.is_ascii() {
            return None;
        }
        match d.strip_prefix('~') {
            Some(x) => exc.push(format!("*{}", x.to_ascii_lowercase())),
            None => inc.push(format!("*{}", d.to_ascii_lowercase())),
        }
    }
    if !inc.is_empty() && !exc.is_empty() {
        return None;
    }
    Some((inc, exc))
}

#[derive(Default)]
struct Converted {
    net: Vec<Value>,
    net_exc: Vec<Value>,
    css_generic: Vec<String>,
    css_specific: Vec<Value>,
    css_exc: Vec<Value>,
}

fn convert(text: &str, out: &mut Converted) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('!') || line.starts_with('[') {
            continue;
        }
        if let Some(idx) = line.find("##") {
            convert_cosmetic(&line[..idx], &line[idx + 2..], out);
            continue;
        }
        if line.contains("#@#") || line.contains("#?#") || line.contains("#$#") || line.contains("#%#") {
            continue;
        }
        let (exception, body) = match line.strip_prefix("@@") {
            Some(b) => (true, b),
            None => (false, line),
        };
        if body.starts_with('/') && body.ends_with('/') {
            continue; // raw regex
        }
        let (pat, opts) = match body.rfind('$') {
            Some(i) if body[i + 1..].chars().all(|c| c.is_ascii_alphanumeric() || "~=|,-._".contains(c)) => (&body[..i], &body[i + 1..]),
            // Options we can't parse (`$domain=example.*`, `$csp=…`): skip, don't match them literally.
            Some(i) if body[i + 1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '~') => continue,
            _ => (body, ""),
        };
        let mut trigger = serde_json::Map::new();
        let mut types: Vec<&str> = vec![];
        // Whole-site exception: `$document` turns off all blocking, `$elemhide` only cosmetic.
        let mut doc_exception = false;
        let mut hide_exception = false;
        let mut generic_hide = false;
        let mut skip = false;
        for o in opts.split(',').filter(|o| !o.is_empty()) {
            match o {
                "third-party" | "3p" => { trigger.insert("load-type".into(), json!(["third-party"])); }
                "~third-party" | "1p" | "first-party" | "~3p" => { trigger.insert("load-type".into(), json!(["first-party"])); }
                "script" => types.push("script"),
                "image" => types.push("image"),
                "stylesheet" | "css" => types.push("style-sheet"),
                "font" => types.push("font"),
                "media" => types.push("media"),
                "subdocument" | "frame" => types.push("document"),
                "xmlhttprequest" | "xhr" => types.push("fetch"),
                "websocket" => types.push("websocket"),
                "ping" | "beacon" => types.push("ping"),
                "other" => types.push("other"),
                "popup" => types.push("popup"),
                "match-case" => { trigger.insert("url-filter-is-case-sensitive".into(), json!(true)); }
                "important" | "all" => {}
                "document" | "doc" if exception => doc_exception = true,
                "elemhide" | "ehide" if exception => hide_exception = true,
                // Generic cosmetic filters aren't applied (see build_lists), so nothing to undo.
                "generichide" | "ghide" if exception => generic_hide = true,
                _ if o.starts_with("domain=") => match domains(&o[7..]) {
                    Some((inc, exc)) => {
                        if !inc.is_empty() { trigger.insert("if-domain".into(), json!(inc)); }
                        if !exc.is_empty() { trigger.insert("unless-domain".into(), json!(exc)); }
                    }
                    None => skip = true,
                },
                _ => skip = true,
            }
        }
        if skip || (generic_hide && !doc_exception && !hide_exception) {
            continue;
        }
        if exception && (doc_exception || hide_exception) {
            // Whole-site exception (e.g. @@||site.com^$document): turn blocking off on that site.
            if let Some(host) = pat.strip_prefix("||").map(|r| r.trim_end_matches(['^', '/'])) {
                if !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
                    let r = json!({"trigger": {"url-filter": ".*", "if-domain": [format!("*{host}")]}, "action": {"type": "ignore-previous-rules"}});
                    if doc_exception {
                        out.net_exc.push(r.clone());
                    }
                    out.css_exc.push(r);
                }
            }
            continue;
        }
        let Some(re) = pattern_to_regex(pat) else { continue };
        trigger.insert("url-filter".into(), json!(re));
        if !types.is_empty() {
            trigger.insert("resource-type".into(), json!(types));
        }
        let action = if exception { "ignore-previous-rules" } else { "block" };
        let rule = json!({"trigger": Value::Object(trigger), "action": {"type": action}});
        if exception { out.net_exc.push(rule) } else { out.net.push(rule) }
    }
}

const BAD_SELECTOR: &[&str] = &[
    ":-abp-", ":has-text", ":contains", ":xpath", ":upward", ":remove", ":style", ":matches-", ":min-text-length",
    ":watch-attr", ":others", ":if", ":nth-ancestor", "+js(", ":matches-path", ":-webkit", "::",
];

fn convert_cosmetic(dom: &str, sel: &str, out: &mut Converted) {
    let sel = sel.trim();
    if sel.is_empty() || !sel.is_ascii() || sel.starts_with('+') || sel.starts_with('^') || BAD_SELECTOR.iter().any(|b| sel.contains(b)) || sel.contains('\\') {
        return;
    }
    if sel.contains(":has(") {
        return;
    }
    if dom.is_empty() {
        out.css_generic.push(sel.to_string());
        return;
    }
    let Some((inc, exc)) = domains(dom) else { return };
    if !inc.is_empty() {
        // One rule per site, triggered by a *document* load from that site: the hiding applies to the
        // document being loaded (the page and its same-site frames). `if-domain` on a `.*` filter would
        // make WebKit run the rule against every subresource request of the page (~0.6 ms each).
        for d in &inc {
            let Some(filter) = host_filter(d.trim_start_matches('*')) else { continue };
            out.css_specific.push(json!({
                "trigger": {"url-filter": filter, "resource-type": ["document"]},
                "action": {"type": "css-display-none", "selector": sel},
            }));
        }
    } else if exc.is_empty() {
        out.css_generic.push(sel.to_string()); // no site at all: a generic filter after all
    } else {
        // `~site##sel`: everywhere except those sites (generic in effect, so it keeps the old form).
        out.css_specific.push(json!({
            "trigger": {"url-filter": ".*", "unless-domain": exc},
            "action": {"type": "css-display-none", "selector": sel},
        }));
    }
}

/// A URL filter matching `host` and its subdomains, or None unless `host` is only letters, digits,
/// `.`, `-` and `_` (nothing in it can then change what the pattern means or make WebKit reject it).
fn host_filter(host: &str) -> Option<String> {
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
        return None;
    }
    Some(format!("^[^:]+://+([^:/]+\\.)?{}[:/]", esc_host(host)))
}

/// Google ad and analytics hosts, blocked on every site (including Google's own) when
/// `block_google_ads` is on. Separate list, so EasyList's per-site exceptions can't re-allow them.
const GOOGLE_ADS: &[&str] = &[
    "doubleclick.net", "googleadservices.com", "googlesyndication.com", "google-analytics.com",
    "googletagmanager.com", "googletagservices.com", "app-measurement.com", "adservice.google.com",
    "analytics.google.com", "adtrafficquality.google", "googleads.g.doubleclick.net",
];
const GOOGLE_AD_PATHS: &[&str] = &["google.com/pagead/", "google.com/ads/", "youtube.com/pagead/", "youtube.com/api/stats/ads"];

fn google_rules() -> Vec<Value> {
    let hosts = GOOGLE_ADS.iter().map(|h| format!("^[^:]+://+([^:/]+\\.)?{}[:/]", esc_host(h)));
    let paths = GOOGLE_AD_PATHS.iter().map(|p| {
        let (host, path) = p.split_once('/').unwrap();
        format!("^[^:]+://+([^:/]+\\.)?{}/{}", esc_host(host), path.replace('.', "\\."))
    });
    hosts.chain(paths).map(|re| json!({"trigger": {"url-filter": re}, "action": {"type": "block"}})).collect()
}

fn generic_css() -> bool {
    std::env::var("HUSH_GENERIC_CSS").is_ok()
}

/// Build the rule lists named in `only`, each kept under WebKit's per-list limit. Only the
/// conversions those lists need are run.
fn build_lists(allow: &[String], only: &[&str]) -> Vec<(String, Vec<Value>)> {
    let wants = |n: &str| only.contains(&n);
    // An exception only reaches back within its own list, so the allowlist is part of every list.
    let allow_rules: Vec<Value> = allow
        .iter()
        .map(|h| json!({"trigger": {"url-filter": ".*", "if-domain": [format!("*{h}")]}, "action": {"type": "ignore-previous-rules"}}))
        .collect();
    let mut lists = vec![];
    if wants("ads") || wants("privacy") || wants("cosmetic") {
        let mut el = Converted::default();
        convert(include_str!("../assets/easylist.txt"), &mut el);
        convert(include_str!("../assets/peterlowe.txt"), &mut el);
        let mut ep = Converted::default();
        if wants("privacy") {
            convert(include_str!("../assets/easyprivacy.txt"), &mut ep);
            convert(include_str!("../assets/hush_extra.txt"), &mut ep);
        }
        if wants("ads") || wants("privacy") {
            // A rule in both sets stays in the ads list only.
            let mut seen = HashSet::new();
            el.net.retain(|r| seen.insert(r.to_string()));
            ep.net.retain(|r| seen.insert(r.to_string()));
        }
        if wants("ads") {
            let mut a = std::mem::take(&mut el.net);
            a.extend(std::mem::take(&mut el.net_exc));
            a.extend(allow_rules.iter().cloned());
            lists.push(("ads".to_string(), a));
        }
        if wants("privacy") {
            let mut b = ep.net;
            b.extend(ep.net_exc);
            b.extend(ep.css_specific);
            b.extend(allow_rules.iter().cloned());
            lists.push(("privacy".to_string(), b));
        }
        if wants("cosmetic") {
            let mut css: Vec<Value> = vec![];
            // Generic (every-site) cosmetic filters are skipped: thousands of selectors on every page
            // slow down layout and break sites. Network blocking does the real work.
            if generic_css() {
                for chunk in el.css_generic.chunks(500) {
                    css.push(json!({"trigger": {"url-filter": ".*"}, "action": {"type": "css-display-none", "selector": chunk.join(", ")}}));
                }
            }
            css.extend(el.css_specific);
            css.extend(el.css_exc);
            css.extend(allow_rules.iter().cloned());
            lists.push(("cosmetic".to_string(), css));
        }
    }
    if wants("google") {
        let mut g = google_rules();
        g.extend(allow_rules);
        lists.push(("google".to_string(), g));
    }
    lists
}

// ---------------- list ids ----------------

/// 64-bit fingerprint of some bytes (FNV-style, eight bytes a step since the bundled lists are a few
/// MB). It only has to tell versions of the lists apart.
fn fingerprint(parts: &[&[u8]]) -> u64 {
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        let (words, rest) = p.as_chunks::<8>();
        for w in words {
            h = (h ^ u64::from_le_bytes(*w)).wrapping_mul(PRIME);
            h ^= h >> 32;
        }
        for &b in rest {
            h = (h ^ b as u64).wrapping_mul(PRIME);
        }
        h = (h ^ p.len() as u64).wrapping_mul(PRIME); // where this part ends
    }
    h
}

/// Names the converter version and the bundled lists inside every list id: an id found in WebKit's
/// store is then exactly the list this build would compile, whichever profile compiled it.
fn generation() -> &'static str {
    static GEN: OnceLock<String> = OnceLock::new();
    GEN.get_or_init(|| {
        let google = serde_json::to_string(&google_rules()).unwrap_or_default();
        let fp = fingerprint(&[
            include_str!("../assets/easylist.txt").as_bytes(),
            include_str!("../assets/easyprivacy.txt").as_bytes(),
            include_str!("../assets/peterlowe.txt").as_bytes(),
            include_str!("../assets/hush_extra.txt").as_bytes(),
            google.as_bytes(),
            &[generic_css() as u8],
        ]);
        format!("v{LIST_VERSION}-{:010x}", fp & 0xff_ffff_ffff)
    })
}

fn allow_host_ok(h: &str) -> bool {
    !h.is_empty() && h.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
}

/// The rule lists one run wants. Each id is `hush-<name>-<generation>-<allowlist variant>`.
struct Plan {
    /// Allowlisted sites (sorted, so the same set always gives the same lists).
    allow: Vec<String>,
    generation: String,
    variant: String,
    names: Vec<&'static str>,
}

impl Plan {
    fn new(allow: Vec<String>, google: bool) -> Plan {
        // WebKit refuses a whole list over one `if-domain` entry that isn't a lower-case ASCII host, so
        // anything else (an IPv6 literal, say) is left out rather than taking all blocking down.
        let mut allow: Vec<String> = allow.into_iter().map(|h| h.to_ascii_lowercase()).filter(|h| allow_host_ok(h)).collect();
        allow.sort();
        allow.dedup();
        let variant = format!("{:012x}", fingerprint(&[allow.join(",").as_bytes()]) & 0xffff_ffff_ffff);
        let mut names = vec!["ads", "privacy", "cosmetic"];
        if google {
            names.push("google");
        }
        Plan { allow, generation: generation().to_string(), variant, names }
    }

    fn current() -> Plan {
        let s = store::settings();
        Plan::new(s.blocker_allowlist, s.block_google_ads)
    }

    fn id(&self, name: &str) -> String {
        format!("hush-{name}-{}-{}", self.generation, self.variant)
    }

    /// Does `id` belong to the list `name` (itself, or a piece of it)?
    fn is_list(&self, id: &str, name: &str) -> bool {
        let own = self.id(name);
        id == own || id.strip_prefix(&own).is_some_and(|r| r.starts_with('-'))
    }
}

/// Where a compiled list in WebKit's store came from, going by its id.
enum Origin<'a> {
    /// Not one of ours.
    Foreign,
    /// Ours, from an older generation (this includes the `hush-<name>-<hash>` ids from before the ids
    /// named their content).
    Older,
    /// This generation, for the allowlist `variant`. `chunk`: a piece of a list WebKit refused whole.
    Current { variant: &'a str, chunk: bool },
}

fn origin<'a>(id: &'a str, generation: &str) -> Origin<'a> {
    let Some(rest) = id.strip_prefix("hush-") else { return Origin::Foreign };
    let tail = rest.split_once('-').and_then(|(_, r)| r.strip_prefix(generation)).and_then(|r| r.strip_prefix('-'));
    let Some(tail) = tail else { return Origin::Older };
    let mut parts = tail.split('-');
    Origin::Current { variant: parts.next().unwrap_or(""), chunk: parts.next().is_some() }
}

/// Ids to delete from the store once a compile is done: lists of older generations, leftover pieces of
/// split lists, and allowlist variants beyond `MAX_VARIANTS` (this run's counts; the others go by id
/// order, so the choice is stable). Other variants of the current lists are kept: another profile may
/// use them, or the user may switch an allowlist entry back.
fn stale_ids(available: &[String], generation: &str, variant: &str, keep: &HashSet<String>) -> Vec<String> {
    let mut others: Vec<&str> = available
        .iter()
        .filter_map(|id| match origin(id, generation) {
            Origin::Current { variant: v, .. } if v != variant => Some(v),
            _ => None,
        })
        .collect();
    others.sort_unstable();
    others.dedup();
    let spare: HashSet<&str> = others.into_iter().skip(MAX_VARIANTS - 1).collect();
    available
        .iter()
        .filter(|id| match origin(id, generation) {
            Origin::Foreign => false,
            Origin::Older => true,
            Origin::Current { variant: v, chunk } => spare.contains(v) || (v == variant && chunk && !keep.contains(*id)),
        })
        .cloned()
        .collect()
}

// ---------------- WebKit glue ----------------

fn rule_store() -> Retained<WKContentRuleListStore> {
    unsafe { WKContentRuleListStore::defaultStore(MainThreadMarker::new().unwrap()) }.expect("content rule store")
}

type Compiled = Vec<(String, Retained<WKContentRuleList>)>;

/// Which tabs to reload once new rules are attached.
#[derive(Debug, PartialEq)]
enum Reload {
    /// Nothing has loaded yet (the launch gate was still closed).
    Nothing,
    /// A setting changed: the page in front.
    Front,
    /// The gate gave up waiting and pages loaded with no rules at all: every loaded tab.
    All,
}

fn reload_scope(gate_was_open: bool, had_rules: bool) -> Reload {
    match (gate_was_open, had_rules) {
        (false, _) => Reload::Nothing,
        (true, true) => Reload::Front,
        (true, false) => Reload::All,
    }
}

fn reload_tabs(all: bool) {
    let windows = if all { crate::app::windows() } else { crate::app::front_window().into_iter().collect() };
    for w in windows {
        let tabs = if all { w.tabs() } else { w.active_tab().into_iter().collect() };
        for t in tabs.iter().filter(|t| !t.is_newtab()) {
            // Tabs that never loaded have no web view yet; they pick the rules up when opened.
            if let Some(wv) = t.webview() {
                unsafe { wv.reload() };
            }
        }
    }
}

/// Make `ucc` carry exactly `lists`.
fn attach(ucc: &WKUserContentController, lists: &Compiled) {
    unsafe {
        ucc.removeAllContentRuleLists();
        for (_, l) in lists {
            ucc.addContentRuleList(l);
        }
    }
}

/// Keep `ucc` carrying the same rule lists as the shared content controller: the ones attached now, and
/// each change from here on. (It does not go through `install`: that one is for the shared controller,
/// and a second call would take over from a first still looking the lists up.)
pub fn follow(ucc: &WKUserContentController) {
    ACTIVE.with(|a| attach(ucc, &a.borrow()));
    FOLLOWERS.with(|f| f.borrow_mut().push(ucc.retain()));
}

/// Attach `lists` to `ucc` and the followers (replacing what is attached) and open the launch gate. A
/// page that loaded before the rules were there is reloaded; a page that loads from now on already has them.
fn apply(ucc: &WKUserContentController, mut lists: Compiled) {
    lists.sort_by(|a, b| a.0.cmp(&b.0));
    let gate_was_open = LAUNCH_GATE.with(|g| g.borrow().open);
    let (same, had_rules) = ACTIVE.with(|a| {
        let a = a.borrow();
        (a.iter().map(|l| &l.0).eq(lists.iter().map(|l| &l.0)), !a.is_empty())
    });
    if !same {
        attach(ucc, &lists);
        FOLLOWERS.with(|f| f.borrow().iter().for_each(|other| attach(other, &lists)));
        ACTIVE.with(|a| *a.borrow_mut() = lists);
    }
    set_ready();
    if !same {
        match reload_scope(gate_was_open, had_rules) {
            Reload::Nothing => {}
            Reload::Front => reload_tabs(false),
            Reload::All => reload_tabs(true),
        }
    }
}

/// Attach the blocker to `ucc`: look up the compiled lists for the current settings in WebKit's
/// store and compile only the ones it doesn't have.
pub fn install(ucc: &WKUserContentController) {
    let plan = Rc::new(Plan::current());
    let call = INSTALLS.with(|n| {
        n.set(n.get() + 1);
        n.get()
    });
    let ucc = ucc.retain();
    let found: Rc<RefCell<Vec<Option<Retained<WKContentRuleList>>>>> = Rc::new(RefCell::new(vec![None; plan.names.len()]));
    let waiting = Rc::new(Cell::new(plan.names.len()));
    for (i, name) in plan.names.iter().enumerate() {
        let id = NSString::from_str(&plan.id(name));
        let (found, waiting, plan, ucc) = (found.clone(), waiting.clone(), plan.clone(), ucc.clone());
        let block = RcBlock::new(move |list: *mut WKContentRuleList, _e: *mut NSError| {
            found.borrow_mut()[i] = unsafe { list.as_ref() }.map(|l| l.retain());
            waiting.set(waiting.get() - 1);
            if waiting.get() > 0 || INSTALLS.with(|n| n.get()) != call {
                return; // more answers to come, or a newer install() has taken over
            }
            let (mut have, mut missing) = (vec![], vec![]);
            for (name, slot) in plan.names.iter().zip(found.borrow_mut().iter_mut()) {
                match slot.take() {
                    Some(l) => have.push((plan.id(name), l)),
                    None => missing.push(*name),
                }
            }
            if missing.is_empty() {
                apply(&ucc, have);
            } else {
                compile_missing(ucc.clone(), plan.clone(), have, missing);
            }
        });
        unsafe { rule_store().lookUpContentRuleListForIdentifier_completionHandler(Some(&id), Some(&block)) };
    }
}

struct Job {
    ucc: Retained<WKUserContentController>,
    plan: Rc<Plan>,
    /// Counts the lists still compiling, plus one while they are being handed to WebKit.
    pending: usize,
    /// The lists found in the store, then the ones compiled so far.
    lists: Compiled,
    done: bool,
}

/// Compile the lists `missing` from the store and attach them together with the ones found (`have`).
fn compile_missing(ucc: Retained<WKUserContentController>, plan: Rc<Plan>, have: Compiled, missing: Vec<&'static str>) {
    if JOB.with(|j| j.borrow().is_some()) {
        // One compile at a time. If the settings have changed since it began, `finish` notices and
        // installs again.
        return;
    }
    eprintln!("hush: compiling content rule lists {missing:?}");
    let sets = build_lists(&plan.allow, &missing);
    let job = Rc::new(RefCell::new(Job { ucc, plan: plan.clone(), pending: 1, lists: have, done: false }));
    JOB.with(|j| *j.borrow_mut() = Some(job.clone()));
    let watch = Rc::downgrade(&job);
    let timeout = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
        if let Some(job) = watch.upgrade() {
            if !job.borrow().done {
                eprintln!("hush: content rule list compile timed out; attaching what finished");
                finish(&job);
            }
        }
    });
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(COMPILE_TIMEOUT, false, &timeout) };
    for (name, rules) in sets {
        compile(job.clone(), plan.id(&name), rules, true);
    }
    release(&job);
}

/// One list less to wait for; the last one attaches the result.
fn release(job: &Rc<RefCell<Job>>) {
    let done = {
        let mut j = job.borrow_mut();
        j.pending -= 1;
        j.pending == 0
    };
    if done {
        finish(job);
    }
}

fn compile(job: Rc<RefCell<Job>>, id: String, rules: Vec<Value>, may_split: bool) {
    if rules.is_empty() {
        return;
    }
    job.borrow_mut().pending += 1;
    let json = serde_json::to_string(&rules).unwrap_or_else(|_| "[]".into());
    let job2 = job.clone();
    let id2 = id.clone();
    let rules = RefCell::new(Some(rules));
    let block = RcBlock::new(move |list: *mut WKContentRuleList, err: *mut NSError| {
        if job2.borrow().done {
            return; // gave up on this compile already; the list stays in the store for the next lookup
        }
        match unsafe { list.as_ref() } {
            Some(l) => job2.borrow_mut().lists.push((id2.clone(), l.retain())),
            None => {
                let msg = unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_default();
                eprintln!("hush: blocker list {id2} failed: {msg}");
                if may_split {
                    if let Some(r) = rules.borrow_mut().take() {
                        for (i, chunk) in r.chunks(CHUNK).enumerate() {
                            compile(job2.clone(), format!("{id2}-{i}"), chunk.to_vec(), false);
                        }
                    }
                }
            }
        }
        release(&job2);
    });
    unsafe {
        rule_store().compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
            Some(&NSString::from_str(&id)), Some(&NSString::from_str(&json)), Some(&block));
    }
}

/// Attach what the compile produced. A list that failed is not recorded as done: it is simply missing
/// from the store, so the next lookup misses it and compiles it again.
fn finish(job: &Rc<RefCell<Job>>) {
    let (ucc, plan, lists) = {
        let mut j = job.borrow_mut();
        if j.done {
            return;
        }
        j.done = true;
        (j.ucc.clone(), j.plan.clone(), std::mem::take(&mut j.lists))
    };
    JOB.with(|j| *j.borrow_mut() = None);
    let now = Plan::current();
    if now.variant != plan.variant || now.names != plan.names {
        // The settings changed while this compiled, so these are the wrong lists to attach now. What
        // compiled stays in the store for the lookup.
        install(&ucc);
        return;
    }
    let lacking: Vec<&str> = plan.names.iter().copied().filter(|n| !lists.iter().any(|(id, _)| plan.is_list(id, n))).collect();
    if !lacking.is_empty() {
        eprintln!("hush: blocker is running without the {lacking:?} lists");
    }
    let keep: HashSet<String> = lists.iter().map(|(id, _)| id.clone()).collect();
    if lists.is_empty() {
        // Nothing compiled: keep whatever rules are attached rather than drop all blocking.
        set_ready();
    } else {
        apply(&ucc, lists);
    }
    prune(&plan, keep);
}

/// Remove the compiled lists nothing will look up again (see `stale_ids`).
fn prune(plan: &Plan, keep: HashSet<String>) {
    let (generation, variant) = (plan.generation.clone(), plan.variant.clone());
    let block = RcBlock::new(move |ids: *mut NSArray<NSString>| {
        let Some(ids) = (unsafe { ids.as_ref() }) else { return };
        let available: Vec<String> = ids.iter().map(|i| i.to_string()).collect();
        for id in stale_ids(&available, &generation, &variant, &keep) {
            let noop = RcBlock::new(|_e: *mut NSError| {});
            unsafe { rule_store().removeContentRuleListForIdentifier_completionHandler(Some(&NSString::from_str(&id)), Some(&noop)) };
        }
    });
    unsafe { rule_store().getAvailableContentRuleListIdentifiers(Some(&block)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_defers_until_open() {
        let log = Rc::new(RefCell::new(vec![]));
        let mut g = Gate::default();
        let l = log.clone();
        assert!(g.defer(Box::new(move || l.borrow_mut().push(1))).is_none());
        let l = log.clone();
        assert!(g.defer(Box::new(move || l.borrow_mut().push(2))).is_none());
        assert!(log.borrow().is_empty(), "nothing may run before the blocker is attached");
        for f in g.open() { f(); }
        assert_eq!(*log.borrow(), vec![1, 2]);
        assert!(g.open().is_empty(), "queued work runs once");
        let l = log.clone();
        let f = g.defer(Box::new(move || l.borrow_mut().push(3))).expect("runs at once when open");
        f();
        assert_eq!(*log.borrow(), vec![1, 2, 3]);
    }

    #[test]
    fn regex() {
        assert_eq!(pattern_to_regex("||ads.example.com^").unwrap(), "^[^:]+://+([^:/]+\\.)?ads\\.example\\.com[:/]");
        assert_eq!(pattern_to_regex("||x.com/ads/*.js").unwrap(), "^[^:]+://+([^:/]+\\.)?x\\.com/ads/.*\\.js");
        assert_eq!(pattern_to_regex("/banner/ad.").unwrap(), "/banner/ad\\.");
        assert!(pattern_to_regex("ad").is_none());
        assert!(pattern_to_regex("||a.com^$x{1}").is_none());
    }

    #[test]
    fn google_list() {
        let rules = google_rules();
        let res: Vec<regex_lite::Regex> = rules.iter().map(|r| regex_lite::Regex::new(r["trigger"]["url-filter"].as_str().unwrap()).unwrap()).collect();
        let hit = |u: &str| res.iter().any(|r| r.is_match(u));
        assert!(hit("https://www.google-analytics.com/g/collect"));
        assert!(hit("https://stats.g.doubleclick.net/x"));
        assert!(hit("https://www.google.com/pagead/1p-user-list/1"));
        assert!(hit("https://www.youtube.com/api/stats/ads?x=1"));
        assert!(!hit("https://www.google.com/search?q=pagead"));
        assert!(!hit("https://www.gstatic.com/logo.png"));
        assert!(!hit("https://notdoubleclick.net.example.com/"));
    }

    #[test]
    fn keep_list() {
        let keep = vec!["google.com".to_string(), "github.com".to_string()];
        assert!(is_kept("google.com", &keep));
        assert!(is_kept("accounts.google.com", &keep));
        assert!(is_kept("www.github.com", &keep));
        assert!(!is_kept("notgoogle.com", &keep));
        assert!(!is_kept("doubleclick.net", &keep));
    }

    #[test]
    fn counts() {
        let lists = build_lists(&[], &["ads", "privacy", "cosmetic", "google"]);
        assert_eq!(lists.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["ads", "privacy", "cosmetic", "google"]);
        for (n, r) in &lists {
            eprintln!("{n}: {} rules", r.len());
            assert!(r.len() < 150_000);
        }
    }

    fn conv(text: &str) -> Converted {
        let mut c = Converted::default();
        convert(text, &mut c);
        c
    }

    fn re(rule: &Value) -> regex_lite::Regex {
        regex_lite::Regex::new(rule["trigger"]["url-filter"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn domain_anchor() {
        let c = conv("||ads.example.com^");
        assert_eq!(c.net.len(), 1);
        assert_eq!(c.net[0]["action"]["type"], "block");
        let r = re(&c.net[0]);
        assert!(r.is_match("https://ads.example.com/x.js"));
        assert!(r.is_match("https://cdn.ads.example.com/x.js"));
        assert!(r.is_match("http://ads.example.com:8080/"));
        assert!(!r.is_match("https://badads.example.com/"));
        assert!(!r.is_match("https://ads.example.com.evil.net/"));
        assert!(!r.is_match("https://example.com/?u=ads.example.com/"));
    }

    #[test]
    fn exceptions() {
        let c = conv("||ads.example.com^\n@@||ads.example.com/ok.js$script");
        assert_eq!(c.net.len(), 1);
        assert_eq!(c.net_exc.len(), 1);
        let e = &c.net_exc[0];
        assert_eq!(e["action"]["type"], "ignore-previous-rules");
        assert_eq!(e["trigger"]["resource-type"], json!(["script"]));
        assert!(re(e).is_match("https://ads.example.com/ok.js"));
    }

    #[test]
    fn site_exceptions() {
        // $document: no blocking at all on the site.
        let c = conv("@@||shop.example^$document");
        assert_eq!(c.net_exc.len(), 1);
        assert_eq!(c.css_exc.len(), 1);
        assert_eq!(c.net_exc[0]["trigger"]["if-domain"], json!(["*shop.example"]));
        // $elemhide: only cosmetic filtering is turned off; network blocking stays.
        let c = conv("@@||news.example^$elemhide");
        assert!(c.net_exc.is_empty());
        assert_eq!(c.css_exc.len(), 1);
        // $generichide: generic cosmetics aren't applied anyway; must not unblock anything.
        let c = conv("@@||accounts.google.com^$generichide\n@@://localhost:$generichide");
        assert!(c.net_exc.is_empty() && c.css_exc.is_empty() && c.net.is_empty());
    }

    #[test]
    fn options() {
        let c = conv("||t.example^$third-party\n||f.example^$~third-party\n/adframe.$subdocument,xmlhttprequest\n||x.example^$domain=a.com|b.com\n||y.example^$domain=~a.com\n||z.example^$match-case,image");
        let t: Vec<&Value> = c.net.iter().map(|r| &r["trigger"]).collect();
        assert_eq!(t.len(), 6);
        assert_eq!(t[0]["load-type"], json!(["third-party"]));
        assert_eq!(t[1]["load-type"], json!(["first-party"]));
        assert_eq!(t[2]["resource-type"], json!(["document", "fetch"]));
        assert_eq!(t[3]["if-domain"], json!(["*a.com", "*b.com"]));
        assert!(t[3].get("unless-domain").is_none());
        assert_eq!(t[4]["unless-domain"], json!(["*a.com"]));
        assert_eq!(t[5]["url-filter-is-case-sensitive"], json!(true));
        assert_eq!(t[5]["resource-type"], json!(["image"]));
    }

    #[test]
    fn unsupported_skipped() {
        // Unknown options, mixed include/exclude domains, wildcard domains, raw regexes, too-generic
        // patterns and non-ASCII are dropped rather than converted wrongly.
        let c = conv("||a.example^$redirect=noop.js\n||b.example^$domain=a.com|~b.a.com\n||c.example^$domain=*.com\n/ads[0-9]+/\nad\n||ünï.example^\n||d.example^$~script");
        assert!(c.net.is_empty() && c.net_exc.is_empty(), "{:?}", c.net);
    }

    #[test]
    fn cosmetic() {
        let c = conv("##.ad-banner\nexample.com,foo.org##.sponsored\n~example.com##.promo\nexample.com#@#.ad-banner\nexample.com##div:has-text(Ad)\nexample.com#?#.x:-abp-has(.y)\nexample.com##+js(nobab)\nexample.com##.a:has(.b)\nexample.com##");
        assert_eq!(c.css_generic, vec![".ad-banner".to_string()]);
        // One document-load rule per site, then the exclusion-only rule.
        assert_eq!(c.css_specific.len(), 3);
        let s = &c.css_specific[0];
        assert_eq!(s["action"], json!({"type": "css-display-none", "selector": ".sponsored"}));
        assert_eq!(s["trigger"]["resource-type"], json!(["document"]));
        assert!(s["trigger"].get("if-domain").is_none());
        assert_eq!(c.css_specific[1]["action"]["selector"], ".sponsored");
        assert!(re(&c.css_specific[1]).is_match("https://foo.org/"));
        assert_eq!(c.css_specific[2]["trigger"]["unless-domain"], json!(["*example.com"]));
        assert!(c.net.is_empty() && c.net_exc.is_empty());
    }

    #[test]
    fn cosmetic_on_document_load() {
        let c = conv("example.com,Foo.ORG##.sponsored\nbad(host.com,ok-site.net##.x\n,##.nowhere");
        // Each site gets a rule that fires only when a document from that site (or a subdomain) loads.
        let r = re(&c.css_specific[0]);
        assert!(r.is_match("https://example.com/"));
        assert!(r.is_match("https://www.example.com/a/b?c=d"));
        assert!(r.is_match("http://m.news.example.com:8080/"));
        assert!(!r.is_match("https://notexample.com/"));
        assert!(!r.is_match("https://example.com.evil.net/"));
        assert!(!r.is_match("https://evil.net/?u=example.com/"));
        assert!(!r.is_match("https://evil.net/example.com/"));
        assert!(re(&c.css_specific[1]).is_match("https://FOO.org/".to_lowercase().as_str()));
        // A host with anything but letters, digits and `.-_` is dropped (it can't be a real host and
        // would change what the filter means); its sibling stays. No site at all makes a generic filter.
        assert_eq!(c.css_specific.len(), 3);
        assert!(re(&c.css_specific[2]).is_match("https://ok-site.net/"));
        assert_eq!(c.css_generic, vec![".nowhere".to_string()]);
        assert_eq!(host_filter("a.b-c_d.com").unwrap(), "^[^:]+://+([^:/]+\\.)?a\\.b-c_d\\.com[:/]");
        assert!(host_filter("").is_none() && host_filter("a b.com").is_none() && host_filter("a.com/x").is_none() && host_filter("a(b).com").is_none());
    }

    #[test]
    fn cosmetic_exceptions_still_apply() {
        // The site exception is a `.*` rule listed after the hiding rules; both fire for the same
        // document load, so the exception wins there.
        let c = conv("news.example##.promo\n@@||news.example^$elemhide");
        assert_eq!(c.css_specific.len(), 1);
        assert_eq!(c.css_exc.len(), 1);
        assert_eq!(c.css_exc[0]["trigger"]["if-domain"], json!(["*news.example"]));
        assert_eq!(c.css_exc[0]["action"]["type"], "ignore-previous-rules");
        assert!(re(&c.css_specific[0]).is_match("https://news.example/story"));
    }

    #[test]
    fn junk_lines() {
        let junk = "[Adblock Plus 2.0]\n! Title: test\n!\n\n   \n@@\n|\n||\n||^\n|||\n$\n$$$\n@@$document\n@@||$document\n##\n#@#\n||a.com|\n|https://|\n||a.com^$domain=\n||a.com^$,\n\u{feff}\n\u{1F600}##.x\n/\n//\n";
        let c = conv(junk);
        for r in c.net.iter().chain(&c.net_exc).chain(&c.css_specific).chain(&c.css_exc) {
            re(r); // every emitted filter is a valid regex
        }
        assert!(c.net_exc.is_empty() && c.css_exc.is_empty());
    }

    #[test]
    fn bundled_lists_compile() {
        // Every url-filter the bundled lists produce must be a valid regex (WebKit rejects the
        // whole list otherwise). regex-lite is close enough to WebKit's subset for a smoke test.
        let mut c = Converted::default();
        for l in [include_str!("../assets/easylist.txt"), include_str!("../assets/easyprivacy.txt"), include_str!("../assets/peterlowe.txt"), include_str!("../assets/hush_extra.txt")] {
            convert(l, &mut c);
        }
        assert!(c.net.len() > 10_000);
        assert!(c.css_specific.len() > 5_000);
        for r in c.net.iter().chain(&c.net_exc).chain(&c.css_specific).chain(&c.css_exc) {
            re(r);
        }
    }

    #[test]
    fn regex_more() {
        assert_eq!(pattern_to_regex("|https://ads.").unwrap(), "^https://ads\\.");
        assert_eq!(pattern_to_regex("/ad.js|").unwrap(), "/ad\\.js$");
        assert_eq!(pattern_to_regex("||a.com^*/ad^x").unwrap(), "^[^:]+://+([^:/]+\\.)?a\\.com[:/].*/ad[^-.%a-zA-Z0-9_]x");
        assert_eq!(pattern_to_regex("*/banner/*").unwrap(), "/banner/.*");
        assert!(pattern_to_regex("||").is_none());
        assert!(pattern_to_regex("|").is_none());
        assert!(pattern_to_regex("a|b|c|d").is_none());
        assert!(pattern_to_regex("||a b.com^").is_none());
    }

    #[test]
    fn domain_lists() {
        assert_eq!(domains("A.com|b.org").unwrap(), (vec!["*a.com".into(), "*b.org".into()], vec![]));
        assert_eq!(domains("~a.com,~b.org").unwrap(), (vec![], vec!["*a.com".into(), "*b.org".into()]));
        assert!(domains("a.com|~b.com").is_none());
        assert!(domains("*.a.com").is_none());
        assert_eq!(domains("").unwrap(), (vec![], vec![]));
    }

    #[test]
    fn keep_list_more() {
        let keep = vec!["wikipedia.org".to_string()];
        assert!(is_kept("WWW.Wikipedia.org", &keep));
        assert!(is_kept("en.m.wikipedia.org", &keep));
        assert!(!is_kept("wikipedia.org.evil.com", &keep));
        assert!(!is_kept("fakewikipedia.org", &keep));
        assert!(!is_kept("wikipedia.org", &[]));
    }

    #[test]
    fn fingerprints() {
        let f = |p: &[&[u8]]| fingerprint(p);
        assert_eq!(f(&[b"easylist v1"]), f(&[b"easylist v1"]));
        assert_ne!(f(&[b"easylist v1"]), f(&[b"easylist v2"]));
        assert_ne!(f(&[b"ab", b"c"]), f(&[b"a", b"bc"]), "where a part ends matters");
        assert_ne!(f(&[b"12345678", b"x"]), f(&[b"12345678x"]));
        assert_ne!(f(&[b"aaaaaaaa"]), f(&[b"aaaaaaab"]), "a change inside a word");
        assert_ne!(f(&[b""]), f(&[]));
    }

    #[test]
    fn list_ids_name_their_content() {
        let a = Plan::new(vec!["b.com".into(), "a.com".into(), "a.com".into()], true);
        let b = Plan::new(vec!["a.com".into(), "b.com".into()], true);
        assert_eq!(a.allow, vec!["a.com".to_string(), "b.com".to_string()]);
        // Entries WebKit would refuse are dropped (a refused entry fails the whole list); case is folded.
        let odd = Plan::new(vec!["[::1]".into(), "".into(), "Example.COM".into(), "münchen.de".into(), "host:8080".into(), "ok-site.org".into()], false);
        assert_eq!(odd.allow, vec!["example.com".to_string(), "ok-site.org".to_string()]);
        assert_eq!(a.id("ads"), b.id("ads"), "the same allowlist in another order is the same list");
        assert_ne!(a.id("ads"), Plan::new(vec!["a.com".into()], true).id("ads"));
        assert_ne!(a.id("ads"), Plan::new(vec![], true).id("ads"));
        assert_ne!(a.id("ads"), a.id("privacy"));
        assert!(a.id("ads").starts_with(&format!("hush-ads-v{LIST_VERSION}-")), "{}", a.id("ads"));
        assert_eq!(a.names, ["ads", "privacy", "cosmetic", "google"]);
        assert_eq!(Plan::new(vec![], false).names, ["ads", "privacy", "cosmetic"]);
        assert!(a.is_list(&a.id("ads"), "ads"));
        assert!(a.is_list(&format!("{}-1", a.id("ads")), "ads"));
        assert!(!a.is_list(&a.id("ads"), "privacy"));
        // The allowlist is part of the content: an id only ever names one list.
        let allowed = build_lists(&["a.com".into()], &["google"]);
        assert_eq!(allowed[0].1.len(), google_rules().len() + 1);
    }

    #[test]
    fn build_only_what_is_asked() {
        assert!(build_lists(&[], &[]).is_empty());
        let g = build_lists(&[], &["google"]);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].0, "google");
        let c = build_lists(&["x.org".into()], &["cosmetic"]);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].0, "cosmetic");
        let last = c[0].1.last().unwrap();
        assert_eq!(last["trigger"]["if-domain"], json!(["*x.org"]));
        assert_eq!(last["action"]["type"], "ignore-previous-rules");
        // A list comes out the same whatever else is built with it.
        let all = build_lists(&[], &["ads", "privacy", "cosmetic"]);
        let privacy_only = build_lists(&[], &["privacy"]);
        assert_eq!(all[1].1, privacy_only[0].1);
        assert_eq!(all[2].1, build_lists(&[], &["cosmetic"])[0].1);
    }

    #[test]
    fn stale_lists() {
        let gen = "v5-0123456789";
        let id = |name: &str, variant: &str| format!("hush-{name}-{gen}-{variant}");
        let keep: HashSet<String> = [id("ads", "aaaa"), id("privacy", "aaaa"), format!("{}-0", id("cosmetic", "aaaa"))].into();
        let avail: Vec<String> = vec![
            "hush-ads-55af24e60edf228c".into(),        // before the ids named their content
            "hush-ads-55af24e60edf228c-1".into(),
            "hush-ads-v4-0123456789-aaaa".into(),       // older converter
            "hush-ads-v5-ffffffffff-aaaa".into(),       // other bundled lists
            id("ads", "aaaa"),                          // in use
            id("privacy", "aaaa"),
            id("google", "aaaa"),                       // current, not attached this run: stays
            format!("{}-0", id("cosmetic", "aaaa")),    // piece of a split list, attached
            format!("{}-1", id("cosmetic", "aaaa")),    // piece left over from an earlier run
            id("ads", "bbbb"),                          // another allowlist
            id("ads", "cccc"),
            "some-other-list".into(),
            "hushed".into(),
        ];
        let mut stale = stale_ids(&avail, gen, "aaaa", &keep);
        stale.sort();
        let mut want = vec![
            "hush-ads-55af24e60edf228c".to_string(),
            "hush-ads-55af24e60edf228c-1".into(),
            "hush-ads-v4-0123456789-aaaa".into(),
            "hush-ads-v5-ffffffffff-aaaa".into(),
            format!("{}-1", id("cosmetic", "aaaa")),
        ];
        want.sort();
        assert_eq!(stale, want);
        // More allowlists than MAX_VARIANTS: this run's stays, the rest are cut in id order.
        let many: Vec<String> = ["aaaa", "bbbb", "cccc", "dddd", "eeee"].iter().map(|v| id("ads", v)).collect();
        let mut stale = stale_ids(&many, gen, "dddd", &HashSet::new());
        stale.sort();
        assert_eq!(stale, vec![id("ads", "cccc"), id("ads", "eeee")]);
        assert!(stale_ids(&many[..3], gen, "aaaa", &HashSet::new()).is_empty());
        assert!(stale_ids(&[], gen, "aaaa", &HashSet::new()).is_empty());
    }

    #[test]
    fn reload_after_attach() {
        assert_eq!(reload_scope(false, false), Reload::Nothing, "launch: nothing has loaded yet");
        assert_eq!(reload_scope(false, true), Reload::Nothing);
        assert_eq!(reload_scope(true, true), Reload::Front, "a setting changed");
        assert_eq!(reload_scope(true, false), Reload::All, "pages loaded while there were no rules");
    }
}
