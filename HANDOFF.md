# Hush: handoff

A native Rust (objc2) macOS browser using WebKit. Black (OLED) UI copied from the user's Helium screenshot. DuckDuckGo is the search engine. Profile name: `root`.

## Build / run
- `./bundle.sh` builds `target/Hush.app`. `./bundle.sh install` also copies it to /Applications and registers it with LaunchServices.
- Dev profile: `HUSH_PROFILE=devtest ./target/Hush.app/Contents/MacOS/hush`. The real profile lives at `~/Library/Application Support/Hush/root`.
- Dev hooks (only active when these env vars are set):
  - `HUSH_DEV_SCRIPT="popup:<ext-id>;open:<url>"` runs after 12s.
  - `HUSH_DEV_SCRIPT2` takes the same steps and runs after 22s. Steps: `open:<url>`, `popup:<ext-id>`, `options:<ext-id>`, `popupstate:<ext-id>`, `sitedata:` (print sites with stored data), `js:<code>` (run in the active tab), `action:<selector:>` (send a menu action), `menu:` (print the Privacy menu with checkmarks), `quit:`.
  - `HUSH_EXT_UA` overrides the extension user agent.
  - With `HUSH_DEV_SCRIPT` set, the extension shim sends errors to `http://127.0.0.1:8765` (log server: `/tmp/extlog/server.py`).
- Screenshot the Hush window: `/tmp/hshot <name>` writes `target/<name>.png`. Uses `/tmp/winid`, a Swift helper that finds the window ID.

## Done and verified
- UI matching the reference: tab strip, URL bar, bookmarks bar, new tab page with "Add shortcut", find bar, downloads, menus and shortcuts.
- Navigation strips tracking parameters, upgrades to HTTPS with an http fallback, and sends the Global Privacy Control signal.
- Blocker: EasyList, EasyPrivacy, Peter Lowe and `assets/hush_extra.txt`, converted to WKContentRuleLists (`src/privacy.rs`). Scores 98% on adblock.turtlecute.org. The shield icon toggles a per-site allowlist.
- Session restore. Idle background tabs are dropped from memory after 20 minutes.
- Private windows.
- Extension host (`src/ext.rs`) plus `assets/ext-compat.js`. The shim stubs Chrome-only APIs through a Proxy and rewrites the background into `hush-bg.js`.

## Extension status (Helium "Brady Main" profile)
- Dark Mode Google Docs: works, popup OK.
- Phantom: background OK. The toolbar click does nothing yet: it sets an empty popup and expects Chrome's side panel. The shim's `sidePanel`→popup mapping isn't taking effect; WebKit may be caching the service worker, or Phantom uses a different path. Still under investigation.
- Bitwarden: use the Safari build. `ext::sync_app_extensions` copies Safari web extensions from `/Applications/*.app/Contents/PlugIns/*.appex/Contents/Resources` into the profile as `appex.<App>.<plugin>` (refreshed when the manifest version changes; new ones start disabled). `appex.Bitwarden.safari`: background OK at 0% CPU, popup renders. The Chrome build (popup spinner) and Firefox build (99% CPU) stay disabled.
- Grammarly: spins at about 110% CPU and 500 MB. Disable by default.
- Claude: background fails (WKWebExtensionContextErrorDomain code 6). Disable.
- Chrome Remote Desktop: needs native messaging, so it's useless here. Disable.

## Remaining
1. Finish Phantom (side panel). Verify Bitwarden autofill (content scripts) after login.
2. Disable Grammarly, Claude and Remote Desktop by default on import.
3. Run the real first-run import into `root`. Needs the user: a keychain "Allow" prompt for "Helium Storage Key".
4. `./bundle.sh install`, then the menu item "Make Hush the Default Browser" (macOS shows a confirmation).
5. Cleanup: compiler warnings, the dead `store::session/set_session`, `ui::font_medium`.
