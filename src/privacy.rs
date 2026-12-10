//! Built-in tracker/ad blocking (EasyList + EasyPrivacy + Peter Lowe, converted to WebKit
//! content rule lists), per-site allowlist, and HTTPS-upgrade bookkeeping.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{msg_send, sel, ClassType, Message};
use objc2_foundation::MainThreadMarker;
use objc2_foundation::{NSArray, NSError, NSString};
use objc2_web_kit::{
    WKContentRuleList, WKContentRuleListStore, WKPreferences, WKUserContentController, WKWebsiteDataRecord, WKWebsiteDataStore,
};
use serde_json::{json, Value};

use crate::store;

/// Bump when the bundled lists or the converter change.
const LIST_VERSION: u32 = 4;
const CHUNK: usize = 4000;

thread_local! {
    static HTTP_HOSTS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static ACTIVE: RefCell<Vec<Retained<WKContentRuleList>>> = const { RefCell::new(Vec::new()) };
    static COMPILING: RefCell<bool> = const { RefCell::new(false) };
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
    let mut trigger = serde_json::Map::new();
    trigger.insert("url-filter".into(), json!(".*"));
    if !inc.is_empty() { trigger.insert("if-domain".into(), json!(inc)); }
    if !exc.is_empty() { trigger.insert("unless-domain".into(), json!(exc)); }
    out.css_specific.push(json!({"trigger": Value::Object(trigger), "action": {"type": "css-display-none", "selector": sel}}));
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

/// Build the rule sets, each kept under WebKit's per-list limit.
fn build_lists(allow: &[String]) -> Vec<(String, Vec<Value>)> {
    let mut ep = Converted { net: vec![], net_exc: vec![], css_generic: vec![], css_specific: vec![], css_exc: vec![] };
    convert(include_str!("../assets/easyprivacy.txt"), &mut ep);
    convert(include_str!("../assets/hush_extra.txt"), &mut ep);
    let mut el = Converted { net: vec![], net_exc: vec![], css_generic: vec![], css_specific: vec![], css_exc: vec![] };
    convert(include_str!("../assets/easylist.txt"), &mut el);
    convert(include_str!("../assets/peterlowe.txt"), &mut el);

    let allow_rules: Vec<Value> = allow
        .iter()
        .map(|h| json!({"trigger": {"url-filter": ".*", "if-domain": [format!("*{h}")]}, "action": {"type": "ignore-previous-rules"}}))
        .collect();

    let mut css: Vec<Value> = vec![];
    // Generic (every-site) cosmetic filters are skipped: thousands of selectors on every page
    // slow down layout and break sites. Network blocking does the real work.
    if std::env::var("HUSH_GENERIC_CSS").is_ok() {
        for chunk in el.css_generic.chunks(500) {
            css.push(json!({"trigger": {"url-filter": ".*"}, "action": {"type": "css-display-none", "selector": chunk.join(", ")}}));
        }
    }
    css.extend(el.css_specific);
    css.extend(el.css_exc);
    css.extend(allow_rules.iter().cloned());

    let mut seen = HashSet::new();
    el.net.retain(|r| seen.insert(r.to_string()));
    ep.net.retain(|r| seen.insert(r.to_string()));
    let mut a = el.net;
    a.extend(el.net_exc);
    a.extend(allow_rules.iter().cloned());
    let mut b = ep.net;
    b.extend(ep.net_exc);
    b.extend(ep.css_specific);
    b.extend(allow_rules.iter().cloned());
    let mut lists = vec![("ads".into(), a), ("privacy".into(), b), ("cosmetic".into(), css)];
    if store::settings().block_google_ads {
        let mut g = google_rules();
        g.extend(allow_rules);
        lists.push(("google".into(), g));
    }
    lists
}

fn hash_state(allow: &[String]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in format!("{LIST_VERSION}|{}|g{}", allow.join(","), store::settings().block_google_ads).bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn meta_path() -> std::path::PathBuf {
    store::profile_dir().join("blocker.json")
}

// ---------------- WebKit glue ----------------

fn rule_store() -> Retained<WKContentRuleListStore> {
    unsafe { WKContentRuleListStore::defaultStore(MainThreadMarker::new().unwrap()) }.expect("content rule store")
}

fn apply(ucc: &WKUserContentController, lists: Vec<Retained<WKContentRuleList>>) {
    unsafe {
        ucc.removeAllContentRuleLists();
        for l in &lists {
            ucc.addContentRuleList(l);
        }
    }
    ACTIVE.with(|a| *a.borrow_mut() = lists);
    set_ready();
}

/// Attach the blocker to `ucc`, compiling the lists only when they changed.
pub fn install(ucc: &WKUserContentController) {
    let allow = store::settings().blocker_allowlist;
    let hash = hash_state(&allow);
    let meta: Option<Value> = std::fs::read(meta_path()).ok().and_then(|b| serde_json::from_slice(&b).ok());
    let ids: Vec<String> = meta
        .as_ref()
        .filter(|m| m["hash"] == hash)
        .and_then(|m| m["ids"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()))
        .unwrap_or_default();
    let ucc = ucc.retain();
    if ids.is_empty() {
        compile_all(ucc, allow, hash);
        return;
    }
    // Look up the cached compiled lists.
    let found: Rc<RefCell<Vec<Option<Retained<WKContentRuleList>>>>> = Rc::new(RefCell::new(vec![]));
    let total = ids.len();
    for id in ids {
        let found = found.clone();
        let ucc = ucc.clone();
        let allow = allow.clone();
        let hash = hash.clone();
        let block = RcBlock::new(move |list: *mut WKContentRuleList, _e: *mut NSError| {
            let l = unsafe { list.as_ref() }.map(|l| l.retain());
            found.borrow_mut().push(l);
            if found.borrow().len() == total {
                let all: Vec<_> = found.borrow_mut().drain(..).collect();
                if all.iter().all(|l| l.is_some()) {
                    apply(&ucc, all.into_iter().flatten().collect());
                } else {
                    compile_all(ucc.clone(), allow.clone(), hash.clone());
                }
            }
        });
        unsafe { rule_store().lookUpContentRuleListForIdentifier_completionHandler(Some(&NSString::from_str(&id)), Some(&block)) };
    }
}

struct Job {
    ucc: Retained<WKUserContentController>,
    hash: String,
    pending: usize,
    lists: Vec<(String, Retained<WKContentRuleList>)>,
}

fn compile_all(ucc: Retained<WKUserContentController>, allow: Vec<String>, hash: String) {
    if COMPILING.with(|c| std::mem::replace(&mut *c.borrow_mut(), true)) {
        // A compile is running; it will be followed by another install() when needed.
        let ucc2 = ucc.clone();
        let again = RcBlock::new(move |_t: std::ptr::NonNull<objc2_foundation::NSTimer>| install(&ucc2));
        unsafe { objc2_foundation::NSTimer::scheduledTimerWithTimeInterval_repeats_block(2.0, false, &again) };
        return;
    }
    let sets = build_lists(&allow);
    let job = Rc::new(RefCell::new(Job { ucc, hash: hash.clone(), pending: 0, lists: vec![] }));
    for (name, rules) in sets {
        let id = format!("hush-{name}-{hash}");
        compile(job.clone(), id, rules, true);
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
        let done = {
            let mut j = job2.borrow_mut();
            j.pending -= 1;
            j.pending == 0
        };
        if done {
            finish(&job2);
        }
    });
    unsafe {
        rule_store().compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
            Some(&NSString::from_str(&id)), Some(&NSString::from_str(&json)), Some(&block));
    }
}

