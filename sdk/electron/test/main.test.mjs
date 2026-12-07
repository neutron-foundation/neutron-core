// Runs Electron-style backends against a fake launcher and checks what they
// send. Run with: node --test sdk/electron/test/
import { test } from 'node:test'
import assert from 'node:assert/strict'
import path from 'node:path'
import vm from 'node:vm'
import { fileURLToPath } from 'node:url'
import { FakeLauncher } from './launcher.mjs'

const here = path.dirname(fileURLToPath(import.meta.url))
const fixtures = path.join(here, 'fixtures')
const shim = path.resolve(here, '..', 'index.cjs')

// Runs a webview.executeScript script the way a page would, with a fake
// window.neutron whose send() becomes an ipc.message back to the backend.
function runInFakePage(launcher, { windowId, script }) {
	const window = { neutron: { send: (channel, payload) => setImmediate(() => launcher.message(windowId, channel, JSON.parse(JSON.stringify(payload)))) } }
	window.window = window
	vm.runInNewContext(script, window)
	return {}
}

test('CommonJS main.js: app, BrowserWindow, ipcMain, dialog, shell, clipboard', async (t) => {
	const l = new FakeLauncher(path.join(fixtures, 'basic'), 'main.js')
	t.after(() => l.kill())
	l.answers['webview.executeScript'] = (params) => runInFakePage(l, params)

	await t.test("require('electron') resolves to the shim", async () => {
		assert.equal(await l.waitForLine('resolved '), `resolved ${shim}`)
		assert.equal(await l.waitForLine('isReady before '), 'isReady before false')
	})

	await t.test('unsupported APIs throw errors that name them', async () => {
		assert.match(await l.waitForLine('nativeImage threw '), /nativeImage\.createFromPath is not supported by Neutron yet/)
		assert.match(await l.waitForLine('app.dock threw '), /app\.dock is not supported by Neutron yet/)
	})

	await t.test('nothing happens before app.ready, whenReady resolves after it', async () => {
		await new Promise((r) => setTimeout(r, 200))
		assert.deepEqual(l.received.filter((m) => m.method), [])
		assert.ok(!l.lines().some((x) => x.startsWith('whenReady')))
		l.ready()
		assert.equal(await l.waitForLine('whenReady '), 'whenReady true name Test version 1.2.3 userData /data/test')
		assert.equal(await l.waitForLine('ready event'), 'ready event')
		assert.equal(await l.waitForLine('singleInstanceLock '), 'singleInstanceLock true')
	})

	await t.test('webPreferences that give pages Node, and preload, throw', async () => {
		assert.match(await l.waitForLine('nodeIntegration threw '), /webPreferences\.nodeIntegration: true is not allowed in Neutron/)
		assert.match(await l.waitForLine('contextIsolation threw '), /webPreferences\.contextIsolation: false is not allowed in Neutron/)
		assert.match(await l.waitForLine('preload threw '), /webPreferences\.preload is not supported by Neutron/)
		assert.equal(await l.waitForLine('fromId '), 'fromId true all 1')
	})

	let windowId
	await t.test("loadFile('index.html') creates a window at particle://app/index.html", async () => {
		const create = await l.waitForRequest('window.create')
		assert.deepEqual(create.params, { url: 'particle://app/index.html', show: true, width: 900, height: 640, title: 'Chat' })
		assert.equal(l.received.filter((m) => m.method === 'window.create').length, 1, 'the rejected windows created nothing')
		windowId = 100
		await new Promise((r) => setTimeout(r, 100))
		assert.ok(!l.lines().includes('loadFile resolved'), 'loadFile waits for the page to load')
		l.event('webview.loaded', { windowId, url: 'particle://app/index.html' })
		assert.equal(await l.waitForLine('did-finish-load '), 'did-finish-load particle://app/index.html')
		await l.waitForLine('loadFile resolved')
		const send = await l.waitForRequest('ipc.send')
		assert.deepEqual(send.params, { windowId, channel: 'hello', payload: ['a', 2] })
	})

	await t.test('ipcMain.handle unpacks multiple arguments', async () => {
		assert.deepEqual(await l.invoke(windowId, 'add', [2, 3]), { id: 1, result: { value: 5 } })
		assert.equal(await l.waitForLine('add sender '), 'add sender 1 origin particle://app')
		assert.deepEqual((await l.invoke(windowId, 'none', null)).result, { value: 0 })
		assert.deepEqual((await l.invoke(windowId, 'none', [1, 2, 3])).result, { value: 3 })
		// A page calling neutron.invoke directly sends one non-array argument.
		assert.deepEqual((await l.invoke(windowId, 'none', { a: 1 })).result, { value: 1 })
	})

	await t.test('a throwing handler gives an error response; removed handlers give no_handler', async () => {
		const boom = await l.invoke(windowId, 'boom', [])
		assert.equal(boom.result, undefined)
		assert.equal(boom.error.message, 'kaboom')
		assert.equal((await l.invoke(windowId, 'temporary', [])).error.code, 'no_handler')
		assert.equal((await l.invoke(windowId, 'never-registered', [])).error.code, 'no_handler')
	})

	await t.test('ipcMain.on with event.reply sends ipc.send to the sending window', async () => {
		l.message(windowId, 'ping', ['x', { y: 1 }])
		const pong = await l.waitFor((m) => m.method === 'ipc.send' && m.params.channel === 'pong')
		assert.deepEqual(pong.params, { windowId, channel: 'pong', payload: ['x', { y: 1 }] })
		l.message(windowId, 'broadcast', ['hi'])
		const news = await l.waitFor((m) => m.method === 'ipc.send' && m.params.channel === 'news')
		assert.deepEqual(news.params, { windowId, channel: 'news', payload: ['hi', 1] })
	})

	await t.test('ipcMain.once runs once, removeListener stops a listener', async () => {
		l.message(windowId, 'once', [1])
		l.message(windowId, 'once', [2])
		l.message(windowId, 'removed', [])
		await l.waitForLine('once 1')
		await new Promise((r) => setTimeout(r, 200))
		assert.deepEqual(l.lines().filter((x) => x.startsWith('once') || x.startsWith('removed')), ['once 1'])
	})

	await t.test('clipboard, dialog.showOpenDialog, shell.openExternal', async () => {
		assert.deepEqual((await l.invoke(windowId, 'clipboard', ['copied'])).result, { value: 'copied' })
		assert.equal(l.clipboard, 'copied')
		assert.deepEqual((await l.invoke(windowId, 'open', [])).result, { value: { canceled: false, filePaths: ['/home/u/a.txt', '/home/u/b.txt'] } })
		const dialog = await l.waitForRequest('dialog.openFile')
		assert.deepEqual(dialog.params, { windowId, multiple: true, directory: false, title: 'Pick' })
		l.dialogPaths = []
		assert.deepEqual((await l.invoke(windowId, 'open', [])).result, { value: { canceled: true, filePaths: [] } })
		assert.deepEqual((await l.invoke(windowId, 'external', ['https://example.com'])).result, { value: null })
		const denied = await l.invoke(windowId, 'external', ['file:///etc/passwd'])
		assert.match(denied.error.message, /not allowed/)
	})

	await t.test('webContents.executeJavaScript returns the value computed in the page', async () => {
		assert.deepEqual((await l.invoke(windowId, 'exec', ['[1 + 1, "two"]'])).result, { value: [2, 'two'] })
		assert.deepEqual((await l.invoke(windowId, 'exec', ['Promise.resolve({ ok: true })'])).result, { value: { ok: true } })
		assert.equal((await l.invoke(windowId, 'exec', ['throw new Error("in page")'])).error.message, 'in page')
	})

	await t.test('a page cannot forge an executeJavaScript result', { timeout: 3000 }, async () => {
		const scripts = []
		l.answers['webview.executeScript'] = (params) => {
			scripts.push(params)
			return {}
		}
		const result = l.invoke(windowId, 'exec', ['"real"'])
		while (scripts.length === 0) await new Promise((r) => setTimeout(r, 10))
		const token = /token: ("[^"]+")/.exec(scripts[0].script)[1]
		// A guessed token, and the right token from another origin in the window.
		l.message(windowId, 'neutron-electron:exec-result', { token: 1, value: 'forged' })
		l.message(windowId, 'neutron-electron:exec-result', { token: JSON.parse(token), value: 'forged' }, 'https://chat.example.com')
		await new Promise((r) => setTimeout(r, 100))
		runInFakePage(l, scripts[0])
		assert.deepEqual((await result).result, { value: 'real' })
		l.answers['webview.executeScript'] = (params) => runInFakePage(l, params)
	})

	await t.test('senderFrame.url is the loaded page only when its origin sent the message', async () => {
		assert.deepEqual((await l.invoke(windowId, 'whoami', [])).result.value, { origin: 'particle://app', url: 'particle://app/index.html' })
		assert.deepEqual((await l.invoke(windowId, 'whoami', [], 'https://chat.example.com')).result.value, { origin: 'https://chat.example.com', url: 'https://chat.example.com/' })
	})

	await t.test('security guards, unknown setters, and unknown exports throw instead of being ignored', async () => {
		const out = (await l.invoke(windowId, 'probe', [])).result.value
		for (const [name, message] of Object.entries(out)) assert.notEqual(message, 'no throw', name)
		assert.match(out.guardEvent, /'will-navigate' is not supported/)
		assert.match(out.setUnknown, /setting BrowserWindow\.fullScreen is not supported/)
		assert.match(out.truthyNode, /nodeIntegration: true is not allowed/)
		assert.match(out.unknownExport, /electron\.remote is not supported/)
	})

	await t.test('loadURL refuses schemes other than particle, https, http, and file', { timeout: 3000 }, async () => {
		for (const url of ['javascript:alert(1)', 'data:text/html,hi', 'not a url']) {
			const response = await l.invoke(windowId, 'load', [url])
			assert.ok(response.error, `${url} was refused`)
		}
		assert.equal(l.received.filter((m) => m.method === 'window.navigate').length, 0)
	})

	await t.test('setTitle, getTitle, focus', async () => {
		assert.deepEqual((await l.invoke(windowId, 'title', ['Chat (3)'])).result, { value: 'Chat (3)' })
		assert.deepEqual((await l.waitForRequest('window.setTitle')).params, { windowId, title: 'Chat (3)' })
		await l.invoke(windowId, 'focus', [])
		assert.deepEqual((await l.waitForRequest('window.focus')).params, { windowId })
	})

	await t.test("window.closed emits 'closed' and 'window-all-closed'; a listener means no quit", async () => {
		l.event('window.closed', { windowId })
		await l.waitForLine('closed 1')
		await l.waitForLine('window-all-closed')
		await new Promise((r) => setTimeout(r, 200))
		assert.equal(l.quitRequested, false)
		assert.ok(!l.lines().includes('before-quit'))
		assert.equal(l.child.exitCode, null, 'the backend keeps running')
	})

	await t.test('console.log and stdout writes do not corrupt the protocol stream', async () => {
		assert.deepEqual(l.garbage, [])
		assert.match(l.stderr, /console\.log output must not reach the protocol stream/)
		assert.match(l.stderr, /neither must a direct stdout write/)
		for (const m of l.received) assert.ok(m.method || 'id' in m, `well-formed message ${JSON.stringify(m)}`)
	})
})

