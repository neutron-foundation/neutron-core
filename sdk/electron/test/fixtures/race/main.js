// The launcher answers window.create and reports the load and close in the
// same read; the window must still see both events.
const { app, BrowserWindow } = require('electron')
const report = (line) => process.stderr.write(`fixture: ${line}\n`)
app.on('window-all-closed', () => {
	report('window-all-closed')
	app.quit()
})
app.whenReady().then(() => {
	const win = new BrowserWindow({ show: false })
	win.once('ready-to-show', () => report('ready-to-show'))
	win.on('closed', () => report('closed'))
	win.loadFile('index.html').then(() => report('loadFile resolved'))
})
