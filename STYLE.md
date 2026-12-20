# Style guide

This file has the rules for text in zan: command output, error messages, documentation, issues and pull requests.

## Writing

We use simple technical English, based on ASD-STE100.

- Write one instruction in one sentence.
- Keep procedural sentences to 20 words or fewer. Keep descriptive sentences to 25 words or fewer.
- Use the active voice. Write "zan deletes the file", not "the file is deleted".
- Use the imperative mood for instructions. Write "Run `zan sync`".
- Use one word for one meaning. For example, "toolchain" always means a Lean release that zan can install.
- Do not use a dash to join two sentences. Write two sentences.
- Do not break a sentence across two lines in Markdown source.
- Do not use horizontal rules in Markdown.

## Command output

- Standard output is for data. Standard error is for messages to people.
- Write messages in the past tense for completed work: "Installed toolchain v4.37.1 in 9.4s".
- Show counts and units: "Fetched 8,912 artifacts (512 MiB) in 8.7s".
- Show durations with one unit: `9ms`, `8.7s`, `1m 52s`.
- Do not use color as the only signal. The output must be clear with `NO_COLOR=1`.
- Do not print a progress bar when standard error is not a terminal.

## Errors

Each error has a code, a message, optional causes and optional hints.

```text
error[Z0201]: Refusing to compile 1,204 modules of `mathlib` that should come from the cache
  cause: your lean-toolchain is v4.37.0 but mathlib was cached with v4.37.1
hint: Run `zan toolchain pin v4.37.1`
```

- The message tells what failed. It starts with a capital letter and has no period at the end.
- A cause tells why it failed.
- A hint tells the user what to do next. A hint is a complete instruction.
- Do not show a stack trace unless the user gives `-v`.

## Code

- Run `cargo fmt` and `cargo clippy` before each commit.
- Write a doc comment for each public item.
- Use `thiserror` for error types in library crates.
- Do not use `unwrap` outside tests, unless a comment tells why it cannot fail.
