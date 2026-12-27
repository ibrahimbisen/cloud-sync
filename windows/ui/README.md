# The windows of Cloud Sync for Windows and for Mac

`index.html`, `app.css` and `app.js` are shared: the Mac app puts the same three files in its bundle (`project.yml`).
Run `node tools/window-checks/check.mjs` after a change to them.

## Windows

| Where | What |
|---|---|
| `ui/index.html`, `app.css`, `app.js` | One page for the tray panel, the settings and the sign-in window. Built into the exe. |
| `src/ui/web.rs` | The windows and WebView2: opening, closing, sleeping, what is refused |
| `src/ui/message.rs` | The only messages the page may send |
| `src/ui/placement.rs`, `icons.rs`, `assets.rs` | Place of the panel, icon of each state, the page's files and its security policy |
| `src/tray.rs` | The tray icon, the short menu, and the full menu for a PC without WebView2 |
| `src/ui_api.rs` | The engine's side: `state()` and `command()` |
| `res/tray/*.ico` | Tray icons, drawn by `res/make_tray_icons.py` |
| `preview/` | A program that shows the windows with made-up data; it can run beside the installed app |

## Mac

| Where | What |
|---|---|
| `App/WebWindows.swift` | The panel under the menu-bar icon and the two windows; a page that crashes or does not start; when the old menu and windows take over |
| `App/WindowPage.swift` | The page's own address (`cloudsync-page://app`), its files and its security policy |
| `App/WindowMessage.swift` | The only messages the page may send |
| `App/WindowState.swift` | The state, from the menu's numbers |
| `App/WindowCommands.swift` | What the buttons do |

The page sees which app it is in by the bridge: `chrome.webview` (objects) or `webkit.messageHandlers.cloudsync` (JSON
text). On a Mac `<html>` has the class `mac`. The state's `can` says what an app can not do (`pause`, `limits`,
`signOut`, `browserSignIn`, `log`) and whether it has a menu of its own (`menu`: the "More" button). Windows sends no
`can`: everything but `menu` is there.

## Both

Colours carry meaning only: blue = files moving, amber = needs you, red = delete, green = check passed.

The page alone, in both modes, in a headless Edge or Chrome (Node 22 or newer, nothing to install):

    node tools/window-checks/check.mjs
    node tools/window-checks/pictures.mjs pictures      # the Mac mode, light and dark

Try the Windows windows, without the engine and without touching any files:

    cargo run --features preview --bin cloudsync-preview              # a tray icon to click
    cargo run --features preview --bin cloudsync-preview -- show paused
    cargo run --features preview --bin cloudsync-preview -- menu      # as on a PC without WebView2
    cargo run --features preview --bin cloudsync-preview -- check     # hostile names, keys, every button
    cargo run --features preview --bin cloudsync-preview -- tray      # the icon: clicks, a new taskbar, the end of Windows
    cargo run --features preview --bin cloudsync-preview -- update-box # the updater's question with a window open
    cargo run --features preview --bin cloudsync-preview -- measure   # opening times and memory
    cargo run --features preview --bin cloudsync-preview -- shots pictures && python preview/sheet.py pictures
