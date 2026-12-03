use std::fmt;
use std::path::Path;

#[derive(Debug)]
pub enum Error {
    Config(String),
    Validation(String),
    Operation(String),
    /// A signal ended generation before the output was replaced.
    Interrupted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "config error: {msg}"),
            Self::Validation(msg) => write!(f, "validation error: {msg}"),
            Self::Operation(msg) => write!(f, "operation error: {msg}"),
            Self::Interrupted => write!(f, "interrupted; the previous output is unchanged"),
        }
    }
}

impl std::error::Error for Error {}

impl From<serde_yaml::Error> for Error {
    fn from(e: serde_yaml::Error) -> Self {
        Self::Config(e.to_string())
    }
}

/// Name the path an IO operation failed on.
pub trait IoContext<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|e| Error::Operation(format!("{}: {e}", path.display())))
    }
}

pub type Result<T> = std::result::Result<T, Error>;
