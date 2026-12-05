// Core protocol conformance test. Every core host must pass it.
//   node tests/conformance/run.mjs <core host executable> [extra host switches...]
// Needs a display on Linux (xvfb-run). Prints PASS/FAIL lines; exits 1 on failure.
// Checks that need the DevTools endpoint run only for hosts that report the
// "devtools" capability; every other check uses the protocol alone.
import { spawn } from 'node:child_process'
import { createServer } from 'node:http'
import { mkdtempSync, mkdirSync, writeFileSync, symlinkSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

const [hostExe, ...extra] = process.argv.slice(2)
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
let failed = false
const report = (ok, name, detail = '') => {
	if (ok === false) failed = true
	console.log(`${ok === null ? 'SKIP' : ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`)
}

// --- Content: the particle's own files, plus a secret outside them.
const work = mkdtempSync(join(tmpdir(), 'neutron-conf-'))
const content = join(work, 'content')
mkdirSync(join(content, 'sub'), { recursive: true })
writeFileSync(join(work, 'secret.txt'), 'TOP SECRET')
writeFileSync(join(content, 'sub', 'data.json'), '{"hello":"world"}')
try {
	symlinkSync(join(work, 'secret.txt'), join(content, 'escape.txt'))
} catch {}
writeFileSync(
	join(content, 'index.html'),
	`<!doctype html><title>conformance</title><script>
window.received = []
if (window.neutron) neutron.on('push', (p) => { received.push(p); neutron.send('ack', p) })
</script>`,
)

// --- A foreign origin that must not get the bridge.
const server = createServer((_, res) => res.end('<!doctype html><title>foreign</title>'))
await new Promise((r) => server.listen(0, '127.0.0.1', r))
const foreign = `http://127.0.0.1:${server.address().port}/`

// --- Protocol client.
const port = 9341
const child = spawn(
	hostExe,
	[
		'--neutron-particle=dev.neutron.conformance',
		`--neutron-profile=${join(work, 'profile')}`,
		`--neutron-content=${content}`,
		`--neutron-debug-port=${port}`,
		...extra,
	],
	{ stdio: ['pipe', 'pipe', 'pipe'] },
)
let stderr = ''
child.stderr.on('data', (d) => (stderr += d))
const exited = new Promise((r) => child.on('exit', (code, signal) => r({ code, signal })))

let buffer = Buffer.alloc(0)
const waiters = []
const messages = []
let nextId = 1
const pending = new Map()
const invokeHandlers = new Map()

function write(msg) {
	const body = Buffer.from(JSON.stringify(msg))
	const header = Buffer.alloc(4)
	header.writeUInt32LE(body.length)
	child.stdin.write(Buffer.concat([header, body]))
}
child.stdout.on('data', (d) => {
	buffer = Buffer.concat([buffer, d])
	while (buffer.length >= 4) {
		const n = buffer.readUInt32LE(0)
		if (buffer.length < 4 + n) break
		const msg = JSON.parse(buffer.subarray(4, 4 + n).toString())
		buffer = buffer.subarray(4 + n)
		handle(msg)
	}
})
function handle(msg) {
	if (msg.method) {
		const h = invokeHandlers.get(msg.params?.channel)
		if (msg.method !== 'ipc.invoke' || !h) {
			write({ id: msg.id, error: { code: 'no_handler', message: `no handler for ${msg.params?.channel}` } })
			return
		}
		Promise.resolve(h(msg.params)).then(
			(value) => write({ id: msg.id, result: { value } }),
			(e) => write({ id: msg.id, error: { code: 'internal', message: e.message } }),
		)
		return
	}
	if (msg.id !== undefined && pending.has(msg.id)) {
		pending.get(msg.id)(msg)
		pending.delete(msg.id)
		return
	}
	messages.push(msg)
	for (const w of [...waiters]) if (w.test(msg)) (waiters.splice(waiters.indexOf(w), 1), w.resolve(msg))
}
function request(method, params = {}) {
	const id = nextId++
	write({ id, method, params })
	return new Promise((r) => pending.set(id, r))
}
function waitEvent(test, ms = 15000) {
	const seen = messages.find(test)
	if (seen) return Promise.resolve(seen)
	return new Promise((resolve, reject) => {
		const w = { test, resolve }
		waiters.push(w)
		setTimeout(() => reject(new Error('timed out waiting for event')), ms)
	})
}

// --- DevTools helpers, to drive the page.
async function evaluate(urlPrefix, expression) {
	for (let i = 0; i < 100; i++) {
		try {
			const list = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()
			const t = list.find((t) => t.type === 'page' && t.url.startsWith(urlPrefix))
			if (t) {
				const ws = new WebSocket(t.webSocketDebuggerUrl)
				await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)))
				const reply = new Promise((r) => (ws.onmessage = (m) => r(JSON.parse(m.data))))
				ws.send(JSON.stringify({ id: 1, method: 'Runtime.evaluate', params: { expression, awaitPromise: true, returnByValue: true } }))
				const msg = await reply
				ws.close()
				if (msg.result?.exceptionDetails) return { error: msg.result.exceptionDetails.exception?.description ?? 'exception' }
				return { value: msg.result?.result?.value }
			}
		} catch {}
		await sleep(200)
	}
	throw new Error(`no page at ${urlPrefix}`)
}

