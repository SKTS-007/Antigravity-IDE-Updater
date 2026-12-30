use std::fmt;

#[derive(Debug)]
pub enum UpdaterError {
    Lock(String),
    Cancelled,
    Message(String),
}

impl UpdaterError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self::Message(msg.into())
    }

    pub fn lock(msg: impl Into<String>) -> Self {
        Self::Lock(msg.into())
    }

    pub fn is_lock(&self) -> bool {
        matches!(self, Self::Lock(_))
    }
}

impl fmt::Display for UpdaterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lock(msg) | Self::Message(msg) => f.write_str(msg),
            Self::Cancelled => f.write_str("Operation cancelled"),
        }
    }
}

impl std::error::Error for UpdaterError {}

impl From<std::io::Error> for UpdaterError {
    fn from(err: std::io::Error) -> Self {
        Self::Message(err.to_string())
    }
}

impl From<serde_json::Error> for UpdaterError {
    fn from(err: serde_json::Error) -> Self {
        Self::Message(err.to_string())
    }
}

pub type Result<T> = std::result::Result<T, UpdaterError>;
