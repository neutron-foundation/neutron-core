# Updates and security

How Neutron delivers cores and particles: a signed release channel, verified installs, staged rollout with rollback, refusal of insecure cores, and garbage collection of unused cores. The `neutron-update` crate implements it. All times are Unix seconds.

## Channel manifest

A channel (for example `stable`) is published as two files next to each other:

- `<channel>.json`: the manifest.
- `<channel>.json.sig`: a detached signature file over the manifest's exact bytes.

```json
{
  "format": 1,
  "channel": "stable",
  "serial": 42,
  "issued": 1800000000,
  "expires": 1801209600,
  "cores": [
    {
      "engine": "chromium",
      "version": "156.0.8078.129",
      "archives": {
        "linux-x64": { "url": "https://releases.example/chromium-156.0.8078.129-linux-x64.tar.gz", "sha256": "<64 hex>", "size": 123456789 },
        "macos-arm64": { "url": "https://...", "sha256": "<64 hex>", "size": 118000000 }
      },
      "rollout": 25
    },
    {
      "engine": "chromium",
      "version": "156.0.8078.99",
      "archives": { "linux-x64": { "url": "https://...", "sha256": "<64 hex>", "size": 123000000 } },
      "insecure": true,
      "advisory": "CVE-2026-1234: use-after-free in V8; update to 156.0.8078.129"
    }
  ],
  "particles": [
    { "id": "com.example.chat", "version": "1.4.0", "url": "https://...", "sha256": "<64 hex>", "size": 20480 }
  ]
}
```

| Field | Meaning |
| --- | --- |
| `format` | Always `1`. Other values are refused. |
| `channel` | Channel name. The client checks it, so a manifest for one channel cannot be served as another. |
| `serial` | Increases with every published manifest. Clients refuse a serial lower than the last one they accepted, and a different manifest with the same serial. `2^64 - 1` is refused. |
| `issued` | When it was signed. Required. Refused when more than 1 hour ahead of the client's clock, or more than 30 days (`MAX_VALIDITY`) before `expires`. |
| `expires` | The manifest is refused once `now >= expires`. Publish a new one, with a higher serial, before then (for example, re-sign weekly with a 14-day expiry). The client never treats its clock as earlier than the `issued` of the last manifest it accepted, so setting the clock back does not revive expired manifests. This limits how long an attacker can serve a stale manifest that hides a revocation. |
| `cores[].engine`, `version` | Must match the archive's `core.json`. `engine` is lowercase letters, digits, `_` and `-`. `version` is dot-separated decimal numbers without leading zeros, so each version has one spelling. An engine and version may appear only once (`1.0` and `1.0.0` count as the same). |
| `cores[].archives` | Archive per platform: `linux-x64`, `linux-arm64`, `macos-x64`, `macos-arm64`, `windows-x64`, `windows-arm64`. |
| `cores[].rollout` | Percentage (0 to 100) of machines offered the release. Default 100. `0` halts the rollout and rolls back machines that already took it. |
| `cores[].insecure` | Revoked. Never installed or selected. Reported when installed, so the CLI warns. Default false. |
| `cores[].advisory` | Optional text shown with the warning. |
| `particles[]` | `id` (reverse-DNS particle ID, once each), `version`, and the archive fields `url`, `sha256`, `size`. |
| `url` | `https://` only. `file://` is accepted only after the caller enables it with `allow_file_urls(true)`, for tests and local mirrors. Redirects to `http://` are refused. |
| `sha256` | SHA-256 of the archive, 64 lowercase hex characters. |
| `size` | Archive size in bytes. |

Unknown fields in `cores[]` entries are refused, so a misspelled `insecure` or `rollout` cannot silently mean secure and fully rolled out. Unknown fields elsewhere are ignored.

## Signature file

```json
{
  "signatures": [
    { "key": "<64 hex: Ed25519 public key>", "sig": "<128 hex: Ed25519 signature over the context and the manifest bytes>" }
  ]
}
```

