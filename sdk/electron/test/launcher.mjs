// A fake Neutron launcher for tests: starts a backend the way the Node
// runtime core does (`node --import sdk/js/register.mjs <entry>`) and plays
// the launcher side of docs/backend-api.md over its stdin and stdout.
import { spawn } from 'node:child_process'
import { EventEmitter, once } from 'node:events'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..')
export const register = path.join(repo, 'sdk/js/register.mjs')

export function encode(message) {
	const body = Buffer.from(JSON.stringify(message))
	const header = Buffer.alloc(4)
	header.writeUInt32LE(body.length)
	return Buffer.concat([header, body])
}

export class FakeLauncher extends EventEmitter {
	// dir: particle directory (the backend's cwd); entry: script in it.
	constructor(dir, entry, { info = {}, env = {} } = {}) {
		super()
		this.info = { id: 'dev.neutron.test', name: 'Test', version: '1.2.3', dataDir: '/data/test', engine: 'chromium', engineVersion: '156.0.0.0', capabilities: ['window', 'webview', 'ipc', 'dialog'], ...info }
		this.received = [] // every message the backend sent, in order
		this.stderr = ''
		this.garbage = [] // problems with the protocol stream
		this.nextWindowId = 100
		this.nextId = 1
		this.pending = new Map()
		this.clipboard = ''
		this.dialogPaths = ['/home/u/a.txt', '/home/u/b.txt']
		this.quitRequested = false
		// Optional per-method overrides: method -> (params, message) => result | throws {code, message}
		this.answers = {}
		this.child = spawn(process.execPath, ['--import', register, entry], { cwd: dir, stdio: ['pipe', 'pipe', 'pipe'], env: { ...process.env, ...env } })
		this.exited = once(this.child, 'exit').then(([code, signal]) => ({ code, signal }))
		let buffer = Buffer.alloc(0)
		this.child.stdout.on('data', (chunk) => {
			buffer = Buffer.concat([buffer, chunk])
			while (buffer.length >= 4) {
				const n = buffer.readUInt32LE(0)
				if (n > 16 * 1024 * 1024) {
					this.garbage.push(`oversized frame header ${n}: ${JSON.stringify(buffer.subarray(0, 64).toString())}`)
					buffer = Buffer.alloc(0)
					return
				}
				if (buffer.length < 4 + n) break
				const text = buffer.subarray(4, 4 + n).toString()
				buffer = buffer.subarray(4 + n)
				let message
				try {
					message = JSON.parse(text)
				} catch {
					this.garbage.push(`invalid JSON frame: ${JSON.stringify(text.slice(0, 80))}`)
					continue
				}
				this.received.push(message)
				this.emit('message', message)
				if (message.method) this.#answer(message)
				else if (this.pending.has(message.id)) {
					const { resolve } = this.pending.get(message.id)
					this.pending.delete(message.id)
					resolve(message)
				}
			}
		})
		this.child.stderr.on('data', (chunk) => {
			this.stderr += chunk
			this.emit('stderr')
		})
	}

	write(message) {
		if (!this.child.stdin.writable) return
		this.child.stdin.write(encode(message))
	}
	event(event, params = {}) {
		this.write({ event, params })
	}
	// Sends a request to the backend and resolves with its whole response.
	request(method, params = {}) {
		const id = this.nextId++
		this.write({ id, method, params })
		return new Promise((resolve) => this.pending.set(id, { resolve }))
	}
	ready() {
		this.event('app.ready', this.info)
	}
	invoke(windowId, channel, payload, origin = 'particle://app') {
		return this.request('ipc.invoke', { windowId, channel, payload, origin })
	}
	message(windowId, channel, payload, origin = 'particle://app') {
		this.event('ipc.message', { windowId, channel, payload, origin })
	}

	#answer({ id, method, params }) {
		const respond = (result) => this.write({ id, result })
		const fail = (code, message) => this.write({ id, error: { code, message } })
		if (this.answers[method]) {
			try {
				respond(this.answers[method](params) ?? {})
			} catch (e) {
				fail(e.code ?? 'internal', e.message)
			}
			return
		}
		switch (method) {
			case 'window.create':
				return respond({ windowId: this.nextWindowId++ })
			case 'window.close':
				respond({})
				// The host closes the window and reports it.
				return setImmediate(() => this.event('window.closed', { windowId: params.windowId }))
			case 'window.setTitle':
			case 'window.focus':
			case 'webview.navigate':
			case 'webview.executeScript':
			case 'ipc.send':
			case 'tray.set':
			case 'tray.remove':
			case 'menu.setApplicationMenu':
				return respond({})
			case 'menu.popup':
				return respond({}) // dismissed
			case 'dialog.openFile':
				return respond({ paths: params.multiple ? this.dialogPaths : this.dialogPaths.slice(0, 1) })
			case 'app.info':
				return respond(this.info)
			case 'app.quit':
				this.quitRequested = true
				respond({})
				return setImmediate(() => this.child.stdin.end())
			case 'app.restart':
				this.restartRequested = true
				respond({})
				return setImmediate(() => this.child.stdin.end())
			case 'app.promptRestart':
				return respond({ restart: false })
			case 'shell.openExternal':
				if (!/^(https?|mailto):/.test(params.url)) return fail('denied', `${params.url} is not allowed`)
				return respond({})
			case 'clipboard.readText':
				return respond({ text: this.clipboard })
			case 'clipboard.writeText':
				this.clipboard = params.text
				return respond({})
			default:
				return fail('unknown_method', method)
		}
	}

	// Resolves with the first message the backend sent (now or later) that
	// matches `predicate`.
	waitFor(predicate, timeout = 5000) {
		const found = this.received.find(predicate)
		if (found) return Promise.resolve(found)
		return new Promise((resolve, reject) => {
			const timer = setTimeout(() => {
				this.off('message', on)
				reject(new Error(`timed out waiting for a message; received ${JSON.stringify(this.received)}\nstderr:\n${this.stderr}`))
			}, timeout)
			const on = (m) => {
				if (!predicate(m)) return
				clearTimeout(timer)
				this.off('message', on)
				resolve(m)
			}
			this.on('message', on)
		})
	}
	waitForRequest(method, timeout) {
		return this.waitFor((m) => m.method === method, timeout)
	}
	// Resolves when stderr has a "fixture: <text>" line starting with `text`;
	// with the line's text after "fixture: ".
	waitForLine(text, timeout = 5000) {
		const find = () => this.stderr.split('\n').find((l) => l.startsWith(`fixture: ${text}`))?.slice('fixture: '.length)
		const found = find()
		if (found !== undefined) return Promise.resolve(found)
		return new Promise((resolve, reject) => {
			const timer = setTimeout(() => {
				this.off('stderr', on)
				reject(new Error(`timed out waiting for "fixture: ${text}"; stderr:\n${this.stderr}`))
			}, timeout)
			const on = () => {
				const line = find()
				if (line === undefined) return
				clearTimeout(timer)
				this.off('stderr', on)
				resolve(line)
			}
			this.on('stderr', on)
		})
	}
	lines() {
		return this.stderr.split('\n').filter((l) => l.startsWith('fixture: ')).map((l) => l.slice(9))
	}
	kill() {
		this.child.kill()
		return this.exited
	}
}
