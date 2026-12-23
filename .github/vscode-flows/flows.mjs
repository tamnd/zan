// Run the setup flows of vscode-lean4 in the real VS Code, with zan as elan.
//
// usage: node flows.mjs SETUP OUT
//   SETUP  clean      zan on a machine with no elan
//          takeover   elan, and zan installed with --as-elan
//          coexist    elan, and zan installed with no option
//          real-elan  elan and no zan, to check this script
//          desktop    as clean, but the desktop starts VS Code, which
//                     desktop.mjs installed (macOS and Windows)
//   OUT    the directory for the screenshots, the logs and results.json
//
// The script presses real keys and real buttons in the window. The extension
// comes from the marketplace and nothing in it is changed. A small second
// extension (probe/) only reads the state.
import * as cp from 'node:child_process'
import * as fs from 'node:fs'
import * as os from 'node:os'
import * as path from 'node:path'
import { fileURLToPath } from 'node:url'
import { downloadAndUnzipVSCode, resolveCliArgsFromVSCodeExecutablePath } from '@vscode/test-electron'
import { _electron } from 'playwright-core'
import * as desktop from './desktop.mjs'
import { desktopEnv } from './env.mjs'

const [setup, outArg] = process.argv.slice(2)
const out = path.resolve(outArg)
const here = path.dirname(fileURLToPath(import.meta.url))
const win = process.platform === 'win32'
const mac = process.platform === 'darwin'
const MOD = mac ? 'Meta' : 'Control'
const PROBE_PORT = 39251
const MINUTE = 60_000
const work = fs.realpathSync.native(fs.mkdtempSync(path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), 'flows-')))
const results = []
// VS Code uses elan in these setups.
const elan = setup === 'real-elan' || setup === 'coexist'
const fromDesktop = setup === 'desktop'

fs.mkdirSync(out, { recursive: true })
const sleep = ms => new Promise(done => setTimeout(done, ms))
const log = text => console.log(`${new Date().toISOString().slice(11, 19)} ${text}`)
const short = (text, n = 600) => {
    const line = String(text).replace(/\s+/g, ' ').trim()
    return line.length > n ? `${line.slice(0, n)} ...` : line
}

function record(flow, step, status, evidence) {
    results.push({ flow, step, status, evidence: String(evidence ?? '') })
    log(`RESULT ${status} | ${flow} | ${step} | ${short(evidence)}`)
    fs.writeFileSync(path.join(out, 'results.json'), JSON.stringify({ setup, platform: process.platform, results }, null, 2))
}
const check = (flow, step, ok, evidence) => record(flow, step, ok ? 'pass' : 'FAIL', evidence)

const env = desktopEnv()

// Run a program as in a new terminal of the user.
function terminal(line, cwd = work, more = {}) {
    const [program, args] = win
        ? ['powershell', ['-NoProfile', '-Command', `${line}; exit $LASTEXITCODE`]]
        : [env.SHELL, ['-l', '-i', '-c', line]]
    const r = cp.spawnSync(program, args, { cwd, env: { ...env, ...more }, encoding: 'utf8', timeout: 25 * MINUTE })
    const text = `${r.stdout ?? ''}${r.stderr ?? ''}`.replace(/.*(job control|terminal process group).*\n/g, '')
    log(`$ ${line} -> ${r.status}\n${text.trimEnd().slice(-3000)}`)
    return { code: r.status, text }
}

const vscodeDir = path.join(work, 'vscode')
const extensionsDir = path.join(work, 'extensions')
let executable
let extensionVersion
let vscodeVersion

async function installVSCode() {
    if (fromDesktop) {
        const r = cp.spawnSync(win ? `"${desktop.cli}"` : desktop.cli, ['--list-extensions', '--show-versions'], { encoding: 'utf8', shell: win, env })
        const v = cp.spawnSync(win ? `"${desktop.cli}"` : desktop.cli, ['--version'], { encoding: 'utf8', shell: win, env })
        extensionVersion = /leanprover\.lean4@(\S+)/.exec(r.stdout)?.[1]
        vscodeVersion = v.stdout.split('\n')[0]
        check('0 setup', 'VS Code and the extension', Boolean(extensionVersion), `VS Code ${vscodeVersion}, vscode-lean4 ${extensionVersion}`)
        return
    }
    executable = await downloadAndUnzipVSCode({ version: 'stable', cachePath: vscodeDir })
    const [cli, ...args] = resolveCliArgsFromVSCodeExecutablePath(executable)
    const flags = [...args.filter(a => !/^--(extensions|user-data)-dir/.test(a)), `--extensions-dir=${extensionsDir}`]
    const user = `--user-data-dir=${path.join(work, 'user-install')}`
    const run = more =>
        cp.spawnSync(cli, [...flags, user, ...more], { encoding: 'utf8', shell: win, timeout: 5 * MINUTE })
    for (let i = 0; i < 3; i++) {
        const r = run(['--install-extension', 'leanprover.lean4'])
        log(`${r.stdout}${r.stderr}`)
        if (r.status === 0) break
    }
    extensionVersion = /leanprover\.lean4@(\S+)/.exec(run(['--list-extensions', '--show-versions']).stdout)?.[1]
    vscodeVersion = run(['--version']).stdout.split('\n')[0]
    check('0 setup', 'VS Code and the extension', Boolean(extensionVersion), `VS Code ${vscodeVersion}, vscode-lean4 ${extensionVersion}`)
}

