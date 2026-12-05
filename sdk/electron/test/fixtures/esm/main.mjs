// ES module backend with no 'window-all-closed' listener: closing the last
// window must quit the app.
import { app, BrowserWindow } from 'electron'
import path from 'node:path'

const report = (line) => process.stderr.write(`fixture: ${line}\n`)
app.on('before-quit', () => report('before-quit'))
app.on('quit', () => report('quit'))

await app.whenReady()
const win = new BrowserWindow({ show: false })
win.on('closed', () => report('closed'))
await win.loadFile(path.join(import.meta.dirname, 'web', 'deep', 'page.html'), { query: { a: '1 2' }, hash: 'top' })
report('loaded')
