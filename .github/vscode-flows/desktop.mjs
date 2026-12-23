// Install VS Code as a user does, and start it from the desktop: with the
// Finder on macOS, and with the shortcut of the Start menu on Windows. The
// program then has the environment that the desktop gives to it.
//
// usage: node desktop.mjs install
//
// The script cannot give options to a program that the desktop starts, so
// the port for its access to the window is in `~/.vscode/argv.json`.
import * as cp from 'node:child_process'
import * as fs from 'node:fs'
import * as os from 'node:os'
import * as path from 'node:path'
import { fileURLToPath } from 'node:url'
import { chromium } from 'playwright-core'
import { desktopEnv } from './env.mjs'

const PORT = 39252
const win = process.platform === 'win32'
const home = os.homedir()
const APP = '/Applications/Visual Studio Code.app'
const local = path.join(home, 'AppData', 'Local')
const roaming = path.join(home, 'AppData', 'Roaming')
const LINK = path.join(roaming, 'Microsoft', 'Windows', 'Start Menu', 'Programs', 'Visual Studio Code', 'Visual Studio Code.lnk')

export const userData = win ? path.join(roaming, 'Code') : path.join(home, 'Library', 'Application Support', 'Code')
export const cli = win
    ? path.join(local, 'Programs', 'Microsoft VS Code', 'bin', 'code.cmd')
    : path.join(APP, 'Contents', 'Resources', 'app', 'bin', 'code')

const sleep = ms => new Promise(done => setTimeout(done, ms))
const run = (program, args, more = {}) => cp.execFileSync(program, args, { stdio: 'inherit', timeout: 10 * 60_000, ...more })
const powershell = script =>
    cp.spawnSync('powershell', ['-NoProfile', '-Command', script], { encoding: 'utf8', timeout: 60_000 }).stdout.trim()

// Install VS Code and the program that reads its state.
function install() {
    const work = fs.mkdtempSync(path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), 'desktop-'))
    const kind = win ? 'win32-x64-user' : process.arch === 'arm64' ? 'darwin-arm64' : 'darwin'
    const file = path.join(work, win ? 'setup.exe' : 'vscode.zip')
    run('curl', ['-sSfL', '--retry', '5', '-o', file, `https://update.code.visualstudio.com/latest/${kind}/stable`])
    if (win) {
        run(file, ['/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/MERGETASKS=!runcode'], { env: desktopEnv() })
        if (!fs.existsSync(LINK)) throw new Error(`no shortcut ${LINK}`)
    } else {
        run('ditto', ['-xk', file, '/Applications'])
    }

    const probe = path.join(path.dirname(fileURLToPath(import.meta.url)), 'probe')
    const { name, publisher, version } = JSON.parse(fs.readFileSync(path.join(probe, 'package.json'), 'utf8'))
    fs.cpSync(probe, path.join(work, 'vsix', 'extension'), { recursive: true })
    fs.writeFileSync(
        path.join(work, 'vsix', '[Content_Types].xml'),
        '<?xml version="1.0" encoding="utf-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension=".json" ContentType="application/json"/><Default Extension=".cjs" ContentType="application/javascript"/><Default Extension=".vsixmanifest" ContentType="text/xml"/></Types>',
    )
    fs.writeFileSync(
        path.join(work, 'vsix', 'extension.vsixmanifest'),
        `<?xml version="1.0" encoding="utf-8"?><PackageManifest Version="2.0.0" xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011"><Metadata><Identity Language="en-US" Id="${name}" Version="${version}" Publisher="${publisher}"/><DisplayName>${name}</DisplayName><Description xml:space="preserve">${name}</Description></Metadata><Installation><InstallationTarget Id="Microsoft.VisualStudio.Code"/></Installation><Dependencies/><Assets><Asset Type="Microsoft.VisualStudio.Code.Manifest" Path="extension/package.json" Addressable="true"/></Assets></PackageManifest>`,
    )
    const zip = path.join(work, 'probe.zip')
    run(win ? 'C:\\Windows\\System32\\tar.exe' : '/usr/bin/tar', ['-a', '-cf', zip, 'extension.vsixmanifest', '[Content_Types].xml', 'extension'], {
        cwd: path.join(work, 'vsix'),
    })
    fs.renameSync(zip, path.join(work, 'probe.vsix'))
    for (const extension of ['leanprover.lean4', path.join(work, 'probe.vsix')]) {
        run(win ? `"${cli}"` : cli, ['--install-extension', win ? `"${extension}"` : extension], { shell: win, env: desktopEnv() })
    }
    fs.mkdirSync(path.join(home, '.vscode'), { recursive: true })
    fs.writeFileSync(path.join(home, '.vscode', 'argv.json'), JSON.stringify({ 'enable-crash-reporter': false, 'remote-debugging-port': String(PORT) }))
}

