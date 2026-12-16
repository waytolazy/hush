// Hush: WebKit gives a web page that an extension's externally_connectable allows only `browser` (never
// `chrome`), but pages written for Chrome (remotedesktop.google.com, claude.ai) call chrome.runtime.sendMessage /
// connect(extensionId, ...). On those pages only, `chrome` is an alias of `browser`.
(() => {
  const patterns = /*PATTERNS*/[];
  let u;
  try { u = new URL(location.href); } catch (e) { return; }
  if (u.protocol !== "https:" && u.protocol !== "http:") return;
  const esc = (s) => s.replace(/[.+?^${}()|[\]\\]/g, "\\$&");
  const ok = patterns.some((p) => {
    const m = /^(\*|https?):\/\/([^\/]*)(\/.*)$/.exec(p);
    if (!m) return false;
    const [, scheme, host, path] = m;
    if (scheme !== "*" && scheme + ":" !== u.protocol) return false;
    if (host !== "*") {
      if (host.startsWith("*.")) { const b = host.slice(2); if (u.hostname !== b && !u.hostname.endsWith("." + b)) return false; }
      else if (host !== u.hostname) return false;
    }
    return new RegExp("^" + path.split("*").map(esc).join(".*") + "$").test(u.pathname + u.search);
  });
  if (!ok) return;
  if (typeof window.chrome !== "undefined") return;
  try {
    Object.defineProperty(window, "chrome", { configurable: true, enumerable: false, get() { return window.browser && window.browser.runtime ? window.browser : undefined; }, set(v) { Object.defineProperty(window, "chrome", { value: v, configurable: true, writable: true }); } });
  } catch (e) {}
})();
