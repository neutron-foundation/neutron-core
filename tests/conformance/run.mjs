// Core protocol conformance test. Every core host must pass it.
//   node tests/conformance/run.mjs <core host executable> [extra host switches...]
// Needs a display on Linux (xvfb-run). Prints PASS/FAIL lines; exits 1 on failure.
// Checks that drive the page use the test hooks (test.evaluate) when the host
// reports the "test-hooks" capability, otherwise the DevTools endpoint when it
// reports "devtools"; with neither they are skipped. Every other check uses
// the protocol alone.
import { execFileSync, spawn } from 'node:child_process'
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

writeFileSync(join(content, 'data.js'), `window.particleData = 'from the content directory'`)
// Run by a foreign page, it tells the foreign server it ran.
writeFileSync(join(content, 'race.js'), `fetch('/ran')`)
// Framed by a foreign frame inside the particle page, it tries the top
// page's bridge, which it could reach as a particle://app document.
writeFileSync(join(content, 'sub', 'reach.html'), `<script>try { top.neutron.send('reached', location.search) } catch (e) {}</script>`)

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

// --- A foreign origin that must not get the bridge, and an allowed one.
const servers = []
// Every path the servers were asked for.
const hits = []
async function serve(routes) {
	const server = createServer((req, res) => {
		hits.push(req.url)
		const page = routes[req.url] ?? routes['*']
		res.setHeader('content-type', 'text/html')
		for (const [name, value] of Object.entries(page.headers ?? {})) res.setHeader(name, value)
		setTimeout(() => res.end(page.body), page.delay ?? 0)
	})
	await new Promise((r) => server.listen(0, '127.0.0.1', r))
	servers.push(server)
	return `http://127.0.0.1:${server.address().port}/`
}
const foreign = await serve({
	'*': { body: '<!doctype html><title>foreign</title>' },
	// Keeps asking for a particle script, to race a navigation to the particle.
	'/race': {
		body: `<!doctype html><title>race</title><script>
setInterval(() => { const s = document.createElement('script'); s.src = 'particle://app/race.js?' + Math.random(); document.head.appendChild(s) }, 5)
</script>`,
	},
	// Framed by the particle page: frames a particle document, with and
	// without a Referer.
	'/wrap': {
		body: `<!doctype html><title>wrap</title>
<script>top.postMessage('wrapped', '*')</script>
<iframe src="particle://app/sub/reach.html?referer"></iframe>
<iframe referrerpolicy="no-referrer" src="particle://app/sub/reach.html?no-referer"></iframe>`,
	},
	'/slow': { body: '<!doctype html><title>slow</title>', delay: 3000 },
	// Framed by the particle page: tries the native channels and tells the
	// parent what happened.
	'/forge': { body: `<!doctype html><title>forge</title><script>${forgeScript}.then((r) => parent.postMessage('forged:' + r, '*'))</script>` },
})
const allowed = await serve({
	'*': { body: '<!doctype html><title>allowed</title>' },
	// Served with an opaque origin, so it is not the allowed origin.
	'/sandboxed': { body: '<!doctype html><title>sandboxed</title>', headers: { 'content-security-policy': 'sandbox allow-scripts' } },
})
const allowedOrigin = allowed.slice(0, -1)
writeFileSync(
	join(content, 'links.html'),
	`<!doctype html><title>links</title><a href="${foreign}clicked" style="position: fixed; inset: 0">link</a>
<script>addEventListener('click', (e) => { if (e.isTrusted && e.shiftKey) neutron.send('seen', 1) }, true)</script>`,
)

const port = 9341
const hostArgs = ['--neutron-particle=dev.neutron.conformance', `--neutron-profile=${join(work, 'profile')}`, '--neutron-name=Conformance']
const host = startHost(
	hostExe,
	[...hostArgs, `--neutron-content=${content}`, `--neutron-allow-origin=${allowedOrigin}`, `--neutron-debug-port=${port}`, ...extra],
	{ debugPort: port },
)
const { request, waitEvent, invokeHandlers, messages } = host


