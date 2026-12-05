// Backend of the Counter example: owns the count, persists it in the
// particle's data directory, and pushes changes to its window.
import { app, appMenu, windows, ipc } from '@neutron/api'
import { readFileSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'

const info = await app.ready()
const file = join(info.dataDir, 'count.json')
let count = 0
try {
	count = JSON.parse(readFileSync(file, 'utf8')).count
} catch {}

const win = await windows.create({ title: `Counter on ${info.engine} ${info.engineVersion}`, width: 480, height: 320 })

function setCount(n) {
	count = n
	writeFileSync(file, JSON.stringify({ count }))
	win.send('count.changed', count)
	console.log(`count is now ${count}`) // goes to stderr, not the protocol
	return count
}

ipc.handle('count.get', () => count)
ipc.handle('count.add', (n) => {
	if (!Number.isInteger(n)) throw new Error('n must be an integer')
	return setCount(count + n)
})

// A menu bar, on cores that have one.
if (info.capabilities.includes('app-menu')) {
	await appMenu.set([{ label: 'Count', submenu: [{ id: 'add', label: 'Add One', accelerator: 'CmdOrCtrl+Shift+A' }, { id: 'reset', label: 'Reset' }] }])
	appMenu.on('click', ({ id }) => setCount(id === 'add' ? count + 1 : 0))
}
