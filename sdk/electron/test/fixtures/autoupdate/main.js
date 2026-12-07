// An Electron app's usual autoUpdater code.
const { app, autoUpdater } = require('electron')
const log = (s) => console.error(`fixture: ${s}`)
if (process.env.USE_UPDATER) {
	for (const e of ['checking-for-update', 'update-available', 'update-not-available', 'before-quit-for-update']) autoUpdater.on(e, () => log(e))
	autoUpdater.on('error', (e) => log(`error ${e.message}`))
	autoUpdater.on('update-downloaded', (event, notes, name) => {
		log(`update-downloaded ${name}`)
		autoUpdater.quitAndInstall()
	})
	app.on('before-quit', () => log('before-quit'))
	app.whenReady().then(() => {
		autoUpdater.setFeedURL({ url: 'https://example.invalid/feed' })
		autoUpdater.quitAndInstall()
		autoUpdater.checkForUpdates()
	})
}
app.whenReady().then(() => log('ready'))
