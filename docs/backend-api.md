# Backend API, version 1

A particle may run backend code, the equivalent of Electron's main process. Its manifest names a runtime core and an entry script:

```json
"backend": { "runtime": "node@^24", "entry": "main.js" }
```

The launcher resolves the runtime like an engine (`node@^24` means engine `node`, range `^24`) from the same core store, starts `<runtime host> <entry>` in the particle directory, and talks to it over the backend's stdin and stdout with the framing from `docs/protocol.md`. The backend's stderr goes to the launcher's stderr. With a backend, the launcher creates no window on its own; the backend does.

## Backend to launcher

Requests the launcher forwards to the core host, renumbering IDs: `window.create`, `window.close`, `window.setTitle`, `window.focus`, `webview.navigate`, `webview.executeScript`, `ipc.send`, `dialog.openFile`, `menu.popup`, `menu.setApplicationMenu`. Results and errors come back unchanged.

Requests the launcher answers itself:

| Method | Params | Result |
| --- | --- | --- |
| `app.info` | none | `id`, `name`, `version`, `dataDir` (the particle's own data directory, outside the engine profile), `engine`, `engineVersion`, `capabilities` |
| `app.quit` | none | `{}`; closes the host, then ends the backend's stdin |
| `app.restart` | none | `{}`; quits as `app.quit` does, then starts the app again, running the newest installed update (see `docs/updates.md`, "Particle updates") |
| `app.promptRestart` | none | Asks the user in a native dialog (Restart or Later) whether to restart into the update `app.updateReady` announced, and answers `{ "restart": bool }` once they choose; on Restart the app then restarts. Where no dialog can be shown (no display or zenity on Linux), a notification says the update opens on the next start, and the answer is `false`. Error `denied` when no update is ready or the dialog is already open. |
| `shell.openExternal` | `url` | `{}`; only `https:`, `http:`, and `mailto:` URLs, otherwise error `denied` |
| `clipboard.readText` | none | `text` |
| `clipboard.writeText` | `text` | `{}` |
| `notification.show` | `title`, optional `body` | `{}`; shown under the particle's name. Error `unsupported` when the OS has no notification service. |
| `tray.set` | optional `icon` (PNG path relative to the particle directory, at most 1 MiB and 1024×1024), `tooltip`, `menu` (see below) | `{}`; creates the particle's tray icon, or replaces its icon, tooltip, and menu. Error `unsupported` where there is no tray (see below), `bad_params` for a bad icon or menu. |
| `tray.remove` | none | `{}`; removes the tray icon if there is one. |

Any other method gets `unknown_method`.

A tray `menu` uses the item format in `docs/protocol.md` ("Menus"); clicking a checkbox flips its `checked`. No two items of a tray menu may have the same `id` (`bad_params`): the launcher reports a click, and finds the checkbox to flip, by its `id`.

The tray belongs to the OS, not the engine, so the launcher owns it and it works with every core. On Linux it is a StatusNotifierItem on the session D-Bus, which KDE, most other desktops, and GNOME with the AppIndicator extension show; `tray.set` fails with `unsupported` when no StatusNotifierWatcher is running. On Windows it is a notification area icon: a left click sends `tray.clicked`, a right click opens the menu. While the icon exists, asking the launcher to close (`WM_CLOSE` to its hidden tray window, which `taskkill` without `/F` sends) quits the particle as `app.quit` does. On macOS it is a menu bar status item: with a menu, a click opens the menu (as for every status item) and no `tray.clicked` is sent; without one, a click sends `tray.clicked`, and without an icon the item shows the particle's name. The macOS launcher runs AppKit's event loop on its main thread for this, without a Dock icon. The icon disappears when the particle exits.

## Launcher to backend

| Message | Params | Notes |
| --- | --- | --- |
| Event `app.ready` | same fields as `app.info` | Sent once, after the core host's `core.hello`. The backend must not send host requests before it. |
| Request `ipc.invoke` | `windowId`, `channel`, `payload`, `origin` | From a page's `neutron.invoke`. The result's `value` resolves the page's promise. |
| Event `ipc.message` | `windowId`, `channel`, `payload`, `origin` | From a page's `neutron.send`. |
| Event `webview.loaded` | `windowId`, `url` | |
| Event `window.closed` | `windowId` | The launcher does not quit by itself; the backend decides. |
| Event `app.updateReady` | `version` | A newer version of this packaged app was installed while it runs (checked every minute); sent once per version, after `app.ready`. The backend decides when to restart. A particle without a backend gets the restart prompt instead. |
| Event `tray.clicked` | none | The tray icon was activated (usually a left click). |
| Event `menu.clicked` | `id`, `checked` for checkboxes, `windowId` of the focused window if any | Forwarded from the host: an application menu item was chosen. |
| Event `tray.menuClicked` | `id`, and `checked` (the new state) for checkboxes | A tray menu item was chosen. |

When the backend exits, the launcher quits the host. When the host exits, the launcher ends the backend's stdin and waits up to 5 seconds before killing it.

## `@neutron/api`

`sdk/js` is the JavaScript client the Node runtime core preloads. It is plain ES modules with no dependencies.

```js
import { app, windows, ipc, dialog, shell, clipboard, notification, tray, appMenu } from '@neutron/api'

const info = await app.ready()            // resolves with app.ready's params
const win = await windows.create({ url: 'particle://app/', title: 'Chat', width: 900, height: 640 })
win.id                                    // number
await win.setTitle('Chat (3)')
await win.navigate(url); await win.focus(); await win.close()
await win.executeScript('document.title')
await win.send('push', { n: 1 })          // to the page's neutron.on('push')
await win.popupMenu([{ id: 'copy', label: 'Copy' }], { x, y })   // { id } or null; core capability 'menu'
win.on('loaded', ({ url }) => {}); win.on('closed', () => {})
windows.all()                             // open windows

ipc.handle('add', async (payload, { windowId, origin }) => payload.a + payload.b)
ipc.on('note', (payload, { windowId, origin }) => {})

await dialog.openFile(win, { title, multiple, directory })   // string[]
await shell.openExternal('https://example.com')
await clipboard.readText(); await clipboard.writeText('hi')
await notification.show({ title: 'New message', body: 'From Ada' })
await tray.set({ icon: 'icon.png', tooltip: 'Chat', menu: [{ id: 'open', label: 'Open' }, { type: 'separator' }, { id: 'quit', label: 'Quit' }] })
tray.on('click', () => {}); tray.on('menu-click', ({ id, checked }) => {})   // on() returns an unsubscribe function
await appMenu.set([{ label: 'File', submenu: [{ id: 'new', label: 'New', accelerator: 'CmdOrCtrl+N' }, { role: 'quit' }] }])   // core capability 'app-menu'
appMenu.on('click', ({ id, checked, window }) => {})
await tray.remove()

app.on('window-all-closed', () => {})     // default without listeners: app.quit()
app.on('update-ready', ({ version }) => {}) // default without listeners: app.promptRestart()
await app.promptRestart()                  // true if the user chose Restart
await app.restart()
app.quit()
```

A handler that throws rejects the page's promise with the error's message. An `ipc.invoke` for a channel with no handler gets `no_handler`.
