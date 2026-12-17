//! Chrome-compatible native messaging for Chrome-build extensions (PROTOTYPE).
//!
//! `runtime.sendNativeMessage(host, msg)` reaches `webExtensionController:sendMessage:toApplicationWithIdentifier:...`
//! with `host` as the application identifier; `runtime.connectNative(host)` reaches
//! `webExtensionController:connectUsingMessagePort:...` with a `WKWebExtensionMessagePort` whose
//! `applicationIdentifier` is `host`. We then do what Chrome does: look the host's JSON manifest up in the
//! NativeMessagingHosts directories, check `allowed_origins` has `chrome-extension://<chrome id>/`, launch
//! `path <origin>` with stdin/stdout pipes and speak the length-prefixed JSON protocol (4 bytes, native
//! endian, then UTF-8 JSON; host -> browser messages are limited to 1 MiB).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::Message;
use objc2_foundation::{ns_string, NSData, NSDictionary, NSError, NSJSONReadingOptions, NSJSONSerialization, NSJSONWritingOptions, NSString};
use objc2_web_kit::WKWebExtensionMessagePort;

/// Largest message a host may send to the browser (Chrome: 1 MiB).
pub const MAX_FROM_HOST: usize = 1024 * 1024;
/// A host that has not answered a one-shot message in this long is killed.
const ONE_SHOT_TIMEOUT: Duration = Duration::from_secs(60);
/// Hosts alive at once.
const MAX_HOSTS: usize = 16;

#[derive(Debug, Clone, PartialEq)]
pub enum NmError {
    InvalidName,
    NotFound,
    Forbidden,
    Spawn(String),
    Exited,
    TooLarge,
    Protocol,
    Busy,
}

impl NmError {
    /// The strings Chrome puts in `chrome.runtime.lastError`.
    pub fn message(&self) -> String {
        match self {
            NmError::InvalidName => "Invalid native messaging host name specified.".into(),
            NmError::NotFound => "Specified native messaging host not found.".into(),
            NmError::Forbidden => "Access to the specified native messaging host is forbidden.".into(),
            NmError::Spawn(e) => format!("Failed to start native messaging host: {e}"),
            NmError::Exited => "Native host has exited.".into(),
            NmError::TooLarge => "Native Messaging host tried sending a message that is too large.".into(),
            NmError::Protocol => "Error when communicating with the native messaging host.".into(),
            NmError::Busy => "Too many native messaging hosts are running.".into(),
        }
    }
}

// ---------------- host lookup ----------------

#[derive(Debug, Clone, PartialEq)]
pub struct Host {
    pub name: String,
    pub path: PathBuf,
    /// `chrome-extension://<id>/`, the single argument Chrome passes on macOS/Linux.
    pub origin: String,
}

/// Chrome: lower-case letters, digits, underscore and dots; no leading/trailing/double dots.
pub fn valid_host_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 255
        && !n.starts_with('.')
        && !n.ends_with('.')
        && !n.contains("..")
        && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'.')
}

/// Directories searched, in order. Hush's own first, then the browsers Hush imports from, then Chrome's.
pub fn search_dirs(home: &Path) -> Vec<PathBuf> {
    let a = home.join("Library/Application Support");
    vec![
        a.join("Hush/NativeMessagingHosts"),
        a.join("net.imput.helium/NativeMessagingHosts"),
        a.join("Google/Chrome/NativeMessagingHosts"),
        a.join("Chromium/NativeMessagingHosts"),
        a.join("BraveSoftware/Brave-Browser/NativeMessagingHosts"),
        PathBuf::from("/Library/Google/Chrome/NativeMessagingHosts"),
        PathBuf::from("/Library/Application Support/Chromium/NativeMessagingHosts"),
        PathBuf::from("/Library/Application Support/BraveSoftware/Brave-Browser/NativeMessagingHosts"),
    ]
}

