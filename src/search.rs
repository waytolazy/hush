//! Private web search at `hush://search?q=…`.
//!
//! Results come from DuckDuckGo Lite, fetched by Hush itself in a throwaway session: no cookies,
//! no cache, no JavaScript, no web view. DuckDuckGo sees an IP address and the query, nothing
//! else. Results are shown on a local black page with DuckDuckGo's click-tracking redirects
//! removed and tracking parameters stripped. `hush://` pages are never written to history.

use std::cell::RefCell;
use std::collections::HashSet;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::Message;
use objc2_foundation::{
    ns_string, NSData, NSDictionary, NSError, NSHTTPCookieAcceptPolicy, NSHTTPURLResponse, NSOperationQueue, NSString,
    NSURLResponse, NSURLSession, NSURLSessionConfiguration, NSURL,
};
use objc2_web_kit::WKURLSchemeTask;
use url::Url;

const MAX_QUERY: usize = 500;

thread_local! {
    static SESSION: RefCell<Option<Retained<NSURLSession>>> = const { RefCell::new(None) };
    /// Scheme tasks WebKit has stopped (tab closed, navigated away). Answering one raises an
    /// Objective-C exception, so a late result for it is dropped.
    static STOPPED: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
}

type Task = ProtocolObject<dyn WKURLSchemeTask>;

#[derive(Debug, PartialEq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

/// The query of a `hush://search?q=…` URL.
pub fn query_of(u: &str) -> Option<String> {
    if !u.starts_with("hush://search") {
        return None;
    }
    let url = Url::parse(u).ok()?;
    let q = url.query_pairs().find(|(k, _)| k == "q").map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    Some(q)
}

pub fn stopped(task: &Task) {
    STOPPED.with(|s| s.borrow_mut().insert(task as *const Task as usize));
}

fn session() -> Retained<NSURLSession> {
    SESSION.with(|s| {
        s.borrow_mut()
            .get_or_insert_with(|| unsafe {
                let cfg = NSURLSessionConfiguration::ephemeralSessionConfiguration();
                cfg.setTimeoutIntervalForRequest(10.0);
                cfg.setHTTPShouldSetCookies(false);
                cfg.setHTTPCookieAcceptPolicy(NSHTTPCookieAcceptPolicy::Never);
                cfg.setHTTPCookieStorage(None);
                cfg.setURLCache(None);
                // Same user agent as the web views (Safari's), so the request doesn't single Hush out.
                let ua = format!(
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) {}",
                    crate::app::safari_ua_suffix()
                );
                let headers = NSDictionary::from_retained_objects(&[ns_string!("User-Agent")], &[NSString::from_str(&ua)]);
                cfg.setHTTPAdditionalHeaders(Some(&*(&*headers as *const NSDictionary<NSString, NSString>
                    as *const NSDictionary<objc2::runtime::AnyObject, objc2::runtime::AnyObject>)));
                NSURLSession::sessionWithConfiguration_delegate_delegateQueue(&cfg, None, Some(&NSOperationQueue::mainQueue()))
            })
            .clone()
    })
}

