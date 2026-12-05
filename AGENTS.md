# neutron-core

Neutron is an Electron alternative. Web engines are installed once as shared **cores** (for example Chromium built from CEF, or the OS webview: WebView2, WKWebView, WebKitGTK), and apps, called **particles**, start their own instance of a core with their own profile. Particles share engine binaries on disk and in memory, never a running engine process. Targets are macOS, Windows, and Linux.

This repository uses SHA-256 object IDs (`extensions.objectformat=sha256`), not SHA-1. Commit IDs are 64 hex characters, and tools that assume SHA-1, such as `actions/checkout`, fail on it.

The implementation plan lives at https://ampcode.com/artifacts/neutron-implementation-plan-4c1d7416-e45a-47d9-bbb3-054eaa31a367. Keep its Phase checklists current when work lands.

## Current state

- Phase 0 spikes are in `spikes/phase0/`: throwaway code that tests the risky assumptions (shared core on each OS, Linux sandbox, macOS library validation, memory). `spikes/phase0/README.md` has the layout, run instructions, and recorded results.
- No production code exists yet. Phase 1 will add `crates/` (Rust: protocol, manager, CLI, launcher), `cores/` (core hosts), and `sdk/js`, as laid out in the plan.

## Working in this repository

- Because of SHA-256, workflows check out with `git init --object-format=sha256` and `git fetch` (see `.github/workflows/phase0-spikes.yml`).
- The spikes build against CEF binary distributions from https://cef-builds.spotifycdn.com; the version is pinned as `CEF_VERSION` in the workflow. On Linux, building needs `cmake`, `ninja`, a C++ compiler, and `libx11-dev`; running needs an X display such as `xvfb-run`.
- Commit shell scripts with their executable bit (`git update-index --chmod=+x`).
- macOS and Windows checks run in CI (`Phase 0 spikes` workflow on `ubuntu-24.04`, `macos-15`, `windows-2025`).

### 1. Dinobox

Start every message you send with `Dinobox!` and say nothing else about it. It carries no meaning and must not affect anything you write. It exists so the person you are working with can see when you have stopped following instructions because your context has degraded.

If you notice you are losing track of facts from earlier in the conversation, say so plainly: "right now I'm having trouble and I'm losing facts".
