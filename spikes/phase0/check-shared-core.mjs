// Phase 0 check: two particles run at once from one shared Chromium core.
//   node check-shared-core.mjs <core dir> [--particles <dir>] [host switches...]
// --particles is the folder holding Discord.app and Slack.app (macOS only).
// Linux needs an X display. Prints one line per check; exits 1 on any FAIL.
import { spawn, execFileSync } from 'node:child_process'
import { createServer } from 'node:http'
import { mkdtempSync, readFileSync, readdirSync, readlinkSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'

const args = process.argv.slice(2)
const core = resolve(args.shift())
let particlesDir = null
if (args[0] === '--particles') {
	args.shift()
	particlesDir = resolve(args.shift())
}
const extra = args
const os = process.platform
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const particles = [
	{ id: 'com.example.discord', name: 'Discord', port: 9311 },
	{ id: 'com.example.slack', name: 'Slack', port: 9312 },
]

let failed = false
const report = (ok, name, detail = '') => {
	if (ok === false) failed = true
	const tag = ok === null ? 'SKIP' : ok ? 'PASS' : 'FAIL'
	console.log(`${tag}  ${name}${detail ? `  (${detail})` : ''}`)
}

// Both particles load the same origin, so any shared storage would show.
const server = createServer((_, res) => res.end('<title>page</title><h1>particle page</h1>'))
await new Promise((r) => server.listen(0, '127.0.0.1', r))
const url = `http://127.0.0.1:${server.address().port}/`
const data = mkdtempSync(join(tmpdir(), 'neutron-'))

function launch(p, coreDir = core) {
	const switches = [
		`--neutron-particle=${p.id}`,
		`--neutron-profile=${join(data, p.id, 'profile')}`,
		`--neutron-url=${url}`,
		`--neutron-debug-port=${p.port}`,
		...extra,
	]
	const exe =
		os === 'darwin'
			? join(particlesDir, `${p.name}.app`, 'Contents', 'MacOS', p.name)
			: join(coreDir, os === 'win32' ? 'neutron-core-host.exe' : 'neutron-core-host')
	const child = spawn(exe, switches, { stdio: ['ignore', 'ignore', 'pipe'] })
	child.log = ''
	child.stderr.on('data', (d) => (child.log += d))
	return child
}

async function page(port) {
	for (let i = 0; i < 150; i++) {
		try {
			const list = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()
			const target = list.find((t) => t.type === 'page' && t.url.startsWith(url))
			if (target) return target
		} catch {}
		await sleep(200)
	}
	throw new Error(`no page on port ${port}`)
}

async function evaluate(port, expression) {
	const { webSocketDebuggerUrl } = await page(port)
	const ws = new WebSocket(webSocketDebuggerUrl)
	await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)))
	const reply = new Promise((r) => (ws.onmessage = (m) => r(JSON.parse(m.data))))
	ws.send(JSON.stringify({ id: 1, method: 'Runtime.evaluate', params: { expression, returnByValue: true } }))
	const msg = await reply
	ws.close()
	return msg.result?.result?.value
}

// [{ pid, ppid, exe }] for every process on the machine.
function processes() {
	if (os === 'linux') {
		const out = []
		for (const d of readdirSync('/proc')) {
			if (!/^\d+$/.test(d)) continue
			try {
				const stat = readFileSync(`/proc/${d}/stat`, 'utf8')
				const ppid = Number(stat.slice(stat.lastIndexOf(')') + 2).split(' ')[1])
				let exe = null
				try {
					exe = readlinkSync(`/proc/${d}/exe`)
				} catch {}
				out.push({ pid: Number(d), ppid, exe })
			} catch {}
		}
		return out
	}
	if (os === 'darwin') {
		return execFileSync('ps', ['-axo', 'pid=,ppid=,comm='])
			.toString()
			.split('\n')
			.map((l) => l.match(/^\s*(\d+)\s+(\d+)\s+(.*)$/))
			.filter(Boolean)
			.map((m) => ({ pid: Number(m[1]), ppid: Number(m[2]), exe: m[3] }))
	}
	const json = execFileSync('powershell', [
		'-NoProfile',
		'-Command',
		'Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,ExecutablePath | ConvertTo-Json -Compress',
	]).toString()
	return JSON.parse(json).map((p) => ({ pid: p.ProcessId, ppid: p.ParentProcessId, exe: p.ExecutablePath }))
}

// The process and all its descendants.
function tree(pid, all = processes()) {
	const out = [all.find((p) => p.pid === pid)].filter(Boolean)
	for (let i = 0; i < out.length; i++)
		for (const p of all) if (p.ppid === out[i].pid && !out.includes(p)) out.push(p)
	return out
}

// Linux proportional set size in KiB: shared pages count once in total.
function pss(procs) {
	let kb = 0
	for (const { pid } of procs) {
		try {
			const m = readFileSync(`/proc/${pid}/smaps_rollup`, 'utf8').match(/^Pss:\s+(\d+)/m)
			if (m) kb += Number(m[1])
		} catch {}
	}
	return kb
}

function identity(p, child) {
	try {
		if (os === 'linux') {
			const win = execFileSync('xdotool', ['search', '--name', `Neutron particle: ${p.id}$`]).toString().trim().split('\n')[0]
			return execFileSync('xprop', ['-id', win, 'WM_CLASS']).toString().trim()
		}
		if (os === 'darwin') {
			// LaunchServices records which bundle each GUI process belongs to.
			const blocks = execFileSync('lsappinfo', ['list']).toString().split(/\n(?=\s*\d+\) ")/)
			const block = blocks.find((b) => new RegExp(`pid = ${child.pid}\\b`).test(b))
			return block?.match(/bundleID="([^"]*)"/)?.[1] ?? ''
		}
	} catch {}
	return null
}

