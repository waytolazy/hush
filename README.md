# Hush

A fast, private, black (OLED) web browser for macOS, written in Rust on top of Apple's WebKit.

Hush is a native AppKit app built with [objc2](https://docs.rs/objc2): no Electron, no Chromium, no bundled engine. Pages render in the system's `WKWebView`, the same engine as Safari, and Chrome-style extensions run through WebKit's own extension host. Around that, Hush adds a content blocker, HTTPS-Only mode, private search, and a quiet black UI.

![Hush showing a Wikipedia article, with the tab strip, address bar, bookmarks bar and extension buttons](docs/screenshots/hero.png)

<sub>All screenshots in this README come from the current build. Hush rendered them itself from a fresh test profile; see [How the screenshots were made](#how-the-screenshots-were-made).</sub>

---

## Contents

- [Highlights](#highlights)
- [A tour](#a-tour)
  - [New tab page](#new-tab-page)
  - [Tabs that scale](#tabs-that-scale)
  - [Built-in blocker](#built-in-blocker)
  - [HTTPS-Only mode](#https-only-mode)
  - [Private search](#private-search)
  - [Private windows](#private-windows)
  - [Extensions](#extensions)
- [Privacy, item by item](#privacy-item-by-item)
- [Performance](#performance)
- [Keyboard shortcuts](#keyboard-shortcuts)
- [Build and install](#build-and-install)
- [Development](#development)
- [Project layout](#project-layout)
- [Known limits](#known-limits)

## Highlights

- **Native and small.** One Rust binary on top of `WKWebView`, with an AppKit UI drawn in true black. It needs macOS 15.4 or later (for WebKit's extension API) and is tested on macOS 26.
- **Blocks ads and trackers out of the box.** EasyList, EasyPrivacy and Peter Lowe's list are compiled into WebKit content rules, plus a separate list that blocks Google's ad and analytics servers everywhere. It scores **97%** (126 of 130 blocked) on [adblock.turtlecute.org](https://adblock.turtlecute.org/).
- **Private by default.**
  - HTTPS-Only mode, tracking-parameter stripping and Global Privacy Control are on.
  - Third-party cookies are blocked, and WebRTC is off.
  - Hush does no DNS prefetch or preconnect, applies a referrer floor, and sends Safari's exact user agent.
- **Private search, opt-in.** Type `!p` before a search. Hush fetches DuckDuckGo results itself, with no cookies and no JavaScript, and shows them on its own page. DuckDuckGo stays the normal default search.
- **Chrome extensions.** It runs Bitwarden, Grammarly, Phantom, Dark Mode for Google Docs and the Claude extension, among others. Hush fills in the Chrome APIs WebKit lacks:
  - native messaging to the apps you installed for Chrome
  - `chrome.debugger`
  - `chrome.identity` sign-in
  - a real side panel
  - `chrome-extension://` links
- **Handles lots of tabs.** Tabs keep a minimum width and scroll sideways. The active tab is always brought into view. Idle tabs are freed from memory after 20 minutes, or sooner under memory pressure.
- **Fast to start.** A fresh profile is ready in about 0.3 s, down from about 4 s; see [Performance](#performance).

## A tour

### New tab page

A plain black page with your shortcuts ("Add shortcut") and the address bar focused, ready to type. Searches go to DuckDuckGo. The bookmarks bar sits under the address bar and supports folders (⇧⌘B shows or hides it).

![The new tab page: black, with an Add shortcut button and the address bar focused](docs/screenshots/newtab.png)

### Tabs that scale

With dozens of tabs open, tabs keep a minimum width of 80 pt and the strip scrolls sideways with the mouse wheel or trackpad. The active tab is scrolled into view. The `+` button stays pinned, and the extension and menu buttons are never covered. The active tab and the tab under the pointer show a close button. Dragging a tab near either edge scrolls the strip.

![The tab strip with 30 tabs open: scrolled so the active tab shows its close button, with a clipped tab at the left edge](docs/screenshots/tab-strip.png)

Tabs you haven't looked at for 20 minutes are dropped from memory and reload when you come back. Under memory pressure, Hush frees idle tabs sooner. It never frees the active tab, or one that is loading, playing audio or using the camera or microphone. Session restore brings tabs back lazily: only the active tab loads.

### Built-in blocker

Hush converts EasyList, EasyPrivacy, Peter Lowe's list and a small Hush list into WebKit content rules. A second list blocks Google's ad and analytics hosts (doubleclick, googlesyndication, google-analytics, googletagmanager and others) on every site, including sites EasyList makes exceptions for. The shield in the address bar turns blocking off for one site when a page breaks.

Here is the result on adblock.turtlecute.org, with the default settings and no extensions:

![adblock.turtlecute.org showing 97%: 126 of 130 blocked](docs/screenshots/adblock.png)

Compiled rule lists are content-addressed. A new profile reuses the lists already compiled for that build instead of compiling all four again, which is most of why a fresh profile now opens in about 0.3 s.

### HTTPS-Only mode

Every navigation is upgraded to HTTPS. If a site has no working HTTPS (the upgrade fails, it redirects back to http, or it uses a non-default port), Hush stops and explains why instead of silently loading plain http. "Continue to HTTP site" works only for the exact address the warning was about, and a page can't forge that link. Local hosts are exempt.

![The HTTPS-Only warning for http://http.badssl.com, with Continue to HTTP site and Go back buttons](docs/screenshots/https-only.png)

### Private search

Type `!p` and a query in the address bar. Hush fetches DuckDuckGo Lite results itself, in a cookieless session with no web view and no JavaScript. It then:

- unwraps DuckDuckGo's click-tracking redirects,
- drops ads,
- strips tracking parameters,
- shows the results on a black `hush://search` page with a strict Content Security Policy.

`hush://` pages are never written to history.

![Private search results for "webkit content blockers" on a black hush://search page](docs/screenshots/private-search.png)

### Private windows

⇧⌘N opens a private window. Each private tab gets its own throwaway data store, so nothing is saved and tabs can't see each other's cookies. Extensions never run in private windows: no toolbar buttons, no content scripts, and no `chrome-extension://` links.

![A private window on duckduckgo.com: no bookmarks bar and no extension buttons](docs/screenshots/private-window.png)

### Extensions

Hush loads unpacked Chrome (MV2 and MV3) and Safari web extensions through `WKWebExtensionController`. A compatibility layer (`assets/ext-compat.js`) is added to every extension page. It fills in the Chrome APIs WebKit doesn't have, and Hush implements the native pieces in Rust. Extensions appear as toolbar buttons with popovers and in the Extensions menu. Hush imports them from Helium on first run.

![The Bitwarden extension's popup open over rust-lang.org](docs/screenshots/ext-bitwarden.png)

What Hush adds on top of WebKit's extension support:

| Feature | How it works in Hush |
|---|---|
| Extension IDs | Extensions keep their Chrome ID, so `runtime.id` matches the page's address. Saved data is migrated from the old ID on first launch and never deleted. |
| Native messaging | Finds the native apps you installed for Chrome (also Chromium, Brave and Helium) and uses Chrome's own rules: an exact `allowed_origins` match, owner and permission checks, stdio, 4-byte length prefix, 1 MiB limit. |
| `chrome.debugger` | A subset of the Chrome DevTools Protocol mapped onto WKWebView: screenshots, script evaluation, trusted clicks and typing, and dialogs. It can't reach `hush://` pages or other extensions' pages. |
| `chrome.identity` | `launchWebAuthFlow` opens a sign-in window. Only a main-frame redirect to the extension's own `https://<id>.chromiumapp.org` completes it. |
| Side panel | `side_panel.default_path` opens as a real panel beside the page. |
| `chrome-extension://` links | Mapped to WebKit's `webkit-extension://`. A web page can open only resources the extension marks web-accessible. |
| Menus and shortcuts | Extension context-menu items and keyboard commands work. Hush's own shortcuts always win, so ⌘T stays New Tab. |
| Heavy content scripts | Extensions that inject 1 MB or more into every frame of every site default to "only on sites you allow" (Extensions menu → Allow on *site*). |

Status of the extensions tested, all without signing in (retested 2026-12-16):

| Extension | Status |
|---|---|
| Bitwarden (Safari build) | Works up to the login screen (shown above). |
| Bitwarden (Chrome build) | Works up to the login screen. It finds and starts the Bitwarden desktop app's native-messaging helper; use with the desktop app running is untested. |
| Grammarly | Popup and in-page scripts work; suggestions need sign-in. |
| Dark Mode for Google Docs | Works: popup controls, Docs darkened. |
| Phantom | Onboarding, in-page wallet APIs and messaging work on sites you allow. |
| Claude | Background, options, side panel, page control (`chrome.debugger`) and native messaging work. Login messages from claude.ai arrive. |
| Chrome Remote Desktop | The extension and its helper app work, but remotedesktop.google.com refuses any browser except Chrome. |
| NewsGuard | Popup works. Sign-in needs its Safari-only app connection, which macOS hides from other browsers. |

## Privacy, item by item

Each default and the risk it addresses:

| Setting | Default | Protects against |
|---|---|---|
| HTTPS-Only mode | On | Network snooping and tampering over plain http |
| Block Google Ads & Analytics Everywhere | On | Google ad and analytics tracking, even on sites EasyList allows |
| Allow WebRTC | Off | Sites learning your IP address through WebRTC/STUN. Turn it on for video calls. Local-IP hiding is always on. |
| Third-party cookies | Blocked | Embedded trackers following you between sites. WebKit tracking prevention is forced on in every data store. |
| Clear Site Data on Quit | Off | Sites remembering you across sessions. Optional keep-list per site. |
| DNS prefetch, preconnect, speculation rules | Never | Lookups and connections to hosts you haven't visited |
| Referrer floor | On | Other sites seeing your full URL; at most they see your origin |
| Tracking parameters | Stripped | `utm_*`, `fbclid`, `gclid` and others in links |
| Global Privacy Control | Sent | Sites that honor "do not sell or share" |
| User agent | Same as installed Safari | Standing out as a rare browser |
| `window.webkit` on web pages | Hidden | Sites detecting Hush. Its internal bridge lives in a private content world. |

The settings live under the **Privacy** menu (in the ⋯ menu at the right of the toolbar): HTTPS-Only Mode, Block Google Ads & Analytics Everywhere, Allow WebRTC (new tabs), Clear Site Data on Quit, Keep Data for This Site on Quit, and Sites Kept on Quit.

## Performance

Measured with the built-in bench harness (`src/bench.rs`). Runs were interleaved A/B on an 8 GB MacBook, comparing medians:

| Measurement | Before | After |
|---|---|---|
| Fresh profile, launch to first page allowed | 3972 ms | **296 ms** |
| Hacker News, page finished | 1195 ms | **876 ms** |
| NYT, DOMContentLoaded | 2222 ms | **1350 ms** |
| NYT, page finished | 2939 ms | **2152 ms** |
| 300-request test page, DOMContentLoaded | 218 ms | **47 ms** |

Across 7 sites, the median page-finish time dropped by 51 ms with a clean profile and by 146 ms with extensions installed.

What changed:
- **Content-addressed blocker lists:** a fresh profile no longer recompiles all four lists.
- **Cosmetic filtering:** one rule per domain instead of a per-request regex.
- **Prewarmed web process:** new tabs open about 33 ms faster.
- **Heavy extensions:** extensions that inject huge scripts into every frame now run only on sites you allow.
- Smaller fixes: a debounced suggestion list, cached favicons, and a 10 s timeout on upgraded loads.

### Memory

Measured on 18 Dec 2026 on an 8 GB M3 MacBook (macOS 26.6) with `footprint`, which reports the same number as Activity Monitor's Memory column. Each total is the whole app: Hush plus the WebKit page, GPU and network processes macOS assigns to it, and Chrome plus its renderer, GPU and utility processes. Fresh profiles, no extensions, two interleaved rounds, three samples per round 40 to 80 s after launch.

| Test | Hush | Chrome |
|---|---|---|
| Reopen a 10-tab session | **139 MB** | 1,782 MB |
| Same 5 pages open and loaded | 1,250 MB | **1,133 MB** |
| Browser process alone, with those 5 pages | **34 MB** | 146 MB |

- **Reopen a 10-tab session:** Hush restores its saved session and loads only the active tab (Hacker News). The other nine load when you click them. Chrome was given the same 10 URLs at launch and loaded all of them.
- **Same 5 pages:** Hacker News, Wikipedia, GitHub, NYT and YouTube, all loaded. The pages take most of the memory here, and WebKit pages cost about 10% more than Chrome's, even with Hush's blocker on.
- **Everyday use:** my own profile with 4 tabs, sampled every 10 s for 5 minutes: 418 to 420 MB in total, 153 MB of it for the Hush process.

Hush saves memory by not keeping pages it doesn't need: sessions restore lazily, and idle tabs are freed after 20 minutes (see [Tabs that scale](#tabs-that-scale)).

## Keyboard shortcuts

| Action | Keys |
|---|---|
| New tab / window / private window | ⌘T / ⌘N / ⇧⌘N |
| Reopen closed tab | ⇧⌘T |
| Close tab / window | ⌘W / ⇧⌘W |
| Address bar | ⌘L |
| Next / previous tab | ⌃Tab / ⌃⇧Tab, ⌘} / ⌘{, ⌥⌘→ / ⌥⌘← |
| Go to tab 1–9 | ⌘1 … ⌘9 |
| Back / forward | ⌘[ / ⌘] |
| Reload / reload ignoring cache | ⌘R / ⇧⌘R |
| Find / next / previous | ⌘F / ⌘G / ⇧⌘G |
| Copy page URL | ⇧⌘C |
| Bookmark page / toggle bookmarks bar | ⌘D / ⇧⌘B |
| Zoom in / out / actual size | ⌘= / ⌘- / ⌘0 |
| Downloads | ⌥⌘J |
| Clear browsing data | ⇧⌘⌫ |
| Full screen | ⌃⌘F |

## Build and install

You need macOS 15.4 or later, the Xcode command line tools, and a Rust toolchain (`rustup`).

```bash
git clone https://github.com/waytolazy/hush.git
cd hush
./bundle.sh            # builds target/Hush.app (release, signed)
./bundle.sh install    # also copies it to /Applications and registers it
```

`./bundle.sh install` doesn't quit a running Hush; choose **Hush → Restart Hush** to switch to the new build. To make Hush your default browser, choose **Hush → Make Hush the Default Browser**.

On first launch, Hush offers to import bookmarks, history, cookies and extensions from Helium. Your profile lives in `~/Library/Application Support/Hush/<profile>` (default `root`).

## Development

```bash
cargo test --release     # 137 unit tests, no GUI
cargo clippy --release   # kept at zero warnings
```

The tests cover URL handling and HTTPS-Only decisions, `Referrer-Policy` parsing, private search, filter-list conversion, tab-strip geometry, the choice of which tabs to free under memory pressure, extension helpers, native-messaging host lookup, and Chromium cookie decryption. One test runs the extension shim in the system's `jsc`.

Useful environment variables (only read when set):

| Variable | Effect |
|---|---|
| `HUSH_PROFILE=<name>` | Use another profile, e.g. `devtest` |
| `HUSH_BENCH="<url> <url>"` | Print launch and page-load timings, then quit (`HUSH_BENCH_ROUNDS=2` for warm runs) |
| `HUSH_DEV_SCRIPT="<steps>"` | Run dev steps 12 s after launch (`HUSH_DEV_SCRIPT2`: after 22 s) |
| `HUSH_NO_PREWARM=1` | Turn off the prewarmed web process |

Dev steps, separated by `;`:
- `open:<url>`, `private:<url>`, `popup:<ext-id>`, `options:<ext-id>`
- `js:<code>`, `action:<selector:>`, `menu:`, `sitedata:`
- `size:<w>x<h>`, `wait:<secs>`, `shot:<file.png>`, `shotlast:<file.png>`, `quit:`

**Test builds:** run them under their own bundle id. WebKit keeps compiled content rules per bundle id, so a test build under the real id can delete your compiled lists. Copy `target/Hush.app` and change `CFBundleIdentifier` with PlistBuddy. Pre-seed a new profile's `settings.json` with `{"imported_helium":true,"extensions_imported":true}` to skip the import prompt.

### How the screenshots were made

The images in `docs/screenshots` were made with the `shot:` dev step (`src/devshot.rs`). It needs no Screen Recording permission:
1. Core Animation renders the window's own layers.
2. Each visible web view's snapshot is drawn over its frame.
3. Extension popovers are drawn on top.

The test copy ran under a separate bundle id with a fresh profile: no accounts, no history, and a few public bookmarks. For example:

```bash
HUSH_PROFILE=readme HUSH_DEV_SCRIPT="size:1280x800;open:https://en.wikipedia.org/wiki/WebKit;wait:10;shot:/tmp/hero.png;quit:" \
  ./Hush.app/Contents/MacOS/hush
```

## Project layout

| Path | What it does |
|---|---|
| `src/app.rs` | App delegate, menus, shared WebKit configuration, downloads, session restore, dev steps |
| `src/window.rs` | Browser window: navigation policy, HTTPS-Only, dialogs, extension window and tab delegates |
| `src/tab.rs`, `src/tabstrip.rs` | Tabs (lazy, discardable) and the scrolling tab strip |
| `src/urlbar.rs`, `src/urlutil.rs` | Address bar, suggestions, URL input, tracking-parameter stripping, HTTPS upgrade |
| `src/bookmarkbar.rs`, `src/favicon.rs`, `src/store.rs` | Bookmarks bar, favicons, settings, history, bookmarks |
| `src/privacy.rs` | Blocker lists, content-rule compiling, per-site allowlist, clear-on-quit |
| `src/search.rs` | `!p` private search (`hush://search`) |
| `src/ext.rs` | Extension host: loading, IDs and storage migration, permissions, popups, side panel, menus, commands |
| `src/nativemsg.rs` | Chrome native messaging (host lookup, checks, stdio framing) |
| `src/cdp.rs` | `chrome.debugger` (a DevTools Protocol subset) |
| `src/identity.rs` | `chrome.identity.launchWebAuthFlow` |
| `src/extnav.rs` | `chrome-extension://` to `webkit-extension://` mapping |
| `src/import.rs` | Import from Helium (bookmarks, history, cookies, extensions) |
| `src/bench.rs`, `src/devshot.rs` | Page-load bench harness; dev screenshots |
| `assets/` | Filter lists, extension compatibility layer, new tab page, referrer floor scripts |
| `HANDOFF.md` | Detailed engineering notes: what was tested, how, and why |

## Known limits

- **Passkeys:** `PublicKeyCredential` is hidden; passkeys need an Apple entitlement.
- **WebRTC:** off by default, so video calls need Privacy → Allow WebRTC (applies to new tabs).
- **Chrome-only sites:** Google's Remote Desktop site refuses non-Chrome browsers.
- **Safari-only extension links:** extensions that need their Safari app connection (NewsGuard sign-in) can't get it outside Safari.
- **Extension API gaps:**
  - `runtime.lastError` can't be set in WebKit, so callback-style errors from Hush's added APIs arrive without it; promise-style calls report errors normally.
  - An interactive `launchWebAuthFlow` started from a service worker loses its answer if sign-in takes longer than about 30 s. Start it from an extension page instead.
  - `chrome.debugger` has no `Page.navigate`, console or network events.
- **DNS:** Hush uses the system resolver; set up DNS-over-HTTPS or a VPN at the system level.