/// Finds host `name` for the extension whose Chrome id is `chrome_id`. The first manifest found wins (as in
/// Chrome); it must name itself, be `stdio`, have an absolute `path` and list the extension's origin.
pub fn find_host(name: &str, chrome_id: &str, dirs: &[PathBuf]) -> Result<Host, NmError> {
    if !valid_host_name(name) {
        return Err(NmError::InvalidName);
    }
    let origin = format!("chrome-extension://{chrome_id}/");
    let uid = unsafe { getuid() };
    for d in dirs {
        let file = d.join(format!("{name}.json"));
        let Ok(mut f) = std::fs::File::open(&file) else { continue };
        // A manifest anyone else can write could point a host at any program. Checked on the file that is
        // read (one open), so it can't be swapped between the check and the read.
        let Ok(meta) = f.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        if !trusted(&meta, uid) {
            return Err(NmError::Forbidden);
        }
        let mut text = String::new();
        if f.read_to_string(&mut text).is_err() {
            continue;
        }
        let Ok(m) = serde_json::from_str::<serde_json::Value>(&text) else { return Err(NmError::NotFound) };
        let path = m.get("path").and_then(|p| p.as_str()).map(PathBuf::from);
        let ok = m.get("name").and_then(|n| n.as_str()) == Some(name)
            && m.get("type").and_then(|t| t.as_str()) == Some("stdio")
            && path.as_ref().is_some_and(|p| p.is_absolute());
        if !ok {
            return Err(NmError::NotFound);
        }
        let allowed = m.get("allowed_origins").and_then(|a| a.as_array()).is_some_and(|a| a.iter().any(|o| o.as_str() == Some(origin.as_str())));
        if !allowed {
            return Err(NmError::Forbidden);
        }
        let path = path.unwrap();
        match std::fs::metadata(&path) {
            Ok(b) if b.is_file() && b.permissions().mode() & 0o111 != 0 && trusted(&b, uid) => {}
            Ok(_) => return Err(NmError::Forbidden),
            Err(_) => return Err(NmError::NotFound),
        }
        return Ok(Host { name: name.into(), path, origin });
    }
    Err(NmError::NotFound)
}

unsafe extern "C" {
    fn getuid() -> u32;
}

/// Owned by the user or root, and not writable by group or others.
pub fn trusted(m: &std::fs::Metadata, uid: u32) -> bool {
    (m.uid() == uid || m.uid() == 0) && m.permissions().mode() & 0o022 == 0
}

/// The Chrome extension id a manifest `key` (base64 of the DER public key) stands for: the first 16 bytes of
/// its SHA-256, each nibble written as a letter a-p.
pub fn id_from_key(key_b64: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    let der = base64_decode(key_b64)?;
    Some(Sha256::digest(&der)[..16].iter().flat_map(|b| [b >> 4, b & 15]).map(|n| (b'a' + n) as char).collect())
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

// ---------------- framing ----------------

pub fn frame(json: &[u8]) -> Option<Vec<u8>> {
    let len = u32::try_from(json.len()).ok()?;
    let mut v = Vec::with_capacity(json.len() + 4);
    v.extend_from_slice(&len.to_ne_bytes());
    v.extend_from_slice(json);
    Some(v)
}

/// Reads one message. `Ok(None)` is a clean end of stream between messages.
pub fn read_frame(r: &mut impl Read, max: usize) -> Result<Option<Vec<u8>>, NmError> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut len[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(NmError::Protocol),
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err(NmError::Protocol),
        }
    }
    let n = u32::from_ne_bytes(len) as usize;
    if n > max {
        return Err(NmError::TooLarge);
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).map_err(|_| NmError::Protocol)?;
    Ok(Some(buf))
}

// ---------------- running a host ----------------

fn dev() -> bool {
    std::env::var("HUSH_DEV_SCRIPT").is_ok()
}

