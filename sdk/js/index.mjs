// @neutron/api: the backend SDK. Talks to the Neutron launcher over this
// process's stdin and stdout with the framing from docs/protocol.md. See
// docs/backend-api.md.
import { EventEmitter } from 'node:events'

const out = process.stdout
const writeFrame = out.write.bind(out)
// Anything else the backend prints must not reach the protocol channel.
out.write = process.stderr.write.bind(process.stderr)

let nextId = 1
const pending = new Map()
const handlers = new Map()
const listeners = new Map()
const openWindows = new Map()
const emitter = new EventEmitter()
let readyInfo = null
const readyWaiters = []

function send(message) {
	const body = Buffer.from(JSON.stringify(message))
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
		case 'ipc.message':
			for (const l of [...(listeners.get(params.channel) ?? [])])
				l(params.payload, { windowId: params.windowId, origin: params.origin, window: openWindows.get(params.windowId) })
			break
		case 'webview.loaded':
			openWindows.get(params.windowId)?.emit('loaded', { url: params.url })
			break
		case 'window.closed': {
			const win = openWindows.get(params.windowId)
			openWindows.delete(params.windowId)
			win?.emit('closed')
			if (openWindows.size === 0) {
				if (emitter.listenerCount('window-all-closed') > 0) emitter.emit('window-all-closed')
				else app.quit()
			}
			break
		}
	}
}

let buffer = Buffer.alloc(0)
process.stdin.on('data', (chunk) => {
	buffer = Buffer.concat([buffer, chunk])
	while (buffer.length >= 4) {
		const n = buffer.readUInt32LE(0)
		if (buffer.length < 4 + n) break
		const message = JSON.parse(buffer.subarray(4, 4 + n).toString())
		buffer = buffer.subarray(4 + n)
		if (message.method) onRequest(message)
		else if (message.event) onEvent(message)
		else if (pending.has(message.id)) {
			const { resolve, reject } = pending.get(message.id)
			pending.delete(message.id)
			if (message.error) reject(new NeutronError(message.error))
			else resolve(message.result ?? {})
		}
	}
})
// The launcher closes stdin when the app is quitting.
process.stdin.on('end', () => {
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
	openExternal: (url) => request('shell.openExternal', { url: String(url) }).then(() => {}),
}

export const clipboard = {
	readText: () => request('clipboard.readText').then((r) => r.text),
	writeText: (text) => request('clipboard.writeText', { text: String(text) }).then(() => {}),
}

export const notification = {
	show: ({ title, body = '' }) => request('notification.show', { title: String(title), body: String(body) }).then(() => {}),
}

export { NeutronError }
export default { app, windows, ipc, dialog, shell, clipboard, notification, Window, NeutronError }