// The application menu. With test hooks, reads the menu back as the host
// built it and chooses items as a click would.
async function appMenuChecks(windowId) {
	const setMenu = (menu) => request('menu.setApplicationMenu', { menu })
	const read = async () => (await request('test.appMenu')).result?.menu
	const hooks = host.caps().includes('test-hooks')
	const cmd = process.platform === 'darwin' ? 'cmd' : 'ctrl'
	const menu = [
		{ label: 'App', submenu: [{ role: 'about', label: 'About Conformance' }, { type: 'separator' }, { role: 'quit' }] },
		{
			label: 'File',
			submenu: [
				{ id: 'new', label: 'New & Open', accelerator: 'CmdOrCtrl+Shift+N' },
				{ id: 'reload', label: 'Reload', accelerator: 'F5' },
				{ id: 'off', label: 'Off', enabled: false },
				{ type: 'separator' },
				{ id: 'wrap', label: 'Wrap', type: 'checkbox', checked: true },
				{ label: 'More', submenu: [{ id: 'deep', label: 'Deep', accelerator: 'Alt+Plus' }, { id: 'bare', label: 'Bare', accelerator: '+' }, { id: 'plain', label: 'Plain', accelerator: '' }] },
				{ id: 'secret', label: 'Secret', accelerator: 'CmdOrCtrl+Shift+K', visible: false },
			],
		},
		// The separator would end the menu once the hidden item is left out.
		{ label: 'Edit', submenu: [{ role: 'copy' }, { role: 'paste', label: 'Paste Here', enabled: false }, { type: 'separator' }, { id: 'ghost', label: 'Ghost', visible: false }] },
		{ label: 'Gone', enabled: false, submenu: [{ id: 'x', label: 'X' }] },
	]
	report((await setMenu(menu)).result !== undefined, 'menu.setApplicationMenu accepts a menu')
	// [label, enabled, checked, key, modifiers, submenu]; '?' is not checked
	// (whether Copy is enabled depends on the page's selection).
	const shape = (items) => items.map((i) => (i.separator ? '-' : [i.label, i.enabled, i.checked, i.key, i.modifiers.join('+'), i.submenu ? shape(i.submenu) : null]))
	const quit = process.platform === 'win32' ? [/^Exit$/, true, false, '', '', null] : [/^Quit( Conformance)?$/, true, false, 'q', cmd, null]
	const expected = [
		// The about role is macOS-only, and so is naming quit after the app;
		// Windows calls it Exit, with no key.
		['App', true, false, '', '', process.platform === 'darwin' ? [['About Conformance', true, false, '', '', null], '-', quit] : [quit]],
		[
			'File', true, false, '', '',
			[
				['New & Open', true, false, 'n', [cmd, 'shift'].sort().join('+'), null],
				['Reload', true, false, 'f5', '', null],
				['Off', false, false, '', '', null],
				'-',
				['Wrap', true, true, '', '', null],
				['More', true, false, '', '', [['Deep', true, false, 'plus', 'alt', null], ['Bare', true, false, 'plus', '', null], ['Plain', true, false, '', '', null]]],
			],
		],
		['Edit', true, false, '', '', [['Copy', '?', false, 'c', cmd, null], ['Paste Here', false, false, 'v', cmd, null]]],
		// Items of a disabled submenu may report themselves disabled too.
		['Gone', false, false, '', '', [['X', '?', false, '', '', null]]],
	]
	// A list may go on past the expected items after a separator: macOS adds
	// its own section (AutoFill, Dictation, Emoji & Symbols) to an Edit menu.
	const matches = (a, e) =>
		e === '?' ||
		(e instanceof RegExp && typeof a === 'string' && e.test(a)) ||
		(Array.isArray(e)
			? Array.isArray(a) && (a.length === e.length || (a.length > e.length && a[e.length] === '-')) && e.every((x, i) => matches(a[i], x))
			: a === e)
	if (!hooks) return report(null, 'application menu contents', 'host has no test-hooks')

	const built = await read()
	report(matches(shape(built ?? []), expected), 'the application menu has the labels, states, roles, and accelerators given', JSON.stringify(shape(built ?? [])))
	if (process.env.NEUTRON_SCREENSHOT && process.platform === 'darwin') {
		await request('window.focus', { windowId })
		await sleep(1000)
		execFileSync('screencapture', ['-x', process.env.NEUTRON_SCREENSHOT])
	}

	for (const bad of [
		[{ id: 'top', label: 'Not a submenu' }],
		[{ label: 'File', submenu: [{ id: 'a', label: 'A', accelerator: 'Hyper+A' }] }],
		[{ label: 'File', submenu: [{ role: 'launchMissiles' }] }],
		[{ label: 'File', submenu: [{ label: 'no id' }] }],
	]) {
		const r = await setMenu(bad)
		report(r.error?.code === 'bad_params', 'a malformed application menu gets bad_params', `${JSON.stringify(bad)}: ${JSON.stringify(r.error)}`)
	}
	const kept = shape((await read()) ?? [])
	report(matches(kept, expected), 'a malformed application menu leaves the current one', JSON.stringify(kept))

	const click = (path) => request('test.clickAppMenu', { path })
	const clicked = (id) => waitEvent((m) => m.event === 'menu.clicked' && m.params.id === id, 5000).catch(() => null)
	await click([1, 0])
	const chosen = await clicked('new')
	report(chosen !== null && chosen.params.checked === undefined && [undefined, windowId].includes(chosen.params.windowId), 'choosing an item sends menu.clicked with its id', JSON.stringify(chosen?.params))
	await click([1, 4])
	const wrap = await clicked('wrap')
	const after = await read()
	report(wrap?.params.checked === false && after?.[1].submenu[4].checked === false, 'choosing a checkbox flips it and reports the new state', JSON.stringify(wrap?.params))
	await click([1, 2])
	report((await clicked('off')) === null, 'a disabled item sends nothing')
	// The hidden item is in the menu, not shown, and still chosen by its key.
	await click([1, 6])
	report((await clicked('secret')) !== null, 'a hidden item can still be chosen', 'test.clickAppMenu [1, 6]')

	report((await setMenu([])).result !== undefined, 'an empty application menu is accepted')
	const empty = shape((await read()) ?? [])
	report(
		process.platform !== 'darwin' || (empty.length === 1 && empty[0][5].some((i) => /^Quit/.test(i[0]))),
		'an empty application menu keeps Quit on macOS',
		JSON.stringify(empty),
	)
}

