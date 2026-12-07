// @neutron/api: the backend SDK. Talks to the Neutron launcher with the
// framing from docs/protocol.md. See docs/backend-api.md.
import { EventEmitter } from 'node:events'
import net from 'node:net'

const MAX_FRAME = 16 * 1024 * 1024
const SINGLETON = Symbol.for('neutron.api.channel')
if (globalThis[SINGLETON]) throw new Error('@neutron/api is loaded twice; a bundler probably inlined a second copy. Mark it external.')
globalThis[SINGLETON] = true

// On Linux and macOS the launcher gives the backend its own pipes on fds 3
// and 4, with stdin on the null device and stdout on stderr, so nothing the
// backend or its children print can reach the protocol. On Windows the
// protocol is on stdin and stdout, and only process.stdout is guarded.
const fds = process.env.NEUTRON_BACKEND_FDS
let input, writeFrame
if (fds === '3,4') {
	input = new net.Socket({ fd: 3, readable: true, writable: false })
	const output = new net.Socket({ fd: 4, readable: false, writable: true })
	writeFrame = (buf) => output.write(buf)
} else {
	input = process.stdin
	const out = process.stdout
	writeFrame = out.write.bind(out)
	out.write = process.stderr.write.bind(process.stderr)
}
// Child processes (fork, spawn) must not start a second SDK on these pipes.
delete process.env.NEUTRON_BACKEND_FDS
process.execArgv = process.execArgv.filter((a, i, all) => !/register\.mjs/.test(a) && !(a === '--import' && /register\.mjs/.test(all[i + 1] ?? '')))

let nextId = 1
const pending = new Map()
const handlers = new Map()
const listeners = new Map()
const openWindows = new Map()
const emitter = new EventEmitter()
let readyInfo = null
const readyWaiters = []

function send(message) {
	// Lone surrogates (a string cut mid-emoji) are valid JavaScript but not
	// valid JSON for the launcher; replace them instead of breaking the channel.
	const body = Buffer.from(JSON.stringify(message, (_, v) => (typeof v === 'string' ? v.toWellFormed() : v)))
	if (body.length > MAX_FRAME) throw new NeutronError({ code: 'bad_params', message: `message of ${body.length} bytes is over the 16 MiB frame limit` })
	const header = Buffer.alloc(4)
	header.writeUInt32LE(body.length)
	writeFrame(Buffer.concat([header, body]))
}

function request(method, params = {}) {
	const id = nextId++
	send({ id, method, params })
	return new Promise((resolve, reject) => pending.set(id, { resolve, reject }))
}

class NeutronError extends Error {
	constructor(error) {
		super(error?.message || error?.code || 'request failed')
		this.code = error?.code
	}
}

async function onRequest({ id, method, params }) {
	if (method !== 'ipc.invoke') {
		send({ id, error: { code: 'unknown_method', message: method } })
		return
	}
	const handler = handlers.get(params.channel)
	if (!handler) {
		send({ id, error: { code: 'no_handler', message: `no handler for ${params.channel}` } })
		return
	}
	try {
		const value = await handler(params.payload, { windowId: params.windowId, origin: params.origin, window: openWindows.get(params.windowId) })
		send({ id, result: { value: value === undefined ? null : value } })
	} catch (e) {
		send({ id, error: { code: 'internal', message: e instanceof Error ? e.message : String(e) } })
	}
}