// Write the PATH that a new program of the desktop has before zan is there.
function pathBefore() {
    const env = desktopEnv()
    const text = win ? env.Path : cp.spawnSync(env.SHELL, ['-l', '-i', '-c', 'echo "$PATH"'], { env, encoding: 'utf8' }).stdout
    fs.writeFileSync(path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), 'path-before.txt'), text.trim())
    console.log(`PATH before zan: ${text.trim()}`)
}

// Open the program on the desktop. Gives the way that worked.
function open() {
    if (!win) {
        const script = `tell application "Finder" to open (POSIX file "${APP}" as alias)`
        const r = cp.spawnSync('osascript', ['-e', script], { encoding: 'utf8', timeout: 60_000 })
        if (r.status === 0) return 'the Finder opened the application'
        // The runner can refuse the control of the Finder. launchd has the
        // same environment as the Finder.
        cp.spawnSync('launchctl', ['remove', 'zan.vscode'])
        run('launchctl', ['submit', '-l', 'zan.vscode', '--', '/usr/bin/open', '-n', APP])
        return `launchd opened the application, because the Finder did not: ${r.stderr}`
    }
    // The shell of the desktop opens the shortcut, with its own environment
    // and not the one of this script. A PATH from this script has no zan.
    const env = { ...desktopEnv(), Path: 'C:\\Windows\\System32;C:\\Windows' }
    if (Number(powershell('@(Get-Process explorer -ErrorAction SilentlyContinue).Count')) > 0) {
        cp.spawn('explorer.exe', [LINK], { env, detached: true, stdio: 'ignore' }).unref()
        return 'the Explorer of the desktop opened the shortcut of the Start menu'
    }
    run('schtasks', ['/create', '/f', '/it', '/tn', 'zan-vscode', '/sc', 'once', '/st', '00:00', '/tr', `explorer.exe \\"${LINK}\\"`])
    run('schtasks', ['/run', '/tn', 'zan-vscode'])
    return 'the task scheduler opened the shortcut of the Start menu, because no Explorer runs'
}

// Start VS Code. The result has the functions that flows.mjs uses of an
// application that Playwright started.
export async function start() {
    const how = open()
    let browser
    for (let i = 0; i < 90 && !browser; i++) {
        await sleep(1000)
        browser = await chromium.connectOverCDP(`http://127.0.0.1:${PORT}`).catch(() => undefined)
    }
    if (!browser) throw new Error(`VS Code did not start: ${how}`)
    const windows = () =>
        browser
            .contexts()
            .flatMap(c => c.pages())
            .filter(p => p.url().includes('workbench'))
    for (let i = 0; i < 60 && windows().length === 0; i++) await sleep(1000)
    if (windows().length === 0) throw new Error(`VS Code has no window: ${how}`)
    return { how, windows, close: () => browser.close() }
}

const running = () =>
    win
        ? Number(powershell('@(Get-Process Code -ErrorAction SilentlyContinue).Count')) > 0
        : cp.spawnSync('pgrep', ['-f', `${APP}/Contents/MacOS`]).status === 0

// Wait for the end of VS Code, and stop it if it does not end.
export async function waitForEnd() {
    for (let i = 0; i < 20; i++) {
        const open = await fetch(`http://127.0.0.1:${PORT}/json/version`).then(() => true, () => false)
        if (!open && !running()) return
        await sleep(1000)
    }
    if (win) cp.spawnSync('taskkill', ['/f', '/t', '/im', 'Code.exe'])
    else cp.spawnSync('pkill', ['-f', `${APP}/Contents`])
    await sleep(3000)
}

// Take a picture of the whole screen.
export function screenshot(file) {
    if (!win) return cp.spawnSync('screencapture', ['-x', file], { encoding: 'utf8', timeout: 30_000 }).stderr
    return powershell(`Add-Type -AssemblyName System.Windows.Forms, System.Drawing
        $b = [System.Windows.Forms.SystemInformation]::VirtualScreen
        $i = New-Object System.Drawing.Bitmap $b.Width, $b.Height
        [System.Drawing.Graphics]::FromImage($i).CopyFromScreen($b.Location, [System.Drawing.Point]::Empty, $b.Size)
        $i.Save('${file}')`)
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url) && process.argv[2] === 'install') {
    install()
    pathBefore()
}
