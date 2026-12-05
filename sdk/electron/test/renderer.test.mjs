// Runs sdk/electron/renderer.js in a fresh context with a fake window.neutron.
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import vm from 'node:vm'

const source = readFileSync(new URL('../renderer.js', import.meta.url), 'utf8')

function page({ invoke } = {}) {
	const calls = []
	const listeners = new Map()
	const neutron = {
		particle: { id: 'dev.neutron.test' },
		invoke(channel, payload) {
			calls.push(['invoke', channel, payload])
			return invoke ? invoke(channel, payload) : Promise.resolve(null)
		},
		send(channel, payload) {
			calls.push(['send', channel, payload])
		},
		on(channel, listener) {
			if (!listeners.has(channel)) listeners.set(channel, new Set())
			listeners.get(channel).add(listener)
			return () => listeners.get(channel).delete(listener)
		},
	}
	const window = { neutron }
	window.window = window
	const context = vm.createContext(window)
	vm.runInContext(source, context, { filename: 'renderer.js' })
	const emit = (channel, payload) => {
		for (const l of [...(listeners.get(channel) ?? [])]) l(payload)
	}
	const count = (channel) => listeners.get(channel)?.size ?? 0
	return { window, calls, emit, count, run: (code) => vm.runInContext(code, context) }
}

test('defines window.neutronElectron with ipcRenderer and contextBridge', () => {
	const { window } = page()
	assert.equal(typeof window.neutronElectron.ipcRenderer.invoke, 'function')
	assert.equal(typeof window.neutronElectron.contextBridge.exposeInMainWorld, 'function')
	assert.ok(Object.isFrozen(window.neutronElectron))
})

test('throws on a page without window.neutron', () => {
	const window = {}
	window.window = window
	assert.throws(() => vm.runInNewContext(source, window), /window\.neutron is missing/)
})

test('invoke and send encode the arguments as an array payload', async () => {
	const { window, calls } = page({ invoke: (channel, payload) => Promise.resolve(payload[0] + payload[1]) })
	const { ipcRenderer } = window.neutronElectron
	assert.equal(await ipcRenderer.invoke('add', 2, 3), 5)
	ipcRenderer.send('note', 'a', { b: 1 })
	ipcRenderer.send('empty')
	assert.deepEqual(JSON.parse(JSON.stringify(calls)), [
		['invoke', 'add', [2, 3]],
		['send', 'note', ['a', { b: 1 }]],
		['send', 'empty', []],
	])
})

test('trailing undefined arguments are dropped so default parameters apply', () => {
	const { window, calls } = page()
	window.neutronElectron.ipcRenderer.send('x', 1, undefined, 2, undefined, undefined)
	assert.deepEqual(JSON.parse(JSON.stringify(calls)), [['send', 'x', [1, null, 2]]])
})

test('invoke rejects with the handler error like Electron', async () => {
	const { window } = page({ invoke: () => Promise.reject(new Error('kaboom')) })
	await assert.rejects(window.neutronElectron.ipcRenderer.invoke('boom'), { message: "Error invoking remote method 'boom': Error: kaboom" })
})

test('on unpacks the payload into (event, ...args); off, once, removeAllListeners unsubscribe', () => {
	const { window, emit, count } = page()
	const { ipcRenderer } = window.neutronElectron
	const got = []
	const listener = (event, ...args) => got.push([event.sender === ipcRenderer, ...args])
	ipcRenderer.on('push', listener)
	emit('push', ['a', 2])
	emit('push', 'single') // a payload sent by plain neutron code
	emit('push', null)
	assert.deepEqual(got, [[true, 'a', 2], [true, 'single'], [true]])
	ipcRenderer.removeListener('push', listener)
	assert.equal(count('push'), 0)
	emit('push', ['ignored'])
	assert.equal(got.length, 3)

	const once = []
	ipcRenderer.once('one', (e, n) => once.push(n))
	emit('one', [1])
	emit('one', [2])
	assert.deepEqual(once, [1])
	assert.equal(count('one'), 0)

	// once() after on() with the same function removes the once registration.
	const both = []
	const f = (e, n) => both.push(n)
	ipcRenderer.on('both', f).once('both', f)
	emit('both', [1])
	emit('both', [2])
	assert.deepEqual(both, [1, 1, 2])
	assert.equal(count('both'), 1)
	ipcRenderer.removeAllListeners('both')

	ipcRenderer.on('x', () => {}).on('x', () => {}).on('y', () => {})
	ipcRenderer.removeAllListeners('x')
	assert.equal(count('x'), 0)
	assert.equal(count('y'), 1)
	ipcRenderer.removeAllListeners()
	assert.equal(count('y'), 0)
})

test('unsupported ipcRenderer methods throw', () => {
	const { ipcRenderer } = page().window.neutronElectron
	assert.throws(() => ipcRenderer.sendSync('x'), /ipcRenderer\.sendSync is not supported by Neutron yet/)
	assert.throws(() => ipcRenderer.postMessage('x'), /ipcRenderer\.postMessage is not supported by Neutron yet/)
})

test('contextBridge.exposeInMainWorld assigns a read-only property on window', () => {
	const p = page()
	const { contextBridge, ipcRenderer } = p.window.neutronElectron
	contextBridge.exposeInMainWorld('api', { add: (a, b) => ipcRenderer.invoke('add', a, b) })
	assert.equal(typeof p.run('window.api.add'), 'function')
	p.run('window.api = null')
	assert.notEqual(p.window.api, null)
	p.run('window.api.add = () => "replaced"')
	assert.notEqual(p.run('window.api.add(1, 2)'), 'replaced')
	assert.throws(() => contextBridge.exposeInMainWorld('api', {}), /existing property/)
	assert.throws(() => contextBridge.exposeInMainWorld('neutron', {}), /existing property/)
})
