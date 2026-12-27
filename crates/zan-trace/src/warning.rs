//! The warnings of Lake about the module system (`fetchImportInfo` in
//! `src/lake/Lake/Build/Module.lean`).

use zan_imports::Name;

const FROM_PACKAGE: &str = "which is designed for use with the module system";
const NO_HEADER: &str = "missing `module` header as required by the `requiresModuleSystem` option";

/// What Lake says in each build about a file with no `module` in its
/// header, for an import from a library that requires the module system.
/// `file` is the path of the file in its package. `package` is the package
/// of `import`, or `None` if it is the package of the file.
pub fn import_warning(file: &str, import: &Name, package: Option<&Name>) -> String {
    match package {
        None => format!("{file}: {NO_HEADER}"),
        Some(package) => format!(
            "{file}: imports `{import}` from package `{}`, {FROM_PACKAGE}; consider adding `module` to the start of this file",
            package.to_string_unescaped()
        ),
    }
}

/// Whether a warning can be one of [`import_warning`].
pub(crate) fn is_import_warning(text: &str) -> bool {
    text.contains(FROM_PACKAGE) || text.ends_with(NO_HEADER)
}