// VS Code draws its dialogs in the window, not with the system, so that the
// script can press their buttons. All other settings are the defaults, but
// for the ones that make noise.
const settings = {
    'window.dialogStyle': 'custom',
    'files.simpleDialog.enable': true,
    'security.workspace.trust.enabled': false,
    'telemetry.telemetryLevel': 'off',
    'update.mode': 'none',
    'extensions.autoUpdate': false,
    'extensions.autoCheckUpdates': false,
    'workbench.startupEditor': 'none',
    'workbench.tips.enabled': false,
    'chat.disableAIFeatures': true,
    'window.restoreWindows': 'none',
    'workbench.secondarySideBar.defaultVisibility': 'hidden',
}
// Here the script trusts the folder as a user does.
if (fromDesktop) delete settings['security.workspace.trust.enabled']

class Session {
    static count = 0
    dialogs = []
    toasts = []
    shots = 0

    constructor(flow) {
        this.flow = flow
        this.id = `${String(++Session.count).padStart(2, '0')}-${flow.replace(/[^a-z0-9]+/gi, '-').toLowerCase()}`
        this.user = fromDesktop ? desktop.userData : path.join(work, `user-${Session.count}`)
    }

    async start(folder) {
        fs.mkdirSync(path.join(this.user, 'User'), { recursive: true })
        fs.writeFileSync(path.join(this.user, 'User', 'settings.json'), JSON.stringify(settings, null, 2))
        if (fromDesktop) return this.startFromDesktop(folder)
        const args = [
            ...(folder ? [folder] : []),
            `--user-data-dir=${this.user}`,
            `--extensions-dir=${extensionsDir}`,
            `--extensionDevelopmentPath=${path.join(here, 'probe')}`,
            '--skip-welcome',
            '--skip-release-notes',
            '--no-sandbox',
            '--disable-gpu',
            '--window-size=1500,950',
            ...(process.platform === 'linux' ? ['--ozone-platform=x11', '--password-store=basic'] : []),
        ]
        this.app = await _electron.launch({
            executablePath: executable,
            args,
            env: { ...env, FLOW_PROBE_PORT: String(PROBE_PORT) },
            timeout: 2 * MINUTE,
        })
        await this.app.firstWindow({ timeout: 2 * MINUTE })
        await this.page.waitForSelector('.monaco-workbench', { timeout: 2 * MINUTE })
        await this.waitForProbe()
        this.path = await this.read('return process.env.PATH ?? process.env.Path')
    }

    // Start VS Code with no folder, and open the folder with the menu command.
    async startFromDesktop(folder) {
        this.app = await desktop.start()
        await this.page.waitForSelector('.monaco-workbench', { timeout: 2 * MINUTE })
        await this.waitForProbe()
        this.path = await this.read('return process.env.PATH ?? process.env.Path')
        await this.shot('started')
        const bin = path.join(os.homedir(), '.local', 'bin')
        const same = text => text.trim().toLowerCase().replace(/[\\/]$/, '') === bin.toLowerCase()
        record(this.flow, 'the start', 'info', this.app.how)
        const before = fs.readFileSync(path.join(process.env.RUNNER_TEMP, 'path-before.txt'), 'utf8')
        record(this.flow, 'the directory of zan was on PATH before zan was there', 'info', before.split(path.delimiter).some(same) ? 'yes' : 'no')
        check(this.flow, 'the directory of zan is on the PATH of VS Code', this.path.split(path.delimiter).some(same), this.path)
        if (!folder) return
        await this.command('File: Open Folder...')
        const input = this.page.locator('.quick-input-widget .quick-input-box input')
        await this.settle(async () => (await input.isVisible()) && /[\\/]/.test(await input.inputValue()), { timeout: MINUTE })
        await input.fill(folder)
        await sleep(1500)
        await this.shot('open-folder')
        await this.page.keyboard.press('Enter')
        const opened = await this.settle(() => this.read('return vscode.workspace.workspaceFolders?.[0]?.uri.fsPath'), { timeout: 2 * MINUTE })
        check(this.flow, 'open the folder', opened?.toLowerCase() === folder.toLowerCase(), opened ?? (await this.errors()).join('\n'))
        await this.trust()
        await this.waitForProbe()
    }

    // VS Code opens a new folder in Restricted Mode, where the extension of
    // Lean does not run. Press "Manage" and then "Trust".
    async trust() {
        const trusted = () => this.read('return vscode.workspace.isTrusted')
        // VS Code can ask with a dialog, and settle() answers that.
        await this.settle(async () => (await trusted()) || (await this.page.locator('.part.banner').isVisible()), { timeout: 20_000 })
        if (await trusted()) return
        await this.shot('restricted-mode')
        await this.page.locator('.part.banner').getByText('Manage', { exact: true }).click()
        const button = this.page.locator('.workspace-trust-editor .monaco-button', { hasText: /^\s*Trust\s*$/ }).first()
        await button.waitFor({ state: 'visible', timeout: 20_000 })
        await this.shot('trust')
        await button.click()
        const ok = await this.settle(trusted, { timeout: MINUTE })
        // The page of the trust covers the window until the user closes it.
        const page = this.page.locator('.workspace-trust-editor')
        for (let i = 0; i < 5 && (await page.isVisible()); i++) {
            await this.page.keyboard.press('Escape')
            await sleep(1000)
        }
        await this.shot('trusted')
        record(this.flow, 'trust the folder', ok ? 'info' : 'FAIL', 'VS Code opened the folder in Restricted Mode, and the script pressed "Manage", "Trust" and Escape')
    }

    get page() {
        const pages = this.app.windows()
        return pages[pages.length - 1]
    }