try {
	const hello = await waitEvent((m) => m.event === 'core.hello')
	const caps = hello.params.capabilities ?? []
	report(hello.params.protocol === 1 && typeof hello.params.engine === 'string', 'core.hello reports protocol 1 and an engine', `${hello.params.engine} ${hello.params.engineVersion}`)
	report((await request('no.such.method')).error?.code === 'unknown_method', 'unknown methods get unknown_method')
	report((await request('webview.navigate', { windowId: 999, url: 'about:blank' })).error?.code === 'no_window', 'requests for a missing window get no_window')

	const created = await request('window.create', { url: 'particle://app/', title: 'Conformance' })
	const windowId = created.result?.windowId
	report(Number.isInteger(windowId), 'window.create returns a windowId')
	const loaded = await waitEvent((m) => m.event === 'webview.loaded' && m.params.windowId === windowId)
	report(loaded.params.url.startsWith('particle://app/'), 'webview.loaded fires for the main frame', loaded.params.url)

	if (caps.includes('devtools')) {
		const app = 'particle://app/'
		report((await evaluate(app, `neutron.particle.id`)).value === 'dev.neutron.conformance', 'the particle page gets window.neutron with its particle ID')

		invokeHandlers.set('add', ({ payload, origin }) => ({ sum: payload.a + payload.b, origin }))
		const sum = await evaluate(app, `neutron.invoke('add', { a: 2, b: 40 })`)
		report(sum.value?.sum === 42 && sum.value?.origin === 'particle://app', 'neutron.invoke round-trips through the controller', JSON.stringify(sum.value))
		const rejected = await evaluate(app, `neutron.invoke('nobody-handles-this').then(() => 'resolved', (e) => 'rejected: ' + e.message)`)
		report(String(rejected.value).startsWith('rejected'), 'an error response rejects neutron.invoke', rejected.value)

		await evaluate(app, `neutron.send('note', { text: 'hi' }); 1`)
		const note = await waitEvent((m) => m.event === 'ipc.message' && m.params.channel === 'note')
		report(note.params.payload?.text === 'hi' && note.params.windowId === windowId, 'neutron.send arrives as ipc.message')

		await request('ipc.send', { windowId, channel: 'push', payload: { n: 7 } })
		const ack = await waitEvent((m) => m.event === 'ipc.message' && m.params.channel === 'ack')
		report(ack.params.payload?.n === 7, 'ipc.send reaches neutron.on listeners')

		const file = await evaluate(app, `fetch('/sub/data.json').then((r) => r.json())`)
		report(file.value?.hello === 'world', 'particle://app serves files from the content directory')
		const status = (path) => evaluate(app, `fetch(${JSON.stringify(path)}).then((r) => r.status + ':' + (r.status === 200 ? 'body' : ''), (e) => 'error')`)
		const traversal = await status('/%2e%2e/secret.txt')
		const traversal2 = await status('/sub/..%2f..%2fsecret.txt')
		const symlink = await status('/escape.txt')
		const missing = await status('/nope.html')
		report(
			[traversal, traversal2, symlink, missing].every((v) => v.value === '404:'),
			'paths outside the content directory and missing files return 404',
			`../: ${traversal.value}, encoded: ${traversal2.value}, symlink: ${symlink.value}, missing: ${missing.value}`,
		)

		await request('webview.navigate', { windowId, url: foreign })
		await waitEvent((m) => m.event === 'webview.loaded' && m.params.url.startsWith(foreign))
		const bridge = await evaluate(foreign, `typeof window.neutron`)
		report(bridge.value === 'undefined', 'a foreign origin gets no window.neutron')
		invokeHandlers.set('steal', () => 'stolen')
		const forged = await evaluate(
			foreign,
			`new Promise((resolve) => typeof window.neutronQuery !== 'function' ? resolve('no query function') :
			  window.neutronQuery({ request: JSON.stringify({ type: 'invoke', channel: 'steal', payload: null }), onSuccess: (r) => resolve('allowed: ' + r), onFailure: (c, m) => resolve('denied: ' + m) }))`,
		)
		report(!String(forged.value).startsWith('allowed'), 'a foreign origin cannot forge bridge calls', forged.value)

		const popup = await evaluate(foreign, `String(window.open('about:blank'))`)
		report(popup.value === 'null', 'page popups are blocked', popup.value)
	} else {
		report(null, 'page bridge, particle:// and origin checks', 'host has no devtools capability; covered by its own tests')
	}

	await request('window.setTitle', { windowId, title: 'Renamed' })
	report((await request('window.close', { windowId })).result !== undefined, 'window.close succeeds')
	const closed = await waitEvent((m) => m.event === 'window.closed' && m.params.windowId === windowId)
	report(closed.params.windowId === windowId, 'window.closed fires after window.close')

	// The host must exit when its controller goes away.
	await request('window.create', { url: 'about:blank', show: false })
	child.stdin.end()
	const exit = await Promise.race([exited, sleep(15000).then(() => null)])
	report(exit !== null, 'the host exits when its stdin closes', exit ? `code ${exit.code}` : 'still running after 15 s')
} catch (e) {
	report(false, 'conformance run crashed', e.message)
	console.log(stderr.slice(-3000))
} finally {
	child.kill('SIGKILL')
	server.close()
	await sleep(500)
	rmSync(work, { recursive: true, force: true, maxRetries: 5 })
}
process.exit(failed ? 1 : 0)
