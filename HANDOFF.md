# Hush: handoff

A native Rust (objc2) macOS browser using WebKit. Black (OLED) UI copied from the user's Helium screenshot. DuckDuckGo is the default search engine (the user does NOT want private search as the default). Private search is opt-in: typing `!p <words>` opens Hush's own page, `hush://search?q=…` (`src/search.rs`): Hush fetches DuckDuckGo Lite results itself in an ephemeral, cookieless `NSURLSession` (no web view, no JS), unwraps DDG's click-tracking redirects, drops ads, strips tracking params, and renders a black page with a strict CSP. `hush://` pages are never recorded in history. The DDG HTML endpoint (`html.duckduckgo.com`) returns 403/202 to non-browser clients; Lite works. Profile name: `root`.

## Build / run
- `./bundle.sh` builds `target/Hush.app`. `./bundle.sh install` also copies it to /Applications and registers it with LaunchServices.
- Dev profile: `HUSH_PROFILE=devtest ./target/Hush.app/Contents/MacOS/hush`. The real profile lives at `~/Library/Application Support/Hush/root`.
- Dev hooks (only active when these env vars are set):
  - `HUSH_DEV_SCRIPT="popup:<ext-id>;open:<url>"` runs after 12s.
  - `HUSH_DEV_SCRIPT2` takes the same steps and runs after 22s. Steps: `open:<url>`, `popup:<ext-id>`, `options:<ext-id>`, `popupstate:<ext-id>`, `sitedata:` (print sites with stored data), `js:<code>` (run in the active tab), `action:<selector:>` (send a menu action), `menu:` (print the Privacy menu with checkmarks), `quit:`.
  - `HUSH_EXT_UA` overrides the extension user agent.
  - With `HUSH_DEV_SCRIPT` set, the extension shim sends errors to `http://127.0.0.1:8765` (log server: `/tmp/extlog/server.py`). An extension whose CSP `connect-src` doesn't list that address blocks the log: add it to the test copy's manifest to see errors. `loading background` with no `background ok` after it means the background script died at startup.
- Screenshot the Hush window: `/tmp/hshot <name>` writes `target/<name>.png`. Uses `/tmp/winid`, a Swift helper that finds the window ID.

