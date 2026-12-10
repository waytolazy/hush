//! Import from Helium (Chromium): bookmarks, history, extensions, cookies.

use std::path::{Path, PathBuf};

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn};
use objc2_foundation::{ns_string, MainThreadMarker, NSDate, NSDictionary, NSHTTPCookie, NSString};
use rusqlite::{Connection, OpenFlags};

use crate::store::{self, Bookmark};

const HELIUM_DIR: &str = "Library/Application Support/net.imput.helium";
const SOURCE_PROFILE: &str = "Brady Main";
const CHROME_EPOCH_OFFSET: i64 = 11_644_473_600; // seconds between 1601 and 1970

fn helium_root() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(HELIUM_DIR)
}

/// Find the profile folder whose display name is "Brady Main".
pub fn source_profile() -> Option<PathBuf> {
    let root = helium_root();
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("Local State")).ok()?).ok()?;
    let dir = profile_dir_named(state["profile"]["info_cache"].as_object()?, SOURCE_PROFILE)?;
    let p = root.join(dir);
    p.exists().then_some(p)
}

/// Folder name (e.g. "Default", "Profile 1") of the profile with this display name. No fallback:
/// importing another profile than the one the confirm dialog names would be wrong.
fn profile_dir_named(info_cache: &serde_json::Map<String, serde_json::Value>, name: &str) -> Option<String> {
    info_cache.iter().find(|(_, v)| v["name"].as_str() == Some(name)).map(|(k, _)| k.clone())
}

fn open_ro(path: &Path) -> Option<Connection> {
    let uri = format!("file:{}?immutable=1", path.to_string_lossy().replace('?', "%3f").replace('#', "%23"));
    Connection::open_with_flags(uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI).ok()
}

// ---------------- bookmarks ----------------

fn convert_node(v: &serde_json::Value) -> Option<Bookmark> {
    let name = v["name"].as_str().unwrap_or("").to_string();
    match v["type"].as_str()? {
        "url" => {
            let url = v["url"].as_str()?.to_string();
            url.starts_with("http").then_some(Bookmark { name, url: Some(url), children: vec![] })
        }
        "folder" => Some(Bookmark {
            name,
            url: None,
            children: v["children"].as_array().map(|c| c.iter().filter_map(convert_node).collect()).unwrap_or_default(),
        }),
        _ => None,
    }
}

pub fn import_bookmarks(profile: &Path) -> usize {
    let Ok(bytes) = std::fs::read(profile.join("Bookmarks")) else { return 0 };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return 0 };
    let mut root = store::bookmarks();
    let bar = convert_node(&v["roots"]["bookmark_bar"]).map(|b| b.children).unwrap_or_default();
    let other = convert_node(&v["roots"]["other"]).map(|b| b.children).unwrap_or_default();
    let mut count = 0;
    for b in bar {
        let mut flat = vec![];
        b.flatten(&mut flat);
        count += flat.len();
        if !root.children.iter().any(|x| x.name == b.name && x.url == b.url) {
            root.children.push(b);
        }
    }
    merge_other(&mut root, other);
    store::set_bookmarks(root);
    count
}

const OTHER_FOLDER: &str = "Other Bookmarks";

/// Put Helium's "Other" bookmarks into one top-level folder, skipping ones already there,
/// so importing again doesn't add a second copy.
fn merge_other(root: &mut Bookmark, other: Vec<Bookmark>) {
    if other.is_empty() {
        return;
    }
    let idx = match root.children.iter().position(|x| x.url.is_none() && x.name == OTHER_FOLDER) {
        Some(i) => i,
        None => {
            root.children.push(Bookmark { name: OTHER_FOLDER.into(), url: None, children: vec![] });
            root.children.len() - 1
        }
    };
    let folder = &mut root.children[idx];
    for b in other {
        if !folder.children.iter().any(|x| x.name == b.name && x.url == b.url) {
            folder.children.push(b);
        }
    }
}

// ---------------- history ----------------

