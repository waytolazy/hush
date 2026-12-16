//! Chrome-format extensions name their own pages `chrome-extension://<id>/<path>`, which is what sign-in
//! providers redirect back to. Hush's extension pages live at `webkit-extension://<id>/<path>`; this is the
//! pure part of mapping one to the other, and of the web_accessible_resources rule that decides which pages web
//! content may send a tab to. Who is loaded and enabled is decided by the caller (`ext.rs`).

/// What follows the id in a `chrome-extension://<id>` URL: empty, or starting with `/`, `?` or `#`.
/// None when it is not that scheme or the host is not exactly a Chrome extension id (32 letters a-p, no
/// userinfo and no port), so a lookalike such as `<id>.evil.test` or `<id>@evil.test` is left alone.
pub fn parse(url: &str) -> Option<(String, &str)> {
    let (scheme, after) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("chrome-extension") {
        return None;
    }
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (host, rest) = after.split_at(end);
    let id = host.to_ascii_lowercase();
    (id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))).then_some((id, rest))
}

/// The path of the page (no query, no fragment), percent-decoded, without its leading slash. None for a path
/// that climbs out with `..`, hides a separator, or has a NUL: those never name a file of the extension.
pub fn clean_path(rest: &str) -> Option<String> {
    let path = rest.split(['?', '#']).next().unwrap_or("");
    let decoded: Vec<u8> = percent_decode(path.as_bytes());
    let s = String::from_utf8(decoded).ok()?;
    if s.contains(['\0', '\\']) {
        return None;
    }
    let s = s.strip_prefix('/').unwrap_or(&s);
    if s.split('/').any(|seg| seg == ".." || seg == ".") {
        return None;
    }
    Some(s.to_string())
}

fn percent_decode(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (b.get(i + 1).and_then(|c| hex(*c)), b.get(i + 2).and_then(|c| hex(*c))) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// `chrome-extension://<id>/<rest>` as `webkit-extension://<id>/<rest>` with path, query and fragment as they
/// were. None when it is another scheme or a bad id or a path with traversal.
pub fn to_webkit(url: &str) -> Option<String> {
    let (id, rest) = parse(url)?;
    clean_path(rest)?;
    Some(format!("webkit-extension://{id}{rest}"))
}

/// Whether `pattern` (a `*`-glob, as in `resources`) matches `path`.
fn glob(pattern: &str, path: &str) -> bool {
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == path;
    }
    let mut at = 0;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            if !path.starts_with(part) { return false; }
            at = part.len();
        } else if i == parts.len() - 1 {
            return path.len() >= at + part.len() && path[at..].ends_with(part);
        } else {
            match path[at..].find(part) {
                Some(p) => at += p + part.len(),
                None => return false,
            }
        }
    }
    true
}

