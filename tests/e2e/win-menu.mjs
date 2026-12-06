// Windows: the WebView2 host's menu bar under real keyboard and mouse input,
// sent by the OS (SendInput through win-input.ps1), not the test hooks.
//   node tests/e2e/win-menu.mjs <neutron-webview2-host.exe> [screenshot.png]
// Prints PASS/FAIL lines; exits 1 on failure.
import { execFileSync } from 'node:child_process'
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { startHost, sleep } from '../conformance/host.mjs'

const [hostExe, screenshot] = process.argv.slice(2)
const script = join(dirname(fileURLToPath(import.meta.url)), 'win-input.ps1')
const input = (...args) => execFileSync('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', script, ...args.map(String)], { encoding: 'utf8' }).trim()
let failed = false
const report = (ok, name, detail = '') => {
	if (!ok) failed = true
	console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? `  (${detail})` : ''}`)
}

const title = 'Neutron Menu Test'
const work = mkdtempSync(join(tmpdir(), 'neutron-win-menu-'))
// The page logs the keys it sees, so a test can tell whether a menu
// accelerator also reached it.
writeFileSync(
	join(work, 'index.html'),
	`<!doctype html><title>${title}</title><body style="font: 16px sans-serif; padding: 24px">
<h1>${title}</h1><input id="field" value="select me" autofocus>
<script>window.keys = []; addEventListener('keydown', (e) => keys.push((e.ctrlKey ? 'ctrl+' : '') + (e.shiftKey ? 'shift+' : '') + e.key.toLowerCase()))</script>`,
)

const host = startHost(hostExe, ['--neutron-particle=dev.neutron.e2e.winmenu', `--neutron-profile=${join(work, 'profile')}`, '--neutron-name=Menu Test', `--neutron-content=${work}`])
const { request, waitEvent, messages } = host
const clicks = () => messages.filter((m) => m.event === 'menu.clicked')
// Runs act, then resolves with the first menu.clicked after it, or null.
const clickAfter = async (act, ms = 5000) => {
	const count = clicks().length
	act()
	for (let t = 0; t < ms && clicks().length <= count; t += 100) await sleep(100)
	return clicks()[count]?.params ?? null
}
const evaluate = async (expr) => (await request('test.evaluate', { windowId, script: expr })).result?.value

const VK = { CTRL: 0x11, SHIFT: 0x10, N: 0x4e, K: 0x4b, DOWN: 0x28, ENTER: 0x0d, ESC: 0x1b, EQUALS: 0xbb, ADD: 0x6b }
const keys = (...vks) => console.log(`  ${input('keys', vks.map((v) => v.toString(16)).join(','))}`)

let windowId
try {
	await host.hello()
	windowId = (await request('window.create', { url: 'particle://app/', title, width: 720, height: 420 })).result?.windowId
	await waitEvent((m) => m.event === 'webview.loaded' && m.params.windowId === windowId)
	const set = await request('menu.setApplicationMenu', {
		menu: [
			{
				label: 'File',
				submenu: [
					{ id: 'new', label: 'New Chat', accelerator: 'CmdOrCtrl+Shift+N' },
					{ id: 'secret', label: 'Secret', accelerator: 'CmdOrCtrl+Shift+K', visible: false },
					{ id: 'zoom', label: 'Zoom In', accelerator: 'CmdOrCtrl+Plus', visible: false },
					{ type: 'separator' },
					{ role: 'quit' },
				],
			},
			{ label: 'Edit', submenu: [{ role: 'copy' }, { role: 'paste' }, { role: 'selectAll' }] },
		],
	})
	report(set.result !== undefined, 'the host accepts the menu', JSON.stringify(set.error ?? {}))

	report(input('focus', title) === 'focused', 'the window comes to the front')
	await sleep(500)
	// A real click in the text field gives the page keyboard focus, as a user's would.
	const at = await evaluate(`const r = document.getElementById('field').getBoundingClientRect(); [Math.round((r.left + r.width / 2) * devicePixelRatio), Math.round((r.top + r.height / 2) * devicePixelRatio)].join(',')`)
	console.log(`  ${input('clickclient', title, at)}`)
	await sleep(300)
	await evaluate(`keys.length = 0; 1`)
	report((await evaluate(`document.activeElement.id`)) === 'field', 'a mouse click puts the focus in the page')

	// Keys while the page has focus reach the host through AcceleratorKeyPressed.
	const pressed = await clickAfter(() => keys(VK.CTRL, VK.SHIFT, VK.N))
	report(pressed?.id === 'new' && pressed.windowId === windowId, 'pressing Ctrl+Shift+N chooses New Chat', JSON.stringify(pressed))
	const seen = await evaluate(`keys.join(' ')`)
	// The page saw the modifiers go down, so the keys did reach it, but not the N.
	report(/ctrl\+shift\+shift/.test(seen ?? '') && !/ctrl\+shift\+n/.test(seen ?? ''), 'the page does not also get the accelerator', `page saw: ${seen}`)

	const hidden = await clickAfter(() => keys(VK.CTRL, VK.SHIFT, VK.K))
	report(hidden?.id === 'secret', "a hidden item's accelerator still chooses it", JSON.stringify(hidden))
	// Plus is the +/= key with or without Shift, and the keypad +.
	for (const [name, combo] of [['Ctrl+=', [VK.CTRL, VK.EQUALS]], ['Ctrl+Shift+=', [VK.CTRL, VK.SHIFT, VK.EQUALS]], ['Ctrl+keypad +', [VK.CTRL, VK.ADD]]]) {
		const zoom = await clickAfter(() => keys(...combo))
		report(zoom?.id === 'zoom', `pressing ${name} chooses the CmdOrCtrl+Plus item`, JSON.stringify(zoom))
	}
	const again = await clickAfter(() => keys(VK.CTRL, VK.SHIFT, VK.N))
	report(again?.id === 'new', 'pressing Ctrl+Shift+N again chooses New Chat again', JSON.stringify(again))

	// The mouse opens File in the menu bar; the keyboard picks its first item.
	input('focus', title)
	report(/^clicked/.test(input('clickmenu', title, 0)), 'the mouse clicks File in the menu bar')
	await sleep(700)
	if (screenshot) input('shot', screenshot)
	keys(VK.DOWN)
	await sleep(200)
	const chosen = await clickAfter(() => keys(VK.ENTER))
	report(chosen?.id === 'new' && chosen.windowId === windowId, 'choosing New Chat from the open menu sends menu.clicked', JSON.stringify(chosen))

	// A popup menu: the keyboard picks its second item, a checkbox.
	input('focus', title)
	const popup = request('menu.popup', { windowId, x: 40, y: 120, menu: [{ id: 'copy', label: 'Copy Link' }, { id: 'spell', label: 'Check Spelling', type: 'checkbox', checked: true }] })
	await sleep(700)
	if (screenshot) input('shot', screenshot.replace(/\.png$/, '-popup.png'))
	keys(VK.DOWN)
	await sleep(150)
	keys(VK.DOWN)
	await sleep(150)
	keys(VK.ENTER)
	const picked = await Promise.race([popup, sleep(5000).then(() => null)])
	report(picked?.result?.id === 'spell' && picked.result.checked === false, 'the keyboard chooses a checkbox in a popup menu', JSON.stringify(picked?.result ?? picked))

	// The Select All role presses Ctrl+A in the page.
	input('focus', title)
	await evaluate(`const f = document.getElementById('field'); f.focus(); f.setSelectionRange(0, 0); 1`)
	await evaluate(`keys.length = 0; 1`)
	const before = clicks().length
	await request('test.clickAppMenu', { path: [1, 2] })
	await sleep(500)
	const selection = await evaluate(`const f = document.getElementById('field'); f.selectionStart + ':' + f.selectionEnd + ' keys: ' + keys.join(' ')`)
	report(selection?.startsWith('0:9'), 'the Select All role selects the text in the page', selection)
	report(clicks().length === before, 'roles are never reported as clicks', JSON.stringify(clicks().slice(before).map((m) => m.params)))
} catch (e) {
	report(false, 'the run crashed', e.stack)
} finally {
	if (failed) console.log(host.stderr().split('\n').filter((l) => l.startsWith('neutron')).join('\n'))
	await request('app.quit', {}, 5000).catch(() => {})
	await sleep(500)
	rmSync(work, { recursive: true, force: true, maxRetries: 5 })
}
process.exit(failed ? 1 : 0)