pub fn import_history(profile: &Path) -> usize {
    let Some(db) = open_ro(&profile.join("History")) else { return 0 };
    let Ok(mut st) = db.prepare("SELECT url, title, visit_count, last_visit_time FROM urls WHERE url LIKE 'http%' ORDER BY last_visit_time DESC LIMIT 50000") else { return 0 };
    let rows: Vec<(String, String, i64, i64)> = st
        .query_map([], |r| {
            let t: i64 = r.get(3)?;
            Ok((r.get(0)?, r.get::<_, String>(1).unwrap_or_default(), r.get::<_, i64>(2).unwrap_or(1), t / 1_000_000 - CHROME_EPOCH_OFFSET))
        })
        .map(|it| it.flatten().collect())
        .unwrap_or_default();
    store::import_history(&rows);
    rows.len()
}

// ---------------- extensions ----------------

pub fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let ty = e.file_type()?;
        let to = dst.join(e.file_name());
        if ty.is_dir() {
            copy_dir(&e.path(), &to)?;
        } else if ty.is_file() {
            std::fs::copy(e.path(), to)?;
        }
    }
    Ok(())
}

/// Off by default: Grammarly (pegs a CPU core), Claude (background won't start), Chrome Remote Desktop
/// (needs native messaging), Bitwarden and Phantom (popups don't render in WebKit, but they still inject
/// scripts into every page), Dark Mode Google Docs (runs a dark-mode engine on every page).
pub const KNOWN_BAD: &[&str] = &[
    "kbfnbcaeplbcioakkpcpgfkobkghlhen", "fcoeoabgfenejglbffodgkkbkcdhcgfn", "inomeogfingihgjfjlpeplalcfajhgai",
    "nngceckbapebfimnlniiiahkandclblb", "bfnaelmomeimhlpmgjnjophhpkkoljpa", "iabnclnclchijjckhdljmocghgmgnnii",
];

/// Sort key for a Chromium version folder name such as "10.0.0_0": numeric parts, so "10" > "9".
fn version_key(name: &str) -> Vec<u64> {
    name.split(['.', '_']).map(|p| p.parse().unwrap_or(0)).collect()
}

pub fn import_extensions(profile: &Path) -> Vec<String> {
    let mut names = vec![];
    let Ok(rd) = std::fs::read_dir(profile.join("Extensions")) else { return names };
    for e in rd.flatten() {
        let id = e.file_name().to_string_lossy().to_string();
        if id == "Temp" {
            continue;
        }
        // newest version folder
        let Some(ver) = std::fs::read_dir(e.path()).ok().and_then(|v| v.flatten().filter(|x| x.path().join("manifest.json").exists()).max_by_key(|x| version_key(&x.file_name().to_string_lossy()))) else { continue };
        let dst = crate::ext::ext_dir().join(&id);
        if dst.exists() {
            continue;
        }
        if copy_dir(&ver.path(), &dst).is_ok() {
            std::fs::remove_dir_all(dst.join("_metadata")).ok();
            let name = crate::ext::manifest_name(&dst).unwrap_or(id.clone());
            if KNOWN_BAD.contains(&id.as_str()) {
                // Imported but off: these burn CPU or can't run in WebKit.
                store::update_settings(|s| if !s.disabled_extensions.contains(&id) { s.disabled_extensions.push(id.clone()) });
                names.push(format!("{name} (off)"));
            } else {
                names.push(name);
                crate::ext::load(&dst, &id);
            }
        }
    }
    names
}

// ---------------- cookies ----------------

