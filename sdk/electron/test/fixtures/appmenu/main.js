// Electron's application menu, run against the fake launcher. Sets the
// menu before ready, as some apps do. Reports on stderr as "fixture: ..."
const { app, BrowserWindow, Menu, ipcMain } = require('electron')

const report = (line) => process.stderr.write(`fixture: ${line}\n`)
let win = null

Menu.setApplicationMenu(
	Menu.buildFromTemplate([
		{ role: 'appMenu' },
		{
			label: 'File',
			submenu: [
				{ label: 'New Chat', accelerator: 'CmdOrCtrl+N', click: (item, w) => report(`new window ${w === win}`) },
				{ label: 'Mute', type: 'checkbox', checked: true, click: (item) => report(`mute ${item.checked}`) },
				{ role: 'toggleDevTools' },
				{ label: 'Quit Now', role: 'quit', accelerator: 'Ctrl+Q' },
				// Electron accepts these; the shim tidies or drops them.
				{ label: 'Spaced', accelerator: 'Cmd + Shift + S' },
				{ label: 'Zoom In', accelerator: 'CmdOrCtrl++' },
				{ label: 'Numpad', accelerator: 'numadd' },
				{ label: 'None', accelerator: null },
			],
		},
		{ role: 'editMenu' },
		{ role: 'help', submenu: [{ label: 'Docs' }] },
		{ label: 'Loose', click: () => {} },
	]),
)

// Replaces the menu with one the fake launcher may refuse.
ipcMain.on('replace', () => Menu.setApplicationMenu(Menu.buildFromTemplate([{ label: 'Other', submenu: [{ label: 'Gone' }] }])))

app.whenReady().then(async () => {
	win = new BrowserWindow({ title: 'Menu Bar' })
	await win.loadFile('index.html')
	report('loaded')
})
