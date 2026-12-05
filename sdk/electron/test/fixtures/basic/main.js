// A typical Electron main.js, run against the fake launcher. Reports what it
// sees on stderr as "fixture: ..." lines.
const electron = require('electron')
const { app, BrowserWindow, ipcMain, dialog, shell, clipboard, nativeImage } = electron

const report = (line) => process.stderr.write(`fixture: ${line}\n`)
console.log('console.log output must not reach the protocol stream')
process.stdout.write('neither must a direct stdout write\n')

report(`resolved ${require.resolve('electron')}`)
report(`isReady before ${app.isReady()}`)

try {
	nativeImage.createFromPath('icon.png')
} catch (e) {
	report(`nativeImage threw ${e.message}`)
}
try {
	app.dock
} catch (e) {
	report(`app.dock threw ${e.message}`)
}

app.on('ready', () => report('ready event'))
app.on('before-quit', () => report('before-quit'))
app.on('window-all-closed', () => report('window-all-closed'))

ipcMain.handle('add', (event, a, b) => {
	report(`add sender ${event.sender.id} origin ${event.senderFrame.origin}`)
	return a + b
})
ipcMain.handle('boom', () => {
	throw new Error('kaboom')
})
ipcMain.handle('none', (event, ...args) => args.length)
ipcMain.handle('temporary', () => 'here')
ipcMain.removeHandler('temporary')
ipcMain.handle('clipboard', async (event, text) => {
	await clipboard.writeText(text)
	return clipboard.readText()
})
ipcMain.handle('open', async (event) => dialog.showOpenDialog(BrowserWindow.fromWebContents(event.sender), { title: 'Pick', properties: ['openFile', 'multiSelections'] }))
ipcMain.handle('external', (event, url) => shell.openExternal(url))
ipcMain.handle('exec', (event, code) => event.sender.executeJavaScript(code))
ipcMain.handle('title', (event, title) => {
	const win = BrowserWindow.fromWebContents(event.sender)
	win.setTitle(title)
	return win.getTitle()
})
ipcMain.handle('focus', (event) => BrowserWindow.fromWebContents(event.sender).focus())
ipcMain.handle('whoami', (event) => event.senderFrame)
// Each probe must throw; the handler returns the messages, or 'no throw'.
ipcMain.handle('probe', (event) => {
	const win = BrowserWindow.fromWebContents(event.sender)
	const probes = {
		guardEvent: () => win.webContents.on('will-navigate', () => {}),
		appGuardEvent: () => app.on('web-contents-created', () => {}),
		setUnknown: () => {
			win.fullScreen = true
		},
		truthyNode: () => new BrowserWindow({ webPreferences: { nodeIntegration: 1 } }),
		partition: () => new BrowserWindow({ webPreferences: { partition: 'persist:x' } }),
		devToolsOff: () => new BrowserWindow({ webPreferences: { devTools: false } }),
		unknownExport: () => require('electron').remote,
	}
	const out = {}
	for (const [name, fn] of Object.entries(probes)) {
		try {
			fn()
			out[name] = 'no throw'
		} catch (e) {
			out[name] = e.message
		}
	}
	return out
})
ipcMain.handle('load', (event, url) => BrowserWindow.fromWebContents(event.sender).loadURL(url).then(() => 'loaded'))

ipcMain.on('ping', (event, x, y) => event.reply('pong', x, y))
const onceListener = (event, n) => report(`once ${n}`)
ipcMain.once('once', onceListener)
const removed = () => report('removed listener ran')
ipcMain.on('removed', removed)
ipcMain.removeListener('removed', removed)
ipcMain.on('broadcast', (event, text) => {
	for (const w of BrowserWindow.getAllWindows()) w.webContents.send('news', text, w.id)
})

app.whenReady().then(async () => {
	report(`whenReady ${app.isReady()} name ${app.getName()} version ${app.getVersion()} userData ${app.getPath('userData')}`)
	report(`singleInstanceLock ${app.requestSingleInstanceLock()}`)
	try {
		new BrowserWindow({ webPreferences: { nodeIntegration: true } })
	} catch (e) {
		report(`nodeIntegration threw ${e.message}`)
	}
	try {
		new BrowserWindow({ webPreferences: { contextIsolation: false } })
	} catch (e) {
		report(`contextIsolation threw ${e.message}`)
	}
	try {
		new BrowserWindow({ webPreferences: { preload: __dirname + '/preload.js' } })
	} catch (e) {
		report(`preload threw ${e.message}`)
	}

	const win = new BrowserWindow({ width: 900, height: 640, title: 'Chat', webPreferences: { contextIsolation: true, nodeIntegration: false } })
	win.on('closed', () => report(`closed ${win.id}`))
	win.webContents.on('did-finish-load', () => report(`did-finish-load ${win.webContents.getURL()}`))
	report(`fromId ${BrowserWindow.fromId(win.id) === win} all ${BrowserWindow.getAllWindows().length}`)
	await win.loadFile('index.html')
	report('loadFile resolved')
	win.webContents.send('hello', 'a', 2)
})