    async read(code, timeout = 30_000) {
        const reply = await fetch(`http://127.0.0.1:${PROBE_PORT}/`, {
            method: 'POST',
            body: code,
            signal: AbortSignal.timeout(timeout),
        })
        const { value, error } = await reply.json()
        if (error) throw new Error(error)
        return value
    }

    async waitForProbe() {
        for (let i = 0; i < 120; i++) {
            try {
                return await this.read('await lean4.activate(); return lean4.isActive', 20_000)
            } catch {
                await sleep(1000)
            }
        }
        throw new Error('the extension host did not answer')
    }

    async shot(name) {
        const file = `${this.id}-${String(++this.shots).padStart(2, '0')}-${name.replace(/[^a-z0-9]+/gi, '-').toLowerCase()}.png`
        try {
            await this.page.screenshot({ path: path.join(out, file), timeout: 20_000 })
        } catch (e) {
            log(`no screenshot ${file}: ${short(e, 200)}`)
        }
        if (fromDesktop) {
            const said = desktop.screenshot(path.join(out, file.replace(/\.png$/, '-screen.png')))
            if (said) log(`screen: ${short(said, 200)}`)
        }
    }

    // The texts of the open dialog, or undefined.
    async dialog() {
        const box = this.page.locator('.monaco-dialog-box').last()
        if (!(await box.count()) || !(await box.isVisible())) return undefined
        const part = async selector => (await box.locator(selector).allInnerTexts()).map(t => t.trim()).filter(Boolean)
        const message = [...(await part('.dialog-message-text')), ...(await part('.dialog-message-detail'))].join('\n')
        const buttons = await part('.dialog-buttons .monaco-button')
        return { box, message, buttons }
    }

    async press(dialog, label) {
        await dialog.box.locator('.dialog-buttons .monaco-button', { hasText: label }).first().click()
    }

    // Keep each new notification.
    async readToasts() {
        const texts = await this.page.locator('.notifications-toasts .notification-list-item-message').allInnerTexts()
        for (const text of texts.map(t => t.trim())) {
            if (text && !this.toasts.includes(text)) {
                this.toasts.push(text)
                log(`NOTIFICATION ${short(text)}`)
                await this.shot('notification')
            }
        }
    }

    // Answer dialogs until `until` gives a value. `answers` is a list of
    // [message, button]. For a dialog that no answer matches, press "Proceed
    // Regardless" if there is one, else Escape.
    async settle(until, { answers = [], timeout = MINUTE } = {}) {
        const end = Date.now() + timeout
        for (;;) {
            try {
                await this.readToasts()
                const dialog = await this.dialog()
                if (dialog) {
                    const rule = [...answers, [/trust the authors/, 'Yes, I trust the authors']].find(
                        ([message, button]) => message.test(dialog.message) && dialog.buttons.some(b => b.includes(button)),
                    )
                    const button = rule?.[1] ?? dialog.buttons.find(b => b.includes('Proceed Regardless'))
                    const entry = { message: dialog.message, buttons: dialog.buttons, pressed: button ?? 'Escape', expected: Boolean(rule) }
                    this.dialogs.push(entry)
                    log(`DIALOG ${JSON.stringify(entry)}`)
                    await this.shot('dialog')
                    if (button) await this.press(dialog, button)
                    else await this.page.keyboard.press('Escape')
                    await sleep(700)
                    continue
                }
                const value = await until()
                if (value) return value
            } catch (e) {
                // The window can load again while we read it.
                log(`(retry) ${short(e, 160)}`)
            }
            if (Date.now() > end) return undefined
            await sleep(700)
        }
    }

    async command(title) {
        await this.quick('F1', title)
    }

    async openFile(name) {
        await this.quick(`${MOD}+p`, name)
    }

    async quick(key, text) {
        const input = this.page.locator('.quick-input-widget .quick-input-box input')
        for (let i = 0; i < 5; i++) {
            await this.page.keyboard.press(key)
            try {
                await input.waitFor({ state: 'visible', timeout: 5000 })
                break
            } catch {
                await sleep(1000)
            }
        }
        await this.page.keyboard.type(text, { delay: 15 })
        const row = this.page.locator('.quick-input-list .monaco-list-row').first()
        await row.waitFor({ state: 'visible', timeout: 20_000 })
        await sleep(1200)
        log(`KEYS ${key} ${text} -> ${short(await row.innerText(), 120)}`)
        await this.page.keyboard.press('Enter')
    }

    // The rows of the open list, or undefined.
    async list() {
        const widget = this.page.locator('.quick-input-widget')
        if (!(await widget.isVisible().catch(() => false))) return undefined
        const rows = (await widget.locator('.monaco-list-row').allInnerTexts()).map(t => t.replace(/\s+/g, ' ').trim())
        // The list of the commands closes a moment after Enter.
        return rows.length > 0 && !rows.some(r => r.startsWith('Lean 4: ')) ? rows : undefined
    }

    async errors() {
        return [...this.dialogs.filter(d => !d.expected).map(d => `dialog: ${d.message}`), ...this.toasts.map(t => `notification: ${t}`)]
    }

    // Dialogs that the script did not expect, and notifications that are not
    // about the progress of a task.
    async problems() {
        return (await this.errors()).filter(text => !text.startsWith('notification: ['))
    }

    // Wait until a notification matches `text`, or tells about a problem.
    async waitForNews(text, options) {
        const news = async () => this.toasts.some(t => text.test(t)) || (await this.problems()).some(t => /fail|error|cannot|could not/i.test(t))
        await this.settle(news, options)
        await sleep(1000)
    }