fn finish(job: &Rc<RefCell<Job>>) {
    let j = job.borrow();
    let ids: Vec<&str> = j.lists.iter().map(|(id, _)| id.as_str()).collect();
    std::fs::write(meta_path(), serde_json::to_vec(&json!({"hash": j.hash, "ids": ids})).unwrap_or_default()).ok();
    apply(&j.ucc, j.lists.iter().map(|(_, l)| l.clone()).collect());
    COMPILING.with(|c| *c.borrow_mut() = false);
    // Remove stale compiled lists from older versions/allowlists.
    let keep: HashSet<String> = j.lists.iter().map(|(id, _)| id.clone()).collect();
    let block = RcBlock::new(move |ids: *mut objc2_foundation::NSArray<NSString>| {
        let Some(ids) = (unsafe { ids.as_ref() }) else { return };
        for id in ids.iter() {
            if !keep.contains(&id.to_string()) {
                let noop = RcBlock::new(|_e: *mut NSError| {});
                unsafe { rule_store().removeContentRuleListForIdentifier_completionHandler(Some(&id), Some(&noop)) };
            }
        }
    });
    unsafe { rule_store().getAvailableContentRuleListIdentifiers(Some(&block)) };
    // Reload the front tab so the new rules apply.
    if let Some(w) = crate::app::front_window() {
        if let Some(wv) = w.active_webview() {
            if !w.active_tab().map(|t| t.is_newtab()).unwrap_or(true) {
                unsafe { wv.reload() };
            }
        }
    }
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
        let lists = build_lists(&[]);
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
        assert_eq!(c.css_specific.len(), 2);
        let s = &c.css_specific[0];
        assert_eq!(s["action"], json!({"type": "css-display-none", "selector": ".sponsored"}));
        assert_eq!(s["trigger"]["if-domain"], json!(["*example.com", "*foo.org"]));
        assert_eq!(c.css_specific[1]["trigger"]["unless-domain"], json!(["*example.com"]));
        assert!(c.net.is_empty() && c.net_exc.is_empty());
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
        for r in c.net.iter().chain(&c.net_exc) {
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
}
