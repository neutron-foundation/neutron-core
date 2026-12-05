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

// An EventEmitter that warns once when a listener is added for an event
// Neutron never emits, since Electron apps register platform events
// unconditionally and throwing would stop them from loading.
class Emitter extends EventEmitter {
	constructor(label, events) {
		super()
		this._label = label
		this._supportedEvents = new Set([...events, 'newListener', 'removeListener', 'error'])
	}
}
for (const m of ['on', 'addListener', 'once', 'prependListener', 'prependOnceListener']) {
	Emitter.prototype[m] = function (event, listener) {
		if (typeof event === 'string' && !this._supportedEvents.has(event))
			warn(`${this._label} event '${event}' is never emitted by Neutron yet; its listeners will not run`)
		return EventEmitter.prototype[m].call(this, event, listener)
	}
}

// ---- app -------------------------------------------------------------------

function readyOnly(name) {
	if (!readyInfo) throw new Error(`${name} is only available after the app is ready in Neutron; call it after app.whenReady()`)
	return readyInfo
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
		return readyOnly('app.getName()').name
	}
	getVersion() {
		return readyOnly('app.getVersion()').version
	}
	getAppPath() {
		return appDir
	}
	getPath(name) {
		switch (name) {
			case 'userData':
			case 'sessionData':
				return readyOnly(`app.getPath('${name}')`).dataDir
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
	// Stubs: the Neutron launcher decides how many instances of a particle run,
	// so the backend always holds the lock and 'second-instance' never fires.
	requestSingleInstanceLock() {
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
	if (app.listenerCount('window-all-closed') > 0) app.emit('window-all-closed')
	else app.quit()
})
api.app.on('quit', () => app.emit('quit', makeEvent(), 0))

// ---- BrowserWindow ---------------------------------------------------------

let nextWindowId = 1
const allWindows = new Map() // BrowserWindow.id -> window
const byNativeId = new Map() // protocol windowId -> window

const WINDOW_OPTIONS = new Set(['width', 'height', 'title', 'show', 'webPreferences'])
const PAGE_NODE = 'Neutron pages never get Node.js or a weakened sandbox; move that code to the backend and call it over IPC'

function checkWebPreferences(prefs = {}) {
	const deny = (option) => {
		throw new Error(`webPreferences.${option} is not allowed in Neutron: ${PAGE_NODE} (see docs/electron.md)`)
	}
	if (prefs.nodeIntegration === true) deny('nodeIntegration: true')
	if (prefs.nodeIntegrationInWorker === true) deny('nodeIntegrationInWorker: true')
	if (prefs.nodeIntegrationInSubFrames === true) deny('nodeIntegrationInSubFrames: true')
	if (prefs.contextIsolation === false) deny('contextIsolation: false')
	if (prefs.sandbox === false) deny('sandbox: false')
	if (prefs.webSecurity === false) deny('webSecurity: false')
	if (prefs.allowRunningInsecureContent === true) deny('allowRunningInsecureContent: true')
	if (prefs.enableRemoteModule === true) deny('enableRemoteModule: true')
	if (prefs.preload !== undefined)
		throw new Error(
			'webPreferences.preload is not supported by Neutron: pages have no preload world and no Node.js. ' +
				"Load the preload's contextBridge code as a page script after sdk/electron/renderer.js instead (see docs/electron.md, \"Preload scripts\")",
		)
	for (const key of Object.keys(prefs))
		if (!['nodeIntegration', 'nodeIntegrationInWorker', 'nodeIntegrationInSubFrames', 'contextIsolation', 'sandbox', 'webSecurity', 'allowRunningInsecureContent', 'enableRemoteModule'].includes(key))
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
			this._creating = api.windows.create(params).then((native) => this._attach(native))
			started = this._creating
		} else started = this._nativeWindow().then((native) => native.navigate(url))
		return started.then(() => loaded)
	}

	loadURL(url, options) {
		if (options && Object.keys(options).length) throw notSupported('loadURL options', Object.keys(options).join(', '))
		url = String(url)
		return this._load(url.startsWith('file:') ? particleURL(fileURLToPath(url)) : url)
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
		win._nativeWindow().then((native) => native.send(String(channel), args)).catch(report)
	}
	// The script's completion value comes back through the page bridge on a
	// reserved channel, so it resolves only on pages that have window.neutron.
	executeJavaScript(code) {
		const win = this._window
		if (win._destroyed) return Promise.reject(new Error('Object has been destroyed'))
		const token = nextExecToken++
		const script = `(() => {
  const reply = (r) => { try { window.neutron.send(${JSON.stringify(EXEC_CHANNEL)}, r) } catch (e) { try { window.neutron.send(${JSON.stringify(EXEC_CHANNEL)}, { token: ${token}, error: 'result is not JSON-serializable' }) } catch {} } }
  const fail = (e) => reply({ token: ${token}, error: String(e && e.message || e) })
  try {
    Promise.resolve((0, eval)(${JSON.stringify(String(code))})).then((v) => reply({ token: ${token}, value: v === undefined ? null : JSON.parse(JSON.stringify(v) ?? 'null') }), fail)
  } catch (e) { fail(e) }
})()`
		return new Promise((resolve, reject) => {
			execPending.set(token, { resolve, reject, win })
			win
				._nativeWindow()
				.then((native) => native.executeScript(script))
				.catch((e) => {
					execPending.delete(token)
					reject(e)
				})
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

let nextExecToken = 1
const execPending = new Map()
api.ipc.on(EXEC_CHANNEL, (payload, { windowId }) => {
	const pending = execPending.get(payload?.token)
	if (!pending || pending.win._native?.id !== windowId) return
	execPending.delete(payload.token)
	if (payload.error !== undefined) pending.reject(new Error(String(payload.error)))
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
			native.send(String(channel), args).catch(report)
		},
	}
}

function ipcEvent({ windowId, origin }, withReply) {
	const sender = senderFor(windowId)
	const win = byNativeId.get(windowId)
	const event = { sender, senderFrame: { origin, url: win?._url || origin }, processId: 0, frameId: 0 }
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

// ---- exports ---------------------------------------------------------------
// One `exports.X =` per name so `import { X } from 'electron'` works.

exports.app = app
exports.BrowserWindow = strict(BrowserWindow, 'BrowserWindow')
exports.ipcMain = ipcMain
exports.dialog = dialog
exports.shell = shell
exports.clipboard = clipboard

exports.autoUpdater = unsupportedModule('autoUpdater')
exports.BaseWindow = unsupportedModule('BaseWindow')
exports.BrowserView = unsupportedModule('BrowserView')
exports.contentTracing = unsupportedModule('contentTracing')
exports.crashReporter = unsupportedModule('crashReporter')
exports.desktopCapturer = unsupportedModule('desktopCapturer')
exports.globalShortcut = unsupportedModule('globalShortcut')
exports.inAppPurchase = unsupportedModule('inAppPurchase')
exports.Menu = unsupportedModule('Menu')
exports.MenuItem = unsupportedModule('MenuItem')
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
exports.Tray = unsupportedModule('Tray')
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
