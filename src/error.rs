use std::path::PathBuf;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("invalid regex: {0}")]
    Regex(#[from] regex::Error),

    #[error("{0}")]
    Io(#[from] std::io::Error),

    #[error("failed to persist file: {0}")]
    TempfilePersist(#[from] tempfile::PersistError),

    #[error("invalid path: {0}")]
    InvalidPath(PathBuf),

    #[error("parse error: {0}")]
    Parse(String),

    /// Bad command-line usage (unknown option, missing script, ...).
    #[error("{0}")]
    Usage(String),

    /// A fatal error GNU sed reports with exit status 4: a read error on
    /// an input file (`read error on X: Is a directory`), a file `-i` can't
    /// edit (`couldn't edit X: not a regular file`), or a branch to a label
    /// that doesn't exist.
    #[error("{0}")]
    Fatal(String),
}

impl Error {
    /// The process exit status GNU sed uses for this kind of error:
    /// `1` for an invalid script or bad usage, `4` for an I/O error.
    /// (Status `2`, an unreadable input file, is not an error: sed reports
    /// it and goes on with the next file.)
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Regex(_) | Error::Parse(_) | Error::Usage(_) => 1,
            Error::Io(_) | Error::TempfilePersist(_) | Error::InvalidPath(_) | Error::Fatal(_) => 4,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
