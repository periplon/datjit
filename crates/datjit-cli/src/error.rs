//! Typed CLI exit codes enforcing the `0 / 1 / 2` contract.

use std::fmt;

use datjit::DatjitError;

/// Typed error carrying the process exit code contract:
/// - `1` = runtime, I/O, parse, validation, generation, or strict-diff error
/// - `2` = CLI flag/argument usage error
#[derive(Debug)]
pub enum CliExit {
    Runtime(String),
    Usage(String),
}

pub type CliResult<T = ()> = Result<T, CliExit>;

impl CliExit {
    pub fn runtime(msg: impl Into<String>) -> Self {
        Self::Runtime(msg.into())
    }

    pub fn usage(msg: impl Into<String>) -> Self {
        Self::Usage(msg.into())
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Runtime(_) => 1,
            Self::Usage(_) => 2,
        }
    }
}

impl fmt::Display for CliExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Runtime(msg) | Self::Usage(msg) => f.write_str(msg),
        }
    }
}

impl From<DatjitError> for CliExit {
    fn from(err: DatjitError) -> Self {
        Self::Runtime(err.to_string())
    }
}

impl From<std::io::Error> for CliExit {
    fn from(err: std::io::Error) -> Self {
        Self::Runtime(err.to_string())
    }
}