test('Menu.popup and Tray map onto menu.popup and tray.set', async (t) => {
	const l = new FakeLauncher(path.join(fixtures, 'menus'), 'main.js', { info: { capabilities: ['window', 'webview', 'ipc', 'menu'] } })
	t.after(() => l.kill())
	const choices = [
		(menu) => ({ id: menu[0].id }),
		(menu) => ({ id: menu[2].id, checked: true }),
		(menu) => ({ id: menu[3].submenu[0].id }),
		() => ({}),
	]
	const popups = []
	l.answers['menu.popup'] = (params) => {
		popups.push(params)
		return choices[popups.length - 1](params.menu)
	}

	assert.equal(await l.waitForLine('applicationMenu '), 'applicationMenu null')
	l.ready()
	await l.waitForRequest('window.create')
	l.event('webview.loaded', { windowId: 100, url: 'particle://app/index.html' })

	await t.test('Menu.popup sends the menu in wire format and runs the chosen item', async () => {
		assert.equal(await l.waitForLine('getMenuItemById '), 'getMenuItemById Wrap')
		assert.equal(await l.waitForLine('popups done '), 'popups done wrap true')
		assert.equal(popups.length, 4)
		const { windowId, x, y, menu } = popups[0]
		assert.deepEqual({ windowId, x, y }, { windowId: 100, x: 10, y: 20 })
		// Wire ids are private; check the shape around them.
		const ids = []
		const strip = (items) => items.map(({ id, submenu, ...rest }) => (id !== undefined && ids.push(id), submenu ? { ...rest, submenu: strip(submenu) } : rest))
		assert.deepEqual(strip(menu), [
			{ label: 'Copy', enabled: true },
			{ type: 'separator' },
			{ label: 'Wrap', enabled: true, type: 'checkbox', checked: false },
			// The unsupported role item is left out; the hidden item too.
			{ label: 'More', enabled: true, submenu: [{ label: 'Deep', enabled: true }] },
			{ label: 'Off', enabled: false },
		])
		assert.equal(new Set(ids).size, 4)
		assert.ok(!ids.includes('copy') && !ids.includes('wrap'), 'Electron ids are not sent')
		// The second popup shows the checkbox state the first click left.
		assert.equal(popups[3].menu[2].checked, true)
		assert.deepEqual(
			l.lines().filter((x) => /^(click|wrap|deep|menu-will-show)/.test(x)),
			['menu-will-show', 'click copy window true accelerator false', 'menu-will-show', 'wrap true', 'menu-will-show', 'deep', 'menu-will-show'],
		)
		assert.match(l.stderr, /MenuItem role 'toggleDevTools' is not supported by Neutron yet; the item is left out/)
	})

	await t.test('unsupported menu and tray uses throw', async () => {
		assert.match(await l.waitForLine('closePopup '), /Menu\.closePopup is not supported by Neutron yet/)
		assert.equal(await l.waitForLine('radio '), 'radio no throw')
		assert.match(await l.waitForLine('outside icon '), /must be a PNG inside the particle directory/)
		assert.match(await l.waitForLine('nativeImage icon '), /Tray with a nativeImage is not supported by Neutron yet/)
		assert.match(await l.waitForLine('second tray '), /a second Tray is not supported/)
		assert.match(await l.waitForLine('unknown member '), /Tray\.setPressedImage is not supported by Neutron yet/)
	})

	await t.test('Tray sends tray.set and runs menu clicks and click listeners', async () => {
		await l.waitForLine('tray ready')
		const { params: last } = await l.waitFor((m) => m.method === 'tray.set' && m.params.menu.length > 0)
		const sets = l.received.filter((m) => m.method === 'tray.set').map((m) => m.params)
		assert.deepEqual(sets[0], { icon: 'icons/tray.png', tooltip: '', menu: [] })
		assert.equal(last.tooltip, 'Chat')
		assert.deepEqual(last.menu.map(({ label }) => label), ['Open', 'Quit'])
		l.event('tray.menuClicked', { id: last.menu[0].id })
		assert.equal(await l.waitForLine('open window '), 'open window undefined')
		l.event('tray.clicked')
		assert.equal(await l.waitForLine('destroyed '), 'destroyed true')
		await l.waitForRequest('tray.remove')
		// Events after destroy reach nothing.
		l.event('tray.menuClicked', { id: last.menu[0].id })
		await new Promise((r) => setTimeout(r, 100))
		assert.equal(l.lines().filter((x) => x.startsWith('open window')).length, 1)
	})
})

