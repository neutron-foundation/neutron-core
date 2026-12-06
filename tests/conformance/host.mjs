// A protocol client for core host tests: starts a host, speaks the framed
// JSON protocol (docs/protocol.md), and drives pages through the test hooks
// (test.evaluate) or the DevTools endpoint.
import { spawn } from 'node:child_process'

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

// Starts a core host. `--neutron-test-hooks` is always passed; hosts that
// support it report the "test-hooks" capability, others ignore the switch.
export function startHost(exe, args, { debugPort } = {}) {
	const child = spawn(exe, ['--neutron-test-hooks', ...args], { stdio: ['pipe', 'pipe', 'pipe'] })
	let stderr = ''
	child.stderr.on('data', (d) => (stderr += d))
	const exited = new Promise((r) => child.on('exit', (code, signal) => r({ code, signal })))

	let buffer = Buffer.alloc(0)
	let largestFrame = 0
	const waiters = []
	const messages = []
	let nextId = 1
	const pending = new Map()
	const invokeHandlers = new Map()
	let caps = []

	function write(msg) {
		const body = Buffer.from(JSON.stringify(msg))
		const header = Buffer.alloc(4)
		header.writeUInt32LE(body.length)
		child.stdin.write(Buffer.concat([header, body]))
	}
	child.stdin.on('error', () => {})
	child.stdout.on('data', (d) => {
		buffer = Buffer.concat([buffer, d])
		while (buffer.length >= 4) {
			const n = buffer.readUInt32LE(0)
			if (buffer.length < 4 + n) break
			largestFrame = Math.max(largestFrame, n)
			const msg = JSON.parse(buffer.subarray(4, 4 + n).toString())
			buffer = buffer.subarray(4 + n)
			handle(msg)
		}
	})
	function handle(msg) {
		if (msg.method) {
			messages.push(msg)
			const h = invokeHandlers.get(msg.params?.channel)
			if (msg.method !== 'ipc.invoke' || !h) {
				write({ id: msg.id, error: { code: 'no_handler', message: `no handler for ${msg.params?.channel}` } })
				return
			}
			Promise.resolve(h(msg.params)).then(
				(value) => write({ id: msg.id, result: { value } }),
				(e) => write({ id: msg.id, error: { code: 'internal', message: e.message } }),
			)
			return
		}
		if (msg.id !== undefined && pending.has(msg.id)) {
			pending.get(msg.id)(msg)
			pending.delete(msg.id)
			return
		}
		messages.push(msg)
		for (const w of [...waiters]) if (w.test(msg)) (waiters.splice(waiters.indexOf(w), 1), w.resolve(msg))
	}
	// Rejects when the host exits or takes longer than ms to answer.
	function request(method, params = {}, ms = 30000) {
		const id = nextId++
		write({ id, method, params })
		return new Promise((resolve, reject) => {
			const timer = setTimeout(() => (pending.delete(id), reject(new Error(`no response to ${method}`))), ms)
			exited.then(() => (pending.delete(id), reject(new Error(`host exited before answering ${method}`))))
			pending.set(id, (msg) => (clearTimeout(timer), resolve(msg)))
		})
	}
	function waitEvent(test, ms = 15000) {
		const seen = messages.find(test)
		if (seen) return Promise.resolve(seen)
		return new Promise((resolve, reject) => {
			const w = { test, resolve }
			waiters.push(w)
			setTimeout(() => reject(new Error('timed out waiting for event')), ms)
		})
	}
	async function hello() {
		const msg = await waitEvent((m) => m.event === 'core.hello')
		caps = msg.params.capabilities ?? []
		return msg
	}

	// Evaluates `script` in the main frame of a window once its URL starts
	// with urlPrefix. Returns { value } or { error }.
	async function hookEvaluate(windowId, urlPrefix, script) {
		for (let i = 0; i < 100; i++) {
			// A probe sent while a document is being replaced can go unanswered.
			const href = await request('test.evaluate', { windowId, script: 'location.href' }, 2000).catch(() => null)
			if (String(href?.result?.value).startsWith(urlPrefix)) {
				const r = await request('test.evaluate', { windowId, script })
				return r.error ? { error: r.error.message } : { value: r.result?.value }
			}
			await sleep(100)
		}
		throw new Error(`no page at ${urlPrefix}`)
	}
	async function devtoolsEvaluate(urlPrefix, expression) {
		for (let i = 0; i < 100; i++) {
			try {
				const list = await (await fetch(`http://127.0.0.1:${debugPort}/json/list`)).json()
				const t = list.find((t) => t.type === 'page' && t.url.startsWith(urlPrefix))
				if (t) {
					const ws = new WebSocket(t.webSocketDebuggerUrl)
					await new Promise((r, j) => ((ws.onopen = r), (ws.onerror = j)))
					const reply = new Promise((r) => (ws.onmessage = (m) => r(JSON.parse(m.data))))
					ws.send(JSON.stringify({ id: 1, method: 'Runtime.evaluate', params: { expression, awaitPromise: true, returnByValue: true } }))
					const msg = await reply
					ws.close()
					if (msg.result?.exceptionDetails) return { error: msg.result.exceptionDetails.exception?.description ?? 'exception' }
					return { value: msg.result?.result?.value }
				}
			} catch {}
			await sleep(200)
		}
		throw new Error(`no page at ${urlPrefix}`)
	}
	// The page driver: test hooks when the host has them, else DevTools,
	// else null.
	const driver = () => (caps.includes('test-hooks') ? 'test-hooks' : caps.includes('devtools') && debugPort ? 'devtools' : null)
	function evaluate(windowId, urlPrefix, script) {
		return driver() === 'test-hooks' ? hookEvaluate(windowId, urlPrefix, script) : devtoolsEvaluate(urlPrefix, script)
	}

	return {
		child,
		exited,
		messages,
		invokeHandlers,
		stderr: () => stderr,
		caps: () => caps,
		// The largest frame the host has sent, in bytes.
		largestFrame: () => largestFrame,
		driver,
		hello,
		request,
		waitEvent,
		evaluate,
		devtoolsEvaluate,
	}
}
