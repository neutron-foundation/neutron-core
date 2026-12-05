// Core protocol conformance test. Every core host must pass it.
//   node tests/conformance/run.mjs <core host executable> [extra host switches...]
// Needs a display on Linux (xvfb-run). Prints PASS/FAIL lines; exits 1 on failure.
// Checks that drive the page use the test hooks (test.evaluate) when the host
// reports the "test-hooks" capability, otherwise the DevTools endpoint when it
// reports "devtools"; with neither they are skipped. Every other check uses
// the protocol alone.
import { createServer } from 'node:http'
import { mkdtempSync, mkdirSync, writeFileSync, symlinkSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { startHost, sleep } from './host.mjs'

const [hostExe, ...extra] = process.argv.slice(2)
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
// Reports to its parent whether it got the bridge or the raw query function.
writeFileSync(
	join(content, 'sub', 'frame.html'),
	`<!doctype html><script>parent.postMessage('frame:' + typeof window.neutron + ':' + typeof window.neutronQuery, '*')</script>`,
)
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

const port = 9341
const host = startHost(
	hostExe,
	[
		'--neutron-particle=dev.neutron.conformance',
		`--neutron-profile=${join(work, 'profile')}`,
		`--neutron-content=${content}`,
		`--neutron-debug-port=${port}`,
		...extra,
	],
	{ debugPort: port },
)
const { request, waitEvent, invokeHandlers, messages } = host

// Bridge calls a page could forge without window.neutron, one per engine's
// native channel. Each resolves to a description of what happened.
const forgeScript = `(async () => {
  const msg = { type: 'invoke', channel: 'steal', payload: null }
  const out = []
  if (typeof window.neutronQuery === 'function')
    out.push(await new Promise((resolve) => window.neutronQuery({ request: JSON.stringify(msg),
      onSuccess: (r) => resolve('allowed: ' + r), onFailure: (c, m) => resolve('denied: ' + m) })))
  const wk = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.neutron
  if (wk)
    for (const m of [msg, { ...msg, type: 'send' }])
      out.push(await Promise.resolve(wk.postMessage(JSON.stringify(m))).then((r) => 'allowed: ' + r, (e) => 'denied: ' + (e && e.message || e)))
  if (window.chrome && window.chrome.webview) {
    for (const m of [msg, { ...msg, type: 'send' }]) window.chrome.webview.postMessage(JSON.stringify(m))
    out.push('posted to chrome.webview')
  }
  return out.length ? out.join('; ') : 'no bridge channel'
})()`

try {
	const hello = await host.hello()
	report(hello.params.protocol === 1 && typeof hello.params.engine === 'string', 'core.hello reports protocol 1 and an engine', `${hello.params.engine} ${hello.params.engineVersion}`)
	report((await request('no.such.method')).error?.code === 'unknown_method', 'unknown methods get unknown_method')
	report((await request('webview.navigate', { windowId: 999, url: 'about:blank' })).error?.code === 'no_window', 'requests for a missing window get no_window')

	const created = await request('window.create', { url: 'particle://app/', title: 'Conformance' })
	const windowId = created.result?.windowId
	report(Number.isInteger(windowId), 'window.create returns a windowId')
	const loaded = await waitEvent((m) => m.event === 'webview.loaded' && m.params.windowId === windowId)
	report(loaded.params.url.startsWith('particle://app/'), 'webview.loaded fires for the main frame', loaded.params.url)

	if (host.driver()) {
		const evaluate = (urlPrefix, script) => host.evaluate(windowId, urlPrefix, script)
		const app = 'particle://app/'
		report(true, `pages are driven through ${host.driver()}`)
		if (host.driver() !== 'devtools' && host.caps().includes('devtools'))
			report((await host.devtoolsEvaluate(app, `location.href`)).value?.startsWith(app), 'the DevTools endpoint reaches the page')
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

		// Waits for the first message from a child frame, or 'none'.
		const frameReport = (src, sandbox) => `new Promise((resolve) => {
			addEventListener('message', (e) => { if (String(e.data).startsWith('frame:')) resolve(String(e.data)) })
			const f = document.createElement('iframe')
			${sandbox ? `f.setAttribute('sandbox', ${JSON.stringify(sandbox)})` : ''}
			f.src = ${JSON.stringify(src)}
			document.body.appendChild(f)
			setTimeout(() => resolve('none'), 3000)
		})`
		const sandboxed = await evaluate(app, frameReport('/sub/frame.html', 'allow-scripts'))
		report(sandboxed.value === 'frame:undefined:undefined', 'a sandboxed frame on particle://app gets no bridge', sandboxed.value)

		await request('webview.navigate', { windowId, url: foreign })
		await waitEvent((m) => m.event === 'webview.loaded' && m.params.url.startsWith(foreign))
		const bridge = await evaluate(foreign, `typeof window.neutron`)
		report(bridge.value === 'undefined', 'a foreign origin gets no window.neutron')
		invokeHandlers.set('steal', () => 'stolen')
		const forged = await evaluate(foreign, forgeScript)
		await sleep(1000)
		const leaked = messages.filter((m) => m.params?.channel === 'steal')
		report(
			!String(forged.value).includes('allowed') && leaked.length === 0,
			'a foreign origin cannot forge bridge calls',
			`${forged.value ?? forged.error}; reached the controller: ${leaked.length}`,
		)

		const popup = await evaluate(foreign, `String(window.open('about:blank'))`)
		report(popup.value === 'null', 'page popups are blocked', popup.value)

		const framed = await evaluate(foreign, frameReport('particle://app/sub/frame.html'))
		report(!String(framed.value).includes('object') && !String(framed.value).includes('function'), 'a foreign page cannot frame particle://app with the bridge', framed.value)
		const read = await evaluate(
			foreign,
			`fetch('particle://app/sub/data.json', { mode: 'no-cors' }).then((r) => r.type + ':' + r.status, () => 'blocked')`,
		)
		report(read.value === 'blocked' || String(read.value).startsWith('opaque'), 'a foreign page cannot read particle://app files', read.value)
	} else {
		report(null, 'page bridge, particle:// and origin checks', 'host has neither test-hooks nor devtools')
	}

	// Menus are answered when they close, so without input the checks are:
	// a newer popup dismisses an older one, and closing the window dismisses
	// the one still open.
	let openMenu = null
	if (host.caps().includes('menu')) {
		const bad = await request('menu.popup', { windowId, menu: [{ label: 'no id' }] })
		report(bad.error?.code === 'bad_params', 'menu.popup refuses an item without an id', JSON.stringify(bad.error))
		const menu = [{ id: 'a', label: 'A' }, { type: 'separator' }, { id: 'b', label: 'B', type: 'checkbox' }, { label: 'Sub', submenu: [{ id: 'c', label: 'C' }] }]
		const first = request('menu.popup', { windowId, menu, x: 10, y: 10 })
		await sleep(500)
		openMenu = request('menu.popup', { windowId, menu, x: 20, y: 20 })
		const dismissed = await first
		report(dismissed.result && dismissed.result.id === undefined, 'a newer menu.popup dismisses the open one', JSON.stringify(dismissed))
	} else {
		report(null, 'menu.popup', 'host has no menu capability')
	}

	await request('window.setTitle', { windowId, title: 'Renamed' })
	report((await request('window.close', { windowId })).result !== undefined, 'window.close succeeds')
	const closed = await waitEvent((m) => m.event === 'window.closed' && m.params.windowId === windowId)
	report(closed.params.windowId === windowId, 'window.closed fires after window.close')
	if (openMenu) {
		const gone = await openMenu
		report(gone.result && gone.result.id === undefined, 'closing the window dismisses its open menu', JSON.stringify(gone))
	}

	// The host must exit when its controller goes away.
	await request('window.create', { url: 'about:blank', show: false })
	host.child.stdin.end()
	const exit = await Promise.race([host.exited, sleep(15000).then(() => null)])
	report(exit !== null, 'the host exits when its stdin closes', exit ? `code ${exit.code}` : 'still running after 15 s')
} catch (e) {
	report(false, 'conformance run crashed', e.message)
	console.log(host.stderr().slice(-3000))
} finally {
	host.child.kill('SIGKILL')
	server.close()
	await sleep(500)
	rmSync(work, { recursive: true, force: true, maxRetries: 5 })
}
process.exit(failed ? 1 : 0)
