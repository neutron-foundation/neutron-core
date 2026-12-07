'use strict'
// Electron main-process compatibility layer for Neutron backends, built on
// @neutron/api. sdk/js/register.mjs maps require('electron') and
// import 'electron' to this file. See docs/electron.md for what is covered.
//
// Rules this file follows:
// - Electron APIs Neutron cannot provide throw an Error naming the API, both
//   for whole modules (Menu, Tray, ...) and for missing members of supported
//   objects (app.dock, win.maximize, ...). Constructor and dialog options with
//   no Neutron equivalent are ignored with a one-time warning on stderr.
// - Pages never get Node.js: options that would give it to them throw.
// - IPC wire encoding: the payload is the array of Electron arguments, in
//   both directions. See unpack().
const { randomUUID } = require('node:crypto')
const { EventEmitter } = require('node:events')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const { fileURLToPath } = require('node:url')
const api = require('../js/index.mjs')

const EXEC_CHANNEL = 'neutron-electron:exec-result'
// Property names that generic code probes for (promise resolution, JSON,
// inspection, test matchers); reading them must not throw.
const PROBES = new Set(['then', 'toJSON', 'inspect', 'asymmetricMatch', '$$typeof', 'nodeType', '__esModule'])

const appDir = process.cwd()
const contentDir = readContentDir()
let readyInfo = null
let quitting = false

function readContentDir() {
	// The launcher starts the backend in the particle directory; particle.json
	// names the directory served as particle://app/ (default "app").
	let content = 'app'
	try {
		const manifest = JSON.parse(fs.readFileSync(path.join(appDir, 'particle.json'), 'utf8'))
		if (typeof manifest.content === 'string') content = manifest.content
	} catch {}
	return path.resolve(appDir, content)
}

function notSupported(name, detail) {
	const e = new Error(`${name} is not supported by Neutron yet${detail ? `: ${detail}` : ''} (see docs/electron.md)`)
	e.code = 'ERR_NEUTRON_UNSUPPORTED'
	return e
}

const warned = new Set()
function warn(message) {
	if (warned.has(message)) return
	warned.add(message)
	process.stderr.write(`neutron electron: ${message}\n`)
}

function report(e) {
	process.stderr.write(`neutron electron: ${e instanceof Error ? e.stack : e}\n`)
}

// Wraps a supported object so that reading a member it does not have throws
// a clear "not supported" error instead of returning undefined.
function strict(target, name) {
	return new Proxy(target, {
		get(t, prop, receiver) {
			if (typeof prop === 'symbol' || prop in t || PROBES.has(prop)) return Reflect.get(t, prop, receiver)
			throw notSupported(`${name}.${prop}`)
		},
		// Electron properties such as win.fullScreen or app.badgeCount have
		// effects; storing them silently would pretend they worked.
		set(t, prop, value, receiver) {
			if (typeof prop === 'symbol' || prop in t) return Reflect.set(t, prop, value, receiver)
			throw notSupported(`setting ${name}.${prop}`)
		},
	})
}

// Stands in for an Electron module Neutron does not have. Destructuring it
// works, so `const { app, Menu } = require('electron')` loads; any use throws.
function unsupportedModule(name, detail) {
	const fail = () => {
		throw notSupported(name, detail)
	}
	return new Proxy(function () {}, {
		get(t, prop) {
			if (typeof prop === 'symbol' || PROBES.has(prop)) return undefined
			throw notSupported(`${name}.${prop}`, detail)
		},
		apply: fail,
		construct: fail,
	})
}

function makeEvent(onPrevent) {
	return {
		defaultPrevented: false,
		preventDefault() {
			this.defaultPrevented = true
			onPrevent?.()
		},
	}
}

// The IPC payload is the Electron argument array. A payload that is not an
// array (a page calling neutron.invoke directly) is one argument; null or a
// missing payload is no arguments.
function unpack(payload) {
	return Array.isArray(payload) ? payload : payload == null ? [] : [payload]
}

// JSON turns undefined into null. Dropping trailing undefined arguments keeps
// the receiver's default parameters working; one in the middle arrives as null.
function pack(args) {
	let n = args.length
	while (n > 0 && args[n - 1] === undefined) n--
	return args.slice(0, n)
}

// An EventEmitter that warns once when a listener is added for an event
// Neutron never emits, since Electron apps register platform events
// unconditionally and throwing would stop them from loading.
//
// Events that apps use as security guards (blocking navigation, rejecting
// certificates, answering logins) throw instead: an app that relies on them
// must not run believing it is protected.
const GUARD_EVENTS = new Set([
	'will-navigate',
	'will-frame-navigate',
	'will-redirect',
	'web-contents-created',
	'certificate-error',
	'select-client-certificate',
	'login',
])
class Emitter extends EventEmitter {
	constructor(label, events) {
		super()
		this._label = label
		this._supportedEvents = new Set([...events, 'newListener', 'removeListener', 'error'])
	}
}
for (const m of ['on', 'addListener', 'once', 'prependListener', 'prependOnceListener']) {
	Emitter.prototype[m] = function (event, listener) {
		if (typeof event === 'string' && GUARD_EVENTS.has(event))
			throw notSupported(`${this._label} event '${event}'`, 'Neutron never emits it, so a listener would not guard anything; restrict pages with the manifest instead')
		if (typeof event === 'string' && !this._supportedEvents.has(event))
			warn(`${this._label} event '${event}' is never emitted by Neutron yet; its listeners will not run`)
		return EventEmitter.prototype[m].call(this, event, listener)
	}
}

// ---- app -------------------------------------------------------------------

// The launcher passes the app's identity in the environment, so these work
// before 'ready' as in Electron. readyInfo is the fallback for older launchers.
const envInfo = {
	name: process.env.NEUTRON_APP_NAME,
	version: process.env.NEUTRON_APP_VERSION,
	dataDir: process.env.NEUTRON_APP_DATA_DIR,
}
function appInfo(name, key) {
	const value = envInfo[key] ?? readyInfo?.[key]
	if (value === undefined) throw new Error(`${name} is only available after the app is ready in Neutron; call it after app.whenReady()`)
	return value
}

