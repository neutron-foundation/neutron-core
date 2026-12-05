// Backend of the Counter example: owns the count, persists it in the
// particle's data directory, and pushes changes to its window.
import { app, windows, ipc } from '@neutron/api'
import { readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

const info = await app.ready()
const file = join(info.dataDir, 'count.json')
let count = 0
try {
	count = JSON.parse(readFileSync(file, 'utf8')).count
} catch {}

const win = await windows.create({ title: `Counter on ${info.engine} ${info.engineVersion}`, width: 480, height: 320 })

ipc.handle('count.get', () => count)
ipc.handle('count.add', (n) => {
	if (!Number.isInteger(n)) throw new Error('n must be an integer')
	count += n
	writeFileSync(file, JSON.stringify({ count }))
	win.send('count.changed', count)
	console.log(`count is now ${count}`) // goes to stderr, not the protocol
	return count
})
