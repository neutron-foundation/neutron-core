# Porting an Electron app

`sdk/electron` is a compatibility layer that lets an Electron app's main-process code run as a Neutron particle backend with few changes. It covers the most used part of Electron's API on top of `@neutron/api` (`docs/backend-api.md`). Anything it does not cover throws an error saying so; it never silently does nothing.

| File | What it is |
| --- | --- |
| `sdk/electron/index.cjs` | The main-process `electron` module. The Node runtime core preloads `sdk/js/register.mjs`, which maps `require('electron')` and `import ... from 'electron'` to this file, so nothing needs installing. |
| `sdk/electron/renderer.js` | A plain script for pages: `ipcRenderer` and `contextBridge` over `window.neutron`. |
| `sdk/electron/rebuild.mjs` | Rebuilds native Node modules for the runtime core, like `electron-rebuild`. |

## 1. Manifest

Add a `particle.json` next to `main.js`, and move the files your windows load into the content directory (`app/` by default, or set `"content"`). That directory is served as `particle://app/`.

```json
{
  "id": "com.example.chat",
  "name": "Chat",
  "version": "1.4.0",
  "engine": { "chromium": "^156" },
  "requires": ["ipc", "dialog"],
  "allowOrigins": ["https://chat.example.com"],
  "backend": { "runtime": "node@^26", "entry": "main.js" }
}
```

`name` and `version` are what `app.getName()` and `app.getVersion()` return; `package.json` is not read. List in `allowOrigins` every remote origin your windows load that needs IPC (the page bridge only exists on `particle://app` and those origins). Remove `electron` from your dependencies.

## 2. `main.js`

Most code runs unchanged. The usual edits:

- `win.loadFile('index.html')` loads `particle://app/index.html`. Relative paths are relative to the content directory; absolute paths (`path.join(__dirname, 'app', 'index.html')`) must be inside it. `loadURL('file://...')` is mapped the same way; `loadURL('https://...')` loads as is.
- Remove `webPreferences.preload`, `nodeIntegration: true`, `contextIsolation: false`, `sandbox: false`, and `webSecurity: false`; they throw (see "Security differences"). `contextIsolation: true`, `nodeIntegration: false`, and `sandbox: true` are accepted, since that is how Neutron pages always are. Other `webPreferences` and other `BrowserWindow` options are ignored with a one-time warning on stderr.
- Create windows after `app.whenReady()` (or in `app.on('ready')`), as in Electron; earlier throws.
- The native window is created by the first `loadURL` or `loadFile`, because the core protocol creates a window together with its URL. Calls before that are remembered (`setTitle`) or applied at creation (`focus`, `show`).
- `clipboard.readText()` returns a `Promise<string>`, not a string: write `await clipboard.readText()`.
- Code that used Node in pages (`fs`, `child_process`) moves into `main.js` behind an `ipcMain.handle` channel.
- Give `Menu.popup` an `x` and `y` (Neutron cannot read the cursor position), and `new Tray` the path of a PNG inside the particle directory instead of a `nativeImage`.
- Replace unsupported modules (`Notification`, `globalShortcut`, ...) or guard them; requiring `electron` and destructuring them works, using them throws.
- `console.log` in the backend goes to stderr, because stdout carries the protocol.

## 3. Renderer

Pages have no Node and no `require('electron')`. Copy `sdk/electron/renderer.js` into the content directory and load it first; it defines `window.neutronElectron = { ipcRenderer, contextBridge }`. Then load what used to be your preload script as an ordinary page script:

```html
<script src="neutron-electron.js"></script>   <!-- copy of sdk/electron/renderer.js -->
<script src="preload.js"></script>
<script src="renderer.js"></script>
```

```js
// preload.js: was `const { contextBridge, ipcRenderer } = require('electron')`
const { contextBridge, ipcRenderer } = window.neutronElectron
contextBridge.exposeInMainWorld('api', {
  add: (a, b) => ipcRenderer.invoke('add', a, b),
  onPush: (cb) => ipcRenderer.on('push', (_event, value) => cb(value)),
})
```

Pages can also call `window.neutron` directly; see "Wire encoding".

## Preload scripts

