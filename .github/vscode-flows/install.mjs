// Install a zan that a machine of the workflow built, with its installer.
//
// usage: node install.mjs TREE [ARG...]
//   TREE  the directory with installer/ and target/release/zan
//   ARG   more arguments for install.sh or install.ps1
//
// A server on 127.0.0.1 gives the installer an archive of ZAN in place of a
// release. The installer runs in a new shell of the user, with elan on PATH
// if the user has elan.
import * as cp from 'node:child_process'
import * as crypto from 'node:crypto'
import * as fs from 'node:fs'
import * as http from 'node:http'
import * as os from 'node:os'
import * as path from 'node:path'
import { desktopEnv } from './env.mjs'

const [tree, ...more] = process.argv.slice(2)
const win = process.platform === 'win32'
const installer = path.resolve(tree, 'installer')
const zan = path.resolve(tree, 'target', 'release', win ? 'zan.exe' : 'zan')
const work = fs.mkdtempSync(path.join(process.env.RUNNER_TEMP ?? os.tmpdir(), 'mirror-'))
const arch = process.arch === 'arm64' ? 'aarch64' : 'x86_64'
const system = { win32: 'pc-windows-msvc', darwin: 'apple-darwin', linux: 'unknown-linux-gnu' }[process.platform]
const name = `zan-${arch}-${system}`

const copy = path.join(work, name, win ? 'zan.exe' : 'zan')
fs.mkdirSync(path.join(work, name))
fs.copyFileSync(zan, copy)
fs.chmodSync(copy, 0o755)
const version = cp.execFileSync(copy, ['--version']).toString().split(' ')[1].trim()
const archive = path.join(work, win ? `${name}.zip` : `${name}.tar.gz`)
if (win) {
    cp.execFileSync('powershell', ['-NoProfile', '-Command', `Compress-Archive -Path '${path.join(work, name)}' -DestinationPath '${archive}'`])
} else {
    cp.execFileSync('tar', ['-czf', archive, '-C', work, name])
}
const hash = crypto.createHash('sha256').update(fs.readFileSync(archive)).digest('hex')
const files = {
    [`/v${version}/sha256.sum`]: Buffer.from(`${hash}  ${path.basename(archive)}\n`),
    [`/v${version}/${path.basename(archive)}`]: fs.readFileSync(archive),
}
const server = http.createServer((request, response) => {
    const file = files[request.url]
    console.log(`GET ${request.url} -> ${file ? 200 : 404}`)
    response.writeHead(file ? 200 : 404).end(file)
})
await new Promise(done => server.listen(0, '127.0.0.1', done))

const env = {
    ...desktopEnv(),
    ZAN_INSTALLER_DOWNLOAD_URL: `http://127.0.0.1:${server.address().port}`,
    ZAN_VERSION: version,
}
const [program, args] = win
    ? ['powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(installer, 'install.ps1'), '-Yes', ...more]]
    : [env.SHELL, ['-l', '-i', '-c', 'sh "$@"', 'sh', path.join(installer, 'install.sh'), '-y', ...more]]
const child = cp.spawn(program, args, { env, stdio: ['ignore', 'inherit', 'inherit'] })
child.on('close', code => process.exit(code ?? 1))
