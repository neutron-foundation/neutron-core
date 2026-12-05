// Electron renderer helpers for Neutron pages: ipcRenderer and contextBridge
// over window.neutron. A plain script with no imports; copy it into the
// particle's content directory and load it before the page's own scripts:
//   <script src="neutron-electron.js"></script>
// It defines window.neutronElectron = { ipcRenderer, contextBridge }.
//
// window.neutron only exists on particle://app and the manifest's allowed
// origins, so this is not a sandbox boundary: every script on such a page,
// including third-party ones, can use these helpers. See docs/electron.md.
;(function () {
	'use strict'
	const neutron = window.neutron
	if (!neutron) throw new Error('neutron-electron: window.neutron is missing; this page\'s origin has no Neutron bridge')

	// Wire encoding, shared with sdk/electron/index.cjs: the payload is the
	// argument array. A payload that is not an array is one argument; null is
	// no arguments.
	const unpack = (payload) => (Array.isArray(payload) ? payload : payload == null ? [] : [payload])
	const notSupported = (name) => new Error(`${name} is not supported by Neutron yet (see docs/electron.md)`)

	const subscriptions = new Map() // channel -> [{ listener, unsubscribe }]

	function add(channel, listener, once) {
		channel = String(channel)
		if (typeof listener !== 'function') throw new TypeError('ipcRenderer: listener must be a function')
		const entry = { listener, unsubscribe: null }
		entry.unsubscribe = neutron.on(channel, (payload) => {
			if (once) remove(channel, listener)
			listener({ sender: ipcRenderer, senderId: 0, ports: [] }, ...unpack(payload))
		})
		if (!subscriptions.has(channel)) subscriptions.set(channel, [])
		subscriptions.get(channel).push(entry)
		return ipcRenderer
	}

	function remove(channel, listener) {
		channel = String(channel)
		const list = subscriptions.get(channel)
		const i = list ? list.findIndex((e) => e.listener === listener) : -1
		if (i < 0) return ipcRenderer
		list[i].unsubscribe()
		list.splice(i, 1)
		if (list.length === 0) subscriptions.delete(channel)
		return ipcRenderer
	}

	const ipcRenderer = {
		invoke(channel, ...args) {
			return Promise.resolve(neutron.invoke(String(channel), args)).catch((e) => {
				throw new Error(`Error invoking remote method '${channel}': Error: ${(e && e.message) || e}`)
			})
		},
		send(channel, ...args) {
			neutron.send(String(channel), args)
		},
		on: (channel, listener) => add(channel, listener, false),
		addListener: (channel, listener) => add(channel, listener, false),
		once: (channel, listener) => add(channel, listener, true),
		off: remove,
		removeListener: remove,
		removeAllListeners(channel) {
			for (const c of channel === undefined ? [...subscriptions.keys()] : [String(channel)])
				for (const { listener } of [...(subscriptions.get(c) || [])]) remove(c, listener)
			return ipcRenderer
		},
		sendSync() {
			throw notSupported('ipcRenderer.sendSync')
		},
		sendToHost() {
			throw notSupported('ipcRenderer.sendToHost')
		},
		postMessage() {
			throw notSupported('ipcRenderer.postMessage')
		},
	}

	// Neutron pages have no isolated preload world, so this only defines a
	// read-only property on window. Like Electron, it refuses to overwrite one.
	const contextBridge = {
		exposeInMainWorld(key, api) {
			key = String(key)
			if (key in window) throw new Error(`Cannot bind an API on top of an existing property on the window object: ${key}`)
			Object.defineProperty(window, key, { value: api, enumerable: true })
		},
		exposeInIsolatedWorld() {
			throw notSupported('contextBridge.exposeInIsolatedWorld')
		},
	}

	Object.defineProperty(window, 'neutronElectron', {
		value: Object.freeze({ ipcRenderer: Object.freeze(ipcRenderer), contextBridge: Object.freeze(contextBridge) }),
		enumerable: true,
	})
})()
