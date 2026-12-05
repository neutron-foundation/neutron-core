// macOS: a particle on the system webview core runs as its own app. Its host
// starts from the particle's app bundle, so LaunchServices and the menu bar
// know it by the particle's name and ID, and the menu its backend sets
// through @neutron/api reaches the menu bar.
//   node tests/e2e/mac-app.mjs <neutron executable> [screenshot.png]
// Needs NEUTRON_CORES with the system core and a node runtime core.
import { spawn, execFileSync } from 'node:child_process'
import { mkdtempSync, mkdirSync, writeFileSync, existsSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const [neutron, screenshot] = process.argv.slice(2)
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
let failed = false
const report = (ok, name, detail = '') => {
	if (!ok) failed = true
	console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`)
}

const work = mkdtempSync(join(tmpdir(), 'neutron-mac-app-'))
const particle = join(work, 'particle')
const data = join(work, 'data')
mkdirSync(join(particle, 'app'), { recursive: true })
const id = 'dev.neutron.e2e.menubar'
const name = 'Menu Bar Test'
writeFileSync(
	join(particle, 'particle.json'),
	JSON.stringify({ id, name, version: '1.0.0', engine: { system: '*' }, backend: { runtime: 'node@>=22', entry: 'main.mjs' } }),
)
writeFileSync(join(particle, 'app', 'index.html'), '<!doctype html><title>Menu Bar Test</title><h1>Menu Bar Test</h1>')
writeFileSync(
	join(particle, 'main.mjs'),
	`import { app, appMenu, windows } from '@neutron/api'
const info = await app.ready()
await appMenu.set([
	{ label: ${JSON.stringify(name)}, submenu: [{ role: 'about' }, { type: 'separator' }, { role: 'quit' }] },
	{ label: 'File', submenu: [{ id: 'hello', label: 'Say Hello', accelerator: 'CmdOrCtrl+Shift+H' }] },
	{ label: 'Edit', submenu: [{ role: 'copy' }, { role: 'paste' }] },
])
await windows.create({ title: 'Menu Bar Test', width: 640, height: 400 })
console.error('menu set, capabilities ' + info.capabilities.join(','))
`,
)

const child = spawn(neutron, ['run', particle], { env: { ...process.env, NEUTRON_DATA: data }, stdio: ['ignore', 'pipe', 'pipe'] })
let err = ''
child.stderr.on('data', (d) => (err += d))
child.stdout.on('data', (d) => (err += d))
const exited = new Promise((r) => child.on('exit', (code) => r(code)))

try {
	for (let i = 0; i < 100 && !err.includes('menu set'); i++) await sleep(200)
	report(err.includes('menu set') && err.includes('app-menu'), 'the backend sets the application menu through @neutron/api', err.trim().split('\n').at(-1))
	await sleep(2000)

	const exe = join(data, 'particles', id, 'app', `${name}.app`, 'Contents', 'MacOS', 'neutron-wkwebview-host')
	report(existsSync(exe), 'the launcher builds the particle its own app bundle', exe)
	const hosts = execFileSync('pgrep', ['-P', String(child.pid)], { encoding: 'utf8' }).trim().split('\n')
	const commands = hosts.map((pid) => execFileSync('ps', ['-o', 'command=', '-p', pid], { encoding: 'utf8' }).trim())
	report(commands.some((c) => c.startsWith(exe)), 'the host runs from the bundle', commands.join(' | '))

	const front = execFileSync('lsappinfo', ['front'], { encoding: 'utf8' }).trim()
	const app = execFileSync('lsappinfo', ['info', '-only', 'name', front], { encoding: 'utf8' }) + execFileSync('lsappinfo', ['info', '-only', 'bundleid', front], { encoding: 'utf8' })
	report(app.includes(`"${name}"`) && app.includes(`"${id}"`), 'macOS knows the frontmost app by the particle name and ID', app.replace(/\s+/g, ' ').trim())
	if (screenshot) execFileSync('screencapture', ['-x', screenshot])
} catch (e) {
	report(false, 'the run crashed', e.message)
} finally {
	child.kill()
	await Promise.race([exited, sleep(5000)])
	console.log(err.slice(-2000))
	rmSync(work, { recursive: true, force: true })
}
process.exit(failed ? 1 : 0)
