// Core protocol conformance test. Every core host must pass it.
//   node tests/conformance/run.mjs <core host executable> [extra host switches...]
// Needs a display on Linux (xvfb-run). Prints PASS/FAIL lines; exits 1 on failure.
// Checks that drive the page use the test hooks (test.evaluate) when the host
// reports the "test-hooks" capability, otherwise the DevTools endpoint when it
// reports "devtools"; with neither they are skipped. Every other check uses
// the protocol alone.
import { execFileSync } from 'node:child_process'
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
		'--neutron-name=Conformance',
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
	server.close()
	await sleep(500)
	rmSync(work, { recursive: true, force: true, maxRetries: 5 })
}
process.exit(failed ? 1 : 0)