fn keychain_password() -> Option<String> {
    let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-w", "-s", "Helium Storage Key", "-a", "Helium"])
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn derive_key(password: &str) -> [u8; 16] {
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
    key
}

fn decrypt(enc: &[u8], key: &[u8; 16], strip_hash: bool) -> Option<String> {
    let data = enc.strip_prefix(b"v10")?;
    let iv = [b' '; 16];
    let mut buf = data.to_vec();
    let plain = cbc::Decryptor::<aes::Aes128>::new(key.into(), &iv.into()).decrypt_padded_mut::<Pkcs7>(&mut buf).ok()?;
    let plain = if strip_hash && plain.len() >= 32 { &plain[32..] } else { plain };
    String::from_utf8(plain.to_vec()).ok()
}

/// Chromium's `expires_utc` (microseconds since 1601) as Unix seconds; None for session cookies.
fn chrome_expiry(expires_utc: i64, has_expires: bool) -> Option<i64> {
    (has_expires && expires_utc > 0).then(|| expires_utc / 1_000_000 - CHROME_EPOCH_OFFSET)
}

struct RawCookie {
    host: String,
    name: String,
    value: String,
    path: String,
    expires: Option<i64>,
    secure: bool,
    http_only: bool,
    same_site: i64,
}

fn read_cookies(profile: &Path) -> Result<Vec<RawCookie>, String> {
    let db = open_ro(&profile.join("Cookies")).ok_or("Couldn't open Helium's cookie database")?;
    let version: i64 = db.query_row("SELECT value FROM meta WHERE key='version'", [], |r| r.get::<_, String>(0)).ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let password = keychain_password().ok_or("Keychain access to “Helium Storage Key” was denied")?;
    let key = derive_key(&password);
    let now = store::now();
    let mut st = db
        .prepare("SELECT host_key, name, value, encrypted_value, path, expires_utc, is_secure, is_httponly, samesite, has_expires FROM cookies")
        .map_err(|e| e.to_string())?;
    let rows = st
        .query_map([], |r| {
            let enc: Vec<u8> = r.get(3)?;
            let plain: String = r.get(2)?;
            let exp: i64 = r.get(5)?;
            let has_exp: i64 = r.get(9)?;
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, plain, enc, r.get::<_, String>(4)?, exp, r.get::<_, i64>(6)?, r.get::<_, i64>(7)?, r.get::<_, i64>(8)?, has_exp))
        })
        .map_err(|e| e.to_string())?;
    let mut out = vec![];
    for row in rows.flatten() {
        let (host, name, plain, enc, path, exp, secure, http_only, same_site, has_exp) = row;
        let value = if !enc.is_empty() {
            match decrypt(&enc, &key, version >= 24) {
                Some(v) => v,
                None => continue,
            }
        } else {
            plain
        };
        let expires = chrome_expiry(exp, has_exp != 0);
        if expires.map(|e| e < now).unwrap_or(false) {
            continue;
        }
        out.push(RawCookie { host, name, value, path, expires, secure: secure != 0, http_only: http_only != 0, same_site });
    }
    Ok(out)
}

fn to_ns_cookie(c: &RawCookie) -> Option<Retained<NSHTTPCookie>> {
    let mut keys: Vec<Retained<NSString>> = vec![];
    let mut vals: Vec<Retained<AnyObject>> = vec![];
    let mut put = |k: &str, v: Retained<AnyObject>| {
        keys.push(NSString::from_str(k));
        vals.push(v);
    };
    let s = |x: &str| -> Retained<AnyObject> { Retained::into_super(Retained::into_super(NSString::from_str(x))) };
    put("Name", s(&c.name));
    put("Value", s(&c.value));
    put("Domain", s(&c.host));
    put("Path", s(if c.path.is_empty() { "/" } else { &c.path }));
    if c.secure {
        put("Secure", s("TRUE"));
    }
    if c.http_only {
        put("HttpOnly", s("TRUE"));
    }
    match c.same_site {
        1 => put("SameSite", s("lax")),
        2 => put("SameSite", s("strict")),
        _ => {}
    }
    if let Some(e) = c.expires {
        let d = NSDate::dateWithTimeIntervalSince1970(e as f64);
        put("Expires", Retained::into_super(Retained::into_super(d)));
    }
    let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
    let val_refs: Vec<&AnyObject> = vals.iter().map(|v| &**v).collect();
    let dict = NSDictionary::from_slices(&key_refs, &val_refs);
    unsafe { NSHTTPCookie::cookieWithProperties(std::mem::transmute::<&NSDictionary<NSString, AnyObject>, &NSDictionary<objc2_foundation::NSHTTPCookiePropertyKey, AnyObject>>(&dict)) }
}

pub fn import_cookies(profile: &Path) -> Result<usize, String> {
    let cookies = read_cookies(profile)?;
    let store = crate::app::data_store();
    let jar = unsafe { store.httpCookieStore() };
    let mut n = 0;
    for c in &cookies {
        if let Some(ck) = to_ns_cookie(c) {
            let done = RcBlock::new(|| {});
            unsafe { jar.setCookie_completionHandler(&ck, Some(&done)) };
            n += 1;
        }
    }
    Ok(n)
}

// ---------------- UI ----------------