// The appmenu fixture, standing in for an OS (FIXTURE_PLATFORM).
function appMenuFixture(platform, { noMenu = false } = {}) {
	process.env.FIXTURE_PLATFORM = platform
	if (noMenu) process.env.FIXTURE_NO_MENU = '1'
	try {
		return new FakeLauncher(path.join(fixtures, 'appmenu'), 'main.js', { info: { name: 'Chat', capabilities: ['window', 'webview', 'ipc', 'app-menu'] } })
	} finally {
		delete process.env.FIXTURE_PLATFORM
		delete process.env.FIXTURE_NO_MENU
	}
}

test('Menu.setApplicationMenu maps onto menu.setApplicationMenu', async (t) => {
	const l = appMenuFixture('darwin')
	t.after(() => l.kill())
	await new Promise((r) => setTimeout(r, 200))
	assert.equal(l.received.filter((m) => m.method).length, 0, 'a menu set before ready waits for it')
	l.ready()
	const { params } = await l.waitForRequest('menu.setApplicationMenu')
	const ids = []
	const strip = (items) => items.map(({ id, submenu, ...rest }) => (id !== undefined && ids.push(id), submenu ? { ...rest, submenu: strip(submenu) } : rest))
	assert.deepEqual(strip(params.menu), [
		{
			label: 'Chat',
			enabled: true,
			submenu: [
				{ role: 'about', enabled: true, label: 'About Chat' },
				{ type: 'separator' },
				{ role: 'hide', enabled: true, label: 'Hide Chat' },
				{ role: 'hideOthers', enabled: true },
				{ role: 'unhide', enabled: true },
				{ type: 'separator' },
				// quit is the shim's own item, so app.quit() runs and emits its events.
				{ label: 'Quit Chat', enabled: true, accelerator: 'CmdOrCtrl+Q' },
			],
		},
		{
			label: 'File',
			enabled: true,
			submenu: [
				{ label: 'New Chat', enabled: true, accelerator: 'CmdOrCtrl+N' },
				{ label: 'Mute', enabled: true, type: 'checkbox', checked: true },
				// toggleDevTools is left out; a role with its own label and accelerator keeps them.
				{ label: 'Quit Now', enabled: true, accelerator: 'Ctrl+Q' },
				// A hidden item stays, hidden, so its accelerator works; a hidden submenu goes.
				{ label: 'Secret', enabled: true, visible: false, accelerator: 'CmdOrCtrl+Shift+K' },
				// Spaces go; `++` is the plus key; keys the core does not know, and null, are left out.
				{ label: 'Spaced', enabled: true, accelerator: 'Cmd+Shift+S' },
				{ label: 'Zoom In', enabled: true, accelerator: 'CmdOrCtrl+Plus' },
				{ label: 'Numpad', enabled: true },
				{ label: 'None', enabled: true },
				// Only printable ASCII keys go out; & mnemonics are taken out; doubled separators fold.
				{ label: 'Accent', enabled: true },
				{ label: 'Ask', enabled: true, accelerator: 'CmdOrCtrl+?' },
				{ type: 'separator' },
				{ label: 'Off Now', enabled: true },
			],
		},
		{
			label: 'Edit',
			enabled: true,
			submenu: ['undo', 'redo', null, 'cut', 'copy', 'paste', 'pasteAndMatchStyle', 'delete', 'selectAll'].map((role) => (role ? { role, enabled: true } : { type: 'separator' })),
		},
		{ label: 'Help', enabled: true, submenu: [{ label: 'Docs', enabled: true }] },
	])
	assert.equal(ids.length, 13)
	assert.match(l.stderr, /MenuItem accelerator 'numadd' on 'Numpad' is not supported by Neutron/)
	assert.doesNotMatch(l.stderr, /accelerator 'null'/)
	assert.match(l.stderr, /MenuItem role 'toggleDevTools' is not supported by Neutron yet/)
	assert.match(l.stderr, /top-level items that are not submenus are left out/)

	await l.waitForRequest('window.create')
	l.event('webview.loaded', { windowId: 100, url: 'particle://app/index.html' })
	await l.waitForLine('loaded')
	const [newChat, mute] = params.menu[1].submenu
	l.event('menu.clicked', { id: newChat.id, windowId: 100 })
	assert.equal(await l.waitForLine('new window '), 'new window true')
	l.event('menu.clicked', { id: mute.id, checked: false })
	assert.equal(await l.waitForLine('mute '), 'mute false')

	// A menu the core refuses leaves the one on screen working.
	l.answers['menu.setApplicationMenu'] = () => {
		throw { code: 'bad_params', message: 'refused' }
	}
	l.message(100, 'replace')
	await l.waitFor((m) => m.method === 'menu.setApplicationMenu' && m.params.menu[0].label === 'Other')
	await new Promise((r) => setTimeout(r, 100))
	l.event('menu.clicked', { id: newChat.id, windowId: 100 })
	await new Promise((r) => setTimeout(r, 100))
	assert.equal(l.lines().filter((x) => x.startsWith('new window')).length, 2)

	const [, , quitNow, secret] = params.menu[1].submenu
	l.event('menu.clicked', { id: secret.id })
	await l.waitForLine('secret')

	// An item disabled after the menu was sent no longer runs.
	const off = params.menu[1].submenu.at(-1)
	l.message(100, 'disable')
	await new Promise((r) => setTimeout(r, 100))
	l.event('menu.clicked', { id: off.id })
	await new Promise((r) => setTimeout(r, 100))
	assert.ok(!l.lines().includes('off ran'))

	// On macOS, null leaves the menu bar as it is.
	const sets = () => l.received.filter((m) => m.method === 'menu.setApplicationMenu').length
	const before = sets()
	l.message(100, 'clear')
	await new Promise((r) => setTimeout(r, 200))
	assert.equal(sets(), before)

	// Quit goes through app.quit(): its events, not the item's click.
	l.event('menu.clicked', { id: quitNow.id })
	await l.waitForRequest('app.quit')
	assert.deepEqual(l.lines().filter((x) => /quit/.test(x)), ['before-quit', 'will-quit'])
})

