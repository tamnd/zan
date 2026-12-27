//! A tool that has Mathlib as a dependency.
//!
//! Lake would compile each module of Mathlib that the program imports, and
//! this takes hours. So zan plans the build first. If Lake would compile
//! such a module, zan gets the modules from the Mathlib cache and plans
//! again. If Lake still would compile one, zan stops (Z0201).
//!
//! The cache has only the modules that Mathlib imports. A tool can import
//! other modules of the packages below Mathlib, for example of
//! `importGraph`. Lake compiles these, because this takes only minutes.

use std::path::Path;

use zan_cli::args::{CacheGetArgs, GlobalArgs};
use zan_errors::{Code, Diagnostic};
use zan_manifest::Manifest;

use super::Job;
use super::ask::printable;
use super::source::foreign;
use crate::cache_get;
use crate::gate::{self, Allow, Verdict};

/// What the user pays, for the question and for the note.
pub(super) const COST: &str = "zan downloads its source and the built files that the program needs. \
    This can take several GB of disk";

/// What the plan says.
enum Check {
    /// Lake compiles no module that should come from the cache, but for
    /// those of these warnings.
    Good(Vec<Diagnostic>),
    /// zan cannot tell for some modules, for this reason.
    Unsure(String),
    /// Lake would compile such modules, for this reason.
    Bad(String),
}

impl Job<'_> {
    /// Clone the packages of the tool in `source`, and get the files of
    /// Mathlib that the build of `exe` needs.
    pub(super) fn mathlib(
        &self,
        source: &Path,
        exe: &str,
        manifest: &Manifest,
    ) -> Result<(), Diagnostic> {
        self.out
            .note(&format!("{} uses Mathlib: {COST}", self.label()));
        crate::sync::checkout_pins(source, manifest, self.store, self.global, self.out)?;
        let mut allow = Allow::of_var();
        if gate::is_off() || allow.is_all() {
            return Ok(());
        }
        let global = GlobalArgs {
            directory: Some(source.to_path_buf()),
            project: None,
            toolchain: Some(self.remote.to_string()),
            ..self.global.clone()
        };
        if matches!(check(&global, exe, &allow), Check::Good(_)) {
            return Ok(());
        }
        let args = CacheGetArgs {
            items: Vec::new(),
            service: None,
            rev: None,
            mathlib: true,
            lake: false,
            force: false,
            needed: true,
        };
        cache_get::get_in(source, &args, None, &[], &global, self.out)
            .map_err(|e| self.refuse(source, &foreign(&e)))?;
        allow.all_but_mathlib(manifest);
        match check(&global, exe, &allow) {
            Check::Good(allowed) => {
                for warning in &allowed {
                    self.out.warn_diagnostic(warning);
                }
                Ok(())
            }
            Check::Unsure(why) => {
                self.out.warn(&format!(
                    "zan cannot tell if Lake compiles modules of Mathlib: {why}"
                ));
                Ok(())
            }
            Check::Bad(why) => Err(self.refuse(source, &Diagnostic::new(Code::RefuseBuild, why))),
        }
    }

    /// The error when the cache does not have what the build needs.
    fn refuse(&self, source: &Path, why: &Diagnostic) -> Diagnostic {
        let mut error = Diagnostic::new(
            Code::RefuseBuild,
            format!(
                "the Mathlib cache does not have what the build of {} needs with {}",
                self.label(),
                self.remote
            ),
        )
        .detail(why.message());
        for detail in why.details() {
            error = error.detail(detail);
        }
        for cause in why.causes() {
            error = error.cause(cause);
        }
        if let Some(command) = self.on_own_toolchain(source) {
            error = error.hint(format!(
                "Run `{command}` to use the toolchain of the source. The files of the cache are for this one."
            ));
        }
        error.hint(format!(
            "Set `ZAN_ALLOW_BUILD=all` and run `{}` to compile the modules. For all of Mathlib this takes hours.",
            self.command()
        ))
    }
}

/// Plan the build of `exe` in the project of `global`.
fn check(global: &GlobalArgs, exe: &str, allow: &Allow) -> Check {
    let targets = [exe.to_owned()];
    let mut project = match crate::plan::load(global, "the build") {
        Ok(project) => project,
        Err(e) => return Check::Bad(printable(e.message())),
    };
    let (plan, reports) = match project.plan(&targets, global) {
        Ok(planned) => planned,
        Err(e) => return Check::Bad(printable(&e.to_string())),
    };
    match gate::check(
        &project,
        (&plan, &reports),
        allow,
        &gate::Command::Zan(&targets),
        (&[], global),
    ) {
        Verdict::Go {
            allowed,
            unsure: None,
        } => Check::Good(allowed),
        Verdict::Go {
            unsure: Some(unsure),
            ..
        } => Check::Unsure(printable(&unsure.text)),
        Verdict::Stop(e) => Check::Bad(printable(e.message())),
    }
}
