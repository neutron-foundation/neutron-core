// End-to-end: two example particles started through `neutron run` share one
// installed core, get their own profiles, and stop with their launcher.
//   node tests/e2e/two-particles.mjs <neutron binary>
// Uses the cores in NEUTRON_CORES. Linux needs a display; set
// NEUTRON_NO_SANDBOX=1 where the Chromium sandbox cannot run.
import { spawn } from 'node:child_process'
import { mkdtempSync, readdirSync, readFileSync, readlinkSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'

const neutron = resolve(process.argv[2])
const root = resolve(import.meta.dirname, '../..')
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const data = mkdtempSync(join(tmpdir(), 'neutron-e2e-'))
let failed = false
const report = (ok, name, detail = '') => {
	if (!ok) failed = true
	console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`)
}

const particles = [
	{ dir: 'examples/hello', id: 'dev.neutron.examples.hello', port: 9351 },
	{ dir: 'examples/notes', id: 'dev.neutron.examples.notes', port: 9352 },
]

async function evaluate(port, expression) {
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
				ws.send(JSON.stringify({ id: 1, method: 'Runtime.evaluate', params: { expression, returnByValue: true } }))
				const msg = await reply
				ws.close()
				return msg.result?.result?.value
			}
		} catch {}
		await sleep(200)
	}
	throw new Error(`no particle page on port ${port}`)
}

const alive = (pid) => {
	try {
		process.kill(pid, 0)
		return true
	} catch {
		return false
	}
}
// Linux only: host processes started by a launcher.
function hostsOf(launcherPid) {
	const out = []
	for (const d of readdirSync('/proc')) {
		if (!/^\d+$/.test(d)) continue
		try {
			const stat = readFileSync(`/proc/${d}/stat`, 'utf8')
			if (Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1]) === launcherPid)
				out.push({ pid: Number(d), exe: readlinkSync(`/proc/${d}/exe`) })
		} catch {}
	}
	return out
}

const launchers = []
try {
	for (const p of particles) {
		const child = spawn(neutron, ['run', join(root, p.dir), '--debug-port', String(p.port)], {
			env: { ...process.env, NEUTRON_DATA: data },
			stdio: ['ignore', 'inherit', 'ignore'],
		})
		launchers.push(child)
		p.child = child
	}
	const [hello, notes] = particles
	report((await evaluate(hello.port, 'neutron.particle.id')) === hello.id, 'hello runs with its particle ID')
	report((await evaluate(notes.port, 'neutron.particle.id')) === notes.id, 'notes runs with its particle ID')

	const hostsA = hostsOf(hello.child.pid)
	const hostsB = hostsOf(notes.child.pid)
	report(
		hostsA.length === 1 && hostsB.length === 1 && hostsA[0].exe === hostsB[0].exe && hostsA[0].pid !== hostsB[0].pid,
		'both launchers start their own host from the same core',
		hostsA[0]?.exe,
	)

	await evaluate(notes.port, `localStorage.setItem('notes', 'shopping list'); 1`)
	report((await evaluate(hello.port, `String(localStorage.getItem('notes'))`)) === 'null', 'particles do not share storage on particle://app')

	// No payload a page sends may end its particle.
	const host = hostsA[0].pid
	for (const [name, payload] of [
		['a payload over the frame limit', `'A'.repeat(17 * 1024 * 1024)`],
		['a payload nested 150 deep', `Array.from({ length: 150 }).reduce((v) => [v], 1)`],
	]) {
		const running = () => hello.child.exitCode === null && alive(host)
		const before = running()
		if (before) {
			await evaluate(hello.port, `neutron.send('x', ${payload}); 1`)
			await sleep(3000)
		}
		report(running(), `${name} from a page does not end the particle`, before ? '' : 'the particle was already gone')
	}

	// Killing the launcher closes the host's stdin; the host must exit.
	hello.child.kill('SIGKILL')
	let gone = false
	for (let i = 0; i < 50 && !gone; i++) (await sleep(200), (gone = !alive(host)))
	report(gone, 'a host exits when its launcher dies')
	report((await evaluate(notes.port, `localStorage.getItem('notes')`)) === 'shopping list', 'the other particle keeps running')

	// Closing the last window ends the launcher with status 0.
	const exit = new Promise((r) => notes.child.on('exit', (code) => r(code)))
	await evaluate(notes.port, `window.close(); 1`).catch(() => {})
	const code = await Promise.race([exit, sleep(15000).then(() => 'timeout')])
	report(code === 0, 'closing the last window exits the launcher cleanly', `exit ${code}`)
} catch (e) {
	report(false, 'e2e crashed', e.message)
} finally {
	for (const l of launchers) l.kill('SIGKILL')
	await sleep(500)
	rmSync(data, { recursive: true, force: true, maxRetries: 5 })
}
process.exit(failed ? 1 : 0)