test('Menu.setApplicationMenu on Windows: Exit has no key, and null removes the bar', async (t) => {
	const l = appMenuFixture('win32')
	t.after(() => l.kill())
	l.ready()
	const { params } = await l.waitForRequest('menu.setApplicationMenu')
	const quit = params.menu[0].submenu.find((i) => i.label === 'Exit')
	assert.deepEqual([quit?.label, quit?.accelerator], ['Exit', undefined])
	// Off macOS a hidden submenu's items keep their accelerators, hidden in the first submenu.
	const reload = params.menu[0].submenu.find((i) => i.label === 'Reload')
	assert.deepEqual([reload?.visible, reload?.accelerator], [false, 'F5'])
	assert.ok(!params.menu.some((m) => m.label === 'Dev'))
	// Electron's Edit menu off macOS.
	assert.deepEqual(
		params.menu.find((m) => m.label === 'Edit').submenu.map((i) => i.role ?? i.type),
		['undo', 'redo', 'separator', 'cut', 'copy', 'paste', 'delete', 'separator', 'selectAll'],
	)
	l.event('menu.clicked', { id: reload.id })
	await l.waitForLine('reload')
	await l.waitForRequest('window.create')
	l.message(100, 'clear')
	const cleared = await l.waitFor((m) => m.method === 'menu.setApplicationMenu' && m.params.menu.length === 0)
	assert.deepEqual(cleared.params.menu, [])
})

