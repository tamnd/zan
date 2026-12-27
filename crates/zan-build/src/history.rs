//! What each module needed in the last builds: the time and the memory.
//!
//! The engine uses the times to start the longest chain of modules first,
//! and the memory to keep the limit. A wrong value makes a build slower,
//! never wrong. So a file that zan cannot read or write is no error.
//!
//! The file has a line for each module with tabs between the fields: the
//! package, the module, the milliseconds and the bytes.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

/// The first line of the file. Another version is another format.
const HEAD: &str = "zan build history 1";

/// What a module needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cost {
    /// The time of `lean`, in milliseconds.
    pub(crate) ms: u64,
    /// The most private memory of `lean`, in bytes.
    pub(crate) memory: u64,
}

/// The values of all modules, by the package and the module.
#[derive(Debug, Default)]
pub(crate) struct History(BTreeMap<(String, String), Cost>);

impl History {
    pub(crate) fn read(path: &Path) -> History {
        std::fs::read_to_string(path).map_or_else(|_| History::default(), |t| History::parse(&t))
    }

    fn parse(text: &str) -> History {
        let mut lines = text.lines();
        if lines.next() != Some(HEAD) {
            return History::default();
        }
        let entry = |line: &str| {
            let mut fields = line.split('\t');
            let key = (fields.next()?.to_owned(), fields.next()?.to_owned());
            let cost = Cost {
                ms: fields.next()?.parse().ok()?,
                memory: fields.next()?.parse().ok()?,
            };
            Some((key, cost))
        };
        History(lines.filter_map(entry).collect())
    }

    fn text(&self) -> String {
        let mut text = format!("{HEAD}\n");
        for ((package, module), cost) in &self.0 {
            let _ = writeln!(text, "{package}\t{module}\t{}\t{}", cost.ms, cost.memory);
        }
        text
    }

    /// Write the file. A build does not fail because of it.
    pub(crate) fn write(&self, path: &Path) {
        if let Some(dir) = path.parent()
            && std::fs::create_dir_all(dir).is_ok()
        {
            let _ = crate::outputs::write_quick(path, self.text().as_bytes());
        }
    }

    pub(crate) fn get(&self, package: &str, module: &str) -> Option<Cost> {
        // A lookup without a new key needs a second type, and this is short.
        self.0
            .get(&(package.to_owned(), module.to_owned()))
            .copied()
    }

    /// Add what the last build of a module needed. The new value counts
    /// 30%, so one slow build does not change much.
    pub(crate) fn add(&mut self, package: &str, module: &str, new: Cost) {
        let mix = |old: u64, new: u64| (old.saturating_mul(7).saturating_add(new * 3)) / 10;
        self.0
            .entry((package.to_owned(), module.to_owned()))
            .and_modify(|old| {
                *old = Cost {
                    ms: mix(old.ms, new.ms),
                    memory: mix(old.memory, new.memory),
                }
            })
            .or_insert(new);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_gives_what_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("zan/history");
        let mut history = History::read(&file);
        assert_eq!(history.get("p", "A.B"), None);
        history.add(
            "p",
            "A.B",
            Cost {
                ms: 1000,
                memory: 50,
            },
        );
        history.add(
            "p",
            "A.B",
            Cost {
                ms: 2000,
                memory: 50,
            },
        );
        history.write(&file);
        let read = History::read(&file);
        assert_eq!(
            read.get("p", "A.B"),
            Some(Cost {
                ms: 1300,
                memory: 50
            })
        );
        assert_eq!(read.get("q", "A.B"), None);
    }

    #[test]
    fn a_bad_file_has_no_values() {
        assert_eq!(History::parse("").0, BTreeMap::new());
        let other = History::parse("other\np\tA\t1\t2\n");
        assert_eq!(other.0, BTreeMap::new());
        let text = format!("{HEAD}\np\tA\t1\n\np\tB\tx\t2\np\tC\t1\t2\n");
        assert_eq!(History::parse(&text).0.len(), 1);
    }
}