class App extends Emitter {
	constructor() {
		super('app', ['ready', 'window-all-closed', 'before-quit', 'will-quit', 'quit'])
	}
	whenReady() {
		return whenReady
	}
	isReady() {
		return readyInfo !== null
	}
	get name() {
		return this.getName()
	}
	getName() {
		return appInfo('app.getName()', 'name')
	}
	getVersion() {
		return appInfo('app.getVersion()', 'version')
	}
	getAppPath() {
		return appDir
	}
	getPath(name) {
		switch (name) {
			case 'userData':
			case 'sessionData':
				return appInfo(`app.getPath('${name}')`, 'dataDir')
			case 'temp':
				return os.tmpdir()
			case 'home':
				return os.homedir()
			default:
				throw notSupported(`app.getPath('${name}')`, "supported names are 'userData', 'sessionData', 'temp', and 'home'")
		}
	}
	quit() {
		if (quitting) return
		const before = makeEvent()
		this.emit('before-quit', before)
		if (before.defaultPrevented) return
		const will = makeEvent()
		this.emit('will-quit', will)
		if (will.defaultPrevented) return
		quitting = true
		api.app.quit().catch(report)
	}
	exit(code = 0) {
		process.exit(code)
	}
	// Stubs: Neutron has no single-instance lock yet, so every instance gets
	// the lock and 'second-instance' never fires.
	requestSingleInstanceLock() {
		warn('app.requestSingleInstanceLock() always succeeds in Neutron; a second launch starts a second instance')
		return true
	}
	hasSingleInstanceLock() {
		return true
	}
	releaseSingleInstanceLock() {}
}

const app = strict(new App(), 'app')

const whenReady = api.app.ready().then((info) => {
	readyInfo = info
	// A menu set before ready, as some apps do at load time, or Electron's
	// default one.
	if (!applicationMenuSet) applicationMenu = Menu.buildFromTemplate(DEFAULT_MENU)
	if (applicationMenu) sendApplicationMenu()
	try {
		app.emit('ready', makeEvent(), {})
	} catch (e) {
		// Like any listener error, but without rejecting whenReady() for others.
		process.nextTick(() => {
			throw e
		})
	}
})

api.app.on('window-all-closed', () => {
	if (app.listenerCount('window-all-closed') === 0) return app.quit()
	app.emit('window-all-closed')
	// The usual handler skips app.quit() on macOS and waits for 'activate'
	// from the dock, which Neutron never emits; without this the particle
	// would keep running with no window to bring back.
	if (process.platform === 'darwin' && !quitting && allWindows.size === 0) {
		warn("quitting after 'window-all-closed' on macOS: Neutron has no dock 'activate' event yet")
		app.quit()
	}
})
api.app.on('quit', () => app.emit('quit', makeEvent(), 0))

// ---- BrowserWindow ---------------------------------------------------------

let nextWindowId = 1
const allWindows = new Map() // BrowserWindow.id -> window
const byNativeId = new Map() // protocol windowId -> window

const WINDOW_OPTIONS = new Set(['width', 'height', 'title', 'show', 'webPreferences'])
const PAGE_NODE = 'Neutron pages never get Node.js or a weakened sandbox; move that code to the backend and call it over IPC'

// Options are checked for truthiness, as Electron reads them: `nodeIntegration:
// 1` enables Node there, so it must be refused here too.
function checkWebPreferences(prefs) {
	prefs ??= {}
	const deny = (option) => {
		throw new Error(`webPreferences.${option} is not allowed in Neutron: ${PAGE_NODE} (see docs/electron.md)`)
	}
	const off = (key) => key in prefs && prefs[key] !== undefined && !prefs[key]
	for (const key of ['nodeIntegration', 'nodeIntegrationInWorker', 'nodeIntegrationInSubFrames', 'allowRunningInsecureContent', 'enableRemoteModule'])
		if (prefs[key]) deny(`${key}: true`)
	for (const key of ['contextIsolation', 'sandbox', 'webSecurity']) if (off(key)) deny(`${key}: false`)
	// Settings that restrict the page; ignoring them would leave it less
	// restricted than the app asked for.
	for (const key of ['devTools', 'javascript']) if (off(key)) throw notSupported(`webPreferences.${key}: false`)
	for (const key of ['partition', 'session']) if (prefs[key] !== undefined) throw notSupported(`webPreferences.${key}`, 'each particle has one profile')
	if (prefs.preload !== undefined)
		throw new Error(
			'webPreferences.preload is not supported by Neutron: pages have no preload world and no Node.js. ' +
				"Load the preload's contextBridge code as a page script after sdk/electron/renderer.js instead (see docs/electron.md, \"Preload scripts\")",
		)
	for (const key of Object.keys(prefs))
		if (!['nodeIntegration', 'nodeIntegrationInWorker', 'nodeIntegrationInSubFrames', 'contextIsolation', 'sandbox', 'webSecurity', 'allowRunningInsecureContent', 'enableRemoteModule', 'devTools', 'javascript'].includes(key))
			warn(`webPreferences.${key} is ignored by Neutron`)
}

// Maps a file path to its particle://app/ URL. Relative paths are relative to
// the content directory; absolute paths must be inside it.
function particleURL(file, { query, search, hash } = {}) {
	let rel = String(file)
	if (path.isAbsolute(rel)) {
		rel = path.relative(contentDir, rel)
		if (path.isAbsolute(rel))
			throw new Error(`loadFile: ${file} is not inside the particle's content directory ${contentDir}, which is served as particle://app/`)
	}
	const parts = rel.split(/[\\/]+/).filter((p) => p !== '' && p !== '.')
	if (parts.includes('..'))
		throw new Error(`loadFile: ${file} is not inside the particle's content directory ${contentDir}, which is served as particle://app/`)
	let url = 'particle://app/' + parts.map(encodeURIComponent).join('/')
	if (search) url += (search.startsWith('?') ? '' : '?') + search
	else if (query && Object.keys(query).length) url += '?' + new URLSearchParams(query)
	if (hash) url += (hash.startsWith('#') ? '' : '#') + hash
	return url
}

