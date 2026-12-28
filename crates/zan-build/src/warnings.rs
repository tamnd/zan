//! The warnings about the module system: for each file with no `module` in
//! its header, one for each import from a library that requires the module
//! system. Lake shows them in each build.
//!
//! Lake v4.37 also puts them in the `log` of `.trace` files. The job that
//! reads the imports of a module logs its own warnings, then the warnings
//! of each import. The job that gives a module to its importers has that
//! log two times. When Lake collects the artifacts of the indirect imports
//! of a module (`fetchTransImportArts`), it adds the log of that job of
//! each indirect import to the log of the module, before the command line
//! of `lean`. v4.38 no longer does this. So the number of entries doubles with each step in a chain of
//! imports.

use std::collections::HashSet;

use crate::lean::LogEntry;

/// The largest number of warnings that the engine writes in a trace. With
/// more of them, Lake does the build.
const LIMIT: u64 = 10_000;

/// The warnings of the modules of a build.
#[derive(Debug)]
pub(crate) struct Warnings {
    /// The warnings of each module.
    own: Vec<Vec<LogEntry>>,
    /// The imports of each module in the build, in the order of its header.
    imports: Vec<Vec<usize>>,
    /// The number of entries that each module gives to its importers.
    given: Vec<u64>,
    /// The warnings of all the modules.
    known: HashSet<LogEntry>,
}

impl Warnings {
    /// `order` has the imports of a module before the module.
    pub(crate) fn new(
        own: Vec<Vec<LogEntry>>,
        imports: Vec<Vec<usize>>,
        order: &[usize],
    ) -> Warnings {
        let mut given = vec![0_u64; own.len()];
        for &i in order {
            let own = u64::try_from(own[i].len()).unwrap_or(u64::MAX);
            let sum = imports[i]
                .iter()
                .fold(own, |sum, &j| sum.saturating_add(given[j]));
            given[i] = sum.saturating_mul(2);
        }
        Warnings {
            known: own.iter().flatten().cloned().collect(),
            own,
            imports,
            given,
        }
    }

    /// The warnings of all the modules.
    pub(crate) fn all(&self) -> impl Iterator<Item = &LogEntry> {
        self.own.iter().flatten()
    }

    /// Whether a module of the build has this warning.
    pub(crate) fn has(&self, entry: &LogEntry) -> bool {
        self.known.contains(entry)
    }

    /// The entries that Lake v4.37 puts in the trace of the module `i`
    /// before the command line. `Err` if there are too many.
    pub(crate) fn saved(&self, i: usize) -> Result<Vec<LogEntry>, String> {
        let mut seen: HashSet<usize> = self.imports[i].iter().copied().collect();
        let mut stack = Vec::new();
        for &j in self.imports[i].iter().rev() {
            stack.extend(self.imports[j].iter().rev());
        }
        let mut found = Vec::new();
        let mut count = 0_u64;
        while let Some(j) = stack.pop() {
            // No import of `j` has a warning if `j` gives none.
            if self.given[j] == 0 || !seen.insert(j) {
                continue;
            }
            count = count.saturating_add(self.given[j]);
            if count > LIMIT {
                return Err(format!(
                    "Lake writes more than {LIMIT} warnings about the module system in the trace"
                ));
            }
            found.push(j);
            stack.extend(self.imports[j].iter().rev());
        }
        let mut out = Vec::new();
        for j in found {
            self.give(j, &mut out);
        }
        Ok(out)
    }

    /// Add the entries that the module `i` gives to its importers. Each
    /// step to an import halves their number, so the depth is small.
    fn give(&self, i: usize, out: &mut Vec<LogEntry>) {
        for _ in 0..2 {
            out.extend(self.own[i].iter().cloned());
            for &j in &self.imports[i] {
                if self.given[j] > 0 {
                    self.give(j, out);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lean::Level;

    fn warnings(own: &[&str], imports: &[&[usize]]) -> Warnings {
        let entry = |text: &str| LogEntry::new(Level::Warning, text);
        let own = own
            .iter()
            .map(|t| t.split_whitespace().map(entry).collect())
            .collect();
        let imports: Vec<Vec<usize>> = imports.iter().map(|i| i.to_vec()).collect();
        let order: Vec<usize> = (0..imports.len()).collect();
        Warnings::new(own, imports, &order)
    }

    fn saved(warnings: &Warnings, i: usize) -> String {
        let entries = warnings.saved(i).unwrap();
        let texts: Vec<&str> = entries.iter().map(|e| e.message.as_str()).collect();
        texts.join(" ")
    }

    #[test]
    fn a_trace_has_the_warnings_of_the_indirect_imports() {
        // 0 is a module of a package that requires the module system.
        let w = warnings(&["", "a", "b", "c", ""], &[&[], &[0], &[1, 0], &[2], &[3]]);
        assert_eq!(saved(&w, 1), "");
        // The warnings of a direct import are not in the trace.
        assert_eq!(saved(&w, 2), "");
        assert_eq!(saved(&w, 3), "a a");
        assert_eq!(saved(&w, 4), "b a a b a a a a");
        let all: Vec<&str> = w.all().map(|e| e.message.as_str()).collect();
        assert_eq!(all, ["a", "b", "c"]);
    }

    #[test]
    fn an_import_that_is_also_direct_comes_only_with_its_importers() {
        let w = warnings(&["", "a", "b", "c", ""], &[&[], &[0], &[1], &[2], &[3, 1]]);
        assert_eq!(saved(&w, 4), "b a a b a a");
    }

    #[test]
    fn a_long_chain_goes_to_lake() {
        let own = ["a"; 64];
        let imports: Vec<Vec<usize>> = (0..64_usize)
            .map(|i| i.checked_sub(1).into_iter().collect())
            .collect();
        let imports: Vec<&[usize]> = imports.iter().map(Vec::as_slice).collect();
        let w = warnings(&own, &imports);
        assert_eq!(w.saved(8).unwrap().len(), 494);
        assert!(w.saved(63).is_err());
    }
}