/// Answer a `hush://search` scheme task. The page arrives when DuckDuckGo replies.
pub fn start(task: &Task, page_url: &NSURL, q: String) {
    if q.is_empty() {
        return crate::app::respond(task, page_url, &page("", "<p class=msg>Type something to search.</p>"));
    }
    if q.chars().count() > MAX_QUERY {
        return crate::app::respond(task, page_url, &page(&q, "<p class=msg>That search is too long.</p>"));
    }
    let enc: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect();
    // kl=wt-wt: no region, so results don't reveal a country setting.
    let Some(ddg) = NSURL::URLWithString(&NSString::from_str(&format!("https://lite.duckduckgo.com/lite/?q={enc}&kl=wt-wt")))
    else {
        return;
    };
    let task = task.retain();
    let page_url = page_url.retain();
    let block = RcBlock::new(move |data: *mut NSData, resp: *mut NSURLResponse, _err: *mut NSError| {
        let key = &*task as *const Task as usize;
        if STOPPED.with(|s| s.borrow_mut().remove(&key)) {
            return;
        }
        let status = unsafe { resp.as_ref() }
            .and_then(|r| r.downcast_ref::<NSHTTPURLResponse>())
            .map(|r| r.statusCode())
            .unwrap_or(0);
        let body = unsafe { data.as_ref() }.map(|d| String::from_utf8_lossy(&d.to_vec()).into_owned());
        let html = match body {
            Some(b) if status == 200 => {
                let hits = parse(&b);
                if hits.is_empty() {
                    page(&q, "<p class=msg>No results.</p>")
                } else {
                    page(&q, &render(&hits))
                }
            }
            // 202/403: DuckDuckGo's bot check flagged this IP (often after many quick searches).
            // Never try to get around it; offer the normal site instead, one explicit click away.
            Some(_) if status == 202 || status == 403 => page(&q, &format!(
                "<p class=msg>DuckDuckGo is limiting private searches from your network right now. \
                 It usually clears in a few minutes.</p>\
                 <p><a class=btn href=\"https://duckduckgo.com/?q={}\" rel=\"noreferrer\">Search on duckduckgo.com instead</a></p>",
                esc(&enc)
            )),
            _ => page(&q, "<p class=msg>Couldn't reach the search service. Check your connection and try again.</p>"),
        };
        crate::app::respond(&task, &page_url, &html);
    });
    let dt = unsafe { session().dataTaskWithURL_completionHandler(&ddg, &block) };
    dt.resume();
}

/// Results from a DuckDuckGo Lite page. Ads (which don't use the `/l/?uddg=` redirect) are dropped.
pub fn parse(html: &str) -> Vec<Hit> {
    const LINK: &str = "class='result-link'>";
    const SNIP: &str = "class='result-snippet'>";
    let starts: Vec<usize> = html.match_indices(LINK).map(|(i, _)| i).collect();
    let mut out = Vec::new();
    for (n, &i) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(html.len());
        let Some(href_at) = html[..i].rfind("href=\"") else { continue };
        let href_rest = &html[href_at + 6..i];
        let Some(href) = href_rest.split('"').next() else { continue };
        let Some(url) = clean_url(&decode(href)) else { continue };
        let after = &html[i + LINK.len()..end];
        let title = text(after.split("</a>").next().unwrap_or(""));
        let snippet = after
            .find(SNIP)
            .map(|s| text(after[s + SNIP.len()..].split("</td>").next().unwrap_or("")))
            .unwrap_or_default();
        out.push(Hit { title: if title.is_empty() { url.clone() } else { title }, url, snippet });
    }
    out
}

/// Unwrap DuckDuckGo's `/l/?uddg=` redirect, strip tracking parameters, and allow only
/// http(s) links, so no `javascript:` or `data:` URL can reach the page.
pub fn clean_url(href: &str) -> Option<String> {
    let abs = if href.starts_with("//") { format!("https:{href}") } else { href.to_string() };
    let u = Url::parse(&abs).ok()?;
    let target = if u.host_str().is_some_and(|h| h.ends_with("duckduckgo.com")) {
        if u.path() != "/l/" {
            return None; // ads and other DuckDuckGo links
        }
        let t = u.query_pairs().find(|(k, _)| k == "uddg")?.1.into_owned();
        Url::parse(&t).ok()?
    } else {
        u
    };
    if !matches!(target.scheme(), "http" | "https") {
        return None;
    }
    let s = target.to_string();
    Some(crate::urlutil::strip_tracking(&s).unwrap_or(s))
}

