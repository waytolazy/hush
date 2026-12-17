//! Address-bar input handling and privacy URL rewrites. Pure Rust, unit tested.

use url::Url;

pub const SEARCH: &str = "https://duckduckgo.com/?q=";
/// Hush's own private search page (see `search.rs`). Opt-in: type `!p <words>` in the bar.
pub const PRIVATE_SEARCH: &str = "hush://search?q=";
const PRIVATE_PREFIX: &str = "!p ";

pub fn private_search_url(q: &str) -> String {
    let enc: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect();
    format!("{PRIVATE_SEARCH}{enc}")
}
pub const NEWTAB: &str = "hush://newtab";

pub fn search_url(q: &str) -> String {
    let enc: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect();
    format!("{SEARCH}{enc}")
}

/// Turn whatever was typed into the bar into a URL to load.
pub fn input_to_url(input: &str) -> String {
    let s = input.trim();
    if s.is_empty() {
        return NEWTAB.into();
    }
    if let Some(q) = s.strip_prefix(PRIVATE_PREFIX) {
        return private_search_url(q.trim());
    }
    if s.contains(char::is_whitespace) {
        return search_url(s);
    }
    let lower = s.to_ascii_lowercase();
    for p in ["http://", "https://", "file://", "about:", "hush://", "data:", "blob:", "chrome-extension://"] {
        if lower.starts_with(p) {
            return s.into();
        }
    }
    if looks_like_host(s) {
        let host = s.split(['/', '?', '#', ':']).next().unwrap_or("").to_ascii_lowercase();
        let scheme = if is_local_host(&host) { "http" } else { "https" };
        return format!("{scheme}://{s}");
    }
    search_url(s)
}

fn looks_like_host(s: &str) -> bool {
    let host_port = s.split(['/', '?', '#']).next().unwrap_or("");
    let host = match host_port.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => h,
        Some((_, _)) => return false,
        None => host_port,
    };
    if host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    let Some((name, tld)) = host.rsplit_once('.') else { return false };
    !name.is_empty()
        && tld.len() >= 2
        && tld.chars().all(|c| c.is_ascii_alphabetic())
        && host.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '.')
}

/// What to show in the address bar for a loaded URL.
pub fn display_url(u: &str) -> String {
    if u.starts_with("hush://newtab") || u == "about:blank" {
        return String::new();
    }
    // A search shows its words, not the internal hush:// address.
    if let Some(q) = u.strip_prefix(PRIVATE_SEARCH) {
        return url::form_urlencoded::parse(format!("q={q}").as_bytes()).map(|(_, v)| v.into_owned()).next().unwrap_or_default();
    }
    u.into()
}

const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "gclsrc", "dclid", "gbraid", "wbraid", "msclkid", "mc_cid", "mc_eid",
    "igshid", "igsh", "yclid", "twclid", "ttclid", "li_fat_id", "_hsenc", "_hsmi", "mkt_tok",
    "oly_anon_id", "oly_enc_id", "vero_id", "rb_clickid", "s_cid", "ref_src", "ref_url",
    "_openstat", "srsltid", "si", "epik", "sc_cid", "wickedid", "__s",
];

