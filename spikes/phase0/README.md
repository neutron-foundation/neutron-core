# Phase 0 spikes

Throwaway code that tests the riskiest assumptions in the [implementation plan](https://ampcode.com/artifacts/neutron-implementation-plan-4c1d7416-e45a-47d9-bbb3-054eaa31a367) before Phase 1. All spikes use CEF 156.0.34 (Chromium 156.0.8078.129).

Results from CI run [47547501740](https://github.com/neutron-foundation/neutron-core/actions/runs/47547501740) (`ubuntu-24.04`, `macos-15` arm64, `windows-2025`) and an orb (Debian 12):

| Spike | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Two particles at once from one shared core, separate processes, storage, and cookies | Passed | Passed | Passed |
| One particle survives the other's engine dying | Passed | Passed | Passed |
| Each particle keeps its own OS identity | Passed: own `WM_CLASS` | Passed: own LaunchServices bundle ID | Sets AppUserModelID, not checked |
| Memory: shared core against one copy per app | Saves 195 MB for two particles (CI), 190 MB (orb) | Not measured | Not measured |
| Chromium sandbox under Ubuntu 24.04's user namespace restriction | Blocked without help; works with Neutron's AppArmor profile or a SUID `chrome-sandbox` | Off in the spike | Off in the spike |
| Particle signed by another developer loads the core | | Loads with `disable-library-validation`; the block without it needs real Team IDs to show | |

## Layout

- `core-host/`: the core host. `main.cc` is the Linux and Windows host, which lives in the core directory. On macOS, `main_mac.mm` is the particle's own executable, which loads the framework from the core, and `helper_mac.cc` is the core's helper app. `app.h` is shared.
- `check-shared-core.mjs`: starts Discord and Slack stand-ins from one core and checks processes, storage isolation, OS identity, crash containment, and (Linux) memory.
- `linux/`: core install script, a stand-in particle launcher, the sandbox check, and an AppArmor profile.
- `macos/`: builds the core and two particle apps, and checks library validation across signers.
- `.github/workflows/phase0-spikes.yml`: runs everything on `ubuntu-24.04`, `macos-15`, and `windows-2025`.

## Run on Linux

```sh
cef=/path/to/cef_binary_156.0.34+g69a489b+chromium-156.0.8078.129_linux64_minimal
cmake -G Ninja -S spikes/phase0/core-host -B build -DCEF_ROOT="$cef" && ninja -C build
core=$(spikes/phase0/linux/install-core.sh "$cef" build/neutron-core-host /opt/neutron/cores)
xvfb-run -a node spikes/phase0/check-shared-core.mjs "$core"    # add --no-sandbox where user namespaces are blocked
xvfb-run -a spikes/phase0/linux/check-sandbox.sh "$core" apparmor
```

## Linux shared-core results (orb, 2026-12-05)

```text
PASS  every engine process runs the core host from the shared core  (8 + 8 processes)
PASS  particles share no process
PASS  a particle cannot read another particle’s storage or cookies  (slack sees [null,""])
PASS  each particle keeps its own storage  (discord sees ["discord","who=discord"])
PASS  each particle has its own window class  (WM_CLASS(STRING) = "com.example.discord", "com.example.discord" | WM_CLASS(STRING) = "com.example.slack", "com.example.slack")
PASS  the other particle keeps running when one particle’s engine dies
      PSS samples MB: shared 463, 466, 469; copies 658, 655, 656
PASS  two particles use less memory on one shared core than on two copies  (shared 466 MB vs copies 656 MB, saves 190 MB (PSS))
```

The memory figure is two particles showing one small page, under Xvfb with software rendering. The saving is the core's shared code pages, so it should grow by about the same amount for each further particle; real apps add their own heap on top in both layouts. The installed core is 368 MB on disk after stripping.

CI on `ubuntu-24.04` gave shared 498 MB against copies 693 MB (samples 509, 498, 498 and 679, 695, 693).

Findings:

- Chromium's `--class` switch sets `WM_CLASS` only on a hidden leader window. The visible window needs CEF's `CefWindowDelegate::GetLinuxWindowProperties`, which also sets the Wayland app ID.
- The orb cannot run the Chromium sandbox at all: it blocks namespace creation even for root, so both the user-namespace and SUID sandboxes fail there for that reason. The sandbox check runs in CI instead.

## Sandbox results (ubuntu-24.04)

With `kernel.apparmor_restrict_unprivileged_userns=1`, a particle without help aborts before rendering. With `linux/neutron-core.apparmor` loaded, the page renders and the renderer runs in its own user and PID namespaces. With a root-owned SUID `chrome-sandbox` the page also renders. The check cannot read that renderer's namespaces because the SUID sandbox makes it non-inspectable, so this pass rests on Chromium aborting when it has no working sandbox, as the first case shows.

## macOS library validation results (macos-15)

Every variant loaded the core and rendered, including a hardened particle without `disable-library-validation` signed by a different self-signed identity than the core. Library validation compares Team IDs, and ad hoc and self-signed identities have none, so CI cannot show the block. Apple documents that a hardened-runtime process loads only code from its own team or Apple unless it has this entitlement, and that notarization accepts it; confirming that needs Developer ID certificates from two teams.

## Not covered by these spikes

- Notarization and the macOS camera prompt need a Developer ID certificate and a Mac with a logged-in user. CI uses ad hoc and self-signed identities, which have no Team ID, as stand-ins for two teams.
- The Windows and macOS sandboxes need CEF's bootstrap executable and `cef_sandbox`, and stay off here.
- Windows taskbar grouping: the host sets an AppUserModelID per particle, but no check reads it back.
