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

// A page that uses the bridge as soon as it loads, by the query function if
// it got no window.neutron, and says which copy of it did. The checks below
// load it where it must not have the bridge.
writeFileSync(
	join(content, 'frame.html'),
	`<!doctype html><title>frame</title><script>
const tag = location.search.slice(1)
if (window.neutron) neutron.send('framed', tag)
else if (typeof window.neutronQuery === 'function')
	window.neutronQuery({ request: JSON.stringify({ type: 'send', channel: 'framed', payload: tag }), onSuccess() {}, onFailure() {} })
</script>`,
)
writeFileSync(
	join(content, 'frames.html'),
	`<!doctype html><title>frames</title>
<iframe sandbox="allow-scripts" src="/frame.html?sandboxed"></iframe>
<iframe src="/frame.html?own"></iframe>`,
)
writeFileSync(join(content, 'data.js'), `window.particleData = 'from the content directory'`)

// --- A foreign origin that must not get the bridge, and an allowed one.
async function serve(routes) {
	const server = createServer((req, res) => {
		const page = routes[req.url] ?? routes['*']
		res.setHeader('content-type', 'text/html')
		for (const [name, value] of Object.entries(page.headers ?? {})) res.setHeader(name, value)
		res.end(page.body)
	})
	await new Promise((r) => server.listen(0, '127.0.0.1', r))
	return { server, url: `http://127.0.0.1:${server.address().port}/` }
}
const foreignServer = await serve({
	'*': { body: '<!doctype html><title>foreign</title>' },
	'/embed': {
		body: `<!doctype html><title>embed</title>
<iframe src="particle://app/frame.html?foreign"></iframe>
<script src="particle://app/data.js"></script>`,
	},
})
const foreign = foreignServer.url
const allowedServer = await serve({
	'*': { body: '<!doctype html><title>allowed</title>' },
	// Served with an opaque origin, so it is not the allowed origin.
	'/sandboxed': { body: '<!doctype html><title>sandboxed</title>', headers: { 'content-security-policy': 'sandbox allow-scripts' } },
})
const allowed = allowedServer.url
const allowedOrigin = allowed.slice(0, -1)
writeFileSync(
	join(content, 'links.html'),
	`<!doctype html><title>links</title><a href="${foreign}clicked" style="position: fixed; inset: 0">link</a>`,
)

// --- Protocol client.
const port = 9341
const hostArgs = ['--neutron-particle=dev.neutron.conformance', `--neutron-profile=${join(work, 'profile')}`]
const child = spawn(
	hostExe,
	[...hostArgs, `--neutron-content=${content}`, `--neutron-allow-origin=${allowedOrigin}`, `--neutron-debug-port=${port}`, ...extra],
	{ stdio: ['pipe', 'pipe', 'pipe'] },
)
let stderr = ''
child.stderr.on('data', (d) => (stderr += d))
const exited = new Promise((r) => child.on('exit', (code, signal) => r({ code, signal })))