class BrowserWindow extends Emitter {
	constructor(options = {}) {
		if (!readyInfo) throw new Error('Cannot create BrowserWindow before app is ready')
		checkWebPreferences(options.webPreferences)
		for (const key of Object.keys(options)) if (!WINDOW_OPTIONS.has(key)) warn(`BrowserWindow option '${key}' is ignored by Neutron`)
		super('BrowserWindow', ['close', 'closed', 'ready-to-show'])
		this.id = nextWindowId++
		this._width = options.width
		this._height = options.height
		this._shown = options.show !== false
		this._title = options.title === undefined ? '' : String(options.title)
		this._titleSet = options.title !== undefined
		this._native = null // the @neutron/api Window, once created
		this._creating = null // promise of it
		this._url = ''
		this._readyToShow = false
		this._closeEmitted = false
		this._destroyed = false
		const self = strict(this, 'BrowserWindow')
		this.webContents = new WebContents(self)
		allWindows.set(this.id, self)
		return self
	}

	static getAllWindows() {
		return [...allWindows.values()]
	}
	static fromId(id) {
		return allWindows.get(id) ?? null
	}
	static fromWebContents(webContents) {
		return webContents?._window ?? null
	}

	// The native window is created by the first loadURL or loadFile, because
	// the protocol creates a window together with its URL.
	_nativeWindow() {
		if (this._native) return Promise.resolve(this._native)
		if (this._creating) return this._creating
		return Promise.reject(new Error('this BrowserWindow has no page yet; call loadURL or loadFile first'))
	}
	_hasNative() {
		return this._native !== null || this._creating !== null
	}
	_attach(native) {
		this._native = native
		byNativeId.set(native.id, this)
		native.on('loaded', ({ url }) => {
			this._url = url
			this.webContents.emit('did-finish-load')
			if (!this._readyToShow) {
				this._readyToShow = true
				this.emit('ready-to-show')
			}
		})
		native.on('closed', () => this._onClosed())
		return native
	}
	_onClosed() {
		if (this._destroyed) return
		if (!this._closeEmitted) {
			this._closeEmitted = true
			this.emit('close', makeEvent(() => warn("BrowserWindow 'close' cannot be prevented when the user closes the window; Neutron has already closed it")))
		}
		this._destroyed = true
		for (const [token, pending] of execPending)
			if (pending.win === this) {
				execPending.delete(token)
				pending.reject(new Error('the window closed before executeJavaScript finished'))
			}
		allWindows.delete(this.id)
		if (this._native) byNativeId.delete(this._native.id)
		this.emit('closed')
		this.webContents.emit('destroyed')
	}
	_load(url) {
		if (this._destroyed) return Promise.reject(new Error('Object has been destroyed'))
		const loaded = new Promise((resolve) => this.webContents.once('did-finish-load', resolve))
		let started
		if (!this._hasNative()) {
			const params = { url, show: this._shown }
			if (this._width !== undefined) params.width = this._width
			if (this._height !== undefined) params.height = this._height
			if (this._titleSet) params.title = this._title
			this._creating = api.windows.create(params).then(
				(native) => this._attach(native),
				(e) => {
					// Let a later load try again instead of failing forever.
					this._creating = null
					throw e
				},
			)
			started = this._creating
		} else started = this._nativeWindow().then((native) => native.navigate(url))
		return started.then(() => loaded)
	}

	loadURL(url, options) {
		if (options && Object.keys(options).length) throw notSupported('loadURL options', Object.keys(options).join(', '))
		let parsed
		try {
			parsed = new URL(String(url))
		} catch {
			return Promise.reject(new TypeError(`loadURL: invalid URL: ${url}`))
		}
		if (parsed.protocol === 'file:') {
			try {
				return this._load(particleURL(fileURLToPath(parsed), { search: parsed.search, hash: parsed.hash }))
			} catch (e) {
				return Promise.reject(e)
			}
		}
		if (!['particle:', 'https:', 'http:'].includes(parsed.protocol))
			return Promise.reject(notSupported(`loadURL with a ${parsed.protocol} URL`, 'use particle:, https:, http:, or file: inside the content directory'))
		return this._load(parsed.href)
	}
	loadFile(file, options) {
		return this._load(particleURL(file, options))
	}
	close() {
		if (this._destroyed || this._closeEmitted) return
		this._closeEmitted = true
		const event = makeEvent()
		this.emit('close', event)
		if (event.defaultPrevented) {
			this._closeEmitted = false
			return
		}
		this._closeNative()
	}
	destroy() {
		if (this._destroyed) return
		this._closeEmitted = true
		this._closeNative()
	}
	_closeNative() {
		if (this._hasNative()) this._nativeWindow().then((native) => native.close()).catch(report)
		else this._onClosed()
	}
	isDestroyed() {
		return this._destroyed
	}
	focus() {
		// A window that is not created yet gets focus when it is created.
		if (this._hasNative()) this._nativeWindow().then((native) => native.focus()).catch(report)
	}
	show() {
		if (!this._hasNative()) this._shown = true
		else if (this._shown) this.focus()
		else throw notSupported('BrowserWindow.show() on a window created with show: false', 'the core protocol has no window.show; leave show at its default')
	}
	setTitle(title) {
		this._title = String(title)
		this._titleSet = true
		if (this._hasNative()) this._nativeWindow().then((native) => native.setTitle(this._title)).catch(report)
	}
	// Neutron cannot read the page's <title>, so this is the last title set
	// from the backend, or the app name.
	getTitle() {
		return this._titleSet ? this._title : (readyInfo?.name ?? '')
	}
}