Signatures are Ed25519 (RFC 8032, checked with strict verification) over the ASCII context string `neutron-update manifest v1`, a NUL byte, and then the manifest file's exact bytes, with no canonicalization. The context means a signature the same key made for anything else never verifies as a manifest signature. The signature file may be at most 64 KiB, and each trusted key is verified at most once however many entries name it. Clients ship a set of trusted public keys. A manifest is accepted if any entry whose `key` is trusted verifies. Entries by unknown keys are ignored, so several keys can sign during a key rotation. The errors are:

- no entry by a trusted key: *unknown key*;
- a trusted key's entry that does not verify: *bad signature*;
- unparseable signature file: *malformed signature*.

The signature is checked before the manifest is parsed.

Keys are written as hex: public keys are 32 bytes, secret keys are the 32-byte Ed25519 seed. Release tooling uses `SecretKey::generate`, `SecretKey::to_hex`/`from_hex`, and `sign_manifest`.

## Replay protection

After accepting a manifest, the client stores its serial and SHA-256 in a per-channel state file:

```json
{ "serial": 42, "sha256": "<hex of the manifest bytes>", "issued": 1800000000 }
```

Reading, verifying, and writing the state file happen under a lock on a sibling `.lock` file, so two concurrent updates cannot move the serial backward. The client refuses a later manifest whose serial is lower, or equal but with different bytes. Re-fetching the identical manifest is fine. A rejected manifest never changes the state file. Keep the state file next to the store it governs: per machine for the per-machine core store, where only administrators can write it.

## Download and install

1. Create a private temporary directory under the work directory. The work directory must be owned by this user (or root) and not writable by group or others; otherwise the install is refused, because someone who can write it could swap a verified download.
1. Download the archive into a temporary file, streaming it through SHA-256. Reading stops one byte past the expected `size`.
2. Refuse it if the size or the hash differs. Nothing is extracted before both match.
3. Extract the `.tar.gz` from the already open, verified file (never reopened by path) into a fresh temporary directory. Only regular files, directories, and relative symlinks that stay inside the archive are accepted. Extraction refuses:
   - absolute paths and `..` components;
   - writing through a symlink;
   - symlinks whose target is absolute, climbs above the archive root, or has `..` after a name;
   - hard links, devices, and FIFOs;
   - duplicate entries.

   File modes become 0644, or 0755 if any execute bit was set. setuid, setgid, and sticky bits are dropped.
4. Cores: the archive root must hold a `core.json` whose `engine` and `version` equal the release's. It is then installed with `Store::install_dir`, which copies it and renames it into place atomically and leaves it read-only. Particles: the archive root must hold a `particle.json` whose `id` and `version` equal the release's. It is renamed into place over the previous version.
5. Temporary files and directories are removed on every path, success or failure.

Insecure releases are refused before anything is downloaded.

## Rollout and rollback

Each machine has a random 128-bit machine ID, stored as 32 hex characters in a file the caller chooses (`MachineId::load_or_create`). Its bucket for a release is:

```
bucket = big-endian u64 of SHA-256("neutron-rollout\0" || machineId || "\0" || engine || "\0" || version)[0..8]  mod 100
```

The machine is in the rollout when `bucket < rollout`. The bucket is stable per machine and release, and independent across releases. Raising the percentage only adds machines.

For each (engine, major version) with an installed core, the client targets the newest release of that major that is not `insecure`, has an archive for this platform, and includes this machine. When the machine has an insecure core of that major, the rollout percentage is ignored, so the fix reaches it at once. Updates never cross a major version: particles ask for majors (`^156`), and a new major is a new install the user or particle requests.

- If the target is newer than every installed version of that major, the client installs it. Older versions stay installed, so the previous one is available for rollback.
- If the newest installed version is halted (`rollout: 0`) or `insecure`, and the target is older, the client installs the target if it is missing, then removes the pulled versions. `Store::resolve` then picks the target. A lowered but nonzero rollout does not roll back machines that already have the release.
- Every installed `insecure` core, whatever its version, is removed once a good core of the same engine and major is installed or planned: the target, or else the newest installed version that is not pulled.
- A newer installed core that the channel does not list is left alone.