fn confirm(mtm: MainThreadMarker, first_run: bool) -> bool {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(ns_string!("Import from Helium?"));
    alert.setInformativeText(&NSString::from_str(&format!(
        "Hush can copy your “{SOURCE_PROFILE}” profile into the “{}” profile: bookmarks, history, extensions and logins (cookies).\n\nmacOS will ask to let Hush read “Helium Storage Key” from your keychain. Click “Allow” so your logins come over. Nothing leaves this Mac.",
        store::PROFILE
    )));
    alert.addButtonWithTitle(ns_string!("Import"));
    alert.addButtonWithTitle(&NSString::from_str(if first_run { "Skip" } else { "Cancel" }));
    alert.runModal() == NSAlertFirstButtonReturn
}

fn run(mtm: MainThreadMarker) {
    let Some(profile) = source_profile() else {
        let a = NSAlert::new(mtm);
        a.setMessageText(ns_string!("Helium profile not found"));
        a.runModal();
        return;
    };
    let bm = import_bookmarks(&profile);
    let hist = import_history(&profile);
    let exts = import_extensions(&profile);
    let cookies = import_cookies(&profile);
    store::update_settings(|s| {
        s.imported_helium = true;
        s.extensions_imported = true;
    });
    crate::app::bookmarks_changed();
    let summary = format!(
        "{bm} bookmarks, {hist} history entries, {} extensions ({}), {}.",
        exts.len(),
        if exts.is_empty() { "none new".into() } else { exts.join(", ") },
        match cookies {
            Ok(n) => format!("{n} logins/cookies"),
            Err(e) => format!("cookies skipped: {e}"),
        }
    );
    eprintln!("hush: import: {summary}");
    let a = NSAlert::new(mtm);
    a.setMessageText(ns_string!("Imported from Helium"));
    a.setInformativeText(&NSString::from_str(&format!("{summary}\n\nExtension data (like Bitwarden or Phantom logins) stays in Helium. Sign in to those extensions again in Hush.")));
    a.runModal();
}

pub fn run_first_time(mtm: MainThreadMarker) {
    if source_profile().is_none() {
        store::update_settings(|s| s.imported_helium = true);
        return;
    }
    if std::env::var("HUSH_AUTO_IMPORT").is_ok() || confirm(mtm, true) {
        run(mtm);
    } else {
        store::update_settings(|s| s.imported_helium = true);
    }
}