    // Wait until the server has no work for the open file. If VS Code says
    // that the imports are not built, restart the file as the message says.
    async waitForServer(timeout = 2 * MINUTE) {
        for (let i = 0; ; i++) {
            const state = await this.waitForFile(timeout)
            if (state !== 'out of date') return state
            await this.shot('out-of-date')
            if (i === 3) return undefined
            record(this.flow, 'VS Code asks for "Restart File"', 'info', (await this.diagnostics()).join('\n'))
            await this.command('Lean 4: Server: Restart File')
            await sleep(5000)
        }
    }

    async waitForFile(timeout) {
        // The file has no pending work when the server answers this request.
        const state = await this.settle(
            () =>
                this.read(
                    `const doc = vscode.window.activeTextEditor?.document
                     if (doc?.languageId !== 'lean4') return
                     const features = await Promise.race([lean4.exports.lean4EnabledFeatures, new Promise(r => setTimeout(r, 3000))])
                     const client = features?.clientProvider.getActiveClient()
                     if (!client?.isRunning()) return
                     const old = () => vscode.languages.getDiagnostics(doc.uri).some(d => /out of date and must be rebuilt/.test(d.message))
                     const done = client.sendRequest('textDocument/waitForDiagnostics', { uri: doc.uri.toString(), version: doc.version }).then(() => true)
                     while (!(await Promise.race([done, new Promise(r => setTimeout(() => r(old()), 1000))]))) {}
                     if (old()) return 'out of date'
                     // The map has one more entry for each message, and only the last one is new.
                     const work = [...client.progress].filter(([uri]) => uri.toString() === doc.uri.toString()).at(-1)
                     return (work?.[1].length ?? 0) === 0 ? doc.uri.fsPath : undefined`,
                    timeout,
                ),
            { timeout },
        )
        await sleep(1000)
        return state
    }

    async diagnostics() {
        return await this.read(`return vscode.languages.getDiagnostics(vscode.window.activeTextEditor.document.uri)
            .map(d => ['error', 'warning', 'info', 'hint'][d.severity] + ' line ' + (d.range.start.line + 1) + ': ' + d.message)`)
    }

    // Type lines at the end of the open file, as a user does.
    async type(lines) {
        await this.page.locator('.editor-instance .monaco-editor .view-lines').first().click()
        await this.page.keyboard.press(mac ? 'Meta+ArrowDown' : 'Control+End')
        for (const line of lines) {
            await this.page.keyboard.press('Enter')
            await this.page.keyboard.type(line, { delay: 25 })
            await sleep(400)
            await this.page.keyboard.press('Escape')
        }
        await this.page.keyboard.press(`${MOD}+s`)
    }

    // Type a line in the open file, save it, and tell what VS Code did. Then
    // give the editor the text of the file again.
    async edit(file) {
        const line = '-- a line of flows.mjs'
        const before = fs.readFileSync(file)
        await this.type([line])
        await sleep(3000)
        const typed = await this.read(`return vscode.window.activeTextEditor.document.getText().includes(${JSON.stringify(line)})`)
        const said = (await this.page.locator('.notifications-toasts .notification-list-item').allInnerTexts()).map(t => t.replace(/\s+/g, ' ').trim())
        await this.shot('edit-core')
        if (typed) await this.command('File: Revert File')
        if (said.length > 0) await this.command('Notifications: Clear All Notifications')
        const same = fs.readFileSync(file).equals(before)
        return { typed, said, same, mode: `mode ${(fs.statSync(file).mode & 0o777).toString(8)}` }
    }

    // Show the hover at the text cursor and give its text.
    async hover() {
        await this.command('Show or Focus Hover')
        const hover = this.page.locator('.monaco-hover:visible').first()
        try {
            await hover.waitFor({ state: 'visible', timeout: 15_000 })
        } catch {
            return ''
        }
        for (let i = 0; i < 20; i++) {
            const text = (await hover.innerText()).trim()
            if (text && !/^Loading/.test(text)) return text
            await sleep(500)
        }
        return ''
    }

    // Put the text cursor in the first `text` of the file, `skip` characters
    // after its start.
    async goTo(file, text, skip) {
        const before = fs.readFileSync(file, 'utf8').split(text)[0].split('\n')
        const input = this.page.locator('.quick-input-widget .quick-input-box input')
        await this.page.keyboard.press('Control+g')
        await input.waitFor({ state: 'visible', timeout: 10_000 })
        await this.page.keyboard.type(`${before.length}:${before.at(-1).length + skip + 1}`, { delay: 15 })
        await sleep(700)
        await this.page.keyboard.press('Enter')
        await sleep(700)
    }

    // Press F12 and give the file and the line that VS Code shows then.
    async definition(from) {
        const at = () =>
            this.read(`const e = vscode.window.activeTextEditor
                return e && { file: e.document.uri.fsPath, line: e.document.lineAt(e.selection.active.line).text }`)
        await this.page.keyboard.press('F12')
        await this.settle(async () => (await at())?.file.toLowerCase() !== from.toLowerCase(), { timeout: MINUTE })
        await sleep(1000)
        return (await at()) ?? { file: 'no editor', line: '' }
    }

