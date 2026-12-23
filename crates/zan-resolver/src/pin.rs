//! Whether a pin that Lake ignores matters, and how to keep a pin.

use std::collections::BTreeSet;

use zan_version::lake::ToolchainVer;

use crate::event::PinOf;
use crate::git::{find_ref, is_full_sha};
use crate::path::normalize;
use crate::source::{Location, Source};

/// Whether the commit of `kept` fits the pin `ignored`, by rule 2 of
/// [`solve`](crate::solve). A tag or a commit fits only itself. A branch
/// moves, so it also admits the other commits of the same repository, if
/// their `lean-toolchain` is not older.
///
/// If the source cannot give the refs or the toolchains, the answer is
/// `false`: then zan cannot show that the commit fits.
pub fn pin_fits(source: &mut dyn Source, kept: &PinOf, ignored: &PinOf) -> bool {
    if kept.rev == ignored.rev {
        return true;
    }
    if !same_repo(source, &kept.url, &ignored.url) || !is_branch(source, ignored) {
        return false;
    }
    match (toolchain(source, kept), toolchain(source, ignored)) {
        (Ok(Some(kept)), Ok(Some(ignored))) => !kept.zan_lt(&ignored),
        (Ok(_), Ok(_)) => true,
        _ => false,
    }
}

/// Whether the input revision of `pin` names a branch. No input revision
/// is the default branch. A revision that the remote does not have is a
/// branch too, unless it is a full commit hash, as in the solver.
fn is_branch(source: &mut dyn Source, pin: &PinOf) -> bool {
    let Some(input) = pin.input_rev.as_deref() else {
        return true;
    };
    if input.len() >= 7 && pin.rev.starts_with(input) {
        return false;
    }
    match source.refs_for(&pin.url, input) {
        Ok(refs) => match find_ref(&refs, input) {
            Some(r) if r.name.starts_with("refs/tags/") => false,
            _ => !is_full_sha(input),
        },
        Err(_) => false,
    }
}

/// The `rev` for a `require` that must stay at the commit `rev` of the
/// repository at `url`. This is `input_rev` if it is a tag of that commit.
/// Else it is the commit: a branch moves, and the next `lake update` would
/// take another commit. If the source cannot give the refs, the answer is
/// also the commit.
pub fn lasting_rev(
    source: &mut dyn Source,
    url: &str,
    rev: &str,
    input_rev: Option<&str>,
) -> String {
    let tag = input_rev.filter(|input| {
        source.refs_for(url, input).is_ok_and(|refs| {
            find_ref(&refs, input)
                .is_some_and(|r| r.name.starts_with("refs/tags/") && r.commit() == rev)
        })
    });
    tag.unwrap_or(rev).to_owned()
}

/// Whether two URLs name the same repository. The check ignores a `/`
/// or `.git` at the end, and the case. A repository that moved, such as
/// `mhuisi/lean4-cli`, has two URLs with the same refs.
pub fn same_repo(source: &mut dyn Source, a: &str, b: &str) -> bool {
    let trim = |url: &str| {
        let url = url.trim_end_matches('/');
        url.strip_suffix(".git").unwrap_or(url).to_owned()
    };
    if trim(a).eq_ignore_ascii_case(&trim(b)) {
        return true;
    }
    let mut refs = |url| -> Option<BTreeSet<(String, String)>> {
        let refs = source.refs(url).ok()?.refs;
        Some(refs.into_iter().map(|r| (r.name, r.oid)).collect())
    };
    matches!((refs(a), refs(b)), (Some(a), Some(b)) if a == b && !a.is_empty())
}

/// The `lean-toolchain` of the package at the commit of `pin`.
fn toolchain(
    source: &mut dyn Source,
    pin: &PinOf,
) -> Result<Option<ToolchainVer>, crate::SourceError> {
    let dir = pin
        .sub_dir
        .as_deref()
        .map_or_else(|| ".".to_owned(), normalize);
    let at = Location::Git {
        url: pin.url.clone(),
        commit: pin.rev.clone(),
        path: dir,
    }
    .child("lean-toolchain");
    let bytes = source.read(&at)?;
    Ok(bytes.map(|b| ToolchainVer::from_file(&String::from_utf8_lossy(&b))))
}
