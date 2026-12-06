# Core protocol, version 1

The contract between a **core host** (the process that wraps a web engine) and its **controller** (the Neutron launcher, which may relay to a particle backend). Every core host, whatever engine it wraps, implements this protocol, so particles do not depend on the engine they get.

## Transport

The controller starts the core host with its stdin and stdout connected to pipes; those pipes carry the protocol. stderr stays free for logs.

A core host must move the protocol pipes off file descriptors 0 and 1 (on Windows, off the standard handles) before starting the engine, and point 0 at the null device and 1 at stderr. Engines start child processes that inherit the standard streams, and their output must never reach the protocol channel.

## Framing

Each message is a 4-byte little-endian unsigned length `N` followed by `N` bytes of UTF-8 JSON encoding one object. `N` must be at most 16 MiB; a receiver closes the channel on a larger frame or invalid JSON.

## Messages

| Kind | Shape |
| --- | --- |
| Request | `{"id": 7, "method": "window.create", "params": {...}}` |
| Success response | `{"id": 7, "result": {...}}` |
| Error response | `{"id": 7, "error": {"code": "no_window", "message": "..."}}` |
| Event | `{"event": "window.closed", "params": {...}}` |

Each side numbers its own requests with positive integers; `id` values from the two directions are independent. Every request gets exactly one response. `params` and `result` are always objects (possibly empty). Unknown fields are ignored. Error codes: `unknown_method`, `bad_params`, `no_window`, `no_handler`, `denied`, `unsupported`, `internal`.

## Startup

The controller passes per-particle settings on the command line, because some must be known before the engine starts:

| Switch | Meaning |
| --- | --- |
| `--neutron-particle=<id>` | Particle ID, such as `com.example.chat`. Used for the window class (Linux), AppUserModelID (Windows), and profile. |
| `--neutron-profile=<dir>` | The particle's own user-data directory. Required. |
| `--neutron-name=<name>` | The particle's display name, such as `Chat`. Optional. Used in application menu role labels. |
| `--neutron-content=<dir>` | Directory served as `particle://app/`. Optional. |
| `--neutron-allow-origin=<origin>` | Extra origin that gets the page bridge, such as `https://app.example.com`. Repeatable. `particle://app` always gets it. |
| `--neutron-debug-port=<port>` | Remote debugging port on 127.0.0.1, for tests and dev mode. Optional. A host that serves the Chrome DevTools protocol there adds the capability `devtools`; WebKitGTK serves WebKit's Web Inspector instead and adds `inspector`. |

When the host is ready to accept requests it sends the event `core.hello`:

```json
{"event": "core.hello", "params": {"protocol": 1, "engine": "chromium", "engineVersion": "156.0.8078.129", "capabilities": ["window", "webview", "ipc", "dialog", "devtools"]}}
```

The controller must not send requests before `core.hello`. It refuses to run a particle whose required capabilities are missing.

## Controller to host