fn spawn(h: &Host) -> Result<Child, NmError> {
    let stderr = if dev() { Stdio::inherit() } else { Stdio::null() };
    Command::new(&h.path)
        .arg(&h.origin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .map_err(|e| NmError::Spawn(e.to_string()))
}

/// Closes the host politely (its stdin is already closed), then kills it if it has not gone in a second.
fn reap(child: Arc<Mutex<Child>>) {
    std::thread::spawn(move || {
        for _ in 0..10 {
            if matches!(child.lock().unwrap().try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let mut c = child.lock().unwrap();
        c.kill().ok();
        c.wait().ok();
    });
}

// ---------------- main-thread plumbing ----------------

unsafe extern "C" {
    static _dispatch_main_q: u8;
    fn dispatch_async_f(queue: *const u8, ctx: *mut c_void, work: extern "C" fn(*mut c_void));
}

extern "C" fn run_boxed(p: *mut c_void) {
    let f = unsafe { Box::from_raw(p as *mut Box<dyn FnOnce() + Send>) };
    f();
}

fn to_main(f: impl FnOnce() + Send + 'static) {
    let b: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(f));
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, Box::into_raw(b) as *mut c_void, run_boxed) };
}

pub fn ns_error(msg: &str) -> Retained<NSError> {
    let text = NSString::from_str(msg);
    let info = NSDictionary::from_slices(&[unsafe { objc2_foundation::NSLocalizedDescriptionKey }], &[&*text]);
    let info: &NSDictionary<NSString, AnyObject> = unsafe { &*(&*info as *const NSDictionary<NSString, NSString> as *const NSDictionary<NSString, AnyObject>) };
    unsafe { NSError::errorWithDomain_code_userInfo(ns_string!("HushNativeMessaging"), 1, Some(info)) }
}

/// JSON text from the page -> Foundation object for WebKit.
pub fn json_to_object(bytes: &[u8]) -> Option<Retained<AnyObject>> {
    let data = NSData::with_bytes(bytes);
    NSJSONSerialization::JSONObjectWithData_options_error(&data, NSJSONReadingOptions(1 << 2)).ok()
}

pub fn object_to_json(obj: &AnyObject) -> Option<Vec<u8>> {
    let data = unsafe { NSJSONSerialization::dataWithJSONObject_options_error(obj, NSJSONWritingOptions(1 << 2)) }.ok()?;
    Some(data.to_vec())
}

// ---------------- connectNative ----------------

struct Conn {
    port: Retained<WKWebExtensionMessagePort>,
    tx: Option<mpsc::Sender<Vec<u8>>>,
    child: Arc<Mutex<Child>>,
}

type Reply = RcBlock<dyn Fn(*mut AnyObject, *mut NSError)>;

thread_local! {
    static CONNS: RefCell<HashMap<u64, Conn>> = RefCell::new(HashMap::new());
    static NEXT: Cell<u64> = const { Cell::new(1) };
    static REPLIES: RefCell<HashMap<u64, Reply>> = RefCell::new(HashMap::new());
}

/// Hosts running: connections, and one-shot messages waiting for their reply.
pub fn live_hosts() -> usize {
    CONNS.with(|c| c.borrow().len()) + REPLIES.with(|r| r.borrow().len())
}

fn close(id: u64) {
    if let Some(c) = CONNS.with(|c| c.borrow_mut().remove(&id)) {
        drop(c.tx); // closes the host's stdin
        reap(c.child);
        if dev() { eprintln!("hush: native host connection {id} closed"); }
    }
}