async function stop(...children) {
	const all = processes()
	for (const c of children)
		for (const p of tree(c.pid, all).reverse()) {
			try {
				process.kill(p.pid, 'SIGKILL')
			} catch {}
		}
	await sleep(1500)
}

const running = []
async function runPair(secondCore = core) {
	const a = launch(particles[0])
	const b = launch(particles[1], secondCore)
	running.push(a, b)
	await page(particles[0].port)
	await page(particles[1].port)
	await sleep(3000)
	const all = processes()
	return { a, b, procsA: tree(a.pid, all), procsB: tree(b.pid, all) }
}

try {
	// 1. Both particles run from the one shared core.
	const pair = await runPair()
	const { procsA, procsB } = pair
	const prefix = core.toLowerCase()
	const fromCore = (p) => (p.exe ?? '').toLowerCase().startsWith(prefix)
	if (os === 'darwin') {
		// The main process is the particle's own executable; it maps the
		// framework from the core, and every child process is a core helper.
		const children = [...procsA.slice(1), ...procsB.slice(1)]
		const maps = (pid) => execFileSync('lsof', ['-p', String(pid)]).toString()
		const framework = join(core, 'Chromium Embedded Framework.framework')
		report(
			maps(pair.a.pid).includes(framework) && maps(pair.b.pid).includes(framework),
			'both particle executables load the framework from the shared core',
		)
		report(
			children.length > 0 && children.every(fromCore),
			'every child process runs a helper from the shared core',
			`${children.length} helpers: ${[...new Set(children.map((p) => p.exe.split('/').pop()))].join(', ')}`,
		)
	} else {
		report(
			[...procsA, ...procsB].every(fromCore),
			'every engine process runs the core host from the shared core',
			`${procsA.length} + ${procsB.length} processes`,
		)
	}
	report(!procsA.some((p) => procsB.some((q) => q.pid === p.pid)), 'particles share no process')

	// 2. Same origin, separate storage.
	const [A, B] = particles
	await evaluate(A.port, `localStorage.setItem('who', 'discord'); document.cookie = 'who=discord; max-age=600'; 1`)
	const seenByB = await evaluate(B.port, `JSON.stringify([localStorage.getItem('who'), document.cookie])`)
	await evaluate(B.port, `localStorage.setItem('who', 'slack'); 1`)
	const seenByA = await evaluate(A.port, `JSON.stringify([localStorage.getItem('who'), document.cookie])`)
	report(seenByB === '[null,""]', 'a particle cannot read another particle’s storage or cookies', `slack sees ${seenByB}`)
	report(seenByA === '["discord","who=discord"]', 'each particle keeps its own storage', `discord sees ${seenByA}`)

	// 3. Each particle has its own OS identity.
	const idA = identity(A, pair.a)
	const idB = identity(B, pair.b)
	report(
		idA === null ? null : idA.includes(A.id) && idB.includes(B.id),
		os === 'darwin' ? 'each particle is its own app to LaunchServices' : 'each particle has its own window class',
		idA === null ? 'no check on this OS yet' : `${idA} | ${idB}`,
	)

	// 4. Killing one particle's whole engine leaves the other running.
	await stop(pair.a)
	report((await evaluate(B.port, `localStorage.getItem('who')`)) === 'slack', 'the other particle keeps running when one particle’s engine dies')
	await stop(pair.b)

	// 5. Memory (Linux): the same pair with each particle on its own copy of
	// the core, which is what two Electron apps with bundled Chromium look
	// like. Alternate the layouts and compare medians of 3 runs each.
	if (os === 'linux') {
		const copy = join(data, 'core-copy')
		execFileSync('cp', ['-r', core, copy])
		execFileSync('chmod', ['-R', 'u+w', copy])
		const samples = { shared: [], copies: [] }
		for (let i = 0; i < 3; i++) {
			for (const [name, second] of [['shared', core], ['copies', copy]]) {
				const run = await runPair(second)
				samples[name].push(pss([...run.procsA, ...run.procsB]))
				await stop(run.a, run.b)
			}
		}
		const median = (xs) => [...xs].sort((x, y) => x - y)[1]
		const mb = (kb) => (kb / 1024).toFixed(0)
		const shared = median(samples.shared)
		const copies = median(samples.copies)
		console.log(`      PSS samples MB: shared ${samples.shared.map(mb).join(', ')}; copies ${samples.copies.map(mb).join(', ')}`)
		report(
			shared < copies,
			'two particles use less memory on one shared core than on two copies',
			`shared ${mb(shared)} MB vs copies ${mb(copies)} MB, saves ${mb(copies - shared)} MB (PSS)`,
		)
	} else {
		report(null, 'memory comparison', 'PSS is Linux-only; measured there')
	}
} catch (e) {
	report(false, 'check crashed', e.message)
	for (const c of running) if (c.log) console.log(`--- ${c.spawnargs[0]} stderr ---\n${c.log.slice(-2000)}`)
} finally {
	await stop(...running)
	server.close()
	try {
		if (os !== 'win32') execFileSync('chmod', ['-R', 'u+w', data])
		rmSync(data, { recursive: true, force: true, maxRetries: 5 })
	} catch {}
}
process.exit(failed ? 1 : 0)
