//! Crash points: named places where the stress test kills a process.

/// Marks a place where a crash of the process must do no harm, for example
/// between the write of a file and its rename.
///
/// This does nothing in a release build. In a debug build, the variable
/// `ZAN_TEST_CRASH_POINT` can name one point, as `<name>:<count>:<file>`.
/// When the process comes to that point for the `count`th time, it makes
/// `file` and then waits for ever. The stress test sees the file and kills
/// the process, so the process ends with a real kill at a known place. The
/// other threads of the process go on until the kill.
#[inline]
pub fn crash_point(name: &str) {
    #[cfg(debug_assertions)]
    plan::reach(name);
    #[cfg(not(debug_assertions))]
    let _ = name;
}

#[cfg(debug_assertions)]
mod plan {
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    /// The variable with the point of this process.
    const VARIABLE: &str = "ZAN_TEST_CRASH_POINT";

    /// The point where this process must stop.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Plan {
        pub(super) name: String,
        pub(super) count: u64,
        pub(super) file: PathBuf,
    }

    /// Reads `<name>:<count>:<file>`. The file can have a `:`, as in `C:\x`.
    pub(super) fn parse(text: &str) -> Option<Plan> {
        let mut parts = text.splitn(3, ':');
        Some(Plan {
            name: parts.next()?.to_owned(),
            count: parts.next()?.parse().ok()?,
            file: parts.next()?.into(),
        })
    }

    pub(super) fn reach(name: &str) {
        static PLAN: OnceLock<Option<Plan>> = OnceLock::new();
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let plan = PLAN.get_or_init(|| parse(&std::env::var(VARIABLE).ok()?));
        let Some(plan) = plan.as_ref().filter(|plan| plan.name == name) else {
            return;
        };
        if COUNT.fetch_add(1, Ordering::Relaxed) + 1 == plan.count
            && std::fs::write(&plan.file, "").is_ok()
        {
            loop {
                std::thread::sleep(Duration::from_mins(1));
            }
        }
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::plan::{Plan, parse};

    #[test]
    fn a_plan_has_a_name_a_count_and_a_file() {
        assert_eq!(
            parse("tree-named:3:C:\\tmp\\x"),
            Some(Plan {
                name: "tree-named".into(),
                count: 3,
                file: "C:\\tmp\\x".into(),
            })
        );
        assert_eq!(parse("tree-named:3"), None);
        assert_eq!(parse("tree-named:x:/tmp/x"), None);
    }
}
