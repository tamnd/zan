use std::ffi::OsString;

use zan_cli::args::{
    BuildArgs, CacheCommand, ColorArg, Command, LinkModeArg, NewArgs, PackCommand, PlatformArg,
    SelfCommand, Template,
};
use zan_cli::value::MemLimit;
use zan_output::{ColorChoice, Mode};

fn parse(args: &[&str]) -> zan_cli::Cli {
    let mut all = vec!["zan"];
    all.extend_from_slice(args);
    zan_cli::parse(all).unwrap_or_else(|e| panic!("{args:?}: {e}"))
}

fn no_env(_: &str) -> Option<OsString> {
    None
}

#[test]
fn global_options_after_the_command() {
    let cli = parse(&[
        "build",
        "Foo",
        "--offline",
        "-j",
        "8",
        "--link-mode",
        "hardlink",
        "--mem",
        "80%",
    ]);
    assert!(cli.global.offline);
    assert_eq!(cli.global.jobs.map(usize::from), Some(8));
    assert_eq!(cli.global.link_mode, Some(LinkModeArg::Hardlink));
    assert_eq!(cli.global.mem, Some(MemLimit::Percent(80)));
    match cli.command {
        Command::Build(BuildArgs {
            targets,
            allow_build,
            ..
        }) => {
            assert_eq!(targets, ["Foo"]);
            assert_eq!(allow_build, None);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn allow_build_with_and_without_packages() {
    match parse(&["build", "--allow-build"]).command {
        Command::Build(args) => assert_eq!(args.allow_build, Some(vec![])),
        other => panic!("{other:?}"),
    }
    match parse(&["build", "--allow-build=batteries,aesop"]).command {
        Command::Build(args) => assert_eq!(
            args.allow_build,
            Some(vec!["batteries".into(), "aesop".into()])
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn new_with_mathlib() {
    match parse(&["new", "foo", "--template", "math-lax", "--mathlib"]).command {
        Command::New(NewArgs {
            path,
            template,
            mathlib,
            lean,
            no_artifacts,
        }) => {
            assert_eq!(path.to_str(), Some("foo"));
            assert_eq!(template, Some(Template::MathLax));
            assert_eq!(mathlib.as_deref(), Some(""));
            assert!(!lean);
            assert!(!no_artifacts);
        }
        other => panic!("{other:?}"),
    }
    match parse(&["new", "--mathlib=v4.21.0", "foo", "--no-artifacts"]).command {
        Command::New(args) => {
            assert_eq!(args.mathlib.as_deref(), Some("v4.21.0"));
            assert!(args.no_artifacts);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn cache_stage_and_unstage() {
    let Command::Cache(CacheCommand::Stage(stage)) =
        parse(&["cache", "stage", "m.jsonl", "dir", "--force-overwrite"]).command
    else {
        panic!("not `cache stage`");
    };
    assert_eq!(stage.mappings, std::path::Path::new("m.jsonl"));
    assert_eq!(stage.dir, std::path::Path::new("dir"));
    assert!(stage.force_overwrite);

    let Command::Cache(CacheCommand::Unstage(unstage)) = parse(&[
        "cache",
        "unstage",
        "dir",
        "pkg",
        "--service",
        "s",
        "--scope",
        "x",
    ])
    .command
    else {
        panic!("not `cache unstage`");
    };
    assert_eq!(unstage.package.as_deref(), Some("pkg"));
    assert_eq!(unstage.service.as_deref(), Some("s"));
    assert_eq!(unstage.scope.as_deref(), Some("x"));
    assert!(unstage.repo.is_none() && !unstage.force_overwrite);
    assert_eq!(
        parse(&["cache", "unstage", "dir"]).command.path(),
        "cache unstage"
    );
}

#[test]
fn cache_put_and_put_staged() {
    let Command::Cache(CacheCommand::Put(put)) = parse(&[
        "cache",
        "put",
        "m.jsonl",
        "--package",
        "p",
        "--service",
        "s",
        "--repo",
        "o/r",
        "--platform",
        "x86_64-unknown-linux-gnu",
        "--toolchain",
        "leanprover/lean4:v4.38.0",
        "--max-transfers",
        "4",
    ])
    .command
    else {
        panic!("not `cache put`");
    };
    assert_eq!(put.mappings, std::path::Path::new("m.jsonl"));
    assert_eq!(put.package.as_deref(), Some("p"));
    assert_eq!(put.upload.service.as_deref(), Some("s"));
    assert_eq!(put.upload.repo.as_deref(), Some("o/r"));
    assert_eq!(put.upload.max_transfers, 4);
    assert!(!put.upload.force_overwrite && put.rev.is_none());

    let cli = parse(&[
        "cache",
        "put-staged",
        "dir",
        "--rev",
        "abc",
        "--scope",
        "x",
        "--force-overwrite",
    ]);
    assert_eq!(cli.command.path(), "cache put-staged");
    let Command::Cache(CacheCommand::PutStaged(staged)) = cli.command else {
        panic!("not `cache put-staged`");
    };
    assert_eq!(staged.dir, std::path::Path::new("dir"));
    assert_eq!(staged.rev.as_deref(), Some("abc"));
    assert_eq!(staged.upload.scope.as_deref(), Some("x"));
    assert_eq!(staged.upload.max_transfers, 16);
    assert!(staged.upload.force_overwrite);
    assert!(zan_cli::parse(["zan", "cache", "put", "m", "--scope", "a", "--repo", "o/r"]).is_err());
    assert!(zan_cli::parse(["zan", "cache", "put-staged", "d", "--package", "p"]).is_err());
}

#[test]
fn command_paths() {
    assert_eq!(
        parse(&["cache", "get", "--mathlib"]).command.path(),
        "cache get"
    );
    assert_eq!(parse(&["self", "update"]).command.path(), "self update");
    assert_eq!(
        parse(&["toolchain", "import-elan"]).command.path(),
        "toolchain import-elan"
    );
    assert_eq!(parse(&["exe", "main", "--", "-x"]).command.path(), "run");
    assert!(matches!(
        parse(&["cache", "dir"]).command,
        Command::Cache(CacheCommand::Dir)
    ));
    assert!(matches!(
        parse(&["self", "uninstall", "--purge", "-y"]).command,
        Command::Zan(SelfCommand::Uninstall {
            purge: true,
            yes: true
        })
    ));
}

#[test]
fn pack_and_its_import() {
    let line = [
        "pack",
        "a.zanpack",
        "--platform",
        "windows-x86_64,macos-aarch64",
        "--platform",
        "linux-x86_64",
    ];
    let command = parse(&line).command;
    assert_eq!(command.path(), "pack");
    let Command::Pack(args) = command else {
        panic!("not `pack`");
    };
    assert!(args.command.is_none());
    assert_eq!(args.file.unwrap().to_str(), Some("a.zanpack"));
    assert_eq!(
        args.platform,
        [
            PlatformArg::WindowsX8664,
            PlatformArg::MacosAarch64,
            PlatformArg::LinuxX8664
        ]
    );

    let command = parse(&["pack", "import", "a.zanpack"]).command;
    assert_eq!(command.path(), "pack import");
    let Command::Pack(args) = command else {
        panic!("not `pack`");
    };
    let Some(PackCommand::Import { file }) = args.command else {
        panic!("not `pack import`");
    };
    assert_eq!(file.to_str(), Some("a.zanpack"));
}

#[test]
fn trailing_arguments_pass_through() {
    match parse(&["env", "lean", "--run", "Main.lean"]).command {
        Command::Env(args) => assert_eq!(args.command, ["lean", "--run", "Main.lean"]),
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_name_and_the_arguments_of_a_program() {
    let run = |line: &[&str]| match parse(line).command {
        Command::Run(args) => {
            let words = args.args.iter().map(|a| a.to_str().unwrap().to_owned());
            (args.name.clone(), words.collect::<Vec<_>>())
        }
        other => panic!("{other:?}"),
    };
    let named = |words: &[&str]| {
        let words = words.iter().map(|w| (*w).to_owned()).collect();
        (Some("main".to_owned()), words)
    };
    assert_eq!(run(&["run"]), (None, vec![]));
    assert_eq!(run(&["run", "--"]), (None, vec![]));
    assert_eq!(run(&["run", "--", "main"]), (None, vec!["main".to_owned()]));
    assert_eq!(run(&["exe", "main"]), named(&[]));
    // Options of zan are only before the name.
    assert_eq!(
        run(&["run", "--offline", "main", "--json", "-v", "a"]),
        named(&["--json", "-v", "a"])
    );
    assert!(parse(&["run", "--offline", "main"]).global.offline);
    assert!(!parse(&["run", "main", "--offline"]).global.offline);
    // Only the first `--` after the name is not for the program.
    assert_eq!(run(&["run", "main", "--", "--flag"]), named(&["--flag"]));
    assert_eq!(run(&["run", "main", "--", "--"]), named(&["--"]));
    assert_eq!(
        run(&["run", "main", "a", "--", "b"]),
        named(&["a", "--", "b"])
    );
    let Command::Run(args) = parse(&["run", "--allow-build=x,y", "main"]).command else {
        panic!("not `run`");
    };
    assert_eq!(args.allow_build.unwrap(), ["x", "y"]);
    assert!(zan_cli::parse(["zan", "run", "--no-such-option", "main"]).is_err());
}

// Lake gets all from the first word that is not an option of zan, also a
// `--` that comes first.
#[test]
fn arguments_for_lake() {
    let args = |line: &[&str]| match parse(line).command {
        Command::Lint(args) | Command::Check(args) => (args.allow_build, args.args),
        other => panic!("{other:?}"),
    };
    assert_eq!(args(&["lint"]), (None, vec![]));
    for (line, words) in [
        (
            &["lint", "--", "-x", "--", "a b"][..],
            &["--", "-x", "--", "a b"][..],
        ),
        (&["lint", "--"], &["--"]),
        (&["lint", "-v", "--", "-v"], &["--", "-v"]),
        (
            &["lint", "--builtin-lint", "A", "-v"],
            &["--builtin-lint", "A", "-v"],
        ),
        (&["lint", "A", "--", "x"], &["A", "--", "x"]),
        (
            &["lint", "--linters=.x", "--json"],
            &["--linters=.x", "--json"],
        ),
        (&["check", "--paranoid"], &["--paranoid"]),
        (&["check", "--json", "--paranoid"], &["--paranoid"]),
        (&["check", "-q"], &[]),
    ] {
        let (allow, got) = args(line);
        assert_eq!(allow, None, "{line:?}");
        assert_eq!(got, words, "{line:?}");
    }
    let (allow, words) = args(&["lint", "--allow-build=a,b", "--", "x"]);
    assert_eq!(allow.unwrap(), ["a", "b"]);
    assert_eq!(words, ["--", "x"]);
}

#[test]
fn usage_errors() {
    for args in [
        vec!["zan", "build", "--jobs", "0"],
        vec!["zan", "build", "--mem", "lots"],
        vec!["zan", "build", "--mirror", "nourl"],
        vec!["zan", "build", "-q", "-v"],
        vec!["zan", "toolchain", "install"],
        vec!["zan", "cache", "get", "--mathlib", "--lake"],
        vec!["zan", "pack"],
        vec!["zan", "pack", "import"],
        vec!["zan", "pack", "a.zanpack", "--platform", "windows"],
        vec!["zan", "pack", "--platform", "linux-x86_64", "import", "a"],
    ] {
        let err = zan_cli::parse(&args).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{args:?}");
    }
}

#[test]
fn output_settings() {
    let s = parse(&["build"]).global.output(no_env);
    assert_eq!(
        (s.mode, s.color, s.progress),
        (Mode::Normal, ColorChoice::Auto, true)
    );

    let s = parse(&["build", "-qq"]).global.output(no_env);
    assert_eq!((s.mode, s.progress), (Mode::Silent, false));

    let s = parse(&["build", "-vv", "--color", "never"])
        .global
        .output(no_env);
    assert_eq!(
        (s.mode, s.verbosity, s.color),
        (Mode::Verbose, 2, ColorChoice::Never)
    );

    let s = parse(&["build", "--json", "-v"]).global.output(no_env);
    assert_eq!((s.mode, s.progress), (Mode::Json, false));

    let env = |name: &str| (name == "ZAN_QUIET").then(|| OsString::from("1"));
    assert_eq!(parse(&["build"]).global.output(env).mode, Mode::Quiet);
    assert_eq!(
        parse(&["build", "-v"]).global.output(env).mode,
        Mode::Verbose
    );

    assert_eq!(
        parse(&["build", "--color", "always"]).global.color,
        Some(ColorArg::Always)
    );
}

#[test]
fn help_text() {
    let top = zan_cli::help_text(&[]).unwrap();
    assert!(top.contains("Usage: zan"));
    let get = zan_cli::help_text(&["cache".into(), "get".into()]).unwrap();
    assert!(get.contains("Usage: zan cache get"), "{get}");
    let code = zan_cli::help_text(&["z0507".into()]).unwrap();
    assert!(code.starts_with("Z0507: "));
    assert!(zan_cli::help_text(&["cache".into(), "nope".into()]).is_err());
}
