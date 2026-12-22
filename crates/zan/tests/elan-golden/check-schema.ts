// Check JSON output against the zod schemas that vscode-lean4 uses.
//
// Usage:
//
//   node check-schema.ts <modules> <upstream> <input>...
//
// <modules> is a directory with node_modules/zod and node_modules/semver.
// Use the versions in the package-lock.json of vscode-lean4: zod 3.23.8
// and semver 7.7.4 at the commit in vscode-lean4-schema.ts.
//
// <upstream> is a directory with elan.ts and zod.ts from
// vscode-lean4/src/utils at that commit. The script first checks that each
// part of vscode-lean4-schema.ts is in these files, with no change.
//
// An <input> is a file or a directory. A directory gives each
// `dump-*.json` and `gc-*.json` file in it, as the differential test
// writes them with ZAN_ELAN_DIFF_OUT. A file named `dump-*.json` or
// `gc*.json` is one output. A file named cases.txt gives each output of
// elan in the golden file of the differential test. That file has
// `newest` set to null, so the script puts back the value of elan under
// `--no-net`.
//
// The script needs Node 22.18 or later, which runs TypeScript files.

import { createRequire, stripTypeScriptTypes } from 'node:module'
import { readFileSync, readdirSync, statSync } from 'node:fs'
import { basename, join } from 'node:path'

const NO_NET_NEWEST = { Err: 'Cannot fetch latest release tag under `--no-net`' }

const [modules, upstream, ...inputs] = process.argv.slice(2)
if (modules === undefined || upstream === undefined || inputs.length === 0) {
    console.error('usage: node check-schema.ts <modules> <upstream> <input>...')
    process.exit(2)
}

const require = createRequire(join(modules, 'check-schema.js'))
const z = require('zod')
const semver = require('semver')

const schemaFile = join(import.meta.dirname, 'vscode-lean4-schema.ts')
const vendored = readFileSync(schemaFile, 'utf8')

// Each part starts with a line `// From ...`.
const source = readFileSync(join(upstream, 'elan.ts'), 'utf8') + '\n' + readFileSync(join(upstream, 'zod.ts'), 'utf8')
const parts = vendored.split(/^\/\/ From .*\n/m).slice(1)
let changed = 0
for (const part of parts) {
    const text = part.trimEnd()
    if (!source.includes(text)) {
        console.error(`this part of vscode-lean4-schema.ts is not in ${upstream}:\n${text}\n`)
        changed += 1
    }
}
if (parts.length === 0 || changed > 0) {
    process.exit(1)
}

const code = stripTypeScriptTypes(vendored).replace(/^export /gm, '')
const schemas = new Function('z', 'semver', `${code}\nreturn { dump: stateDumpSchema, gc: elanGcJsonSchema }`)(z, semver)

type Item = { name: string; kind: 'dump' | 'gc'; value: unknown }
const items: Item[] = []

function kindOf(name: string): 'dump' | 'gc' | undefined {
    if (/^dump-.*\.json$/.test(name)) {
        return 'dump'
    }
    if (/^gc.*\.json$/.test(name)) {
        return 'gc'
    }
    return undefined
}

function addFile(path: string) {
    const kind = kindOf(basename(path))
    if (kind !== undefined) {
        items.push({ name: path, kind, value: JSON.parse(readFileSync(path, 'utf8')) })
    }
}

function addCases(path: string) {
    const lines = readFileSync(path, 'utf8').split('\n')
    let caseName = ''
    for (let i = 0; i < lines.length; i++) {
        const line = lines[i]
        if (line.startsWith('=== ')) {
            caseName = line.slice(4)
        } else if (line === '--- dump-state: exit 0') {
            const value = JSON.parse(lines[i + 1])
            if (value.elan_version.newest === null) {
                value.elan_version.newest = NO_NET_NEWEST
            }
            items.push({ name: `${path}: ${caseName}: dump-state`, kind: 'dump', value })
        } else if (line === '--- gc: exit 0') {
            items.push({ name: `${path}: ${caseName}: gc`, kind: 'gc', value: JSON.parse(lines[i + 1]) })
        }
    }
}

for (const input of inputs) {
    if (statSync(input).isDirectory()) {
        for (const name of readdirSync(input).sort()) {
            addFile(join(input, name))
        }
    } else if (basename(input) === 'cases.txt') {
        addCases(input)
    } else {
        addFile(input)
    }
}

const counts = { dump: 0, gc: 0 }
let failed = 0
for (const item of items) {
    counts[item.kind] += 1
    const result = schemas[item.kind].safeParse(item.value)
    if (!result.success) {
        failed += 1
        console.error(`${item.name}: ${JSON.stringify(result.error.issues)}`)
    }
}
console.log(`${parts.length} parts of the schema are the same as upstream`)
console.log(`${counts.dump} dump-state outputs, ${counts.gc} gc outputs, ${failed} do not follow the schema`)
process.exit(failed === 0 && items.length > 0 ? 0 : 1)
