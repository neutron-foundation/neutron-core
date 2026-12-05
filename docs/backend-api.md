# Backend API, version 1

A particle may run backend code, the equivalent of Electron's main process. Its manifest names a runtime core and an entry script:

```json
"backend": { "runtime": "node@^24", "entry": "main.js" }
```

The launcher resolves the runtime like an engine (`node@^24` means engine `node`, range `^24`) from the same core store, starts `<runtime host> <entry>` in the particle directory, and talks to it over the backend's stdin and stdout with the framing from `docs/protocol.md`. The backend's stderr goes to the launcher's stderr. With a backend, the launcher creates no window on its own; the backend does.

## Backend to launcher

Requests the launcher forwards to the core host, renumbering IDs: `window.create`, `window.close`, `window.setTitle`, `window.focus`, `webview.navigate`, `webview.executeScript`, `ipc.send`, `dialog.openFile`. Results and errors come back unchanged.

Requests the launcher answers itself:

| Method | Params | Result |
| --- | --- | --- |
| `app.info` | none | `id`, `name`, `version`, `dataDir` (the particle's own data directory, outside the engine profile), `engine`, `engineVersion`, `capabilities` |
| `app.quit` | none | `{}`; closes the host, then ends the backend's stdin |
| `shell.openExternal` | `url` | `{}`; only `https:`, `http:`, and `mailto:` URLs, otherwise error `denied` |
| `clipboard.readText` | none | `text` |
| `clipboard.writeText` | `text` | `{}` |
| `notification.show` | `title`, optional `body` | `{}`; shown under the particle's name. Error `unsupported` when the OS has no notification service. |

Any other method gets `unknown_method`.

## Launcher to backend

| Message | Params | Notes |
| --- | --- | --- |
| Event `app.ready` | same fields as `app.info` | Sent once, after the core host's `core.hello`. The backend must not send host requests before it. |
| Request `ipc.invoke` | `windowId`, `channel`, `payload`, `origin` | From a page's `neutron.invoke`. The result's `value` resolves the page's promise. |
| Event `ipc.message` | `windowId`, `channel`, `payload`, `origin` | From a page's `neutron.send`. |
| Event `webview.loaded` | `windowId`, `url` | |
| Event `window.closed` | `windowId` | The launcher does not quit by itself; the backend decides. |

When the backend exits, the launcher quits the host. When the host exits, the launcher ends the backend's stdin and waits up to 5 seconds before killing it.

## `@neutron/api`

`sdk/js` is the JavaScript client the Node runtime core preloads. It is plain ES modules with no dependencies.

```js
import { app, windows, ipc, dialog, shell, clipboard, notification } from '@neutron/api'

const info = await app.ready()            // resolves with app.ready's params
const win = await windows.create({ url: 'particle://app/', title: 'Chat', width: 900, height: 640 })
win.id                                    // number
await win.setTitle('Chat (3)')
await win.navigate(url); await win.focus(); await win.close()
await win.executeScript('document.title')
await win.send('push', { n: 1 })          // to the page's neutron.on('push')
win.on('loaded', ({ url }) => {}); win.on('closed', () => {})
windows.all()                             // open windows

ipc.handle('add', async (payload, { windowId, origin }) => payload.a + payload.b)
ipc.on('note', (payload, { windowId, origin }) => {})

await dialog.openFile(win, { title, multiple, directory })   // string[]
await shell.openExternal('https://example.com')
await clipboard.readText(); await clipboard.writeText('hi')
await notification.show({ title: 'New message', body: 'From Ada' })

app.on('window-all-closed', () => {})     // default without listeners: app.quit()
app.quit()
```

A handler that throws rejects the page's promise with the error's message. An `ipc.invoke` for a channel with no handler gets `no_handler`.
