// End-to-end: a particle with a Node backend (examples/counter) runs through
// `neutron run`, its page and backend talk over IPC, and quitting works from
// both ends.
//   node tests/e2e/backend.mjs <neutron binary>
// Needs Chromium and Node cores in NEUTRON_CORES and, on Linux, a display.
import { execFileSync, spawn } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'

const neutron = resolve(process.argv[2])
const particle = resolve(import.meta.dirname, '../../examples/counter')
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const data = mkdtempSync(join(tmpdir(), 'neutron-e2e-backend-'))
const port = 9361
let failed = false
const report = (ok, name, detail = '') => {
	if (!ok) failed = true
	console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`)
}

function start() {
	const child = spawn(neutron, ['run', particle, '--debug-port', String(port)], {
		env: { ...process.env, NEUTRON_DATA: data },
		stdio: ['ignore', 'pipe', 'pipe'],
	})
	child.out = ''
	child.err = ''
	child.stdout.on('data', (d) => (child.out += d))
	child.stderr.on('data', (d) => (child.err += d))
	child.exited = new Promise((r) => child.on('exit', (code) => r(code)))
	return child
}

async function evaluate(expression) {
	for (let i = 0; i < 150; i++) {
		try {
			const list = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()
			const t = list.find((t) => t.type === 'page' && t.url.startsWith('particle://app/'))
			if (t) {
				const ws = new WebSocket(t.webSocketDebuggerUrl)
				await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)))
				// A script that closes the page (window.close) can close the
				// socket before the reply arrives; that resolves with no value.
				const reply = new Promise((r) => ((ws.onmessage = (m) => r(JSON.parse(m.data))), (ws.onclose = () => r({}))))
				ws.send(JSON.stringify({ id: 1, method: 'Runtime.evaluate', params: { expression, awaitPromise: true, returnByValue: true } }))
				const msg = await reply
				ws.close()
				return msg.result?.result?.value
			}
		} catch {}
		await sleep(200)
	}
	throw new Error('no particle page')
}
const until = async (f, ms = 10000) => {
	for (const end = Date.now() + ms; Date.now() < end; await sleep(100)) if (await f()) return true
	return false
}

let child
try {
	child = start()
	report(await until(async () => (await evaluate(`document.getElementById('count').textContent`)) === '0'), 'the page reads the count from the backend', 'count.get')
	report((await evaluate(`neutron.invoke('count.add', 2)`)) === 2, 'neutron.invoke reaches ipc.handle and returns its value')
	report(await until(async () => (await evaluate(`document.getElementById('count').textContent`)) === '2'), 'win.send from the backend reaches neutron.on')
	const bad = await evaluate(`neutron.invoke('count.add', 'x').then(() => 'resolved', (e) => e.message)`)
	report(bad === 'n must be an integer', 'a throwing handler rejects the page promise with its message', bad)
	const missing = await evaluate(`neutron.invoke('nope').then(() => 'resolved', (e) => e.message)`)
	report(String(missing).includes('no handler'), 'an unhandled channel rejects', missing)
	report(child.err.includes('count is now 2') && child.out === '', 'console.log in the backend goes to stderr, not the protocol')
	const saved = JSON.parse(readFileSync(join(data, 'particles/dev.neutron.examples.counter/data/count.json'), 'utf8'))
	report(saved.count === 2, 'the backend writes to app.info().dataDir')

	// The menu's accelerator, pressed as a real key, reaches the backend.
	execFileSync('xdotool', ['search', '--name', '^Counter on', 'windowfocus', '--sync', 'key', 'ctrl+shift+a'])
	report(await until(async () => (await evaluate(`document.getElementById('count').textContent`)) === '3'), 'a menu accelerator reaches the backend as menu.clicked', 'Ctrl+Shift+A')

	// Closing the last window: the SDK's default quits, and everything exits.
	await evaluate(`window.close(); 1`).catch(() => {})
	const code = await Promise.race([child.exited, sleep(15000).then(() => 'timeout')])
	report(code === 0, 'closing the last window quits backend, host, and launcher', `exit ${code}`)

	// The count survives a restart.
	child = start()
	report(await until(async () => (await evaluate(`document.getElementById('count').textContent`)) === '3'), 'state persists across runs')

	// The backend dying quits the app.
	const backendPid = Number(
		readFileSync('/proc/' + child.pid + '/task/' + child.pid + '/children', 'utf8')
			.trim()
			.split(' ')
			.find((p) => readFileSync(`/proc/${p}/cmdline`, 'utf8').includes('main.js')),
	)
	process.kill(backendPid, 'SIGKILL')
	const code2 = await Promise.race([child.exited, sleep(15000).then(() => 'timeout')])
	report(code2 !== 'timeout', 'the app quits when its backend dies', `exit ${code2}`)
} catch (e) {
	report(false, 'e2e crashed', e.message)
	if (child) console.log(child.err.slice(-2000))
} finally {
	child?.kill('SIGKILL')
	await sleep(500)
	rmSync(data, { recursive: true, force: true, maxRetries: 5 })
}
process.exit(failed ? 1 : 0)
