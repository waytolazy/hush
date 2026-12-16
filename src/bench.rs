//! Dev-only page-load timer. `HUSH_BENCH="<url> <url> ..."` opens each URL in a new tab once the
//! blocker is ready, prints one `bench:` line per page, then quits. Does nothing unless set.
//! `HUSH_BENCH_ROUNDS=n` repeats the list (round 1 = cold HTTP cache, later rounds = warm).
use std::cell::RefCell;
use std::sync::OnceLock;
use std::time::Instant;

use block2::RcBlock;
use objc2::runtime::AnyObject;
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use objc2_foundation::{NSError, NSString, NSTimer};
use objc2_web_kit::WKWebView;

static START: OnceLock<Instant> = OnceLock::new();

struct Run { wv: usize, url: String, round: usize, t0: Instant, commit: Option<f64>, seq: usize }

#[derive(Default)]
struct State { queue: Vec<(usize, String)>, cur: Option<Run>, seq: usize }

thread_local! { static S: RefCell<State> = RefCell::new(State::default()); }

fn ms(since: Instant) -> f64 { since.elapsed().as_secs_f64() * 1000.0 }

pub fn mark_start() { START.get_or_init(Instant::now); }

fn enabled() -> Option<String> { std::env::var("HUSH_BENCH").ok().filter(|s| !s.trim().is_empty()) }

/// Called once the blocker is attached and the session restored.
pub fn start() {
    let Some(list) = enabled() else { return };
    let rounds: usize = std::env::var("HUSH_BENCH_ROUNDS").ok().and_then(|r| r.parse().ok()).unwrap_or(1);
    eprintln!("bench: ready_ms={:.0}", START.get().map(|s| ms(*s)).unwrap_or(0.0));
    let urls: Vec<String> = list.split_whitespace().map(str::to_string).collect();
    S.with(|s| s.borrow_mut().queue = (1..=rounds).flat_map(|r| urls.iter().map(move |u| (r, u.clone()))).rev().collect());
    next();
}

fn next() {
    let item = S.with(|s| s.borrow_mut().queue.pop());
    let Some((round, url)) = item else {
        eprintln!("bench: done total_ms={:.0}", START.get().map(|s| ms(*s)).unwrap_or(0.0));
        NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).terminate(None);
        return;
    };
    let Some(w) = crate::app::front_window() else { eprintln!("bench: no window"); return };
    let t0 = Instant::now();
    w.open_in_new_tab(&url, true);
    let Some(wv) = w.active_webview() else { eprintln!("bench: no webview"); return };
    let seq = S.with(|s| {
        let mut s = s.borrow_mut();
        s.seq += 1;
        s.cur = Some(Run { wv: &*wv as *const WKWebView as usize, url, round, t0, commit: None, seq: s.seq });
        s.seq
    });
    // A page that never finishes (long-poll, hung request) still moves the run along.
    let timeout = RcBlock::new(move |_t: std::ptr::NonNull<NSTimer>| {
        let stale = S.with(|s| s.borrow().cur.as_ref().map(|c| c.seq) == Some(seq));
        if stale { finish(None, "timeout"); }
    });
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(20.0, false, &timeout) };
}

fn is_cur(wv: &WKWebView) -> bool {
    S.with(|s| s.borrow().cur.as_ref().map(|c| c.wv) == Some(wv as *const WKWebView as usize))
}

pub fn on_commit(wv: &WKWebView) {
    if !is_cur(wv) { return; }
    S.with(|s| if let Some(c) = s.borrow_mut().cur.as_mut() { c.commit.get_or_insert(ms(c.t0)); });
}

pub fn on_fail(wv: &WKWebView, err: &NSError) {
    if is_cur(wv) { eprintln!("bench: fail err={:?}", err.localizedDescription().to_string()); }
}

pub fn on_finish(wv: &WKWebView) {
    if !is_cur(wv) { return; }
    finish(Some(wv), "ok");
}

fn finish(wv: Option<&WKWebView>, status: &'static str) {
    let Some(c) = S.with(|s| s.borrow_mut().cur.take()) else { return };
    let line = format!("bench: round={} url={} status={status} commit_ms={:.0} finish_ms={:.0}",
        c.round, c.url, c.commit.unwrap_or(-1.0), ms(c.t0));
    let Some(wv) = wv else { eprintln!("{line}"); return next() };
    // The page's own Navigation Timing: network vs. render split, counted from its navigationStart.
    let js = NSString::from_str("(()=>{const n=performance.getEntriesByType('navigation')[0]||{};\
        return JSON.stringify({ttfb:Math.round(n.responseStart||-1),dcl:Math.round(n.domContentLoadedEventEnd||-1),\
        load:Math.round(n.loadEventEnd||-1),res:performance.getEntriesByType('resource').length})})()");
    let done = RcBlock::new(move |r: *mut AnyObject, _e: *mut NSError| {
        let perf = unsafe { r.as_ref() }.and_then(|o| o.downcast_ref::<NSString>().map(|s| s.to_string())).unwrap_or_default();
        eprintln!("{line} perf={perf}");
        let go = RcBlock::new(|_t: std::ptr::NonNull<NSTimer>| next());
        unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.3, false, &go) };
    });
    unsafe { wv.evaluateJavaScript_completionHandler(&js, Some(&done)) };
}
