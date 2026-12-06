// Electron's application menu, run against the fake launcher. Sets the
// menu before ready, as some apps do. Reports on stderr as "fixture: ..."
// FIXTURE_PLATFORM stands in for the OS, for behaviour that differs by OS.
if (process.env.FIXTURE_PLATFORM) Object.defineProperty(process, 'platform', { value: process.env.FIXTURE_PLATFORM })
const { app, BrowserWindow, Menu, ipcMain } = require('electron')

const report = (line) => process.stderr.write(`fixture: ${line}\n`)
let win = null

// FIXTURE_NO_MENU: the app sets no menu, so Electron's default one shows.
const menu = Menu.buildFromTemplate([
		{ role: 'appMenu' },
		{
			label: 'File',
			submenu: [
				{ label: 'New Chat', accelerator: 'CmdOrCtrl+N', click: (item, w) => report(`new window ${w === win}`) },
				{ label: 'Mute', type: 'checkbox', checked: true, click: (item) => report(`mute ${item.checked}`) },
				{ role: 'toggleDevTools' },
				// The role wins over click, as in Electron.
				{ label: 'Quit Now', role: 'quit', accelerator: 'Ctrl+Q', click: () => report('quit click') },
				{ label: 'Secret', accelerator: 'CmdOrCtrl+Shift+K', visible: false, click: () => report('secret') },
				{ label: 'Hidden Menu', visible: false, submenu: [{ label: 'Gone' }] },
				// Electron accepts these; the shim tidies or drops them.
				{ label: 'Spaced', accelerator: 'Cmd + Shift + S' },
				{ label: 'Zoom In', accelerator: 'CmdOrCtrl++' },
				{ label: 'Numpad', accelerator: 'numadd' },
				{ label: 'None', accelerator: null },
				{ label: 'Accent', accelerator: 'CmdOrCtrl+é' },
				{ label: 'Ask', accelerator: 'CmdOrCtrl+?' },
				{ type: 'separator' },
				{ type: 'separator' },
				{ id: 'off', label: 'Off &Now', click: () => report('off ran') },
			],
		},
		{ label: 'Dev', visible: false, submenu: [{ label: 'Reload', accelerator: 'F5', click: () => report('reload') }] },
		{ role: 'editMenu' },
		{ role: 'help', submenu: [{ label: 'Docs' }] },
		{ label: 'Loose', click: () => {} },
])
if (!process.env.FIXTURE_NO_MENU) Menu.setApplicationMenu(menu)

// Replaces the menu with one the fake launcher may refuse.
ipcMain.on('disable', () => (menu.getMenuItemById('off').enabled = false))
ipcMain.on('clear', () => Menu.setApplicationMenu(null))
app.on('before-quit', () => report('before-quit'))
app.on('will-quit', () => report('will-quit'))
ipcMain.on('replace', () => Menu.setApplicationMenu(Menu.buildFromTemplate([{ label: 'Other', submenu: [{ label: 'Gone' }] }])))

app.whenReady().then(async () => {
	win = new BrowserWindow({ title: 'Menu Bar' })
	await win.loadFile('index.html')
	report('loaded')
})