let buffer = Buffer.alloc(0)
let largestFrame = 0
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
		largestFrame = Math.max(largestFrame, n)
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
const pages = async () => (await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()).filter((t) => t.type === 'page')
// Sends DevTools commands, in order, to the page at urlPrefix; returns the last reply.
async function devtools(urlPrefix, commands) {
	for (let i = 0; i < 100; i++) {
		try {
			const t = (await pages()).find((t) => t.url.startsWith(urlPrefix))
			if (t) {
				const ws = new WebSocket(t.webSocketDebuggerUrl)
				await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)))
				let msg
				for (const [method, params] of commands) {
					const reply = new Promise((r) => (ws.onmessage = (m) => r(JSON.parse(m.data))))
					ws.send(JSON.stringify({ id: 1, method, params }))
					msg = await reply
				}
				ws.close()
				return msg
			}
		} catch {}
		await sleep(200)
	}
	throw new Error(`no page at ${urlPrefix}`)
}
async function evaluate(urlPrefix, expression) {
	const msg = await devtools(urlPrefix, [['Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }]])
	if (msg.result?.exceptionDetails) return { error: msg.result.exceptionDetails.exception?.description ?? 'exception' }
	return { value: msg.result?.result?.value }
}
// Pages the controller did not ask for. Closes them, so that one failure
// does not cause the checks after it to fail too.
async function strayPages(known) {
	const stray = (await pages()).filter((t) => !known.has(t.id))
	for (const t of stray) await fetch(`http://127.0.0.1:${port}/json/close/${t.id}`).catch(() => {})
	return stray.map((t) => t.url)
}
const navigate = async (windowId, url) => {
	await request('webview.navigate', { windowId, url })
	await waitEvent((m) => m.event === 'webview.loaded' && m.params.url === url)
}
const framed = (tag) => messages.some((m) => m.event === 'ipc.message' && m.params.channel === 'framed' && m.params.payload === tag)
const forge = `new Promise((resolve) => typeof window.neutronQuery !== 'function' ? resolve('no query function') :
  window.neutronQuery({ request: JSON.stringify({ type: 'invoke', channel: 'steal', payload: null }), onSuccess: (r) => resolve('allowed: ' + r), onFailure: (c, m) => resolve('denied: ' + m) }))`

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
		const known = new Set((await pages()).map((t) => t.id))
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

		invokeHandlers.set('big', () => 'received')
		const big = await evaluate(
			app,
			`Promise.race([neutron.invoke('big', 'A'.repeat(17 * 1024 * 1024)).then(() => 'resolved', () => 'rejected'), new Promise((r) => setTimeout(() => r('still pending'), 10000))])`,
		)
		report(big.value === 'rejected' && largestFrame <= 16 * 1024 * 1024, 'a payload over the frame limit is rejected, not sent', `invoke ${big.value}, largest frame ${largestFrame} bytes`)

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

		// The page's own frame proves that frame.html reports; the sandboxed
		// copy has an opaque origin, not particle://app.
		await request('webview.navigate', { windowId, url: 'particle://app/frames.html' })
		const own = await waitEvent((m) => m.event === 'ipc.message' && m.params.channel === 'framed' && m.params.payload === 'own', 5000).then(() => true, () => false)
		await sleep(500)
		report(own, 'a frame of the particle page with its origin gets the bridge')
		report(!framed('sandboxed'), 'a sandboxed frame of the particle page gets no bridge')

		await request('webview.navigate', { windowId, url: foreign })
		await waitEvent((m) => m.event === 'webview.loaded' && m.params.url.startsWith(foreign))
		const bridge = await evaluate(foreign, `typeof window.neutron`)
		report(bridge.value === 'undefined', 'a foreign origin gets no window.neutron')
		invokeHandlers.set('steal', () => 'stolen')
		const forged = await evaluate(foreign, forge)
		report(!String(forged.value).startsWith('allowed'), 'a foreign origin cannot forge bridge calls', forged.value)

		const popup = await evaluate(foreign, `String(window.open('about:blank'))`)
		report(popup.value === 'null', 'page popups are blocked', popup.value)

		await navigate(windowId, `${foreign}embed`)
		const read = await evaluate(
			`${foreign}embed`,
			`fetch('particle://app/sub/data.json', { mode: 'no-cors' }).then((r) => r.text(), () => '').then((text) => ({ text, script: typeof window.particleData }))`,
		)
		await sleep(500)
		report(!framed('foreign'), 'a particle page framed by a foreign page cannot use the bridge')
		report(read.value?.text === '', 'a foreign origin cannot read particle://app files with fetch', read.value?.text)
		report(read.value?.script === 'undefined', 'a foreign origin cannot run particle://app scripts')

		await navigate(windowId, allowed)
		invokeHandlers.set('whoami', ({ origin }) => origin)
		const who = await evaluate(allowed, `window.neutron ? neutron.invoke('whoami') : 'no window.neutron'`)
		report(who.value === allowedOrigin, 'an allowed origin gets the bridge under its own origin', who.value)
		await navigate(windowId, `${allowed}sandboxed`)
		const boxed = await evaluate(`${allowed}sandboxed`, `typeof window.neutron`)
		const boxedForged = await evaluate(`${allowed}sandboxed`, forge)
		report(
			boxed.value === 'undefined' && !String(boxedForged.value).startsWith('allowed'),
			'a sandboxed document from an allowed origin gets no bridge',
			`window.neutron: ${boxed.value}, forged call: ${boxedForged.value}`,
		)

		// Shift+click asks the engine for a new window; only window.create may open one.
		await navigate(windowId, 'particle://app/links.html')
		const click = { x: 100, y: 100, button: 'left', clickCount: 1, modifiers: 8 }
		await devtools('particle://app/links.html', [
			['Input.dispatchMouseEvent', { type: 'mousePressed', ...click }],
			['Input.dispatchMouseEvent', { type: 'mouseReleased', ...click }],
		])
		await sleep(1500)
		const clicked = await strayPages(known)
		report(clicked.length === 0, 'a modified click on a link opens no window of its own', clicked.join(', '))

		// An engine that allows one instance per profile hands a second
		// launch to the first; the first must not act on it.
		const second = spawn(hostExe, [...hostArgs, ...extra, `${foreign}relaunch`], { stdio: 'ignore' })
		await Promise.race([new Promise((r) => second.on('exit', r)), sleep(10000)])
		second.kill('SIGKILL')
		await sleep(1500)
		const relaunched = await strayPages(known)
		report(relaunched.length === 0, 'a second host on the same profile opens nothing in the first', relaunched.join(', '))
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
	foreignServer.server.close()
	allowedServer.server.close()
	await sleep(500)
	rmSync(work, { recursive: true, force: true, maxRetries: 5 })
}
process.exit(failed ? 1 : 0)