function onEvent({ event, params }) {
	switch (event) {
		case 'app.ready':
			readyInfo = params
			for (const r of readyWaiters.splice(0)) r(params)
			emitter.emit('ready', params)
			break
		case 'app.updateReady':
			// After code that awaits app.ready() has run, since the launcher
			// sends this right after app.ready when the update was already
			// installed. Default without listeners: ask the user to restart.
			setImmediate(() => {
				if (emitter.listenerCount('update-ready') > 0) guarded(() => emitter.emit('update-ready', { version: params.version }))
				else app.promptRestart().catch(() => {})
			})
			break
		case 'ipc.message':
			for (const l of [...(listeners.get(params.channel) ?? [])])
				l(params.payload, { windowId: params.windowId, origin: params.origin, window: openWindows.get(params.windowId) })
			break
		case 'webview.loaded':
			openWindows.get(params.windowId)?.emit('loaded', { url: params.url })
			break
		case 'menu.clicked': {
			const click = { id: params.id }
			if (params.checked !== undefined) click.checked = params.checked
			if (params.windowId !== undefined) click.window = openWindows.get(params.windowId)
			guarded(() => appMenuEmitter.emit('click', click))
			break
		}
		case 'tray.clicked':
			guarded(() => trayEmitter.emit('click'))
			break
		case 'tray.menuClicked':
			guarded(() => trayEmitter.emit('menu-click', params.checked === undefined ? { id: params.id } : { id: params.id, checked: params.checked }))
			break
		case 'window.closed': {
			const win = openWindows.get(params.windowId)
			openWindows.delete(params.windowId)
			if (win) guarded(() => win.emit('closed'))
			if (openWindows.size === 0) {
				if (emitter.listenerCount('window-all-closed') > 0) emitter.emit('window-all-closed')
				else app.quit()
			}
			break
		}
	}
}

// A listener that throws must not stop the reader; report it the way Node
// reports any uncaught exception, after this frame is done.
function guarded(f) {
	try {
		f()
	} catch (e) {
		setImmediate(() => {
			throw e
		})
	}
}

let buffer = Buffer.alloc(0)
let draining = false
function drain() {
	draining = false
	while (buffer.length >= 4) {
		const n = buffer.readUInt32LE(0)
		if (buffer.length < 4 + n) break
		const message = JSON.parse(buffer.subarray(4, 4 + n).toString())
		buffer = buffer.subarray(4 + n)
		if (message.method) guarded(() => onRequest(message))
		else if (message.event) guarded(() => onEvent(message))
		else if (pending.has(message.id)) {
			const { resolve, reject } = pending.get(message.id)
			pending.delete(message.id)
			if (message.error) reject(new NeutronError(message.error))
			else resolve(message.result ?? {})
			// Let the promise continuations run (they register windows and
			// listeners) before dispatching events that may be for them.
			if (buffer.length) {
				draining = true
				setImmediate(drain)
			}
			return
		}
	}
}
input.on('data', (chunk) => {
	buffer = Buffer.concat([buffer, chunk])
	if (!draining) drain()
})
// The launcher closes the channel when the app is quitting.
input.on('end', () => {
	emitter.emit('quit')
	process.exit(0)
})

export class Window extends EventEmitter {
	constructor(id) {
		super()
		this.id = id
	}
	close() {
		return request('window.close', { windowId: this.id }).then(() => {})
	}
	setTitle(title) {
		return request('window.setTitle', { windowId: this.id, title: String(title) }).then(() => {})
	}
	focus() {
		return request('window.focus', { windowId: this.id }).then(() => {})
	}
	// Shows a native popup menu at (x, y) in the window's content and
	// resolves when it closes: { id } of the chosen item (with checked for
	// checkboxes), or null when it was dismissed. Needs the core's 'menu'
	// capability; items are as for tray.set.
	popupMenu(menu, { x = 0, y = 0 } = {}) {
		return request('menu.popup', { windowId: this.id, menu, x: Math.round(x), y: Math.round(y) }).then((r) => (r.id === undefined ? null : r))
	}
	navigate(url) {
		return request('webview.navigate', { windowId: this.id, url: String(url) }).then(() => {})
	}
	executeScript(script) {
		return request('webview.executeScript', { windowId: this.id, script: String(script) }).then(() => {})
	}
	send(channel, payload = null) {
		return request('ipc.send', { windowId: this.id, channel: String(channel), payload }).then(() => {})
	}
}