`webPreferences.preload` throws. A Neutron page has no preload world: no separate JavaScript context that runs before the page with privileges the page lacks, and no Node.js. The page bridge `window.neutron` is the only privileged surface, and it is injected by the core host for allowed origins.

Supporting a "restricted preload" would mean injecting the file into the main world with `webview.executeScript` once the page has loaded. That runs after the page's own scripts, so `window.api` would not exist when the page first needs it, and it would give the preload no more isolation than a page script. It would look like Electron's preload while behaving differently in both timing and security, which is worse than a clear error. Loading the preload's `contextBridge` code as the first page script, as shown above, keeps its exact behavior (the API exists before the page's scripts run) and is honest about what it is.

## Wire encoding for IPC

Electron's `invoke` and `send` take any number of arguments; Neutron's take one payload. The shim's encoding, used in both directions:

- The payload is the JSON array of the Electron arguments: `ipcRenderer.invoke('add', 2, 3)` sends `neutron.invoke('add', [2, 3])`, and `ipcMain.handle('add', (event, a, b) => a + b)` receives `a = 2`, `b = 3`. The handler's return value is the result as is.
- `win.webContents.send('push', 'a', 2)` and `event.reply` send `ipc.send` with payload `['a', 2]`; `ipcRenderer.on('push', (event, x, y) => ...)` receives `x = 'a'`, `y = 2`.
- When unpacking, a payload that is not an array is one argument and `null` is none, so pages and backends that use `window.neutron` or `@neutron/api` directly still interoperate (a single array argument must therefore be wrapped: `invoke('x', [list])`).
- Arguments must be JSON-serializable; `Date`, `Map`, `Buffer`, and typed arrays do not survive as they do with Electron's structured clone.

## Supported API

