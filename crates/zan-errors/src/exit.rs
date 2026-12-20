//! Process exit statuses.

/// The exit status of a zan command.
///
/// Proxies do not use this type. They return the exit code of the child
/// process with no change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Exit {
    /// The command completed.
    Success,
    /// The operation failed. For example, a build had errors or a check found drift.
    Failure,
    /// The flags or arguments are not correct.
    Usage,
    /// `setup-file` only: the imports are out of date.
    ImportsOutOfDate,
    /// `lake` proxy only: the toolchain changed, and a second run would loop.
    ToolchainChanged,
    /// An internal error. This is a bug in zan.
    Internal,
    /// The user interrupted the command.
    Interrupted,
}

impl Exit {
    /// The numeric exit code.
    pub const fn code(self) -> u8 {
        match self {
            Exit::Success => 0,
            Exit::Failure => 1,
            Exit::Usage => 2,
            Exit::ImportsOutOfDate => 3,
            Exit::ToolchainChanged => 4,
            Exit::Internal => 101,
            Exit::Interrupted => 130,
        }
    }
}

impl From<Exit> for std::process::ExitCode {
    fn from(exit: Exit) -> Self {
        std::process::ExitCode::from(exit.code())
    }
}

#[cfg(test)]
mod tests {
    use super::Exit;

    #[test]
    fn codes_match_the_cli_reference() {
        let table = [
            (Exit::Success, 0),
            (Exit::Failure, 1),
            (Exit::Usage, 2),
            (Exit::ImportsOutOfDate, 3),
            (Exit::ToolchainChanged, 4),
            (Exit::Internal, 101),
            (Exit::Interrupted, 130),
        ];
        for (exit, code) in table {
            assert_eq!(exit.code(), code);
        }
    }
}