/// Handles `connectUsingMessagePort`. `chrome_id` is the extension's Chrome id (None for extensions that
/// have none, e.g. Safari app extensions). Calls `done` with nil once the host runs, or with the error.
pub fn connect(port: &WKWebExtensionMessagePort, chrome_id: Option<&str>, done: &block2::DynBlock<dyn Fn(*mut NSError)>) {
    let fail = |e: NmError| {
        if dev() { eprintln!("hush: native connect failed: {e:?}"); }
        done.call((Retained::as_ptr(&ns_error(&e.message())) as *mut NSError,));
    };
    let Some(chrome_id) = chrome_id else { return fail(NmError::Forbidden) };
    let Some(name) = (unsafe { port.applicationIdentifier() }).map(|n| n.to_string()) else { return fail(NmError::InvalidName) };
    if live_hosts() >= MAX_HOSTS {
        return fail(NmError::Busy);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let host = match find_host(&name, chrome_id, &search_dirs(Path::new(&home))) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let mut child = match spawn(&host) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    if dev() { eprintln!("hush: native connect {name}: started {:?} pid {} origin {}", host.path, child.id(), host.origin); }
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let child = Arc::new(Mutex::new(child));
    let id = NEXT.with(|n| { let v = n.get(); n.set(v + 1); v });

    // Browser -> host: a writer thread, so a host that is slow to read never blocks the UI.
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        while let Ok(m) = rx.recv() {
            if stdin.write_all(&m).and_then(|_| stdin.flush()).is_err() {
                break;
            }
        }
    });
    // Host -> browser.
    std::thread::spawn(move || loop {
        match read_frame(&mut stdout, MAX_FROM_HOST) {
            Ok(Some(m)) => to_main(move || deliver(id, m)),
            Ok(None) => return to_main(move || host_gone(id, NmError::Exited)),
            Err(e) => return to_main(move || host_gone(id, e)),
        }
    });

    let on_message = RcBlock::new(move |msg: *mut AnyObject, _err: *mut NSError| {
        let Some(bytes) = (unsafe { msg.as_ref() }).and_then(object_to_json).and_then(|j| frame(&j)) else { return };
        if dev() { eprintln!("hush: extension -> native host {id}: {}", String::from_utf8_lossy(&bytes[4..]).chars().take(200).collect::<String>()); }
        CONNS.with(|c| if let Some(c) = c.borrow().get(&id) { if let Some(tx) = &c.tx { tx.send(bytes).ok(); } });
    });
    let on_disconnect = RcBlock::new(move |_err: *mut NSError| close(id));
    unsafe {
        port.setMessageHandler(Some(&on_message));
        port.setDisconnectHandler(Some(&on_disconnect));
    }
    CONNS.with(|c| c.borrow_mut().insert(id, Conn { port: port.retain(), tx: Some(tx), child }));
    done.call((std::ptr::null_mut(),));
}

fn deliver(id: u64, bytes: Vec<u8>) {
    let port = CONNS.with(|c| c.borrow().get(&id).map(|c| c.port.clone()));
    let Some(port) = port else { return };
    if dev() { eprintln!("hush: native host {id} -> extension: {}", String::from_utf8_lossy(&bytes).chars().take(200).collect::<String>()); }
    match json_to_object(&bytes) {
        Some(obj) => unsafe { port.sendMessage_completionHandler(Some(&obj), None) },
        None => host_gone(id, NmError::Protocol),
    }
}

fn host_gone(id: u64, why: NmError) {
    let port = CONNS.with(|c| c.borrow().get(&id).map(|c| c.port.clone()));
    if let Some(port) = port {
        if dev() { eprintln!("hush: native host {id} gone: {why:?}"); }
        unsafe { port.disconnectWithError(Some(&ns_error(&why.message()))) };
    }
    close(id);
}

// ---------------- sendNativeMessage ----------------

/// One message, one reply (`runtime.sendNativeMessage`): starts the host, writes the message, waits for the
/// first reply message, closes the host. `reply` is WebKit's reply handler.
/// Whether `name` resolves to a host this extension may start (same checks as a real send).
pub fn has_host(name: &str, chrome_id: &str) -> bool {
    let home = std::env::var("HOME").unwrap_or_default();
    find_host(name, chrome_id, &search_dirs(Path::new(&home))).is_ok()
}

