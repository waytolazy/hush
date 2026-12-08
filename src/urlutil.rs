//! Address-bar input handling and privacy URL rewrites. Pure Rust, unit tested.

use url::Url;

pub const SEARCH: &str = "https://duckduckgo.com/?q=";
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
    if s.contains(char::is_whitespace) {
        return search_url(s);
    }
    let lower = s.to_ascii_lowercase();
    for p in ["http://", "https://", "file://", "about:", "hush://", "data:", "blob:"] {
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
    let host = url.host_str().unwrap_or("").to_string();
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let kept: Vec<&(String, String)> = pairs
        .iter()
        .filter(|(k, _)| {
            let k = k.to_ascii_lowercase();
            if k.starts_with("utm_") {
                return false;
            }
            // "si" is only a tracker on YouTube/Spotify share links.
            if k == "si" {
                return !(host.ends_with("youtube.com") || host.ends_with("youtu.be") || host.ends_with("spotify.com"));
            }
            !TRACKING_PARAMS.contains(&k.as_str())
        })
        .collect();
    if kept.len() == pairs.len() {
        return None;
    }
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept.iter().map(|(k, v)| (k, v)));
    }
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

pub fn is_local_host(host: &str) -> bool {
    if host == "localhost" || host.ends_with(".local") || host.ends_with(".lan") || host.ends_with(".internal") || host.ends_with(".home.arpa") {
        return true;
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local() || v.octets()[0] == 100,
            std::net::IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00,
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

pub fn host_of(u: &str) -> String {
    Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input() {
        assert_eq!(input_to_url("github.com"), "https://github.com");
        assert_eq!(input_to_url("localhost:3000/x"), "http://localhost:3000/x");
        assert_eq!(input_to_url("http://x.com"), "http://x.com");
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
}
