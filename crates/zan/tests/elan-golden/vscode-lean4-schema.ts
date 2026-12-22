// The zod schemas that vscode-lean4 uses to read the output of
// `elan dump-state` and `elan toolchain gc --json`.
//
// Source: https://github.com/leanprover/vscode-lean4
// Commit: 1ec1167768bb75574bfce78dc25f15087379c2bb (master on 2026-12-21).
// The two files are the same at ae3e403e78a44ab933c96167a1746a86777587f8.
// Files: vscode-lean4/src/utils/elan.ts and vscode-lean4/src/utils/zod.ts
// License: Apache-2.0, Copyright the vscode-lean4 authors.
//
// Each part below starts with a `// From` line and is a copy of the
// source with no change. check-schema.ts checks that, and then checks
// JSON output with these schemas. crates/zan/tests/elan.rs also has a
// check in Rust that follows the schemas field by field. The extension
// reads the version of elan from `elan --version` with the regular
// expression /^elan (\S+)/.

// From src/utils/zod.ts.
export const semVerSchema = z.string().transform((v, ctx) => {
    const parsed = semver.parse(v)
    if (parsed === null) {
        ctx.addIssue({ code: z.ZodIssueCode.custom, message: 'Invalid semver' })
        return z.NEVER
    }
    return parsed
})

// From src/utils/elan.ts.

function zodElanResult<T extends ZodTypeAny>(zodValue: T) {
    return z.union([
        z.object({
            Ok: zodValue,
        }),
        z.object({
            Err: z.string(),
        }),
    ])
}

function zodElanUnresolvedToolchain() {
    return z.union([
        z.object({
            Local: z.object({
                name: z.string(),
            }),
        }),
        z.object({
            Remote: z.object({
                origin: z.string(),
                release: z.string(),
                from_channel: z.nullable(z.string()),
            }),
        }),
        z.object({
            Path: z.object({
                path: z.string()
            })
        })
    ])
}

function zodElanToolchainResolution() {
    return z.object({
        live: zodElanResult(z.string()),
        cached: z.nullable(z.string()),
    })
}

// From parseElanStateDump.
    const stateDumpSchema = z.object({
        elan_version: z.object({
            current: semVerSchema,
            newest: zodElanResult(semVerSchema),
        }),
        toolchains: z.object({
            installed: z.array(
                z.object({
                    resolved_name: z.string(),
                    path: z.string(),
                }),
            ),
            default: z.nullable(
                z.object({
                    unresolved: zodElanUnresolvedToolchain(),
                    resolved: zodElanToolchainResolution(),
                }),
            ),
            active_override: z.nullable(
                z.object({
                    unresolved: zodElanUnresolvedToolchain(),
                    reason: z.union([
                        z.literal('Environment'),
                        z.object({ OverrideDB: z.string() }),
                        z.object({ ToolchainFile: z.string() }),
                        z.object({ LeanpkgFile: z.string() }),
                        z.object({ InToolchainDirectory: z.string() }),
                    ]),
                }),
            ),
            resolved_active: z.nullable(zodElanToolchainResolution()),
        }),
    })

// From the parser of `elan toolchain gc --json`.
    const elanGcJsonSchema = z.object({
        unused_toolchains: z.array(z.string()),
        used_toolchains: z.array(
            z.object({
                user: z.string(),
                toolchain: z.string(),
            }),
        ),
    })
