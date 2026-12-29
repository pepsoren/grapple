use std::path::PathBuf;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A list that is not what the format says, or asks for something grapple refuses.
    #[error("bad list: {0}")]
    List(String),
    /// The signature is missing, wrong, or made with a key this grapple does not know.
    #[error("the list is not signed by this game's publisher")]
    Signature,
    /// The list is older than one grapple has already seen.
    #[error("the list is older than the one seen before ({got} after {seen})")]
    Older { got: u64, seen: u64 },
    #[error("this game has no version for {0}")]
    System(String),
    #[error("{path}: {source}")]
    File { path: PathBuf, source: std::io::Error },
    #[error("network: {0}")]
    Network(String),
    /// The server answered, and does not have (or will not give) the file.
    #[error("server: {0}")]
    Gone(String),
    /// Data that still had the wrong hash after it was downloaded again.
    #[error("the download is damaged")]
    Damaged,
    #[error("not enough space on {0}")]
    NoSpace(String),
    #[error("{0}")]
    Invalid(String),
}

impl Error {
    pub fn file(path: impl Into<PathBuf>, source: std::io::Error) -> Error {
        Error::File { path: path.into(), source }
    }

    /// An answer that is not a success: trouble that passes, or a plain no.
    pub(crate) fn status(s: reqwest::StatusCode) -> Error {
        use reqwest::StatusCode as S;
        let text = format!("the server answered {s}");
        if s.is_client_error() && !matches!(s, S::REQUEST_TIMEOUT | S::TOO_MANY_REQUESTS) { Error::Gone(text) } else { Error::Network(text) }
    }

    /// The text shown on a download item (the same words as grapple-download's).
    pub fn short(&self) -> String {
        match self {
            Error::NoSpace(_) => "Not enough space".into(),
            Error::File { source, .. } if source.kind() == std::io::ErrorKind::StorageFull => "Not enough space".into(),
            Error::File { .. } => "Can't write the game's files".into(),
            Error::Network(_) => "Can't reach the download server, try again".into(),
            Error::Gone(_) => "The download isn't there, try again later".into(),
            Error::Damaged => "Download damaged, try again".into(),
            Error::List(_) | Error::Signature | Error::Older { .. } => "This update can't be trusted, try again later".into(),
            Error::System(_) => "Not made for this system".into(),
            Error::Invalid(m) => m.clone(),
        }
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Error {
        // Redirected download addresses carry query tokens: never keep the URL.
        Error::Network(e.without_url().to_string())
    }
}
