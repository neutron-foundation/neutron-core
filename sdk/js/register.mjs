// Preloaded by the Node runtime core (`node --import <this file> main.js`)
// so a backend can import '@neutron/api', and the Electron shim as
// 'electron', without installing them. Works for import and require.
import Module from 'node:module'
import { existsSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const builtins = {
	'@neutron/api': new URL('./index.mjs', import.meta.url),
	electron: new URL('../electron/index.cjs', import.meta.url),
	// Electron's main-process subpaths. electron/renderer is not mapped:
	// renderer modules do not exist in the backend.
	'electron/main': new URL('../electron/index.cjs', import.meta.url),
	'electron/common': new URL('../electron/index.cjs', import.meta.url),
}
const available = Object.fromEntries(
	Object.entries(builtins)
		.filter(([, url]) => existsSync(fileURLToPath(url)))
		.map(([name, url]) => [name, url.href]),
)

if (typeof Module.registerHooks === 'function') {
	// Node 22.15 and later: synchronous hooks that cover import and require.
	Module.registerHooks({
		resolve(specifier, context, next) {
			if (Object.hasOwn(available, specifier)) return { url: available[specifier], shortCircuit: true }
			return next(specifier, context)
		},
	})
} else {
	Module.register('./hooks.mjs', import.meta.url, { data: available })
	// Older hooks do not see require(); map bare names for CommonJS too.
	const resolve = Module._resolveFilename
	Module._resolveFilename = function (request, ...rest) {
		if (Object.hasOwn(available, request)) return fileURLToPath(available[request])
		return resolve.call(this, request, ...rest)
	}
}

// Load the SDK now so its stdout redirect is in place before the backend
// prints anything; otherwise early output corrupts the protocol stream.
await import('./index.mjs')