test("Without Menu.setApplicationMenu, Electron's default menu shows; its quit and close run through the shim", async (t) => {
	const l = appMenuFixture('darwin', { noMenu: true })
	t.after(() => l.kill())
	l.ready()
	const { params } = await l.waitForRequest('menu.setApplicationMenu')
	assert.deepEqual(params.menu.map((m) => m.label), ['Chat', 'File', 'Edit', 'View', 'Window'])
	const close = params.menu[1].submenu[0]
	assert.deepEqual([close.label, close.accelerator, close.role], ['Close Window', 'CmdOrCtrl+W', undefined])
	await l.waitForRequest('window.create')
	l.event('webview.loaded', { windowId: 100, url: 'particle://app/index.html' })
	await l.waitForLine('loaded')
	l.event('menu.clicked', { id: close.id, windowId: 100 })
	await l.waitForRequest('window.close')
})

test('Menu.setApplicationMenu on a core without app-menu warns and sends nothing', async (t) => {
	const l = new FakeLauncher(path.join(fixtures, 'appmenu'), 'main.js')
	t.after(() => l.kill())
	l.ready()
	await l.waitForRequest('window.create')
	assert.match(l.stderr, /the chromium core has no application menu bar; the menu is not shown/)
	assert.ok(!l.received.some((m) => m.method === 'menu.setApplicationMenu'))
})

