//! Profile storage: ~/Library/Application Support/Hush/root

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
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
    std::fs::read(profile_dir().join(name))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save<T: Serialize>(name: &str, v: &T) {
    let path = profile_dir().join(name);
    let tmp = path.with_extension("tmp");
    if let Ok(b) = serde_json::to_vec_pretty(v) {
        if std::fs::write(&tmp, b).is_ok() {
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

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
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

thread_local! {
    static BOOKMARKS: RefCell<Option<Bookmark>> = const { RefCell::new(None) };
    static SETTINGS: RefCell<Option<Settings>> = const { RefCell::new(None) };
    static HISTORY: RefCell<Option<Connection>> = const { RefCell::new(None) };
}

pub fn bookmarks() -> Bookmark {
    BOOKMARKS.with(|b| {
        b.borrow_mut()
            .get_or_insert_with(|| {
                let mut root: Bookmark = load("bookmarks.json");
                if root.name.is_empty() {
                    root.name = "Bookmarks Bar".into();
                }
                root
            })
            .clone()
    })
}

pub fn set_bookmarks(root: Bookmark) {
    save("bookmarks.json", &root);
    BOOKMARKS.with(|b| *b.borrow_mut() = Some(root));
}

pub fn settings() -> Settings {
    SETTINGS.with(|s| s.borrow_mut().get_or_insert_with(|| {
        let mut s: Settings = load("settings.json");
        if std::fs::metadata(profile_dir().join("settings.json")).is_err() {
            s.show_bookmarks_bar = true;
            s.https_only = true;
            s.block_google_ads = true;
        }
        s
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
    let mut out: Vec<Suggestion> = Vec::new();
    let root = bookmarks();
    let mut flat = vec![];
    root.flatten(&mut flat);
    for b in flat {
        let u = b.url.as_deref().unwrap_or("");
        if b.name.to_lowercase().contains(&ql) || strip_scheme(u).starts_with(&ql) {
            out.push(Suggestion { title: b.name.clone(), url: u.into() });
            if out.len() >= 2 {
                break;
            }
        }
    }
    let like = format!("%{}%", q.replace('%', "").replace('_', ""));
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

fn strip_scheme(u: &str) -> String {
    let u = u.split_once("://").map(|x| x.1).unwrap_or(u);
    u.strip_prefix("www.").unwrap_or(u).to_lowercase()
}

pub fn clear_history() {
    with_history(|c| c.execute("DELETE FROM history", []).ok());
}
