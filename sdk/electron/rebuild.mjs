#!/usr/bin/env node
// Rebuilds a particle's native Node modules (node-gyp addons) for the Node
// runtime core that will run its backend, the Neutron equivalent of
// electron-rebuild. Run it in the particle directory (where node_modules is):
//
//   node sdk/electron/rebuild.mjs --core <runtime core dir> [--dir <particle dir>] [--dry-run] [-- <extra npm args>]
//
// The runtime core directory is the one packaging/node-core.sh prints (or the
// installed copy in the core store): it holds core.json ({ "engine": "node",
// "version": ..., "host": "bin/node" }). The command is
//
//   npm rebuild --runtime=node --target=<version> --arch=<arch> --disturl=https://nodejs.org/dist [--nodedir=<core>]
//
// run with the core's bin directory first on PATH, so install scripts that
// spawn `node` (node-gyp, prebuild-install, node-gyp-build) see the core's
// Node and its ABI. --nodedir is passed when the core ships Node's headers
// (<core>/include/node/node.h); otherwise node-gyp downloads the headers for
// that exact version from --disturl.
import { spawnSync } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import path from 'node:path'

function usage(message) {
	if (message) process.stderr.write(`rebuild: ${message}\n`)
	process.stderr.write('usage: node rebuild.mjs --core <runtime core dir> [--dir <particle dir>] [--dry-run] [-- <extra npm args>]\n')
	process.exit(2)
}

let core
let dir = process.cwd()
let dryRun = false
const extra = []
const argv = process.argv.slice(2)
for (let i = 0; i < argv.length; i++) {
	const a = argv[i]
	if (a === '--') {
		extra.push(...argv.slice(i + 1))
		break
	} else if (a === '--core') core = argv[++i]
	else if (a.startsWith('--core=')) core = a.slice(7)
	else if (a === '--dir') dir = argv[++i]
	else if (a.startsWith('--dir=')) dir = a.slice(6)
	else if (a === '--dry-run') dryRun = true
	else if (a === '-h' || a === '--help') usage()
	else usage(`unknown argument ${a}`)
}
if (!core) usage('--core is required')
core = path.resolve(core)
dir = path.resolve(dir)

let manifest
try {
	manifest = JSON.parse(readFileSync(path.join(core, 'core.json'), 'utf8'))
} catch (e) {
	usage(`cannot read ${path.join(core, 'core.json')}: ${e.message}`)
}
if (manifest.engine !== 'node') usage(`${core} is a ${manifest.engine} core, not a node runtime core`)
if (!/^\d+\.\d+\.\d+$/.test(String(manifest.version))) usage(`core.json has no valid Node version: ${manifest.version}`)
if (!existsSync(path.join(dir, 'node_modules'))) usage(`${dir} has no node_modules; run npm install there first`)

const version = manifest.version
const hostBin = path.dirname(path.join(core, manifest.host ?? 'bin/node'))
const args = ['rebuild', '--runtime=node', `--target=${version}`, `--arch=${process.arch}`, '--disturl=https://nodejs.org/dist']
if (existsSync(path.join(core, 'include', 'node', 'node.h'))) args.push(`--nodedir=${core}`)
args.push(...extra)

const npm = process.platform === 'win32' ? 'npm.cmd' : 'npm'
const env = { ...process.env, PATH: hostBin + path.delimiter + (process.env.PATH ?? '') }
process.stdout.write(`# in ${dir}, with ${hostBin} first on PATH:\n${npm} ${args.join(' ')}\n`)
if (dryRun) process.exit(0)
const r = spawnSync(npm, args, { cwd: dir, env, stdio: 'inherit', shell: process.platform === 'win32' })
if (r.error) {
	process.stderr.write(`rebuild: ${r.error.message}\n`)
	process.exit(1)
}
process.exit(r.status ?? 1)