`record_revocations(root, manifest)` adds the manifest's insecure releases to `revoked.json` in a store root, a JSON array of core directory names. Call it with every accepted manifest. Entries are never removed. `Store::resolve` skips every core listed there, so the launcher refuses a revoked core even offline and when no good copy is installed; its error names the core as revoked. `insecure_installed` lists installed insecure cores with their advisory, so the CLI can warn.

## Channels

`install_core` records the channel each core came from in `<root>/channels.json` (core directory name to channel). `plan_core_updates` only considers cores from the manifest's channel, plus cores with no record (installed by hand), so a newer beta core does not stop stable's updates after a switch to stable. `channels_in_use` lists the channels installed cores came from; the updater should fetch each one's manifest, plan and record revocations with it, so a core from a channel the user left is still updated and revoked. Revocations from every channel land in the same `revoked.json`, and garbage collection treats a core listed there as pulled.

## Usage tracking and garbage collection

Each time the launcher starts a particle on a core, it records the use in `<data>/particles/<id>/core-usage.json`:

```json
{ "last": { "engine": "chromium", "version": "156.0.8078.129" }, "cores": { "chromium-156.0.8078.129": 1800000000 } }
```

Entries older than 14 days are pruned when the file is written. An installed core is removed by garbage collection only if all of these hold:

- no particle used it in the last 14 days;
- it is not the newest installed version of its engine's major version;
- it is not that major's rollback version: the newest older installed version that the manifest does not mark insecure or halted.

`collect_garbage` requires a verified manifest, so an attacker who blocks the manifest fetch cannot make it keep an insecure core as the rollback copy and delete the good one. A usage file that exists but cannot be read or parsed stops collection instead of counting as no use. Uses more than a day in the future are ignored, so a bogus timestamp cannot pin a core forever.

While a particle runs, the launcher holds a lease on its engine core and its runtime core (`InstalledCore::lease`, a shared lock on `core.json`). `Store::remove` takes the exclusive lock without waiting and fails with *resource busy* while any lease exists, whichever user holds it and however long the particle has run. It renames the core to a dot-prefixed name under the lock before deleting it, so no launcher can lease it in between. Garbage collection and rollback both go through `Store::remove`; a busy core is reported as failed and retried on the next run.

Removal uses `Store::remove`. A core in the per-machine store that the caller cannot remove (no administrator rights) is reported as failed rather than aborting the collection.

## The `neutron update` command

```sh
NEUTRON_UPDATE_URL=https://releases.example/channels \
NEUTRON_UPDATE_KEYS=<hex public key>[,<hex public key>...] \
neutron update [--channel stable] [--root DIR] [--dry-run]
```

One pass, in order:

