//! The mirrors of `--mirror` and `ZAN_MIRROR`.
//!
//! A mirror is a file tree in the layout of the upstream URLs. Each mirror
//! stands in for an upstream URL prefix, and zan asks only the mirror. The
//! known names are short forms of prefixes.
//!
//! `MATHLIB_CACHE_GET_URL`, the `RESERVOIR_API_*` variables and
//! `LAKE_PKG_URL_MAP` come first: they choose the upstream URL. Then the
//! mirrors change that URL. The manifest, the lakefiles and the store keep
//! the upstream URL.
//!
//! Lake does not know the mirrors. So they do not change what a `lake` that
//! zan starts downloads by itself.

use zan_cli::args::GlobalArgs;
use zan_errors::{Code, Diagnostic};
use zan_http::Mirrors;

/// Each known name, the upstream prefixes that it covers, and the path on
/// the mirror for each prefix. A toolchain is at `/<origin>/<tag>/<asset>`.
const KNOWN: [(&str, &[(&str, &str)]); 4] = [
    (
        "toolchains",
        &[
            ("https://releases.lean-lang.org/lean4", zan_catalogue::LEAN4),
            (
                "https://github.com/leanprover/lean4/releases/download",
                zan_catalogue::LEAN4,
            ),
            (
                "https://github.com/leanprover/lean4-nightly/releases/download",
                zan_catalogue::LEAN4_NIGHTLY,
            ),
        ],
    ),
    ("reservoir", &[("https://reservoir.lean-lang.org", "")]),
    (
        "mathlib-cache",
        &[(zan_cache_mathlib::location::DEFAULT_BASE_URL, "")],
    ),
    // The `leantar` of tamnd/leantar is at `/<tag>/<asset>`.
    ("leantar", &[(crate::leantar::BASE_URL, "")]),
];

/// The mirrors of the global options.
pub(crate) fn mirrors(global: &GlobalArgs) -> Result<Mirrors, Diagnostic> {
    let mut mirrors = Mirrors::default();
    for mirror in global.mirrors() {
        if mirror.url.is_empty() {
            return Err(bad(&mirror.name, "it has no URL"));
        }
        if let Some((_, prefixes)) = KNOWN.iter().find(|(name, _)| *name == mirror.name) {
            for (upstream, path) in *prefixes {
                let url = format!("{}/{path}", mirror.url.trim_end_matches('/'));
                mirrors
                    .add(upstream, &url)
                    .map_err(|e| bad(&mirror.name, e.to_string()))?;
            }
        } else if mirror.name.contains("://") {
            mirrors
                .add(&mirror.name, &mirror.url)
                .map_err(|e| bad(&mirror.name, e.to_string()))?;
        } else {
            return Err(bad(&mirror.name, "zan does not know this name"));
        }
    }
    Ok(mirrors)
}

fn bad(name: &str, cause: impl Into<String>) -> Diagnostic {
    let names: Vec<String> = KNOWN.iter().map(|(name, _)| format!("`{name}`")).collect();
    Diagnostic::new(
        Code::SettingInvalid,
        format!("the mirror `{}` is not valid", zan_http::redact_url(name)),
    )
    .cause(cause)
    .hint(format!(
        "Write NAME=URL in `--mirror` or `ZAN_MIRROR`, where NAME is {} or an upstream URL such as `https://github.com`",
        names.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(options: &[&str]) -> Result<Mirrors, Diagnostic> {
        let mut args = vec!["zan", "toolchain", "list"];
        for option in options {
            args.extend(["--mirror", option]);
        }
        mirrors(&zan_cli::parse(args).unwrap().global)
    }

    #[test]
    fn known_names_cover_the_upstream_urls() {
        let mirrors = of(&[
            "toolchains=https://m.example/lean/",
            "reservoir=https://m.example/r;mathlib-cache=https://m.example/c",
            "leantar=https://m.example/t",
        ])
        .unwrap();
        let asset = |template: &str| {
            template
                .replace("{tag}", "T")
                .replace("lean-{version}-{platform}.tar.zst", "f")
        };
        for (url, mirror) in [
            (
                asset(zan_catalogue::LEAN4_TEMPLATE),
                "https://m.example/lean/leanprover/lean4/T/f",
            ),
            (
                asset(zan_catalogue::LEAN4_NIGHTLY_TEMPLATE),
                "https://m.example/lean/leanprover/lean4-nightly/T/f",
            ),
            (
                format!("{}/packages/a/b", zan_reservoir::DEFAULT_API),
                "https://m.example/r/api/v1/packages/a/b",
            ),
            (
                format!("{}/f/a.ltar", zan_cache_mathlib::location::DEFAULT_BASE_URL),
                "https://m.example/c/f/a.ltar",
            ),
            (
                format!("{}/T/a.tar.gz", crate::leantar::BASE_URL),
                "https://m.example/t/T/a.tar.gz",
            ),
        ] {
            assert_eq!(mirrors.find(&url).unwrap().url, mirror);
        }
        assert!(mirrors.find("https://github.com/tamnd/zan").is_none());
    }

    #[test]
    fn a_name_can_be_an_upstream_url() {
        let mirrors = of(&["https://github.com=https://git.example/gh"]).unwrap();
        assert_eq!(
            mirrors.find("https://github.com/a/b").unwrap().url,
            "https://git.example/gh/a/b"
        );
        assert!(of(&[""]).unwrap().is_empty());
    }

    #[test]
    fn bad_mirrors() {
        for option in [
            "toolchain=https://m.example",
            "toolchains=http://m.example",
            "toolchains=https://a.example;toolchains=https://b.example",
        ] {
            let e = of(&[option]).unwrap_err();
            assert_eq!(e.code(), Code::SettingInvalid, "{option}");
        }
        let hint = &of(&["toolchain=https://m.example"]).unwrap_err().hints()[0].clone();
        assert!(hint.contains("`toolchains`, `reservoir`"), "{hint}");
    }
}