pub fn run_interactive(mtm: MainThreadMarker) {
    if confirm(mtm, false) {
        run(mtm);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_profile() {
        if let Some(p) = super::source_profile() {
            assert!(p.join("Bookmarks").exists() || p.join("History").exists());
        }
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn v10(hex_ct: &str) -> Vec<u8> {
        [b"v10".as_slice(), &hex(hex_ct)].concat()
    }

    #[test]
    fn key() {
        // Reference: python3 hashlib.pbkdf2_hmac('sha1', b'hunter2', b'saltysalt', 1003, 16)
        assert_eq!(super::derive_key("hunter2").to_vec(), hex("d8c06cf75405c9b9211eb59a00dfbb16"));
    }

    #[test]
    fn decrypt_cookie() {
        // Ciphertexts from `openssl enc -aes-128-cbc` with that key and an IV of 16 spaces.
        let key = super::derive_key("hunter2");
        assert_eq!(super::decrypt(&v10("dfe1e8eab0ee5eebd9ef2f8ba57b077a"), &key, false).unwrap(), "session=abc123");
        // DB version >= 24: the value is prefixed with a 32-byte SHA-256 of the host.
        let hashed = v10("5da8a47d79377e2c19bd3316bb82e531a16840babaf7d1cac4234fd32bf1da2ee3e077a4d1aea331e4af67f9fb841aed");
        assert_eq!(super::decrypt(&hashed, &key, true).unwrap(), "v=1");
        assert_eq!(super::decrypt(&hashed, &key, false).unwrap(), format!("{}v=1", "h".repeat(32)));
        // No v10 prefix, wrong key, truncated or empty input: None, no panic.
        assert!(super::decrypt(&hex("dfe1e8eab0ee5eebd9ef2f8ba57b077a"), &key, false).is_none());
        assert!(super::decrypt(&v10("dfe1e8eab0ee5eebd9ef2f8ba57b077a"), &super::derive_key("wrong"), false).is_none());
        assert!(super::decrypt(&v10("dfe1e8eab0ee5eebd9ef"), &key, false).is_none());
        assert!(super::decrypt(b"v10", &key, false).is_none());
        assert!(super::decrypt(b"", &key, false).is_none());
        // Short plaintext with strip_hash: returned as is rather than panicking.
        assert_eq!(super::decrypt(&v10("dfe1e8eab0ee5eebd9ef2f8ba57b077a"), &key, true).unwrap(), "session=abc123");
    }

    #[test]
    fn expiry() {
        // 2024-01-01T00:00:00Z = 1704067200 Unix seconds.
        assert_eq!(super::chrome_expiry((1_704_067_200 + super::CHROME_EPOCH_OFFSET) * 1_000_000, true), Some(1_704_067_200));
        assert_eq!(super::chrome_expiry(13_350_000_000_000_000, false), None);
        assert_eq!(super::chrome_expiry(0, true), None);
    }

    #[test]
    fn profile_by_name() {
        let state: serde_json::Value = serde_json::from_str(r#"{"profile": {"info_cache": {
            "Default": {"name": "Person 1"}, "Profile 1": {"name": "Brady Main"}, "Profile 2": {"name": "Work"}}}}"#).unwrap();
        let cache = state["profile"]["info_cache"].as_object().unwrap();
        assert_eq!(super::profile_dir_named(cache, "Brady Main").as_deref(), Some("Profile 1"));
        // Renamed or missing: None, not the first profile in the list.
        assert_eq!(super::profile_dir_named(cache, "Brady"), None);
        assert_eq!(super::profile_dir_named(cache, "Default"), None);
    }

    #[test]
    fn newest_version_folder() {
        let newest = |names: &[&'static str]| names.iter().copied().max_by_key(|n| super::version_key(n));
        assert_eq!(newest(&["9.1.0_0", "10.0.0_0"]), Some("10.0.0_0"));
        assert_eq!(newest(&["10.0.0_0", "9.1.0_0"]), Some("10.0.0_0"));
        assert_eq!(newest(&["1.2.3_0", "1.2.3_1"]), Some("1.2.3_1"));
        assert_eq!(newest(&["1.10_0", "1.9_0"]), Some("1.10_0"));
        assert_eq!(newest(&["2.0_0", "junk"]), Some("2.0_0"));
    }

    #[test]
    fn other_bookmarks_no_duplicates() {
        let bm = |n: &str, u: &str| super::Bookmark { name: n.into(), url: Some(u.into()), children: vec![] };
        let mut root = super::Bookmark { name: String::new(), url: None, children: vec![bm("Bar", "https://bar.com/")] };
        let other = || vec![bm("A", "https://a.com/"), bm("B", "https://b.com/")];
        super::merge_other(&mut root, other());
        super::merge_other(&mut root, other());
        assert_eq!(root.children.len(), 2);
        assert_eq!(root.children[1].name, "Other Bookmarks");
        assert_eq!(root.children[1].children.len(), 2);
        // A later import with a new bookmark adds only that one.
        let mut more = other();
        more.push(bm("C", "https://c.com/"));
        super::merge_other(&mut root, more);
        assert_eq!(root.children.len(), 2);
        assert_eq!(root.children[1].children.len(), 3);
        // Nothing in Other: no folder created.
        let mut empty = super::Bookmark { name: String::new(), url: None, children: vec![] };
        super::merge_other(&mut empty, vec![]);
        assert!(empty.children.is_empty());
    }

    #[test]
    fn bookmarks() {
        let v: serde_json::Value = serde_json::from_str(r#"{"type": "folder", "name": "Bar", "children": [
            {"type": "url", "name": "A", "url": "https://a.com/"},
            {"type": "url", "name": "JS", "url": "javascript:alert(1)"},
            {"type": "url", "name": "Chrome", "url": "chrome://settings"},
            {"type": "url", "name": "No url"},
            {"type": "weird"},
            {"type": "folder", "name": "Sub", "children": [{"type": "url", "name": "B", "url": "http://b.com/"}]},
            {"type": "folder", "name": "Empty"}
        ]}"#).unwrap();
        let b = super::convert_node(&v).unwrap();
        assert_eq!(b.name, "Bar");
        let names: Vec<&str> = b.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["A", "Sub", "Empty"]);
        assert_eq!(b.children[1].children[0].url.as_deref(), Some("http://b.com/"));
        assert!(super::convert_node(&serde_json::json!({"name": "no type"})).is_none());
    }
}