    async stop() {
        try {
            const text = await this.read(`return JSON.stringify({ path: process.env.PATH ?? process.env.Path })`)
            log(`PATH of the extension host: ${short(JSON.parse(text).path, 400)}`)
        } catch {}
        await this.shot('end')
        if (fromDesktop) {
            await this.read(`setTimeout(() => vscode.commands.executeCommand('workbench.action.quit'), 500)`).catch(() => {})
            await desktop.waitForEnd()
            await this.app?.close().catch(() => {})
        } else {
            const process_ = this.app?.process()
            await Promise.race([this.app?.close().catch(() => {}), sleep(20_000)])
            process_?.kill('SIGKILL')
        }
        const logs = path.join(this.user, 'logs')
        if (fs.existsSync(logs)) fs.cpSync(logs, path.join(out, `${this.id}-logs`), { recursive: true })
        // The output of the extension is one of the log files. Print it.
        for (const file of fs.existsSync(logs) ? fs.readdirSync(logs, { recursive: true }) : []) {
            if (/Lean.*\.log$/.test(file)) {
                log(`OUTPUT ${file}\n${fs.readFileSync(path.join(logs, file), 'utf8').slice(-6000)}`)
                fs.copyFileSync(path.join(logs, file), path.join(out, `${this.id}-output.log`))
            }
        }
        // A desktop session has the directory of the user, so keep only its logs.
        if (fromDesktop) fs.rmSync(logs, { recursive: true, force: true })
        fs.writeFileSync(path.join(out, `${this.id}-seen.json`), JSON.stringify({ dialogs: this.dialogs, notifications: this.toasts }, null, 2))
        await sleep(2000)
    }
}

async function flow(name, folder, body) {
    log(`===== ${name}`)
    const session = new Session(name)
    try {
        await session.start(folder)
        await body(session)
    } catch (e) {
        await session.shot('stopped')
        record(name, 'the script stopped', 'FAIL', e?.stack ?? e)
    } finally {
        await session.stop()
    }
}

// Flow 1: open Main.lean of a project, type a few lines, read the answers.
async function openProject(name, folder) {
    await flow(name, folder, async s => {
        await s.openFile('Main.lean')
        const ready = await s.waitForServer()
        check(name, 'the server has no pending work', ready, ready ?? (await s.errors()).join('\n'))
        await s.shot('server-ready')
        if (!ready) return
        check(name, 'no error in the new file', !(await s.diagnostics()).some(d => d.startsWith('error')), (await s.diagnostics()).join('\n') || 'no messages')
        await s.type(['', 'example : 1 + 1 = 3 := rfl', '#check Nat.add_comm'])
        await s.waitForServer()
        await s.command('Focus on Problems View')
        await sleep(1500)
        const text = (await s.diagnostics()).join('\n')
        await s.shot('problems')
        check(name, 'the diagnostics', /^error line \d+/m.test(text) && text.includes('Nat.add_comm (n m : Nat) : n + m = m + n'), text)
        await s.command('Focus Active Editor Group')
        const main = path.join(folder, 'Main.lean')
        await s.goTo(main, 'Nat.add_comm', 6)
        const hover = await s.hover()
        await s.shot('hover')
        check(name, 'the hover', hover.includes('Nat.add_comm') && hover.includes('n + m = m + n'), hover)
        await s.command('Focus Active Editor Group')
        await s.goTo(main, 'Nat.add_comm', 6)
        const core = await s.definition(main)
        await s.shot('definition-core')
        check(name, 'go to definition in Lean itself', /theorem .*add_comm/.test(core.line) && /[\\/]Init[\\/]/.test(core.file), `${core.file}: ${core.line}`)
        // The file is in another project, so the extension starts a second server.
        const start = Date.now()
        const second = await s.waitForFile(2 * MINUTE)
        check(name, 'the server for the file of Lean itself', second !== undefined && second !== 'out of date', `${second} after ${Date.now() - start} ms`)
        await s.shot('definition-core-ready')
        const edit = await s.edit(core.file)
        // The extension locks the tab for the paths of elan only, so with zan
        // the tab is open. That is known. The file must not change.
        record(name, 'the tab of the file of Lean itself', 'info', edit.typed ? 'not locked, VS Code takes the text' : 'locked, VS Code does not take the text')
        check(name, 'a save does not change the file of Lean itself', edit.same, `${edit.mode}, ${edit.said.join('\n') || 'no notification'}`)
        await s.openFile('Main.lean')
        await s.goTo(main, '{hello}', 2)
        const own = await s.definition(main)
        await s.shot('definition-project')
        check(name, 'go to definition in the project', /def hello/.test(own.line) && own.file.toLowerCase().startsWith(folder.toLowerCase()), `${own.file}: ${own.line}`)
        record(name, 'the Lean processes', 'info', leanProcesses())
        check(name, 'no warning of the extension', (await s.problems()).length === 0, (await s.errors()).join('\n') || 'none')
    })
}

