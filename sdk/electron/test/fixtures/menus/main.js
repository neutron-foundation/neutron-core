// Electron Menu, MenuItem, and Tray, run against the fake launcher. Reports
// what it sees on stderr as "fixture: ..." lines.
const { app, BrowserWindow, Menu, MenuItem, Tray } = require('electron')

const report = (line) => process.stderr.write(`fixture: ${line}\n`)
const attempt = (name, fn) => {
	try {
		fn()
		report(`${name} no throw`)
	} catch (e) {
		report(`${name} threw ${e.message}`)
	}
}

Menu.setApplicationMenu(null)
report(`applicationMenu ${Menu.getApplicationMenu()}`)

app.whenReady().then(async () => {
	const win = new BrowserWindow({ title: 'Menus' })
	await win.loadFile('index.html')

	const menu = Menu.buildFromTemplate([
		{ label: 'Copy', id: 'copy', click: (item, w, event) => report(`click ${item.id} window ${w === win} accelerator ${event.triggeredByAccelerator}`) },
		{ type: 'separator' },
		{ label: 'Wrap', id: 'wrap', type: 'checkbox', checked: false, click: (item) => report(`wrap ${item.checked}`) },
		{ label: 'More', submenu: [{ label: 'Deep', click: () => report('deep') }, { role: 'toggleDevTools' }] },
		{ label: 'Hidden', visible: false },
	])
	menu.append(new MenuItem({ label: 'Off', enabled: false }))
	menu.on('menu-will-show', () => report('menu-will-show'))
	report(`getMenuItemById ${menu.getMenuItemById('wrap').label}`)
	for (let i = 0; i < 4; i++) await new Promise((callback) => menu.popup({ window: win, x: 10, y: 20, callback }))
	report(`popups done wrap ${menu.getMenuItemById('wrap').checked}`)

	attempt('closePopup', () => menu.closePopup())
	attempt('radio', () => new MenuItem({ label: 'R', type: 'radio' }))
	attempt('outside icon', () => new Tray('../icon.png'))
	attempt('nativeImage icon', () => new Tray({}))

	const tray = new Tray('icons/tray.png')
	tray.setToolTip('Chat')
	tray.setContextMenu(Menu.buildFromTemplate([{ label: 'Open', click: (item, w) => report(`open window ${w}`) }, { label: 'Quit', role: 'quit' }]))
	tray.on('click', () => {
		report('tray click')
		tray.destroy()
		report(`destroyed ${tray.isDestroyed()}`)
	})
	attempt('second tray', () => new Tray('icons/tray.png'))
	attempt('unknown member', () => tray.setPressedImage('x.png'))
	report('tray ready')
})