/// Remove known tracking query parameters. Returns None if nothing changed.
pub fn strip_tracking(u: &str) -> Option<String> {
    let mut url = Url::parse(u).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.query().is_none() {
        return None;
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let on = |d: &str| host == d || host.ends_with(&format!(".{d}"));
    // Filter the raw `&`-separated parts, so kept ones stay byte-for-byte as they were.
    let query = url.query().unwrap_or("").to_string();
    let parts: Vec<&str> = query.split('&').collect();
    let kept: Vec<&str> = parts
        .iter()
        .copied()
        .filter(|part| {
            let Some((k, _)) = url::form_urlencoded::parse(part.as_bytes()).next() else { return true };
            let k = k.to_ascii_lowercase();
            if k.starts_with("utm_") {
                return false;
            }
            // "si" is only a tracker on YouTube/Spotify share links.
            if k == "si" {
                return !(on("youtube.com") || on("youtu.be") || on("spotify.com"));
            }
            !TRACKING_PARAMS.contains(&k.as_str())
        })
        .collect();
    if kept.len() == parts.len() {
        return None;
    }
    let kept = kept.join("&");
    url.set_query((!kept.is_empty()).then_some(kept.as_str()));
    Some(url.to_string())
}

/// Upgrade plain http to https, except for local/private hosts.
pub fn https_upgrade(u: &str) -> Option<String> {
    let mut url = Url::parse(u).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    if is_local_host(&host) || url.port().is_some() {
        return None;
    }
    url.set_scheme("https").ok()?;
    Some(url.to_string())
}

/// What to do with a main-frame http:// navigation (after tracking-param stripping).
#[derive(Debug, PartialEq, Eq)]
pub enum HttpNav {
    /// Load it as is (https, local host, a host remembered as http-only, or HTTPS-Only off).
    Keep,
    /// Load this https:// URL instead.
    Upgrade(String),
    /// HTTPS-Only: show the warning page for this URL.
    Warn,
    /// The site bounced our upgrade back to http: remember the host as http-only and load it.
    RememberHttp,
}

/// `may_upgrade`: the host isn't remembered as http-only. `last_upgrade`: the https URL this
/// tab last upgraded to, used to spot a site redirecting the upgrade back to http.
pub fn http_nav(url: &str, may_upgrade: bool, last_upgrade: Option<&str>, https_only: bool) -> HttpNav {
    if !url.starts_with("http://") || is_local_host(&host_of(url)) || !may_upgrade {
        return HttpNav::Keep;
    }
    let bounced = last_upgrade.is_some_and(|up| up.replacen("https://", "http://", 1) == url);
    match (bounced, https_upgrade(url)) {
        (false, Some(up)) => HttpNav::Upgrade(up),
        _ if https_only => HttpNav::Warn,
        (true, _) => HttpNav::RememberHttp,
        _ => HttpNav::Keep,
    }
}

/// A main-frame non-GET (form POST, 307 redirect of a POST) to http://. It can't be replayed as
/// an https GET, so with HTTPS-Only on it is cancelled and the warning page shown instead of
/// sending the body in cleartext. `may_upgrade` is false for hosts the user chose to keep on http.
pub fn block_http_post(url: &str, https_only: bool, may_upgrade: bool) -> bool {
    https_only && may_upgrade && url.starts_with("http://") && !is_local_host(&host_of(url))
}

#[derive(Debug, PartialEq, Eq)]
pub enum External {
    /// Hand to the system without asking (mailto:, tel:, ...).
    Open,
    /// Ask the user first.
    Confirm,
    /// Do nothing.
    Block,
}

/// What to do with a navigation to a non-web scheme. Only a user-clicked link from the top-level
/// page may launch another app; scripts, iframes and redirects are blocked silently.
pub fn external_handler(scheme: &str, top_level: bool, user_click: bool) -> External {
    let s = scheme.to_ascii_lowercase();
    if !top_level || !user_click
        || matches!(s.as_str(), "smb" | "afp" | "nfs" | "vnc" | "ssh" | "sftp" | "telnet" | "ftp" | "ftps" | "x-apple.systempreferences")
    {
        return External::Block;
    }
    if matches!(s.as_str(), "mailto" | "tel" | "sms" | "facetime" | "facetime-audio") {
        External::Open
    } else {
        External::Confirm
    }
}

/// A load failed. If it was the https URL we upgraded to, returns its http:// URL to fall back
/// to (HTTPS-Only shows a warning for it instead of loading it).
pub fn failed_upgrade(upgraded: Option<&str>, failing: &str) -> Option<String> {
    upgraded.filter(|up| *up == failing).map(|up| up.replacen("https://", "http://", 1))
}

/// "Continue to HTTP site" (`hush://allow-http?u=<url>`): the URL to load, only if it is the
/// one the tab's warning page warned about.
pub fn allowed_http(nav: &str, warned: Option<&str>) -> Option<String> {
    let want = Url::parse(nav).ok()?.query_pairs().find(|(k, _)| k == "u").map(|(_, v)| v.to_string())?;
    (warned? == want).then_some(want)
}

pub fn is_local_host(host: &str) -> bool {
    if host == "localhost" || host.ends_with(".local") || host.ends_with(".lan") || host.ends_with(".internal") || host.ends_with(".home.arpa") {
        return true;
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local() || (v.octets()[0] == 100 && v.octets()[1] & 0xc0 == 64),
            std::net::IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80,
        };
    }
    false
}

