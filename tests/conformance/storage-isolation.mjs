// Checks that two particles on the same core do not share web storage: each
// keeps its own localStorage for the same origin (particle://app), and a
// particle's storage persists in its own profile across restarts.
//   node tests/conformance/storage-isolation.mjs <core host executable> [extra host switches...]
// Needs a host with the "test-hooks" capability and a display on Linux.
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { startHost, sleep } from './host.mjs'

const [hostExe, ...extra] = process.argv.slice(2)
let failed = false
const report = (ok, name, detail = '') => {
	if (!ok) failed = true
	console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`)
}

const work = mkdtempSync(join(tmpdir(), 'neutron-storage-'))
const content = join(work, 'content')
mkdirSync(content)
writeFileSync(join(content, 'index.html'), '<!doctype html><title>storage</title>')

const hosts = []
async function open(particle) {
	const host = startHost(hostExe, [
		`--neutron-particle=${particle}`,
		`--neutron-profile=${join(work, particle)}`,
		`--neutron-content=${content}`,
		...extra,
	])
	hosts.push(host)
	await host.hello()
	if (!host.caps().includes('test-hooks')) throw new Error('the host has no test-hooks capability')
	const windowId = (await host.request('window.create', { url: 'particle://app/', show: false })).result?.windowId
	await host.waitEvent((m) => m.event === 'webview.loaded' && m.params.windowId === windowId)
	return { host, run: async (script) => (await host.evaluate(windowId, 'particle://app/', script)).value }
}
async function quit(p) {
	await p.host.request('app.quit')
	await Promise.race([p.host.exited, sleep(10000)])
}

try {
	const a = await open('dev.neutron.storage-a')
	const b = await open('dev.neutron.storage-b')
	await a.run(`localStorage.setItem('owner', 'a'); 1`)
	await b.run(`localStorage.setItem('owner', 'b'); 1`)
	const seenByA = await a.run(`localStorage.getItem('owner')`)
	const seenByB = await b.run(`localStorage.getItem('owner')`)
	report(seenByA === 'a' && seenByB === 'b', 'two running particles keep separate localStorage for the same origin', `a sees ${seenByA}, b sees ${seenByB}`)

	await quit(a)
	await quit(b)
	let again = await open('dev.neutron.storage-a')
	const persisted = await again.run(`localStorage.getItem('owner')`)
	report(persisted === 'a', "a restarted particle finds its own localStorage in its profile", `sees ${persisted}`)
	// A value written just before app.quit is kept: the host lets the engine
	// save storage before it exits. Several rounds, as losing it is a race.
	const lost = []
	for (let round = 1; round <= 5; round++) {
		await again.run(`localStorage.setItem('round', '${round}'); 1`)
		await quit(again)
		again = await open('dev.neutron.storage-a')
		const seen = await again.run(`localStorage.getItem('round')`)
		if (seen !== String(round)) lost.push(`round ${round} saw ${seen}`)
	}
	report(lost.length === 0, 'a value written right before app.quit survives the restart', lost.join(', ') || '5 rounds')
	const fresh = await open('dev.neutron.storage-c')
	const empty = await fresh.run(`localStorage.getItem('owner')`)
	report(empty === null, 'a new particle starts with empty localStorage', `sees ${empty}`)
	await quit(again)
	await quit(fresh)
} catch (e) {
	report(false, 'storage isolation run crashed', e.message)
	for (const h of hosts) console.log(h.stderr().slice(-2000))
} finally {
	for (const h of hosts) h.child.kill('SIGKILL')
	await sleep(500)
	rmSync(work, { recursive: true, force: true, maxRetries: 5 })
}
process.exit(failed ? 1 : 0)
