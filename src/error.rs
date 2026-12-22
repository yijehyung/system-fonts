use std::fmt;

/// Convenience result alias using [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by system font discovery, loading, shaping, and rasterization.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Input text or cluster was empty.
    EmptyInput,
    /// No font fallback backend is enabled or available on this target.
    BackendUnavailable,
    /// The active backend does not support the requested operation.
    UnsupportedBackend(&'static str),
    /// The active backend or adapter does not support a requested feature or option.
    UnsupportedFeature(&'static str),
    /// Caller supplied invalid query, range, variation, or cache parameters.
    InvalidOptions(String),
    /// Font binary data could not be parsed.
    FontParse(String),
    /// Requested font face or file could not be read or has been unregistered.
    FontUnavailable(String),
    /// Platform or host API returned an error.
    Platform(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyInput => f.write_str("input text is empty"),
            Self::BackendUnavailable => f.write_str("no font fallback backend is available"),
            Self::UnsupportedBackend(name) => write!(f, "unsupported backend: {name}"),
            Self::UnsupportedFeature(feature) => write!(f, "unsupported feature: {feature}"),
            Self::InvalidOptions(message) => write!(f, "invalid options: {message}"),
            Self::FontParse(message) => write!(f, "font parse error: {message}"),
            Self::FontUnavailable(message) => write!(f, "font unavailable: {message}"),
            Self::Platform(message) => write!(f, "platform error: {message}"),
        }
    }
}

impl std::error::Error for Error {}