/// Registrable domain ("mail.google.com" -> "google.com", "bbc.co.uk" -> "bbc.co.uk").
/// Approximate (no public suffix list): handles common two-part country suffixes.
pub fn site_of(host: &str) -> String {
    let labels: Vec<&str> = host.trim_end_matches('.').split('.').collect();
    if labels.len() <= 2 || host.parse::<std::net::IpAddr>().is_ok() {
        return host.to_string();
    }
    let n = labels.len();
    let two_part = labels[n - 1].len() == 2 && matches!(labels[n - 2], "co" | "com" | "org" | "net" | "ac" | "gov" | "edu" | "ne" | "or");
    let keep = if two_part { 3 } else { 2 };
    labels[n - keep..].join(".")
}

/// May Hush itself fetch `icon_url` as the favicon of `page_url`? Only https (or an inline
/// `data:` image) from a non-local host on the page's own registrable domain. Anything else
/// would let a page make Hush contact third parties outside the content blocker.
pub fn favicon_allowed(page_url: &str, icon_url: &str) -> bool {
    if icon_url.starts_with("data:") {
        return true;
    }
    let (Ok(page), Ok(icon)) = (Url::parse(page_url), Url::parse(icon_url)) else { return false };
    if icon.scheme() != "https" {
        return false;
    }
    let (Some(ph), Some(ih)) = (page.host_str(), icon.host_str()) else { return false };
    !is_local_host(ih) && !is_local_host(ph) && site_of(ph).eq_ignore_ascii_case(&site_of(ih))
}

pub fn host_of(u: &str) -> String {
    Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default()
}

/// True when a `Referrer-Policy` header lets the full URL go to other sites.
/// Comma-separated; the last recognized token wins, unknown ones are ignored.
pub fn weak_referrer_header(v: &str) -> bool {
    const KNOWN: [&str; 8] = [
        "no-referrer", "no-referrer-when-downgrade", "same-origin", "origin", "strict-origin",
        "origin-when-cross-origin", "strict-origin-when-cross-origin", "unsafe-url",
    ];
    let last = v.split(',').map(|t| t.trim().to_ascii_lowercase()).rfind(|t| KNOWN.contains(&t.as_str()));
    matches!(last.as_deref(), Some("unsafe-url" | "no-referrer-when-downgrade"))
}

