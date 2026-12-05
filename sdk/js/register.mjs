// Preloaded by the Node runtime core (`node --import <this file> main.js`)
// so a backend can import '@neutron/api', and the Electron shim as
// 'electron', without installing them. Works for import and require.
import { register } from 'node:module'
import Module from 'node:module'
import { existsSync } from 'node:fs'
import { fileURLToPath } from 'node:url'

const builtins = {
	'@neutron/api': new URL('./index.mjs', import.meta.url),
	electron: new URL('../electron/index.cjs', import.meta.url),
}
const available = Object.fromEntries(Object.entries(builtins).filter(([, url]) => existsSync(fileURLToPath(url))).map(([k, url]) => [k, url.href]))

register('./hooks.mjs', import.meta.url, { data: available })

// require() does not go through the hooks above for bare names in every
// Node version, so map them for CommonJS too.
const resolve = Module._resolveFilename
Module._resolveFilename = function (request, ...rest) {
	if (Object.hasOwn(available, request)) return fileURLToPath(available[request])
	return resolve.call(this, request, ...rest)
}