/// Whether a match pattern (`https://*.example.com/*`, `<all_urls>`) covers `origin` (`https://claude.ai`).
pub fn matches_origin(pattern: &str, origin: &str) -> bool {
    let Some((o_scheme, o_host)) = origin.split_once("://") else { return false };
    let o_host = o_host.trim_end_matches('/').to_ascii_lowercase();
    if !matches!(o_scheme, "http" | "https") || o_host.is_empty() || o_host.contains(['/', '@', '?', '#']) {
        return false;
    }
    if pattern == "<all_urls>" {
        return true;
    }
    let Some((p_scheme, rest)) = pattern.split_once("://") else { return false };
    let scheme_ok = if p_scheme == "*" { true } else { p_scheme == o_scheme };
    let (p_host, p_path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    // The origin has no path, so the path part must be able to match "/".
    let path_ok = !p_path.is_empty() && glob(p_path.trim_start_matches('/'), "");
    let host_ok = if p_host == "*" {
        true
    } else if let Some(suffix) = p_host.strip_prefix("*.") {
        let suffix = suffix.to_ascii_lowercase();
        o_host == suffix || o_host.ends_with(&format!(".{suffix}"))
    } else {
        p_host.eq_ignore_ascii_case(&o_host)
    };
    scheme_ok && host_ok && path_ok
}

/// Chrome's web_accessible_resources: may a page of origin `initiator` navigate to `path` of this extension?
/// MV2 is a list of globs open to every web page; MV3 is a list of {resources, matches} where `matches` must
/// cover the initiating page's origin.
pub fn web_accessible(manifest: &serde_json::Value, path: &str, initiator: &str) -> bool {
    let Some(list) = manifest.get("web_accessible_resources").and_then(|v| v.as_array()) else { return false };
    list.iter().any(|entry| match entry {
        serde_json::Value::String(g) => manifest.get("manifest_version").and_then(|v| v.as_u64()).unwrap_or(2) < 3 && glob(g, path),
        serde_json::Value::Object(o) => {
            let strs = |k: &str| o.get(k).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|s| s.as_str()).collect::<Vec<_>>()).unwrap_or_default();
            strs("resources").iter().any(|g| glob(g, path)) && strs("matches").iter().any(|m| matches_origin(m, initiator))
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "fcoeoabgfenejglbffodgkkbkcdhcgfn";

    #[test]
    fn maps_the_scheme_and_keeps_the_rest() {
        assert_eq!(
            to_webkit(&format!("chrome-extension://{ID}/oauth_callback.html?code=test&state=x#frag")).unwrap(),
            format!("webkit-extension://{ID}/oauth_callback.html?code=test&state=x#frag")
        );
        assert_eq!(to_webkit(&format!("CHROME-EXTENSION://{ID}")).unwrap(), format!("webkit-extension://{ID}"));
        assert_eq!(to_webkit(&format!("chrome-extension://{}/a", ID.to_uppercase())).unwrap(), format!("webkit-extension://{ID}/a"));
        assert_eq!(to_webkit(&format!("chrome-extension://{ID}?q=1")).unwrap(), format!("webkit-extension://{ID}?q=1"));
    }

    #[test]
    fn lookalikes_bad_ids_and_other_schemes_are_left_alone() {
        for bad in [
            format!("chrome-extension://{ID}.evil.test/a"),
            format!("chrome-extension://{ID}@evil.test/a"),
            format!("chrome-extension://evil.test@{ID}/a"),
            format!("chrome-extension://{ID}:80/a"),
            format!("chrome-extension://{}/a", &ID[1..]),
            format!("chrome-extension://{}x/a", ID),
            format!("chrome-extension://{}q/a", &ID[1..]),
            "chrome-extension:///a".to_string(),
            "chrome-extension://".to_string(),
            format!("chrome-extension:/{ID}/a"),
            format!("https://{ID}/a"),
            format!("webkit-extension://{ID}/a"),
            format!("chrome://{ID}/a"),
            format!("xchrome-extension://{ID}/a"),
        ] {
            assert!(to_webkit(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn traversal_is_refused() {
        for bad in ["/../manifest.json", "/a/../../b", "/%2e%2e/b", "/a/%2E%2E/b", "/a\\..\\b", "/a%5Cb", "/a%00b", "/./a", "/%2e/a"] {
            let u = format!("chrome-extension://{ID}{bad}");
            assert!(to_webkit(&u).is_none(), "{u}");
        }
        assert!(to_webkit(&format!("chrome-extension://{ID}/a..b/c.html")).is_some());
        assert!(to_webkit(&format!("chrome-extension://{ID}/x?next=../../a")).is_some());
    }

    #[test]
    fn globs() {
        assert!(glob("a.html", "a.html"));
        assert!(glob("/a.html", "a.html"));
        assert!(!glob("a.html", "b/a.html"));
        assert!(glob("assets/*", "assets/x/y.js"));
        assert!(!glob("assets/*", "assetsx"));
        assert!(glob("*.png", "a/b.png"));
        assert!(glob("a/*/c", "a/b/c"));
        assert!(!glob("a/*/c", "a/b/d"));
        assert!(glob("*", "anything"));
    }

    #[test]
    fn match_patterns_cover_origins() {
        assert!(matches_origin("https://claude.ai/*", "https://claude.ai"));
        assert!(matches_origin("https://*.claude.ai/*", "https://a.claude.ai"));
        assert!(matches_origin("https://*.claude.ai/*", "https://claude.ai"));
        assert!(!matches_origin("https://*.claude.ai/*", "https://evilclaude.ai"));
        assert!(!matches_origin("https://claude.ai/*", "http://claude.ai"));
        assert!(!matches_origin("https://claude.ai/*", "https://claude.ai.evil.test"));
        assert!(!matches_origin("https://claude.ai/*", "https://evil.test/claude.ai"));
        assert!(matches_origin("*://claude.ai/*", "http://claude.ai"));
        assert!(matches_origin("<all_urls>", "https://x.test"));
        assert!(!matches_origin("<all_urls>", "chrome-extension://x"));
        assert!(!matches_origin("<all_urls>", "file:///x"));
        assert!(!matches_origin("https://claude.ai", "https://claude.ai"), "a pattern needs a path");
    }

    #[test]
    fn web_accessible_resources_mv2_and_mv3() {
        let mv3: serde_json::Value = serde_json::from_str(r#"{"manifest_version":3,"web_accessible_resources":[
            {"matches":["https://claude.ai/*"],"resources":["pages/*.html","a.js"]},
            {"matches":["<all_urls>"],"resources":["pub.js"]}]}"#).unwrap();
        assert!(web_accessible(&mv3, "pages/x.html", "https://claude.ai"));
        assert!(!web_accessible(&mv3, "pages/x.html", "https://evil.test"));
        assert!(!web_accessible(&mv3, "oauth_callback.html", "https://claude.ai"));
        assert!(web_accessible(&mv3, "pub.js", "https://evil.test"));
        assert!(!web_accessible(&mv3, "pub.js", "chrome-extension://zzz"));
        let mv2: serde_json::Value = serde_json::from_str(r#"{"manifest_version":2,"web_accessible_resources":["img/*","cb.html"]}"#).unwrap();
        assert!(web_accessible(&mv2, "cb.html", "https://anything.test"));
        assert!(web_accessible(&mv2, "img/a/b.png", "https://anything.test"));
        assert!(!web_accessible(&mv2, "cb.htm", "https://anything.test"));
        // A bare string in an MV3 manifest is not a valid entry, and no list means nothing is accessible.
        let bad: serde_json::Value = serde_json::from_str(r#"{"manifest_version":3,"web_accessible_resources":["cb.html"]}"#).unwrap();
        assert!(!web_accessible(&bad, "cb.html", "https://x.test"));
        assert!(!web_accessible(&serde_json::json!({"manifest_version":3}), "cb.html", "https://x.test"));
    }
}