// The command lines of the processes of Lean.
function leanProcesses() {
    const r = win
        ? cp.spawnSync('powershell', ['-NoProfile', '-Command', "Get-CimInstance Win32_Process -Filter \"Name='lean.exe' or Name='lake.exe'\" | ForEach-Object { $_.CommandLine }"], { encoding: 'utf8' })
        : cp.spawnSync('ps', ['-axww', '-o', 'command='], { encoding: 'utf8' })
    return r.stdout.split('\n').filter(l => /(^|[\\/])(lean|lake)(\.exe)?["\s]/.test(l)).join('\n').trim()
}

// The median time of ten runs, in a project and in the source of Lean itself.
function times(folder) {
    const its = win ? env : { ...env, PATH: /^PATH=(.*)$/m.exec(terminal('echo "PATH=$PATH"').text)[1] }
    const prefix = cp.spawnSync('lean', ['--print-prefix'], { cwd: folder, env: its, encoding: 'utf8' }).stdout.trim()
    const lines = []
    for (const cwd of [folder, path.join(prefix, 'src', 'lean')]) {
        for (const args of [['elan', '--version'], ['elan', 'dump-state', '--no-net'], ['lean', '--version'], ['lake', '--version']]) {
            const ms = []
            let status
            for (let i = 0; i < 10; i++) {
                const start = performance.now()
                status = cp.spawnSync(args[0], args.slice(1), { cwd, env: its }).status
                ms.push(performance.now() - start)
            }
            const first = Math.round(ms[0])
            ms.sort((a, b) => a - b)
            lines.push(`${args.join(' ')}: ${Math.round((ms[4] + ms[5]) / 2)} ms, the first ${first} ms, exit ${status}, in ${cwd}`)
        }
    }
    return lines.join('\n')
}

// Flow 6: change the Lean version of an open project.
async function changeVersion(name, folder, other) {
    await flow(name, folder, async s => {
        const version = '#eval Lean.versionString'
        fs.appendFileSync(path.join(folder, 'Main.lean'), `\n${version}\n`)
        const file = path.join(folder, 'lean-toolchain')
        const now = async () => (await s.diagnostics()).find(d => /^info .*"\d+\.\d+/.test(d))
        await s.openFile('Main.lean')
        await s.waitForServer()
        const first = await now()
        await s.shot('first-version')
        check(name, 'the first version', Boolean(first), `${fs.readFileSync(file, 'utf8').trim()} -> ${first}`)

        // Write the new version in the editor, as a user does.
        await s.openFile('lean-toolchain')
        await sleep(1500)
        await s.page.keyboard.press(`${MOD}+a`)
        await s.page.keyboard.type(other, { delay: 20 })
        await s.page.keyboard.press(`${MOD}+s`)
        const toast = s.page.locator('.notifications-toasts .notification-list-item', { hasText: 'has changed. Do you wish to restart the Lean server?' })
        const asked = await s.settle(async () => (await toast.count()) > 0, { timeout: MINUTE })
        await s.shot('question')
        check(name, 'VS Code asks for a restart', Boolean(asked) && fs.readFileSync(file, 'utf8').trim() === other, s.toasts.join('\n') || 'no notification')
        if (!asked) return
        await toast.locator('.monaco-button', { hasText: 'Restart Server' }).first().click()
        // The new version is not on the machine, so this can download it.
        await sleep(3000)
        await s.openFile('Main.lean')
        const wanted = /v(\d+\.\d+\.\d+)/.exec(other)[1]
        let last
        const end = Date.now() + 5 * MINUTE
        while (Date.now() < end) {
            await s.waitForServer()
            last = (await s.diagnostics()).join('\n')
            if (last.includes(`"${wanted}"`)) break
            await sleep(3000)
        }
        await s.command('Focus on Problems View')
        await sleep(1500)
        await s.shot('second-version')
        check(name, 'the server runs the new version', last?.includes(`"${wanted}"`) && !/^error/m.test(last), last)
        record(name, 'the Lean processes', 'info', leanProcesses())
        record(name, 'the messages of the extension', 'info', (await s.errors()).join('\n') || 'none')
    })
}

// Flow 2: the setup information of the extension.
async function setupInformation(name, folder) {
    await flow(name, folder, async s => {
        await s.openFile('Main.lean')
        await s.waitForServer()
        const before = await s.errors()
        await s.command('Lean 4: Troubleshooting: Show Setup Information')
        let text
        await s.settle(async () => text, {
            timeout: 2 * MINUTE,
            answers: [[/Operating system/, 'Close']],
        }).catch(() => {})
        text = s.dialogs.find(d => /Operating system/.test(d.message))?.message
        check(name, 'Elan is good', /\*{0,2}Elan\*{0,2}: Reasonably up-to-date/.test(text ?? ''), /.*Elan.*:.*/.exec(text ?? '')?.[0] ?? 'no dialog')
        check(name, 'Lean is good', /\*{0,2}Lean\*{0,2}: Reasonably up-to-date/.test(text ?? ''), /.*Lean\*{0,2}:.*/.exec(text ?? '')?.[0] ?? 'no dialog')
        record(name, 'the full text', 'info', text ?? before.join('\n'))
    })
}

const picks = s => s.settle(() => s.list(), { timeout: 90_000 })

// Flow 3: the toolchain commands of the extension.
async function toolchains(name, folder, other) {
    await flow(`${name} default`, folder, async s => {
        await s.command('Lean 4: Setup: Select Default Lean Version')
        const rows = await picks(s)
        await s.shot('versions')
        if (!rows) return record(name, 'select the default version', 'FAIL', (await s.errors()).join('\n') || 'no list')
        await s.page.keyboard.type(other, { delay: 15 })
        await sleep(1000)
        await s.page.keyboard.press('Enter')
        await s.waitForNews(/set successfully/, { timeout: 2 * MINUTE, answers: [[/to be the global default/, 'Proceed']] })
        const now = terminal(elan ? 'elan show' : 'zan toolchain show')
        check(name, 'select the default version', now.text.includes(other), `${(await s.errors()).join('\n')}\nin a terminal: ${now.text}`)
    })
    await flow(`${name} update`, folder, async s => {
        await s.command('Lean 4: Setup: Update Release Channel Lean Version')
        const rows = await picks(s)
        await s.shot('channels')
        if (!rows) return record(name, 'update a release channel', 'FAIL', (await s.errors()).join('\n') || 'no list')
        record(name, 'the release channels to update', 'info', rows.join('\n'))
        await s.page.keyboard.type('Nightly', { delay: 15 })
        await sleep(1000)
        await s.page.keyboard.press('Enter')
        await s.waitForNews(/has been updated to/, { timeout: 5 * MINUTE })
        const said = (await s.errors()).join('\n')
        check(name, 'update a release channel', /has been updated to/.test(said), said)
    })
    await flow(`${name} uninstall`, folder, async s => {
        await s.command('Lean 4: Setup: Uninstall Lean Versions')
        const rows = await picks(s)
        await s.shot('versions')
        if (!rows) return record(name, 'uninstall a version', 'FAIL', (await s.errors()).join('\n') || 'no list')
        record(name, 'the versions to uninstall', 'info', rows.join('\n'))
        // "Uninstall all unused Lean versions" must not remove the version of a project.
        const used = fs.readFileSync(path.join(folder, 'lean-toolchain'), 'utf8').trim()
        const row = rows.find(r => r.startsWith(used))
        check(name, 'the version of a project is not unused', Boolean(row) && !row.includes('(unused)'), row ?? `no row for ${used}`)
        await s.page.keyboard.type(other, { delay: 15 })
        await sleep(1000)
        await s.page.locator('.quick-input-list .monaco-list-row').first().click()
        await sleep(500)
        await s.shot('selected')
        await s.page.keyboard.press('Enter')
        await s.waitForNews(/uninstalled successfully/, { timeout: 5 * MINUTE, answers: [[/will uninstall/, 'Proceed']] })
        const said = (await s.errors()).join('\n')
        const list = terminal(elan ? 'elan toolchain list' : 'zan toolchain list')
        check(name, 'uninstall a version', /uninstalled successfully/.test(said), `${said}\nin a terminal: ${list.text}`)
    })
    // Flow 6 left a project with `other`, so only UNUSED and the nightly from
    // the update have no user now.
    for (const t of [other, UNUSED]) terminal(`${elan ? 'elan' : 'zan'} toolchain install ${t}`)
    await flow(`${name} uninstall unused`, folder, async s => {
        const all = 'Uninstall all unused Lean versions'
        const installed = () => [...terminal('elan toolchain list').text.matchAll(/leanprover\/lean4\S*:\S+/g)].map(m => m[0])
        const used = [other, fs.readFileSync(path.join(folder, 'lean-toolchain'), 'utf8').trim()]
        const before = installed()
        const unused = before.filter(t => !used.includes(t)).sort()
        await s.command('Lean 4: Setup: Uninstall Lean Versions')
        const rows = await picks(s)
        await s.shot('versions')
        if (!rows?.some(r => r.startsWith(all))) return record(name, all, 'FAIL', rows?.join('\n') ?? ((await s.errors()).join('\n') || 'no list'))
        await s.page.locator('.quick-input-list .monaco-list-row', { hasText: all }).first().click()
        await sleep(500)
        await s.shot('selected')
        await s.page.keyboard.press('Enter')
        await s.waitForNews(/uninstalled successfully/, { timeout: 5 * MINUTE, answers: [[/will uninstall/, 'Proceed']] })
        const question = s.dialogs.find(d => /will uninstall/.test(d.message))?.message ?? ''
        const asked = [...question.matchAll(/'([^']+)'/g)].map(m => m[1]).sort()
        check(name, 'VS Code asks to remove only the versions with no user', unused.includes(UNUSED) && asked.join() === unused.join(), `${rows.join('\n')}\n${question || 'no question'}`)
        const after = installed()
        const ok = used.every(t => before.includes(t) && after.includes(t)) && !after.some(t => unused.includes(t))
        check(name, all, ok && s.toasts.some(t => /uninstalled successfully/.test(t)), `before: ${before.join(' ')}\nafter: ${after.join(' ')}\n${(await s.errors()).join('\n')}`)
    })
}

// Flow 4: get the build files of Mathlib.
async function mathlib(name, folder) {
    if (!fs.existsSync(folder)) return record(name, 'make a project', 'FAIL', 'see the log of the terminal')
    fs.writeFileSync(
        path.join(folder, 'Scratch.lean'),
        'import Mathlib.Order.Basic\n\nexample {α : Type} [PartialOrder α] (a b : α) (h : a ≤ b) (h2 : b ≤ a) : a = b := le_antisymm h h2\n#check le_antisymm\n',
    )
    await flow(name, folder, async s => {
        await s.openFile('Scratch.lean')
        const ready = await s.waitForFile(2 * MINUTE)
        record(name, 'the file before the fetch', 'info', ready ? (await s.diagnostics()).join('\n') : (await s.errors()).join('\n'))
        await s.shot('before')
        const start = Date.now()
        await s.command('Lean 4: Project: Fetch Mathlib Build Cache')
        await s.waitForNews(/cache fetched successfully/, { timeout: 10 * MINUTE, answers: [[/./, 'Proceed']] })
        const said = (await s.errors()).join('\n')
        check(name, 'Fetch Mathlib Build Cache', /cache fetched successfully/.test(said), `${said}\n(${Math.round((Date.now() - start) / 1000)} s)`)
        await s.waitForServer()
        const text = (await s.diagnostics()).join('\n')
        await s.command('Focus on Problems View')
        await sleep(1500)
        await s.shot('after')
        check(name, 'a file with import Mathlib.Order.Basic', text.includes('le_antisymm') && !/^error/m.test(text), text)
    })
}

// Flow 5: make a project with the extension.
async function createProject(name, title, folder, timeout) {
    await flow(name, undefined, async s => {
        await s.command(title)
        const input = s.page.locator('.quick-input-widget .quick-input-box input')
        const asked = await s.settle(async () => (await input.isVisible()) && /\/|\\/.test(await input.inputValue()), { timeout: MINUTE })
        if (!asked) return record(name, 'choose the folder', 'FAIL', (await s.errors()).join('\n') || 'no file dialog')
        await input.fill(folder)
        await sleep(1500)
        await s.shot('folder')
        await s.page.keyboard.press('Enter')
        const done = await s.settle(
            async () =>
                (await s.read(`return vscode.workspace.workspaceFolders?.[0]?.uri.fsPath`)) ??
                (s.dialogs.some(d => !d.expected && !d.message.includes('Elan is not installed')) ? 'failed' : undefined),
            { timeout, answers: [[/Project initialized/, 'Open project folder']] },
        )
        const opened = done !== undefined && done !== 'failed'
        check(name, 'create and open the project', opened, opened ? `VS Code opened ${done}: ${fs.readdirSync(folder).join(' ')}` : (await s.errors()).join('\n') || `nothing after ${timeout / MINUTE} minutes`)
        if (!opened) return
        await s.waitForProbe()
        const file = fs.existsSync(path.join(folder, 'Main.lean')) ? 'Main.lean' : fs.readdirSync(folder).find(f => /^[A-Z].*\.lean$/.test(f))
        await s.openFile(file)
        const ready = await s.waitForServer()
        const text = ready ? (await s.diagnostics()).join('\n') : (await s.errors()).join('\n')
        await s.shot('project')
        check(name, `open ${file} of the new project`, ready && !/^error/m.test(text), text || 'no messages')
    })
}

function newProject(name, mathlib) {
    const folder = path.join(work, name)
    if (elan) {
        const toolchain = mathlib ? 'leanprover-community/mathlib4:lean-toolchain' : 'leanprover/lean4:stable'
        // The flow must fetch the cache, so the terminal must not.
        const noCache = { MATHLIB_NO_CACHE_ON_UPDATE: '1' }
        terminal(`lake +${toolchain} new ${name} ${mathlib ? 'math' : ''}`, work, noCache)
        if (mathlib) terminal('lake update', folder, noCache)
    } else {
        terminal(`zan new ${name} ${mathlib ? '--mathlib --no-artifacts' : ''}`)
    }
    return folder
}

const OTHER = 'leanprover/lean4:v4.36.0'
const UNUSED = 'leanprover/lean4:v4.35.0'

await installVSCode()
terminal(setup === 'real-elan' ? 'elan --version; elan show' : 'zan --version; zan doctor')
const names = terminal(win ? 'Get-Command elan, lake, lean, zan -All -ErrorAction SilentlyContinue | Format-Table -HideTableHeaders Source' : 'type -a elan lake lean zan').text
record('0 setup', 'the programs on PATH', 'info', names)
const elanBin = path.join(os.homedir(), '.elan', 'bin')
const clean = setup === 'clean' || fromDesktop
// VS Code always puts the directory of elan first on PATH.
const its = path.join(elanBin, win ? 'elan.exe' : 'elan')
const named = terminal(clean ? 'elan --version' : `${win ? '& ' : ''}"${its}" --version`).text
const line = /^elan \d.*$/m.exec(named)?.[0]
check('0 setup', 'elan is the right program', line !== undefined && line.includes('(zan ') !== elan, line ?? named)
if (clean) check('0 setup', 'no directory of elan', !fs.existsSync(elanBin), elanBin)

const STANDALONE = 'Lean 4: Project: Create Standalone Project'
// The flows of a machine where VS Code uses elan and zan is there too show
// only that zan does not get in the way.
const only = process.env.FLOWS?.split(',') ?? (setup === 'coexist' || fromDesktop ? ['1', '2', '6'] : ['1', '2', '3', '4', '5', '5c', '6'])
const wanted = id => only.includes(id)

if (wanted('5')) await createProject('5a new project, no Lean yet', STANDALONE, path.join(work, 'fresh'), 5 * MINUTE)
const hello = newProject('hello', false)
if (wanted('1')) await openProject('1 open a project', hello)
if (wanted('2')) await setupInformation('2 setup information', hello)
if (wanted('5')) await createProject('5b new project, Lean installed', STANDALONE, path.join(work, 'second'), 5 * MINUTE)
if (wanted('6')) await changeVersion('6 change lean-toolchain', newProject('versions', false), OTHER)
if (wanted('3')) {
    terminal(elan ? `elan toolchain install ${OTHER}` : `zan toolchain install ${OTHER}`)
    await toolchains('3 toolchains', hello, OTHER)
}
if (wanted('4')) await mathlib('4 Mathlib cache', newProject('ml', true))
if (wanted('5c')) await createProject('5c new project with Mathlib', 'Lean 4: Project: Create Project Using Mathlib', path.join(work, 'mathproject'), 10 * MINUTE)
record('0 setup', 'the time of the programs that the extension runs', 'info', times(hello))
if (clean) check('0 setup', 'no directory of elan at the end', !fs.existsSync(elanBin), elanBin)

const cell = text => short(text, 300).replaceAll('|', '\\|').replaceAll('<', '&lt;')
const table = [
    `### ${setup}, ${process.platform}, VS Code ${vscodeVersion}, vscode-lean4 ${extensionVersion}`,
    '',
    '| Flow | Step | Result | What the script saw |',
    '|---|---|---|---|',
    ...results.map(r => `| ${r.flow} | ${r.step} | ${r.status} | ${cell(r.evidence)} |`),
    '',
].join('\n')
fs.writeFileSync(path.join(out, 'results.md'), table)
if (process.env.GITHUB_STEP_SUMMARY) fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, table)
console.log(table)
process.exit(results.some(r => r.status === 'FAIL') ? 1 : 0)
