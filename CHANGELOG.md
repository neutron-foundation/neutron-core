# Changelog

## 0.1.0

The first release of Neutron: desktop web apps (particles) that share installed web engines (cores) instead of each bundling its own.

### Files

- `neutron-0.1.0-<target>`: the `neutron` command for Linux x64 (glibc 2.35 or later, such as Ubuntu 22.04 and Debian 12), macOS arm64, and Windows x64. It runs particles, installs and updates cores, and packages particles.
- `neutron_0.1.0_amd64.deb`: the `neutron` package that particle `.deb` packages depend on.
- `chromium-156.0.8078.129-linux-x64.tar.xz`: the Chromium core (CEF 156) for Linux.
- `webkitgtk-system-*-linux-x64.tar.gz`, `wkwebview-system-*-macos-arm64.tar.gz`, `webview2-system-*-windows-x64.zip`: system webview cores for WebKitGTK 6 (built on Ubuntu 24.04), WKWebView (macOS 14 or later), and WebView2.
- `node-*-<platform>`: the Node.js 24 runtime core with `@neutron/api` and the Electron compatibility shim.
- `SHA256SUMS`: checksums of every file.

Install a core by extracting it and running `neutron cores install <extracted directory>`.

### Features

- Core protocol (`docs/protocol.md`) with `app`, `window`, `webview`, `ipc`, `dialog`, `menu` (popup and application menus), `tray`, `notification`, `clipboard`, and `shell`, implemented by the Chromium, WebKitGTK, WKWebView, and WebView2 hosts and checked by one conformance suite.
- Each particle runs its own engine instance with its own profile from shared core files.
- `@neutron/api` backend on the Node runtime core (`docs/backend-api.md`), and an Electron shim (`docs/electron.md`) for `app`, `BrowserWindow`, `ipcMain`/`ipcRenderer`, `contextBridge`, `Menu`, `Tray`, `dialog`, `shell`, `clipboard`, and `autoUpdater`.
- `neutron build` makes `.deb`, AppImage, signed `.app` in a `.dmg`, NSIS, and MSIX packages that install missing cores on first start.
- Signed release channels for cores and particle updates, staged rollout, rollback, insecure release refusal, unused core removal, and scheduled background updates (`docs/updates.md`).

### Known limitations

- There is no official Neutron release channel or signing key yet. Apps that install cores on first start need a channel of their own (`neutron build --update-url --update-key`).
- The Chromium core is released for Linux only. The Windows Chromium host builds but is not tested on CI, and the macOS host is not ported yet; use the system webview cores there.
- Binaries are not notarized (macOS) or Authenticode-signed (Windows).
- On Ubuntu 24.04 the Chromium sandbox needs Neutron's AppArmor profile or a SUID `chrome-sandbox` (`chown root:root` and `chmod 4755` in the installed core).
- The system webview cores record the webview version of the machine that built them.
- The WebKitGTK core needs GLib 2.76 or later, such as Ubuntu 24.04. On older systems, such as Debian 12 (GLib 2.74), it fails to start with `undefined symbol: g_string_free_and_steal`.
- Electron's `requestSingleInstanceLock` always succeeds, and `preload` scripts are refused.
