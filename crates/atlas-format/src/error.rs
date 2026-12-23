use thiserror::Error;

/// Errors returned while validating, encoding, or decoding Atlas v1 artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AtlasFormatError {
    #[error("wire size {actual} exceeds cap {max}")]
    WireCapExceeded { actual: usize, max: usize },

    #[error("invalid JSON: {0}")]
    InvalidJson(String),

    #[error("duplicate JSON object key: {0}")]
    DuplicateJsonKey(String),

    #[error("JSON nesting depth exceeded maximum {0}")]
    JsonDepthExceeded(usize),

    #[error("invalid Base64: {0}")]
    InvalidBase64(String),

    #[error("invalid hex string: {0}")]
    InvalidHex(String),

    #[error("invalid generation id: {0}")]
    InvalidGenerationId(String),

    #[error("invalid blob label: {0}")]
    InvalidBlobLabel(String),

    #[error("invalid namespace key: {0}")]
    InvalidNamespaceKey(String),

    #[error("unknown required namespace id {0}")]
    UnknownRequiredNamespace(u16),

    #[error("invalid namespace metadata: {0}")]
    InvalidNamespaceMeta(String),

    #[error("invalid manifest: {0}")]
    InvalidManifest(String),

    #[error("signature verification failed: {0}")]
    InvalidSignature(String),

    #[error("invalid RMA1 header: {0}")]
    InvalidRma1Header(String),

    #[error("Merkle proof verification failed")]
    MerkleMismatch,

    #[error("blob BLAKE3 hash mismatch")]
    BlobHashMismatch,

    #[error("expected exactly one complete zstd frame")]
    ZstdNotSingleFrame,

    #[error("zstd frame content size mismatch (expected {expected:?}, actual {actual:?})")]
    ZstdBadContentSize {
        expected: Option<u64>,
        actual: Option<u64>,
    },

    #[error("zstd dictionary id mismatch (expected {expected}, actual {actual})")]
    ZstdDictIdMismatch { expected: u32, actual: u32 },

    #[error("zstd dictionary invalid: {0}")]
    ZstdInvalidDict(String),

    #[error("zstd window size exceeds class limit")]
    ZstdWindowExceeded,

    #[error("zstd decode failed: {0}")]
    ZstdDecodeFailed(String),

    #[error("zstd encode failed: {0}")]
    ZstdEncodeFailed(String),

    #[error("decompressed length mismatch (expected {expected}, actual {actual})")]
    ZstdLengthMismatch { expected: usize, actual: usize },

    #[error("invalid shard payload framing: {0}")]
    InvalidFraming(String),

    #[error("invalid overflow stub: {0}")]
    InvalidOverflowStub(String),

    #[error("invalid id/dur_ds cell: {0}")]
    InvalidDurCell(String),

    #[error("invalid MusicBrainz DiscID: {0}")]
    InvalidDiscId(String),

    #[error("invalid shard parameters: {0}")]
    InvalidShardParams(String),

    #[error("census headroom gate failed: {0:?}")]
    CensusGateFailed(Vec<String>),
}
