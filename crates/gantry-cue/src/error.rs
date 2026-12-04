use std::fmt;
use std::path::Path;

#[derive(Debug)]
pub enum Error {
    /// The setup was refused before anything was written.
    Validation(String),
    /// cue, a template or the filesystem failed.
    Failed(String),
    /// A signal ended generation before the output was replaced.
    Interrupted,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(msg) | Self::Failed(msg) => f.write_str(msg),
            Self::Interrupted => write!(f, "interrupted; the previous output is unchanged"),
        }
    }
}

impl std::error::Error for Error {}

impl From<serde_yaml::Error> for Error {
    fn from(e: serde_yaml::Error) -> Self {
        Self::Failed(e.to_string())
    }
}

/// Name the path an IO operation failed on.
pub trait IoContext<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|e| Error::Failed(format!("{}: {e}", path.display())))
    }
}

pub type Result<T> = std::result::Result<T, Error>;