class WebContents extends Emitter {
	constructor(win) {
		super('webContents', ['did-finish-load', 'destroyed'])
		this.id = win.id
		this._window = win
		return strict(this, 'webContents')
	}
	send(channel, ...args) {
		const win = this._window
		if (win._destroyed) throw new Error('Object has been destroyed')
		// Without a page there is nobody to receive it, as in Electron.
		if (!win._hasNative()) return
		win._nativeWindow().then((native) => native.send(String(channel), pack(args))).catch(report)
	}
	// The script's completion value comes back through the page bridge on a
	// reserved channel, so it resolves only on pages that have window.neutron.
	//
	// Any script on the page can send on that channel, so the token is random
	// and the reply must come from the origin the script was run on. The
	// script uses eval, so a page CSP without 'unsafe-eval' makes it reject.
	async executeJavaScript(code) {
		const win = this._window
		if (win._destroyed) throw new Error('Object has been destroyed')
		// Electron queues scripts until the first page has loaded.
		if (!win._readyToShow) await new Promise((resolve) => this.once('did-finish-load', resolve))
		if (win._destroyed) throw new Error('Object has been destroyed')
		const token = randomUUID()
		const origin = originOf(win._url)
		const t = JSON.stringify(token)
		const ch = JSON.stringify(EXEC_CHANNEL)
		const script = `(() => {
  const reply = (r) => { try { window.neutron.send(${ch}, r) } catch (e) { try { window.neutron.send(${ch}, { token: ${t}, error: 'result is not JSON-serializable' }) } catch {} } }
  const fail = (e) => reply({ token: ${t}, error: String(e && e.message || e) })
  reply({ token: ${t}, started: true })
  try {
    Promise.resolve((0, eval)(${JSON.stringify(String(code))})).then((v) => reply({ token: ${t}, value: v === undefined ? null : JSON.parse(JSON.stringify(v) ?? 'null') }), fail)
  } catch (e) { fail(e) }
})()`
		return new Promise((resolve, reject) => {
			// Without a bridge on the page no reply ever comes; give up rather
			// than keep the promise pending forever. Once the script reports that
			// it started, it may take as long as it needs.
			const timer = setTimeout(() => {
				execPending.delete(token)
				reject(new Error(`executeJavaScript: the page did not start the script within ${EXEC_TIMEOUT_MS / 1000} s; it may have no window.neutron (see docs/electron.md)`))
			}, EXEC_TIMEOUT_MS)
			timer.unref()
			const settle = (fn) => (value) => {
				clearTimeout(timer)
				execPending.delete(token)
				fn(value)
			}
			execPending.set(token, { resolve: settle(resolve), reject: settle(reject), started: () => clearTimeout(timer), win, origin })
			win
				._nativeWindow()
				.then((native) => native.executeScript(script))
				.catch(settle(reject))
		})
	}
	getURL() {
		return this._window._url
	}
	loadURL(url, options) {
		return this._window.loadURL(url, options)
	}
	loadFile(file, options) {
		return this._window.loadFile(file, options)
	}
	isDestroyed() {
		return this._window._destroyed
	}
}

const EXEC_TIMEOUT_MS = 30_000
const execPending = new Map()
api.ipc.on(EXEC_CHANNEL, (payload, { windowId, origin }) => {
	const pending = typeof payload?.token === 'string' ? execPending.get(payload.token) : undefined
	if (!pending || pending.win._native?.id !== windowId || pending.origin !== origin) return
	if (payload.started === true) pending.started()
	else if (payload.error !== undefined) pending.reject(new Error(String(payload.error)))
	else pending.resolve(payload.value)
})

// ---- ipcMain ---------------------------------------------------------------

function senderFor(windowId) {
	const win = byNativeId.get(windowId)
	if (win) return win.webContents
	// A window created through @neutron/api directly.
	return {
		id: undefined,
		send(channel, ...args) {
			const native = api.windows.get(windowId)
			if (!native) throw new Error('Object has been destroyed')
			native.send(String(channel), pack(args)).catch(report)
		},
	}
}

// Origin as the protocol reports it: scheme://host[:port], also for
// particle: URLs, whose WHATWG origin is the opaque "null".
function originOf(url) {
	try {
		const u = new URL(url)
		return `${u.protocol}//${u.host}`
	} catch {
		return null
	}
}

// Only `origin` comes from the host and is authoritative. The window's last
// loaded URL may belong to an earlier page or another frame, so it is used
// as senderFrame.url only when its origin matches the sender's.
function ipcEvent({ windowId, origin }, withReply) {
	const sender = senderFor(windowId)
	const win = byNativeId.get(windowId)
	const url = win && originOf(win._url) === origin ? win._url : origin + '/'
	const event = { sender, senderFrame: { origin, url }, processId: 0, frameId: 0 }
	if (withReply) event.reply = (channel, ...args) => sender.send(channel, ...args)
	return event
}

class IpcMain extends EventEmitter {
	constructor() {
		super()
		this._handlers = new Map() // channel -> unregister
		this._subscriptions = new Map() // channel -> unsubscribe
	}
	handle(channel, handler) {
		channel = String(channel)
		if (typeof handler !== 'function') throw new TypeError('ipcMain.handle: handler must be a function')
		if (this._handlers.has(channel)) throw new Error(`Attempted to register a second handler for '${channel}'`)
		this._handlers.set(
			channel,
			api.ipc.handle(channel, (payload, context) => handler(ipcEvent(context, false), ...unpack(payload))),
		)
	}
	handleOnce(channel, handler) {
		this.handle(channel, (event, ...args) => {
			this.removeHandler(channel)
			return handler(event, ...args)
		})
	}
	removeHandler(channel) {
		channel = String(channel)
		this._handlers.get(channel)?.()
		this._handlers.delete(channel)
	}
	// Subscribes to the channel while it has listeners.
	_sync(channel) {
		if (channel === 'newListener' || channel === 'removeListener') return
		const count = this.listenerCount(channel)
		if (count > 0 && !this._subscriptions.has(channel)) {
			const off = api.ipc.on(channel, (payload, context) => {
				try {
					this.emit(channel, ipcEvent(context, true), ...unpack(payload))
				} catch (e) {
					// Electron reports main-process listener errors and keeps running.
					report(e)
				}
			})
			this._subscriptions.set(channel, off)
		} else if (count === 0 && this._subscriptions.has(channel)) {
			this._subscriptions.get(channel)()
			this._subscriptions.delete(channel)
		}
	}
}
for (const m of ['on', 'addListener', 'once', 'prependListener', 'prependOnceListener', 'off', 'removeListener', 'removeAllListeners']) {
	IpcMain.prototype[m] = function (channel, ...rest) {
		const result = EventEmitter.prototype[m].call(this, channel, ...rest)
		if (channel === undefined) for (const c of [...this._subscriptions.keys()]) this._sync(c)
		else if (typeof channel === 'string') this._sync(channel)
		return result
	}
}

const ipcMain = strict(new IpcMain(), 'ipcMain')

// ---- dialog, shell, clipboard ----------------------------------------------

async function someNativeWindow() {
	for (const win of allWindows.values()) if (win._hasNative()) return win._nativeWindow()
	const native = api.windows.all()[0]
	if (native) return native
	throw new Error('dialog.showOpenDialog needs an open window in Neutron')
}

