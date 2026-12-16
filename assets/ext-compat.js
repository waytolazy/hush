// Hush: fill in Chrome-only extension APIs that WebKit doesn't implement, so Chrome-built
// extensions don't crash at startup. WebKit's API objects can't be modified, so the
// chrome/browser namespaces are wrapped in proxies that add the missing pieces.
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
  const no = (what) => () => Promise.reject(new Error(what + " is not supported in Hush"));
  const ev = () => ({ addListener() {}, removeListener() {}, hasListener() { return false; }, hasListeners() { return false; } });
  const enumProxy = () => new Proxy({}, { get: (_, k) => (typeof k === "string" ? k : undefined) });
  // Chrome-only events (runtime.onUpdateAvailable, webNavigation.onHistoryStateUpdated, ...) read as
  // events that never fire: extensions add listeners at startup, and one missing event would throw
  // there and kill the whole background script.
  const wrap = (target, extra) => {
    const missing = {};
    return new Proxy(target || {}, {
      get(t, k) {
        if (k === "__hush") return true;
        if (extra && Object.prototype.hasOwnProperty.call(extra, k)) return extra[k];
        const v = Reflect.get(t, k);
        if (v == null && typeof k === "string" && /^on[A-Z]/.test(k)) return missing[k] || (missing[k] = ev());
        return typeof v === "function" ? v.bind(t) : v;
      },
      has(t, k) { return (extra && k in extra) || k in t; },
    });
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
      setOptions: (o) => { if (o && o.path) panel.path = o.path; return Promise.resolve(); },
      getOptions: () => Promise.resolve({ path: panel.path, enabled: true }),
      open: () => (panel.path && has(native, "tabs") ? native.tabs.create({ url: native.runtime.getURL(panel.path) }).then(() => {}) : Promise.resolve()),
    }),
    identity: () => ({
      getRedirectURL: (p = "") => `https://${native.runtime && native.runtime.id}.chromiumapp.org/${p}`,
      launchWebAuthFlow: no("identity.launchWebAuthFlow"), getAuthToken: no("identity.getAuthToken"),
      removeCachedAuthToken: ok(), clearAllCachedAuthTokens: ok(), getProfileUserInfo: ok({ email: "", id: "" }),
      getAccounts: ok([]), onSignInChanged: ev(),
    }),
    idle: () => ({ IdleState: enumProxy(), queryState: ok("active"), setDetectionInterval() {}, getAutoLockDelay: ok(0), onStateChanged: ev() }),
    tabGroups: () => ({ TAB_GROUP_ID_NONE: -1, Color: enumProxy(), query: ok([]), get: ok(null), update: ok(null), move: ok(null), onCreated: ev(), onUpdated: ev(), onRemoved: ev(), onMoved: ev() }),
    debugger: () => ({ attach: no("debugger"), detach: ok(), sendCommand: no("debugger"), getTargets: ok([]), onEvent: ev(), onDetach: ev() }),
    notifications: () => ({ TemplateType: enumProxy(), create: ok(""), update: ok(false), clear: ok(true), getAll: ok({}), getPermissionLevel: ok("granted"), onClicked: ev(), onClosed: ev(), onButtonClicked: ev(), onShowSettings: ev() }),
    fontSettings: () => ({ getFontList: ok([]), getFont: ok({ fontId: "" }), setFont: ok(), clearFont: ok(), onFontChanged: ev() }),
    downloads: () => ({ download: no("downloads"), search: ok([]), cancel: ok(), open: ok(), show: ok(), erase: ok([]), onCreated: ev(), onChanged: ev(), onErased: ev(), onDeterminingFilename: ev() }),
    webAuthenticationProxy: () => ({ attach: ok(), detach: ok(), completeCreateRequest: ok(), completeGetRequest: ok(), completeIsUvpaaRequest: ok(), onCreateRequest: ev(), onGetRequest: ev(), onIsUvpaaRequest: ev(), onRequestCanceled: ev(), onRemoteSessionStateChange: ev() }),
    contextMenus: () => ({ ContextType: enumProxy(), ItemType: enumProxy(), create: () => 0, update: ok(), remove: ok(), removeAll: ok(), onClicked: ev() }),
    tts: () => ({ speak: ok(), stop() {}, getVoices: ok([]), isSpeaking: ok(false), onEvent: ev() }),
    gcm: () => ({ register: no("gcm"), unregister: ok(), send: no("gcm"), onMessage: ev(), onMessagesDeleted: ev(), onSendError: ev() }),
    instanceID: () => ({ getID: ok(""), getToken: no("instanceID"), deleteToken: ok(), deleteID: ok(), onTokenRefresh: ev() }),
  };
  const dbg = (m) => { try { if (g.__hushDev) g.__hushDev(m); } catch (e) {} };
  const panel = { path: null, onClick: false };
  try { const m = native.runtime.getManifest(); panel.path = m.side_panel && m.side_panel.default_path; } catch (e) {}
  const extra = {};
  for (const [name, make] of Object.entries(stubs)) {
    if (!has(native, name)) extra[name] = make();
  }
  // WebKit rejects file:// match patterns; drop them instead of failing the whole call.
  if (has(native, "scripting")) {
    const s = native.scripting;
    const clean = (scripts) => (Array.isArray(scripts) ? scripts : []).map((x) => {
      const t = Object.assign({}, x);
      for (const k of ["matches", "excludeMatches"]) {
        if (Array.isArray(t[k])) t[k] = t[k].filter((m) => !/^file:/.test(m));
      }
      return t;
    }).filter((x) => !Array.isArray(x.matches) || x.matches.length);
    const add = {};
    if (s.registerContentScripts) add.registerContentScripts = (x, cb) => s.registerContentScripts(clean(x), cb);
    if (s.updateContentScripts) add.updateContentScripts = (x, cb) => s.updateContentScripts(clean(x), cb);
    extra.scripting = wrap(s, add);
  }
  if (has(native, "runtime")) {
    const add = {};
    if (!has(native.runtime, "getContexts")) add.getContexts = ok([]);
    if (!has(native.runtime, "ContextType")) add.ContextType = enumProxy();
    if (!has(native.runtime, "OnInstalledReason")) add.OnInstalledReason = { INSTALL: "install", UPDATE: "update", CHROME_UPDATE: "chrome_update", SHARED_MODULE_UPDATE: "shared_module_update" };
    extra.runtime = wrap(native.runtime, add);
  }
  if (has(native, "action")) {
    const a = native.action;
    const add = {
      // Keep the panel-as-popup when the extension clears its popup expecting a side panel.
      setPopup: (d, cb) => (dbg("setPopup " + JSON.stringify(d)), d && !d.popup && panel.path ? a.setPopup(Object.assign({}, d, { popup: panel.path }), cb) : a.setPopup(d, cb)),
    };
    if (!has(a, "openPopup")) add.openPopup = ok();
    if (!has(a, "setBadgeTextColor")) add.setBadgeTextColor = ok();
    extra.action = wrap(a, add);
  }
  if (has(native, "storage")) {
    const st = native.storage;
    const add = {};
    if (has(st, "local") && !has(st.local, "setAccessLevel")) add.local = wrap(st.local, { setAccessLevel: ok() });
    if (has(st, "session") && !has(st.session, "setAccessLevel")) add.session = wrap(st.session, { setAccessLevel: ok() });
    if (!has(st, "managed")) add.managed = { get: ok({}), onChanged: ev() };
    extra.storage = wrap(st, add);
  }
  // Every other native namespace (tabs, webNavigation, ...) gets the same wrapper, for its missing events.
  const spaces = {};
  const proxied = new Proxy(native, {
    get(t, k) {
      if (k === "__hush") return true;
      if (Object.prototype.hasOwnProperty.call(extra, k)) return extra[k];
      const v = Reflect.get(t, k);
      if (v && typeof v === "object" && typeof k === "string") return spaces[k] || (spaces[k] = wrap(v));
      return typeof v === "function" ? v.bind(t) : v;
    },
    has(t, k) { return k in extra || k in t; },
  });
  for (const name of ["chrome", "browser"]) {
    try { Object.defineProperty(g, name, { value: proxied, configurable: true, writable: true }); }
    catch (e) { try { g[name] = proxied; } catch (e2) {} }
  }
})();