export const app = {
	ready() {
		return readyInfo ? Promise.resolve(readyInfo) : new Promise((r) => readyWaiters.push(r))
	},
	info() {
		return request('app.info')
	},
	quit() {
		return request('app.quit').then(() => {})
	},
	// Quits and starts the app again, running the newest installed update.
	restart() {
		return request('app.restart').then(() => {})
	},
	// Asks the user whether to restart into the update; resolves with
	// whether they chose to (the app then quits and starts again).
	promptRestart() {
		return request('app.promptRestart').then((r) => r.restart)
	},
	on(event, listener) {
		emitter.on(event, listener)
		return app
	},
	off(event, listener) {
		emitter.off(event, listener)
		return app
	},
}

export const windows = {
	async create(options = {}) {
		await app.ready()
		const { windowId } = await request('window.create', { url: 'particle://app/', ...options })
		const win = new Window(windowId)
		openWindows.set(windowId, win)
		return win
	},
	all() {
		return [...openWindows.values()]
	},
	get(id) {
		return openWindows.get(id)
	},
}

export const ipc = {
	handle(channel, handler) {
		handlers.set(String(channel), handler)
		return () => handlers.delete(String(channel))
	},
	on(channel, listener) {
		channel = String(channel)
		if (!listeners.has(channel)) listeners.set(channel, new Set())
		listeners.get(channel).add(listener)
		return () => listeners.get(channel).delete(listener)
	},
}

export const dialog = {
	async openFile(win, options = {}) {
		const { paths } = await request('dialog.openFile', { windowId: win.id ?? win, ...options })
		return paths
	},
}

export const shell = {
	// new URL() percent-encodes spaces, quotes, and non-ASCII characters,
	// which the launcher refuses in raw form.
	openExternal: (url) => {
		let href
		try {
			href = new URL(String(url)).href
		} catch {
			href = String(url) // the launcher rejects it with 'denied'
		}
		return request('shell.openExternal', { url: href }).then(() => {})
	},
}

export const clipboard = {
	readText: () => request('clipboard.readText').then((r) => r.text),
	writeText: (text) => request('clipboard.writeText', { text: String(text) }).then(() => {}),
}

const appMenuEmitter = new EventEmitter()

// The application menu bar. set() replaces it (an array of submenus; see
// docs/protocol.md, "Application menu"); needs the core's 'app-menu'
// capability. Event: 'click' with { id }, plus checked for checkboxes and
// window when one of the particle's windows is focused.
export const appMenu = {
	set: (menu) => request('menu.setApplicationMenu', { menu }).then(() => {}),
	on: (event, listener) => {
		appMenuEmitter.on(event, listener)
		return () => appMenuEmitter.off(event, listener)
	},
}

const trayEmitter = new EventEmitter()

// The particle's tray icon. set() creates it or replaces its icon, tooltip,
// and menu; remove() takes it away. Events: 'click', and 'menu-click' with
// { id } or { id, checked } for checkboxes. Rejects with code 'unsupported'
// where the OS or platform has no tray Neutron can use.
export const tray = {
	set: ({ icon, tooltip, menu } = {}) => {
		const params = {}
		if (icon !== undefined) params.icon = String(icon)
		if (tooltip !== undefined) params.tooltip = String(tooltip)
		if (menu !== undefined) params.menu = menu
		return request('tray.set', params).then(() => {})
	},
	remove: () => request('tray.remove').then(() => {}),
	on: (event, listener) => {
		trayEmitter.on(event, listener)
		return () => trayEmitter.off(event, listener)
	},
}

export const notification = {
	show: ({ title, body = '' }) => request('notification.show', { title: String(title), body: String(body) }).then(() => {}),
}

export { NeutronError }
export default { app, windows, ipc, dialog, shell, clipboard, notification, tray, appMenu, Window, NeutronError }
