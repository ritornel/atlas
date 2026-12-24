use atlas_format::AtlasFormatError;
use thiserror::Error;

/// Errors produced while compiling a Static Metadata Atlas v1 generation.
#[derive(Debug, Error)]
pub enum CompilerError {
    #[error("atlas format error: {0}")]
    Format(#[from] AtlasFormatError),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("PostgreSQL COPY error ({hint}): {message}")]
    Pg { hint: String, message: String },

    #[error("Parquet error at {path}: {message}")]
    Parquet { path: String, message: String },

    #[error("XML parse error at {path}: {message}")]
    Xml { path: String, message: String },

    #[error("archive error at {path}: {message}")]
    Archive { path: String, message: String },

    #[error("JSON serialization error: {0}")]
    Json(String),

    #[error("invalid compiler arguments: {0}")]
    InvalidArgs(String),

    #[error("corpus census headroom gate failed: {0:?}")]
    CensusGateFailed(Vec<String>),
}

impl CompilerError {
    pub fn io(path: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
