//! `lake serve` in the `lake` proxy.
//!
//! The editor starts the language server with `lake serve`. Lake loads the
//! workspace and runs `lean --server` with the environment of the
//! workspace (`augmentedEnvVars`). In this environment, `LAKE` is the
//! `lake` of the toolchain, also when `LAKE` was set before. The file
//! workers of the server run `$LAKE setup-file`. So with the real
//! `lake serve`, the workers do not go through the proxy, and the memo of
//! `lake setup-file` in [`crate::setup`] is not used.
//!
//! So zan starts `lean --server` itself, as Lake does, with one change:
//! `LAKE` is the `lake` proxy. zan gets the environment as for
//! `lake env <program>`, because Lake makes it in the same way. The first
//! time, zan runs `lake env <zan> --zan-record-lake-env <file>`, and the
//! recorder writes the environment and stops. zan keeps it in the record of
//! `lake env` (`.lake/zan/env-v1.json`, the answer `serve`). The next time,
//! zan does not start Lake. zan records the environment only when Lake
//! wrote nothing while it loaded the workspace, so that the next server
//! gets the same messages.
//!
//! zan gives the call to the real `lake serve` when it cannot do the same
//! as Lake:
//!
//! - the arguments are not `serve` or `serve -- <args>`;
//! - the workspace has no configuration file;
//! - the configuration has the text `ServerArgs`, because zan does not
//!   know the `moreGlobalServerArgs` that Lake adds to the arguments;
//! - `LAKE_SANDBOX` is set, because Lake runs `serve` and `env` with
//!   different sandbox rules;
//! - there is no `lake` proxy next to this one;
//! - `lake env` fails. Then Lake cannot load the workspace, and
//!   `lake serve` starts `lean --server` without it and reports the error.
//!   zan does not show the output of `lake env`, so the editor gets only
//!   the messages of `lake serve`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use zan_errors::Diagnostic;

use crate::lake::{self, Ran};
use crate::proxy::{Prepared, exec, run_error, wait};

/// The text in a configuration that can set `moreGlobalServerArgs` (or the
/// older `moreServerArgs`).
const SERVER_ARGS: &[u8] = b"ServerArgs";

/// Run `lake serve` for the arguments `args` of `lake`. The arguments are
/// `serve` or `serve -- <args>` (see [`lake::fast`]).
pub(crate) fn run(lake: Prepared, args: &[OsString]) -> Result<Ran, Diagnostic> {
    let given = lake::environment(&lake.command);
    let proxy = lake
        .proxies
        .as_deref()
        .map(|dir| dir.join(format!("lake{}", std::env::consts::EXE_SUFFIX)))
        .filter(|proxy| proxy.is_file());
    let Some(proxy) = proxy.filter(|_| can_serve(&lake.cwd, &given)) else {
        return lake_serve(lake, args);
    };
    let Some(env) = environment(&lake, &given, true)? else {
        return lake_serve(lake, args);
    };
    let Some(lean) = env
        .get(OsStr::new("LEAN"))
        .map(PathBuf::from)
        .filter(|lean| lean.is_absolute() && lean.is_file())
    else {
        return lake_serve(lake, args);
    };

    // The same command as in `Lake.serve`: `lean --server`, the arguments
    // after `--`, and the environment of the workspace.
    let mut command = Command::new(lean);
    command
        .arg("--server")
        .args(args.get(3..).unwrap_or_default())
        .env_clear()
        .envs(env)
        .env("LAKE", proxy);
    Ok(Ran::Done(exec(command)?))
}

/// The environment that `lake env` gives a program in the workspace of
/// `lake`, from the record or from Lake. `given` is the environment of
/// Lake. `None` if Lake cannot load the workspace. With `messages`, the
/// messages of Lake go to stderr.
pub(crate) fn environment(
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    messages: bool,
) -> Result<Option<BTreeMap<OsString, OsString>>, Diagnostic> {
    let file = lake.cwd.join(".lake/zan").join(lake::ENV_RECORD);
    let recorded = lake::read_record(&file, &lake::key(lake, given))
        .and_then(|record| lake::replay_env(record["serve"].as_array()?, given));
    match recorded {
        Some(env) => Ok(Some(env)),
        None => record(lake, given, &file, messages),
    }
}

/// `true` if zan can start the server as Lake does for the workspace in
/// `cwd`.
fn can_serve(cwd: &Path, given: &BTreeMap<OsString, OsString>) -> bool {
    if given.contains_key(OsStr::new("LAKE_SANDBOX")) {
        return false;
    }
    let mut has_config = false;
    for name in ["lakefile.lean", "lakefile.toml"] {
        let path = cwd.join(name);
        if !path.is_file() {
            continue;
        }
        let Ok(text) = fs::read(&path) else {
            return false;
        };
        if text
            .windows(SERVER_ARGS.len())
            .any(|window| window == SERVER_ARGS)
        {
            return false;
        }
        has_config = true;
    }
    has_config
}

/// Run `lake env` with the recorder, and give the environment that Lake
/// makes. Record it if Lake wrote nothing. `None` if Lake failed or did
/// something that zan does not expect. See [`environment`].
fn record(
    lake: &Prepared,
    given: &BTreeMap<OsString, OsString>,
    file: &Path,
    messages: bool,
) -> Result<Option<BTreeMap<OsString, OsString>>, Diagnostic> {
    let (Ok(recorder), Some(Ok(()))) = (
        std::env::current_exe(),
        file.parent().map(fs::create_dir_all),
    ) else {
        return Ok(None);
    };
    let dump = file.with_file_name(format!("serve-v1.{}.tmp", std::process::id()));
    let mut command = Command::new(lake.command.get_program());
    for (name, value) in lake.command.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    // The editor writes to stdin for the server, so Lake must not read it.
    command
        .arg("env")
        .arg(recorder)
        .arg(lake::RECORD)
        .arg(&dump)
        .current_dir(&lake.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = command.output().map_err(|e| run_error(&command, e))?;
    let dumped = fs::read(&dump);
    zan_fs::clean_file(&dump);
    let Ok(dumped) = dumped else {
        return Ok(None);
    };
    if !output.status.success() || !output.stdout.is_empty() {
        return Ok(None);
    }
    let env = lake::parse_dump(&dumped);
    if output.stderr.is_empty() {
        if let Some(entries) = lake::changes(given, &env) {
            lake::store(file, &lake::key(lake, given), "serve", entries);
        }
    } else if messages {
        // The warnings from the load of the workspace, as `lake serve`
        // writes them before it starts the server.
        let _ = io::stderr().lock().write_all(&output.stderr);
    }
    Ok(Some(env))
}

/// Run the real `lake serve`.
fn lake_serve(lake: Prepared, args: &[OsString]) -> Result<Ran, Diagnostic> {
    let mut command = lake.command;
    command.args(args.iter().skip(1));
    Ok(Ran::Lake(wait(command)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_args_in_the_configuration_go_to_lake() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let given = BTreeMap::new();
        assert!(!can_serve(cwd, &given), "no configuration");
        fs::write(cwd.join("lakefile.toml"), "name = \"p\"\n").unwrap();
        assert!(can_serve(cwd, &given));
        let sandbox = BTreeMap::from([("LAKE_SANDBOX".into(), "1".into())]);
        assert!(!can_serve(cwd, &sandbox));
        fs::write(
            cwd.join("lakefile.lean"),
            "package p where\n  moreGlobalServerArgs := #[\"-Dx=1\"]\n",
        )
        .unwrap();
        assert!(!can_serve(cwd, &given));
    }
}