/// URL without its `#fragment`.
pub fn without_fragment(u: &str) -> &str {
    u.split('#').next().unwrap_or(u)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn referrer_policy_header() {
        for weak in ["unsafe-url", "no-referrer-when-downgrade", " Unsafe-URL ", "no-referrer, unsafe-url", "unsafe-url, bogus", "unsafe-url,"] {
            assert!(weak_referrer_header(weak), "{weak}");
        }
        for ok in ["", "bogus", "unsafe-url, no-referrer", "strict-origin-when-cross-origin", "origin-when-cross-origin", "same-origin", "no-referrer"] {
            assert!(!weak_referrer_header(ok), "{ok}");
        }
        assert_eq!(without_fragment("https://a.b/c?d#e"), "https://a.b/c?d");
        assert_eq!(without_fragment("https://a.b/"), "https://a.b/");
    }

    #[test]
    fn favicon_fetch_restrictions() {
        let page = "https://www.example.com/a";
        assert!(favicon_allowed(page, "https://www.example.com/favicon.ico"));
        assert!(favicon_allowed(page, "https://static.example.com/i.png"));
        assert!(favicon_allowed(page, "data:image/png;base64,AAAA"));
        assert!(!favicon_allowed(page, "https://ads.tracker.net/px.gif?uid=1"));
        assert!(!favicon_allowed(page, "http://www.example.com/favicon.ico"));
        assert!(!favicon_allowed(page, "https://192.168.1.1/i.png"));
        assert!(!favicon_allowed("https://192.168.1.1/", "https://192.168.1.1/i.png"));
        assert!(!favicon_allowed(page, "https://localhost/i.png"));
        assert!(!favicon_allowed(page, "https://example.com.evil.net/i.png"));
    }

    #[test]
    fn http_post_blocked_under_https_only() {
        assert!(block_http_post("http://example.org/login", true, true));
        assert!(!block_http_post("http://example.org/login", false, true));
        assert!(!block_http_post("http://example.org/login", true, false));
        assert!(!block_http_post("https://example.org/login", true, true));
        assert!(!block_http_post("http://localhost:3000/login", true, true));
        assert!(!block_http_post("http://192.168.1.5/login", true, true));
    }

    #[test]
    fn external_handlers_need_a_user_click() {
        use External::*;
        assert_eq!(external_handler("mailto", true, true), Open);
        assert_eq!(external_handler("zoommtg", true, true), Confirm);
        assert_eq!(external_handler("vnc", true, true), Block);
        assert_eq!(external_handler("SMB", true, true), Block);
        assert_eq!(external_handler("mailto", true, false), Block);
        assert_eq!(external_handler("mailto", false, true), Block);
        assert_eq!(external_handler("zoommtg", false, false), Block);
    }

    #[test]
    fn input() {
        assert_eq!(input_to_url("github.com"), "https://github.com");
        assert_eq!(input_to_url("localhost:3000/x"), "http://localhost:3000/x");
        assert_eq!(input_to_url("http://x.com"), "http://x.com");
        assert_eq!(input_to_url("chrome-extension://abc/x.html"), "chrome-extension://abc/x.html");
        assert_eq!(input_to_url("rust lang"), "https://duckduckgo.com/?q=rust+lang");
        assert_eq!(input_to_url("hello"), "https://duckduckgo.com/?q=hello");
        assert_eq!(input_to_url("1.5"), "https://duckduckgo.com/?q=1.5");
        assert_eq!(input_to_url("c++"), "https://duckduckgo.com/?q=c%2B%2B");
        assert_eq!(input_to_url("192.168.1.1"), "http://192.168.1.1");
        assert_eq!(input_to_url("8.8.8.8"), "https://8.8.8.8");
    }

    #[test]
    fn site() {
        assert_eq!(site_of("mail.google.com"), "google.com");
        assert_eq!(site_of("google.com"), "google.com");
        assert_eq!(site_of("www.bbc.co.uk"), "bbc.co.uk");
        assert_eq!(site_of("a.b.github.io"), "github.io");
        assert_eq!(site_of("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn strip() {
        assert_eq!(strip_tracking("https://a.com/?utm_source=x&id=3&fbclid=9").unwrap(), "https://a.com/?id=3");
        assert_eq!(strip_tracking("https://a.com/?utm_source=x").unwrap(), "https://a.com/");
        assert!(strip_tracking("https://a.com/?id=3").is_none());
        assert!(strip_tracking("https://youtu.be/abc?si=xyz").is_some());
        assert!(strip_tracking("https://example.com/?si=keep").is_none());
    }

    #[test]
    fn upgrade() {
        assert_eq!(https_upgrade("http://example.com/a").unwrap(), "https://example.com/a");
        assert!(https_upgrade("http://localhost/").is_none());
        assert!(https_upgrade("http://192.168.0.2/").is_none());
        assert!(https_upgrade("http://example.com:8080/").is_none());
        assert!(https_upgrade("https://example.com/").is_none());
    }

    #[test]
    fn input_more() {
        assert_eq!(input_to_url(""), NEWTAB);
        assert_eq!(input_to_url("   "), NEWTAB);
        assert_eq!(input_to_url("  example.com  "), "https://example.com");
        assert_eq!(input_to_url("HTTPS://Example.com/A"), "HTTPS://Example.com/A");
        assert_eq!(input_to_url("about:blank"), "about:blank");
        assert_eq!(input_to_url("hush://newtab"), "hush://newtab");
        assert_eq!(input_to_url("localhost"), "http://localhost");
        assert_eq!(input_to_url("printer.local/status"), "http://printer.local/status");
        assert_eq!(input_to_url("10.0.0.1:8080"), "http://10.0.0.1:8080");
        assert_eq!(input_to_url("bbc.co.uk/news?x=1#top"), "https://bbc.co.uk/news?x=1#top");
        assert_eq!(input_to_url("my-site.dev:8443"), "https://my-site.dev:8443");
        // Not hosts: searched.
        assert_eq!(input_to_url("example.com:abc"), "https://duckduckgo.com/?q=example.com%3Aabc");
        assert_eq!(input_to_url("intranet"), "https://duckduckgo.com/?q=intranet");
        assert_eq!(input_to_url("v1.2"), "https://duckduckgo.com/?q=v1.2");
        assert_eq!(input_to_url(".com"), "https://duckduckgo.com/?q=.com");
        assert_eq!(input_to_url("what is example.com"), "https://duckduckgo.com/?q=what+is+example.com");
        assert_eq!(input_to_url("a&b=c"), "https://duckduckgo.com/?q=a%26b%3Dc");
        assert_eq!(input_to_url("日本"), "https://duckduckgo.com/?q=%E6%97%A5%E6%9C%AC");
    }

    #[test]
    fn display() {
        assert_eq!(display_url("hush://newtab"), "");
        assert_eq!(display_url("hush://search?q=c%2B%2B+rust"), "c++ rust");
        assert_eq!(display_url("https://duckduckgo.com/?q=a"), "https://duckduckgo.com/?q=a");
        assert_eq!(input_to_url("!p oled monitors "), "hush://search?q=oled+monitors");
        assert_eq!(input_to_url("oled monitors"), "https://duckduckgo.com/?q=oled+monitors");
        assert_eq!(display_url("about:blank"), "");
        assert_eq!(display_url("https://a.com/"), "https://a.com/");
    }

    #[test]
    fn strip_more() {
        // Case-insensitive names; order and other params kept; fragment kept.
        assert_eq!(strip_tracking("https://a.com/p?UTM_Source=x&b=2&GCLID=1&a=1#f").unwrap(), "https://a.com/p?b=2&a=1#f");
        // Kept params are left exactly as they were (no re-encoding, valueless flags stay valueless).
        assert_eq!(strip_tracking("https://a.com/?q=a%20b+c&flag&path=%2Fx&fbclid=1").unwrap(), "https://a.com/?q=a%20b+c&flag&path=%2Fx");
        assert_eq!(strip_tracking("http://a.com/?msclkid=1").unwrap(), "http://a.com/");
        assert!(strip_tracking("https://a.com/").is_none());
        assert!(strip_tracking("https://a.com/?").is_none());
        assert!(strip_tracking("https://a.com/?utm=1&source=2").is_none());
        assert!(strip_tracking("ftp://a.com/?utm_source=x").is_none());
        assert!(strip_tracking("not a url").is_none());
        // "si" only on YouTube/Spotify, including subdomains, not look-alike domains.
        assert_eq!(strip_tracking("https://open.spotify.com/track/1?si=abc").unwrap(), "https://open.spotify.com/track/1");
        assert_eq!(strip_tracking("https://www.youtube.com/watch?v=1&si=abc").unwrap(), "https://www.youtube.com/watch?v=1");
        assert!(strip_tracking("https://notyoutube.com/?si=keep").is_none());
    }

    #[test]
    fn local_hosts() {
        for h in ["localhost", "nas.local", "router.lan", "db.internal", "pi.home.arpa", "127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.1.1", "100.64.0.1", "100.127.255.255", "[::1]", "::1", "fd00::1", "[fe80::1]"] {
            assert!(is_local_host(h), "{h}");
        }
        for h in ["example.com", "8.8.8.8", "100.1.2.3", "100.128.0.1", "172.32.0.1", "2001:db8::1", "local.example.com", "localhost.com"] {
            assert!(!is_local_host(h), "{h}");
        }
    }

    #[test]
    fn upgrade_more() {
        assert_eq!(https_upgrade("http://example.com").unwrap(), "https://example.com/");
        assert_eq!(https_upgrade("http://example.com/a?b=1#c").unwrap(), "https://example.com/a?b=1#c");
        assert_eq!(https_upgrade("http://example.com:80/").unwrap(), "https://example.com/"); // default port is no port
        assert!(https_upgrade("http://[::1]/").is_none());
        assert!(https_upgrade("http://nas.local/").is_none());
        assert!(https_upgrade("ftp://example.com/").is_none());
        assert!(https_upgrade("garbage").is_none());
    }

    #[test]
    fn http_navigation() {
        use HttpNav::*;
        let u = "http://example.com/";
        // Fresh http link: upgrade, whether or not HTTPS-Only is on.
        assert_eq!(http_nav(u, true, None, true), Upgrade("https://example.com/".into()));
        assert_eq!(http_nav(u, true, Some("https://other.com/"), false), Upgrade("https://example.com/".into()));
        // The site sent us back to http right after the upgrade.
        assert_eq!(http_nav(u, true, Some("https://example.com/"), true), Warn);
        assert_eq!(http_nav(u, true, Some("https://example.com/"), false), RememberHttp);
        // Non-default port: can't upgrade.
        assert_eq!(http_nav("http://example.com:8080/", true, None, true), Warn);
        assert_eq!(http_nav("http://example.com:8080/", true, None, false), Keep);
        // Host already known to be http-only (user continued / fallback).
        assert_eq!(http_nav(u, false, None, true), Keep);
        // Local hosts and non-http URLs are left alone.
        assert_eq!(http_nav("http://localhost:3000/", true, None, true), Keep);
        assert_eq!(http_nav("http://192.168.1.1/", true, None, true), Keep);
        assert_eq!(http_nav("https://example.com/", true, None, true), Keep);
        assert_eq!(http_nav("hush://newtab", true, None, true), Keep);
    }

    #[test]
    fn upgrade_failure() {
        assert_eq!(failed_upgrade(Some("https://a.com/x"), "https://a.com/x").unwrap(), "http://a.com/x");
        assert!(failed_upgrade(Some("https://a.com/x"), "https://a.com/y").is_none());
        assert!(failed_upgrade(None, "https://a.com/x").is_none());
    }

    #[test]
    fn continue_to_http() {
        let nav = "hush://allow-http?u=http%3A%2F%2Fa.com%2Fp%3Fq%3D1";
        assert_eq!(allowed_http(nav, Some("http://a.com/p?q=1")).unwrap(), "http://a.com/p?q=1");
        // Forged: a different URL than the one the warning page was for, or no warning at all.
        assert!(allowed_http(nav, Some("http://b.com/")).is_none());
        assert!(allowed_http(nav, None).is_none());
        assert!(allowed_http("hush://allow-http", Some("http://a.com/")).is_none());
    }

    #[test]
    fn site_more() {
        assert_eq!(site_of("a.b.c.example.com"), "example.com");
        assert_eq!(site_of("shop.example.com.au"), "example.com.au");
        assert_eq!(site_of("x.ne.jp"), "x.ne.jp");
        assert_eq!(site_of("localhost"), "localhost");
        assert_eq!(site_of("www.example.com."), "example.com");
        assert_eq!(site_of("::1"), "::1");
    }

    #[test]
    fn hosts() {
        assert_eq!(host_of("https://Mail.Google.com:443/x"), "mail.google.com");
        assert_eq!(host_of("http://[::1]:8080/"), "[::1]");
        assert_eq!(host_of("hush://newtab"), "newtab");
        assert_eq!(host_of("about:blank"), "");
        assert_eq!(host_of("nonsense"), "");
    }
}