pub fn send_once(message: &AnyObject, name: Option<&str>, chrome_id: Option<&str>, reply: &block2::DynBlock<dyn Fn(*mut AnyObject, *mut NSError)>) {
    let fail = |e: NmError| {
        if dev() { eprintln!("hush: native send failed: {e:?}"); }
        reply.call((std::ptr::null_mut(), Retained::as_ptr(&ns_error(&e.message())) as *mut NSError));
    };
    let (Some(chrome_id), Some(name)) = (chrome_id, name) else { return fail(NmError::Forbidden) };
    let home = std::env::var("HOME").unwrap_or_default();
    let host = match find_host(name, chrome_id, &search_dirs(Path::new(&home))) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let Some(bytes) = object_to_json(message).and_then(|j| frame(&j)) else { return fail(NmError::Protocol) };
    if live_hosts() >= MAX_HOSTS {
        return fail(NmError::Busy);
    }
    let rid = NEXT.with(|n| { let v = n.get(); n.set(v + 1); v });
    REPLIES.with(|r| r.borrow_mut().insert(rid, reply.copy()));
    std::thread::spawn(move || {
        let result = (|| {
            let mut child = spawn(&host)?;
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = child.stdout.take().unwrap();
            let child = Arc::new(Mutex::new(child));
            let watchdog = child.clone();
            let (done_tx, done_rx) = mpsc::channel::<()>();
            std::thread::spawn(move || {
                if done_rx.recv_timeout(ONE_SHOT_TIMEOUT).is_err() {
                    watchdog.lock().unwrap().kill().ok();
                }
            });
            let r = stdin.write_all(&bytes).and_then(|_| stdin.flush()).map_err(|_| NmError::Exited).and_then(|_| match read_frame(&mut stdout, MAX_FROM_HOST) {
                Ok(Some(m)) => Ok(m),
                Ok(None) => Err(NmError::Exited),
                Err(e) => Err(e),
            });
            drop(stdin);
            done_tx.send(()).ok();
            reap(child);
            r
        })();
        to_main(move || {
            let Some(reply) = REPLIES.with(|r| r.borrow_mut().remove(&rid)) else { return };
            match result {
                Ok(m) => match json_to_object(&m) {
                    Some(o) => reply.call((Retained::as_ptr(&o) as *mut AnyObject, std::ptr::null_mut())),
                    None => reply.call((std::ptr::null_mut(), Retained::as_ptr(&ns_error(&NmError::Protocol.message())) as *mut NSError)),
                },
                Err(e) => reply.call((std::ptr::null_mut(), Retained::as_ptr(&ns_error(&e.message())) as *mut NSError)),
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hush-nm-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names() {
        assert!(valid_host_name("com.google.chrome.remote_desktop"));
        assert!(valid_host_name("com.8bit.bitwarden"));
        for bad in ["", ".a", "a.", "a..b", "A.b", "../x", "a/b", "a b", "a-b"] {
            assert!(!valid_host_name(bad), "{bad}");
        }
    }

    #[test]
    fn lookup_checks_origin_type_and_path() {
        let d = tmpdir("lookup");
        let m = |extra: &str| format!(r#"{{"name":"com.x.h","type":"stdio","path":"/bin/cat",{extra}"allowed_origins":["chrome-extension://aaaa/"]}}"#);
        std::fs::write(d.join("com.x.h.json"), m("")).unwrap();
        let dirs = vec![d.clone()];
        assert_eq!(find_host("com.x.h", "aaaa", &dirs).unwrap().origin, "chrome-extension://aaaa/");
        assert_eq!(find_host("com.x.h", "bbbb", &dirs), Err(NmError::Forbidden));
        assert_eq!(find_host("com.x.missing", "aaaa", &dirs), Err(NmError::NotFound));
        assert_eq!(find_host("../com.x.h", "aaaa", &dirs), Err(NmError::InvalidName));
        std::fs::write(d.join("com.x.h.json"), r#"{"name":"com.x.h","type":"stdio","path":"cat","allowed_origins":["chrome-extension://aaaa/"]}"#).unwrap();
        assert_eq!(find_host("com.x.h", "aaaa", &dirs), Err(NmError::NotFound), "relative path");
        std::fs::write(d.join("com.x.h.json"), r#"{"name":"other","type":"stdio","path":"/bin/cat","allowed_origins":["chrome-extension://aaaa/"]}"#).unwrap();
        assert_eq!(find_host("com.x.h", "aaaa", &dirs), Err(NmError::NotFound), "name mismatch");
        std::fs::write(d.join("com.x.h.json"), r#"{"name":"com.x.h","type":"stdio","path":"/bin/cat","allowed_origins":["chrome-extension://aaaa/*"]}"#).unwrap();
        assert_eq!(find_host("com.x.h", "aaaa", &dirs), Err(NmError::Forbidden), "wildcards are not allowed");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn untrusted_files_are_refused() {
        let d = tmpdir("trust");
        let bin = d.join("host.sh");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let man = d.join("com.x.t.json");
        std::fs::write(&man, format!(r#"{{"name":"com.x.t","type":"stdio","path":"{}","allowed_origins":["chrome-extension://aaaa/"]}}"#, bin.display())).unwrap();
        std::fs::set_permissions(&man, std::fs::Permissions::from_mode(0o644)).unwrap();
        let dirs = vec![d.clone()];
        assert!(find_host("com.x.t", "aaaa", &dirs).is_ok());
        std::fs::set_permissions(&man, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(find_host("com.x.t", "aaaa", &dirs), Err(NmError::Forbidden), "world-writable manifest");
        std::fs::set_permissions(&man, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(find_host("com.x.t", "aaaa", &dirs), Err(NmError::Forbidden), "group-writable manifest");
        std::fs::set_permissions(&man, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(find_host("com.x.t", "aaaa", &dirs), Err(NmError::Forbidden), "world-writable binary");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(find_host("com.x.t", "aaaa", &dirs), Err(NmError::Forbidden), "not executable");
        std::fs::remove_file(&bin).unwrap();
        assert_eq!(find_host("com.x.t", "aaaa", &dirs), Err(NmError::NotFound), "missing binary");
        let md = std::fs::metadata(&man).unwrap();
        assert!(trusted(&md, md.uid()));
        assert!(!trusted(&md, md.uid().wrapping_add(7)) || md.uid() == 0, "owned by someone else");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn key_gives_chrome_id() {
        // The Chrome Remote Desktop and Claude keys, and the ids Chrome derives from them.
        let crd = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAvlyk9k0ERLhyN0A0m9llH8K2FoXcpH7X4RqmHwpwAiTiAXcDdFlf/a+TQGk8/v0UJpkNeARWBh4BErrdWcSk4y/Da/kJIcEyOGtZmR4y2UGAwbap36oCaNbqOv6tmgcByui3LqCSDcn1VRG87g97f0uCXuecakZ6eaXeyPW1lILO1j83F3tELdD7fAfur7unxt8dfkykj3I08PTtMyEAWG+pSrJpPi4S7l9UGEzAu/xRcKOS09gk0hB9I2kQcVV5nN5ykPKvOecSJ8I1Ca52us0UJMkmTmFJ4pMjDCK+4Jx3VKKasM4p8SuyPA3ISb9lTW/GgNqFajLH5AmcNRLAmwIDAQAB";
        assert_eq!(id_from_key(crd).as_deref(), Some("inomeogfingihgjfjlpeplalcfajhgai"));
        assert_eq!(id_from_key("not base64!"), None);
    }

    #[test]
    fn first_directory_wins() {
        let a = tmpdir("a");
        let b = tmpdir("b");
        std::fs::write(a.join("com.x.h.json"), r#"{"name":"com.x.h","type":"stdio","path":"/bin/a","allowed_origins":["chrome-extension://zzzz/"]}"#).unwrap();
        std::fs::write(b.join("com.x.h.json"), r#"{"name":"com.x.h","type":"stdio","path":"/bin/b","allowed_origins":["chrome-extension://aaaa/"]}"#).unwrap();
        assert_eq!(find_host("com.x.h", "aaaa", &[a.clone(), b.clone()]), Err(NmError::Forbidden));
        std::fs::remove_dir_all(a).ok();
        std::fs::remove_dir_all(b).ok();
    }

    #[test]
    fn framing() {
        let f = frame(b"{\"a\":1}").unwrap();
        assert_eq!(&f[..4], &7u32.to_ne_bytes());
        assert_eq!(read_frame(&mut &f[..], 100).unwrap().unwrap(), b"{\"a\":1}");
        assert_eq!(read_frame(&mut &b""[..], 100), Ok(None));
        assert_eq!(read_frame(&mut &f[..6], 100), Err(NmError::Protocol), "truncated body");
        assert_eq!(read_frame(&mut &f[..2], 100), Err(NmError::Protocol), "truncated length");
        let big = (MAX_FROM_HOST as u32 + 1).to_ne_bytes();
        assert_eq!(read_frame(&mut &big[..], MAX_FROM_HOST), Err(NmError::TooLarge));
    }
}