| Method | Params | Result |
| --- | --- | --- |
| `window.create` | `url`, optional `title`, `width` (800), `height` (600), `show` (true) | `windowId` (integer, unique for the host's lifetime) |
| `window.close` | `windowId` | `{}` |
| `window.setTitle` | `windowId`, `title` | `{}` |
| `window.focus` | `windowId` | `{}` |
| `webview.navigate` | `windowId`, `url` | `{}` |
| `webview.executeScript` | `windowId`, `script` | `{}`; runs in the main frame, result discarded |
| `ipc.send` | `windowId`, `channel`, `payload` (any JSON) | `{}`; delivered to the page's `neutron.on(channel)` listeners if the page's origin is allowed, otherwise dropped |
| `dialog.openFile` | `windowId`, optional `title`, `multiple` (false), `directory` (false) | `paths`: array of strings, empty when cancelled. Capability `dialog`. |
| `menu.popup` | `windowId`, `menu`, optional `x`, `y` (0): the top left corner of the menu in the window's content, in CSS pixels | Answered when the menu closes: `id` of the chosen item, plus `checked` (its new state) for a checkbox, or `{}` when it was dismissed. A newer `menu.popup` dismisses one still open, and so does closing the window. `bad_params` for a malformed menu. Capability `menu`. |
| `menu.setApplicationMenu` | `menu`: the application menu, an array of submenu items (see "Application menu") | `{}`; replaces the application menu. `bad_params` for a malformed menu, which leaves the current menu as it was. Capability `app-menu`. |
| `app.quit` | none | `{}`; the host closes every window and exits |

The host also exits when its stdin reaches end of file, so a crashed controller never leaves an engine running.

## Host to controller

| Message | Params | Notes |
| --- | --- | --- |
| Request `ipc.invoke` | `windowId`, `channel`, `payload`, `origin` | From the page's `neutron.invoke`. The result's `value` resolves the page's promise; an error response rejects it with the error message. |
| Event `ipc.message` | `windowId`, `channel`, `payload`, `origin` | From the page's `neutron.send`. |
| Event `webview.loaded` | `windowId`, `url` | Main frame finished loading. |
| Event `window.closed` | `windowId` | The window is gone. The controller decides whether to quit. |
| Event `menu.clicked` | `id`, `checked` (the new state) for checkboxes, `windowId` of the focused window when one of this host's windows is focused | An application menu item was chosen, by mouse or by its accelerator. |

## Page bridge

Pages whose origin is `particle://app` or an allowed origin get `window.neutron`. Other pages get nothing, and the host rejects their bridge calls even if they forge them.

```ts
interface Neutron {
  invoke(channel: string, payload?: unknown): Promise<unknown>
  send(channel: string, payload?: unknown): void
  on(channel: string, listener: (payload: unknown) => void): () => void // returns unsubscribe
  readonly particle: { id: string }
}
```

Payloads must be JSON-serializable.

## Menus

`menu` is an array of items, nested at most 4 deep and at most 256 items in all (the application menu counts its top level as the first level). Labels are shown as given.

| Item | Fields |
| --- | --- |
| Normal | `id` (non-empty string), `label`, optional `enabled` (true), `visible` (true) |
| Checkbox | `type: "checkbox"`, `id`, `label`, optional `enabled`, `visible`, `checked` (false) |
| Separator | `type: "separator"` |
| Submenu | `label`, `submenu` (array of items), optional `enabled` |
| Role | `role` (see below), optional `label`, `accelerator`, `enabled`, `visible`. Application menu only. |

In the application menu, an item with `visible: false` is not shown, but its accelerator still chooses it; separators left first, last, or next to each other by hidden items are not shown either. Submenus and other menus ignore `visible`.

Normal and checkbox items may have an `accelerator`, a key combination such as `CmdOrCtrl+Shift+N`: modifiers joined with `+`, then one key. Modifiers: `Cmd` (`Command`), `Ctrl` (`Control`), `CmdOrCtrl` (`CommandOrControl`; Cmd on macOS, Ctrl elsewhere), `Alt` (`Option`), `Shift`, `Super` (`Meta`; Cmd on macOS). Keys: a single printable character, `F1` to `F24`, `Enter` (`Return`), `Tab`, `Space`, `Backspace`, `Delete`, `Escape` (`Esc`), `Up`, `Down`, `Left`, `Right`, `Home`, `End`, `PageUp`, `PageDown`, `Plus` (also written as a trailing `++`, as in `Ctrl++`, or a bare `+`; it is the +/= key with or without Shift, and the keypad +). Names are case-insensitive. An empty accelerator is the same as none; a role item then keeps its default key. In the application menu a malformed accelerator is `bad_params`, and pressing the combination chooses the item; popup and tray menus ignore accelerators.

### Application menu

The particle's menu bar. Every top-level item is a submenu.

- macOS: the menu belongs to the app and shows in the menu bar whenever one of its windows is focused. The first submenu is the application menu, titled by the menu bar with the app's name (the launcher runs the host from the particle's own app bundle; when its core.json sets `bundleHost`, documented in `crates/neutron-manager/src/lib.rs`). Until a controller sets a menu, the host shows a default one with Quit and the standard Edit commands, so copy and paste keys work; an empty array leaves only an application menu with Quit.
- Windows and Linux: every window shows the menu as a bar above its page, and a click reports that window. Windows have no bar until a controller sets a menu; an empty array removes it. `Cmd` and `Super` accelerators are valid but bind no key. On Windows with the WebView2 core, an accelerator whose key types a character (a letter, digit, punctuation, `Space`, `Plus`) fires only with `Ctrl` or `Alt` while the page has keyboard focus: WebView2 hands the host no other typing keys.

