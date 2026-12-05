use std::io;

use thiserror::Error;

/// Errors produced by archive / filesystem operations.
///
/// Everything here is `Send` so it can travel from a worker thread to the UI.
#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("{m}", m = tr!("Потрібен пароль", "Password required"))]
    PasswordRequired,

    #[error("{m}", m = tr!("Невірний пароль або пошкоджені дані", "Wrong password or corrupted data"))]
    WrongPassword,

    #[error("{m}", m = tr!("Операцію скасовано", "Operation cancelled"))]
    Cancelled,

    #[error("{m}: {0}", m = tr!("Не підтримується", "Not supported"))]
    Unsupported(String),

    #[error("{m}: {0}", m = tr!("Невідомий або пошкоджений формат архіву", "Unknown or corrupted archive format"))]
    UnknownFormat(String),

    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },

    #[error("ZIP: {0}")]
    Zip(String),

    #[error("7z: {0}")]
    SevenZ(String),

    #[error("{0}")]
    Other(String),
}

pub type Result<T, E = ArchiveError> = std::result::Result<T, E>;

/// Marker message used for io::Error values that represent a user cancellation.
pub const CANCELLED_MARKER: &str = "packcraft: cancelled";

pub fn cancelled_io() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, CANCELLED_MARKER)
}

pub fn is_cancelled_io(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::Interrupted && e.to_string().contains(CANCELLED_MARKER)
}

impl ArchiveError {
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        if is_cancelled_io(&source) {
            return ArchiveError::Cancelled;
        }
        ArchiveError::Io {
            context: context.into(),
            source,
        }
    }

    pub fn other(msg: impl Into<String>) -> Self {
        ArchiveError::Other(msg.into())
    }
}

impl From<io::Error> for ArchiveError {
    fn from(e: io::Error) -> Self {
        if is_cancelled_io(&e) {
            return ArchiveError::Cancelled;
        }
        ArchiveError::Io {
            context: tr!("Помилка вводу/виводу", "I/O error").into(),
            source: e,
        }
    }
}

impl From<zip::result::ZipError> for ArchiveError {
    fn from(e: zip::result::ZipError) -> Self {
        use zip::result::ZipError;
        match e {
            ZipError::InvalidPassword => ArchiveError::WrongPassword,
            ZipError::Io(io) => io.into(),
            ZipError::UnsupportedArchive(msg) if msg.contains("assword") => {
                ArchiveError::PasswordRequired
            }
            other => ArchiveError::Zip(other.to_string()),
        }
    }
}

impl From<sevenz_rust2::Error> for ArchiveError {
    fn from(e: sevenz_rust2::Error) -> Self {
        use sevenz_rust2::Error as E;
        match e {
            E::PasswordRequired => ArchiveError::PasswordRequired,
            E::MaybeBadPassword(_) => ArchiveError::WrongPassword,
            E::Io(io, ctx) => {
                if is_cancelled_io(&io) {
                    ArchiveError::Cancelled
                } else {
                    ArchiveError::io(ctx.to_string(), io)
                }
            }
            E::FileOpen(io, path) => ArchiveError::io(path, io),
            other => ArchiveError::SevenZ(other.to_string()),
        }
    }
}