// Runs start, then waits for a webview.loaded of url that arrives after it.
async function loadedAfter(start, url, ms = 15000) {
	const seen = messages.length
	await start()
	for (const end = Date.now() + ms; Date.now() < end; await sleep(50))
		if (messages.slice(seen).some((m) => m.event === 'webview.loaded' && m.params.url === url)) return
	throw new Error(`${url} did not load`)
}

// Only window.create may open a window: not a modified click on a link,
// which asks the engine for a new window, and not a second launch on the
// same profile, which an engine allowing one instance per profile hands to
// the first. Lists the host's pages through its DevTools endpoint, or with
// test.pages; clicks through DevTools, or on X11 with xdotool.
async function windowChecks(windowId, cdp) {
	const pages = cdp
		? async () => (await (await fetch(`http://127.0.0.1:${port}/json/list`)).json()).filter((t) => t.type === 'page')
		: async () => (await request('test.pages')).result.pages.map((p) => ({ id: p.id, url: p.url ?? `window ${p.title}` }))
	// Pages the controller did not ask for. Closes them where DevTools can,
	// so that one failure does not fail the next check too.
	const known = new Set((await pages()).map((t) => t.id))
	async function strayPages() {
		const stray = (await pages()).filter((t) => !known.has(t.id))
		if (cdp) for (const t of stray) await fetch(`http://127.0.0.1:${port}/json/close/${t.id}`).catch(() => {})
		return stray.map((t) => t.url)
	}
	async function devtools(urlPrefix, commands) {
		const t = (await pages()).find((t) => t.url.startsWith(urlPrefix))
		if (!t) throw new Error(`no page at ${urlPrefix}`)
		const ws = new WebSocket(t.webSocketDebuggerUrl)
		await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)))
		let id = 0
		for (const [method, params] of commands) {
			const reply = new Promise((r) => (ws.onmessage = (m) => r(JSON.parse(m.data))))
			ws.send(JSON.stringify({ id: ++id, method, params }))
			await reply
		}
		ws.close()
	}
	// A real shift-click at (100, 100) in the window, or false if there is
	// no way to make one.
	async function shiftClick(url) {
		if (cdp) {
			const click = { x: 100, y: 100, button: 'left', clickCount: 1, modifiers: 8 }
			await devtools(url, [
				['Input.dispatchMouseEvent', { type: 'mousePressed', ...click }],
				['Input.dispatchMouseEvent', { type: 'mouseReleased', ...click }],
			])
			return true
		}
		if (process.platform !== 'linux' || !process.env.DISPLAY) return false
		try {
			const id = execFileSync('xdotool', ['search', '--sync', '--onlyvisible', '--name', '^Conformance$'], { timeout: 10000 }).toString().trim().split('\n')[0]
			execFileSync('xdotool', ['mousemove', '--window', id, '100', '100', 'keydown', 'shift', 'click', '1', 'keyup', 'shift'], { timeout: 10000 })
			return true
		} catch {
			return false
		}
	}

	const links = 'particle://app/links.html'
	await request('webview.navigate', { windowId, url: links })
	await waitEvent((m) => m.event === 'webview.loaded' && m.params.url === links)
	await sleep(500)
	const name = 'a modified click on a link opens no window of its own'
	if (!(await shiftClick(links))) {
		report(null, name, 'no DevTools endpoint and no xdotool to click with')
	} else {
		await sleep(1500)
		const clicked = await strayPages()
		// The page saw the click, so the check is not passing for nothing.
		const seen = messages.some((m) => m.event === 'ipc.message' && m.params.channel === 'seen')
		report(seen && clicked.length === 0, name, seen ? clicked.join(', ') : 'the click did not reach the page')
	}

	const second = spawn(hostExe, [...hostArgs, ...extra, `${foreign}relaunch`], { stdio: 'ignore' })
	await Promise.race([new Promise((r) => second.on('exit', r)), sleep(10000)])
	second.kill('SIGKILL')
	await sleep(1500)
	const relaunched = await strayPages()
	report(relaunched.length === 0, 'a second host on the same profile opens nothing in the first', relaunched.join(', '))
}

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

		invokeHandlers.set('big', () => 'received')
		const big = await evaluate(
			app,
			`Promise.race([neutron.invoke('big', 'A'.repeat(17 * 1024 * 1024)).then(() => 'resolved', () => 'rejected'), new Promise((r) => setTimeout(() => r('still pending'), 10000))])`,
		)
		report(
			big.value === 'rejected' && host.largestFrame() <= 16 * 1024 * 1024,
			'a payload over the frame limit is rejected, not sent',
			`invoke ${big.value ?? big.error}, largest frame ${host.largestFrame()} bytes`,
		)

		// Serializing can escape characters, so a request under the host's
		// cap may still make a frame over the limit, which would end the
		// particle; a host either sends it within the limit or refuses it.
		// DEL, LINE SEPARATOR, <, /, and a CJK character: escapes or UTF-8
		// can grow each of them when an engine serializes the message.
		for (const code of [0x7f, 0x2028, 0x3c, 0x2f, 0x4e00]) {
			const escaped = await evaluate(
				app,
				`Promise.race([neutron.invoke('big', String.fromCharCode(${code}).repeat(7 * 1024 * 1024)).then(() => 'resolved', () => 'rejected'), new Promise((r) => setTimeout(() => r('still pending'), 10000))])`,
			)
			const alive = (await request('no.such.method').catch(() => null))?.error?.code === 'unknown_method'
			report(
				alive && escaped.value !== 'still pending' && host.largestFrame() <= 16 * 1024 * 1024,
				`a payload of U+${code.toString(16).padStart(4, '0')} that grows when serialized is sent within the frame limit or refused`,
				`invoke ${escaped.value ?? escaped.error}, largest frame ${host.largestFrame()} bytes`,
			)
		}

		// Raw text nested 100000 deep, posted to the engine's native channel
		// without the bridge, must not crash the host.
		await evaluate(
			app,
			`(() => {
				const t = '['.repeat(100000)
				if (typeof window.neutronQuery === 'function') window.neutronQuery({ request: t, onSuccess() {}, onFailure() {} })
				const wk = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.neutron
				if (wk) Promise.resolve(wk.postMessage(t)).catch(() => {})
				if (window.chrome && window.chrome.webview) window.chrome.webview.postMessage(t)
				return 1
			})()`,
		)
		await sleep(2000)
		report((await request('no.such.method').catch(() => null))?.error?.code === 'unknown_method', 'text nested 100000 deep on the native channel does not crash the host')

		// Nesting within the limit is passed on, deeper is refused, and the
		// check takes time linear in the depth: the next invoke answers.
		invokeHandlers.set('deep', () => 'ok')
		const nested = (n) =>
			evaluate(app, `Promise.race([neutron.invoke('deep', Array.from({ length: ${n} }).reduce((v) => [v], 1)).then(() => 'resolved', () => 'rejected'), new Promise((r) => setTimeout(() => r('still pending'), 10000))])`)
		const [d60, d70] = [await nested(60), await nested(70)]
		const after = await evaluate(app, `neutron.invoke('add', { a: 1, b: 1 })`)
		report(
			d60.value === 'resolved' && d70.value === 'rejected' && after.value?.sum === 2,
			'a payload nested 60 deep is passed on and one nested 70 deep is refused',
			`60: ${d60.value ?? d60.error}, 70: ${d70.value ?? d70.error}, next invoke: ${JSON.stringify(after.value ?? after.error)}`,
		)

		// A foreign frame inside the particle page cannot forge bridge calls
		// through the engine's native channel.
		const stealsBefore = messages.filter((m) => m.params?.channel === 'steal').length
		const framedForge = await evaluate(
			app,
			`new Promise((resolve) => {
				addEventListener('message', (e) => { if (String(e.data).startsWith('forged:')) resolve(String(e.data)) })
				const f = document.createElement('iframe')
				f.src = ${JSON.stringify(foreign + 'forge')}
				document.body.appendChild(f)
				setTimeout(() => resolve('none'), 5000)
			})`,
		)
		await sleep(1000)
		const framedSteals = messages.filter((m) => m.params?.channel === 'steal').length - stealsBefore
		const forgeName = 'a foreign frame inside the particle page cannot forge bridge calls'
		if (framedForge.value === 'none' && framedSteals === 0) report(null, forgeName, 'the host loads no foreign frame in a particle page')
		else report(!String(framedForge.value).includes('allowed') && framedSteals === 0, forgeName, `${framedForge.value ?? framedForge.error}; reached the controller: ${framedSteals}`)

		// A foreign frame the particle page embeds must not get particle
		// documents, which could reach the top page's bridge.
		const wrapped = await evaluate(
			app,
			`new Promise((resolve) => {
				addEventListener('message', (e) => { if (e.data === 'wrapped') resolve('wrapped') })
				const f = document.createElement('iframe')
				f.src = ${JSON.stringify(foreign + 'wrap')}
				document.body.appendChild(f)
				setTimeout(() => resolve('none'), 5000)
			})`,
		)
		await sleep(2000)
		const reached = messages.filter((m) => m.event === 'ipc.message' && m.params.channel === 'reached').map((m) => m.params.payload)
		const reachName = 'a foreign frame in the particle page cannot frame a particle document that reaches the bridge'
		if (wrapped.value !== 'wrapped' && reached.length === 0) report(null, reachName, 'the host loads no foreign frame in a particle page')
		else report(reached.length === 0, reachName, reached.join(', '))

		// While a navigation away is pending, the particle page still loads
		// its own files.
		const slow = `${foreign}slow`
		const slowLoaded = loadedAfter(() => request('webview.navigate', { windowId, url: slow }), slow)
		await sleep(500)
		const during = await evaluate(app, `fetch('/sub/data.json').then((r) => r.status, () => 'error')`).catch((e) => ({ skipped: e.message }))
		if (during.skipped) report(null, 'the particle page loads its files while a navigation away is pending', `the driver cannot reach the page then: ${during.skipped}`)
		else report(during.value === 200, 'the particle page loads its files while a navigation away is pending', during.value ?? during.error)
		await slowLoaded

		// The page a navigation to the particle replaces cannot run the
		// particle's scripts while that navigation is pending.
		for (let i = 0; i < 4; i++) {
			await loadedAfter(() => request('webview.navigate', { windowId, url: `${foreign}race` }), `${foreign}race`)
			await sleep(300)
			await loadedAfter(() => request('webview.navigate', { windowId, url: app }), app)
		}
		await sleep(500)
		const ran = hits.filter((h) => h === '/ran').length
		report(ran === 0, 'a page being navigated to the particle cannot run its scripts', `${ran} runs over 4 navigations`)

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
		// The page's own frame proves that frame.html reports, so 'none'
		// below is not a pass by default. Whether it gets the bridge is up to
		// the host (WebKit hosts give it to the top frame only); the sandboxed
		// copy has an opaque origin, not particle://app, and must not.
		const own = await evaluate(app, frameReport('/sub/frame.html'))
		report(String(own.value).startsWith('frame:'), 'a frame of the particle page loads and reports', own.value)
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
		const read = await evaluate(foreign, `fetch('particle://app/sub/data.json').then((r) => r.text(), () => 'blocked')`)
		report(!String(read.value).includes('world'), 'a foreign page cannot read particle://app files', read.value ?? read.error)
		const script = await evaluate(
			foreign,
			`new Promise((resolve) => {
				const s = document.createElement('script')
				s.src = 'particle://app/data.js'
				s.onload = s.onerror = () => resolve(typeof window.particleData)
				document.head.appendChild(s)
				setTimeout(() => resolve(typeof window.particleData), 3000)
			})`,
		)
		report(script.value === 'undefined', 'a foreign page cannot run particle://app scripts', script.value)

		await request('webview.navigate', { windowId, url: allowed })
		await waitEvent((m) => m.event === 'webview.loaded' && m.params.url.startsWith(allowed))
		invokeHandlers.set('whoami', ({ origin }) => origin)
		const who = await evaluate(allowed, `window.neutron ? neutron.invoke('whoami') : 'no window.neutron'`)
		report(who.value === allowedOrigin, 'an allowed origin gets the bridge under its own origin', who.value)
		const boxedUrl = `${allowed}sandboxed`
		await request('webview.navigate', { windowId, url: boxedUrl })
		await waitEvent((m) => m.event === 'webview.loaded' && m.params.url === boxedUrl)
		const before = messages.filter((m) => m.params?.channel === 'steal').length
		const boxed = await evaluate(boxedUrl, `typeof window.neutron`)
		const boxedForged = await evaluate(boxedUrl, forgeScript)
		await sleep(1000)
		const boxedLeaked = messages.filter((m) => m.params?.channel === 'steal').length - before
		report(
			boxed.value === 'undefined' && !String(boxedForged.value).includes('allowed') && boxedLeaked === 0,
			'a sandboxed document from an allowed origin gets no bridge',
			`window.neutron: ${boxed.value ?? boxed.error}, forged call: ${boxedForged.value ?? boxedForged.error}; reached the controller: ${boxedLeaked}`,
		)
		// Nor does it receive what ipc.send pushes to the page, through any
		// name or channel it can listen on.
		await evaluate(
			boxedUrl,
			`window.got = []
			window.__neutronDeliver = (m) => got.push(m)
			if (window.chrome && window.chrome.webview) window.chrome.webview.addEventListener('message', (e) => got.push(e.data))
			1`,
		)
		await request('ipc.send', { windowId, channel: 'push', payload: { secret: 1 } })
		await sleep(1000)
		const got = await evaluate(boxedUrl, `JSON.stringify(window.got)`)
		report(got.value === '[]', 'a sandboxed document from an allowed origin receives no ipc.send', got.value ?? got.error)

		const listable = host.caps().includes('test-hooks') && (await request('test.pages')).result?.pages
		if (host.caps().includes('devtools') || listable) await windowChecks(windowId, host.caps().includes('devtools'))
		else report(null, 'modified clicks and relaunches open no windows', 'host can list its pages neither through DevTools nor with test.pages')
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
		const menu = [{ id: 'a', label: 'A' }, { type: 'separator' }, { id: 'b', label: 'B', type: 'checkbox' }, { label: 'Sub', submenu: [{ id: 'c', label: 'C' }] }, { id: 'd', label: 'D', enabled: false }]
		if (host.caps().includes('test-hooks')) {
			// test.choosePopup chooses an item of the open popup as a click would.
			const choose = async (path) => {
				const open = request('menu.popup', { windowId, menu, x: 30, y: 30 })
				await sleep(300)
				const hook = await request('test.choosePopup', { path })
				const answer = await Promise.race([open, sleep(5000).then(() => ({ timeout: true }))])
				return hook.error ? { error: hook.error.code } : (answer.result ?? answer)
			}
			const a = await choose([0])
			report(a.id === 'a' && a.checked === undefined, 'choosing a popup item answers with its id', JSON.stringify(a))
			const b = await choose([2])
			report(b.id === 'b' && b.checked === true, 'choosing a popup checkbox answers with its new state', JSON.stringify(b))
			const c = await choose([3, 0])
			report(c.id === 'c', 'an item in a popup submenu can be chosen', JSON.stringify(c))
			const d = await choose([4])
			report(d.id === undefined && !d.timeout, 'a disabled popup item answers as dismissed', JSON.stringify(d))
		}
		const first = request('menu.popup', { windowId, menu, x: 10, y: 10 })
		await sleep(500)
		openMenu = request('menu.popup', { windowId, menu, x: 20, y: 20 })
		const dismissed = await first
		report(dismissed.result && dismissed.result.id === undefined, 'a newer menu.popup dismisses the open one', JSON.stringify(dismissed))
	} else {
		report(null, 'menu.popup', 'host has no menu capability')
	}

	if (host.caps().includes('app-menu')) await appMenuChecks(windowId)
	else report(null, 'menu.setApplicationMenu', 'host has no app-menu capability')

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
	for (const s of servers) s.close()
	await sleep(500)
	rmSync(work, { recursive: true, force: true, maxRetries: 5 })
}
process.exit(failed ? 1 : 0)
