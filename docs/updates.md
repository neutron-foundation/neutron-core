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
| `serial` | Increases with every published manifest. Clients refuse a serial lower than the last one they accepted, and a different manifest with the same serial. |
| `issued` | When it was signed. Informational. |
| `expires` | The manifest is refused once `now >= expires`. Publish a new one, with a higher serial, before then (for example, re-sign weekly with a 14-day expiry). This limits how long an attacker can serve a stale manifest that hides a revocation. |
| `cores[].engine`, `version` | Must match the archive's `core.json`. `version` is a dotted number (`EngineVersion`). |
| `cores[].archives` | Archive per platform: `linux-x64`, `linux-arm64`, `macos-x64`, `macos-arm64`, `windows-x64`, `windows-arm64`. |
| `cores[].rollout` | Percentage (0 to 100) of machines offered the release. Default 100. `0` halts the rollout and rolls back machines that already took it. |
| `cores[].insecure` | Revoked. Never installed or selected. Reported when installed, so the CLI warns. Default false. |
| `cores[].advisory` | Optional text shown with the warning. |
| `particles[]` | `id` (reverse-DNS particle ID), `version`, and the archive fields `url`, `sha256`, `size`. |
| `url` | `https://` only. `file://` is accepted for tests and local mirrors. Redirects to `http://` are refused. |
| `sha256` | SHA-256 of the archive, 64 lowercase hex characters. |
| `size` | Archive size in bytes. |

Unknown fields are ignored, so later minor additions need no format bump.

## Signature file

```json
{
  "signatures": [
    { "key": "<64 hex: Ed25519 public key>", "sig": "<128 hex: Ed25519 signature over the manifest bytes>" }
  ]
}
```

Signatures are Ed25519 (RFC 8032, checked with strict verification) over the manifest file's exact bytes, with no canonicalization. Clients ship a set of trusted public keys. A manifest is accepted if any entry whose `key` is trusted verifies. Entries by unknown keys are ignored, so several keys can sign during a key rotation. The errors are:

- no entry by a trusted key: *unknown key*;
- a trusted key's entry that does not verify: *bad signature*;
- unparseable signature file: *malformed signature*.

The signature is checked before the manifest is parsed.

Keys are written as hex: public keys are 32 bytes, secret keys are the 32-byte Ed25519 seed. Release tooling uses `SecretKey::generate`, `SecretKey::to_hex`/`from_hex`, and `sign_manifest`.

## Replay protection

After accepting a manifest, the client stores its serial and SHA-256 in a per-channel state file:

```json
{ "serial": 42, "sha256": "<hex of the manifest bytes>" }
```

The client refuses a later manifest whose serial is lower, or equal but with different bytes. Re-fetching the identical manifest is fine. A rejected manifest never changes the state file. Keep the state file next to the store it governs: per machine for the per-machine core store, where only administrators can write it.

## Download and install

1. Download the archive into a temporary file, streaming it through SHA-256. Reading stops one byte past the expected `size`.
2. Refuse it if the size or the hash differs. Nothing is extracted before both match.
3. Extract the `.tar.gz` into a fresh temporary directory. Only regular files, directories, and relative symlinks that stay inside the archive are accepted. Extraction refuses:
   - absolute paths and `..` components;
   - writing through a symlink;
   - symlinks whose target is absolute, climbs above the archive root, or has `..` after a name;
   - hard links, devices, and FIFOs;
   - duplicate entries.

   File modes become 0644, or 0755 if any execute bit was set. setuid, setgid, and sticky bits are dropped.
4. Cores: the archive root must hold a `core.json` whose `engine` and `version` equal the release's. It is then installed with `Store::install_dir`, which copies it and renames it into place atomically and leaves it read-only. Particles: the archive root must hold a `particle.json` whose `id` equals the release's. It is renamed into place over the previous version.
5. Temporary files and directories are removed on every path, success or failure.

Insecure releases are refused before anything is downloaded.

## Rollout and rollback

Each machine has a random 128-bit machine ID, stored as 32 hex characters in a file the caller chooses (`MachineId::load_or_create`). Its bucket for a release is:

```
bucket = big-endian u64 of SHA-256("neutron-rollout\0" || machineId || "\0" || engine || "\0" || version)[0..8]  mod 100
```

The machine is in the rollout when `bucket < rollout`. The bucket is stable per machine and release, and independent across releases. Raising the percentage only adds machines.

For each (engine, major version) with an installed core, the client targets the newest release of that major that is not `insecure`, has an archive for this platform, and includes this machine. Updates never cross a major version: particles ask for majors (`^156`), and a new major is a new install the user or particle requests.

- If the target is newer than every installed version of that major, the client installs it. Older versions stay installed, so the previous one is available for rollback.
- If the newest installed version is halted (`rollout: 0`) or `insecure`, and the target is older, the client installs the target if it is missing, then removes the pulled versions. `Store::resolve` then picks the target. A lowered but nonzero rollout does not roll back machines that already have the release.
- A newer installed core that the channel does not list is left alone.

Installed cores that the manifest marks `insecure` are reported with their advisory, so the CLI warns and the launcher can refuse them.

## Usage tracking and garbage collection

Each time the launcher starts a particle on a core, it records the use in `<data>/particles/<id>/core-usage.json`:

```json
{ "last": { "engine": "chromium", "version": "156.0.8078.129" }, "cores": { "chromium-156.0.8078.129": 1800000000 } }
```

Entries older than 14 days are pruned when the file is written. An installed core is removed by garbage collection only if all of these hold:

- no particle used it in the last 14 days;
- it is not the newest installed version of its engine's major version;
- it is not that major's rollback version: the newest older installed version that the manifest (if given) does not mark insecure or halted.

Removal uses `Store::remove`. A core in the per-machine store that the caller cannot remove (no administrator rights) is reported as failed rather than aborting the collection.