A role item is carried out by the host and never reported. Each has a default label and accelerator, which `label` and `accelerator` replace. On Windows and Linux, `about`, `hide`, `hideOthers`, and `unhide` are left out, along with separators that leave behind at the ends of a submenu or next to each other; the editing roles show their usual keys (Ctrl+C and so on), which the page handles itself; `quit` is Exit on Windows, with no key, and Quit (Ctrl+Q) on Linux.

| Role | Does | macOS default (Windows and Linux use Ctrl, and F11 for full screen) |
| --- | --- | --- |
| `about` | Shows the standard About panel | About, no key |
| `hide`, `hideOthers`, `unhide` | Hide the app, hide other apps, show all apps (macOS only; left out elsewhere) | Hide ⌘H, Hide Others ⌥⌘H, Show All |
| `quit` | Quits, as `app.quit` | Quit ⌘Q |
| `undo`, `redo`, `cut`, `copy`, `paste`, `pasteAndMatchStyle`, `delete`, `selectAll` | Editing in the focused page | ⌘Z, ⇧⌘Z, ⌘X, ⌘C, ⌘V, ⌥⇧⌘V, none, ⌘A |
| `minimize`, `zoom`, `close`, `front` | The focused window; `front` brings all windows forward | ⌘M, none, ⌘W, none |
| `togglefullscreen` | The focused window's full screen | ⌃⌘F |

On macOS, without `label`, `about`, `hide`, and `quit` show the display name from `--neutron-name` ("Quit Chat"), or the bare words without it. A checkbox's state flips before `menu.clicked` reports it. To change labels, states, or enabled items, set the whole menu again.

## `particle://app`

`particle://app/<path>` serves `<content>/<path>`; `/` serves `index.html`. The scheme is standard, secure, and allows `fetch`. Paths are resolved after following symlinks, and anything that ends up outside the content directory returns 404, as does any missing file.

## Test hooks (test-only)

`--neutron-test-hooks` exists only for tests such as `tests/conformance/run.mjs`; launchers never pass it. With it, the host adds the capability `test-hooks` and accepts one more request, `test.evaluate` (`windowId`, `script`): it evaluates `script` in the window's main frame, in the page's own script world, awaits the result if it is a promise, and returns it as `value` (JSON; `undefined` becomes `null`). A thrown exception or rejection gives an `internal` error. Hosts with `menu` also accept `test.choosePopup` (`path`: indexes into the open popup's items, separators counted, such as `[3, 0]` for the first item of the fourth item's submenu), which chooses that item as a click would and closes the popup; a disabled item closes it as dismissed. Hosts with `app-menu` also accept `test.appMenu`, which returns the application menu as built (`menu`: items with `label`, `enabled`, `checked`, `key` (lowercase, or a name such as `f5`), `modifiers` (a sorted array of `alt`, `cmd`, `ctrl`, `shift`), and `submenu`; separators as `{"separator": true}`), and `test.clickAppMenu` (`path`: the item's index at each level), which chooses an item as a click would. The WebKitGTK host also accepts `test.pages`, which returns every top-level window the engine has open, including ones no `window.create` made (`pages`: `id`, and `windowId`, `url`, `title` when known). Without the switch, these get `unknown_method`. It lets tests drive pages on hosts that have no `devtools` capability.

## Backend channel

A particle backend (Phase 2) talks to the launcher with the same framing over the backend's stdin and stdout, acting as a controller. The launcher forwards backend requests for `window.*`, `webview.*`, `ipc.send`, `dialog.*`, and `menu.*` to the host, renumbering IDs, and forwards host requests and events to the backend. It answers `app.*`, `shell.*`, and `clipboard.*` itself; see `docs/backend-api.md`.