const dialog = strict(
	{
		async showOpenDialog(win, options) {
			if (!(win instanceof BrowserWindow)) {
				if (win != null && options === undefined) options = win
				win = null
			}
			options ??= {}
			for (const key of Object.keys(options)) if (key !== 'title' && key !== 'properties') warn(`dialog.showOpenDialog option '${key}' is ignored by Neutron`)
			const properties = options.properties ?? ['openFile']
			for (const p of properties) if (!['openFile', 'openDirectory', 'multiSelections'].includes(p)) warn(`dialog.showOpenDialog property '${p}' is ignored by Neutron`)
			const native = win ? await win._nativeWindow() : await someNativeWindow()
			const params = { multiple: properties.includes('multiSelections'), directory: properties.includes('openDirectory') }
			if (options.title !== undefined) params.title = String(options.title)
			const filePaths = await api.dialog.openFile(native, params)
			return { canceled: filePaths.length === 0, filePaths }
		},
	},
	'dialog',
)

const shell = strict(
	{
		// Only https:, http:, and mailto: URLs; others reject with code 'denied'.
		openExternal(url) {
			return api.shell.openExternal(url)
		},
	},
	'shell',
)

// Asynchronous, unlike Electron: readText() returns a Promise<string> and
// writeText() a Promise. `await clipboard.readText()` works in both.
const clipboard = strict(
	{
		readText() {
			return api.clipboard.readText()
		},
		writeText(text) {
			return api.clipboard.writeText(text)
		},
	},
	'clipboard',
)

// ---- Menu, MenuItem, Tray ----------------------------------------------------
// Menus go to the core (Menu.popup, menu.popup) or the launcher (Tray,
// tray.set) in the item format of docs/protocol.md ("Menus"). Each item gets
// a private wire id; clicks come back by that id and run the item's click.

let nextWireId = 1
let applicationMenu = null
// Whether the app called Menu.setApplicationMenu; until it does, Electron
// shows its default menu (lib/browser/default-menu.ts).
let applicationMenuSet = false
// Roles a popup or tray menu item can have; Neutron runs them itself.
const POPUP_ROLES = { quit: 'Quit', close: 'Close Window' }
// Roles the core carries out in the application menu (docs/protocol.md).
// quit and close are not sent as roles: the shim runs them, as Electron runs
// app.quit() and BrowserWindow.close(), so their events are emitted.
const NATIVE_ROLES = ['about', 'hide', 'hideOthers', 'unhide', 'quit', 'undo', 'redo', 'cut', 'copy', 'paste', 'pasteAndMatchStyle', 'delete', 'selectAll', 'minimize', 'zoom', 'close', 'front', 'togglefullscreen']
const darwin = () => process.platform === 'darwin'
// The shim's own role items in the application menu: label and accelerator.
const SHIM_ROLES = {
	quit: () => (darwin() ? [`Quit ${app.getName()}`, 'CmdOrCtrl+Q'] : process.platform === 'win32' ? ['Exit', undefined] : ['Quit', 'Ctrl+Q']),
	close: () => [darwin() ? 'Close Window' : 'Close', 'CmdOrCtrl+W'],
}
// Electron matches role names without regard to case.
const nativeRole = (role) => NATIVE_ROLES.find((r) => r.toLowerCase() === String(role).toLowerCase())
// Electron's menu roles, expanded into submenus in the application menu.
// As in Electron's menu-item-roles.ts, less what Neutron cannot do (services,
// speech, reload, developer tools).
const MENU_ROLES = {
	appmenu: () => [app.getName(), [{ role: 'about' }, { type: 'separator' }, { role: 'hide' }, { role: 'hideOthers' }, { role: 'unhide' }, { type: 'separator' }, { role: 'quit' }]],
	filemenu: () => ['File', [{ role: darwin() ? 'close' : 'quit' }]],
	editmenu: () => [
		'Edit',
		[
			{ role: 'undo' },
			{ role: 'redo' },
			{ type: 'separator' },
			{ role: 'cut' },
			{ role: 'copy' },
			{ role: 'paste' },
			...(darwin() ? [{ role: 'pasteAndMatchStyle' }, { role: 'delete' }, { role: 'selectAll' }] : [{ role: 'delete' }, { type: 'separator' }, { role: 'selectAll' }]),
		],
	],
	viewmenu: () => ['View', [{ role: 'togglefullscreen' }]],
	windowmenu: () => ['Window', [{ role: 'minimize' }, { role: 'zoom' }, ...(darwin() ? [{ type: 'separator' }, { role: 'front' }] : [{ role: 'close' }])]],
}
// Electron's default application menu, shown until the app sets one.
const DEFAULT_MENU = [...(process.platform === 'darwin' ? [{ role: 'appMenu' }] : []), { role: 'fileMenu' }, { role: 'editMenu' }, { role: 'viewMenu' }, { role: 'windowMenu' }]
// Electron's menu labels mark mnemonics with & (&& for a literal &); Neutron
// shows none, so they are taken out.
const plainLabel = (label) => String(label).replace(/&(&?)/g, '$1')
// Labels for Electron's submenu roles when the item has no label of its own.
const SUBMENU_ROLE_LABELS = { help: 'Help', window: 'Window', services: 'Services', recentdocuments: 'Open Recent', sharemenu: 'Share' }

// The accelerator grammar of docs/protocol.md. Electron accepts more (spaces
// around `+`, `Insert`, `numadd`, `AltGr`, letters outside ASCII), and the
// core rejects the whole application menu over one key it does not know, so
// the shim tidies what it can and leaves out the rest. `Ctrl++` is the plus
// key here; Electron does not accept it.
const ACCEL_MODIFIERS = new Set(['cmd', 'command', 'ctrl', 'control', 'cmdorctrl', 'commandorcontrol', 'alt', 'option', 'shift', 'super', 'meta'])
const ACCEL_KEYS = new Set(['enter', 'return', 'tab', 'space', 'backspace', 'delete', 'escape', 'esc', 'up', 'down', 'left', 'right', 'home', 'end', 'pageup', 'pagedown', 'plus', ...Array.from({ length: 24 }, (_, i) => `f${i + 1}`)])
function wireAccelerator(value, label) {
	if (value == null || value === '') return undefined
	let parts = String(value)
		.split('+')
		.map((part) => part.trim())
	// `Ctrl++` and a bare `+` name the plus key.
	if (parts.length > 1 && parts.at(-1) === '' && parts.at(-2) === '') parts = [...parts.slice(0, -2), 'Plus']
	const key = parts.at(-1)
	// Single characters: printable ASCII, which every host binds.
	const keyOk = /^[!-~]$/.test(key) || ACCEL_KEYS.has(key.toLowerCase())
	if (keyOk && parts.slice(0, -1).every((m) => ACCEL_MODIFIERS.has(m.toLowerCase()))) return parts.join('+')
	warn(`MenuItem accelerator '${value}'${label ? ` on '${label}'` : ''} is not supported by Neutron; the item has no accelerator`)
	return undefined
}

