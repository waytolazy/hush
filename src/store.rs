//! Profile storage: ~/Library/Application Support/Hush/root

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::rc::Rc;
use std::path::PathBuf;

pub const PROFILE: &str = "root";

pub fn profile_dir() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME");
    let name = std::env::var("HUSH_PROFILE").unwrap_or_else(|_| PROFILE.to_string());
    let dir = PathBuf::from(home).join("Library/Application Support/Hush").join(name);
    if !dir.exists() {
        std::fs::create_dir_all(&dir).ok();
        // Only this user can read the profile.
        use std::os::unix::fs::PermissionsExt;
        let parent = dir.parent().unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).ok();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok();
    }
    dir
}

fn load<T: for<'de> Deserialize<'de> + Default>(name: &str) -> T {
    load_from(&profile_dir(), name)
}

/// Missing file: default. Existing but unparsable file: moved aside to `<name>.bad` (so the
/// next save can't overwrite it) and logged, then default.
fn load_from<T: for<'de> Deserialize<'de> + Default>(dir: &std::path::Path, name: &str) -> T {
    let path = dir.join(name);
    let Ok(bytes) = std::fs::read(&path) else { return T::default() };
    match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let bad = dir.join(format!("{name}.bad"));
            eprintln!("hush: {} unreadable ({e}); moved to {}", path.display(), bad.display());
            std::fs::rename(&path, &bad).ok();
            T::default()
        }
    }
}

/// Like `load_from` for settings, but keeps identity-critical fields (store IDs, import flags,
/// disabled extensions, extension site access) from a damaged file when they are individually still readable.
fn load_settings_from(dir: &std::path::Path) -> Settings {
    let path = dir.join("settings.json");
    let raw = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let mut s: Settings = load_from(dir, "settings.json");
    if let Some(v) = raw {
        // Only reached with a damaged file if the strict parse failed (file was moved aside).
        if !path.exists() {
            let field = |k: &str| v.get(k).cloned();
            let d = Settings::default();
            s.extension_store_id = field("extension_store_id").and_then(|x| serde_json::from_value(x).ok()).unwrap_or(d.extension_store_id);
            s.data_store_id = field("data_store_id").and_then(|x| serde_json::from_value(x).ok()).unwrap_or(d.data_store_id);
            s.imported_helium = field("imported_helium").and_then(|x| x.as_bool()).unwrap_or(d.imported_helium);
            s.extensions_imported = field("extensions_imported").and_then(|x| x.as_bool()).unwrap_or(d.extensions_imported);
            s.disabled_extensions = field("disabled_extensions").and_then(|x| serde_json::from_value(x).ok()).unwrap_or(d.disabled_extensions);
            // Site-access limits narrow what extensions may touch; losing them would widen access.
            s.ext_site_access = field("ext_site_access").and_then(|x| serde_json::from_value(x).ok()).unwrap_or(d.ext_site_access);
        }
    }
    s
}

