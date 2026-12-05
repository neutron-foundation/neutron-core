// Electron's application menu, run against the fake launcher. Sets the
// menu before ready, as some apps do. Reports on stderr as "fixture: ..."
const { app, BrowserWindow, Menu } = require('electron')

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
			],
		},
		{ role: 'editMenu' },
		{ label: 'Loose', click: () => {} },
	]),
)

app.whenReady().then(async () => {
	win = new BrowserWindow({ title: 'Menu Bar' })
	await win.loadFile('index.html')
	report('loaded')
})
