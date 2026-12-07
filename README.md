# neutron-core

Neutron is an Electron alternative. Web engines are installed once as shared **cores** (Chromium built from CEF, or the OS webview: WebView2, WKWebView, WebKitGTK), and apps, called **particles**, each start their own instance of a core with their own profile. Particles share engine files on disk and in memory, never a running engine process.

## Install

Download the `neutron` command for your OS and the cores you need from the [latest release](https://github.com/neutron-foundation/neutron-core/releases/latest), check them against `SHA256SUMS`, then install each core from its extracted directory:

```sh
tar xJf chromium-156.0.8078.129-linux-x64.tar.xz
neutron cores install chromium-156.0.8078.129
neutron cores list
```

## Run and package a particle

A particle is a folder with a `particle.json` and its web content; see `examples/`.

```sh
neutron run examples/hello
neutron build examples/hello --format appimage --out dist
```

`neutron build` makes `.deb`, AppImage, `.dmg`, NSIS, and MSIX packages. Run `neutron` with no arguments for every command.

## Documentation

- `docs/protocol.md`: the core protocol every core host implements.
- `docs/backend-api.md`: `@neutron/api`, the backend API on the Node runtime core.
- `docs/electron.md`: the Electron compatibility shim.
- `docs/updates.md`: release channels, core and particle updates.
- `CHANGELOG.md`: what each release contains and its known limitations.

## Releasing

Set the version in `Cargo.toml` and `sdk/js/package.json`, add its section to `CHANGELOG.md`, and push a `v<version>` tag. The `Release` workflow builds every file and publishes the GitHub release.

## License

MIT