fn save<T: Serialize>(name: &str, v: &T) {
    let path = profile_dir().join(name);
    let tmp = path.with_extension("tmp");
    if let Ok(b) = serde_json::to_vec_pretty(v) {
        let written = std::fs::File::create(&tmp).and_then(|mut f| {
            use std::io::Write;
            f.write_all(&b)?;
            f.sync_all()
        });
        if written.is_ok() {
            std::fs::rename(tmp, path).ok();
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Bookmark {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Bookmark>,
}

impl Bookmark {
    pub fn is_folder(&self) -> bool {
        self.url.is_none()
    }
    pub fn contains_url(&self, u: &str) -> bool {
        self.url.as_deref() == Some(u) || self.children.iter().any(|c| c.contains_url(u))
    }
    pub fn remove_url(&mut self, u: &str) -> bool {
        let before = self.children.len();
        self.children.retain(|c| c.url.as_deref() != Some(u));
        let mut removed = before != self.children.len();
        for c in &mut self.children {
            removed |= c.remove_url(u);
        }
        removed
    }
    pub fn flatten<'a>(&'a self, out: &mut Vec<&'a Bookmark>) {
        if self.url.is_some() {
            out.push(self);
        }
        for c in &self.children {
            c.flatten(out);
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Shortcut {
    pub title: String,
    pub url: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SessionTab {
    pub url: String,
    pub title: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Session {
    pub tabs: Vec<SessionTab>,
    pub active: usize,
}

/// Which sites an extension may run on (see ext.rs). An extension with no entry gets its default.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct SiteAccess {
    /// Every site the extension asks for. Off: only `hosts`; its requests for all sites are denied.
    #[serde(default)]
    pub all: bool,
    /// Hostnames the extension may run on when `all` is off.
    #[serde(default)]
    pub hosts: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Settings {
    #[serde(default)]
    pub imported_helium: bool,
    #[serde(default)]
    pub extensions_imported: bool,
    #[serde(default)]
    pub data_store_id: Option<String>,
    #[serde(default)]
    pub extension_store_id: Option<String>,
    #[serde(default = "yes")]
    pub show_bookmarks_bar: bool,
    #[serde(default)]
    pub blocker_allowlist: Vec<String>,
    #[serde(default)]
    pub disabled_extensions: Vec<String>,
    /// Per-extension site access, by extension id.
    #[serde(default)]
    pub ext_site_access: std::collections::BTreeMap<String, SiteAccess>,
    /// WebRTC (RTCPeerConnection). Off: sites can't use STUN to learn your IP; video calls won't work.
    #[serde(default)]
    pub allow_webrtc: bool,
    /// On quit, delete cookies and site storage for every site not in `keep_site_data`.
    #[serde(default)]
    pub clear_on_quit: bool,
    /// Registrable domains (e.g. "google.com") whose data survives clear-on-quit.
    #[serde(default)]
    pub keep_site_data: Vec<String>,
    /// HTTPS-Only: when a site has no working HTTPS, show a warning instead of silently using http.
    #[serde(default = "yes")]
    pub https_only: bool,
    /// Block Google ad/analytics hosts everywhere, overriding the lists' site exceptions.
    #[serde(default = "yes")]
    pub block_google_ads: bool,
}

fn yes() -> bool {
    true
}

/// Must match the serde field defaults above.
impl Default for Settings {
    fn default() -> Self {
        Settings {
            imported_helium: false,
            extensions_imported: false,
            data_store_id: None,
            extension_store_id: None,
            show_bookmarks_bar: true,
            blocker_allowlist: Vec::new(),
            disabled_extensions: Vec::new(),
            ext_site_access: std::collections::BTreeMap::new(),
            allow_webrtc: false,
            clear_on_quit: false,
            keep_site_data: Vec::new(),
            https_only: true,
            block_google_ads: true,
        }
    }
}

thread_local! {
    static BOOKMARKS: RefCell<Option<Rc<Bookmark>>> = const { RefCell::new(None) };
    static SETTINGS: RefCell<Option<Settings>> = const { RefCell::new(None) };
    static HISTORY: RefCell<Option<Connection>> = const { RefCell::new(None) };
}

/// A copy of the bookmark tree. To only read it, `with_bookmarks` avoids the copy.
pub fn bookmarks() -> Bookmark {
    with_bookmarks(Bookmark::clone)
}

/// Run `f` on the bookmark tree (loaded on first use), without copying it. No borrow of the cache is
/// held while `f` runs (it gets a shared snapshot), so `f` may call `with_bookmarks`, `bookmarks` or
/// even `set_bookmarks`; a `set_bookmarks` inside `f` is not visible to the `&Bookmark` `f` already has.
pub fn with_bookmarks<R>(f: impl FnOnce(&Bookmark) -> R) -> R {
    let root = BOOKMARKS.with(|b| {
        if let Some(r) = b.borrow().as_ref() {
            return Rc::clone(r);
        }
        let mut root: Bookmark = load("bookmarks.json");
        if root.name.is_empty() {
            root.name = "Bookmarks Bar".into();
        }
        let root = Rc::new(root);
        *b.borrow_mut() = Some(Rc::clone(&root));
        root
    });
    f(&root)
}

pub fn set_bookmarks(root: Bookmark) {
    save("bookmarks.json", &root);
    BOOKMARKS.with(|b| *b.borrow_mut() = Some(Rc::new(root)));
}

pub fn settings() -> Settings {
    SETTINGS.with(|s| s.borrow_mut().get_or_insert_with(|| {
        load_settings_from(&profile_dir())
    }).clone())
}

pub fn update_settings(f: impl FnOnce(&mut Settings)) {
    let mut s = settings();
    f(&mut s);
    save("settings.json", &s);
    SETTINGS.with(|c| *c.borrow_mut() = Some(s));
}

pub fn shortcuts() -> Vec<Shortcut> {
    load("shortcuts.json")
}

pub fn set_shortcuts(v: &[Shortcut]) {
    save("shortcuts.json", &v);
}

fn with_history<R>(f: impl FnOnce(&Connection) -> R) -> Option<R> {
    HISTORY.with(|h| {
        let mut h = h.borrow_mut();
        if h.is_none() {
            let conn = Connection::open(profile_dir().join("history.sqlite")).ok()?;
            conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE IF NOT EXISTS history(
                    url TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '',
                    visits INTEGER NOT NULL DEFAULT 1, last_visit INTEGER NOT NULL);
                 CREATE INDEX IF NOT EXISTS history_last ON history(last_visit);",
            )
            .ok()?;
            *h = Some(conn);
        }
        Some(f(h.as_ref().unwrap()))
    })
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn record_visit(url: &str, title: &str) {
    if !url.starts_with("http") {
        return;
    }
    with_history(|c| {
        c.execute(
            "INSERT INTO history(url,title,visits,last_visit) VALUES(?1,?2,1,?3)
             ON CONFLICT(url) DO UPDATE SET visits=visits+1, last_visit=?3,
               title=CASE WHEN ?2<>'' THEN ?2 ELSE title END",
            params![url, title, now()],
        )
        .ok()
    });
}

pub fn update_title(url: &str, title: &str) {
    if title.is_empty() {
        return;
    }
    with_history(|c| c.execute("UPDATE history SET title=?2 WHERE url=?1", params![url, title]).ok());
}

pub fn import_history(rows: &[(String, String, i64, i64)]) {
    with_history(|c| {
        let tx = c.unchecked_transaction().ok()?;
        {
            let mut st = tx
                .prepare(
                    "INSERT INTO history(url,title,visits,last_visit) VALUES(?1,?2,?3,?4)
                     ON CONFLICT(url) DO UPDATE SET visits=max(visits,?3), last_visit=max(last_visit,?4)",
                )
                .ok()?;
            for (u, t, v, l) in rows {
                st.execute(params![u, t, v, l]).ok();
            }
        }
        tx.commit().ok()
    });
}

#[derive(Clone, Debug)]
pub struct Suggestion {
    pub title: String,
    pub url: String,
}

/// Local-only suggestions: bookmarks first, then history ranked by visits and recency.
pub fn suggest(q: &str, limit: usize) -> Vec<Suggestion> {
    let q = q.trim();
    if q.is_empty() {
        return vec![];
    }
    let ql = q.to_lowercase();
    // Called on every keystroke: look at the bookmarks in place instead of copying the whole tree.
    let mut out: Vec<Suggestion> = with_bookmarks(|root| bookmark_matches(root, &ql));
    let like = format!("%{}%", q.replace(['%', '_'], ""));
    let prefix_a = format!("https://{}%", q);
    let prefix_b = format!("https://www.{}%", q);
    with_history(|c| {
        let mut st = c
            .prepare(
                "SELECT url,title FROM history WHERE url LIKE ?1 OR title LIKE ?1
                 ORDER BY (url LIKE ?2 OR url LIKE ?3) DESC,
                          visits * 1.0 / (1 + (strftime('%s','now') - last_visit) / 604800.0) DESC
                 LIMIT ?4",
            )
            .ok()?;
        let rows = st
            .query_map(params![like, prefix_a, prefix_b, limit as i64 * 2], |r| {
                Ok(Suggestion { url: r.get(0)?, title: r.get(1)? })
            })
            .ok()?;
        for s in rows.flatten() {
            if !out.iter().any(|o| o.url == s.url) {
                out.push(s);
            }
        }
        Some(())
    });
    out.truncate(limit);
    out
}

/// The first two bookmarks whose name contains `ql` or whose address starts with it (`ql` is lower-case).
fn bookmark_matches(root: &Bookmark, ql: &str) -> Vec<Suggestion> {
    let mut flat = vec![];
    root.flatten(&mut flat);
    flat.into_iter()
        .filter(|b| b.name.to_lowercase().contains(ql) || strip_scheme(b.url.as_deref().unwrap_or("")).starts_with(ql))
        .take(2)
        .map(|b| Suggestion { title: b.name.clone(), url: b.url.clone().unwrap_or_default() })
        .collect()
}

fn strip_scheme(u: &str) -> String {
    let u = u.split_once("://").map(|x| x.1).unwrap_or(u);
    u.strip_prefix("www.").unwrap_or(u).to_lowercase()
}

pub fn clear_history() {
    with_history(|c| c.execute("DELETE FROM history", []).ok());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hush-store-test-{n}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn bookmarks_are_matched_in_place() {
        let leaf = |name: &str, url: &str| Bookmark { name: name.into(), url: Some(url.into()), children: vec![] };
        let tree = Bookmark {
            name: "Bookmarks Bar".into(),
            url: None,
            children: vec![
                leaf("Rust Docs", "https://www.rust-lang.org/"),
                Bookmark { name: "Folder".into(), url: None, children: vec![leaf("Hush", "https://hush.example/"), leaf("Other", "https://rustacean.net/x"), leaf("Rusty", "https://c.example/")] },
            ],
        };
        // Seed the in-memory copy (the real one would load the profile's bookmarks.json).
        BOOKMARKS.with(|b| *b.borrow_mut() = Some(Rc::new(tree.clone())));
        let hits = with_bookmarks(|root| bookmark_matches(root, "rust"));
        // Name contains it, or the address (minus scheme and www.) starts with it; two at most, in tree order.
        assert_eq!(hits.iter().map(|s| (s.title.as_str(), s.url.as_str())).collect::<Vec<_>>(), [("Rust Docs", "https://www.rust-lang.org/"), ("Other", "https://rustacean.net/x")]);
        assert_eq!(with_bookmarks(|root| bookmark_matches(root, "hush.ex")).len(), 1);
        assert!(with_bookmarks(|root| bookmark_matches(root, "nothing")).is_empty());
        assert_eq!(bookmarks().children.len(), tree.children.len(), "bookmarks() still hands out a copy");
        assert!(with_bookmarks(|root| root.contains_url("https://c.example/")));
        // Re-entrant use doesn't trip the cache's RefCell (a panic would abort the browser).
        assert_eq!(with_bookmarks(|outer| with_bookmarks(|inner| outer.children.len() + bookmarks().children.len() + inner.children.len())), 3 * tree.children.len());
    }

    #[test]
    fn default_settings_are_private() {
        let s = Settings::default();
        assert!(s.https_only && s.block_google_ads && s.show_bookmarks_bar);
        let from_json: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(from_json.https_only, s.https_only);
    }

    #[test]
    fn zero_length_file_is_quarantined_with_private_defaults() {
        let d = tmpdir("zero");
        std::fs::write(d.join("settings.json"), b"").unwrap();
        let s = load_settings_from(&d);
        assert!(s.https_only && s.block_google_ads);
        assert!(d.join("settings.json.bad").exists());
        assert!(!d.join("settings.json").exists());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn wrong_typed_field_keeps_store_id_and_disabled_list() {
        let d = tmpdir("type");
        std::fs::write(
            d.join("settings.json"),
            br#"{"extension_store_id":"ABC","disabled_extensions":["x"],"ext_site_access":{"e1":{"all":false,"hosts":["a.com"]}},"imported_helium":true,"blocker_allowlist":null}"#,
        )
        .unwrap();
        let s = load_settings_from(&d);
        assert_eq!(s.extension_store_id.as_deref(), Some("ABC"));
        assert_eq!(s.disabled_extensions, vec!["x".to_string()]);
        assert_eq!(s.ext_site_access["e1"], SiteAccess { all: false, hosts: vec!["a.com".into()] });
        assert!(s.imported_helium && s.https_only);
        assert!(d.join("settings.json.bad").exists());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn missing_file_gives_defaults_without_bad_file() {
        let d = tmpdir("missing");
        let s = load_settings_from(&d);
        assert!(s.https_only);
        assert!(!d.join("settings.json.bad").exists());
        std::fs::remove_dir_all(&d).ok();
    }
}
