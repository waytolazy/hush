// Hush: fill in Chrome-only extension APIs that WebKit doesn't implement, so Chrome-built
// extensions don't crash at startup. WebKit's API objects refuse plain assignment (their properties are
// read-only), so the missing pieces are added to them in place with defineProperty.
//
// The native objects must stay what `chrome` and `browser` are: when a message, port or event is sent to the
// extension, WebKit reads one of those two globals to find the API object whose listeners to call. With both
// replaced by a proxy (as this shim once did) it finds none, and every runtime.sendMessage, runtime.connect and
// event (tabs.*, alarms, storage.onChanged, action.onClicked, ...) sent to a page or worker is dropped, silently.
(() => {
  const g = globalThis;
  const native = g.browser || g.chrome;
  if (!native || native.__hush) return;
  try { if (g.__hushDev) g.__hushDev("shim sidePanel-native=" + (native.sidePanel != null) + " action=" + (native.action != null)); } catch (e) {}
  const ok = (v) => (...a) => {
    const cb = a.find((x) => typeof x === "function");
    if (cb) { try { cb(v); } catch (e) {} }
    return Promise.resolve(v);
  };
  // What runtime.lastError reads while a callback-style call (or a native port's onDisconnect) reports an error.
  let lastErr = null;
  const no = (what) => () => Promise.reject(new Error(what + " is not supported in Hush"));
  const ev = () => ({ addListener() {}, removeListener() {}, hasListener() { return false; }, hasListeners() { return false; } });
  const enumProxy = () => new Proxy({}, { get: (_, k) => (typeof k === "string" ? k : undefined) });
  const dbg = (m) => { try { if (g.__hushDev) g.__hushDev(m); } catch (e) {} };
  const define = (o, k, v) => {
    try { Object.defineProperty(o, k, { value: v, configurable: true, writable: true }); }
    catch (e) { dbg("cannot define " + String(k) + ": " + e); }
  };
  // Fixes up the native namespace `ns` in place, then adds `extra` to it (replacing what it has of the same name).
  // Its functions work when called loose (`const { query } = chrome.tabs`), as in Chrome, where WebKit's do
  // nothing. And Chrome-only events (runtime.onUpdateAvailable, webNavigation.onHistoryStateUpdated, ...) read as
  // events that never fire: extensions add listeners at startup, and one missing event would throw there and
  // kill the whole background script.
  // WebKit holds its namespace objects (chrome.runtime, chrome.tabs, storage.local, ...) only weakly: one that
  // nothing else references is collected, and the next read makes a fresh one without any of these fix-ups.
  // `adopted` is kept on the API object (as `__hush`, below), so the fixed-up ones stay the ones WebKit returns.
  const adopted = new Set();
  const adopt = (ns, extra) => {
    if (!ns || typeof ns !== "object") return;
    if (!adopted.has(ns)) {
      adopted.add(ns);
      const missing = {};
      for (const k of Object.getOwnPropertyNames(ns)) {
        try {
          const d = Object.getOwnPropertyDescriptor(ns, k);
          if (d && typeof d.value === "function") define(ns, k, d.value.bind(ns));
        } catch (e) {}
      }
      try {
        Object.setPrototypeOf(ns, new Proxy(Object.getPrototypeOf(ns), {
          get(t, k, self) {
            const v = Reflect.get(t, k, self);
            if (v == null && typeof k === "string" && /^on[A-Z]/.test(k)) return missing[k] || (missing[k] = ev());
            return typeof v === "function" ? v.bind(self) : v;
          },
          has(t, k) { return (typeof k === "string" && /^on[A-Z]/.test(k)) || Reflect.has(t, k); },
        }));
      } catch (e) { dbg("cannot fix up a namespace: " + e); }
    }
    for (const k of Object.keys(extra || {})) define(ns, k, extra[k]);
  };
  const has = (o, k) => { try { return o && o[k] != null; } catch (e) { return false; } };
  const stubs = {
    offscreen: () => ({ Reason: enumProxy(), createDocument: ok(), closeDocument: ok(), hasDocument: ok(false) }),
    // No side panels in WebKit: show the panel page as the toolbar popup instead.
    sidePanel: () => ({
      setPanelBehavior: (b) => {
        dbg("setPanelBehavior " + JSON.stringify(b) + " path=" + panel.path);
        panel.onClick = !!(b && b.openPanelOnActionClick);
        if (panel.onClick && panel.path && has(native, "action")) { try { native.action.setPopup({ popup: panel.path }); } catch (e) {} }
        return Promise.resolve();
      },
      getPanelBehavior: () => Promise.resolve({ openPanelOnActionClick: panel.onClick }),
      setOptions: (o) => { if (o && o.path) { if (o.tabId != null) panel.tabs[o.tabId] = o.path; else panel.path = o.path; } return Promise.resolve(); },
      getOptions: () => Promise.resolve({ path: panel.path, enabled: true }),
      // Hush shows the page in its side-panel popover (the reserved native application id "hush.sidepanel" is
      // answered by Hush itself); an extension without nativeMessaging gets the page in a tab instead.
      open: (o) => {
        const path = (o && o.tabId != null && panel.tabs[o.tabId]) || panel.path;
        if (!path) return Promise.resolve();
        const inTab = () => (has(native, "tabs") ? native.tabs.create({ url: native.runtime.getURL(path) }).then(() => {}) : Promise.resolve());
        try { return Promise.resolve(native.runtime.sendNativeMessage("hush.sidepanel", { path })).then(() => {}, inTab); } catch (e) { return inTab(); }
      },
    }),
    // Sign-in flows. launchWebAuthFlow is answered by Hush itself (src/identity.rs) through the reserved native
    // application id "hush.identity". The redirect URL is https://<Chrome id>.chromiumapp.org/<path>, the address
    // OAuth providers have registered for the extension: the folder's Chrome id (told to us in __hushChromeId)
    // when the runtime id is not one.
    identity: () => {
      const isId = (s) => typeof s === "string" && /^[a-p]{32}$/.test(s);
      const chromeId = () => {
        const r = native.runtime && native.runtime.id;
        return isId(r) ? r : isId(g.__hushChromeId) ? g.__hushChromeId : String(r || "").toLowerCase();
      };
      const redirect = (p = "") => `https://${chromeId()}.chromiumapp.org/${String(p).replace(/^\//, "")}`;
      // Promise form, or Chrome's callback form (which reports failure through runtime.lastError).
      const answer = (args, run) => {
        const cb = typeof args[args.length - 1] === "function" ? args[args.length - 1] : null;
        const p = Promise.resolve().then(run);
        if (!cb) return p;
        p.then((v) => { try { cb(v); } catch (e) {} }, (e) => {
          lastErr = { message: (e && e.message) || String(e) };
          try { cb(undefined); } finally { lastErr = null; }
        });
      };
      const flow = (details) => {
        if (!details || typeof details !== "object") throw new TypeError("Invalid value for argument 1.");
        const d = { url: details.url, interactive: !!details.interactive };
        for (const k of ["abortOnLoadForNonInteractive", "timeoutMsForNonInteractive"]) if (details[k] !== undefined) d[k] = details[k];
        // WebKit puts "Invalid call to runtime.sendNativeMessage()." in front of the error text.
        return Promise.resolve(native.runtime.sendNativeMessage("hush.identity", { op: "launchWebAuthFlow", json: JSON.stringify(d), host: chromeId() }))
          .then((r) => r && r.url, (e) => {
            throw new Error(String((e && e.message) || e).replace(/^Invalid call to runtime\.sendNativeMessage\(\)\.\s*/, ""));
          });
      };
      return {
        getRedirectURL: redirect,
        launchWebAuthFlow: (...a) => answer(a, () => flow(a[0])),
        // Both need a Chrome account signed in to the browser, which Hush has none of.
        getAuthToken: (...a) => answer(a, () => { throw new Error("The user is not signed in."); }),
        removeCachedAuthToken: ok(), clearAllCachedAuthTokens: ok(), getProfileUserInfo: ok({ email: "", id: "" }),
        getAccounts: ok([]), onSignInChanged: ev(),
      };
    },
    idle: () => ({ IdleState: enumProxy(), queryState: ok("active"), setDetectionInterval() {}, getAutoLockDelay: ok(0), onStateChanged: ev() }),
    tabGroups: () => ({ TAB_GROUP_ID_NONE: -1, Color: enumProxy(), query: ok([]), get: ok(null), update: ok(null), move: ok(null), onCreated: ev(), onUpdated: ev(), onRemoved: ev(), onMoved: ev() }),
    // An extension that declares "debugger" gets the real thing: the commands go to Hush over the reserved native
    // application id "hush.debugger" (answered by Hush itself, see cdp.rs); every other one keeps the stub.
    debugger: () => {
      const stub = { attach: no("debugger"), detach: ok(), sendCommand: no("debugger"), getTargets: ok([]), onEvent: ev(), onDetach: ev() };
      let declared = false;
      try { declared = (native.runtime.getManifest().permissions || []).includes("debugger") && typeof native.runtime.connectNative === "function"; } catch (e) {}
      if (!declared) return stub;
      const sets = { event: new Set(), detach: new Set() };
      const evt = (s) => ({ addListener: (f) => { s.add(f); }, removeListener: (f) => { s.delete(f); }, hasListener: (f) => s.has(f), hasListeners: () => s.size > 0 });
      const attached = new Set();
      const pending = new Map();
      let port = null, seq = 0;
      const fire = (s, ...a) => { for (const f of [...s]) { try { f(...a); } catch (e) { console.error(e); } } };
      const lost = (why) => { for (const t of [...attached]) { attached.delete(t); fire(sets.detach, { tabId: t }, why); } };
      const open = () => {
        if (port) return port;
        const p = native.runtime.connectNative("hush.debugger");
        p.onMessage.addListener((m) => {
          if (!m) return;
          if (m.ev === "event") { fire(sets.event, { tabId: m.tabId }, m.method, m.params); return; }
          if (m.ev === "detach") { attached.delete(m.tabId); fire(sets.detach, { tabId: m.tabId }, m.reason || "target_closed"); return; }
          const w = pending.get(m.id);
          if (!w) return;
          pending.delete(m.id);
          if (m.ok) w.res(m.result); else w.rej(new Error(m.error || "debugger error"));
        });
        p.onDisconnect.addListener(() => {
          const err = (p.error && p.error.message) || "The debugger connection closed.";
          if (port === p) port = null;
          for (const w of pending.values()) w.rej(new Error(err));
          pending.clear();
          lost("target_closed");
        });
        port = p;
        return p;
      };
      const call = (op, o) => new Promise((res, rej) => {
        const id = ++seq;
        pending.set(id, { res, rej });
        try { open().postMessage(Object.assign({ id, op }, o)); } catch (e) { pending.delete(id); rej(e); }
      });
      const tabOf = (t) => {
        if (!t || typeof t.tabId !== "number") throw new Error("Invalid target: only { tabId } is supported in Hush.");
        return t.tabId;
      };
      const finish = (args, p) => {
        const cb = args.find((x) => typeof x === "function");
        if (!cb) return p;
        p.then((v) => cb(v), (e) => { console.warn("debugger:", e && e.message); cb(); });
        return undefined;
      };
      return {
        attach: (...a) => finish(a, (async () => {
          const tabId = tabOf(a[0]);
          if (attached.has(tabId)) throw new Error("Another debugger is already attached to the tab with id: " + tabId + ".");
          const hint = { tabId };
          try {
            const t = await native.tabs.get(tabId);
            hint.index = t.index; hint.url = t.url; hint.title = t.title; hint.active = !!t.active;
            const ws = await native.windows.getAll();
            hint.window = ws.findIndex((w) => w.id === t.windowId);
          } catch (e) {}
          await call("attach", { tabId, hint });
          attached.add(tabId);
        })()),
        detach: (...a) => finish(a, (async () => {
          const tabId = tabOf(a[0]);
          if (!attached.has(tabId)) throw new Error("Debugger is not attached to the tab with id: " + tabId + ".");
          attached.delete(tabId);
          await call("detach", { tabId });
        })()),
        sendCommand: (...a) => finish(a, (async () => {
          const tabId = tabOf(a[0]);
          if (!attached.has(tabId)) throw new Error("Debugger is not attached to the tab with id: " + tabId + ".");
          return call("cmd", { tabId, method: String(a[1]), params: typeof a[2] === "object" && a[2] ? a[2] : {} });
        })()),
        getTargets: (...a) => finish(a, (async () => {
          const ts = await native.tabs.query({});
          return ts.map((t) => ({ type: "page", id: "tab-" + t.id, tabId: t.id, title: t.title || "", url: t.url || "", attached: attached.has(t.id), faviconUrl: t.favIconUrl }));
        })()),
        onEvent: evt(sets.event),
        onDetach: evt(sets.detach),
      };
    },
    notifications: () => ({ TemplateType: enumProxy(), create: ok(""), update: ok(false), clear: ok(true), getAll: ok({}), getPermissionLevel: ok("granted"), onClicked: ev(), onClosed: ev(), onButtonClicked: ev(), onShowSettings: ev() }),
    fontSettings: () => ({ getFontList: ok([]), getFont: ok({ fontId: "" }), setFont: ok(), clearFont: ok(), onFontChanged: ev() }),
    downloads: () => ({ download: no("downloads"), search: ok([]), cancel: ok(), open: ok(), show: ok(), erase: ok([]), onCreated: ev(), onChanged: ev(), onErased: ev(), onDeterminingFilename: ev() }),
    webAuthenticationProxy: () => ({ attach: ok(), detach: ok(), completeCreateRequest: ok(), completeGetRequest: ok(), completeIsUvpaaRequest: ok(), onCreateRequest: ev(), onGetRequest: ev(), onIsUvpaaRequest: ev(), onRequestCanceled: ev(), onRemoteSessionStateChange: ev() }),
    contextMenus: () => ({ ContextType: enumProxy(), ItemType: enumProxy(), create: () => 0, update: ok(), remove: ok(), removeAll: ok(), onClicked: ev() }),
    tts: () => ({ speak: ok(), stop() {}, getVoices: ok([]), isSpeaking: ok(false), onEvent: ev() }),
    gcm: () => ({ register: no("gcm"), unregister: ok(), send: no("gcm"), onMessage: ev(), onMessagesDeleted: ev(), onSendError: ev() }),
    instanceID: () => ({ getID: ok(""), getToken: no("instanceID"), deleteToken: ok(), deleteID: ok(), onTokenRefresh: ev() }),
  };
  const panel = { path: null, onClick: false, tabs: {} };
  try { const m = native.runtime.getManifest(); panel.path = m.side_panel && m.side_panel.default_path; } catch (e) {}
  // The namespaces WebKit has: fixed up at the end, after the stubs below are added next to them.
  const natives = Object.getOwnPropertyNames(native);
  for (const [name, make] of Object.entries(stubs)) {
    if (!has(native, name)) define(native, name, make());
  }
  // More namespaces WebKit lacks, read at startup or used on common paths by Chrome extensions.
  const manifest = (() => { try { return native.runtime.getManifest() || {}; } catch (e) { return {}; } })();
  const setting = () => ({ get: ok({ value: false, levelOfControl: "not_controllable" }), set: no("privacy settings"), clear: no("privacy settings"), onChange: ev() });
  const settings = (names) => Object.fromEntries(names.map((n) => [n, setting()]));
  const more = {
    commands: () => ({ getAll: ok([]), onCommand: ev(), onChanged: ev() }),
    management: () => {
      const self = () => ({ id: native.runtime && native.runtime.id, name: manifest.name || "", shortName: manifest.short_name || manifest.name || "", description: manifest.description || "", version: manifest.version || "", enabled: true, mayDisable: false, type: "extension", installType: "normal", permissions: manifest.permissions || [], hostPermissions: manifest.host_permissions || [], optionsUrl: "", homepageUrl: manifest.homepage_url || "" });
      return { getSelf: (...a) => ok(self())(...a), getAll: ok([]), get: no("management.get"), uninstallSelf: no("management.uninstallSelf"), setEnabled: ok(), onInstalled: ev(), onUninstalled: ev(), onEnabled: ev(), onDisabled: ev() };
    },
    theme: () => ({ update: ok(), reset: ok(), getCurrent: ok({}), onUpdated: ev() }),
    cookies: () => ({ get: ok(null), getAll: ok([]), getAllCookieStores: ok([]), set: no("cookies.set"), remove: ok(null), onChanged: ev() }),
    privacy: () => ({
      services: settings(["autofillAddressEnabled", "autofillCreditCardEnabled", "autofillEnabled", "passwordSavingEnabled", "safeBrowsingEnabled", "safeBrowsingExtendedReportingEnabled", "searchSuggestEnabled", "spellingServiceEnabled", "translationServiceEnabled"]),
      network: settings(["networkPredictionEnabled", "webRTCIPHandlingPolicy"]),
      websites: settings(["adMeasurementEnabled", "doNotTrackEnabled", "fledgeEnabled", "hyperlinkAuditingEnabled", "protectedContentEnabled", "referrersEnabled", "relatedWebsiteSetsEnabled", "thirdPartyCookiesAllowed", "topicsEnabled"]),
    }),
  };
  for (const [name, make] of Object.entries(more)) {
    if (!has(native, name)) define(native, name, make());
  }
  // An extension limited to some sites (see `limit_content_scripts` in ext.rs) has its manifest's content
  // scripts cut down to them before WebKit reads it, and the ones it registers while it runs are cut
  // down here the same way: a pattern for every site becomes one per allowed host, same scheme and path.
  // Everything else the extension asked for stays granted. With no site allowed a script keeps an
  // address that no page has, so that it stays registered and can be updated and removed by its id.
  const sites = Array.isArray(g.__hushSites) ? g.__hushSites : null;
  const NO_SITE = "https://hush-no-site.invalid/*";
  const isBroad = (p) => typeof p === "string" && (p === "<all_urls>" || (p.indexOf("://") > 0 && p.slice(p.indexOf("://") + 3).split("/")[0] === "*"));
  const narrow = (matches, hosts) => {
    const out = [];
    for (const p of matches) {
      if (!isBroad(p)) { out.push(p); continue; }
      const rest = p === "<all_urls>" ? "*/*" : p.slice(p.indexOf("://") + 3);
      const scheme = p === "<all_urls>" ? "*" : p.slice(0, p.indexOf("://"));
      const path = rest.indexOf("/") >= 0 ? rest.slice(rest.indexOf("/")) : "/*";
      if (scheme !== "file") for (const h of hosts) out.push(scheme + "://" + h + path);
    }
    return out.filter((m, i) => out.indexOf(m) === i);
  };
  const limit = (x) => {
    if (!sites || !Array.isArray(x.matches)) return x;
    const m = narrow(x.matches, sites);
    dbg("content script " + x.id + " matches " + JSON.stringify(x.matches) + " -> " + JSON.stringify(m));
    return Object.assign({}, x, { matches: m.length ? m : [NO_SITE] });
  };
  // WebKit rejects file:// match patterns; drop them instead of failing the whole call.
  if (has(native, "scripting")) {
    const s = native.scripting;
    const register = s.registerContentScripts, update = s.updateContentScripts;
    const clean = (scripts) => (Array.isArray(scripts) ? scripts : []).map((x) => {
      const t = Object.assign({}, x);
      for (const k of ["matches", "excludeMatches"]) {
        if (Array.isArray(t[k])) t[k] = t[k].filter((m) => !/^file:/.test(m));
      }
      return t;
    }).filter((x) => !Array.isArray(x.matches) || x.matches.length).map(limit);
    const add = {};
    if (!has(s, "ExecutionWorld")) add.ExecutionWorld = { ISOLATED: "ISOLATED", MAIN: "MAIN" };
    if (!has(s, "StyleOrigin")) add.StyleOrigin = { AUTHOR: "AUTHOR", USER: "USER" };
    if (register) add.registerContentScripts = (x, cb) => register.call(s, clean(x), cb);
    if (update) add.updateContentScripts = (x, cb) => update.call(s, clean(x), cb);
    adopt(s, add);
  }
  if (has(native, "runtime")) {
    const add = {};
    if (!has(native.runtime, "getContexts")) add.getContexts = ok([]);
    if (!has(native.runtime, "ContextType")) add.ContextType = enumProxy();
    if (!has(native.runtime, "OnInstalledReason")) add.OnInstalledReason = { INSTALL: "install", UPDATE: "update", CHROME_UPDATE: "chrome_update", SHARED_MODULE_UPDATE: "shared_module_update" };
    if (!has(native.runtime, "requestUpdateCheck")) {
      add.requestUpdateCheck = (...a) => {
        const cb = a.find((x) => typeof x === "function");
        if (cb) { try { cb("no_update", {}); } catch (e) {} }
        return Promise.resolve({ status: "no_update" });
      };
    }
    // A native port that fails (no such host, not allowed) disconnects with `port.error`; Chrome shows it to
    // onDisconnect listeners as runtime.lastError, which is where extensions read "not found" / "forbidden".
    const rt = native.runtime;
    const connectNative = rt.connectNative;
    if (connectNative) {
      const pinned = new WeakMap();
      let desc = null;
      for (let o = rt; o && !desc; o = Object.getPrototypeOf(o)) desc = Object.getOwnPropertyDescriptor(o, "lastError");
      const inner = () => { try { return desc ? (desc.get ? desc.get.call(rt) : desc.value) : null; } catch (e) { return null; } };
      try { Object.defineProperty(rt, "lastError", { get: () => lastErr || inner(), configurable: true }); } catch (e) { dbg("cannot define lastError: " + e); }
      add.connectNative = (...a) => {
        const port = connectNative.apply(rt, a);
        try {
          const od = port && port.onDisconnect;
          const addListener = od && od.addListener;
          const removeListener = od && od.removeListener;
          const hasListener = od && od.hasListener;
          if (addListener && removeListener) {
            // WebKit holds the event object only weakly: pinned to the port, so the wrappers below stay the ones
            // `port.onDisconnect` returns for as long as the port lives.
            pinned.set(port, od);
            const wrapped = new Map();
            define(od, "addListener", (fn) => {
              const w = (p) => {
                const e = (p && p.error) || (port && port.error);
                lastErr = e ? { message: typeof e === "string" ? e : (e.message || String(e)) } : null;
                try { return fn(p); } finally { lastErr = null; }
              };
              wrapped.set(fn, w);
              return addListener.call(od, w);
            });
            define(od, "removeListener", (fn) => { const w = wrapped.get(fn); wrapped.delete(fn); return removeListener.call(od, w || fn); });
            if (hasListener) define(od, "hasListener", (fn) => hasListener.call(od, wrapped.get(fn) || fn));
          }
        } catch (e) { dbg("cannot wrap connectNative port: " + e); }
        return port;
      };
    }
    adopt(native.runtime, add);
  }
  if (has(native, "action")) {
    const a = native.action;
    const setPopup = a.setPopup;
    const add = {
      // Keep the panel-as-popup when the extension clears its popup expecting a side panel.
      setPopup: (d, cb) => (dbg("setPopup " + JSON.stringify(d)), d && !d.popup && panel.path ? setPopup.call(a, Object.assign({}, d, { popup: panel.path }), cb) : setPopup.call(a, d, cb)),
    };
    if (!has(a, "openPopup")) add.openPopup = ok();
    if (!has(a, "setBadgeTextColor")) add.setBadgeTextColor = ok();
    if (!has(a, "getUserSettings")) add.getUserSettings = ok({ isOnToolbar: true });
    adopt(a, add);
  }
  if (has(native, "storage")) {
    const st = native.storage;
    for (const area of ["local", "session"]) {
      if (has(st, area) && !has(st[area], "setAccessLevel")) adopt(st[area], { setAccessLevel: ok() });
    }
    adopt(st, has(st, "managed") ? {} : { managed: { get: ok({}), onChanged: ev() } });
  }
  if (has(native, "tabs")) {
    const add = {};
    if (!has(native.tabs, "group")) add.group = no("tabs.group");
    if (!has(native.tabs, "ungroup")) add.ungroup = ok();
    if (!has(native.tabs, "highlight")) add.highlight = ok();
    adopt(native.tabs, add);
  }
  if (has(native, "i18n") && !has(native.i18n, "detectLanguage")) adopt(native.i18n, { detectLanguage: ok({ isReliable: false, languages: [] }) });
  for (const k of ["contextMenus", "menus"]) {
    if (!has(native, k)) continue;
    const add = {};
    if (!has(native[k], "ContextType")) add.ContextType = enumProxy();
    if (!has(native[k], "ItemType")) add.ItemType = enumProxy();
    adopt(native[k], add);
  }
  // alarms.create(name, info, callback): the callback form is Chrome's, WebKit only takes the promise form.
  if (has(native, "alarms") && native.alarms.create) {
    const al = native.alarms;
    const create = al.create;
    adopt(al, {
      create: (...a) => {
        const cb = typeof a[a.length - 1] === "function" ? a.pop() : null;
        const r = create.apply(al, a);
        if (cb) { const done = () => { try { cb(); } catch (e) {} }; Promise.resolve(r).then(done, done); }
        return r;
      },
    });
  }
  // Every other native namespace (tabs, webNavigation, ...) gets the same fix-up, for its missing events.
  for (const k of natives) {
    try { adopt(native[k]); } catch (e) {}
  }
  define(native, "__hush", adopted);
  dbg("shim fixed up the native API in place; chrome === browser: " + (g.chrome === g.browser));
})();