const MENU_ITEM_OPTIONS = new Set(['label', 'type', 'id', 'enabled', 'checked', 'visible', 'click', 'submenu', 'role', 'accelerator'])

class MenuItem {
	constructor(options = {}) {
		for (const key of Object.keys(options)) if (!MENU_ITEM_OPTIONS.has(key)) warn(`MenuItem option '${key}' is ignored by Neutron`)
		let type = options.type ?? (options.submenu ? 'submenu' : 'normal')
		if (type === 'radio') {
			warn("MenuItem type 'radio' is shown as a checkbox by Neutron")
			type = 'checkbox'
		}
		if (!['normal', 'separator', 'submenu', 'checkbox'].includes(type)) throw notSupported(`MenuItem type '${type}'`)
		this.type = type
		this.role = options.role
		this.id = options.id
		this.label = options.label ?? ''
		this.accelerator = options.accelerator
		this.enabled = options.enabled !== false
		this.visible = options.visible !== false
		this.checked = !!options.checked
		this.click = options.click
		this.submenu = options.submenu == null ? null : options.submenu instanceof Menu ? options.submenu : Menu.buildFromTemplate(options.submenu)
		this._wireId = `i${nextWireId++}`
		return strict(this, 'MenuItem')
	}
}

const toItem = (item) => (item instanceof MenuItem ? item : new MenuItem(item))

// The menu in wire format; `index` maps wire ids back to items. In the
// application menu (`appMenu`), roles and accelerators go to the core;
// popup and tray menus run the quit and close roles here and show no
// accelerators.
function wireItems(menu, index, appMenu = false) {
	const out = []
	for (const item of menu.items) {
		const hidden = item.visible ? {} : { visible: false }
		if (!item.visible) {
			if (!appMenu || item.type === 'separator') continue
			// Off macOS, Electron keeps the accelerators of a hidden submenu's
			// items; macOS drops them.
			if (item.type === 'submenu') {
				if (!darwin()) out.push(...hiddenLeaves(wireItems(item.submenu ?? new Menu(), index, true)))
				continue
			}
		}
		if (item.type === 'separator') {
			out.push({ type: 'separator' })
			continue
		}
		if (item.role !== undefined && item.type !== 'submenu') {
			const expand = MENU_ROLES[String(item.role).toLowerCase()]
			const role = nativeRole(item.role)
			if (appMenu && expand) {
				if (!item.visible) continue
				const [label, submenu] = expand()
				out.push({ label: plainLabel(item.label || label), enabled: item.enabled, submenu: wireItems(Menu.buildFromTemplate(submenu), index, true) })
				continue
			}
			if (appMenu && SHIM_ROLES[role]) {
				index.set(item._wireId, item)
				const [fallbackLabel, fallbackKey] = SHIM_ROLES[role]()
				const label = plainLabel(item.label || fallbackLabel)
				const wire = { id: item._wireId, label, enabled: item.enabled, ...hidden }
				const accelerator = wireAccelerator(item.accelerator ?? fallbackKey, label)
				if (accelerator !== undefined) wire.accelerator = accelerator
				out.push(wire)
				continue
			}
			if (appMenu && role) {
				if (role === 'about' && !darwin()) warn("MenuItem role 'about' is shown on macOS only in Neutron; the item is left out")
				const named = { about: 'About', hide: 'Hide' }[role]
				const wire = { role, enabled: item.enabled, ...hidden }
				const label = item.label || (named && `${named} ${app.getName()}`)
				if (label) wire.label = plainLabel(label)
				const accelerator = wireAccelerator(item.accelerator, label)
				if (accelerator !== undefined) wire.accelerator = accelerator
				out.push(wire)
				continue
			}
			if (appMenu || !Object.hasOwn(POPUP_ROLES, item.role)) {
				warn(
					role && !appMenu
						? `MenuItem role '${item.role}' works only in the application menu in Neutron; the item is left out`
						: `MenuItem role '${item.role}' is not supported by Neutron yet; the item is left out`,
				)
				continue
			}
		}
		index.set(item._wireId, item)
		const submenuRole = item.type === 'submenu' && item.role !== undefined ? String(item.role).toLowerCase() : undefined
		let label = item.label || POPUP_ROLES[item.role] || (submenuRole && (SUBMENU_ROLE_LABELS[submenuRole] ?? MENU_ROLES[submenuRole]?.()[0])) || ''
		if (appMenu) label = plainLabel(label)
		const base = { label: String(label), enabled: item.enabled !== false, ...hidden }
		if (appMenu && item.type !== 'submenu') {
			const accelerator = wireAccelerator(item.accelerator, label)
			if (accelerator !== undefined) base.accelerator = accelerator
		}
		if (item.type === 'submenu') out.push({ ...base, submenu: wireItems(item.submenu ?? new Menu(), index, appMenu) })
		else if (item.type === 'checkbox') out.push({ ...base, id: item._wireId, type: 'checkbox', checked: !!item.checked })
		else out.push({ ...base, id: item._wireId })
	}
	return tidySeparators(out)
}

// The items of a hidden submenu, flattened and hidden, so that only their
// accelerators remain.
function hiddenLeaves(items) {
	return items.flatMap((item) => (item.submenu ? hiddenLeaves(item.submenu) : item.type === 'separator' ? [] : [{ ...item, visible: false }]))
}

// Drops separators at the ends and next to each other, as Electron does for
// items it leaves out.
function tidySeparators(items) {
	const out = []
	for (const item of items) if (item.type !== 'separator' || (out.length && out.at(-1).type !== 'separator')) out.push(item)
	if (out.at(-1)?.type === 'separator') out.pop()
	return out
}