test("ES module main: import from 'electron', loadFile with query and hash, default quit", async (t) => {
	const l = new FakeLauncher(path.join(fixtures, 'esm'), 'main.mjs')
	t.after(() => l.kill())
	l.ready()
	const create = await l.waitForRequest('window.create')
	// Absolute path inside the manifest's "content": "web" directory.
	assert.deepEqual(create.params, { url: 'particle://app/deep/page.html?a=1+2#top', show: false })
	l.event('webview.loaded', { windowId: 100, url: create.params.url })
	await l.waitForLine('loaded')
	l.event('window.closed', { windowId: 100 })
	await l.waitForLine('closed')
	await l.waitForLine('before-quit')
	await l.waitForRequest('app.quit')
	const { code } = await l.exited
	assert.equal(code, 0)
	assert.ok(l.lines().includes('quit'), "app 'quit' fired when the launcher ended stdin")
	assert.deepEqual(l.garbage, [])
})

test('events in the same read as the window.create reply reach the new window', async (t) => {
	const l = new FakeLauncher(path.join(fixtures, 'race'), 'main.js')
	t.after(() => l.kill())
	l.answers['window.create'] = (params) => {
		// Cork so the reply below and both events leave in one write.
		l.child.stdin.cork()
		process.nextTick(() => {
			l.event('webview.loaded', { windowId: 7, url: params.url })
			l.event('window.closed', { windowId: 7 })
			l.child.stdin.uncork()
		})
		return { windowId: 7 }
	}
	l.ready()
	for (const line of ['ready-to-show', 'loadFile resolved', 'closed', 'window-all-closed']) assert.equal(await l.waitForLine(line), line)
	assert.deepEqual(l.garbage, [])
})

