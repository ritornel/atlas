use atlas_format::AtlasFormatError;
use thiserror::Error;

/// Errors returned by `atlas-reader`.
#[derive(Debug, Error)]
pub enum ReaderError {
    #[error(transparent)]
    Format(#[from] AtlasFormatError),

    #[error("rejected archive URI or path: {0}")]
    UnsafePath(String),

    #[error("refused non-regular file or symlink: {0}")]
    UnsafeFileType(String),

    #[error("missing required archive file: {0}")]
    MissingFile(String),

    #[error("I/O error on {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("manifest BLAKE3 pin mismatch (expected {expected}, actual {actual})")]
    ManifestPinMismatch { expected: String, actual: String },

    #[error("namespace {0} not present in manifest")]
    NamespaceAbsent(String),

    #[error("{0}: the two builds have different numbers of shards")]
    DifferentShards(String),

    #[error("record not found: {0}")]
    NotFound(String),

    #[error("redirect cycle or depth limit exceeded for key: {0}")]
    RedirectLoop(String),
}
