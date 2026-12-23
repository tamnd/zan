// The environment that a desktop gives to a program: no directory of zan or
// elan on PATH, and nothing of the CI runner. On Linux and macOS, a login
// shell adds the directories of the profiles of the user. On Windows, PATH
// comes from the registry.
import * as cp from 'node:child_process'

export function desktopEnv() {
    const env = {}
    if (process.platform === 'win32') {
        for (const [key, value] of Object.entries(process.env)) {
            if (!/^(path|github_.*|runner_.*|actions_.*|ci)$/i.test(key)) env[key] = value
        }
        const scope = name =>
            cp
                .execFileSync('powershell', [
                    '-NoProfile',
                    '-Command',
                    `[Environment]::ExpandEnvironmentVariables([Environment]::GetEnvironmentVariable('Path','${name}'))`,
                ])
                .toString()
                .trim()
        env.Path = `${scope('Machine')};${scope('User')}`
        return env
    }
    for (const key of ['HOME', 'USER', 'LOGNAME', 'DISPLAY', 'XAUTHORITY', 'LANG', 'TMPDIR']) {
        if (process.env[key]) env[key] = process.env[key]
    }
    const mac = process.platform === 'darwin'
    env.LANG ??= 'en_US.UTF-8'
    env.SHELL = mac ? '/bin/zsh' : '/bin/bash'
    env.PATH = mac ? '/usr/bin:/bin:/usr/sbin:/sbin' : '/usr/local/bin:/usr/bin:/bin'
    return env
}