test("app.updateReady: without an 'update-ready' listener the app asks the user to restart", async (t) => {
	for (const listen of [false, true]) {
		const l = new FakeLauncher(path.join(fixtures, 'update'), 'main.mjs', { env: listen ? { LISTEN: '1' } : {} })
		t.after(() => l.kill())
		l.ready()
		// Sent before the backend's listener is attached, as the launcher may.
		l.event('app.updateReady', { version: '2.0.0' })
		if (listen) {
			assert.equal(await l.waitForLine('update-ready '), 'update-ready 2.0.0')
			assert.ok(!l.received.some((m) => m.method === 'app.promptRestart'))
		} else {
			await l.waitFor((m) => m.method === 'app.promptRestart')
		}
	}
})

test('autoUpdater maps onto app.updateReady and app.restart', async (t) => {
	// Without autoUpdater listeners, Neutron's restart prompt is used.
	const plain = new FakeLauncher(path.join(fixtures, 'autoupdate'), 'main.js')
	t.after(() => plain.kill())
	plain.ready()
	await plain.waitForLine('ready')
	plain.event('app.updateReady', { version: '2.0.0' })
	await plain.waitFor((m) => m.method === 'app.promptRestart')

	const l = new FakeLauncher(path.join(fixtures, 'autoupdate'), 'main.js', { env: { USE_UPDATER: '1' } })
	t.after(() => l.kill())
	l.ready()
	// quitAndInstall before an update is an error; a check finds nothing.
	assert.equal(await l.waitForLine('error '), "error No update available, can't quit and install")
	assert.equal(await l.waitForLine('update-not-available'), 'update-not-available')
	l.event('app.updateReady', { version: '2.0.0' })
	assert.equal(await l.waitForLine('update-downloaded '), 'update-downloaded 2.0.0')
	await l.waitFor((m) => m.method === 'app.restart')
	assert.ok(!l.received.some((m) => m.method === 'app.promptRestart'))
	assert.ok(l.stderr.indexOf('fixture: update-available') < l.stderr.indexOf('fixture: update-downloaded'))
	assert.ok(l.stderr.indexOf('fixture: before-quit-for-update') < l.stderr.indexOf('fixture: before-quit\n'))
	assert.match(l.stderr, /setFeedURL\(\) is ignored/)
})