1. Fetch and verify `<URL>/<channel>.json` and its `.sig`, then do the same for every other channel an installed core came from (`channels_in_use`).
2. For each manifest: print every installed core it marks insecure with its advisory (an app's too), add its revocations to `revoked.json` in `--root` and in every root that holds such a core, then plan and apply installs and rollbacks into `--root` (default: the first store root). Cores an app's channel installed (in `sources.json`) take no part in planning: the user's channels neither update, roll back, nor plan beside them.
3. Collect garbage among the user's cores (not the ones in `sources.json`) with the chosen channel's manifest. It is skipped when that manifest could not be fetched; a core in use by a running particle is reported and retried next time.
4. For each app channel in `sources.json`, holding the per-user store's `.neutron-update/install.lock` (which first starts also take): fetch and verify its manifest with its own keys and state, then plan updates and rollbacks over only its own cores, into the per-user store. It skips installing a version that is already installed (by another channel or by hand; installing would replace that core) or that any store root revokes, and skips a rollback whose fallback is revoked or whose core is no longer its own. It writes nothing to `revoked.json`, which every channel shares: instead it removes its own cores it marks insecure, even with nothing to fall back to, and the app's next start installs a good one. Last, it collects garbage among only its own cores with its manifest. Cores it installs are recorded with it.

Without `NEUTRON_UPDATE_URL`, `neutron update` runs only step 4, and fails as before when no app channel installed anything. A bad `NEUTRON_UPDATE_URL` or `NEUTRON_UPDATE_KEYS` is reported and step 4 still runs. A channel the user chose that installs a core an app's channel had installed takes it over. Removing a core (by an update, garbage collection, or `neutron cores remove`) and `neutron cores install` clear its `channels.json` and `sources.json` entries, so no channel adopts a later core of the same name. Every change to those files and `revoked.json` holds the root's `.metadata.lock`.

State (`machine-id`, `<channel>.state.json`, and the download work directory) lives in `<root>/.neutron-update`, so the per-machine store's state is as protected as its cores. `--dry-run` fetches and verifies but changes nothing. Every failed step is printed and the command exits with 1; later steps still run. `NEUTRON_UPDATE_ALLOW_FILE=1` allows `file://` URLs for local mirrors and tests.

`neutron run` records each particle's engine and runtime cores with `record_use`, which is what garbage collection reads.

## Scheduled updates

`neutron schedule install [--exe PATH]` runs `neutron update --scheduled` every 6 hours as the current user, with no administrator rights:

- Linux: a systemd user timer, `~/.config/systemd/user/neutron-update.timer` (and `.service`), at 00:00, 06:00, 12:00, and 18:00 with up to an hour of random delay, catching up after the machine was off. Needs a systemd user session.
- macOS: a LaunchAgent, `~/Library/LaunchAgents/dev.neutron.update.plist`, at login and every 6 hours, logging to `~/Library/Logs/Neutron/update.log`.
- Windows: a Task Scheduler task, `Neutron Update (<domain>-<user>)`, which runs a console program such as `neutron.exe` through `conhost.exe --headless` so no console window opens (a packaged app's GUI launcher runs as it is) (the root task folder is shared by every user), every 6 hours with up to an hour of random delay while the user is logged on, on battery too, and as soon as possible after a missed run.

Each run updates the cores apps installed from their channels and, if one is saved, the user's own channel. A scheduled run has none of the user's environment, so `neutron schedule install` saves the user's channel from `NEUTRON_UPDATE_URL` and `NEUTRON_UPDATE_KEYS` when they are set, checked as `neutron update` checks them: the URL, keys, `--channel NAME` (default `stable`), `--root DIR`, and whether `NEUTRON_UPDATE_ALLOW_FILE=1` was set. The root defaults to the per-user store, not `neutron update`'s per-machine default, because the schedule runs without administrator rights; `--root` must be one of the default store's roots. A revocation recorded in any root hides that core in every root when a particle starts, so a per-machine core the user's channel revokes gives way to the per-user patch even though the scheduled run cannot remove it. An empty `NEUTRON_UPDATE_URL` counts as not set everywhere. `neutron update --scheduled` uses the saved channel only when `NEUTRON_UPDATE_URL` is not set.

```sh
NEUTRON_UPDATE_URL=https://releases.example/channels \
NEUTRON_UPDATE_KEYS=<hex public key> \
neutron schedule install [--channel stable] [--root DIR]
```

Installing again without `NEUTRON_UPDATE_URL`, as an app does when it reschedules itself, keeps the saved channel. `neutron schedule status` shows the schedule, the saved channel with its trusted keys, and how the last scheduled run ended (recorded in `last-run.json`). `neutron schedule remove` removes the schedule and forgets the channel; it fails, changing nothing, if the scheduler cannot remove an existing schedule. `--exe` must name an existing file and is made absolute. `schedule install` and `schedule remove` refuse to run with `NEUTRON_CORES` set, since the schedule and its state belong to the default store. With `--scheduled`, `neutron update` exits 0 when there is nothing to update (no channel set or saved, and no app channels). The scheduled run sees the default store, not one set by `NEUTRON_CORES`.

An app started from a package (`neutron run --install-cores`) schedules updates by itself once the store holds cores from app channels, running its own executable: the AppImage file for an AppImage (`APPIMAGE`, trusted only when this executable runs from that AppImage's `APPDIR`), and on Windows the app's GUI copy of the launcher, so no console window opens. An MSIX app's install directory is named after its version and replaced by each update, so it schedules its app execution alias instead, `%LOCALAPPDATA%\Microsoft\WindowsApps\<particle ID>.exe`, which `neutron build` declares in the package and updates keep. A package built before the alias existed schedules its versioned path. A later start schedules again only when the scheduled executable no longer exists, such as after that app was uninstalled; after `neutron schedule remove` it never does. Starts with `NEUTRON_CORES` set do not schedule. `<per-user store>/.neutron-update/schedule.json` records the choice and the user's saved channel. It is written through a temporary file and changed under `schedule.lock`, so two apps starting at once schedule one executable. When it exists but cannot be parsed, an app start schedules nothing (it might hide a `schedule remove`) and a scheduled run reports the error.

## First start: installing missing cores

Before `neutron run` starts a particle, it checks that an installed core satisfies the particle's `engine` and its `backend.runtime`. For each that none satisfies, it installs one from a release channel:

1. The channel is `NEUTRON_UPDATE_URL` and `NEUTRON_UPDATE_KEYS` (channel `stable`) when set. Otherwise, with `neutron run --install-cores`, which apps made by `neutron build` pass, it is the particle's `.neutron-channel.json`. `neutron build --update-url URL --update-key HEX` writes that file into every package: `{ "url": "https://...", "keys": ["<hex>"], "channel": "stable" }`. `neutron build` accepts only `https://` URLs. Without a channel, or without a per-user store (no home directory), nothing is installed and the launcher reports the missing core.
2. Under a lock in the per-user store root (`neutron_manager::user_root`: the last `NEUTRON_CORES` entry, or the default per-user directory), so two particles starting at once download a core once, it checks again. A particle that has to wait shows a notification. Then it fetches and verifies the manifest as `neutron update` does.
3. It installs the newest release in the requirement's range that is not insecure, not listed in any store root's `revoked.json`, and has an archive for this platform, trying the particle's engines in order of preference. Releases whose rollout includes this machine come first; when none does, the newest with a rollout above 0, so the particle can still start.

While it downloads, a window titled "Setting up <name>" shows what is downloading and a progress bar: an AppKit window on macOS, a Win32 window on Windows, and `zenity --progress` on Linux when a display and zenity are present. Closing the window cancels the download, and the particle does not start; a close during verification or installation keeps the installed core but still stops this start. If the download has not stopped 5 seconds after the close (a stalled connection), the process exits; a later start removes what it left in the work directory once it is two hours old. On Linux, zenity exiting within two seconds counts as no window (such as with a stale `DISPLAY`), not as a cancel. Where no window can be shown, a desktop notification says what is being downloaded instead. `cargo run -p neutron-launcher --example progress` shows the window with a simulated download.

A package's channel speaks only for the cores it installed, because the package chose its keys. Each such core is recorded in its store root's `sources.json` with the channel's URL, keys, and name. The channel's anti-rollback state is kept in a file named after its URL, keys, and name, so one package's serial numbers never block another's. A channel from the environment is the user's choice and is treated like `neutron update`'s: its cores are recorded in `channels.json`, and its revocations apply to every core.

Cores go to the per-user store, so installing needs no administrator rights, and every later particle on the machine shares them. Any failure stops the start; an app started from a package shows it as a notification, since it has no terminal.

## Particle updates

A packaged particle (an AppImage, an MSIX package, a signed `.app`, a `.deb`) cannot be changed where it is installed, so newer versions come from the package's own channel, the one in its `.neutron-channel.json`, and go into the per-user data directory:

- `<data>/particles/<id>/update-source.json`: `{ "packages": [...] }`, one entry per installed package of the particle (a `.deb` and an AppImage, or a stable and a beta build, are two), each written by that package's starts (`neutron run --install-cores`) under `.update-source.lock` (readers take it shared). An entry that does not parse is dropped on its own; any other read error leaves the file alone. An entry holds the channel (`url`, `keys`, `channel`), `packaged` (the AppImage file, the MSIX app's execution alias, or else the canonical particle directory, so a symlink or `..` does not make a second entry), which identifies the entry, and the packaged `version`.
- `<data>/particles/<id>/versions/<channel id>/<version>/`: installed updates, in a directory per channel (16 hex characters of SHA-256 over its URL, keys, and name), so two channels' builds of one version never meet. Dot names are partial installs or versions being removed.

`neutron update` (and so the schedule, which a packaged start sets up once a particle is registered) fetches each registered package's channel, as it does for app channels' cores (step 4 above), and when the manifest's `particles[]` lists the particle with a semantic version newer than both the oldest packaged version on that channel and the newest installed update from it, installs it into that channel's directory: download and verify as for cores, extract into a dot-named directory inside `versions/`, check that `particle.json` has the release's `id` and `version`, replace whatever the archive has at `.neutron-channel.json` with the package's, check that it loads as a particle, then rename it into place. Dot-named leftovers of interrupted installs and removals are removed once they are two hours old. Per channel only the newest update stays; older ones and ones every package on that channel has caught up with are removed. A version in use is kept and retried next time. When an entry's `packaged` no longer exists (only "not found" counts), that package was uninstalled and its entry is removed, checked under the registration lock. Under `install.lock`, which installs take too, a channel directory that no remaining entry names loses its versions that are not in use, and is removed once empty; a particle whose last entry is gone is still visited until its updates are, so a `.deb` and an AppImage on one channel share their update until both are gone. (If the schedule ran that app's executable, it runs again only once another Neutron app starts and reschedules.) A package that no longer names a channel, or whose version is not a semantic version, drops its registration on its next start.

A packaged start runs the newest installed update in its own channel's directory that is newer than the package and carries the package's channel file. It runs none when the data directory is not absolute (no `HOME`), or, on Unix, when `particles/`, `particles/<id>/`, `versions/`, or its channel's directory is owned by another user or writable by group or others. It leases the version before checking its channel file and loading it, holding a shared lock on its `particle.json` (`lease_particle`) while it runs; removal (`remove_particle_version`) takes the exclusive lock without waiting and fails with *resource busy* while any lease exists. An update that does not load, or whose `particle.json` names another ID or version, is skipped, and the next older one or the package runs. Since an update carries the package's channel file, the cores it needs are installed on its first start as the package's would be. When that fails (offline, say) or its cores cannot be resolved, the start runs the packaged version instead.

While a packaged app runs, the launcher checks every minute for an installed update newer than the running version that a start would run. When one lands, it sends the backend `app.updateReady` (`docs/backend-api.md`); `@neutron/api` shows a Restart/Later dialog (zenity on Linux, `display dialog` on macOS, a message box on Windows) unless the app listens for `update-ready`, and a particle without a backend gets the dialog directly. On Restart, the app quits and starts again through the same executable (the AppImage file or the MSIX alias when there is one) with the same arguments, and that start runs the update. On Later, or with no way to show a dialog, the update runs on the next start.

The particle data directories, the update work directory, and the version directories are created 0700, whatever the umask, so the ownership checks above pass on systems with umask 002.

A particle's version must be a semantic version for updates; otherwise it is never updated. A downgrade cannot be published: a release only installs when it is newer, so to pull a bad version, publish a higher one.

## Known gaps

- On macOS, reinstalling the schedule (`launchctl bootout`) stops a run in progress; the next run finishes the work.

- Any single trusted key signs every channel, core, and particle. There is no signature threshold and no key expiry.
- Particle updates keep no rollback copy: a bad version is fixed by publishing a newer one. The package itself is always the fallback once its updates are removed.
- Extraction has no limit on unpacked size or entry count; the archive must be signed, so this needs a mistaken or compromised publisher.
- There is no official release server or signing key; `neutron update` takes both from the environment, packages from `neutron build --update-url`. The user's channel is scheduled only once they run `neutron schedule install` with it set; packaged apps schedule only their own channels.
- A package's channel can add cores to the per-user store, and the user's other particles may then run them. A package's own code can already write there as the user, so this grants nothing new, but it is why per-machine cores come first in the search order.