## Done and verified
- UI matching the reference: tab strip, URL bar, bookmarks bar, new tab page with "Add shortcut", find bar, downloads, menus and shortcuts.
- Navigation strips tracking parameters, upgrades to HTTPS (HTTPS-Only warning, or silent http fallback when that's off), and sends the Global Privacy Control signal.
- Blocker: EasyList, EasyPrivacy, Peter Lowe and `assets/hush_extra.txt`, converted to WKContentRuleLists (`src/privacy.rs`). Scores 98% on adblock.turtlecute.org. The shield icon toggles a per-site allowlist.
- Session restore. Idle background tabs are dropped from memory after 20 minutes.
- Private windows.
- Extension host (`src/ext.rs`) plus `assets/ext-compat.js`. The shim stubs Chrome-only APIs through a Proxy and rewrites the background into `hush-bg.js`.

## Privacy hardening (branch `privacy-hardening`)
Each item, with what it protects against:
- **WebRTC off by default** (`allow_webrtc`, Privacy menu → Allow WebRTC). Sites can't use WebRTC/STUN to learn your IP. Local-IP filtering (`_setICECandidateFilteringEnabled`) is always on. Video calls need the toggle (and new tabs).
- **No DNS prefetch / preconnect / prefetch / speculation rules.** Hush doesn't look up or connect to hosts you haven't visited. DNS goes through the system resolver only (no in-browser resolver).
- **Third-party cookies fully blocked**, and WebKit tracking prevention (ITP) forced on, for every data store, including private windows. Embedded trackers can't follow you between sites. Private windows use a fresh non-persistent store per tab.
- **Clear Site Data on Quit** (off by default) plus a per-site keep-list (Privacy menu → Keep Data for <site>). Sites not on the list forget you every time Hush quits. Only real domains are cleared; `localhost` and extension storage are left alone. The quit waits at most 5s.
- **Referrer floor** (`assets/referrer-floor.js`, isolated world). Pages that ask for `unsafe-url` / `no-referrer-when-downgrade` get `strict-origin-when-cross-origin`, so other sites see at most your origin, never the full URL. WebKit's default is already that. A weak `Referrer-Policy` *header* (`unsafe-url`, `no-referrer-when-downgrade`) on a main-frame page is handled too: `window.rs` notes it on the response and, when that page commits, adds a `<meta name="referrer">` floor (`assets/referrer-header-floor.js`), which overrides the header. Without it, cross-site link clicks and redirects sent the full URL (WebKit already cuts subresource referrers to the origin). Limitations: a navigation the page starts before the commit-time script lands is not covered; iframes with a weak header are not covered; the added meta is visible to that page.
- **User agent = the installed Safari's exact UA** (read from Safari.app at launch). Hush blends in with Safari users instead of being a rare version.
- **No `window.webkit` on web pages.** The hush:// bridge lives in a private content world and only listens on hush:// pages. Sites can't tell Hush from Safari that way. Known remaining differences from Safari: `PublicKeyCredential` is hidden (passkeys need an entitlement) and `navigator.globalPrivacyControl` is true (GPC, by choice).
- **HTTPS-Only mode** (default on). If a site has no working HTTPS (failed upgrade, redirect back to http, or a non-default port), Hush shows a warning page; "Continue to HTTP site" only works for the URL that page warned about. Local hosts are exempt. Info.plist now has `NSAllowsArbitraryLoadsInWebContent` (without it ATS blocked every http page, so the old fallback never worked).
- **Block Google Ads & Analytics Everywhere** (default on). A separate content-rule list for doubleclick, googlesyndication, google-analytics, googletagmanager, etc., applied on every site, including ones where EasyList has exceptions. The per-site shield still turns it off for a broken site.
- Kept: EasyList/EasyPrivacy blocker, tracking-param stripping, GPC.

## Privacy test checklist (run before reporting privacy work done)
Run with a dev profile: `HUSH_PROFILE=devtest HUSH_DEV_SCRIPT="open:<url>" target/Hush.app/Contents/MacOS/hush`; read results with `agent-desktop snapshot`.
1. https://browserleaks.com/webrtc → RTCPeerConnection **False**, "WebRTC Leak Test: No Leak", no local/public IP.
2. https://www.dnsleaktest.com → Standard test. Servers should be your DoH/VPN provider, not your ISP. (Hush uses system DNS: this tests the Mac/Tailscale DNS setup.)
3. https://coveryourtracks.eff.org → "strong protection", tracking ads + invisible trackers blocked, fingerprint randomized; UA identical to Safari's.
4. Local probe (`/tmp/probe/server.py` on 127.0.0.1:8899): `window.webkit` undefined; cross-site Referer is origin-only, including from an `unsafe-url` page (meta and HTTP header; a `no-referrer` header or meta must still send none); no third-party cookies in a localhost iframe; no TCP connect from `<link rel=preconnect>`.
5. HTTPS-Only: http://http.badssl.com → warning; Continue → loads; reload on the warning stays on the warning; a forged `hush://allow-http?u=…` from another page is ignored; http://example.com → https.
6. Google list: on https://www.samsclub.com (EasyList exception), `securepubads.g.doubleclick.net` loads with the toggle off and is blocked with it on; Google search still works.
7. Clear on quit: keep `wikipedia.org`, visit it plus another site, quit, relaunch with `sitedata:` → only kept sites (and localhost) remain.

Last run (2026-12-07, macOS 26.6.2): 1 pass. 2 **fails outside Hush**: AT&T resolvers (Tailscale has no DoH resolvers configured, and the Mac isn't using an exit node). 3 pass: 18.3 bits, mostly the new Safari UA being rare in EFF's data. 4–7 pass.

## Extension status (Helium "Brady Main" profile)
- Dark Mode Google Docs: works, popup OK.
- Phantom: background OK. The shim maps its side panel to the toolbar popup (`popup.html?sidePanel=1`), but WebKit sizes popovers to content and a side-panel page has none, so the popover was 16x8 ("click does nothing"). Fixed: `ext::present_popup` moves WebKit's own popup web view (already loading the page, so it loads once) into a fixed 375x600 popover (`ext::show_panel`); `window.close()` from the page is ignored there, and closing the popover closes the WebKit popup. `ext::show_side_panel` creates a new web view only when an extension has cleared its popup. Verified in a fresh devtest profile: page loads at 375x600, React mounts, but the wallet view is empty there (no wallet; onboarding normally opens in a tab). Not yet tried with a real wallet: Phantom is still disabled in `root` (Extensions menu).
- Bitwarden: use the Safari build. `ext::sync_app_extensions` copies Safari web extensions from `/Applications/*.app/Contents/PlugIns/*.appex/Contents/Resources` into the profile as `appex.<App>.<plugin>` (refreshed when the manifest version changes; new ones start disabled). `appex.Bitwarden.safari`: background OK at 0% CPU, popup renders. Its vault-timeout loop awaits a native `sleep` message (`runtime.sendNativeMessage`) that the Bitwarden app answers after 10 s; with no answer the loop ran flat out (about 95% of a core, seen for 19 hours in `root` on 2026-12-14). `ext.rs` now answers `sleep` after 10 s (`native_message`, `native_sleep_secs`); every other native message still fails at once, so Bitwarden's `copyToClipboard` / `readFromClipboard` do nothing here. The Chrome build (popup spinner) and Firefox build (99% CPU) stay disabled.
- Grammarly: background loads and idles at 0% CPU (about 90 MB), and its content script attaches to pages. The old 110% CPU / 500 MB reading was Hush's own dev-log shim looping on blocked log requests (only with `HUSH_DEV_SCRIPT` set); fixed 2026-12-14. Suggestions need a signed-in account: not checked. Still disabled by default.
- Claude: background now loads. It listens to Chrome-only events at startup (`runtime.onUpdateAvailable`, `webNavigation.onHistoryStateUpdated`, ...); a missing one threw and WebKit then reported neither ok nor an error. The shim now makes any missing `onXxx` event one that never fires. The toolbar button still opens nothing (not traced), and page control uses `chrome.debugger`, which WebKit lacks, so it can't do its job here. Disable.
- Chrome Remote Desktop: needs native messaging, so it's useless here. Disable.

## Tests
`cargo test` (57 unit tests, no GUI; one runs the extension shim in the system `jsc`): URL input/stripping/HTTPS upgrade and HTTPS-Only decisions (`urlutil::http_nav`, `failed_upgrade`, `allowed_http`), `Referrer-Policy` header parsing, private search (`search.rs`), filter-list conversion, the Google list, keep-list, extension helpers, Chromium cookie decryption.

## Remaining
Done (2026-12-09): import into `root`, default browser, known-bad extensions off on import (`import::KNOWN_BAD`), zero clippy warnings, install.
1. Needs the user: enable Phantom in `root`, unlock the wallet, click the toolbar button. If the panel is blank, debug with `HUSH_DEV_SCRIPT2=popupstate:bfnaelmomeimhlpmgjnjophhpkkoljpa` and the log server.
2. Needs the user: log in to Bitwarden (Safari build) and check autofill on a login page.
3. `./bundle.sh install` no longer quits the running browser; the new build is used after Hush > Restart Hush.