| API | Notes |
| --- | --- |
| `app.whenReady()`, `app.isReady()`, `app.on('ready')` | After the launcher's `app.ready`. |
| `app.on('window-all-closed')` | When the last window closes. Without a listener the app quits, as in Electron on Windows and Linux. On macOS the app quits after the listeners run even if they did not call `app.quit()`, because Neutron has no dock `'activate'` event to reopen a window from. |
| `app.on('before-quit' \| 'will-quit')` | Emitted by `app.quit()` (also the default quit above), `preventDefault()` cancels. Not emitted when the launcher quits on its own. |
| `app.on('quit')` | When the launcher ends the backend's stdin, just before exit. |
| `app.quit()`, `app.exit(code)` | |
| `app.getName()`, `app.name`, `app.getVersion()` | From the manifest, passed by the launcher in `NEUTRON_APP_NAME` and `NEUTRON_APP_VERSION`; available before ready. |
| `app.getPath(name)` | `'userData'` and `'sessionData'` are the particle's data directory (`NEUTRON_APP_DATA_DIR`); `'temp'`, `'home'`. Other names throw. |
| `app.getAppPath()` | The particle directory. |
| `app.requestSingleInstanceLock()`, `hasSingleInstanceLock()`, `releaseSingleInstanceLock()` | Stubs: always `true`, with a warning. Neutron has no single-instance lock yet, so a second launch starts a second instance and `'second-instance'` never fires. |
| `new BrowserWindow({ width, height, title, show, webPreferences })` | `show: false` creates a hidden window, but `show()` on it then throws (the protocol has no `window.show`). |
| `win.loadURL(url)`, `win.loadFile(path, { query, search, hash })` | Resolve on `did-finish-load`. `loadURL` takes `particle:`, `https:`, and `http:` URLs, and `file:` URLs inside the content directory (mapped to `particle://app/`, keeping query and hash); other schemes and invalid URLs reject. A load that fails never resolves. |
| `win.close()`, `win.destroy()`, `win.focus()`, `win.show()`, `win.isDestroyed()` | `close` emits a preventable `'close'`. |
| `win.setTitle(t)`, `win.getTitle()` | `getTitle` returns the last title set from the backend, or the app name; Neutron cannot read the page's `<title>`. |
| `win.on('close' \| 'closed' \| 'ready-to-show')` | `'close'` after the user closed the window cannot be prevented. |
| `win.id`, `BrowserWindow.getAllWindows()`, `fromId(id)`, `fromWebContents(wc)` | |
| `win.webContents.send(channel, ...args)` | |
| `win.webContents.executeJavaScript(code)` | Resolves with the JSON value of the code's completion (awaited if a promise), rejects with its error. Waits for the first page load. Needs `window.neutron` on the page: on other origins it rejects after 30 s. The result is accepted only from the origin the script was run on, with a random token. The script runs through `eval`, so a page whose CSP lacks `'unsafe-eval'` makes it reject. |
| `webContents.on('did-finish-load' \| 'destroyed')`, `getURL()`, `loadURL`, `loadFile`, `isDestroyed()`, `id` | |
| `ipcMain.handle`, `handleOnce`, `removeHandler` | A thrown error rejects the page's promise with its message. |
| `ipcMain.on`, `once`, `addListener`, `removeListener`, `off`, `removeAllListeners` | The event has `sender` (the window's `webContents`, with `send`), `reply(channel, ...args)`, `senderFrame.origin`, `senderFrame.url`. Only `origin` comes from the engine and is authoritative; `url` is the window's loaded page when it has the same origin, otherwise `origin + '/'`. |
| `dialog.showOpenDialog([win], { title, properties })` | Returns `{ canceled, filePaths }`. `properties`: `openFile`, `openDirectory`, `multiSelections`; others and other options are ignored with a warning. Without `win`, uses the first open window. |
| `shell.openExternal(url)` | `https:`, `http:`, and `mailto:` only; others reject (`denied`). |
| `clipboard.readText()`, `clipboard.writeText(text)` | Asynchronous (return promises). |
| `Menu.buildFromTemplate(template)`, `new Menu()`, `append`, `insert`, `getMenuItemById`, `items` | Items: `label`, `type` (`normal`, `separator`, `checkbox`, `submenu`; `radio` is shown as a checkbox), `id`, `enabled`, `checked`, `visible`, `click`, `submenu`. In popup and tray menus, `role` works for `quit` and `close`; items with other roles are left out with a warning (the application menu takes more roles, below). `accelerator` works in the application menu only. Other item options (`icon`, `sublabel`, ...) are ignored with a warning. |
| `menu.popup({ window, x, y, callback })` | A popup menu at (`x`, `y`) in the window's content, through the core's `menu.popup` (the core needs the `menu` capability, which Chromium and every system webview core have). Without `x` and `y` it opens at the top left. `click(menuItem, browserWindow, event)` runs for the chosen item, and a checkbox's `checked` flips first. Emits `'menu-will-show'` and `'menu-will-close'`. |
| `Menu.setApplicationMenu(menu)`, `Menu.getApplicationMenu()` | The menu bar, through the core's `menu.setApplicationMenu` (capability `app-menu`, which every web core has: Chromium and the macOS, Windows, and Linux system webviews; on a core without it the menu is stored with a warning and not shown). Items keep their `accelerator` in the protocol's grammar (docs/protocol.md): spaces around `+` are dropped and `Ctrl++` means the plus key, and an accelerator with a key Neutron does not know, such as `Insert`, `numadd`, or `AltGr`, is left out with a warning while its item stays. A submenu with the `help`, `window`, or another submenu role and no label gets the role's usual label. If the core refuses a menu, the previous one stays on screen and keeps working. As in Electron, the `quit` role calls `app.quit()` (so `before-quit` and `will-quit` are emitted) and is labelled Quit <name> on macOS, Exit on Windows, and Quit on Linux; a role on an item takes the place of its `click`; a hidden (`visible: false`) item is left out of the menu but its accelerator still works; and `setApplicationMenu(null)` leaves the menu bar as it is on macOS and removes it elsewhere. Roles: `appMenu`, `fileMenu`, `editMenu`, `viewMenu` (full screen only), and `windowMenu` become submenus, and `about`, `hide`, `hideOthers`, `unhide`, `quit`, `undo`, `redo`, `cut`, `copy`, `paste`, `pasteAndMatchStyle`, `delete`, `selectAll`, `minimize`, `zoom`, `close`, `front`, and `togglefullscreen` are carried out by the core. Other roles, such as `reload` and `toggleDevTools`, leave their item out with a warning, and top-level items that are not submenus are left out as on macOS. `click` gets the focused window. The menu is sent when this is called, so later item changes show after calling it again. A menu set before `ready` is sent at `ready`. |
| `new Tray(path)`, `tray.setImage(path)`, `setToolTip`, `setContextMenu(menu)`, `destroy`, `isDestroyed`, `on('click')` | Through the launcher's `tray.set` (see `docs/backend-api.md` for where a tray exists). The icon is a PNG path inside the particle directory, relative to it. One tray per particle. The menu is sent when `setContextMenu` is called, so later item changes show after calling it again, as with Electron on Linux. Tray `click` handlers get no window. The `'click'` bounds and position are zeros. |
| `autoUpdater.on('update-downloaded' \| 'update-available' \| 'update-not-available' \| 'checking-for-update' \| 'before-quit-for-update' \| 'error')`, `checkForUpdates()`, `quitAndInstall()`, `setFeedURL()`, `getFeedURL()` | Neutron installs a packaged app's updates itself, from the channel the package names (`neutron build --update-url`; see `docs/updates.md`, \"Particle updates\"), so `setFeedURL` is ignored with a warning. When an update is installed while the app runs, `'update-available'` and then `'update-downloaded'` are emitted, with the new version as `releaseName` and empty `releaseNotes`. `checkForUpdates()` does not fetch anything: it emits `'checking-for-update'`, then those two again if an update is installed, else `'update-not-available'`. `quitAndInstall()` emits `'before-quit-for-update'`, `before-quit`, and `will-quit` (not preventable), then restarts the app on the update; without one it emits `'error'`. An app with no `'update-downloaded'` listener gets Neutron's Restart/Later prompt instead. |
| Renderer: `ipcRenderer.invoke`, `send`, `on`, `once`, `addListener`, `off`, `removeListener`, `removeAllListeners` | `window.neutronElectron.ipcRenderer`. Listeners get `(event, ...args)`; `event.sender` is `ipcRenderer`. |
| Renderer: `contextBridge.exposeInMainWorld(name, api)` | Defines a read-only `window[name]` and freezes `api` (its top level), so page scripts cannot replace its functions; throws if `window[name]` exists. |

IPC arguments are sent as JSON, in both directions. `undefined` becomes `null`, except that trailing `undefined` arguments are dropped so the receiver's default parameters apply.

## Not supported yet

These throw an `Error` whose message names the API and says Neutron does not support it yet (`code: 'ERR_NEUTRON_UNSUPPORTED'`). Requiring and destructuring them works; any use throws.

- Modules: `BaseWindow`, `BrowserView`, `contentTracing`, `crashReporter`, `desktopCapturer`, `globalShortcut`, `inAppPurchase`, `MessageChannelMain`, `nativeImage`, `nativeTheme`, `net`, `netLog`, `Notification`, `powerMonitor`, `powerSaveBlocker`, `protocol`, `pushNotifications`, `safeStorage`, `screen`, `session`, `ShareMenu`, `systemPreferences`, `TouchBar`, `utilityProcess`, `View`, the `webContents` module (use `win.webContents`), `WebContentsView`, `webFrameMain`.
- Renderer modules in the backend: `contextBridge`, `ipcRenderer`, `webFrame`, `webUtils`.
- Any other name on `require('electron')`, such as `remote`. `electron/main` and `electron/common` resolve to the same module; `electron/renderer` does not resolve in the backend.
- Every member of `app`, `BrowserWindow`, `webContents`, `ipcMain`, `dialog`, `shell`, `clipboard`, `Menu`, and `Tray` not in the table above, for example `app.dock`, `app.setBadgeCount`, `app.getPath('documents')`, `win.maximize`, `win.setBounds`, `win.webContents.openDevTools`, `dialog.showSaveDialog`, `dialog.showMessageBox`, `shell.openPath`, `clipboard.readImage`, `tray.popUpContextMenu`, `tray.setTitle`. Setting a property these objects do not have (`win.fullScreen = true`, `app.badgeCount = 3`) throws too.
- `loadURL` options (`userAgent`, `extraHeaders`, `postData`, ...), and `show()` on a window created with `show: false`.
- Renderer: `ipcRenderer.sendSync`, `sendToHost`, `postMessage`, `contextBridge.exposeInIsolatedWorld`.
- Settings that would restrict the page more than Neutron does: `webPreferences.partition`, `session`, `devTools: false`, `javascript: false`. A particle has one profile, and devtools and JavaScript cannot be turned off per window yet.
- Listeners for events apps use as security guards: `will-navigate`, `will-frame-navigate`, `will-redirect`, `web-contents-created`, `certificate-error`, `select-client-certificate`, `login`. Neutron never emits them, so a listener would guard nothing; restrict where pages can go with the manifest's `allowOrigins` instead.
- Always refused, not "yet": `webPreferences.preload`, `nodeIntegration`, `nodeIntegrationInWorker`, `nodeIntegrationInSubFrames: true` (any truthy value of these), `contextIsolation: false`, `sandbox: false`, `webSecurity: false`, `allowRunningInsecureContent: true`, `enableRemoteModule: true`.

Event listeners are the exception: registering one for an event Neutron never emits (`app.on('activate')`, `win.on('resize')`) warns once on stderr instead of throwing, because apps register platform events unconditionally and throwing would stop them from starting. Those listeners never run.

## Security differences from Electron

- **Pages never get Node.js.** There is no `nodeIntegration`, no preload with Node, and no `remote`; the options that would enable them throw instead of being ignored, so a port cannot quietly ship a weaker configuration than it asked for. All privileged code runs in the backend.
- **No isolated world.** `contextBridge.exposeInMainWorld` just defines a property on `window`. Electron's context isolation keeps the page from reaching the preload's `ipcRenderer`; in Neutron the page already has `window.neutron`, so every script on the page (including third-party scripts and anything injected through XSS) can call every IPC channel. Treat every `ipcMain` handler as reachable by the page: validate arguments and do not expose generic "run this"/"read any file" channels.
- **The bridge exists only on allowed origins.** `window.neutron` (and so everything in `renderer.js`) is present on `particle://app` and on the manifest's `allowOrigins`, and the core host rejects bridge calls from other origins even if forged. A window navigated to any other site has no IPC at all. This is an origin check, not a sandbox boundary: content you allow is fully trusted with IPC. Check `event.senderFrame.origin` in handlers that only your own pages should use.
- **Content is served from `particle://app/`, not `file://`.** Pages cannot read arbitrary local files, and paths escaping the content directory (including through symlinks) return 404.
- **`shell.openExternal` is restricted** to `https:`, `http:`, and `mailto:` URLs by the launcher.
- **Profiles are per particle.** Each particle has its own engine profile and data directory; engine binaries are shared, running engine processes are not.

## Native modules

Native addons must be built for the runtime core's Node version, not the developer's Node or Electron's. In the particle directory, after `npm install`:

```sh
node <neutron>/sdk/electron/rebuild.mjs --core <runtime core dir>   # --dry-run to only print the command
```

`<runtime core dir>` is the directory `packaging/node-core.sh` prints, or the installed core; it holds `core.json` with the Node version. The script runs

```sh
npm rebuild --runtime=node --target=<core version> --arch=<arch> --disturl=https://nodejs.org/dist [--nodedir=<core>]
```

with the core's `bin` directory first on `PATH`, so install scripts that spawn `node` (node-gyp, prebuild-install, node-gyp-build) build for, and check against, the core's ABI. `--nodedir` is passed when the core includes Node's headers (`include/node/node.h`); otherwise node-gyp downloads the headers for that exact version. Arguments after `--` go to `npm rebuild` (for example `-- better-sqlite3` to rebuild one package). Because the backend runs on plain Node, modules with N-API prebuilds for that Node version need no rebuild.

## Tests

`node --test sdk/electron/test/` runs Electron-style backends (`test/fixtures`) under `node --import sdk/js/register.mjs` against a fake launcher (`test/launcher.mjs`) that plays the launcher side of `docs/backend-api.md`, and runs `renderer.js` against a fake `window.neutron`.