// Runs a chosen item as Electron does: click(menuItem, browserWindow, event).
function runItem(item, checked, win) {
	// Electron reads enabled when the item is chosen, not when it was shown.
	if (!item || item.enabled === false) return
	if (checked !== undefined) item.checked = checked
	const event = { triggeredByAccelerator: false, shiftKey: false, ctrlKey: false, altKey: false, metaKey: false }
	// As in Electron, a role that Neutron runs here takes the place of click.
	const role = String(item.role ?? '').toLowerCase()
	try {
		if (role === 'quit') app.quit()
		else if (role === 'close') win?.close()
		else if (typeof item.click === 'function') item.click(item, win ?? undefined, event)
	} catch (e) {
		report(e)
	}
}

class Menu extends Emitter {
	constructor() {
		super('Menu', ['menu-will-show', 'menu-will-close'])
		this.items = []
		return strict(this, 'Menu')
	}
	append(item) {
		this.items.push(toItem(item))
	}
	insert(position, item) {
		this.items.splice(position, 0, toItem(item))
	}
	getMenuItemById(id) {
		for (const item of this.items) {
			if (item.id === id) return item
			const found = item.submenu?.getMenuItemById(id)
			if (found) return found
		}
		return null
	}
	// Opens at (x, y) in the window's content. Neutron cannot read the
	// cursor position, so without x and y the menu opens at the top left.
	popup(options = {}) {
		let win = options.window
		if (!win) for (const w of allWindows.values()) if (w._hasNative()) (win ??= w)
		if (!win || !win._hasNative()) throw new Error('Menu.popup needs a window with a page in Neutron')
		if (options.x === undefined || options.y === undefined) warn("Menu.popup without x and y opens at the window's top left corner in Neutron")
		const index = new Map()
		const items = wireItems(this, index)
		this.emit('menu-will-show', makeEvent())
		const done = (choice) => {
			this.emit('menu-will-close', makeEvent())
			if (choice) runItem(index.get(choice.id), choice.checked, win)
			if (typeof options.callback === 'function') options.callback()
		}
		win
			._nativeWindow()
			.then((native) => native.popupMenu(items, { x: options.x ?? 0, y: options.y ?? 0 }))
			.then(done, (e) => {
				report(e)
				done(null)
			})
	}
	static buildFromTemplate(template) {
		if (!Array.isArray(template)) throw new TypeError('Menu.buildFromTemplate: template must be an array')
		const menu = new Menu()
		for (const item of template) menu.append(item)
		return menu
	}
	// The menu is sent as it is now: later changes to its items show after
	// calling this again. As in Electron, null (or any falsy value) removes the
	// menu bar on Windows and Linux and leaves it as it is on macOS.
	static setApplicationMenu(menu) {
		if (menu && !(menu instanceof Menu)) throw new TypeError('Menu.setApplicationMenu: menu must be a Menu or null')
		applicationMenu = menu || null
		applicationMenuSet = true
		// Electron on macOS leaves the menu bar as it is for null.
		if (readyInfo && (menu || process.platform !== 'darwin')) sendApplicationMenu()
	}
	static getApplicationMenu() {
		return applicationMenu
	}
}

// Wire ids of the application menu's items, for menu.clicked.
let appMenuIndex = new Map()
let appMenuClicks = null

// Sends applicationMenu to the core. Called by setApplicationMenu after
// ready, and at ready for a menu set before it.
// The application menu is sent once at a time; a checkbox chosen while a
// menu is on its way changes an item the host has not shown yet, so the menu
// is sent again after it.
let appMenuSending = false
let appMenuStale = false
function sendApplicationMenu() {
	if (!readyInfo.capabilities?.includes('app-menu')) {
		if (applicationMenu && applicationMenuSet) warn(`Menu.setApplicationMenu: the ${readyInfo.engine ?? ''} core has no application menu bar; the menu is not shown`)
		return
	}
	appMenuClicks ??= api.appMenu.on('click', ({ id, checked, window }) => {
		if (checked !== undefined && appMenuSending) appMenuStale = true
		runItem(appMenuIndex.get(id), checked, window ? (byNativeId.get(window.id) ?? null) : null)
	})
	if (appMenuSending) {
		appMenuStale = true
		return
	}
	const index = new Map()
	const items = applicationMenu ? wireItems(applicationMenu, index, true) : []
	// Electron on macOS ignores top-level items that are not submenus. The
	// hidden items of a hidden top-level submenu (kept off macOS for their
	// accelerators) join the first shown submenu.
	const strays = items.filter((item) => !item.submenu && item.visible === false)
	const menu = items.filter((item) => {
		if (item.submenu) return true
		if (item.visible === false) return false
		warn('Menu.setApplicationMenu: top-level items that are not submenus are left out by Neutron')
		return false
	})
	if (strays.length && menu.length) menu[0] = { ...menu[0], submenu: [...menu[0].submenu, ...strays] }
	// Clicks keep reaching the menu on screen until the core takes the new one.
	appMenuSending = true
	api.appMenu
		.set(menu)
		.then(() => (appMenuIndex = index))
		.catch(report)
		.finally(() => {
			appMenuSending = false
			if (!appMenuStale) return
			appMenuStale = false
			sendApplicationMenu()
		})
}

// A tray icon must be a PNG inside the particle directory, given as a path.
function trayIcon(image) {
	if (typeof image !== 'string') throw notSupported('Tray with a nativeImage', 'pass the path of a PNG inside the particle directory')
	const rel = path.relative(appDir, path.resolve(appDir, image))
	if (rel === '' || rel.startsWith('..') || path.isAbsolute(rel)) throw new Error(`Tray icon ${image} must be a PNG inside the particle directory ${appDir}`)
	return rel.split(path.sep).join('/')
}

let activeTray = null