/// Visible text of an HTML fragment: tags removed, entities decoded, whitespace collapsed.
fn text(fragment: &str) -> String {
    let mut plain = String::with_capacity(fragment.len());
    let mut in_tag = false;
    for c in fragment.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => plain.push(c),
            _ => {}
        }
    }
    decode(&plain).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..semi];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ => ent
                .strip_prefix("#x")
                .or_else(|| ent.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn render(hits: &[Hit]) -> String {
    hits.iter()
        .map(|h| {
            let shown = h.url.split_once("://").map(|x| x.1).unwrap_or(&h.url).trim_end_matches('/');
            format!(
                "<article><a href=\"{u}\" rel=\"noreferrer\"><span class=host>{d}</span><h2>{t}</h2></a><p>{s}</p></article>",
                u = esc(&h.url),
                d = esc(shown),
                t = esc(&h.title),
                s = esc(&h.snippet),
            )
        })
        .collect()
}

pub fn page(q: &str, results: &str) -> String {
    let title = if q.is_empty() { "Search".to_string() } else { format!("{} - Search", esc(q)) };
    format!(
        r#"<!doctype html><html lang=en><head><meta charset=utf-8>
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; form-action hush:; base-uri 'none'">
<meta name=referrer content=no-referrer><meta name=color-scheme content=dark><title>{title}</title><style>
html,body{{margin:0;background:#000;color:#ddd;font:15px/1.5 -apple-system,sans-serif}}
main{{max-width:680px;margin:0 auto;padding:20px 20px 60px}}
input{{width:100%;box-sizing:border-box;padding:11px 16px;font:inherit;font-size:16px;background:#000;color:#f2f2f2;border:1px solid #2a2a2a;border-radius:999px;outline:none}}
input:focus{{border-color:#4a4a4a}}
section{{margin-top:22px}} article{{padding:12px 0}}
article a{{text-decoration:none;display:block}}
.host{{color:#6f6f6f;font-size:12.5px;word-break:break-all}}
h2{{margin:2px 0 3px;font-size:17px;font-weight:500;color:#8ea6ff}}
article a:visited h2{{color:#b48eff}} article a:hover h2{{text-decoration:underline}}
article p{{margin:0;color:#9a9a9a;font-size:14px}}
.msg{{color:#8a8a8a}}
.btn{{display:inline-block;margin-top:4px;padding:8px 14px;border:1px solid #3a3a3a;border-radius:8px;color:#8ea6ff;text-decoration:none}} .note{{margin-top:26px;color:#4f4f4f;font-size:12px}}
</style></head><body><main>
<form action="hush://search" method=get autocomplete=off><input name=q value="{q}" placeholder="Search privately" aria-label=Search spellcheck=false></form>
<section>{results}</section>
<p class=note>Private search: no cookies, no history, no tracking links. Results by DuckDuckGo.</p>
</main></body></html>"#,
        q = esc(q),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_round_trip() {
        let u = crate::urlutil::private_search_url("c++ & rust");
        assert_eq!(u, "hush://search?q=c%2B%2B+%26+rust");
        assert_eq!(query_of(&u).as_deref(), Some("c++ & rust"));
        assert_eq!(query_of("hush://newtab"), None);
        assert_eq!(query_of("hush://search").as_deref(), Some(""));
    }

    #[test]
    fn cleans_links() {
        assert_eq!(
            clean_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fa.com%2Fx%3Futm_source%3Dddg%26id%3D1&rut=abc").as_deref(),
            Some("https://a.com/x?id=1")
        );
        assert_eq!(clean_url("https://duckduckgo.com/y.js?ad_provider=bing"), None);
        assert_eq!(clean_url("//duckduckgo.com/l/?uddg=javascript%3Aalert(1)"), None);
        assert_eq!(clean_url("javascript:alert(1)"), None);
        assert_eq!(clean_url("https://b.org/").as_deref(), Some("https://b.org/"));
    }

    #[test]
    fn parses_lite_results() {
        let html = r#"<tr><td><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust%2Dlang.org%2F&amp;rut=9a" class='result-link'>Rust <b>Programming</b> Language</a></td></tr>
<tr><td class='result-snippet'>A language empowering &#x27;everyone&#x27; &amp; more.</td></tr>
<tr><td><a rel="nofollow" href="https://duckduckgo.com/y.js?ad=1" class='result-link'>Ad</a></td></tr>
<tr><td class='result-snippet'>Buy now</td></tr>"#;
        assert_eq!(
            parse(html),
            vec![Hit {
                title: "Rust Programming Language".into(),
                url: "https://rust-lang.org/".into(),
                snippet: "A language empowering 'everyone' & more.".into(),
            }]
        );
    }

    #[test]
    fn page_escapes_query() {
        let p = page("\"><script>x</script>", "");
        assert!(p.contains("value=\"&quot;&gt;&lt;script&gt;x&lt;/script&gt;\""));
        assert!(!p.contains("<script>x"));
    }
}
