//! The one error shape the domain layer returns.

use std::fmt;
use std::path::PathBuf;

/// A domain error. Messages name the path or the field that caused them; they never contain
/// credential values or model output.
#[derive(Debug)]
pub enum Error {
    /// A file could not be read or written.
    Io {
        /// The file involved.
        path: PathBuf,
        /// The operating-system error.
        source: std::io::Error,
    },
    /// A JSON document was invalid.
    Json {
        /// The file involved.
        path: PathBuf,
        /// The parser error.
        source: serde_json::Error,
    },
    /// A value was well-formed JSON but did not have the required shape.
    Invalid(String),
}

impl Error {
    /// Wrap an I/O error with the path it happened on.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Wrap a JSON error with the file it was read from.
    pub fn json(path: impl Into<PathBuf>, source: serde_json::Error) -> Self {
        Self::Json {
            path: path.into(),
            source,
        }
    }

    /// A semantic error.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "{}: {source}", path.display())?;
                if source.raw_os_error() == Some(5) {
                    f.write_str(". Check folder permissions and whether the EXE runs at low integrity.")?;
                }
                Ok(())
            }
            Self::Json { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Invalid(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            Self::Invalid(_) => None,
        }
    }
}

/// The crate's result alias.
pub type Result<T> = std::result::Result<T, Error>;