class Tray extends Emitter {
	constructor(image) {
		if (activeTray) throw notSupported('a second Tray', 'a particle has one tray icon')
		super('Tray', ['click'])
		this._icon = trayIcon(image)
		this._tooltip = ''
		this._menu = null
		this._index = new Map()
		this._destroyed = false
		this._off = [
			api.tray.on('click', () => this.emit('click', makeEvent(), { x: 0, y: 0, width: 0, height: 0 }, { x: 0, y: 0 })),
			api.tray.on('menu-click', ({ id, checked }) => runItem(this._index.get(id), checked, null)),
		]
		const self = strict(this, 'Tray')
		activeTray = self
		this._update()
		return self
	}
	// The menu is sent as it is now. Like Electron on Linux, later changes
	// to its items show after setContextMenu is called again.
	_update() {
		if (this._destroyed) return
		this._index = new Map()
		const params = { icon: this._icon, tooltip: this._tooltip, menu: this._menu ? wireItems(this._menu, this._index) : [] }
		api.tray.set(params).catch(report)
	}
	setImage(image) {
		this._icon = trayIcon(image)
		this._update()
	}
	setToolTip(tooltip) {
		this._tooltip = String(tooltip)
		this._update()
	}
	setContextMenu(menu) {
		if (menu !== null && !(menu instanceof Menu)) throw new TypeError('Tray.setContextMenu: menu must be a Menu or null')
		this._menu = menu
		this._update()
	}
	destroy() {
		if (this._destroyed) return
		this._destroyed = true
		for (const off of this._off) off()
		activeTray = null
		api.tray.remove().catch(report)
	}
	isDestroyed() {
		return this._destroyed
	}
}

// ---- autoUpdater -----------------------------------------------------------

// Neutron installs a packaged app's updates itself, from the channel the
// package names (`neutron build --update-url`), with `neutron update` on a
// schedule. The launcher announces one once it is installed
// (app.updateReady), which is Electron's 'update-downloaded'.
// quitAndInstall() restarts into it.
class AutoUpdater extends Emitter {
	constructor() {
		super('autoUpdater', ['checking-for-update', 'update-available', 'update-not-available', 'update-downloaded', 'before-quit-for-update'])
		this._feedURL = ''
		this._ready = null // the version of an installed update
	}
	setFeedURL(options) {
		this._feedURL = typeof options === 'string' ? options : (options?.url ?? '')
		warn("autoUpdater.setFeedURL() is ignored by Neutron: updates come from the package's channel (neutron build --update-url)")
	}
	getFeedURL() {
		return this._feedURL
	}
	// Neutron checks on its own schedule; this reports what it installed.
	checkForUpdates() {
		setImmediate(() => {
			this.emit('checking-for-update')
			if (this._ready) this._downloaded()
			else this.emit('update-not-available')
		})
	}
	_downloaded() {
		this.emit('update-available')
		this.emit('update-downloaded', makeEvent(), '', this._ready, new Date(), this._feedURL)
	}
	quitAndInstall() {
		if (!this._ready) {
			const e = new Error("No update available, can't quit and install")
			if (this.listenerCount('error') > 0) this.emit('error', e)
			else report(e)
			return
		}
		this.emit('before-quit-for-update')
		// Not preventable here, as in Electron.
		app.emit('before-quit', makeEvent())
		app.emit('will-quit', makeEvent())
		quitting = true
		api.app.restart().catch(report)
	}
}

const autoUpdater = strict(new AutoUpdater(), 'autoUpdater')

api.app.on('update-ready', ({ version }) => {
	autoUpdater._ready = version
	// An app that does not use autoUpdater gets Neutron's restart prompt.
	if (autoUpdater.listenerCount('update-downloaded') > 0) autoUpdater._downloaded()
	else api.app.promptRestart().catch(report)
})

// ---- exports ---------------------------------------------------------------
// One `exports.X =` per name so `import { X } from 'electron'` works.

exports.app = app
exports.BrowserWindow = strict(BrowserWindow, 'BrowserWindow')
exports.ipcMain = ipcMain
exports.dialog = dialog
exports.shell = shell
exports.clipboard = clipboard
exports.Menu = strict(Menu, 'Menu')
exports.MenuItem = strict(MenuItem, 'MenuItem')
exports.Tray = strict(Tray, 'Tray')
exports.autoUpdater = autoUpdater

exports.BaseWindow = unsupportedModule('BaseWindow')
exports.BrowserView = unsupportedModule('BrowserView')
exports.contentTracing = unsupportedModule('contentTracing')
exports.crashReporter = unsupportedModule('crashReporter')
exports.desktopCapturer = unsupportedModule('desktopCapturer')
exports.globalShortcut = unsupportedModule('globalShortcut')
exports.inAppPurchase = unsupportedModule('inAppPurchase')
exports.MessageChannelMain = unsupportedModule('MessageChannelMain')
exports.nativeImage = unsupportedModule('nativeImage')
exports.nativeTheme = unsupportedModule('nativeTheme')
exports.net = unsupportedModule('net')
exports.netLog = unsupportedModule('netLog')
exports.Notification = unsupportedModule('Notification')
exports.powerMonitor = unsupportedModule('powerMonitor')
exports.powerSaveBlocker = unsupportedModule('powerSaveBlocker')
exports.protocol = unsupportedModule('protocol')
exports.pushNotifications = unsupportedModule('pushNotifications')
exports.safeStorage = unsupportedModule('safeStorage')
exports.screen = unsupportedModule('screen')
exports.session = unsupportedModule('session')
exports.ShareMenu = unsupportedModule('ShareMenu')
exports.systemPreferences = unsupportedModule('systemPreferences')
exports.TouchBar = unsupportedModule('TouchBar')
exports.utilityProcess = unsupportedModule('utilityProcess')
exports.View = unsupportedModule('View')
exports.webContents = unsupportedModule('webContents (module)', 'use win.webContents')
exports.WebContentsView = unsupportedModule('WebContentsView')
exports.webFrameMain = unsupportedModule('webFrameMain')

const RENDERER_ONLY = 'it is renderer-only; pages load sdk/electron/renderer.js instead'
exports.contextBridge = unsupportedModule('contextBridge in the backend', RENDERER_ONLY)
exports.ipcRenderer = unsupportedModule('ipcRenderer in the backend', RENDERER_ONLY)
exports.webFrame = unsupportedModule('webFrame in the backend', RENDERER_ONLY)
exports.webUtils = unsupportedModule('webUtils in the backend', RENDERER_ONLY)

// Names Electron has that are not listed above, such as `remote` (removed in
// Electron 14) or newer modules, throw like the stand-ins instead of reading
// as undefined. The `exports.X =` lines above still let Node's ESM loader
// find the named exports.
module.exports = new Proxy(exports, {
	get(t, prop, receiver) {
		if (typeof prop === 'symbol' || prop in t || PROBES.has(prop) || prop === 'default') return Reflect.get(t, prop, receiver)
		throw notSupported(`electron.${prop}`)
	},
})
