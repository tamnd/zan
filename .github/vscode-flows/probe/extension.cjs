// Read the state of the extension host for flows.mjs. The answer to a request
// is the value of the JavaScript in its body. It listens on 127.0.0.1 only,
// and flows.mjs starts it only on a CI runner.
const http = require('node:http')
const vscode = require('vscode')

const AsyncFunction = (async () => {}).constructor

exports.activate = context => {
    const server = http.createServer((request, response) => {
        const chunks = []
        request.on('data', chunk => chunks.push(chunk))
        request.on('end', async () => {
            let reply
            try {
                const code = Buffer.concat(chunks).toString('utf8')
                const lean4 = vscode.extensions.getExtension('leanprover.lean4')
                const value = await new AsyncFunction('vscode', 'lean4', code)(vscode, lean4)
                reply = { value: value ?? null }
            } catch (e) {
                reply = { error: String(e?.stack ?? e) }
            }
            response.end(JSON.stringify(reply))
        })
    })
    server.listen(Number(process.env.FLOW_PROBE_PORT ?? 39251), '127.0.0.1')
    context.subscriptions.push({ dispose: () => server.close() })
}
